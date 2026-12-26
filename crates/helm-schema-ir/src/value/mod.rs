mod algebra;
mod consumption;
mod control;
mod decode_yaml;
mod default_reads;
pub(crate) use consumption::{
    Consumption, ConsumptionDomain, ConsumptionKey, FrozenConsumption, GuardImports, GuardWalk,
    RequirementGuardInterner, RequirementIdentities, RequirementOrderKey,
    collect_requirement_atoms, map_consumption_paths,
};
mod eval;
mod guard;
mod heap;
mod heap_equality;
mod heap_regions;
mod heap_select;
mod heap_snapshot;
mod heap_store;
mod heap_transfer;
mod helpers;
mod history;
mod hosts;
mod input_cache;
mod input_paths;
mod invoke;
mod json_query;
pub(crate) mod kinds;
mod layers;
mod lexical;
mod loops;
pub(crate) mod merged;
mod namespace;
mod operations;
mod ordering;
pub(crate) mod output;
pub(crate) mod path;
mod query;
mod quoted;
mod read_only_defaults;
mod read_set;
pub(crate) mod relationship;
pub(crate) mod scalar_value;
mod session;
mod site_index;
#[cfg(test)]
#[path = "../tests/runtime_stage0_census.rs"]
mod stage0_census;
mod stage0_diagnostics;
mod state;
mod string_contents;
mod text;
mod text_actions;
mod text_dag;
mod text_prefix;
mod tpl_memo;
pub(crate) mod use_policy;
mod validity;
mod window_exits;
mod work;
#[cfg(test)]
#[path = "../tests/runtime_write_certificate.rs"]
mod write_certificate;
mod write_footprint;
pub(crate) mod yaml;
pub(crate) use session::{project_chart_documents, project_documents};
pub(crate) use site_index::Observation;
#[cfg(test)]
pub(crate) use tests::execute_documents;
pub(crate) use validity::{over_approximate, under_approximate};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Predicate, ValuesPath};

use crate::losses::BoundReason;
use crate::value::scalar_value::ScalarContent;
use relationship::RawFormatInput;

#[derive(Clone, Debug, Eq)]
pub(crate) struct Value {
    node: Rc<ValueNode>,
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        if Rc::ptr_eq(&self.node, &other.node) {
            return true;
        }
        match (self.node.as_ref(), other.node.as_ref()) {
            (ValueNode::Leaf(left), ValueNode::Leaf(right)) => left == right,
            (
                ValueNode::Select {
                    decision: left_decision,
                    yes: left_yes,
                    no: left_no,
                },
                ValueNode::Select {
                    decision: right_decision,
                    yes: right_yes,
                    no: right_no,
                },
            ) => {
                if !Rc::ptr_eq(left_decision, right_decision) && left_decision != right_decision {
                    return false;
                }
                if Rc::ptr_eq(&left_yes.node, &right_yes.node)
                    && Rc::ptr_eq(&left_no.node, &right_no.node)
                {
                    return true;
                }
                values_dag_eq(left_yes, right_yes, left_no, right_no)
            }
            _ => false,
        }
    }
}

