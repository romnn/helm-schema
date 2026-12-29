use super::scalar_value::ScalarContent;
use super::{
    Coverage, Datum, Field, FrozenTest, FrozenValue, Leaf, ObjectData, ScalarType, State, Value,
    ValueNode,
};
use crate::losses::lost;
use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Guard, GuardValue, Predicate, ValuesPath};
use std::collections::BTreeSet;
use std::rc::Rc;

#[derive(Clone, Copy)]
pub(super) enum RequirementKind {
    Selector,
    StringIndex,
    IntIndex {
        index: usize,
    },
    MapArgument {
        allows_nil: bool,
    },
    Range {
        allow_integer: bool,
    },
    Length,
    Required,
    StrictArgument {
        kind: super::kinds::GoType,
        allows_nil: bool,
    },
    NullableSliceArgument,
    KnownAny,
    OpaqueBlockText,
    ComparisonFailure,
}

/// The loss that left a value without lineage: none for a choice, an input or a reference to a
/// known object.
fn leaf_loss(value: &Value) -> Option<&'static crate::losses::Lost> {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: _,
                    target: Some(_),
                },
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            origin.identity.is_none().then_some(origin.lost).flatten()
        }
    }
}

/// Names `read` on the arms of a member that lost their lineage and reports each arm's loss
/// there: the loss of the value it was read from, else its own. A member of the values root is
/// named but not reported, since reaching the root is no loss of its own; an arm another value
/// shares keeps its allocation unchanged.
fn named_read(
    mut member: Value,
    read: &ValuesPath,
    parent: Option<&'static crate::losses::Lost>,
) -> Value {
    let reported = read.segments().next().is_some();
    name_arms(&mut member, read, parent, reported, &mut 64);
    member
}

fn name_arms(
    value: &mut Value,
    read: &ValuesPath,
    parent: Option<&'static crate::losses::Lost>,
    reported: bool,
    remaining: &mut u32,
) {
    if *remaining == 0 {
        return;
    }
    *remaining -= 1;
    match Rc::get_mut(&mut value.node) {
        Some(ValueNode::Leaf(Leaf { datum: _, origin })) => {
            if origin.identity.is_none() && !origin.influences.is_empty() {
                let lost = parent.or(origin.lost).unwrap_or(lost!(flat FieldAccess));
                if reported {
                    crate::losses::record(lost, [read]);
                }
                origin.lost = Some(lost);
                origin.read = Some(read.clone());
            }
        }
        Some(ValueNode::Select {
            decision: _,
            yes,
            no,
        }) => {
            name_arms(yes, read, parent, reported, remaining);
            name_arms(no, read, parent, reported, remaining);
        }
        None if reported => report_arms(value, read, parent, remaining),
        None => {}
    }
}

/// [`name_arms`] for a shared member: reports each arm's loss without naming it.
fn report_arms(
    value: &Value,
    read: &ValuesPath,
    parent: Option<&'static crate::losses::Lost>,
    remaining: &mut u32,
) {
    if *remaining == 0 {
        return;
    }
    *remaining -= 1;
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            if origin.identity.is_none() && !origin.influences.is_empty() {
                let lost = parent.or(origin.lost).unwrap_or(lost!(flat FieldAccess));
                crate::losses::record(lost, [read]);
            }
        }
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            report_arms(yes, read, parent, remaining);
            report_arms(no, read, parent, remaining);
        }
    }
}

impl RequirementKind {
    /// Whether this requirement's outcome on a value of runtime type `go_type` depends on what
    /// the value's inputs hold: use evidence always does, a type demand only while the type is
    /// unknown, and a demand without a domain never.
    fn reads_inputs(self, go_type: super::kinds::GoType) -> bool {
        match self {
            Self::KnownAny | Self::OpaqueBlockText => true,
            Self::ComparisonFailure
            | Self::StrictArgument {
                kind: super::kinds::GoType::Unknown,
                allows_nil: _,
            } => false,
            Self::Selector
            | Self::StringIndex
            | Self::IntIndex { index: _ }
            | Self::MapArgument { allows_nil: _ }
            | Self::Range { allow_integer: _ }
            | Self::Length
            | Self::Required
            | Self::StrictArgument {
                kind: _,
                allows_nil: _,
            }
            | Self::NullableSliceArgument => go_type == super::kinds::GoType::Unknown,
        }
    }
}

struct KnownInputObject {
    object: super::ObjectId,
    storage: Rc<super::ObjectVersion>,
}

enum InputRoot<'value> {
    Value(&'value Value),
    Object(KnownInputObject),
}

impl Value {
    /// Adds `inputs` as influences without lineage, erased by `lost` unless an earlier loss did.
    pub(super) fn with_influences(
        mut self,
        inputs: BTreeSet<ValuesPath>,
        lost: &'static crate::losses::Lost,
    ) -> Self {
        if let ValueNode::Leaf(Leaf { datum, origin }) = Rc::make_mut(&mut self.node) {
            if !inputs.is_empty() {
                origin.lost.get_or_insert(lost);
                if let Datum::Text(text) = datum {
                    text.mark_extra_influences();
                }
            }
            origin.influences.extend(inputs);
        }
        self
    }

    pub(super) fn literal(value: GuardValue) -> Self {
        let kind = match &value {
            GuardValue::String(_) => ScalarType::String,
            GuardValue::Bool(_) => ScalarType::Bool,
            GuardValue::Int(_) => ScalarType::Int,
            GuardValue::Float(_) => ScalarType::Float64,
            GuardValue::Null => ScalarType::Nil,
        };
        Self::scalar(kind, Some(ScalarContent::Literal(value)))
    }
    pub(super) fn nil() -> Self {
        Self::literal(GuardValue::Null)
    }
    pub(super) fn invalid() -> Self {
        Self::invalid_with_origin(super::Origin::default())
    }

    fn invalid_with_origin(origin: super::Origin) -> Self {
        Self {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Scalar {
                    go_type: ScalarType::Invalid,
                    content: Some(ScalarContent::Literal(GuardValue::Null)),
                },
                origin,
            })),
        }
    }
    pub(super) fn is_invalid(&self) -> bool {
        matches!(
            self.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Scalar {
                    go_type: ScalarType::Invalid,
                    content: _
                },
                origin: _,
            })
        )
    }
    pub(super) fn input(path: ValuesPath) -> Self {
        Self {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved,
                    aliases: super::Reach::Top,
                }),
                origin: super::Origin {
                    derivation: None,
                    identity: Some(path),
                    influences: BTreeSet::new(),
                    lost: None,
                    read: None,
                },
            })),
        }
    }
    pub(super) fn identity(&self) -> Option<&ValuesPath> {
        match self.node.as_ref() {
            ValueNode::Leaf(Leaf { datum: _, origin }) => origin.identity.as_ref(),
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }
    pub(super) fn constant(&self) -> Option<&GuardValue> {
        match self.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Scalar {
                        go_type: _,
                        content,
                    },
                origin: _,
            }) => match content {
                Some(ScalarContent::Literal(value)) => Some(value),
                Some(
                    ScalarContent::Identity(_)
                    | ScalarContent::RangeKey(_)
                    | ScalarContent::StringDomain {
                        pattern: _,
                        min_bytes: _,
                        max_bytes: _,
                    },
                )
                | None => None,
            },
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => match text.0.as_ref() {
                super::text::TextTerm::Resolved { term: _, literal } => Some(literal),
                super::text::TextTerm::Json {
                    value: _,
                    pretty: _,
                    escape_html: _,
                    literal,
                } => literal.as_ref(),
                super::text::TextTerm::Yaml {
                    value: _,
                    pretty: _,
                }
                | super::text::TextTerm::Tpl {
                    source: _,
                    result: _,
                }
                | super::text::TextTerm::Indent {
                    value: _,
                    width: _,
                    newline: _,
                }
                | super::text::TextTerm::Capture {
                    graph: _,
                    strip_marker: _,
                }
                | super::text::TextTerm::Quote { value: _ }
                | super::text::TextTerm::Encoded {
                    value: _,
                    alphabet: _,
                } => None,
            },
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map { view: _, target: _ }
                    | Datum::Sequence(_)
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
                    | Datum::Unknown(_),
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::direct_input_inventory"
    )]
    pub(super) fn inputs(&self) -> BTreeSet<ValuesPath> {
        // These leaves have no value children in the direct provenance walk.
        if let ValueNode::Leaf(Leaf { datum, origin }) = self.node.as_ref()
            && matches!(
                datum,
                Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _
                    }
                    | Datum::Map { view: _, target: _ }
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _
                    }
                    | Datum::Unknown(_)
                    | Datum::Sequence(super::InterfaceSequence {
                        storage: None,
                        start: _,
                        length: _,
                        capacity: _,
                    })
            )
        {
            let super::Origin {
                derivation: _,
                identity,
                influences,
                lost: _,
                read: _,
            } = origin;
            let mut inputs = influences.clone();
            inputs.extend(identity.iter().cloned());
            return inputs;
        }
        let mut inputs = BTreeSet::new();
        let mut pending = vec![self];
        let mut seen = AHashSet::new();
        while let Some(value) = pending.pop() {
            if !seen.insert(Rc::as_ptr(&value.node)) {
                continue;
            }
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    pending.push(yes);
                    pending.push(no);
                }
                ValueNode::Leaf(Leaf { datum, origin }) => {
                    inputs.extend(origin.influences.iter().cloned());
                    inputs.extend(origin.identity.iter().cloned());
                    match datum {
                        Datum::Sequence(super::InterfaceSequence {
                            storage,
                            start: _,
                            length: _,
                            capacity: _,
                        }) => {
                            if let Some(items) = storage {
                                pending.extend(items.iter());
                            }
                        }
                        Datum::Text(_)
                        | Datum::Scalar {
                            go_type: _,
                            content: _,
                        }
                        | Datum::Map { view: _, target: _ }
                        | Datum::Strings(_)
                        | Datum::Slot {
                            backing: _,
                            index: _,
                        }
                        | Datum::Unknown(_) => {}
                    }
                }
            }
        }
        inputs
    }
    /// An unknown value influenced by `inputs`, whose lineage `lost` erased.
    pub(super) fn influenced(
        inputs: BTreeSet<ValuesPath>,
        lost: &'static crate::losses::Lost,
    ) -> Self {
        Self {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved,
                    aliases: super::Reach::Top,
                }),
                origin: super::Origin {
                    lost: (!inputs.is_empty()).then_some(lost),
                    read: None,
                    derivation: None,
                    identity: None,
                    influences: inputs,
                },
            })),
        }
    }
}

impl State {
    pub(super) fn record_value_read(&mut self, value: &Value, coverage: super::ReadCoverage) {
        let inputs = self.heap.freeze(value).inputs();
        if inputs.is_empty() {
            return;
        }
        let (condition, validity) = self.read_condition(|| inputs.clone());
        self.record_inputs_under(inputs, coverage, &condition, validity.as_ref());
    }

    fn read_condition(
        &self,
        subjects: impl FnOnce() -> BTreeSet<ValuesPath>,
    ) -> (Predicate, Option<helm_schema_core::Validity>) {
        let reached = self.path_predicate();
        let validity = self.validity_reading(&reached, subjects);
        (reached, validity)
    }

    #[tracing::instrument(skip_all, level = "debug", target = "helm_schema_ir::value::read_work")]
    fn record_inputs_under(
        &mut self,
        inputs: BTreeSet<ValuesPath>,
        coverage: super::ReadCoverage,
        condition: &Predicate,
        validity: Option<&helm_schema_core::Validity>,
    ) {
        let paths: Vec<ValuesPath> = inputs
            .into_iter()
            .filter(|path| {
                // A summarized member read does not prove a visit or a non-null collection.
                // The collection read owns authoring openness; member obligations own narrowing.
                !(coverage == super::ReadCoverage::ExactPath
                    && path.segments().any(|segment| segment.literal().is_none()))
            })
            .collect();
        self.reads
            .insert_batch(paths, coverage, condition, validity);
    }

    pub(super) fn record_field_read(&mut self, value: &Value, key: &str) {
        let value = self.consumed_for_field(value, key);
        self.record_consumed_field_read(&value, key);
    }

    fn record_consumed_field_read(&mut self, value: &Value, key: &str) {
        if key.is_empty() {
            self.record_container_read(value);
            return;
        }
        if matches!(
            self.lookup_consumed_field(value, key),
            Some(Field::Present(_) | Field::Absent)
        ) {
            return;
        }
        if let Some(path) = self.untouched_consumed_child_identity(value, key) {
            self.record_value_read(&Value::input(path), super::ReadCoverage::ExactPath);
        } else {
            self.name_values_key(value, key);
        }
    }

    /// Names `key` as read from every chart's `.Values` that `value`, whose own contents nothing
    /// knows, may be. A key no read names is refused as undeclared.
    fn name_values_key(&mut self, value: &Value, key: &str) {
        if value.identity().is_some() {
            return;
        }
        let reach = super::heap::values_reach([value]);
        let read: BTreeSet<ValuesPath> = {
            let roots = self.heap.arena.instance_objects.borrow();
            let inputs = self.heap.arena.input_objects.borrow();
            roots
                .values()
                .filter(|root| {
                    let map = inputs.get(*root).map(|backing| &backing.object);
                    match &reach {
                        // Nothing records what the value may be. Before an unknown writer runs,
                        // only values that name the map hold it.
                        super::Reach::Top => map
                            .and_then(|map| self.heap.version.object(map))
                            .is_some_and(|object| {
                                !matches!(
                                    object.data,
                                    ObjectData::Map {
                                        fields: _,
                                        remainder: super::Remainder::Input,
                                    }
                                )
                            }),
                        super::Reach::Bounded(reach) => {
                            reach.inputs.contains(*root)
                                || map.is_some_and(|map| reach.objects.contains(map))
                        }
                    }
                })
                .map(|root| {
                    let mut path = root.clone();
                    path.push(key);
                    path
                })
                .collect()
        };
        if read.is_empty() {
            return;
        }
        let (condition, validity) = self.read_condition(|| read.clone());
        self.record_inputs_under(
            read,
            super::ReadCoverage::ExactPath,
            &condition,
            validity.as_ref(),
        );
    }

    pub(super) fn record_container_read(&mut self, value: &Value) {
        let consumed = self.consumed_contents(value);
        if matches!(
            self.heap.freeze(&consumed).go_type(),
            super::kinds::GoType::Map | super::kinds::GoType::Slice | super::kinds::GoType::Unknown
        ) {
            self.record_value_read(&consumed, super::ReadCoverage::UnknownRegion);
        }
    }

    #[tracing::instrument(skip_all)]
    pub(super) fn record_invocation_reads(&mut self, invocation: &super::Invocation) {
        use crate::function_semantics::InputRead;
        let semantics = invocation.callee.semantics();
        let receiver = match &invocation.callee {
            super::Callee::Function(_) => None,
            super::Callee::Method {
                receiver,
                descriptor: _,
            } => Some(receiver),
        };
        let inputs: BTreeSet<_> = receiver
            .into_iter()
            .chain(invocation.operands.iter().map(|operand| &operand.value))
            .flat_map(|value| self.heap.freeze(value).inputs())
            .collect();
        let condition = (!inputs.is_empty()).then(|| self.read_condition(|| inputs.clone()));
        if let Some((condition, validity)) = &condition {
            self.record_inputs_under(
                inputs,
                super::ReadCoverage::ExactPath,
                condition,
                validity.as_ref(),
            );
        }
        self.record_root_fallback_read(invocation);
        if semantics.heap_effect != crate::function_semantics::HeapEffect::ReadOnly
            && self.has_pending_values_fallback()
        {
            // A nested alias may change without changing the returned map's own revision.
            // Keep completed invocation history but expire pending install correlations.
            for record in &mut self.invocations {
                record.values_fallback = None;
            }
        }
        if let Some((condition, validity)) = &condition {
            self.record_default_fallback_reads(invocation, condition, validity.as_ref());
        }
        match semantics.input_read {
            InputRead::Value => {}
            InputRead::Contents => {
                if let Some(receiver) = receiver {
                    self.record_container_read(receiver);
                }
                for operand in &invocation.operands {
                    self.record_container_read(&operand.value);
                }
            }
            InputRead::Keyed => {
                if invocation
                    .operands
                    .iter()
                    .skip(1)
                    .any(|operand| !matches!(operand.value.constant(), Some(GuardValue::String(key)) if !key.is_empty()))
                    && let Some(operand) = invocation.operands.first()
                {
                    self.record_value_read(&operand.value, super::ReadCoverage::UnknownRegion);
                }
            }
        }
    }

