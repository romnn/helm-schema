//! Runs the chart's default programs: which inputs they read, and whether they write.
//!
//! An unknown `tpl` program may hold any of the default programs printed into it, beside text
//! nothing knows. No execution of the whole program then names the inputs such a default reads,
//! and an input nothing names is refused as undeclared. So each default runs on its own, once
//! per chart root it sees, and only the keys it reads below a chart's root are kept: what a read
//! demands, a map to hold the member it names included, holds only where the values still hold
//! that default.
//!
//! A run that leaves every map as it was also proves that the default only reads there, whatever
//! the values are. The function catalogue cannot say so for a helper whose writing branch needs a
//! key that a chart's root does not have.

use std::collections::BTreeSet;
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::ValuesPath;

use crate::analysis_db::{ParsedProgram, ParsedProgramId, ParsedTemplateSource};

use super::eval::Executor;
use super::helpers::{HelperBranch, HelperTarget};
use super::namespace::NamespaceId;
use super::operations::map_leaves;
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
    /// Whether the program wrote nothing and ran no program that may, spelled as a default or by
    /// an encoder.
    only_reads: bool,
}

/// What the default programs do that an unknown program may hold.
#[derive(Default)]
pub(super) struct DefaultUse {
    pub(super) reads: ReadSet,
    /// The ones that write nothing when the call executes them.
    pub(super) reading: BTreeSet<String>,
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
}

impl Executor<'_> {
    /// What default programs under `program`'s own inputs do when the running call executes them
    /// against `argument`. `executed` holds the programs the call runs in full.
    pub(super) fn default_program_use(
        &self,
        program: &FrozenValue,
        argument: &Value,
        state: &State,
        executed: &[Rc<ParsedProgram>],
    ) -> DefaultUse {
        let mut found = DefaultUse::default();
        let Some(defaults) = state.heap.arena.default_programs.get() else {
            return found;
        };
        // A context nothing knows may be the chart's own root.
        let known = !map_leaves(argument).is_empty();
        let Some(argument) = known.then_some(argument).or_else(|| state.executing_root()) else {
            return found;
        };
        let (heap, root) = default_scope(argument, state);
        // The runs prove nothing about maps that the chart's own code changed since. The name of
        // the running file is unknown to them.
        let files = running_files(state);
        let proves =
            known && super::tpl_memo::heap_compatible(&heap, &state.heap.version, argument, &files);
        let mut pending: Vec<DefaultCall> = defaults
            .under(&program.inputs())
            .into_iter()
            // Another branch of the call runs the program these defaults make.
            .filter(|source| {
                !executed
                    .iter()
                    .any(|program| program.source().contains(source.root.source()))
            })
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
            return found;
        }
        let programs: Vec<_> = pending
            .iter()
            .map(|pending| (pending.run.clone(), Rc::clone(&pending.source)))
            .collect();
        while let Some(next) = pending.pop() {
            pending.extend(self.run_default(next));
        }
        let results = self.default_reads.borrow();
        if proves {
            found.reading.extend(
                programs
                    .iter()
                    .filter(|(run, _)| results.named.get(run).is_some_and(|named| named.only_reads))
                    .map(|(_, source)| source.root.source().to_owned()),
            );
        }
        let mut runs: Vec<_> = programs.into_iter().map(|(run, _)| run).collect();
        let mut seen = AHashSet::new();
        let mut paths = BTreeSet::new();
        while let Some(run) = runs.pop() {
            if let Some(named) = results.named.get(&run)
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
            found
                .reads
                .insert_batch(covered, coverage, &condition, None);
        }
        found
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
        let mut only_reads = super::read_only_defaults::closes_its_actions(&source)
            && super::write_footprint::is_safe_to_respell(&source.root)
            && !probe.heap.version.store.has_unknown_write();
        for branch in Self::tpl_program_branches(&source, probe, &text) {
            let HelperBranch {
                mut state,
                target,
                tpl_source: _,
            } = branch;
            let call = target.call_key(&state, "tpl", None);
            state.calls.push(call);
            only_reads &= !matches!(target, HelperTarget::Unknown);
            if let HelperTarget::Program(program) = target {
                let entry = Rc::clone(&state.heap.version);
                for exit in self.execute_memoized_tpl(&program, state, &argument) {
                    only_reads &= exit.state.validity.is_empty()
                        && super::tpl_memo::heap_is_readonly(&entry, &exit.state.heap.version);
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
                // A cut run or one with a random choice has shown less than all its exits.
                only_reads &= self.tpl_memo.borrow().covers_every_run(&program);
            }
        }
        let mut known = self.default_reads.borrow_mut();
        let nested = known.nested.take().unwrap_or_default();
        known.named.insert(
            run,
            DefaultNames {
                paths,
                only_reads,
                nested: nested.iter().map(|pending| pending.run.clone()).collect(),
            },
        );
        nested
    }
}

/// Each chart root with every map that names a file of it. A chart that a condition may leave out
/// holds a choice there once its files have run.
fn running_files(state: &State) -> Vec<(ObjectId, ObjectId)> {
    let charts = state.heap.arena.instance_objects.borrow();
    let mut files = Vec::new();
    for root in charts.keys() {
        let Some(object) = state.heap.version.object(root) else {
            continue;
        };
        if let ObjectData::Map {
            fields,
            remainder: _,
        } = &object.data
            && let Some(template) = fields.get("Template")
        {
            files.extend(
                super::loops::field_values(template)
                    .iter()
                    .flat_map(map_leaves)
                    .map(|template| (root.clone(), template)),
            );
        }
    }
    files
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