fn values_dag_eq(left_yes: &Value, right_yes: &Value, left_no: &Value, right_no: &Value) -> bool {
    let mut pending = vec![(left_no, right_no), (left_yes, right_yes)];
    let mut seen: AHashSet<(*const ValueNode, *const ValueNode)> = AHashSet::new();
    while let Some((left, right)) = pending.pop() {
        if Rc::ptr_eq(&left.node, &right.node) {
            continue;
        }
        match (left.node.as_ref(), right.node.as_ref()) {
            (ValueNode::Leaf(left), ValueNode::Leaf(right)) => {
                if left != right {
                    return false;
                }
            }
            (
                ValueNode::Select {
                    decision: left_decision,
                    yes: ly,
                    no: ln,
                },
                ValueNode::Select {
                    decision: right_decision,
                    yes: ry,
                    no: rn,
                },
            ) => {
                if !seen.insert((Rc::as_ptr(&left.node), Rc::as_ptr(&right.node))) {
                    continue;
                }
                if !Rc::ptr_eq(left_decision, right_decision) && left_decision != right_decision {
                    return false;
                }
                pending.push((ln, rn));
                pending.push((ly, ry));
            }
            _ => return false,
        }
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ValueNode {
    Leaf(Leaf),
    Select {
        decision: Rc<FrozenTest>,
        yes: Value,
        no: Value,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Leaf {
    datum: Datum,
    origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Datum {
    Text(text::FrozenText),
    Scalar {
        go_type: ScalarType,
        content: Option<ScalarContent>,
    },
    Map {
        view: MapType,
        target: Option<ObjectId>,
    },
    Sequence(InterfaceSequence),
    Strings(StringSlice),
    Slot {
        backing: ObjectId,
        index: usize,
    },
    Unknown(UnknownValue),
}

#[derive(Clone, Debug)]
enum SequenceStorage {
    Interfaces {
        values: Vec<Value>,
    },
    Bytes {
        content: Option<Vec<u8>>,
        values: std::cell::OnceCell<Vec<Value>>,
    },
}

// Materializing scalar elements does not change immutable byte identity.
impl PartialEq for SequenceStorage {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Interfaces { values: left }, Self::Interfaces { values: right }) => {
                left == right
            }
            (
                Self::Bytes {
                    content: left,
                    values: _,
                },
                Self::Bytes {
                    content: right,
                    values: _,
                },
            ) => left == right,
            (
                Self::Interfaces { values: _ },
                Self::Bytes {
                    content: _,
                    values: _,
                },
            )
            | (
                Self::Bytes {
                    content: _,
                    values: _,
                },
                Self::Interfaces { values: _ },
            ) => false,
        }
    }
}

impl Eq for SequenceStorage {}

impl SequenceStorage {
    fn get(&self, range: std::ops::Range<usize>) -> Option<&[Value]> {
        match self {
            Self::Interfaces { values } => values.get(range),
            Self::Bytes { content, values } => values
                .get_or_init(|| {
                    content
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|byte| {
                            Value::scalar(
                                ScalarType::Uint8,
                                Some(ScalarContent::Literal(helm_schema_core::GuardValue::Int(
                                    i64::from(*byte),
                                ))),
                            )
                        })
                        .collect()
                })
                .get(range),
        }
    }

    fn iter(&self) -> std::slice::Iter<'_, Value> {
        match self {
            Self::Interfaces { values } => values.iter(),
            // Byte elements carry neither input identity nor heap aliases.
            Self::Bytes {
                content: _,
                values: _,
            } => [].iter(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Interfaces { values } => values.len(),
            Self::Bytes { content, values: _ } => content.as_ref().map_or(0, Vec::len),
        }
    }

    fn is_bytes(&self) -> bool {
        matches!(
            self,
            Self::Bytes {
                content: _,
                values: _
            }
        )
    }

    fn is_nil(&self) -> bool {
        matches!(
            self,
            Self::Bytes {
                content: None,
                values: _
            }
        )
    }

    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes { content, values: _ } => Some(content.as_deref().unwrap_or(&[])),
            Self::Interfaces { values: _ } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InterfaceSequence {
    storage: Option<Rc<SequenceStorage>>,
    start: usize,
    length: usize,
    capacity: Option<usize>,
}

impl InterfaceSequence {
    fn items(&self) -> Option<&[Value]> {
        let Some(storage) = &self.storage else {
            return Some(&[]);
        };
        storage.get(self.start..self.start.checked_add(self.length)?)
    }

    fn byte_slice(&self) -> Option<&[u8]> {
        let bytes = self.storage.as_ref()?.bytes()?;
        bytes.get(self.start..self.start.checked_add(self.length)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StringSlice {
    backing: ObjectId,
    start: usize,
    length: usize,
    capacity: Option<usize>,
}

impl Value {
    fn sequence(items: Vec<Value>) -> Self {
        let length = items.len();
        Self::leaf(Datum::Sequence(InterfaceSequence {
            storage: Some(Rc::new(SequenceStorage::Interfaces { values: items })),
            start: 0,
            length,
            capacity: Some(length),
        }))
    }

    fn byte_sequence(items: Vec<u8>, capacity: Option<usize>) -> Self {
        let length = items.len();
        Self::leaf(Datum::Sequence(InterfaceSequence {
            storage: Some(Rc::new(SequenceStorage::Bytes {
                content: Some(items),
                values: std::cell::OnceCell::new(),
            })),
            start: 0,
            length,
            capacity,
        }))
    }

    fn nil_byte_sequence() -> Self {
        Self::leaf(Datum::Sequence(InterfaceSequence {
            storage: Some(Rc::new(SequenceStorage::Bytes {
                content: None,
                values: std::cell::OnceCell::new(),
            })),
            start: 0,
            length: 0,
            capacity: Some(0),
        }))
    }

    fn nil_sequence() -> Self {
        Self::leaf(Datum::Sequence(InterfaceSequence {
            storage: None,
            start: 0,
            length: 0,
            capacity: Some(0),
        }))
    }

    fn strings(backing: ObjectId, length: usize) -> Self {
        Self::leaf(Datum::Strings(StringSlice {
            backing,
            start: 0,
            length,
            capacity: Some(length),
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ScalarType {
    /// A skipped selector entry; nilable parameters convert it to their zero value.
    Invalid,
    Nil,
    Bool,
    String,
    Int,
    Int64,
    Uint8,
    Uint64,
    Float64,
    Complex128,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MapType {
    Files,
    ApiVersions,
    Capabilities,
    KubeVersion,
    /// A parsed `*semver.Version`, whose `Major`/`Minor`/`Patch` methods read as fields.
    Semver,
    Interface,
    String,
    Values,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ReachSet {
    objects: BTreeSet<ObjectId>,
    /// Input-subtree prefixes whose maps and descendants this reach may alias.
    inputs: BTreeSet<ValuesPath>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Reach {
    Bounded(Rc<ReachSet>),
    Top,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FrozenTest {
    id: u64,
    when_true: Predicate,
    when_false: Predicate,
    coverage: Coverage,
    // This environment decision has no outcome determined by values alone.
    capability: Option<helm_schema_core::CapabilityGuard>,
    runtime: Option<guard::RuntimeGuard>,
    /// When set, this decision evaluates to `true` for every runtime Go `string` value of the
    /// referenced node (`typeIs "string"` / `kindIs "string"`).
    string_check: Option<Rc<ValueNode>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coverage {
    Exact,
    Partial,
    /// Incomplete coverage with independently proved true and false subsets.
    CertifiedPartial,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DecisionEdge {
    test: Rc<FrozenTest>,
    taken: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ObjectId {
    ordinal: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SnapshotId {
    ordinal: u64,
}

#[derive(Clone, Debug)]
struct InputBacking {
    object: ObjectId,
    map_type: Rc<FrozenTest>,
}

/// Forks share only the allocator; immutable versions own every semantic fact.
#[derive(Debug, Default)]
struct Arena {
    live_versions: Rc<Cell<usize>>,
    guards: RefCell<guard::DecisionStore>,
    member_scratch: RefCell<heap_select::MemberScratch>,
    frames: RefCell<BTreeMap<state::FrameLayout, u64>>,
    exact_decisions: RefCell<AHashMap<guard::ExactDecisionKey, std::rc::Weak<FrozenTest>>>,
    exact_decisions_limit: Cell<usize>,
    empty_snapshot: std::cell::OnceCell<Rc<HeapVersion>>,
    /// The heap no template has written yet, which holds every chart's own root.
    first_heap: std::cell::OnceCell<Rc<HeapVersion>>,
    input_queries: RefCell<input_cache::InputCache>,
    input_unions: RefCell<heap::InputUnions>,
    next_object: Cell<u64>,
    next_snapshot: Cell<u64>,
    next_decision: Cell<u64>,
    /// Deterministic scope digest distinguishing exported `OutputBranch` decision markers across
    /// independent render arenas.
    decision_scope: Cell<u64>,
    next_call: Cell<u64>,
    next_program: Cell<u64>,
    next_namespace: Cell<u64>,
    next_invocation: Cell<u64>,
    aggregate_summary: Cell<Option<u64>>,
    /// Objects that existed when the executing chart instance's run of files began; the
    /// allocation bound counts only that instance's own allocations (ADR 0072 §10).
    instance_object_base: Cell<usize>,
    /// Activation predicate of the executing subchart instance, or `None` for the root chart.
    instance_enabled: RefCell<Option<Predicate>>,
    /// The analysis-validity chain of the render's unknown effects (ADR 0072 §2, §5).
    validity: RefCell<validity::Chain>,
    input_objects: RefCell<BTreeMap<ValuesPath, InputBacking>>,
    input_paths: RefCell<Rc<input_paths::InputPaths>>,
    /// The analysis's Boolean normalization cache; results equal uncached normalization.
    predicate_memo: Rc<helm_schema_core::PredicateMemo>,
    requirement_scope: RefCell<String>,
    /// The fold scope of the requirements the executing chart instance records: each
    /// instance's failures prove a rejection on their own, so instances fold apart.
    requirement_identity: RefCell<consumption::RequirementScope>,
    /// The chart's own values, with the ones of its dependencies.
    chart_defaults: std::cell::OnceCell<std::sync::Arc<serde_json::Value>>,
    /// The chart defaults that are programs, once the render's templates are known.
    default_programs: std::cell::OnceCell<read_only_defaults::DefaultPrograms>,
    /// What the render finds in `.Capabilities.APIVersions`, where the policy says.
    api_versions: std::cell::OnceCell<crate::symbolic::ApiVersions>,
    /// Whether any object has a layered remainder; reads skip derivation until one does.
    layered: Cell<bool>,
    /// Whether any input-backed object has been widened or given an unknown remainder.
    widened_input: Cell<bool>,
    /// The object a `deepCopy` allocates for each copied map member, by (copy, key, alternative).
    copy_children: RefCell<BTreeMap<(ObjectId, String, u32), ObjectId>>,
    /// The storage each derived object starts from: the baseline of a join that lacks it.
    derived: RefCell<BTreeMap<ObjectId, Rc<ObjectVersion>>>,
    /// The render-context objects each chart instance owns (its root, Chart, Files and
    /// Subcharts maps), by the values path the instance's `.Values` is bound to.
    instance_objects: RefCell<BTreeMap<ObjectId, ValuesPath>>,
    /// The host objects no template can write (see [`hosts::writable`]): an unknown writer leaves
    /// them, and everything they hold, as they are.
    read_only_objects: RefCell<BTreeSet<ObjectId>>,
    /// The parsed versions among them. An unknown program may call their rewriting methods
    /// ([`crate::function_semantics::Method::SemverRewrite`]); no known writer does.
    versions: RefCell<BTreeSet<ObjectId>>,
    /// The input regions of observed heap versions, by input generation and version ordinals.
    region_paths: RefCell<AHashMap<RegionKey, Rc<BTreeSet<ValuesPath>>>>,
    /// Memoized `tpl` namespace overlays by `(base_namespace, parsed_program)`.
    namespace_overlays: RefCell<
        AHashMap<
            (namespace::NamespaceId, crate::analysis_db::ParsedProgramId),
            namespace::NamespaceBuild,
        >,
    >,
}

/// An observed region's input generation and heap version ordinals.
type RegionKey = (u64, Vec<u64>);

#[derive(Clone, Debug)]
struct Heap {
    version: Rc<HeapVersion>,
    arena: Rc<Arena>,
}

struct HeapVersion {
    live_versions: Rc<Cell<usize>>,
    id: SnapshotId,
    store: heap_store::Store,
    arena: std::rc::Weak<Arena>,
    input_paths: Rc<input_paths::InputPaths>,
    unknown_writes: u64,
    unbounded_writes: u64,
}

#[derive(Debug)]
enum HeapUpdate {
    Install {
        object: ObjectId,
        storage: Rc<ObjectVersion>,
    },
    Write {
        object: ObjectId,
        key: String,
        field: Field,
    },
    WriteSlot {
        object: ObjectId,
        index: usize,
        value: Value,
    },
    UnknownWrite {
        inputs: Rc<BTreeSet<ValuesPath>>,
    },
    Widen {
        objects: BTreeSet<ObjectId>,
        reachable: Reach,
        inputs: Rc<BTreeSet<ValuesPath>>,
    },
    Join {
        decision: Rc<FrozenTest>,
        yes: Rc<HeapVersion>,
        no: Rc<HeapVersion>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObjectVersion {
    revision: SnapshotId,
    multiplicity: Multiplicity,
    data: ObjectData,
    /// What holds of every string the object keeps, its keys included, where that says more or
    /// says it shorter than `data` does.
    strings: Option<Rc<string_contents::StringContents>>,
}

type ObjectFields = imbl::GenericOrdMap<String, Field, imbl::shared_ptr::RcK>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Multiplicity {
    Singleton,
    Summary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ObjectData {
    Map {
        fields: Rc<ObjectFields>,
        remainder: Remainder,
    },
    Strings(Vec<Value>),
    Opaque {
        reachable: Reach,
    },
    Widened {
        inputs: Rc<BTreeSet<ValuesPath>>,
        /// The objects its unknown contents may reference.
        reachable: Reach,
    },
}

#[derive(Clone, Debug, Eq)]
enum Field {
    Absent,
    Present(Value),
    Select {
        decision: Rc<FrozenTest>,
        yes: Rc<Field>,
        no: Rc<Field>,
    },
    Unknown,
}

impl PartialEq for Field {
    fn eq(&self, other: &Self) -> bool {
        if std::ptr::eq(self, other) {
            return true;
        }
        match (self, other) {
            (Self::Absent, Self::Absent) | (Self::Unknown, Self::Unknown) => true,
            (Self::Present(left), Self::Present(right)) => left == right,
            (
                Self::Select {
                    decision: left_decision,
                    yes: left_yes,
                    no: left_no,
                },
                Self::Select {
                    decision: right_decision,
                    yes: right_yes,
                    no: right_no,
                },
            ) => {
                if !Rc::ptr_eq(left_decision, right_decision) && left_decision != right_decision {
                    return false;
                }
                if Rc::ptr_eq(left_yes, right_yes) && Rc::ptr_eq(left_no, right_no) {
                    return true;
                }
                fields_dag_eq(left_yes, right_yes, left_no, right_no)
            }
            _ => false,
        }
    }
}

fn fields_dag_eq(left_yes: &Field, right_yes: &Field, left_no: &Field, right_no: &Field) -> bool {
    let mut pending = vec![(left_no, right_no), (left_yes, right_yes)];
    let mut seen: AHashSet<(*const Field, *const Field)> = AHashSet::new();
    while let Some((left, right)) = pending.pop() {
        if std::ptr::eq(left, right) {
            continue;
        }
        match (left, right) {
            (Field::Absent, Field::Absent) | (Field::Unknown, Field::Unknown) => {}
            (Field::Present(left), Field::Present(right)) => {
                if left != right {
                    return false;
                }
            }
            (
                Field::Select {
                    decision: left_decision,
                    yes: ly,
                    no: ln,
                },
                Field::Select {
                    decision: right_decision,
                    yes: ry,
                    no: rn,
                },
            ) => {
                if !seen.insert((std::ptr::from_ref(left), std::ptr::from_ref(right))) {
                    continue;
                }
                if !Rc::ptr_eq(left_decision, right_decision) && left_decision != right_decision {
                    return false;
                }
                pending.push((ln, rn));
                pending.push((ly, ry));
            }
            _ => return false,
        }
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Remainder {
    Closed,
    Open,
    /// Unwritten keys come from decoding frozen source text (`fromJson` / `fromYaml`).
    Decoded {
        decoder: relationship::Decoder,
        source: Rc<FrozenValue>,
    },
    Input,
    Unknown {
        inputs: Rc<BTreeSet<ValuesPath>>,
    },
    /// Unwritten keys read through a lazy construction over an open key set (`deepCopy`,
    /// `merge`), in Go's order.
    Layered(Rc<layers::Layers>),
}

#[derive(Clone, Debug)]
pub(crate) struct FrozenValue {
    heap: Rc<HeapVersion>,
    value: Value,
}

impl PartialEq for FrozenValue {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.heap, &other.heap) && self.value == other.value
    }
}
impl Eq for FrozenValue {}

#[cfg(test)]
#[path = "../tests/runtime_frozen_helpers.rs"]
mod frozen_test_helpers;

#[derive(Clone, Debug)]
pub(crate) struct State {
    heap: Heap,
    frames: Vec<Rc<Frame>>,
    active: path::Path,
    /// The analysis validity of facts recorded from here on (ADR 0072 §2).
    validity: validity::Heads,
    output: TextBuffer,
    output_widened: bool,
    observation_count: output::BranchCounts,
    invocation_count: output::BranchCounts,
    sites: history::History<ExecutedSite>,
    text_sites: history::History<ExecutedText>,
    reads: read_set::ReadSet,
    consumptions: history::History<Consumption>,
    calls: Vec<CallKey>,
    program: u64,
    namespace: Rc<namespace::Namespace>,
    invocations: history::History<ExecutedInvocationRecord>,
    invocation_records_complete: bool,
    loops: Vec<LoopFrame>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CallKey {
    namespace: namespace::NamespaceId,
    program: Option<crate::analysis_db::ParsedProgramId>,
    provenance: Option<Rc<HelperProvenance>>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct HelperProvenance {
    name: String,
    caller: Option<Rc<Self>>,
    body_offset: usize,
}

#[derive(Clone, Debug)]
struct Frame {
    continuation: u64,
    bindings: BTreeMap<String, Value>,
    /// Non-empty analysis validity active when each local binding was last bound or assigned.
    binding_validity: BTreeMap<String, validity::Heads>,
    dot: Option<Value>,
    /// Non-empty analysis validity active when `dot` was bound.
    dot_validity: Option<validity::Heads>,
    /// Validity of the immutable program or helper name that selected this call frame.
    target_validity: Option<validity::Heads>,
    /// The inputs whose member at hand has the name `input.*` here: an enclosing loop, of this
    /// call or of a call around it, gave it.
    members: Vec<ValuesPath>,
    /// What calls of the running helper are assumed to print while that is being checked.
    assumed: Option<Rc<string_contents::AssumedCall>>,
    boundary: FrameBoundary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FrameBoundary {
    Call(u64),
    Lexical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LoopId {
    call: u64,
    ordinal: u64,
}

/// One active `{{ range }}` region on [`State::loops`].
///
/// Go's `text/template` (`walkRange`) installs `errBreak` recovery around the whole `range` node
/// (both body and `else`), while `errContinue` recovery lives only inside each body iteration.
/// Keeping both frames on one stack lets `break` target the innermost `range` (body or `else`),
/// `continue` and loop binders target enclosing bodies (`!in_else`), and helper calls save and
/// restore the full stack atomically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LoopFrame {
    id: LoopId,
    in_else: bool,
}

#[derive(Clone, Debug)]
struct Exit {
    state: State,
    flow: Flow,
}

#[derive(Clone, Debug)]
enum Flow {
    Normal(Normal),
    Abort(AbortReason),
    Break(LoopId),
    Continue(LoopId),
}

#[derive(Clone, Debug)]
struct Normal {
    value: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AbortReason {
    Arity,
    Type,
    Required,
    Fail,
    MissingTemplate,
    TemplateParse,
}

#[derive(Clone, Debug)]
struct Invocation {
    callee: Callee,
    operands: Vec<Operand>,
    site: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Callee {
    Function(String),
    Method {
        receiver: Value,
        descriptor: crate::function_semantics::Method,
    },
}

impl Callee {
    fn semantics(&self) -> crate::function_semantics::FunctionSemantics {
        match self {
            Self::Function(name) => crate::function_semantics::function_semantics(name),
            Self::Method {
                receiver: _,
                descriptor,
            } => descriptor.semantics(),
        }
    }

    fn function_name(&self) -> Option<&str> {
        match self {
            Self::Function(name) => Some(name),
            Self::Method {
                receiver: _,
                descriptor: _,
            } => None,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Function(name) => name,
            Self::Method {
                receiver: _,
                descriptor,
            } => descriptor.name(),
        }
    }
}

#[derive(Clone, Debug)]
struct Operand {
    value: Value,
    site: u64,
    form: ArgumentForm,
    /// When this operand was read directly from a local variable or `.` without dereferencing the
    /// heap, the analysis validity active when that binding was created.
    local_validity: Option<validity::Heads>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ArgumentForm {
    DirectLiteral,
    DirectLookup,
    Evaluated,
}

#[derive(Clone, Debug)]
pub(crate) struct TextBuffer {
    parts: text_dag::TextParts,
    counter: Option<output::TextCounter>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ObservationId {
    pub(crate) program: u64,
    pub(crate) ordinal: usize,
    pub(crate) span: helm_schema_syntax::Span,
}

#[derive(Clone, Debug)]
struct OutputNode {
    occurrences: Vec<ObservationId>,
    part: TextPart,
}

impl From<TextPart> for OutputNode {
    fn from(part: TextPart) -> Self {
        Self {
            occurrences: Vec::new(),
            part,
        }
    }
}

impl OutputNode {
    fn content(&self) -> &TextPart {
        let Self {
            occurrences: _,
            part,
        } = self;
        part
    }
}
#[derive(Clone, Debug)]
enum TextPart {
    Bytes(String),
    Frozen(FrozenValue),
    Unknown(BTreeSet<ValuesPath>),
    Repeat(Rc<RepeatedOutput>),
    Select {
        decision: Rc<FrozenTest>,
        yes: Rc<TextBuffer>,
        no: Rc<TextBuffer>,
    },
}

#[derive(Debug)]
struct RepeatedOutput {
    /// Zero or more fresh iterations of any of these executed body outputs.
    bodies: Vec<TextBuffer>,
    /// One final iteration can emit any of these outputs before leaving the range.
    breaks: Vec<TextBuffer>,
    inputs: BTreeSet<ValuesPath>,
}
#[derive(Clone, Debug)]
pub(crate) struct ExecutedSite {
    program: u64,
    /// Certainty at evaluation, unaffected by later output or control flow.
    coverage_exact: bool,
    /// Whether final file text still preserves this emission's original bytes.
    rendered_unchanged: bool,
    ordinal: usize,
    span: helm_schema_syntax::Span,
    source_path: Option<String>,
    helper: Option<Rc<HelperProvenance>>,
    condition: output::RuntimeCondition,
    value: FrozenValue,
    consumption_binder: Vec<LoopId>,
    plain_scalar_placement: helm_schema_core::PlainScalarPlacement,
    rendered: bool,
}
#[derive(Clone, Debug, Eq)]
pub(crate) struct ExecutedText {
    program: u64,
    coverage_exact: bool,
    rendered_unchanged: bool,
    ordinal: usize,
    bytes: String,
    span: helm_schema_syntax::Span,
    source_path: Option<String>,
    helper: Option<Rc<HelperProvenance>>,
    condition: output::RuntimeCondition,
}

pub(crate) struct RenderedContainerUse {
    pub(crate) condition: Predicate,
    pub(crate) path: ValuesPath,
    pub(crate) kind: crate::ValueKind,
}
#[derive(Debug)]
pub(crate) struct DocumentExecution {
    exits: Vec<Exit>,
    root_programs: BTreeSet<u64>,
    site_index: site_index::SiteIndex,
    observed_facts: crate::observed_facts::ObservedFacts,
    placement: yaml::FilePlacement,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FileOutput {
    Manifest,
    YamlDocument,
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RuntimeRead {
    coverage: ReadCoverage,
    path: ValuesPath,
    condition: Predicate,
    validity: Option<helm_schema_core::Validity>,
}

#[derive(Clone, Debug, Default)]
struct Origin {
    derivation: Option<Rc<relationship::Derivation>>,
    identity: Option<ValuesPath>,
    influences: BTreeSet<ValuesPath>,
    /// The loss that first left `influences` without lineage; a diagnostic that equality ignores.
    lost: Option<&'static crate::losses::Lost>,
    /// The values path a member read through unknown storage named, while losses are collected;
    /// a diagnostic that equality ignores.
    read: Option<ValuesPath>,
}

impl PartialEq for Origin {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            derivation,
            identity,
            influences,
            lost: _,
            read: _,
        } = self;
        *derivation == other.derivation
            && *identity == other.identity
            && *influences == other.influences
    }
}
impl Eq for Origin {}
#[derive(Clone, Debug, PartialEq, Eq)]
struct UnknownValue {
    types: TypeCoverage,
    aliases: Reach,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TypeCoverage {
    Unresolved,
    InputNonMap,
    Scalar(ScalarType),
    Map(MapType),
    Sequence,
}

/// Guarded scalar content projected by the executed-output bridge.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ScalarValueDispatch {
    arms: Vec<(Predicate, ScalarContent)>,
}

/// Borrowed contents of an executed scalar projection.
#[derive(Clone, Copy)]
pub(crate) struct ContentView<'a> {
    dispatch: &'a ScalarValueDispatch,
}

impl<'a> ContentView<'a> {
    pub(crate) fn arms(self) -> impl Iterator<Item = (&'a Predicate, &'a ScalarContent)> {
        let Self { dispatch } = self;
        let ScalarValueDispatch { arms } = dispatch;
        arms.iter().map(|(condition, content)| (condition, content))
    }
}

impl ScalarValueDispatch {
    pub(crate) fn content(&self) -> Option<ContentView<'_>> {
        let Self { arms } = self;
        (!arms.is_empty()).then_some(ContentView { dispatch: self })
    }

    pub(crate) fn bind_content(arms: Vec<(Predicate, ScalarContent)>, _complete: bool) -> Self {
        // Frozen-value coverage owns completeness; this projection carries known content.
        Self { arms }
    }
}

pub(crate) const MAX_SCALAR_DISPATCH_STATES: usize = 128;

#[cfg(test)]
#[path = "../tests/runtime_execution.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct ValueAlternative {
    condition: Predicate,
    value: FrozenValue,
    coverage_exact: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ReadCoverage {
    ExactPath,
    UnknownRegion,
    /// An executed fallback accepts an empty or nil input.
    DefaultFallback,
    /// An executed root rewrite installs a fallback merge result.
    RootMergeFallback,
    /// An opaque installed values map leaves its input key domain unresolved.
    OpaqueValuesRoot,
    /// A derived rendered value retains only its input influences.
    SerializedInfluence,
    /// An input receiver of an executed, operation-compatible member access.
    MemberHost {
        allows_nil: bool,
    },
    MapArgument {
        allows_nil: bool,
    },
}

impl ReadCoverage {
    fn is_requirement(self) -> bool {
        matches!(self, Self::MemberHost { .. } | Self::MapArgument { .. })
    }
}

#[derive(Default)]
struct ExitBuffer {
    exits: Vec<Exit>,
    summarized: bool,
}

struct Execution {
    exits: Vec<Exit>,
}
struct CallOutcome {
    execution: Execution,
}
struct CompletedExecution {
    invocation: Invocation,
    execution: Execution,
    reconverge_helper: bool,
    values_fallback_source: Option<crate::ValuesDefaultSource>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExecutedInvocationRecord {
    ordinal: usize,
    invocation: u64,
    program: u64,
    site: u64,
    function: String,
    values_fallback: Option<Rc<ExecutedValuesFallback>>,
    condition: output::RuntimeCondition,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExecutedValuesFallback {
    result: BTreeMap<ObjectId, SnapshotId>,
    source: crate::ValuesDefaultSource,
}
#[derive(Default)]
struct StateBuffer {
    exits: ExitBuffer,
}

#[cfg(test)]
#[path = "../tests/runtime_join_output.rs"]
mod join_output_tests;

#[cfg(test)]
#[path = "../tests/runtime_member_hosts.rs"]
mod member_host_tests;

#[cfg(test)]
#[path = "../tests/runtime_span_text.rs"]
mod span_text_tests;

const MAX_EXECUTION_ALTERNATIVES: usize = 4096;

#[cfg(test)]
#[path = "../tests/runtime_hosts.rs"]
mod host_tests;

#[cfg(test)]
#[path = "../tests/runtime_delta_joins.rs"]
mod delta_join_tests;

#[cfg(test)]
#[path = "../tests/runtime_relationship_join.rs"]
mod relationship_join_tests;