    pub(super) fn values_install<'a>(
        &self,
        invocation: &'a super::Invocation,
    ) -> Option<(&'a super::ObjectId, &'a super::Operand)> {
        if invocation.callee.function_name() != Some("set") {
            return None;
        }
        let [target, key, installed] = invocation.operands.as_slice() else {
            return None;
        };
        if !matches!(key.value.constant(), Some(GuardValue::String(key)) if key == "Values") {
            return None;
        }
        // The first frame's dot retains the document context even when `$` is rebound.
        // Helper-local contexts must not withdraw the original document's key closure.
        let original_root = self.frames.first()?.dot.as_ref()?;
        let object = map_object_id(&target.value)?;
        (map_object_id(original_root)? == object).then_some((object, installed))
    }

    fn record_root_fallback_read(&mut self, invocation: &super::Invocation) {
        let Some((target_object, installed)) = self.values_install(invocation) else {
            return;
        };
        let opaque_unknown = matches!(
            installed.value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved | super::TypeCoverage::Map(_),
                    aliases: _,
                }),
                origin: super::Origin {
                    derivation: _,
                    identity: None,
                    influences: _,
                    lost: _,
                    read: _,
                },
            })
        );
        let opaque_map = map_object_id(&installed.value)
            .and_then(|object| self.heap.version.object(object))
            .is_some_and(|object| {
                matches!(
                    &object.data,
                    ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    } | ObjectData::Map {
                        fields: _,
                        remainder: super::Remainder::Open
                            | super::Remainder::Decoded {
                                decoder: _,
                                source: _,
                            },
                    }
                )
            });
        if opaque_unknown || opaque_map {
            for path in self.heap.freeze(&installed.value).inputs() {
                let (condition, validity) = self.read_condition(|| BTreeSet::from([path.clone()]));
                self.reads.insert(super::RuntimeRead {
                    coverage: super::ReadCoverage::OpaqueValuesRoot,
                    path,
                    condition,
                    validity,
                });
            }
        }
        let Some(installed_object) = map_object_id(&installed.value) else {
            return;
        };
        if !self.calls.is_empty() || self.read_root().and_then(map_object_id) != Some(target_object)
        {
            return;
        }
        let sources = self
            .invocations
            .iter()
            .filter_map(|record| record.values_fallback.as_ref())
            .filter(|fallback| {
                fallback
                    .result
                    .get(installed_object)
                    .is_some_and(|revision| {
                        self.heap
                            .version
                            .object(installed_object)
                            .is_some_and(|object| &object.revision == revision)
                    })
            })
            .map(|fallback| fallback.source.source_path.clone())
            .collect::<BTreeSet<_>>();
        for path in sources {
            let (condition, validity) = self.read_condition(|| BTreeSet::from([path.clone()]));
            self.reads.insert(super::RuntimeRead {
                coverage: super::ReadCoverage::RootMergeFallback,
                path,
                condition,
                validity,
            });
        }
    }

    #[tracing::instrument(skip_all, fields(records = self.invocations.len()))]
    fn has_pending_values_fallback(&self) -> bool {
        for index in (0..self.invocations.len()).rev() {
            let Some(record) = self.invocations.get(index) else {
                continue;
            };
            if record.values_fallback.is_some() {
                return true;
            }
            // A joined or incomplete history cannot make a branch-local writer a barrier.
            // Shared ambient identity proves the expiry happened on this continuation.
            if self.invocation_records_complete
                && record.condition.shares_ambient(&self.active)
                && crate::function_semantics::function_semantics(&record.function).heap_effect
                    == crate::function_semantics::HeapEffect::Operands
            {
                return false;
            }
        }
        false
    }

    #[tracing::instrument(skip_all, level = "debug", target = "helm_schema_ir::value::read_work")]
    fn record_default_fallback_reads(
        &mut self,
        invocation: &super::Invocation,
        condition: &Predicate,
        validity: Option<&helm_schema_core::Validity>,
    ) {
        let fallback_operands = match invocation.callee.function_name() {
            Some("default") => invocation.operands.get(1..2).unwrap_or(&[]),
            Some("coalesce") => invocation
                .operands
                .get(..invocation.operands.len().saturating_sub(1))
                .unwrap_or(&[]),
            Some(_) | None => return,
        };
        for operand in fallback_operands {
            if let Some(path) = operand.value.identity() {
                self.reads.insert(super::RuntimeRead {
                    coverage: super::ReadCoverage::DefaultFallback,
                    path: path.clone(),
                    condition: condition.clone(),
                    validity: validity.cloned(),
                });
            }
        }
    }

    /// Whether [`Self::path_predicate`] normalizes to `false`, decided through the analysis-wide
    /// predicate memo.
    pub(super) fn path_is_infeasible(&self) -> bool {
        self.heap.arena.path_guard(&self.active).is_impossible()
            || !self
                .heap
                .arena
                .predicate_memo
                .may_be_true(self.active.feasible_predicate())
    }

    #[tracing::instrument(skip_all, level = "debug", target = "helm_schema_ir::value::read_work")]
    pub(super) fn path_predicate(&self) -> Predicate {
        if self.heap.arena.path_guard(&self.active).is_impossible() {
            return Predicate::False;
        }
        self.active.exported_predicate()
    }

    /// The analysis validity a fact recorded here is claimed under (ADR 0072 §2): the heads of
    /// the chart instances whose objects an earlier unknown effect may have written.
    pub(super) fn fact_validity(&self) -> Option<helm_schema_core::Validity> {
        if self.validity.is_empty() {
            return None;
        }
        self.heap.arena.validity_of(&self.validity, |_| true)
    }

    /// The analysis validity of the executing chart instance and its enclosing ancestors.
    pub(super) fn instance_validity(&self) -> Option<helm_schema_core::Validity> {
        if self.validity.is_empty() {
            return None;
        }
        if !self.validity.has_instance_scopes() {
            return self.heap.arena.validity_of(&self.validity, |_| true);
        }
        let instance = super::operations::executing_values_path(self);
        self.heap
            .arena
            .validity_for_instance(&self.validity, instance.as_ref())
    }

    /// The analysis validity of a fact claimed under `condition` whose subject reads `path`.
    pub(super) fn validity_reading_path(
        &self,
        condition: &Predicate,
        path: &ValuesPath,
    ) -> Option<helm_schema_core::Validity> {
        self.validity_reading(condition, || BTreeSet::from([path.clone()]))
    }

    /// The analysis validity of a fact claimed under `condition` whose subject only inspects the
    /// interior (emptiness/truthiness or top-level keys, not descendants) of `path`.
    pub(super) fn validity_reading_interior_path(
        &self,
        condition: &Predicate,
        path: &ValuesPath,
    ) -> Option<helm_schema_core::Validity> {
        if self.validity.is_empty() {
            return None;
        }
        if !self.validity.has_instance_scopes() {
            return self.heap.arena.validity_of(&self.validity, |_| true);
        }
        let instance = super::operations::executing_values_path(self);
        self.heap
            .arena
            .validity_reading_predicate_and_interior_path(
                &self.validity,
                condition,
                path,
                instance.as_ref(),
            )
    }

    /// The analysis validity of a fact claimed under `condition` whose subject only inspects the
    /// header (type, presence, or scalar value) of `path`.
    pub(super) fn validity_reading_header_path(
        &self,
        condition: &Predicate,
        path: &ValuesPath,
    ) -> Option<helm_schema_core::Validity> {
        if self.validity.is_empty() {
            return None;
        }
        if !self.validity.has_instance_scopes() {
            return self.heap.arena.validity_of(&self.validity, |_| true);
        }
        let instance = super::operations::executing_values_path(self);
        self.heap.arena.validity_reading_predicate_and_header_path(
            &self.validity,
            condition,
            path,
            instance.as_ref(),
        )
    }

    /// The analysis validity of a fact claimed under `condition` whose subject reads the
    /// paths `subjects` returns, resolved against `heads`.
    pub(super) fn validity_reading_heads(
        &self,
        heads: &super::validity::Heads,
        condition: &Predicate,
        subjects: impl FnOnce() -> BTreeSet<ValuesPath>,
    ) -> Option<helm_schema_core::Validity> {
        if heads.is_empty() {
            return None;
        }
        if !heads.has_instance_scopes() {
            return self.heap.arena.validity_of(heads, |_| true);
        }
        let subjects = subjects();
        let instance = super::operations::executing_values_path(self);
        self.heap.arena.validity_reading_predicate_and_paths(
            heads,
            condition,
            &subjects,
            instance.as_ref(),
        )
    }

    /// The analysis validity of a fact claimed under `condition` whose subject renders `value`,
    /// pruning branches unreachable under `condition` or refuted by root validity and re-guarding
    /// conditionally read subchart scopes.
    pub(super) fn validity_reading_frozen(
        &self,
        condition: &Predicate,
        value: &FrozenValue,
    ) -> Option<helm_schema_core::Validity> {
        if self.validity.is_empty() {
            return None;
        }
        if !self.validity.has_instance_scopes() {
            return self.heap.arena.validity_of(&self.validity, |_| true);
        }
        let instance = super::operations::executing_values_path(self);
        let mut cache = super::validity::ScopeMaskCache::new(
            &self.heap.arena,
            &self.validity,
            instance.as_ref(),
        );
        let cond_summary = cache.predicate_summary(condition);
        let val_summary = cache.frozen_summary(value);
        let combined = cond_summary.join(val_summary);
        if !combined.any_read {
            return self.heap.arena.validity_for_zero_reads(&self.validity);
        }
        let shared_mask = cache.shared_global_mask();
        let uncond_mask = cache.root_mask() | cond_summary.unconditional_mask(shared_mask);
        if !cond_summary.overflow
            && !cond_summary.has_conditional_shared_global(shared_mask)
            && !val_summary.has_unselected_scope(uncond_mask)
        {
            return self
                .heap
                .arena
                .validity_for_scope_mask(&self.validity, uncond_mask);
        }
        match value.value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin,
            }) if !text.has_extra_influences() && origin.identity.is_none() => {}
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) => {
                if !combined.overflow && !combined.has_conditional_shared_global(shared_mask) {
                    return cache.resolve_unconditional(combined);
                }
                if combined.overflow {
                    let inputs = value.inputs();
                    return self.heap.arena.validity_reading_predicate_and_paths(
                        &self.validity,
                        condition,
                        &inputs,
                        instance.as_ref(),
                    );
                }
            }
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => {}
        }
        let refuter = self.heap.arena.root_validity_refuter(&self.validity);
        let mut collector = super::validity::ConditionalInputCollector::new(
            &self.heap.arena,
            condition,
            &refuter,
            &mut cache,
        );
        collector.record_unconditional_predicate(condition);
        collector.collect_frozen(value, &Predicate::True);
        let reads = collector.finish();
        self.heap
            .arena
            .validity_reading_conditional(&self.validity, &reads, instance.as_ref())
    }

    /// The analysis validity of a fact claimed under `condition` whose subject reads the
    /// paths `subjects` returns.
    pub(super) fn validity_reading(
        &self,
        condition: &Predicate,
        subjects: impl FnOnce() -> BTreeSet<ValuesPath>,
    ) -> Option<helm_schema_core::Validity> {
        self.validity_reading_heads(&self.validity, condition, subjects)
    }

    /// [`Self::path_predicate`] conjoined with [`Self::validity_reading_path`] for `path`.
    pub(super) fn fact_predicate_for(&self, path: &ValuesPath) -> Predicate {
        let condition = self.path_predicate();
        let validity = self.validity_reading_path(&condition, path);
        super::validity::conjoin(condition, validity.as_ref())
    }

    /// Where this point is reached: every branch and survival.
    pub(super) fn feasible_path_predicate(&self) -> Predicate {
        if self.heap.arena.path_guard(&self.active).is_impossible() {
            return Predicate::False;
        }
        self.active.feasible_predicate()
    }
    pub(super) fn consumed(&self, value: &Value) -> Value {
        let mut enclosing = Vec::new();
        self.consumed_view(value, &mut enclosing, |_| false)
    }

    fn consumed_under(&self, value: &Value, enclosing: &mut Vec<(Rc<FrozenTest>, bool)>) -> Value {
        self.consumed_view(value, enclosing, |_| false)
    }

    fn consumed_for_field(&self, value: &Value, key: &str) -> Value {
        let mut enclosing = Vec::new();
        self.consumed_for_field_under(value, key, &mut enclosing)
    }

    fn consumed_for_field_under(
        &self,
        value: &Value,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        self.consumed_view(value, enclosing, |path| {
            if !path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
            {
                return false;
            }
            let mut field = path.clone();
            field.push(key);
            self.heap
                .version
                .member_input_may_be_written(&field, super::heap_snapshot::MemberRead::Slot)
        })
    }

    pub(super) fn consumed_contents(&self, value: &Value) -> Value {
        let mut enclosing = Vec::new();
        self.consumed_view(value, &mut enclosing, |path| {
            self.heap
                .version
                .member_input_may_be_written(path, super::heap_snapshot::MemberRead::Contents)
        })
    }

    fn consumed_view(
        &self,
        value: &Value,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        may_be_written: impl Fn(&ValuesPath) -> bool + Copy,
    ) -> Value {
        let value = self.heap.version.consume(value);
        let guard = self.heap.arena.path_guard(&self.active);
        let outcome = |test: &FrozenTest| {
            self.active
                .selected(test)
                .or_else(|| guard.implies_test(test))
        };
        let value = value.restricted(&outcome);
        let backed = self.input_backing_view(&value, &guard, enclosing, may_be_written);
        if Rc::ptr_eq(&value.node, &backed.node) {
            value
        } else {
            backed.restricted(&outcome)
        }
    }

    fn input_backing_view(
        &self,
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        may_be_written: impl Fn(&ValuesPath) -> bool + Copy,
    ) -> Value {
        if matches!(value.node.as_ref(), ValueNode::Select { .. }) {
            let mut memo = AHashMap::new();
            return self
                .input_backing_view_memo(value, guard, enclosing, may_be_written, &mut memo)
                .0;
        }
        self.input_backing_view_leaf(value, guard, enclosing, may_be_written)
            .0
    }

    fn input_backing_view_memo(
        &self,
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        may_be_written: impl Fn(&ValuesPath) -> bool + Copy,
        memo: &mut AHashMap<*const ValueNode, Value>,
    ) -> (Value, bool) {
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                let key = Rc::as_ptr(&value.node);
                if let Some(cached) = memo.get(&key) {
                    return (cached.clone(), false);
                }
                let track_enclosing = self.heap.arena.widened_input.get();
                if track_enclosing {
                    enclosing.push((Rc::clone(decision), true));
                }
                let (backed_yes, yes_dep) =
                    self.input_backing_view_memo(yes, guard, enclosing, may_be_written, memo);
                if track_enclosing {
                    enclosing.pop();
                    enclosing.push((Rc::clone(decision), false));
                }
                let (backed_no, no_dep) =
                    self.input_backing_view_memo(no, guard, enclosing, may_be_written, memo);
                if track_enclosing {
                    enclosing.pop();
                }
                let result = if Rc::ptr_eq(&yes.node, &backed_yes.node)
                    && Rc::ptr_eq(&no.node, &backed_no.node)
                {
                    value.clone()
                } else {
                    Value::select(Rc::clone(decision), backed_yes, backed_no)
                };
                let depends_on_enclosing = yes_dep || no_dep;
                if !depends_on_enclosing {
                    memo.insert(key, result.clone());
                }
                (result, depends_on_enclosing)
            }
            ValueNode::Leaf(_) => {
                self.input_backing_view_leaf(value, guard, enclosing, may_be_written)
            }
        }
    }

    fn input_backing_view_leaf(
        &self,
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        may_be_written: impl Fn(&ValuesPath) -> bool + Copy,
    ) -> (Value, bool) {
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Map { view, target },
                origin,
            }) => {
                if origin.identity.as_ref().is_some_and(may_be_written)
                    || target.as_ref().is_some_and(|id| {
                        self.heap
                            .version
                            .input_paths
                            .original_paths(id)
                            .iter()
                            .any(may_be_written)
                    })
                {
                    return (
                        Value::influenced(value.inputs(), lost!(flat FieldAccess)),
                        false,
                    );
                }
                if origin.identity.is_none() {
                    return (value.clone(), false);
                }
                (
                    Value {
                        node: Rc::new(ValueNode::Leaf(Leaf {
                            datum: Datum::Map {
                                view: *view,
                                target: target.clone(),
                            },
                            origin: super::Origin {
                                lost: Some(lost!(flat FieldAccess)),
                                read: None,
                                derivation: None,
                                identity: None,
                                influences: value.inputs(),
                            },
                        })),
                    },
                    false,
                )
            }
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(unknown),
                origin,
            }) => self.unknown_input_backing_view(
                value,
                unknown,
                origin,
                guard,
                enclosing,
                may_be_written,
            ),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => (value.clone(), false),
        }
    }

    fn unknown_input_backing_view(
        &self,
        value: &Value,
        unknown: &super::UnknownValue,
        origin: &super::Origin,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        may_be_written: impl Fn(&ValuesPath) -> bool,
    ) -> (Value, bool) {
        let super::UnknownValue { types, aliases } = unknown;
        let Some(path) = &origin.identity else {
            return (value.clone(), false);
        };
        if may_be_written(path) {
            return (
                Value::influenced(value.inputs(), lost!(flat FieldAccess)),
                false,
            );
        }
        if matches!(
            types,
            super::TypeCoverage::InputNonMap
                | super::TypeCoverage::Sequence
                | super::TypeCoverage::Scalar(_)
        ) {
            return (value.clone(), false);
        }
        let backing = self.heap.arena.input_objects.borrow().get(path).cloned();
        let Some(backing) =
            backing.filter(|backing| self.heap.version.has_allocated_object(&backing.object))
        else {
            if self.heap.arena.widened_input.get() {
                let mut map_wrap: Option<(Rc<FrozenTest>, Value)> = None;
                let mut wrap_widened = |widened: Value| match types {
                    super::TypeCoverage::Map(_) => widened,
                    super::TypeCoverage::Unresolved => {
                        let (map_type, nonmap) = map_wrap.get_or_insert_with(|| {
                            let map_type = self.input_decision(helm_schema_core::Guard::TypeIs {
                                path: path.clone(),
                                schema_type: "object".to_owned(),
                            });
                            let nonmap = Value {
                                node: Rc::new(ValueNode::Leaf(Leaf {
                                    datum: Datum::Unknown(super::UnknownValue {
                                        types: super::TypeCoverage::InputNonMap,
                                        aliases: aliases.clone(),
                                    }),
                                    origin: origin.clone(),
                                })),
                            };
                            (map_type, nonmap)
                        });
                        Value::select(Rc::clone(map_type), widened, nonmap.clone())
                    }
                    super::TypeCoverage::InputNonMap
                    | super::TypeCoverage::Sequence
                    | super::TypeCoverage::Scalar(_) => value.clone(),
                };
                if let Some((widened, used_enclosing)) =
                    self.widened_input_ancestor(path, value, guard, enclosing, &mut wrap_widened)
                {
                    return (widened, used_enclosing);
                }
            }
            return (value.clone(), false);
        };
        let map = Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Map {
                    view: super::MapType::Interface,
                    target: Some(backing.object),
                },
                origin: super::Origin {
                    lost: Some(lost!(flat FieldAccess)),
                    read: None,
                    derivation: None,
                    identity: None,
                    influences: value.inputs(),
                },
            })),
        };
        let backed = match types {
            super::TypeCoverage::Map(_) => map,
            super::TypeCoverage::Unresolved => {
                let nonmap = Value {
                    node: Rc::new(ValueNode::Leaf(Leaf {
                        datum: Datum::Unknown(super::UnknownValue {
                            types: super::TypeCoverage::InputNonMap,
                            aliases: aliases.clone(),
                        }),
                        origin: origin.clone(),
                    })),
                };
                Value::select(backing.map_type, map, nonmap)
            }
            super::TypeCoverage::InputNonMap
            | super::TypeCoverage::Sequence
            | super::TypeCoverage::Scalar(_) => value.clone(),
        };
        (backed, false)
    }

    fn widened_input_ancestor(
        &self,
        path: &ValuesPath,
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        wrap_widened: &mut dyn FnMut(Value) -> Value,
    ) -> Option<(Value, bool)> {
        let mut prefix = ValuesPath::default();
        let input_objects = self.heap.arena.input_objects.borrow();
        let mut layered_ancestors = Vec::new();
        for segment in path.segments() {
            if let Some(backing) = input_objects.get(&prefix)
                && self.heap.version.has_allocated_object(&backing.object)
                && let Some(object) = self.heap.version.borrowed_object(&backing.object)
            {
                match &object.data {
                    ObjectData::Widened { inputs, reachable } => {
                        let mut combined = value.inputs();
                        combined.extend(inputs.iter().cloned());
                        return Some((
                            wrap_widened(Value::with_influences(
                                Value::leaf(Datum::Unknown(super::UnknownValue {
                                    types: super::TypeCoverage::Unresolved,
                                    aliases: reachable.clone(),
                                })),
                                combined,
                                lost!(flat FieldAccess),
                            )),
                            false,
                        ));
                    }
                    ObjectData::Map {
                        fields: _,
                        remainder: super::Remainder::Unknown { inputs },
                    } => {
                        let mut combined = value.inputs();
                        combined.extend(inputs.iter().cloned());
                        return Some((
                            wrap_widened(Value::influenced(combined, lost!(flat FieldAccess))),
                            false,
                        ));
                    }
                    ObjectData::Map {
                        fields: _,
                        remainder: super::Remainder::Layered(layers),
                    } if layers.unknown_inputs().is_some() => {
                        layered_ancestors.push(layers.as_ref());
                    }
                    ObjectData::Map {
                        fields: _,
                        remainder: _,
                    }
                    | ObjectData::Strings(_)
                    | ObjectData::Opaque { reachable: _ } => {}
                }
            }
            let Some(key) = segment.literal() else {
                break;
            };
            prefix.push(key);
        }
        if layered_ancestors.is_empty() {
            return None;
        }
        super::layers::Layers::project_widened_ancestors(
            &layered_ancestors,
            value,
            guard,
            enclosing,
            wrap_widened,
        )
        .map(|projected| (projected, true))
    }

    pub(super) fn selector_entry_domain(&self, value: &Value) -> Option<Predicate> {
        let value = self.consumed(value);
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        selector_entry_domain(&value, &mut remaining)
    }

    pub(super) fn evaluated_member_entry(&self, value: &Value) -> Value {
        if !value.inputs().iter().any(|path| {
            path.segments()
                .any(helm_schema_core::Segment::is_each_member)
        }) {
            return value.clone();
        }
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        evaluated_member_entry(self, value, &mut remaining)
    }

    pub(super) fn record_requirement(
        &mut self,
        value: &Value,
        live: &Predicate,
        operation: RequirementKind,
    ) {
        let frozen = self.heap.freeze(value);
        let condition = super::output::RuntimeCondition::at_requirement(self);
        let binder = self.body_loops();
        self.record_frozen_requirement(&frozen, live, operation, &condition, &binder);
    }

    pub(super) fn record_opaque_site(&mut self, site: &super::ExecutedSite) {
        self.record_frozen_requirement(
            &site.value,
            &Predicate::True,
            RequirementKind::OpaqueBlockText,
            &site.condition,
            &site.consumption_binder,
        );
    }

    fn record_frozen_requirement(
        &mut self,
        frozen: &FrozenValue,
        live: &Predicate,
        operation: RequirementKind,
        condition: &super::output::RuntimeCondition,
        binder: &[super::LoopId],
    ) {
        if matches!(operation, RequirementKind::ComparisonFailure) {
            self.record_consumption(
                ValuesPath::default(),
                super::ConsumptionDomain::KnownFailure,
                &[],
                live,
                condition,
                binder,
            );
            return;
        }
        let mut pending = vec![(&frozen.value, Vec::<super::DecisionEdge>::new())];
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        while let Some((value, selected)) = pending.pop() {
            if remaining == 0 {
                crate::losses::record_with(lost!(RequirementAlternatives, Alternatives), || {
                    frozen.inputs()
                });
                return;
            }
            remaining -= 1;
            match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => {
                    let mut yes_path = selected.clone();
                    yes_path.push(super::DecisionEdge {
                        test: Rc::clone(decision),
                        taken: true,
                    });
                    let mut no_path = selected;
                    no_path.push(super::DecisionEdge {
                        test: Rc::clone(decision),
                        taken: false,
                    });
                    pending.push((yes, yes_path));
                    pending.push((no, no_path));
                }
                ValueNode::Leaf(Leaf { datum, origin }) => {
                    let Some(source_path) =
                        Self::member_host_path(frozen, datum, origin, operation)
                    else {
                        let selected_sources = self.selected_requirements(origin, operation);
                        if selected_sources.is_empty()
                            && operation.reads_inputs(runtime_type(value, &mut 1))
                        {
                            Self::record_unhosted(frozen, datum, origin);
                        }
                        for (source, guard, domain) in selected_sources {
                            self.record_consumption(
                                source,
                                domain,
                                &selected,
                                &Predicate::all(vec![live.clone(), guard]),
                                condition,
                                binder,
                            );
                        }
                        continue;
                    };
                    let path = &source_path;
                    let member = path.item_parent().is_some();
                    if path.segments().next().is_none() {
                        continue;
                    }
                    if matches!(operation, RequirementKind::Selector | RequirementKind::StringIndex | RequirementKind::MapArgument { .. }) && !known_nonmap_receiver(datum)
                        && self
                            .heap
                            .arena
                            .input_objects
                            .borrow()
                            .get(path)
                            .and_then(|backing| frozen.heap.object(&backing.object))
                            .is_some_and(|object| {
                                // A merged input map is still the input's own object.
                                !matches!(
                                    &object.data,
                                    ObjectData::Map {
                                        fields,
                                        remainder: super::Remainder::Input | super::Remainder::Layered(_)
                                    } if fields.is_empty() || matches!(operation, RequirementKind::MapArgument { .. })
                                )
                            })
                    {
                        continue;
                    }
                    let Some(domain) = requirement_domain(operation, member) else {
                        continue;
                    };
                    self.record_member_compatibility(path, &selected, operation, live);
                    self.record_consumption(
                        path.clone(),
                        domain,
                        &selected,
                        live,
                        condition,
                        binder,
                    );
                }
            }
        }
    }

    fn selected_requirements(
        &self,
        origin: &super::Origin,
        operation: RequirementKind,
    ) -> Vec<(ValuesPath, Predicate, super::ConsumptionDomain)> {
        let Some(derivation) = origin.derivation.as_deref() else {
            return Vec::new();
        };
        let Some(super::ConsumptionDomain::Known { preimage, .. }) =
            requirement_domain(operation, false)
        else {
            return Vec::new();
        };
        let inputs = self.heap.arena.input_objects.borrow();
        super::relationship::RelationshipQuery::new(
            &inputs,
            &self.heap.arena.predicate_memo,
            super::consumption::MAX_REQUIREMENT_FREEZE_WORK,
        )
        .selected_requirements(derivation, preimage)
    }

    fn record_member_compatibility(
        &mut self,
        path: &ValuesPath,
        selected: &[super::DecisionEdge],
        operation: RequirementKind,
        live: &Predicate,
    ) {
        let coverage = match operation {
            RequirementKind::Selector | RequirementKind::StringIndex => {
                super::ReadCoverage::MemberHost { allows_nil: false }
            }
            RequirementKind::MapArgument { allows_nil } => super::ReadCoverage::MapArgument {
                allows_nil: allows_nil && path.item_parent().is_none(),
            },
            RequirementKind::Range { .. }
            | RequirementKind::IntIndex { .. }
            | RequirementKind::Length
            | RequirementKind::Required
            | RequirementKind::StrictArgument { .. }
            | RequirementKind::NullableSliceArgument
            | RequirementKind::KnownAny
            | RequirementKind::OpaqueBlockText
            | RequirementKind::ComparisonFailure => return,
        };
        let exact = self.active.exported_coverage_exact();
        if (!exact && matches!(operation, RequirementKind::MapArgument { .. }))
            || selected
                .iter()
                .any(|edge| edge.test.coverage != Coverage::Exact)
        {
            return;
        }
        let mut conjuncts = vec![self.path_predicate(), live.clone()];
        if !exact {
            conjuncts.push(Predicate::approximate(
                "member access execution",
                std::iter::once(path.encode()).collect(),
            ));
        }
        conjuncts.extend(selected.iter().map(|edge| {
            if edge.taken {
                edge.test.when_true.clone()
            } else {
                edge.test.when_false.clone()
            }
        }));
        let condition = self
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::all(conjuncts));
        if condition == Predicate::False
            || (condition.contains_approximation()
                && matches!(operation, RequirementKind::MapArgument { .. }))
        {
            return;
        }
        // Retain the existing coalescing and host-ownership projection until its replacement passes parity.
        self.record_input_read(path.clone(), condition, coverage);
    }

    fn record_input_read(
        &mut self,
        path: ValuesPath,
        condition: Predicate,
        coverage: super::ReadCoverage,
    ) {
        let validity = match coverage {
            super::ReadCoverage::MemberHost { .. } | super::ReadCoverage::MapArgument { .. } => {
                self.validity_reading_header_path(&condition, &path)
            }
            super::ReadCoverage::ExactPath
            | super::ReadCoverage::UnknownRegion
            | super::ReadCoverage::DefaultFallback
            | super::ReadCoverage::RootMergeFallback
            | super::ReadCoverage::OpaqueValuesRoot
            | super::ReadCoverage::SerializedInfluence => {
                self.validity_reading_path(&condition, &path)
            }
        };
        self.reads.insert(super::RuntimeRead {
            coverage,
            path,
            condition,
            validity,
        });
    }

    /// Reports a requirement whose subject no input path names: its influences lost lineage.
    fn record_unhosted(frozen: &FrozenValue, datum: &Datum, origin: &super::Origin) {
        if origin.influences.is_empty() || !crate::losses::enabled() {
            return;
        }
        let lost = match datum {
            Datum::Scalar {
                go_type: ScalarType::Invalid,
                content: _,
            } => return,
            Datum::Map {
                target: Some(id),
                view: _,
            } => {
                if matches!(
                    frozen.heap.object(id).as_deref().map(|object| &object.data),
                    Some(ObjectData::Map {
                        fields: _,
                        remainder: super::Remainder::Layered(_),
                    })
                ) {
                    lost!(LayeredMap)
                } else {
                    origin.lost.unwrap_or(lost!(ConstructedMap))
                }
            }
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Map {
                target: None,
                view: _,
            }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            }
            | Datum::Unknown(_) => origin.lost.unwrap_or(lost!(UnlabeledInfluence)),
        };
        crate::losses::record(lost, origin.influences.iter().chain(&origin.read));
    }

    fn member_host_path(
        frozen: &FrozenValue,
        datum: &Datum,
        origin: &super::Origin,
        operation: RequirementKind,
    ) -> Option<ValuesPath> {
        if matches!(
            datum,
            Datum::Scalar {
                go_type: ScalarType::Invalid,
                content: _
            }
        ) && !matches!(operation, RequirementKind::StrictArgument { kind, allows_nil: _ }
                if kind != super::kinds::GoType::Slice)
        {
            return None;
        }
        if let Some(path) = &origin.identity {
            return Some(path.clone());
        }
        // A numeric conversion may round its input, but an incompatible strict parameter still
        // rejects the converted value wherever this argument is selected.
        if matches!(
            operation,
            RequirementKind::StrictArgument { kind, allows_nil: _ }
                if kind != super::kinds::GoType::Float64
        ) && let Some(derivation) = origin.derivation.as_deref()
            && matches!(
                derivation.operation,
                super::relationship::ValueOperation::Numeric(ScalarType::Float64)
            )
        {
            return derivation.source.identity().cloned();
        }
        let Datum::Map {
            target: Some(id),
            view: _,
        } = datum
        else {
            return None;
        };
        Self::input_map_path(
            frozen,
            id,
            matches!(operation, RequirementKind::MapArgument { .. }),
        )
    }

    pub(super) fn input_map_path(
        frozen: &FrozenValue,
        id: &super::ObjectId,
        allow_known_fields: bool,
    ) -> Option<ValuesPath> {
        // A map argument demands only that the input is a map, which a merged input object
        // still is.
        let pristine = match frozen.heap.object(id).as_deref().map(|object| &object.data) {
            Some(ObjectData::Map {
                fields,
                remainder: super::Remainder::Input,
            }) => fields.is_empty() || allow_known_fields,
            Some(ObjectData::Map {
                fields: _,
                remainder: super::Remainder::Layered(_),
            }) => allow_known_fields,
            _ => false,
        };
        if !pristine {
            return None;
        }
        frozen.heap.input_paths.get(id).cloned()
    }

    pub(super) fn selector_field(&mut self, value: &Value, key: &str) -> Value {
        let mut enclosing = Vec::new();
        let value = self.consumed_under(value, &mut enclosing);
        self.selector_member(&value, key, &mut enclosing)
    }

    fn selector_member(
        &mut self,
        value: &Value,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        if value.is_invalid() {
            return value.clone();
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            enclosing.push((Rc::clone(decision), true));
            let yes_member = self.selector_member(yes, key, enclosing);
            enclosing.pop();
            enclosing.push((Rc::clone(decision), false));
            let no_member = self.selector_member(no, key, enclosing);
            enclosing.pop();
            return Value::select(Rc::clone(decision), yes_member, no_member);
        }
        // A read of a written input-root member keeps the authoring key after
        // its value loses input provenance. It adds no input-shape evidence.
        if let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: _,
                    target: Some(id),
                },
            origin: _,
        }) = value.node.as_ref()
            && self
                .heap
                .arena
                .input_paths
                .borrow()
                .get(id)
                .is_some_and(|path| path.segments().next().is_none())
        {
            let mut members = Vec::new();
            if let Some(field) = self.lookup_field(value, key) {
                let mut scratch = InputCollectScratchGuard::take();
                if !field_inputs_with_budget(
                    &field,
                    &mut scratch.tables.fields,
                    &mut members,
                    &mut super::work::WorkBudget::new(65_536),
                ) {
                    return Value::influenced(value.inputs(), lost!(flat FieldAccess));
                }
            }
            let erased = if members.is_empty() {
                self.untouched_map_child_identity(value, key).is_none()
            } else {
                members.iter().all(|member| {
                    !self.heap.freeze(member).inputs().iter().any(|path| {
                        path.segments()
                            .next()
                            .and_then(helm_schema_core::Segment::literal)
                            == Some(key)
                    })
                })
            };
            if erased {
                let path =
                    ValuesPath::from_segments([helm_schema_core::Segment::Literal(key.to_owned())]);
                self.record_input_read(path, self.path_predicate(), super::ReadCoverage::ExactPath);
            }
        }
        if let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: super::MapType::Values,
                    target,
                },
            origin: _,
        }) = value.node.as_ref()
        {
            return self.values_method(value, key, target.as_ref(), enclosing);
        }
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(_),
            origin: _,
        }) = value.node.as_ref()
        {
            self.name_values_key(value, key);
        }
        self.field_under(value, key, enclosing)
    }

    fn values_method(
        &mut self,
        value: &Value,
        key: &str,
        target: Option<&super::ObjectId>,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        let datum = match key {
            "YAML" => Datum::Scalar {
                go_type: ScalarType::String,
                content: None,
            },
            "AsMap" => match self.truth(value) {
                Some(false) => return self.heap.map(super::Remainder::Closed),
                Some(true) => Datum::Map {
                    view: super::MapType::Interface,
                    target: target.cloned(),
                },
                None => Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Map(super::MapType::Interface),
                    aliases: super::Reach::Top,
                }),
            },
            "Table" | "Encode" => {
                let influences = self.heap.freeze(value).inputs();
                return Value::influenced(influences, lost!(flat FieldAccess));
            }
            _ => return self.field_under(value, key, enclosing),
        };
        Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum,
                origin: super::Origin {
                    lost: Some(lost!(flat FieldAccess)),
                    read: None,
                    derivation: None,
                    identity: None,
                    influences: self.heap.freeze(value).inputs(),
                },
            })),
        }
    }

    pub(super) fn field(&mut self, value: &Value, key: &str) -> Value {
        let mut enclosing = Vec::new();
        self.field_under(value, key, &mut enclosing)
    }

    fn field_under(
        &mut self,
        value: &Value,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        let consumed = self.consumed_for_field_under(value, key, enclosing);
        self.read_member(value, &consumed, key, enclosing)
    }

    fn read_member(
        &mut self,
        value: &Value,
        consumed: &Value,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        let read = crate::losses::enabled()
            .then(|| self.member_read_path(value, key))
            .flatten();
        let member = self.member(consumed, key, enclosing);
        let Some(read) = read else {
            return member;
        };
        let member = named_read(member, &read, leaf_loss(value));
        if self
            .validity_reading_path(&Predicate::True, &read)
            .is_some()
        {
            crate::losses::record(lost!(AssumedActionFree, Opaque), [&read]);
        }
        member
    }

    /// The values path a member read of `value` names: its input path, or the path a read
    /// through unknown storage named for it, extended by `key`; `.Values` of a chart instance's
    /// root map names that instance's values root.
    fn member_read_path(&self, value: &Value, key: &str) -> Option<ValuesPath> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return None;
        };
        let parent = match (&origin.identity, &origin.read, datum) {
            (Some(path), _, _) | (None, Some(path), _) => path.clone(),
            (
                None,
                None,
                Datum::Map {
                    view: _,
                    target: Some(id),
                },
            ) => {
                if key == "Values"
                    && let Some(root) = self.heap.arena.instance_objects.borrow().get(id)
                {
                    return Some(root.clone());
                }
                self.heap.arena.input_paths.borrow().get(id).cloned()?
            }
            (None, None, _) => return None,
        };
        let mut path = parent;
        path.push(key);
        Some(path)
    }

    fn map_target_member(
        &mut self,
        value: &Value,
        id: &super::ObjectId,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        let path = self.heap.arena.input_paths.borrow().get(id).cloned();
        let (field, unknown) = self.read_field(Some(id), path.as_ref(), key);
        let field = self.layered_field(id, key, enclosing).unwrap_or(field);
        let field = self.consumed_field(&field);
        let unknown = if field_needs_unknown(&field) {
            self.unknown_map_child(value, path.as_ref(), key, unknown)
        } else {
            unknown
        };
        self.consumed_under(&field_value(field, &unknown, &Value::nil()), enclosing)
    }

    /// A member of `value`, already consumed for the field read.
    fn member(
        &mut self,
        value: &Value,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        super::hosts::file_field(value, key, self).unwrap_or_else(|| match value.node.as_ref() {
            // A selector on an input that is not a map aborts, or reads nothing when it is
            // missing: it reaches no object.
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(super::UnknownValue {
                        types: super::TypeCoverage::InputNonMap,
                        aliases: _,
                    }),
                origin: _,
            }) => Value::invalid().with_influences(value.inputs(), lost!(flat FieldAccess)),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    },
                origin: _,
            }) => Value::influenced(value.inputs(), lost!(flat FieldAccess)),
            // Consuming an arm again can recreate the choice we just split.
            ValueNode::Select { decision, yes, no } => {
                if let Some(taken) = self.active_implies_decision(decision) {
                    let branch = if taken { yes } else { no };
                    return self.read_member(branch, branch, key, enclosing);
                }
                enclosing.push((Rc::clone(decision), true));
                let yes_member = self.read_member(yes, yes, key, enclosing);
                enclosing.pop();
                enclosing.push((Rc::clone(decision), false));
                let no_member = self.read_member(no, no, key, enclosing);
                enclosing.pop();
                self.simplify_lookup_select(Rc::clone(decision), yes_member, no_member)
            }
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: super::MapType::String,
                        target,
                    },
                origin: _,
            }) => self.string_map_field(value, target.as_ref(), key),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin:
                    super::Origin {
                        derivation: _,
                        identity: Some(path),
                        influences: _,
                        lost: _,
                        read: _,
                    },
            }) => {
                let id = self.layered_input(path);
                let (field, unknown) = self.read_field(id.as_ref(), Some(path), key);
                let field = id
                    .as_ref()
                    .and_then(|id| self.layered_field(id, key, enclosing))
                    .unwrap_or(field);
                let field = self.consumed_field(&field);
                self.consumed_under(&field_value(field, &unknown, &Value::nil()), enclosing)
            }
            // A nil map reads every key as missing.
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: None,
                    },
                origin: _,
            }) => Value::nil().with_influences(value.inputs(), lost!(flat FieldAccess)),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: Some(id),
                    },
                origin: _,
            }) => self.map_target_member(value, id, key, enclosing),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(super::UnknownValue {
                        types: _,
                        aliases: super::Reach::Bounded(_),
                    }),
                origin: _,
            }) => self.unknown_field(value, key),
            // A member of any other leaf references only what the leaf may reference.
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) => super::heap::unknown_member(
                std::slice::from_ref(value),
                value.inputs(),
                lost!(flat FieldAccess),
            ),
        })
    }
    pub(super) fn unknown_field(&self, value: &Value, key: &str) -> Value {
        if value.operation_preimage().is_some() {
            let source = self.heap.freeze(value);
            let inputs = source.inputs();
            let field = super::heap::unknown_member(
                std::iter::once(value),
                inputs.clone(),
                lost!(flat FieldAccess),
            );
            field.derived_with_inputs(
                source,
                super::relationship::ValueOperation::Member(key.to_owned()),
                inputs,
            )
        } else {
            let inputs = if matches!(
                value.node.as_ref(),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(_),
                    origin: _,
                })
            ) {
                value.inputs()
            } else {
                self.heap.freeze(value).inputs()
            };
            super::heap::unknown_member(std::iter::once(value), inputs, lost!(flat FieldAccess))
        }
    }

    /// A key of a `map[string]string`: a string, empty when missing.
    fn string_map_field(
        &mut self,
        value: &Value,
        target: Option<&super::ObjectId>,
        key: &str,
    ) -> Value {
        let Some(id) = target else {
            return Value::string("");
        };
        let field = self.consumed_field(&self.heap.version.field(id, key));
        let unknown = if field_needs_unknown(&field) {
            Value {
                node: Rc::new(ValueNode::Leaf(Leaf {
                    datum: Datum::Scalar {
                        go_type: ScalarType::String,
                        content: None,
                    },
                    origin: super::Origin {
                        lost: Some(lost!(flat FieldAccess)),
                        read: None,
                        derivation: None,
                        identity: None,
                        influences: self.heap.freeze(value).inputs(),
                    },
                })),
            }
        } else {
            Value::string("")
        };
        self.consumed(&field_value(field, &unknown, &Value::string("")))
    }

    fn unknown_map_child(
        &self,
        value: &Value,
        path: Option<&ValuesPath>,
        key: &str,
        mut unknown: Value,
    ) -> Value {
        if path.is_none() {
            unknown = Value::with_influences(unknown, value.inputs(), lost!(flat FieldAccess));
        }
        if let ValueNode::Leaf(Leaf { datum: _, origin }) = value.node.as_ref()
            && origin.derivation.is_some()
        {
            unknown = unknown.derived(
                self.heap.freeze(value),
                super::relationship::ValueOperation::Member(key.to_owned()),
            );
        }
        unknown
    }

    fn unknown_child_value(
        &self,
        id: Option<&super::ObjectId>,
        path: Option<&ValuesPath>,
        key: &str,
    ) -> Value {
        let object = id.and_then(|id| self.heap.version.object(id));
        self.unknown_child_in_storage(id, object.as_deref().map(|object| &object.data), path, key)
    }

    fn read_field(
        &self,
        id: Option<&super::ObjectId>,
        path: Option<&ValuesPath>,
        key: &str,
    ) -> (Field, Value) {
        let object = id.and_then(|id| self.heap.version.object(id));
        let data = object.as_deref().map(|object| &object.data);
        let field = match data {
            Some(ObjectData::Map { fields, remainder }) => fields
                .get(key)
                .cloned()
                .unwrap_or_else(|| remainder.missing()),
            Some(
                ObjectData::Strings(_)
                | ObjectData::Opaque { reachable: _ }
                | ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                },
            )
            | None => Field::Unknown,
        };
        // A known field needs no stand-in for unknown contents.
        let unknown = if field_needs_unknown(&field) {
            self.unknown_child_in_storage(id, data, path, key)
        } else {
            super::heap::unknown_member(&[], BTreeSet::new(), lost!(flat FieldAccess))
        };
        (field, unknown)
    }

    /// A member the map at `id` does not enumerate, under what holds of the map's strings.
    fn unknown_child_in_storage(
        &self,
        id: Option<&super::ObjectId>,
        data: Option<&ObjectData>,
        path: Option<&ValuesPath>,
        key: &str,
    ) -> Value {
        let member = self.undescribed_child(id, data, path, key);
        let strings = id
            .and_then(|id| self.heap.version.borrowed_object(id))
            .and_then(|object| object.strings.as_ref());
        match strings {
            Some(strings)
                if member.operation_preimage().is_none() && member.identity().is_none() =>
            {
                strings.describe(member, &self.heap)
            }
            Some(_) | None => member,
        }
    }

    fn undescribed_child(
        &self,
        id: Option<&super::ObjectId>,
        data: Option<&ObjectData>,
        path: Option<&ValuesPath>,
        key: &str,
    ) -> Value {
        let owner_reach = || {
            id.map_or(super::Reach::Top, |object| {
                super::Reach::objects(BTreeSet::from([object.clone()]))
            })
        };
        if let Some(ObjectData::Widened { inputs, reachable }) = data {
            // A member of unknown contents may be any reference those contents hold.
            return Value::with_influences(
                Value::leaf(super::Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved,
                    aliases: reachable.clone(),
                })),
                inputs.as_ref().clone(),
                crate::losses::region_cause(inputs).unwrap_or(lost!(WidenedObject)),
            );
        }
        if let Some(ObjectData::Map {
            fields: _,
            remainder: super::Remainder::Unknown { inputs },
        }) = data
        {
            return Value::influenced(
                inputs.as_ref().clone(),
                crate::losses::region_cause(inputs).unwrap_or(lost!(UnknownField)),
            );
        }
        if let Some(ObjectData::Map {
            fields: _,
            remainder: super::Remainder::Layered(layers),
        }) = data
        {
            let with_owner = |aliases: super::Reach| {
                if layers.has_decoded_or_deep_copy_base() {
                    aliases.union(&owner_reach())
                } else {
                    aliases
                }
            };
            if let Some(inputs) = layers.unknown_inputs() {
                return Value::with_influences(
                    Value::leaf(Datum::Unknown(super::UnknownValue {
                        types: super::TypeCoverage::Unresolved,
                        aliases: with_owner(layers.child_aliases(path, key)),
                    })),
                    inputs.as_ref().clone(),
                    crate::losses::region_cause(inputs).unwrap_or(lost!(LayeredMap)),
                );
            }
            if let Some(parent) = path {
                let mut child = parent.clone();
                if !key.is_empty() {
                    child.push(key);
                }
                return Value::with_influences(
                    Value::leaf(Datum::Unknown(super::UnknownValue {
                        types: super::TypeCoverage::Unresolved,
                        aliases: with_owner(layers.child_aliases(Some(parent), key)),
                    })),
                    BTreeSet::from([child]),
                    lost!(flat FieldAccess),
                );
            }
        }
        let Some(mut path) = path.cloned() else {
            return Self::unknown_child_without_path(id, data);
        };
        let untouched = data.is_none_or(|data| {
            matches!(
                data,
                ObjectData::Map {
                    remainder: super::Remainder::Input,
                    ..
                }
            )
        });
        if key.is_empty() {
            let result = Value::influenced(BTreeSet::from([path.clone()]), lost!(flat FieldAccess));
            return if untouched {
                result.derived(
                    self.heap.freeze(&Value::input(path)),
                    super::relationship::ValueOperation::Member(String::new()),
                )
            } else {
                result
            };
        }
        path.push(key);
        if untouched {
            Value::input(path)
        } else {
            Value::influenced(BTreeSet::from([path]), lost!(flat FieldAccess))
        }
    }

    fn unknown_child_without_path(
        id: Option<&super::ObjectId>,
        data: Option<&ObjectData>,
    ) -> Value {
        let owner_reach = || {
            id.map_or(super::Reach::Top, |object| {
                super::Reach::objects(BTreeSet::from([object.clone()]))
            })
        };
        // A member a map's unwritten keys supply references only what those keys may.
        let (inputs, aliases) = match data {
            Some(ObjectData::Map {
                fields: _,
                remainder: super::Remainder::Layered(layers),
            }) => {
                let mut aliases = layers.references();
                if layers.has_decoded_or_deep_copy_base() {
                    aliases = aliases.union(&owner_reach());
                }
                (
                    layers
                        .unknown_inputs()
                        .map(|inputs| inputs.as_ref().clone()),
                    aliases,
                )
            }
            Some(ObjectData::Map {
                fields: _,
                remainder: super::Remainder::Decoded { decoder, source },
            }) => return super::heap::decoded_member_value(owner_reach(), *decoder, source),
            Some(ObjectData::Map {
                fields: _,
                remainder:
                    super::Remainder::Open | super::Remainder::Closed | super::Remainder::Input,
            }) => (None, super::Reach::empty()),
            _ => return Value::unknown(),
        };
        Value::with_influences(
            Value::leaf(super::Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Unresolved,
                aliases,
            })),
            inputs.unwrap_or_default(),
            lost!(flat FieldAccess),
        )
    }

    pub(super) fn truth(&self, value: &Value) -> Option<bool> {
        let value = self.consumed_contents(value);
        self.truth_of_consumed(&value)
    }

    fn truth_of_consumed(&self, value: &Value) -> Option<bool> {
        if let Some(literal) = value.constant() {
            return literal.truth();
        }
        if let ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: ScalarType::String,
                    content:
                        Some(ScalarContent::StringDomain {
                            pattern: _,
                            min_bytes,
                            max_bytes,
                        }),
                },
            origin: _,
        }) = value.node.as_ref()
        {
            if *min_bytes > 0 {
                return Some(true);
            }
            if *max_bytes == 0 {
                return Some(false);
            }
        }
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: None,
                        view: _,
                    },
                origin: _,
            }) => Some(false),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Strings(super::StringSlice {
                        backing: _,
                        start: _,
                        length,
                        capacity: _,
                    })
                    | Datum::Sequence(super::InterfaceSequence {
                        storage: _,
                        start: _,
                        length,
                        capacity: _,
                    }),
                origin: _,
            }) => Some(*length != 0),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: Some(id),
                        view,
                    },
                origin: _,
            }) => self
                .map_length_of_consumed(value)
                .and_then(|length| length.constant().cloned())
                .and_then(|length| match length {
                    GuardValue::Int(length) => Some(length != 0),
                    _ => None,
                })
                .or_else(|| self.map_has_present_field(id, *view).then_some(true)),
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
                    }
                    | Datum::Unknown(_),
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }
    fn map_has_present_field(&self, id: &super::ObjectId, view: super::MapType) -> bool {
        super::hosts::go_type(view) == super::kinds::GoType::Map
            && self.heap.version.object(id).is_some_and(|storage| {
                matches!(
                    &storage.data,
                    ObjectData::Map {
                        fields,
                        remainder: _,
                    } if fields
                        .values()
                        .any(|field| matches!(self.consumed_field(field), Field::Present(_)))
                )
            })
    }

    pub(super) fn test(&self, value: &Value) -> Rc<FrozenTest> {
        self.test_with_unknown(value, &mut None)
    }

    pub(super) fn test_with_unknown(
        &self,
        value: &Value,
        unknown: &mut Option<Rc<FrozenTest>>,
    ) -> Rc<FrozenTest> {
        let mut budget = TruthBudget {
            visits: 255,
            leaves: 128,
            unknown,
        };
        let value = self.consumed_contents(value);
        truth_test(self, &value, &mut budget)
    }
    /// The heap object of the input map at `path`, allocated on first use. Its unwritten keys
    /// read the input, through the merge layers its parent passed down (ADR 0072 §1).
    pub(super) fn input_object(&mut self, path: &ValuesPath) -> super::ObjectId {
        let remainder = self
            .derived_input_remainder(path)
            .unwrap_or(super::Remainder::Input);
        let existing = self
            .heap
            .arena
            .input_objects
            .borrow()
            .get(path)
            .map(|backing| backing.object.clone());
        if let Some(id) = existing {
            if !self.heap.version.has_allocated_object(&id) {
                let storage = super::ObjectVersion {
                    revision: self.heap.arena.snapshot(),
                    multiplicity: super::Multiplicity::Singleton,
                    data: ObjectData::Map {
                        fields: Rc::default(),
                        remainder,
                    },
                    strings: None,
                };
                self.heap.install(id.clone(), storage);
            }
            return id;
        }
        let data = ObjectData::Map {
            fields: Rc::default(),
            remainder,
        };
        let id = self.heap.allocate(data, super::Multiplicity::Singleton);
        self.heap.arena.input_objects.borrow_mut().insert(
            path.clone(),
            super::InputBacking {
                object: id.clone(),
                map_type: {
                    let object = if path.segments().next().is_none() {
                        Predicate::True
                    } else {
                        Predicate::from(Guard::TypeIs {
                            path: path.clone(),
                            schema_type: "object".to_owned(),
                        })
                    };
                    self.heap
                        .arena
                        .decision(object.clone(), object.negated(), Coverage::Exact)
                },
            },
        );
        self.heap.register_input(id.clone(), path.clone());
        id
    }

    pub(super) fn map_target(&mut self, value: &Value) -> Option<super::ObjectId> {
        let value = self.consumed(value);
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Map { target, view: _ },
                origin: _,
            }) => target.clone(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue { types, aliases: _ }),
                origin:
                    super::Origin {
                        derivation: None,
                        identity: Some(path),
                        influences: _,
                        lost: _,
                        read: _,
                    },
            }) if matches!(types, super::TypeCoverage::Map(_))
                || matches!(types, super::TypeCoverage::Unresolved)
                    && path.segments().next().is_none() =>
            {
                let path = path.clone();
                Some(self.input_object(&path))
            }
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Sequence(_)
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
                    | Datum::Unknown(_),
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }
}
impl Value {
    /// Slices whose entries all survive in this list, followed by any single entries.
    pub(super) fn joined_parts(&self) -> Option<(&[Self], &[Self])> {
        use super::relationship::{SequencePartsPreservation, ValueOperation};
        let derivation = self.operation_preimage()?;
        let ValueOperation::SequenceParts(preservation) = derivation.operation else {
            return None;
        };
        let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = derivation.source.value.node.as_ref()
        else {
            return None;
        };
        let parts = sequence.items()?;
        match preservation {
            SequencePartsPreservation::AllSlices => Some((parts, &[])),
            SequencePartsPreservation::SliceAndItem => parts.split_at_checked(1),
            SequencePartsPreservation::SubsetOrTransformed => None,
        }
    }

    /// Repeating a slice changes its length, but neither its nonemptiness nor
    /// the checks on its entries. A single appended entry has a different role.
    pub(super) fn built_list(
        &self,
        remaining: &mut usize,
        mut visit: impl FnMut(&ValuesPath, bool),
    ) -> Option<Predicate> {
        if !matches!(
            self.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Sequence(_),
                origin: _
            })
        ) && self.joined_parts().is_none()
        {
            return None;
        }
        let mut pending = vec![self];
        let mut seen = AHashSet::new();
        let mut tests = Vec::new();
        while let Some(value) = pending.pop() {
            if !seen.insert(Rc::as_ptr(&value.node)) {
                continue;
            }
            *remaining = remaining.checked_sub(1)?;
            if let Some(path) = value.identity() {
                visit(path, true);
                tests.push(Predicate::from(Guard::Truthy { path: path.clone() }));
            } else if let ValueNode::Leaf(Leaf {
                datum: Datum::Sequence(list),
                origin: _,
            }) = value.node.as_ref()
            {
                if list
                    .storage
                    .as_ref()
                    .is_some_and(|storage| storage.is_bytes())
                {
                    return None;
                }
                if list.length != 0 {
                    tests.push(Predicate::True);
                }
            } else {
                let (slices, entries) = value.joined_parts()?;
                pending.extend(slices);
                for entry in entries {
                    *remaining = remaining.checked_sub(1)?;
                    if let Some(path) = entry.identity() {
                        visit(path, false);
                    }
                    tests.push(Predicate::True);
                }
            }
        }
        Some(Predicate::Or(tests).normalize_boolean())
    }
}

struct TruthBudget<'a> {
    visits: usize,
    leaves: usize,
    unknown: &'a mut Option<Rc<FrozenTest>>,
}

impl TruthBudget<'_> {
    fn unknown(&mut self, state: &State) -> Rc<FrozenTest> {
        // Only one leaf supplies this query's Boolean result. Fresh fallback choices have no
        // other observers, so one independent bit preserves every (existing decisions, result) pair.
        Rc::clone(self.unknown.get_or_insert_with(|| {
            state
                .heap
                .arena
                .decision(Predicate::False, Predicate::False, Coverage::Partial)
        }))
    }
}

// The caller specializes the whole tree once; residual captures are unknown leaves.
fn truth_test(state: &State, value: &Value, budget: &mut TruthBudget<'_>) -> Rc<FrozenTest> {
    if budget.visits == 0 {
        return budget.unknown(state);
    }
    budget.visits -= 1;
    // A literal arm already decides truth under its own guard. For two computed
    // strings, read emptiness once before building a runtime guard per leaf.
    let text = match value.node.as_ref() {
        ValueNode::Select { yes, no, .. } => {
            let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
            yes.constant().is_none()
                && no.constant().is_none()
                && runtime_type(value, &mut remaining) == super::kinds::GoType::String
        }
        ValueNode::Leaf(leaf) => matches!(leaf.datum, Datum::Text(_)),
    };
    if text && let Some(test) = super::text_actions::truth_test(value, state) {
        return test;
    }
    if value.constant().is_none()
        && let Some(decision) = value
            .operation_preimage()
            .and_then(super::relationship::Derivation::truth_decision)
    {
        return Rc::clone(decision);
    }
    if let Some(filled) = value.built_list(&mut budget.visits, |_, _| {}) {
        return state
            .heap
            .arena
            .decision(filled.clone(), filled.negated(), Coverage::Exact);
    }
    if let Some(nonzero) = numeric_cast_truth(state, value) {
        return truth_test(state, &nonzero, budget);
    }
    if let Some(test) = derived_string_truth_test(state, value, budget) {
        return test;
    }
    if let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            target: Some(id),
            view: _,
        },
        origin: _,
    }) = value.node.as_ref()
        && let Some(path) = State::input_map_path(&state.heap.freeze(value), id, false)
    {
        if budget.leaves == 0 {
            return budget.unknown(state);
        }
        budget.leaves -= 1;
        let condition = Predicate::from(Guard::Truthy { path });
        return state
            .heap
            .arena
            .decision(condition.clone(), condition.negated(), Coverage::Exact);
    }
    if let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            target: Some(id),
            view: _,
        },
        origin: _,
    }) = value.node.as_ref()
        && let Some(test) = state.layered_truth(id)
    {
        return test;
    }
    if let Some(length) = state.map_length_of_consumed(value) {
        return truth_test(state, &length, budget);
    }
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let yes = truth_test(state, yes, budget);
            let no = truth_test(state, no, budget);
            state.heap.arena.choose_test(Rc::clone(decision), yes, no)
        }
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => {
            if budget.leaves == 0 {
                return budget.unknown(state);
            }
            budget.leaves -= 1;
            let condition = if let Some(truth) = state.truth_of_consumed(value) {
                if truth {
                    Predicate::True
                } else {
                    Predicate::False
                }
            } else if let Some(path) = value.identity() {
                Predicate::from(Guard::Truthy { path: path.clone() })
            } else {
                return budget.unknown(state);
            };
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact)
        }
    }
}

fn derived_string_truth_test(
    state: &State,
    value: &Value,
    budget: &mut TruthBudget<'_>,
) -> Option<Rc<FrozenTest>> {
    if !matches!(
        value.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Scalar {
                go_type: ScalarType::String,
                content: None,
            },
            origin,
        }) if origin.derivation.is_some()
    ) {
        return None;
    }
    let Some(preimage) = super::operations::lexical_preimage(
        state,
        value,
        &helm_schema_core::ValuePattern::String {
            pattern: "^$".to_owned(),
        },
    )
    .filter(|preimage| {
        preimage.exact
            || preimage.matched != Predicate::False
            || preimage.unmatched != Predicate::False
    }) else {
        value.trim_source()?;
        return super::text_actions::truth_test(value, state);
    };
    if budget.leaves == 0 {
        return Some(budget.unknown(state));
    }
    budget.leaves -= 1;
    let coverage = if preimage.exact {
        Coverage::Exact
    } else {
        Coverage::CertifiedPartial
    };
    Some(
        state
            .heap
            .arena
            .decision(preimage.unmatched, preimage.matched, coverage),
    )
}

fn numeric_cast_truth(state: &State, value: &Value) -> Option<Value> {
    let super::relationship::Derivation {
        source: _,
        operation:
            super::relationship::ValueOperation::Numeric(
                super::ScalarType::Int | super::ScalarType::Int64,
            ),
    } = value.operation_preimage()?
    else {
        return None;
    };
    if value.constant().is_some() {
        return None;
    }
    super::ordering::integer_comparison(state, value, super::ordering::Order::NotEqual, 0)
}

pub(super) fn map_object_id(value: &Value) -> Option<&super::ObjectId> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Map { target, view: _ },
        origin: _,
    }) = value.node.as_ref()
    else {
        return None;
    };
    target.as_ref()
}

pub(super) fn field_needs_unknown(field: &Field) -> bool {
    match field {
        Field::Unknown => true,
        Field::Absent | Field::Present(_) => false,
        Field::Select {
            decision: _,
            yes,
            no,
        } => field_needs_unknown(yes) || field_needs_unknown(no),
    }
}

/// Collects one stored object's dependencies; false when the budget ran out. An opaque object's
/// dependencies are the objects it may reference, which the caller walks.
fn collect_object_inputs(
    data: &ObjectData,
    seen_input_sets: &mut QueryGenU64Set,
    seen_fields: &mut QueryGenU64Set,
    inputs: &mut BTreeSet<ValuesPath>,
    values: &mut Vec<Value>,
    budget: &mut super::work::WorkBudget,
) -> bool {
    match data {
        ObjectData::Map { fields, remainder } => {
            remainder_inputs(remainder, seen_input_sets, inputs, values, budget)
                && fields
                    .values()
                    .all(|field| field_inputs_with_budget(field, seen_fields, values, budget))
        }
        ObjectData::Strings(slots) => {
            values.extend(slots.iter().cloned());
            true
        }
        ObjectData::Widened {
            inputs: known,
            reachable: _,
        } => {
            let charged = budget.charge(known.len());
            let key = (Rc::as_ptr(known).addr() as u64).rotate_right(3);
            if charged && seen_input_sets.insert(key) {
                inputs.extend(known.iter().cloned());
            }
            charged
        }
        ObjectData::Opaque { reachable: _ } => true,
    }
}

/// Collects a map remainder's dependencies, charging inputs independently of pointer sharing.
fn remainder_inputs(
    remainder: &super::Remainder,
    seen: &mut QueryGenU64Set,
    inputs: &mut BTreeSet<ValuesPath>,
    values: &mut Vec<Value>,
    budget: &mut super::work::WorkBudget,
) -> bool {
    let known = match remainder {
        super::Remainder::Unknown { inputs } => Some(inputs),
        super::Remainder::Layered(layers) => {
            values.extend(layers.source_values().cloned());
            if let Some(path) = layers.decoded_input() {
                if !budget.charge(1) {
                    return false;
                }
                inputs.insert(path.clone());
            }
            layers.unknown_inputs()
        }
        super::Remainder::Decoded { decoder: _, source } => {
            let key = (Rc::as_ptr(source).addr() as u64).rotate_right(5);
            if seen.insert(key) {
                let source_inputs = source.inputs();
                if !budget.charge(source_inputs.len()) {
                    return false;
                }
                inputs.extend(source_inputs);
            }
            None
        }
        super::Remainder::Closed | super::Remainder::Open | super::Remainder::Input => None,
    };
    if let Some(known) = known {
        if !budget.charge(known.len()) {
            return false;
        }
        let key = (Rc::as_ptr(known).addr() as u64).rotate_right(3);
        if seen.insert(key) {
            inputs.extend(known.iter().cloned());
        }
    }
    true
}

fn field_value(field: Field, unknown: &Value, absent: &Value) -> Value {
    match field {
        Field::Present(value) => value,
        Field::Absent => absent.clone(),
        Field::Unknown => unknown.clone(),
        Field::Select { decision, yes, no } => {
            let mut memo = AHashMap::new();
            let yes = field_value_memo(&yes, unknown, absent, &mut memo);
            let no = field_value_memo(&no, unknown, absent, &mut memo);
            Value::select(decision, yes, no)
        }
    }
}

fn field_value_memo(
    field: &Field,
    unknown: &Value,
    absent: &Value,
    memo: &mut AHashMap<*const Field, Value>,
) -> Value {
    match field {
        Field::Present(value) => value.clone(),
        Field::Absent => absent.clone(),
        Field::Unknown => unknown.clone(),
        Field::Select { decision, yes, no } => {
            let key = std::ptr::from_ref(field);
            if let Some(cached) = memo.get(&key) {
                return cached.clone();
            }
            let yes = field_value_memo(yes, unknown, absent, memo);
            let no = field_value_memo(no, unknown, absent, memo);
            let value = Value::select(Rc::clone(decision), yes, no);
            memo.insert(key, value.clone());
            value
        }
    }
}
impl FrozenValue {
    pub(crate) fn literal(&self) -> Option<&GuardValue> {
        self.value.constant()
    }
    pub(crate) fn identity(&self) -> Option<&ValuesPath> {
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        selector_source_identity(&self.value, &mut remaining)
    }
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::input_inventory"
    )]
    pub(crate) fn inputs(&self) -> BTreeSet<ValuesPath> {
        self.collect_inputs(false)
    }

    pub(super) fn reachable_inputs(&self) -> BTreeSet<ValuesPath> {
        self.collect_inputs(true)
    }

    fn collect_inputs(&self, include_unknown_aliases: bool) -> BTreeSet<ValuesPath> {
        self.collect_inputs_with_budget(
            include_unknown_aliases,
            &mut super::work::WorkBudget::new(65_536),
        )
    }

    pub(super) fn collect_inputs_with_budget(
        &self,
        include_unknown_aliases: bool,
        budget: &mut super::work::WorkBudget,
    ) -> BTreeSet<ValuesPath> {
        if let ValueNode::Leaf(Leaf { datum, origin }) = self.value.node.as_ref()
            && (matches!(
                datum,
                Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _
                    }
                    | Datum::Map {
                        target: None,
                        view: _
                    }
                    | Datum::Sequence(super::InterfaceSequence {
                        storage: None,
                        start: _,
                        length: _,
                        capacity: _
                    })
            ) || !include_unknown_aliases && matches!(datum, Datum::Unknown(_)))
        {
            if !budget.charge(1)
                || !budget.charge(origin.influences.len() + usize::from(origin.identity.is_some()))
                || budget.remaining == 0
            {
                budget.exhaust();
                return BTreeSet::from([ValuesPath::default()]);
            }
            let mut inputs = origin.influences.clone();
            inputs.extend(origin.identity.iter().cloned());
            return inputs;
        }
        let cacheable = matches!(
            self.value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Map {
                    target: Some(_),
                    view: _
                } | Datum::Strings(_)
                    | Datum::Sequence(_),
                origin: _,
            })
        );
        let arena = if cacheable {
            self.heap.arena.upgrade()
        } else {
            None
        };
        let key = super::input_cache::InputQueryKey {
            version: self.heap.id.ordinal,
            value: Rc::as_ptr(&self.value.node),
            include_unknown_aliases,
        };
        if let Some(arena) = &arena
            && let Some(entry) = arena.input_queries.borrow_mut().get(&key)
        {
            // Reuse must preserve the cold traversal's charge and terminal exhaustion check.
            if !budget.charge(entry.work) || budget.remaining == 0 {
                budget.exhaust();
                return BTreeSet::from([ValuesPath::default()]);
            }
            return entry.inputs.clone();
        }
        let remaining = budget.remaining;
        let inputs = Self::collect_seeded_inputs(
            &self.heap,
            InputRoot::Value(&self.value),
            include_unknown_aliases,
            budget,
        );
        if !budget.is_exhausted()
            && let Some(arena) = arena
        {
            arena.input_queries.borrow_mut().insert(
                key,
                &self.value.node,
                &inputs,
                remaining - budget.remaining,
            );
        }
        inputs
    }

    pub(super) fn object_inputs(
        heap: &Rc<super::HeapVersion>,
        object: &super::ObjectId,
        storage: &Rc<super::ObjectVersion>,
        budget: &mut super::work::WorkBudget,
    ) -> BTreeSet<ValuesPath> {
        let terminal = match &storage.data {
            ObjectData::Map { fields, remainder } if fields.is_empty() => match remainder {
                super::Remainder::Unknown { inputs } => {
                    Some((Some(inputs), inputs.len().saturating_add(2)))
                }
                super::Remainder::Closed | super::Remainder::Input | super::Remainder::Open => {
                    Some((None, 2))
                }
                super::Remainder::Layered(_)
                | super::Remainder::Decoded {
                    decoder: _,
                    source: _,
                } => None,
            },
            ObjectData::Strings(slots) if slots.is_empty() => Some((None, 2)),
            ObjectData::Opaque { reachable } if reachable.is_empty() => Some((None, 2)),
            ObjectData::Widened {
                inputs,
                reachable: _,
            } => Some((Some(inputs), inputs.len().saturating_add(2))),
            ObjectData::Map {
                fields: _,
                remainder: _,
            }
            | ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ } => None,
        };
        if let Some((inputs, work)) = terminal {
            if !budget.charge(work) || budget.remaining == 0 {
                budget.exhaust();
                return BTreeSet::from([ValuesPath::default()]);
            }
            return inputs.map_or_else(BTreeSet::new, |inputs| inputs.as_ref().clone());
        }
        Self::collect_seeded_inputs(
            heap,
            InputRoot::Object(KnownInputObject {
                object: object.clone(),
                storage: Rc::clone(storage),
            }),
            true,
            budget,
        )
    }

    fn collect_seeded_inputs(
        heap: &super::HeapVersion,
        root: InputRoot<'_>,
        include_unknown_aliases: bool,
        budget: &mut super::work::WorkBudget,
    ) -> BTreeSet<ValuesPath> {
        let mut inputs = BTreeSet::new();
        let mut values = Vec::new();
        let mut objects = Vec::new();
        let mut known = match root {
            InputRoot::Value(value) => {
                values.push(value.clone());
                None
            }
            InputRoot::Object(known) => {
                // Preserve the synthetic value-root charge without allocating a value.
                if !budget.charge(1) {
                    return BTreeSet::from([ValuesPath::default()]);
                }
                objects.push(known.object.clone());
                Some(known)
            }
        };
        let mut scratch = InputCollectScratchGuard::take();
        let InputCollectScratch {
            objects: seen_objects,
            values: seen_values,
            input_sets: seen_input_sets,
            fields: seen_fields,
        } = &mut scratch.tables;
        let mut expanded_render_graph = false;
        while !values.is_empty() || !objects.is_empty() {
            while let Some(value) = values.pop() {
                let value_key = (Rc::as_ptr(&value.node).addr() as u64).rotate_right(3);
                if !seen_values.insert(value_key) {
                    continue;
                }
                if !budget.charge(1) {
                    return BTreeSet::from([ValuesPath::default()]);
                }
                if let ValueNode::Leaf(Leaf { datum: _, origin }) = value.node.as_ref() {
                    if !budget
                        .charge(origin.influences.len() + usize::from(origin.identity.is_some()))
                    {
                        return BTreeSet::from([ValuesPath::default()]);
                    }
                    inputs.extend(origin.influences.iter().cloned());
                    inputs.extend(origin.identity.iter().cloned());
                }
                collect_value_children(
                    &value,
                    heap,
                    include_unknown_aliases,
                    &mut values,
                    &mut objects,
                    &mut inputs,
                    &mut expanded_render_graph,
                );
            }
            while let Some(id) = objects.pop() {
                if !seen_objects.insert(id.ordinal) {
                    continue;
                }
                if !budget.charge(1) {
                    return BTreeSet::from([ValuesPath::default()]);
                }
                let storage = if known.as_ref().is_some_and(|known| known.object == id) {
                    known.take().map(|known| known.storage)
                } else {
                    heap.object(&id)
                };
                let Some(object) = storage else {
                    continue;
                };
                if let ObjectData::Opaque { reachable } = &object.data {
                    extend_aliases(
                        reachable,
                        heap,
                        &mut objects,
                        &mut inputs,
                        &mut expanded_render_graph,
                    );
                    continue;
                }
                let complete = collect_object_inputs(
                    &object.data,
                    seen_input_sets,
                    seen_fields,
                    &mut inputs,
                    &mut values,
                    budget,
                );
                if !complete {
                    return BTreeSet::from([ValuesPath::default()]);
                }
            }
        }
        if budget.remaining == 0 {
            budget.exhaust();
            return BTreeSet::from([ValuesPath::default()]);
        }
        inputs
    }
}

impl FrozenValue {
    pub(crate) fn selected_names<Name: Clone + PartialEq>(
        &self,
        mut names: impl FnMut(&Self) -> Vec<(Name, Predicate)>,
    ) -> Vec<(Name, Predicate, Vec<helm_schema_core::CapabilityGuard>)> {
        use super::guard::RuntimeGuard;
        let Some(arena) = self.heap.arena.upgrade() else {
            return Vec::new();
        };
        let mut selections = Vec::<(_, Vec<_>, _, RuntimeGuard)>::new();
        visit_header_alternatives(
            self,
            Predicate::True,
            &mut Vec::new(),
            &mut |leaf, _, edges| {
                let names = names(leaf);
                if names.is_empty() {
                    return;
                }
                let mut capabilities = Vec::new();
                let mut decisions = Vec::new();
                for super::DecisionEdge { test, taken } in edges {
                    if let Some(guard) = test.capability_guard(*taken) {
                        capabilities.push(guard);
                    } else {
                        decisions.push(super::DecisionEdge {
                            test: Rc::clone(test),
                            taken: *taken,
                        });
                    }
                }
                capabilities.sort_unstable();
                capabilities.dedup();
                let guard = arena.runtime_path(&decisions);
                // Prove the name after unioning its original selectors.
                // An opaque decision may have both outcomes emit the same name on a shared domain.
                for (text, condition) in names {
                    if let Some((_, _, _, prior)) =
                        selections
                            .iter_mut()
                            .find(|(name, requirements, proof, _)| {
                                *name == text
                                    && *requirements == capabilities
                                    && *proof == condition
                            })
                    {
                        *prior = arena.union_runtime_guards(prior, &guard);
                    } else {
                        selections.push((text, capabilities.clone(), condition, guard.clone()));
                    }
                }
            },
        );
        selections
            .into_iter()
            .filter_map(|(text, capabilities, condition, guard)| {
                let activation = match guard {
                    RuntimeGuard::False => return None,
                    RuntimeGuard::True => Predicate::True,
                    RuntimeGuard::Branch(_) => arena.budget_test(guard).when_true.clone(),
                };
                (activation != Predicate::False).then_some((
                    text,
                    Predicate::all(vec![condition, activation]),
                    capabilities,
                ))
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn alternatives(&self) -> Vec<super::ValueAlternative> {
        let mut result = Vec::new();
        alternative_views(self, Predicate::True, true, &mut result);
        result
    }

    pub(crate) fn go_type(&self) -> super::kinds::GoType {
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        runtime_type(&self.value, &mut remaining)
    }
}

fn runtime_type(value: &Value, remaining: &mut usize) -> super::kinds::GoType {
    use super::kinds::GoType;
    if *remaining == 0 {
        return GoType::Unknown;
    }
    *remaining -= 1;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => runtime_type(yes, remaining).joined(runtime_type(no, remaining)),
        ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
            Datum::Scalar {
                go_type,
                content: _,
            } => match go_type {
                ScalarType::Invalid | ScalarType::Nil => GoType::Nil,
                ScalarType::Bool => GoType::Bool,
                ScalarType::String => GoType::String,
                ScalarType::Int => GoType::Int,
                ScalarType::Int64 => GoType::Int64,
                ScalarType::Uint64 => GoType::Uint64,
                ScalarType::Float64 => GoType::Float64,
                ScalarType::Uint8 => GoType::Unknown,
            },
            Datum::Map { view, target: _ } => super::hosts::go_type(*view),
            Datum::Sequence(_) | Datum::Strings(_) => GoType::Slice,
            Datum::Text(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => GoType::String,
            Datum::Unknown(super::UnknownValue { types, aliases: _ }) => match types {
                super::TypeCoverage::Map(view) => super::hosts::go_type(*view),
                super::TypeCoverage::Sequence => GoType::Slice,
                super::TypeCoverage::Scalar(kind) => kind.query_type(),
                super::TypeCoverage::Unresolved | super::TypeCoverage::InputNonMap => {
                    GoType::Unknown
                }
            },
        },
    }
}
impl ScalarType {
    fn query_type(self) -> super::kinds::GoType {
        use super::kinds::GoType;
        match self {
            Self::Invalid | Self::Nil => GoType::Nil,
            Self::Bool => GoType::Bool,
            Self::String => GoType::String,
            Self::Int => GoType::Int,
            Self::Int64 => GoType::Int64,
            Self::Uint64 => GoType::Uint64,
            Self::Float64 => GoType::Float64,
            Self::Uint8 => GoType::Unknown,
        }
    }
}
#[cfg(test)]
impl super::ValueAlternative {
    pub(crate) fn condition(&self) -> &Predicate {
        &self.condition
    }
    pub(crate) fn value(&self) -> &FrozenValue {
        &self.value
    }
    pub(crate) fn coverage_exact(&self) -> bool {
        self.coverage_exact
    }
}
// A skipped nil ancestor and its absent descendant have the same source content.
// Consuming operations still see the invalid entry in the value DAG.
fn selector_source_identity<'a>(value: &'a Value, remaining: &mut usize) -> Option<&'a ValuesPath> {
    if *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf { datum: _, origin }) => origin.identity.as_ref(),
        ValueNode::Select { decision, yes, no } => {
            if decision.coverage != Coverage::Exact
                || decision.when_true.contains_approximation()
                || decision.when_false.contains_approximation()
                || !no.is_invalid()
            {
                return None;
            }
            let path = selector_source_identity(yes, remaining)?;
            let present = ancestor_nil_domain(&decision.when_true, path, remaining)?;
            (present.normalize_boolean() == Predicate::True
                && decision.when_false.clone().normalize_boolean()
                    == decision.when_true.negated().normalize_boolean())
            .then_some(path)
        }
    }
}

/// Projects ancestor nil tests assuming the descendant exists, or abstains at the query bound.
pub(super) fn without_ancestor_nil(predicate: &Predicate, path: &ValuesPath) -> Option<Predicate> {
    let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
    ancestor_nil_domain(predicate, path, &mut remaining).map(Predicate::normalize_boolean)
}

fn ancestor_nil_domain(
    predicate: &Predicate,
    path: &ValuesPath,
    remaining: &mut usize,
) -> Option<Predicate> {
    use helm_schema_core::PredicateKind;
    if *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    Some(match predicate.kind() {
        PredicateKind::Guard(
            Guard::Absent { path: ancestor }
            | Guard::Eq {
                path: ancestor,
                value: GuardValue::Null,
            },
        ) if ancestor.segments().len() < path.segments().len()
            && ancestor
                .segments()
                .zip(path.segments())
                .all(|(left, right)| left == right) =>
        {
            Predicate::False
        }
        PredicateKind::And(parts) => Predicate::all(
            parts
                .iter()
                .map(|part| ancestor_nil_domain(part, path, remaining))
                .collect::<Option<Vec<_>>>()?,
        ),
        PredicateKind::Or(parts) => Predicate::Or(
            parts
                .iter()
                .map(|part| ancestor_nil_domain(part, path, remaining))
                .collect::<Option<Vec<_>>>()?,
        ),
        PredicateKind::Not(inner) => ancestor_nil_domain(inner, path, remaining)?.negated(),
        PredicateKind::True
        | PredicateKind::False
        | PredicateKind::Guard(_)
        | PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        } => predicate.clone(),
    })
}

fn visit_header_alternatives(
    value: &FrozenValue,
    condition: Predicate,
    decisions: &mut Vec<super::DecisionEdge>,
    visit: &mut impl FnMut(&FrozenValue, Predicate, &[super::DecisionEdge]),
) {
    if matches!(
        value.value.node.as_ref(),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _
        }
    ) && value.identity().is_some()
    {
        visit(value, condition, decisions);
        return;
    }
    match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => visit(value, condition, decisions),
        ValueNode::Select { decision, yes, no } => {
            for (taken, arm) in [(true, yes), (false, no)] {
                let predicate = if decision.coverage != Coverage::Exact {
                    Predicate::True
                } else if taken {
                    decision.when_true.clone()
                } else {
                    decision.when_false.clone()
                };
                let condition =
                    Predicate::all(vec![condition.clone(), predicate]).normalize_boolean();
                if condition == Predicate::False {
                    continue;
                }
                decisions.push(super::DecisionEdge {
                    test: Rc::clone(decision),
                    taken,
                });
                visit_header_alternatives(
                    &FrozenValue::at(Rc::clone(&value.heap), arm.clone()),
                    condition,
                    decisions,
                    visit,
                );
                decisions.pop();
            }
        }
    }
}
#[cfg(test)]
fn alternative_views(
    value: &FrozenValue,
    condition: Predicate,
    coverage_exact: bool,
    result: &mut Vec<super::ValueAlternative>,
) {
    if matches!(
        value.value.node.as_ref(),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _
        }
    ) && value.identity().is_some()
    {
        result.push(super::ValueAlternative {
            condition,
            value: value.clone(),
            coverage_exact,
        });
        return;
    }
    match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => result.push(super::ValueAlternative {
            condition,
            value: value.clone(),
            coverage_exact,
        }),
        ValueNode::Select { decision, yes, no } => {
            let guards = decision.certified_guards();
            let unconstrained = Predicate::True;
            let [when_true, when_false] = guards.unwrap_or([&unconstrained; 2]);
            for (arm, guard) in [(yes, when_true), (no, when_false)] {
                let branch =
                    Predicate::all(vec![condition.clone(), guard.clone()]).normalize_boolean();
                if branch != Predicate::False {
                    alternative_views(
                        &FrozenValue::at(Rc::clone(&value.heap), arm.clone()),
                        branch,
                        coverage_exact && guards.is_some(),
                        result,
                    );
                }
            }
            if guards.is_some() && decision.coverage != Coverage::Exact {
                let remainder =
                    Predicate::all(vec![condition, when_true.negated(), when_false.negated()])
                        .normalize_boolean();
                if remainder != Predicate::False {
                    result.push(super::ValueAlternative {
                        condition: remainder,
                        value: value.clone(),
                        coverage_exact: false,
                    });
                }
            }
        }
    }
}

impl State {
    pub(super) fn lookup_field(&self, value: &Value, key: &str) -> Option<Field> {
        let value = self.consumed_for_field(value, key);
        self.lookup_consumed_field(&value, key)
    }

    fn lookup_consumed_field(&self, value: &Value, key: &str) -> Option<Field> {
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => Some(Field::select(
                Rc::clone(decision),
                self.lookup_consumed_field(yes, key)
                    .unwrap_or(Field::Unknown),
                self.lookup_consumed_field(no, key)
                    .unwrap_or(Field::Unknown),
            )),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: Some(id),
                        view: _,
                    },
                origin: _,
            }) => Some(self.consumed_field(&self.heap.version.field(id, key))),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: None,
                        view: _,
                    },
                origin: _,
            }) => Some(Field::Absent),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Sequence(_)
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
                    | Datum::Unknown(_),
                origin: _,
            }) => None,
        }
    }
    pub(super) fn get_field(&mut self, value: &Value, key: &str) -> Value {
        let mut enclosing = Vec::new();
        let value = self.consumed_for_field_under(value, key, &mut enclosing);
        self.get_consumed_field(&value, key, &mut enclosing)
    }

    fn get_consumed_field(
        &mut self,
        value: &Value,
        key: &str,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
    ) -> Value {
        let layered = self.layered_member(value, key);
        let stored = if let Some(field) = layered {
            let present = self.layered_presence(&field);
            let field = self.consumed_field(&field);
            Some(Field::select(self.test(&present), field, Field::Absent))
        } else {
            matches!(value.node.as_ref(), ValueNode::Leaf(_))
                .then(|| self.lookup_consumed_field(value, key))
                .flatten()
        };
        if let Some(field) = &stored
            && !field_needs_unknown(field)
        {
            if key.is_empty()
                && matches!(
                    value.node.as_ref(),
                    ValueNode::Leaf(
                        Leaf {
                            datum: Datum::Map {
                                target: Some(_),
                                view: _
                            },
                            origin: _,
                        } | Leaf {
                            datum: _,
                            origin: super::Origin {
                                derivation: _,
                                identity: Some(_),
                                influences: _,
                                lost: _,
                                read: _,
                            }
                        }
                    )
                )
            {
                self.record_container_read(value);
            }
            let result = self.consumed_under(
                &field_value(field.clone(), &Value::unknown(), &Value::string("")),
                enclosing,
            );
            self.record_value_read(&result, super::ReadCoverage::ExactPath);
            return result;
        }
        let result = match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                if let Some(taken) = self.active_implies_decision(decision) {
                    let branch = if taken { yes } else { no };
                    self.get_consumed_field(branch, key, enclosing)
                } else {
                    enclosing.push((Rc::clone(decision), true));
                    let yes_value = self.get_consumed_field(yes, key, enclosing);
                    enclosing.pop();
                    enclosing.push((Rc::clone(decision), false));
                    let no_value = self.get_consumed_field(no, key, enclosing);
                    enclosing.pop();
                    self.simplify_lookup_select(Rc::clone(decision), yes_value, no_value)
                }
            }
            ValueNode::Leaf(Leaf { datum, origin }) => {
                let unknown = self.get_unknown_leaf_field(value, datum, origin, key);
                stored.map_or(unknown.clone(), |field| {
                    self.consumed(&field_value(field, &unknown, &Value::string("")))
                })
            }
        };
        self.record_value_read(&result, super::ReadCoverage::ExactPath);
        result
    }

    fn get_unknown_leaf_field(
        &mut self,
        value: &Value,
        datum: &Datum,
        origin: &super::Origin,
        key: &str,
    ) -> Value {
        let child = if let Some(path) = &origin.identity {
            let id = self
                .heap
                .arena
                .input_objects
                .borrow()
                .get(path)
                .map(|backing| backing.object.clone());
            self.unknown_child_value(id.as_ref(), Some(path), key)
        } else if let Datum::Map {
            target: Some(id),
            view: _,
        } = datum
        {
            let path = self.heap.arena.input_paths.borrow().get(id).cloned();
            let mut child = self.unknown_child_value(Some(id), path.as_ref(), key);
            if path.is_none() {
                let mut inputs = child.inputs();
                inputs.extend(value.inputs());
                child = child.with_influences(inputs, lost!(flat FieldAccess));
            }
            child
        } else {
            return Value::influenced(self.heap.freeze(value).inputs(), lost!(flat FieldAccess));
        };
        let present = self.presence_of_consumed_field(value, key);
        // Sprig's `get` answers an absent key with the empty string.
        Value::select(self.test(&present), child, Value::string(""))
    }

    pub(super) fn field_presence(&mut self, value: &Value, key: &str) -> Value {
        let value = self.consumed_for_field(value, key);
        self.presence_of_consumed_field(&value, key)
    }

    fn presence_of_consumed_field(&mut self, value: &Value, key: &str) -> Value {
        self.record_consumed_field_read(value, key);
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            if let Some(taken) = self.active_implies_decision(decision) {
                return self.presence_of_consumed_field(if taken { yes } else { no }, key);
            }
            let yes_presence = self.presence_of_consumed_field(yes, key);
            let no_presence = self.presence_of_consumed_field(no, key);
            return self.simplify_lookup_select(Rc::clone(decision), yes_presence, no_presence);
        }
        if let Some(field) = self.layered_member(value, key) {
            return self.layered_presence(&field);
        }
        let field = self.lookup_consumed_field(value, key);
        let path = match &field {
            Some(Field::Select { .. } | Field::Unknown) | None => {
                self.untouched_consumed_child_identity(value, key)
            }
            Some(Field::Present(_)) => return Value::literal(GuardValue::Bool(true)),
            Some(Field::Absent) => return Value::literal(GuardValue::Bool(false)),
        };
        let unknown = if let Some(path) = path.and_then(|path| path.parent()) {
            let predicate = Predicate::from(Guard::HasKey {
                path,
                key: key.to_owned(),
            });
            let decision =
                self.heap
                    .arena
                    .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
            Value::select(
                decision,
                Value::literal(GuardValue::Bool(true)),
                Value::literal(GuardValue::Bool(false)),
            )
        } else {
            Value::influenced(self.heap.freeze(value).inputs(), lost!(flat FieldAccess))
        };
        field.map_or(unknown.clone(), |field| {
            self.consumed(&field_presence_value(field, &unknown))
        })
    }

    #[cfg(test)]
    pub(super) fn untouched_child_identity(&self, value: &Value, key: &str) -> Option<ValuesPath> {
        let value = self.consumed_for_field(value, key);
        if matches!(
            self.lookup_consumed_field(&value, key),
            Some(Field::Present(_) | Field::Absent | Field::Select { .. })
        ) {
            return None;
        }
        self.untouched_consumed_child_identity(&value, key)
    }

    fn untouched_map_child_identity(&self, value: &Value, key: &str) -> Option<ValuesPath> {
        let value = self.consumed_for_field(value, key);
        self.untouched_consumed_child_identity(&value, key)
    }

    fn untouched_consumed_child_identity(&self, value: &Value, key: &str) -> Option<ValuesPath> {
        if matches!(
            value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::InputNonMap,
                    aliases: _,
                }) | Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _
                    },
                origin: _,
            })
        ) {
            return None;
        }
        if key.is_empty() {
            return None;
        }
        if let Some(path) = value.identity() {
            let id = self
                .heap
                .arena
                .input_objects
                .borrow()
                .get(path)
                .map(|backing| backing.object.clone());
            if let Some(object) = id.as_ref().and_then(|id| self.heap.version.object(id))
                && !matches!(
                    object.data,
                    ObjectData::Map {
                        fields: _,
                        remainder: super::Remainder::Input,
                    }
                )
            {
                return None;
            }
            let mut child = path.clone();
            child.push(key);
            return Some(child);
        }
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(id),
                    view: _,
                },
            origin: _,
        }) = value.node.as_ref()
        else {
            return None;
        };
        if !matches!(
            self.heap
                .version
                .object(id)
                .as_deref()
                .map(|object| &object.data),
            Some(ObjectData::Map {
                remainder: super::Remainder::Input,
                ..
            })
        ) {
            return None;
        }
        let mut path = self.heap.arena.input_paths.borrow().get(id)?.clone();
        path.push(key);
        Some(path)
    }

    fn active_implies_decision(&self, decision: &FrozenTest) -> Option<bool> {
        if let Some(outcome) = decision.constant_outcome() {
            return Some(outcome);
        }
        if decision.coverage != Coverage::Exact
            || decision.when_true.contains_approximation()
            || decision.when_false.contains_approximation()
            || decision.when_true.node_work(256).is_none()
        {
            return None;
        }
        let targets = decision.when_true.value_paths();
        if targets.is_empty() {
            return None;
        }
        let mut context = Vec::new();
        let mut context_work = 0_usize;
        for link in self.active.links().into_iter().rev().take(64) {
            if !link.kind().in_file_survival() {
                continue;
            }
            let predicate = link.edge().test.possible_predicate(link.edge().taken);
            if predicate.contains_approximation() {
                continue;
            }
            let Some(work) = predicate.node_work(256) else {
                continue;
            };
            if !predicate.value_paths().iter().any(|path| {
                targets.iter().any(|target| {
                    path == target || path.is_descendant_of(target) || target.is_descendant_of(path)
                })
            }) {
                continue;
            }
            // Check single-link implication first so unrelated large links on the path cannot
            // crowd out a direct implication such as `HasKey(p, k) => Truthy(p)`.
            if self.lookup_predicate_implies(&predicate, &decision.when_true) {
                return Some(true);
            }
            if self.lookup_predicate_implies(&predicate, &decision.when_false) {
                return Some(false);
            }
            if context.len() < 16 && context_work.saturating_add(work) <= 384 {
                context_work = context_work.saturating_add(work);
                context.push(predicate);
            }
        }
        if context.len() < 2 {
            return None;
        }
        let implies = |conclusion: &Predicate| {
            let premise = Predicate::all(context.clone());
            premise.node_work(512).is_some()
                && self
                    .heap
                    .arena
                    .predicate_memo
                    .exactly_implies(&premise, conclusion)
        };
        if implies(&decision.when_true) {
            Some(true)
        } else if implies(&decision.when_false) {
            Some(false)
        } else {
            None
        }
    }

    fn lookup_predicate_implies(&self, premise: &Predicate, conclusion: &Predicate) -> bool {
        if premise.contains_approximation()
            || conclusion.contains_approximation()
            || premise.node_work(256).is_none()
            || conclusion.node_work(256).is_none()
        {
            return false;
        }
        self.heap
            .arena
            .predicate_memo
            .exactly_implies(premise, conclusion)
    }

    /// Simplifies a key lookup joined across map alternatives: collapses identical arms and drops
    /// an outer decision when an inner lookup arm's decision implies the outer outcome and its
    /// fallback subsumes the sibling arm.
    fn simplify_lookup_select(&self, decision: Rc<FrozenTest>, yes: Value, no: Value) -> Value {
        if lookup_values_equivalent(&yes, &no) {
            return yes;
        }
        if decision.coverage == Coverage::Exact {
            if let ValueNode::Select {
                decision: inner,
                yes: inner_yes,
                no: inner_no,
            } = yes.node.as_ref()
                && inner.coverage == Coverage::Exact
                && (lookup_value_subsumes(inner_no, &no)
                    && self.lookup_predicate_implies(&inner.when_true, &decision.when_true)
                    || lookup_value_subsumes(inner_yes, &no)
                        && self.lookup_predicate_implies(&inner.when_false, &decision.when_true))
            {
                return yes;
            }
            if let ValueNode::Select {
                decision: inner,
                yes: inner_yes,
                no: inner_no,
            } = no.node.as_ref()
                && inner.coverage == Coverage::Exact
                && (lookup_value_subsumes(inner_no, &yes)
                    && self.lookup_predicate_implies(&inner.when_true, &decision.when_false)
                    || lookup_value_subsumes(inner_yes, &yes)
                        && self.lookup_predicate_implies(&inner.when_false, &decision.when_false))
            {
                return no;
            }
        }
        Value::select(decision, yes, no)
    }
}

fn lookup_value_subsumes(wider: &Value, narrower: &Value) -> bool {
    if lookup_values_equivalent(wider, narrower) {
        return true;
    }
    matches!(
        (wider.node.as_ref(), narrower.node.as_ref()),
        (
            ValueNode::Leaf(Leaf {
                datum: Datum::Scalar {
                    go_type: wider_type,
                    content: None,
                },
                origin: wider_origin,
            }),
            ValueNode::Leaf(Leaf {
                datum: Datum::Scalar {
                    go_type: narrower_type,
                    content: Some(_),
                },
                origin: narrower_origin,
            }),
        ) if wider_type == narrower_type
            && wider_origin.identity.is_none()
            && narrower_origin.identity.is_none()
            && wider_origin.derivation.is_none()
            && narrower_origin.derivation.is_none()
    )
}

fn lookup_values_equivalent(left: &Value, right: &Value) -> bool {
    if Rc::ptr_eq(&left.node, &right.node) || left == right {
        return true;
    }
    match (left.node.as_ref(), right.node.as_ref()) {
        (
            ValueNode::Leaf(Leaf {
                datum: left_datum,
                origin: left_origin,
            }),
            ValueNode::Leaf(Leaf {
                datum: right_datum,
                origin: right_origin,
            }),
        ) => {
            left_datum == right_datum
                && left.constant().is_some()
                && left_origin.identity.is_none()
                && right_origin.identity.is_none()
                && left_origin.derivation.is_none()
                && right_origin.derivation.is_none()
        }
        _ => false,
    }
}

pub(super) fn field_presence_value(field: Field, unknown: &Value) -> Value {
    match field {
        Field::Present(_) => Value::literal(GuardValue::Bool(true)),
        Field::Absent => Value::literal(GuardValue::Bool(false)),
        Field::Unknown => unknown.clone(),
        Field::Select { decision, yes, no } => {
            let mut memo = AHashMap::new();
            let yes = field_presence_value_memo(&yes, unknown, &mut memo);
            let no = field_presence_value_memo(&no, unknown, &mut memo);
            Value::select(decision, yes, no)
        }
    }
}

fn field_presence_value_memo(
    field: &Field,
    unknown: &Value,
    memo: &mut AHashMap<*const Field, Value>,
) -> Value {
    match field {
        Field::Present(_) => Value::literal(GuardValue::Bool(true)),
        Field::Absent => Value::literal(GuardValue::Bool(false)),
        Field::Unknown => unknown.clone(),
        Field::Select { decision, yes, no } => {
            let key = std::ptr::from_ref(field);
            if let Some(cached) = memo.get(&key) {
                return cached.clone();
            }
            let yes = field_presence_value_memo(yes, unknown, memo);
            let no = field_presence_value_memo(no, unknown, memo);
            let value = Value::select(Rc::clone(decision), yes, no);
            memo.insert(key, value.clone());
            value
        }
    }
}

fn extend_aliases(
    aliases: &super::Reach,
    heap: &super::HeapVersion,
    objects: &mut Vec<super::ObjectId>,
    inputs: &mut BTreeSet<ValuesPath>,
    expanded_render_graph: &mut bool,
) {
    match aliases {
        super::Reach::Bounded(reach) => {
            objects.extend(reach.objects.iter().cloned());
            if !reach.inputs.is_empty() {
                inputs.extend(reach.inputs.iter().cloned());
                heap.input_paths.visit(|id, path| {
                    if reach
                        .inputs
                        .iter()
                        .any(|prefix| path == prefix || path.is_descendant_of(prefix))
                    {
                        objects.push(id.clone());
                    }
                });
            }
        }
        super::Reach::Top => {
            if !*expanded_render_graph {
                *expanded_render_graph = true;
                objects.extend(heap.store.objects());
            }
        }
    }
}
const QUERY_GEN_RETAIN_CAP: usize = 16_384;

#[derive(Clone, Copy, Default)]
struct QueryGenSlot {
    key: u64,
    generation: u32,
}

struct QueryGenU64Set {
    slots: Vec<QueryGenSlot>,
    generation: u32,
    len: usize,
    shift: u32,
}

impl Default for QueryGenU64Set {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            generation: 1,
            len: 0,
            shift: 64,
        }
    }
}

impl QueryGenU64Set {
    #[inline]
    fn bucket(key: u64, shift: u32) -> usize {
        usize::try_from(key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> shift).unwrap_or(0)
    }

    #[inline]
    fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        self.len = 0;
        let (next, wrapped) = self.generation.overflowing_add(1);
        if wrapped || next == 0 {
            self.slots.fill(QueryGenSlot::default());
            self.generation = 1;
        } else {
            self.generation = next;
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_len = if self.slots.is_empty() {
            64
        } else {
            self.slots.len() * 2
        };
        let new_shift = 64 - new_len.trailing_zeros();
        let mask = new_len - 1;
        let generation = self.generation;
        let mut next = vec![QueryGenSlot::default(); new_len];
        for slot in &self.slots {
            if slot.generation != generation {
                continue;
            }
            let mut index = Self::bucket(slot.key, new_shift);
            while let Some(target) = next.get_mut(index) {
                if target.generation == 0 {
                    *target = QueryGenSlot {
                        key: slot.key,
                        generation: 1,
                    };
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        self.slots = next;
        self.generation = 1;
        self.shift = new_shift;
    }

    #[inline]
    fn insert(&mut self, key: u64) -> bool {
        if self.slots.is_empty() || (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let generation = self.generation;
        let mut index = Self::bucket(key, self.shift);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return false;
            };
            if slot.generation != generation {
                *slot = QueryGenSlot { key, generation };
                self.len += 1;
                return true;
            }
            if slot.key == key {
                return false;
            }
            index = (index + 1) & mask;
        }
    }
}

#[derive(Default)]
struct InputCollectScratch {
    objects: QueryGenU64Set,
    values: QueryGenU64Set,
    input_sets: QueryGenU64Set,
    fields: QueryGenU64Set,
}

thread_local! {
    static INPUT_COLLECT_SCRATCH: std::cell::RefCell<InputCollectScratch> =
        std::cell::RefCell::default();
}

struct InputCollectScratchGuard {
    tables: InputCollectScratch,
}

impl InputCollectScratchGuard {
    fn take() -> Self {
        let tables = INPUT_COLLECT_SCRATCH
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .map(|mut guard| std::mem::take(&mut *guard))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self { tables }
    }
}

impl Drop for InputCollectScratchGuard {
    fn drop(&mut self) {
        let mut tables = std::mem::take(&mut self.tables);
        for set in [
            &mut tables.objects,
            &mut tables.values,
            &mut tables.input_sets,
            &mut tables.fields,
        ] {
            set.clear();
            if set.slots.len() > QUERY_GEN_RETAIN_CAP {
                *set = QueryGenU64Set::default();
            }
        }
        let _ = INPUT_COLLECT_SCRATCH.try_with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                *guard = tables;
            }
        });
    }
}

fn field_inputs_with_budget(
    field: &Field,
    seen: &mut QueryGenU64Set,
    values: &mut Vec<Value>,
    budget: &mut super::work::WorkBudget,
) -> bool {
    match field {
        Field::Present(value) => {
            if !budget.charge(1) {
                return false;
            }
            values.push(value.clone());
            return true;
        }
        Field::Absent | Field::Unknown => return budget.charge(1),
        Field::Select {
            decision: _,
            yes,
            no,
        } if !matches!(yes.as_ref(), Field::Select { .. })
            && !matches!(no.as_ref(), Field::Select { .. }) =>
        {
            // Fast path for depth-1 Select leaves without allocating a stack or touching `seen`.
            // Note the stack loop pops `no` before `yes`, so mirror that order.
            if !budget.charge(1) {
                return false;
            }
            if !budget.charge(1) {
                return false;
            }
            if let Field::Present(value) = no.as_ref() {
                values.push(value.clone());
            }
            if !std::ptr::eq(yes.as_ref(), no.as_ref()) {
                if !budget.charge(1) {
                    return false;
                }
                if let Field::Present(value) = yes.as_ref() {
                    values.push(value.clone());
                }
            }
            return true;
        }
        Field::Select {
            decision: _,
            yes: _,
            no: _,
        } => {}
    }
    seen.clear();
    let mut pending = Vec::with_capacity(8);
    pending.push(field);
    while let Some(field) = pending.pop() {
        let key = (std::ptr::from_ref(field).addr() as u64).rotate_right(3);
        if !seen.insert(key) {
            continue;
        }
        if !budget.charge(1) {
            return false;
        }
        match field {
            Field::Present(value) => values.push(value.clone()),
            Field::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes.as_ref(), no.as_ref()]),
            Field::Unknown | Field::Absent => {}
        }
    }
    true
}

impl State {
    pub(super) fn consumed_field(&self, field: &Field) -> Field {
        specialize_field(field, &self.heap.arena.path_guard(&self.active))
    }

    pub(super) fn map_length(&self, value: &Value) -> Option<Value> {
        let value = self.consumed_contents(value);
        self.map_length_of_consumed(&value)
    }

    fn map_length_of_consumed(&self, value: &Value) -> Option<Value> {
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => Some(Value::select(
                Rc::clone(decision),
                self.map_length_of_consumed(yes)?,
                self.map_length_of_consumed(no)?,
            )),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: None,
                        view: _,
                    },
                origin: _,
            }) => Some(Value::literal(GuardValue::Int(0))),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: Some(id),
                        view: _,
                    },
                origin: _,
            }) => {
                let storage = self.heap.version.object(id)?;
                let ObjectData::Map {
                    fields,
                    remainder: super::Remainder::Closed,
                } = &storage.data
                else {
                    return None;
                };
                let mut length = Value::literal(GuardValue::Int(0));
                for field in fields.values() {
                    let presence = field_length(&self.consumed_field(field));
                    length = add_lengths(&length, &presence, &mut 255);
                }
                Some(length)
            }
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Sequence(_)
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
                    | Datum::Unknown(_),
                origin: _,
            }) => None,
        }
    }
}

fn specialize_field(field: &Field, guard: &super::guard::RuntimeGuard) -> Field {
    if !matches!(field, Field::Select { .. }) {
        return field.clone();
    }
    let mut memo = AHashMap::new();
    let mut outcomes = AHashMap::new();
    specialize_field_memo(field, guard, &mut memo, &mut outcomes)
}

fn specialize_field_memo(
    field: &Field,
    guard: &super::guard::RuntimeGuard,
    memo: &mut AHashMap<*const Field, Field>,
    outcomes: &mut AHashMap<*const FrozenTest, Option<bool>>,
) -> Field {
    match field {
        Field::Absent => Field::Absent,
        Field::Unknown => Field::Unknown,
        Field::Present(value) => Field::Present(value.clone()),
        Field::Select { decision, yes, no } => {
            let key = std::ptr::from_ref(field);
            if let Some(cached) = memo.get(&key) {
                return cached.clone();
            }
            let resolved = *outcomes
                .entry(Rc::as_ptr(decision))
                .or_insert_with(|| guard.implies_test(decision));
            let result = match resolved {
                Some(true) => specialize_field_memo(yes, guard, memo, outcomes),
                Some(false) => specialize_field_memo(no, guard, memo, outcomes),
                None => {
                    let next_yes = specialize_field_memo(yes, guard, memo, outcomes);
                    let next_no = specialize_field_memo(no, guard, memo, outcomes);
                    if next_yes.shares_storage(yes) && next_no.shares_storage(no) {
                        field.clone()
                    } else {
                        Field::select(Rc::clone(decision), next_yes, next_no)
                    }
                }
            };
            memo.insert(key, result.clone());
            result
        }
    }
}

fn field_length(field: &Field) -> Value {
    match field {
        Field::Absent => Value::literal(GuardValue::Int(0)),
        Field::Present(_) => Value::literal(GuardValue::Int(1)),
        Field::Unknown => Value::unknown(),
        Field::Select { decision, yes, no } => {
            let mut memo = AHashMap::new();
            let yes = field_length_memo(yes, &mut memo);
            let no = field_length_memo(no, &mut memo);
            Value::select(Rc::clone(decision), yes, no)
        }
    }
}

fn field_length_memo(field: &Field, memo: &mut AHashMap<*const Field, Value>) -> Value {
    match field {
        Field::Absent => Value::literal(GuardValue::Int(0)),
        Field::Present(_) => Value::literal(GuardValue::Int(1)),
        Field::Unknown => Value::unknown(),
        Field::Select { decision, yes, no } => {
            let key = std::ptr::from_ref(field);
            if let Some(cached) = memo.get(&key) {
                return cached.clone();
            }
            let yes = field_length_memo(yes, memo);
            let no = field_length_memo(no, memo);
            let value = Value::select(Rc::clone(decision), yes, no);
            memo.insert(key, value.clone());
            value
        }
    }
}

pub(super) fn add_lengths(left: &Value, right: &Value, remaining: &mut usize) -> Value {
    if *remaining == 0 {
        return Value::unknown();
    }
    *remaining -= 1;
    match (left.node.as_ref(), right.node.as_ref()) {
        (ValueNode::Select { decision, yes, no }, _) => Value::select(
            Rc::clone(decision),
            add_lengths(yes, &right.under(decision, true), remaining),
            add_lengths(no, &right.under(decision, false), remaining),
        ),
        (_, ValueNode::Select { decision, yes, no }) => Value::select(
            Rc::clone(decision),
            add_lengths(left, yes, remaining),
            add_lengths(left, no, remaining),
        ),
        (ValueNode::Leaf(_), ValueNode::Leaf(_)) => match (left.constant(), right.constant()) {
            (Some(GuardValue::Int(left)), Some(GuardValue::Int(right))) => left
                .checked_add(*right)
                .map_or_else(Value::unknown, |length| {
                    Value::literal(GuardValue::Int(length))
                }),
            _ => Value::unknown(),
        },
    }
}

fn collect_value_children(
    value: &Value,
    heap: &super::HeapVersion,
    include_unknown_aliases: bool,
    values: &mut Vec<Value>,
    objects: &mut Vec<super::ObjectId>,
    inputs: &mut BTreeSet<ValuesPath>,
    expanded_render_graph: &mut bool,
) {
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            values.push(yes.clone());
            values.push(no.clone());
        }
        ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
            Datum::Map {
                target: Some(id),
                view: _,
            }
            | Datum::Strings(super::StringSlice {
                backing: id,
                start: _,
                length: _,
                capacity: _,
            })
            | Datum::Slot {
                backing: id,
                index: _,
            } => objects.push(id.clone()),
            Datum::Sequence(super::InterfaceSequence {
                storage,
                start: _,
                length: _,
                capacity: _,
            }) => {
                if let Some(items) = storage {
                    values.extend(items.iter().cloned());
                }
            }
            Datum::Unknown(super::UnknownValue { types: _, aliases }) => {
                // Mutation reachability does not describe the value's input provenance.
                if include_unknown_aliases {
                    extend_aliases(aliases, heap, objects, inputs, expanded_render_graph);
                }
            }
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Map {
                target: None,
                view: _,
            } => {}
        },
    }
}

fn known_nonmap_receiver(datum: &Datum) -> bool {
    matches!(
        datum,
        Datum::Scalar {
            go_type: _,
            content: _
        } | Datum::Text(_)
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::InputNonMap
                    | super::TypeCoverage::Scalar(_)
                    | super::TypeCoverage::Sequence,
                aliases: _,
            })
    )
}

fn evaluated_member_entry(state: &State, value: &Value, remaining: &mut usize) -> Value {
    if *remaining == 0 {
        return Value::influenced(
            state.heap.freeze(value).inputs(),
            lost!(flat FieldAccess, ExecutionAlternatives),
        );
    }
    if value.is_invalid() {
        return value.clone();
    }
    *remaining -= 1;
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            evaluated_member_entry(state, yes, remaining),
            evaluated_member_entry(state, no, remaining),
        ),
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            let Some(path) = origin.identity.as_ref().filter(|path| {
                path.segments()
                    .any(helm_schema_core::Segment::is_each_member)
            }) else {
                return value.clone();
            };
            let nil = super::kinds::input_nil_predicate(path);
            let decision = state
                .heap
                .arena
                .decision(nil.clone(), nil.negated(), Coverage::Exact);
            Value::select(
                decision,
                Value::invalid_with_origin(origin.clone()),
                value.clone(),
            )
        }
    }
}

fn selector_entry_domain(value: &Value, remaining: &mut usize) -> Option<Predicate> {
    if *remaining == 0 {
        return None;
    }
    if value.is_invalid() {
        return Some(Predicate::False);
    }
    *remaining -= 1;
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            if decision.coverage != Coverage::Exact
                || decision.when_true.contains_approximation()
                || decision.when_false.contains_approximation()
            {
                return None;
            }
            let yes = selector_entry_domain(yes, remaining)?;
            let no = selector_entry_domain(no, remaining)?;
            Some(
                Predicate::Or(vec![
                    Predicate::all(vec![decision.when_true.clone(), yes]),
                    Predicate::all(vec![decision.when_false.clone(), no]),
                ])
                .normalize_boolean(),
            )
        }
        ValueNode::Leaf(Leaf { datum, origin }) => {
            if let Some(path) = &origin.identity {
                if path.segments().next().is_none() || path.item_parent().is_some() {
                    return Some(Predicate::True);
                }
                return Some(super::kinds::input_nil_predicate(path).negated());
            }
            // Typed nil maps still perform map lookup; only an invalid entry skips the chain.
            if matches!(
                datum,
                Datum::Map { view: _, target: _ }
                    | Datum::Unknown(super::UnknownValue {
                        types: super::TypeCoverage::Map(_),
                        aliases: _,
                    })
            ) {
                return Some(Predicate::True);
            }
            super::kinds::nilness(value).map(|nil| {
                if nil {
                    Predicate::False
                } else {
                    Predicate::True
                }
            })
        }
    }
}

fn requirement_domain(kind: RequirementKind, member: bool) -> Option<super::ConsumptionDomain> {
    use helm_schema_core::FailValueRequirement;
    let (preimage, requires_presence) = match kind {
        RequirementKind::Selector
        | RequirementKind::StringIndex
        | RequirementKind::MapArgument { .. } => {
            let allows_nil =
                matches!(kind, RequirementKind::MapArgument { allows_nil: true }) && !member;
            (
                FailValueRequirement::MemberHost {
                    handled_kinds: if allows_nil {
                        vec!["null".to_owned()]
                    } else {
                        Vec::new()
                    },
                    complete_domain: true,
                },
                !allows_nil,
            )
        }
        RequirementKind::IntIndex { index } => (int_index_requirement(index), true),
        RequirementKind::NullableSliceArgument => (
            FailValueRequirement::AnyOf(vec![
                vec![FailValueRequirement::SchemaTypeEvenNull("array".to_owned())],
                vec![FailValueRequirement::SchemaTypeEvenNull("null".to_owned())],
            ]),
            false,
        ),
        RequirementKind::Range { allow_integer } => {
            (FailValueRequirement::Iterable { allow_integer }, false)
        }
        RequirementKind::Length => (
            FailValueRequirement::AnyOf(
                ["array", "object", "string"]
                    .into_iter()
                    .map(|kind| vec![FailValueRequirement::SchemaTypeEvenNull(kind.to_owned())])
                    .collect(),
            ),
            true,
        ),
        RequirementKind::Required => (
            FailValueRequirement::AnyOf(vec![vec![
                FailValueRequirement::NotEquals(GuardValue::Null),
                FailValueRequirement::NotEquals(GuardValue::String(String::new())),
            ]]),
            true,
        ),
        RequirementKind::StrictArgument { kind, allows_nil } => {
            let schema_type = match kind {
                super::kinds::GoType::String => "string",
                super::kinds::GoType::Bool => "boolean",
                super::kinds::GoType::Slice => "array",
                super::kinds::GoType::Map => "object",
                super::kinds::GoType::Int
                | super::kinds::GoType::Int64
                | super::kinds::GoType::Uint64 => "integer",
                super::kinds::GoType::Float64 => "number",
                super::kinds::GoType::Nil => "null",
                super::kinds::GoType::Unknown => return None,
            };
            let allows_nil = allows_nil && !member;
            let required = FailValueRequirement::SchemaTypeEvenNull(schema_type.to_owned());
            let preimage = if allows_nil {
                FailValueRequirement::AnyOf(vec![
                    vec![required],
                    vec![FailValueRequirement::SchemaTypeEvenNull("null".to_owned())],
                ])
            } else {
                required
            };
            (preimage, !allows_nil)
        }
        RequirementKind::KnownAny => return Some(super::ConsumptionDomain::KnownAny),
        RequirementKind::OpaqueBlockText => {
            return Some(super::ConsumptionDomain::Opaque {
                reason: "executed block scalar text".to_owned(),
            });
        }
        RequirementKind::ComparisonFailure => return Some(super::ConsumptionDomain::KnownFailure),
    };
    Some(super::ConsumptionDomain::Known {
        preimage,
        requires_presence,
    })
}

fn int_index_requirement(index: usize) -> helm_schema_core::FailValueRequirement {
    use helm_schema_core::FailValueRequirement;
    // Go's `index` on an integer key indexes slices by element count and strings by UTF-8 byte
    // length (1..=4 bytes per Unicode code point). Every other kind and untyped nil aborts.
    let min_items = index.min(4096).saturating_add(1);
    let min_chars = u64::try_from(min_items.div_ceil(4)).ok();
    FailValueRequirement::AnyOf(vec![
        vec![FailValueRequirement::MatchesValue(std::sync::Arc::new(
            helm_schema_core::ValuePattern::Array {
                prefix: vec![helm_schema_core::ValuePattern::Any; min_items],
                items: Some(Box::new(helm_schema_core::ValuePattern::Any)),
            },
        ))],
        vec![FailValueRequirement::StringLengthBounds {
            min: min_chars,
            max: None,
        }],
    ])
}
