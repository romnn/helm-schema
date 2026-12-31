//! Contract claims lowered directly from the sealed executed YAML owner.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use helm_schema_core::{
    DYNAMIC_MAPPING_KEY_SEGMENT, DYNAMIC_MAPPING_VALUE_SEGMENT, Guard, GuardDnf, Predicate,
    PredicateKind, ValuePattern, ValuesPath, dynamic_mapping_value_path, sequence_item_path,
};
use helm_schema_syntax::{ScalarStyle, YamlNodeKind};

use crate::analysis_db::IrAnalysisDb;
use crate::contract::ContractIr;
use crate::resource_identity::PlacedResource;
use crate::value::yaml::{
    EmittedPiece, MappingEntry, NodeIx, PLACEMENT_ALLOWANCE, PayloadShape, PlacedDocument,
    PlacedSerialization, PlacedTerm,
};
use crate::value::{DocumentExecution, Observation, ObservationId};
use crate::{ContractProvenance, ContractUse, ValueKind, YamlPath};

/// A pathless input read observed during execution.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ValueRead {
    pub(crate) values_path: ValuesPath,
    pub(crate) kind: ValueKind,
    pub(crate) condition: GuardDnf,
    pub(crate) validity: Option<helm_schema_core::Validity>,
    pub(crate) resource: Option<crate::ResourceRef>,
    pub(crate) provenance: Vec<ContractProvenance>,
    pub(crate) dependency: bool,
}

struct AffixedPrint<'a> {
    input: &'a crate::value::FrozenValue,
    selected: Predicate,
    text: helm_schema_core::TextPreimage,
}

#[derive(Clone, Copy)]
struct ScalarTarget<'a, 'doc> {
    path: &'a YamlPath,
    kind: ValueKind,
    whole_occ: bool,
    prints: Option<&'a OnceCell<Vec<AffixedPrint<'doc>>>>,
    mapping_key: bool,
    /// Whether a part of the text has rows of its own. This one then adds only what the text
    /// says as a whole.
    in_parts: bool,
}

impl ScalarTarget<'_, '_> {
    fn accepts(self, policy: &crate::value::use_policy::RelationshipUse<'_>) -> bool {
        let known_key_text = !policy.digest
            && (!policy.stringified || policy.nil_omitting || policy.text_preimage.is_some());
        policy.capture.is_none()
            && policy.output_path.is_empty()
            && (!self.in_parts || policy.text_preimage.is_some())
            && (!self.mapping_key || known_key_text)
            && (policy.split_segment.is_none() || self.whole_occ && !self.mapping_key)
    }
}

#[tracing::instrument(skip_all, level = "debug", fields(source_path))]
pub(crate) fn project_execution_at_offset(
    _source: &str,
    source_path: Option<&str>,
    source_offset: usize,
    db: &IrAnalysisDb,
    execution: &DocumentExecution,
) -> ContractIr {
    let mut contract = ContractIr::default();
    let mut observed = execution.observed_facts().clone();
    let mut resource_outcomes = BTreeMap::new();
    let guarded_rows = RefCell::default();
    for document in execution.placed_documents() {
        let resources = crate::resource_identity::placed_resources_in(&document, execution, db);
        for resource in resources.iter().filter(|resource| !resource.is_default) {
            if let Some((choice, background, taken)) = opaque_resource_outcome(&resource.condition)
            {
                let [when_false, when_true]: &mut [bool; 2] = resource_outcomes
                    .entry((
                        resource.resource.clone(),
                        choice,
                        background,
                        document.validity.cloned(),
                    ))
                    .or_default();
                let seen = if taken { when_true } else { when_false };
                *seen = true;
            }
            observed
                .resources
                .insert(crate::observed_facts::ObservedResource {
                    condition: resource.condition.clone(),
                    validity: document.validity.cloned(),
                    resource: resource.resource.clone(),
                });
        }

        execution.with_relationship_query(PLACEMENT_ALLOWANCE, |query| {
            let projection = Projection {
                document,
                query: RefCell::new(query),
                execution,
                source_path,
                source_offset,
                db,
                resource_owners: RefCell::default(),
                guarded_rows: &guarded_rows,
                resources,
                depth: 0,
            };
            let mut rows = Vec::new();
            for index in projection.document.roots() {
                projection.node(index, &YamlPath(Vec::new()), &Predicate::True, &mut rows);
            }
            contract.extend_uses(rows);
        });
    }
    let projection_reads = execution.projection_reads();
    let dep_reads = projection_reads
        .iter()
        .filter(|read| read.dependency && !read.condition.is_never())
        .count();
    let main_reads = projection_reads
        .iter()
        .filter(|read| !read.dependency && !read.condition.is_never())
        .count();
    contract.reserve_dependency_uses(dep_reads);
    contract.reserve_uses(main_reads);
    for read in projection_reads {
        if read.condition.is_never() {
            continue;
        }
        let mut row = ContractUse::with_condition_and_provenances(
            read.values_path,
            YamlPath(Vec::new()),
            read.kind,
            read.condition,
            read.resource,
            read.provenance,
        );
        row.validity = read.validity;
        if read.dependency {
            contract.push_dependency_use(row);
        } else {
            contract.push(row);
        }
    }
    for ((resource, _, condition, validity), outcomes) in resource_outcomes {
        if outcomes == [true, true] {
            observed
                .resources
                .insert(crate::observed_facts::ObservedResource {
                    condition,
                    validity,
                    resource,
                });
        }
    }
    contract.absorb_observed_facts(&observed);
    contract
}

// A resource observed on both sides of one opaque output decision has the shared activation.
// Each layout keeps its own payload and lexical evidence.
fn opaque_resource_outcome(condition: &Predicate) -> Option<(Predicate, Predicate, bool)> {
    if !condition.contains_approximation() || condition.node_work(512).is_none() {
        return None;
    }
    let factors = match condition.kind() {
        PredicateKind::And(factors) => factors,
        _ => std::slice::from_ref(condition),
    };
    let mut background = Vec::new();
    let mut choice = None;
    for factor in factors {
        if !factor.contains_approximation() {
            background.push(factor.clone());
            continue;
        }
        let (atom, taken) = match factor.kind() {
            PredicateKind::Not(atom) => (atom, false),
            _ => (factor, true),
        };
        if choice.is_some()
            || !matches!(
                atom.kind(),
                PredicateKind::Approximate {
                    marker: _,
                    paths: _,
                    role: helm_schema_core::ApproximationRole::OutputBranch,
                    sound_subset: None,
                }
            )
        {
            return None;
        }
        choice = Some((atom.clone(), taken));
    }
    let (atom, taken) = choice?;
    Some((atom, Predicate::all(background), taken))
}

type GuardedRowCache = ahash::AHashMap<u64, Vec<(GuardDnf, Predicate, GuardDnf)>>;

struct Projection<'a, 'inputs> {
    document: PlacedDocument<'a>,
    query: RefCell<crate::value::relationship::RelationshipQuery<'a, 'inputs>>,
    execution: &'a DocumentExecution,
    source_path: Option<&'a str>,
    source_offset: usize,
    db: &'a IrAnalysisDb,
    resources: Vec<PlacedResource>,
    resource_owners: RefCell<ahash::AHashMap<NodeIx, Rc<[usize]>>>,
    guarded_rows: &'a RefCell<GuardedRowCache>,
    depth: usize,
}

impl<'a> Projection<'a, '_> {
    fn payload(
        &self,
        value: &'a crate::value::FrozenValue,
    ) -> Vec<crate::value::use_policy::RelationshipUse<'a>> {
        let mut uses: Vec<crate::value::use_policy::RelationshipUse<'a>> = Vec::new();
        for arm in self
            .query
            .borrow_mut()
            .placed_payload(value, PLACEMENT_ALLOWANCE)
        {
            let source = arm
                .source
                .path()
                .filter(|_| crate::losses::enabled())
                .cloned();
            match arm.destination() {
                Ok(destination) => {
                    if let Some(existing) = uses
                        .iter_mut()
                        .find(|existing| existing.same_payload(&destination))
                    {
                        existing.condition =
                            self.db.predicate_memo().normalize(Predicate::Or(vec![
                                existing.condition.clone(),
                                destination.condition,
                            ]));
                    } else {
                        uses.push(destination);
                    }
                }
                Err(lost) => crate::losses::record(lost, source.iter()),
            }
        }
        uses
    }

    fn node(
        &self,
        index: NodeIx,
        path: &YamlPath,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) {
        let Some(kind) = self.document.kind(index) else {
            return;
        };
        // Literal siblings still enter their parent's overwrite proof but cannot emit rows.
        if !self.document.has_hole(index) || self.document.in_repeat(index) {
            return;
        }
        let guard = self.db.predicate_memo().normalize(Predicate::all(vec![
            ambient.clone(),
            self.document.condition.clone(),
            self.document.selection_guard(index),
        ]));
        if guard == Predicate::False {
            return;
        }
        let text = self.document.slot_text_guard(index).map(|text| {
            Predicate::all(vec![ambient.clone(), self.document.condition.clone(), text])
        });
        let rows = self.serialized(index, path, &guard, text.as_ref());
        if !rows.is_empty() {
            contract.extend(rows);
            return;
        }
        match kind {
            YamlNodeKind::Mapping | YamlNodeKind::FlowMapping => {
                self.mapping(index, path, &guard, contract);
            }
            YamlNodeKind::Sequence | YamlNodeKind::FlowSequence => {
                let path = sequence_item_path(path);
                for child in self.document.children(index) {
                    self.node(*child, &path, &guard, contract);
                }
            }
            YamlNodeKind::Document | YamlNodeKind::Item => {
                for child in self.document.children(index) {
                    self.node(*child, path, &guard, contract);
                }
            }
            YamlNodeKind::Scalar(style) => {
                self.scalar(index, style, false, path, &guard, contract);
            }
            YamlNodeKind::BlockScalar { indent: _ } => {
                self.scalar(index, ScalarStyle::Plain, true, path, &guard, contract);
            }
            YamlNodeKind::Pair
            | YamlNodeKind::FlowPair
            | YamlNodeKind::Comment
            | YamlNodeKind::DocumentEnd => {}
        }
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::fragment_eval::projection_work"
    )]
    fn mapping(
        &self,
        index: NodeIx,
        path: &YamlPath,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) {
        let memo = self.db.predicate_memo();
        let mapping =
            self.document
                .mapping(index, self.execution, memo, &mut self.query.borrow_mut());
        let sequences = self.document.indentless_sequences(index);
        for (pair, entry) in &mapping.entries {
            let pair = *pair;
            if self.document.in_repeat(pair) {
                continue;
            }
            let field = match entry {
                MappingEntry::Splice { active, site } => {
                    let rows = self.serialized(pair, path, ambient, None);
                    if rows.is_empty() {
                        continue;
                    }
                    let members =
                        self.document
                            .splice_members(&mapping, pair, (active, *site), memo);
                    for mut row in rows {
                        row.condition = self.guard(&row.condition, &members.exclusive);
                        if let Some(first) = row.path.0.get(path.0.len()) {
                            let name = first.strip_suffix("[*]").unwrap_or(first);
                            if let Some(guard) = members.retained.get(name) {
                                row.condition = row.condition.conjoined(guard);
                            }
                        } else {
                            for (proofs, target) in [
                                (&members.required, &mut row.template_supplied_member_keys),
                                (&members.retained, &mut row.omitted_members),
                            ] {
                                for (&name, proof) in proofs {
                                    target
                                        .entry(name.to_owned())
                                        .and_modify(|inner| *inner = inner.conjoined(proof))
                                        .or_insert_with(|| proof.clone());
                                }
                            }
                        }
                        if !row.condition.is_never() {
                            contract.push(row);
                        }
                    }
                    continue;
                }
                MappingEntry::Field(field) => field,
            };
            let splices = sequences.get(&pair);
            let value = self.document.pair_value(pair);
            let has_hole_child = value.is_some_and(|child| self.document.has_hole(child));
            if splices.is_none() && !has_hole_child {
                if field.name.is_none() {
                    self.dynamic_child_path(field, path, ambient, contract);
                }
                continue;
            }
            let child_path = if let Some(name) = field.name.as_deref() {
                YamlPath(path.0.iter().cloned().chain([name.to_owned()]).collect())
            } else {
                self.dynamic_child_path(field, path, ambient, contract)
            };
            let survives = memo.normalize(Predicate::all(vec![
                ambient.clone(),
                self.document.placement_guard(field.key),
                field.survives.clone(),
            ]));
            if let Some(splices) = splices {
                contract.extend(self.indentless_items(splices, &child_path, &survives));
            }
            if let Some(child) = value {
                self.node(child, &child_path, &survives, contract);
            }
        }
    }

    fn dynamic_child_path(
        &self,
        field: &crate::value::yaml::PlacedField<'_>,
        path: &YamlPath,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) -> YamlPath {
        let key = field.key;
        if self.document.kind(key) == Some(YamlNodeKind::Scalar(ScalarStyle::Plain))
            && !self.document.flow_context(key)
        {
            let mut key_path = path.clone();
            key_path.0.push(DYNAMIC_MAPPING_KEY_SEGMENT.to_string());
            let active = Predicate::all(vec![ambient.clone(), field.written.clone()]);
            self.scalar(key, ScalarStyle::Plain, false, &key_path, &active, contract);
        }
        dynamic_mapping_value_path(path)
    }

    fn indentless_items(
        &self,
        splices: &[(NodeIx, Predicate)],
        path: &YamlPath,
        ambient: &Predicate,
    ) -> Vec<ContractUse> {
        let path = sequence_item_path(path);
        let mut rows = Vec::new();
        for (node, host_guard) in splices {
            let Some(placement) = self.document.serialization(*node) else {
                continue;
            };
            let term = &placement.term;
            let occurrence = term.execution_guard(self.execution, self.db.predicate_memo(), &mut {
                PLACEMENT_ALLOWANCE
            });
            let reach = Predicate::all(vec![
                ambient.clone(),
                host_guard.clone(),
                occurrence.clone(),
            ]);
            rows.extend(self.printed_entries(&placement, *node, &path, &reach));
        }
        rows.retain(|row| !row.condition.is_never());
        rows
    }

    fn printed_entries(
        &self,
        placement: &PlacedSerialization<'_>,
        node: NodeIx,
        path: &YamlPath,
        reach: &Predicate,
    ) -> Vec<ContractUse> {
        let mut rows = Vec::new();
        for entry in placement.entries {
            let row = ContractUse::with_condition_and_provenances(
                entry.path.clone(),
                path.clone(),
                ValueKind::YamlSerialized,
                GuardDnf::from_conjunction([reach.clone(), entry.condition.clone()]),
                None,
                std::iter::empty(),
            );
            rows.extend(self.stamp(row, &placement.term, node, None));
        }
        rows
    }

    /// The rows of a value serialized at `node`.
    ///
    /// The reader places a raw arm only where it fills the whole block value.
    #[allow(
        clippy::too_many_lines,
        reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
    )]
    fn serialized(
        &self,
        node: NodeIx,
        path: &YamlPath,
        ambient: &Predicate,
        text: Option<&Predicate>,
    ) -> Vec<ContractUse> {
        let Some(placement) = self.document.serialization(node) else {
            return Vec::new();
        };
        let term = &placement.term;
        let Some(alternatives) = term.frozen_alternatives() else {
            return Vec::new();
        };
        let occurrence = term.execution_guard(self.execution, self.db.predicate_memo(), &mut {
            PLACEMENT_ALLOWANCE
        });
        let destination = self.document.term_placement_guard(node, term);

        let mut rows = Vec::new();
        if !placement.entries.is_empty() && (placement.sequence || placement.whole) {
            let reach = Predicate::all(vec![
                ambient.clone(),
                destination.clone(),
                occurrence.clone(),
            ]);
            let item_path = placement.whole.then(|| sequence_item_path(path));
            rows.extend(self.printed_entries(
                &placement,
                node,
                item_path.as_ref().unwrap_or(path),
                &reach,
            ));
        }
        // A buffer's place among the captures is that of its first encounter: its address is chance.
        let mut graphs = Vec::<&Rc<crate::value::TextBuffer>>::new();
        let mut captures = BTreeMap::new();
        for (guard, value) in alternatives {
            let mut containment_cache = None;
            for arm in self.payload(value) {
                let edited = self.edited_members(&arm, value);
                let mut conditions = vec![guard.clone(), occurrence.clone(), arm.condition.clone()];
                if arm.prints_text() {
                    if let Some(text) = text {
                        conditions.push(text.clone());
                        let condition = self.db.guard_condition(Predicate::all(conditions));
                        let mut row = serialized_row(&arm, path, condition, &edited, None);
                        describe_text(&mut row, arm);
                        row.plain_scalar_placement =
                            helm_schema_core::PlainScalarPlacement::BlockValue;
                        rows.extend(self.stamp(row, term, node, None));
                    }
                    continue;
                }
                conditions.extend([ambient.clone(), destination.clone()]);
                if let Some((graph, _capture)) = arm.capture {
                    let target = path
                        .0
                        .iter()
                        .chain(&arm.output_path)
                        .cloned()
                        .collect::<Vec<_>>();
                    let ordinal = graphs
                        .iter()
                        .position(|known| Rc::ptr_eq(known, graph))
                        .unwrap_or_else(|| {
                            graphs.push(graph);
                            graphs.len() - 1
                        });
                    let key = (ordinal, target, edited);
                    let condition = self
                        .db
                        .predicate_memo()
                        .normalize(Predicate::all(conditions));
                    captures
                        .entry(key)
                        .and_modify(|(_, known): &mut (_, Predicate)| {
                            *known = self
                                .db
                                .predicate_memo()
                                .normalize(Predicate::Or(vec![known.clone(), condition.clone()]));
                        })
                        .or_insert((graph, condition));
                    continue;
                }
                if arm.merged.is_some()
                    && (placement.shape == PayloadShape::Scalar
                        || (self.document.flow_context(node) && !arm.flow_node))
                {
                    continue;
                }
                if let Some(contained) =
                    self.serialized_containment_guard(&arm, value, &mut containment_cache)
                {
                    conditions.push(contained);
                }
                rows.extend(self.arm_rows(&arm, conditions, &edited, path, &placement, node));
            }
        }
        for ((_, target, edited), (graph, condition)) in captures {
            rows.extend(self.captured(graph, term, node, &YamlPath(target), &edited, &condition));
        }
        rows.retain(|row| !row.condition.is_never());
        rows
    }

    /// The members an edit took from the input of `arm`, and when printing `value` lacks them.
    fn edited_members(
        &self,
        arm: &crate::value::use_policy::RelationshipUse<'a>,
        value: &'a crate::value::FrozenValue,
    ) -> EditedMembers {
        let mut query = self.query.borrow_mut();
        arm.omitted_members
            .iter()
            .map(|key| {
                let member = [arm.output_path.as_slice(), std::slice::from_ref(key)].concat();
                let lacking = query.with_allowance(PLACEMENT_ALLOWANCE, |query| {
                    query.member_presence(value, &member).absent
                });
                let lacking = crate::value::validity::under_approximate(&lacking);
                (key.clone(), GuardDnf::from_conjunction([lacking]))
            })
            .collect()
    }

    fn serialized_arm_rows(
        &self,
        arm: &crate::value::use_policy::RelationshipUse<'_>,
        mut conditions: Vec<Predicate>,
        edited: &EditedMembers,
        path: &YamlPath,
        placement: &PlacedSerialization<'_>,
        node: NodeIx,
    ) -> Vec<ContractUse> {
        let member = !arm.output_path.is_empty();
        if !member && self.document.flow_context(node) && !arm.flow_node {
            if !arm.omitted_members.is_empty() {
                return Vec::new();
            }
            conditions.push(arm.flow_condition());
        }
        if !member && placement.shape == PayloadShape::Scalar {
            conditions.push(arm.scalar_condition());
            if !self.document.block_value(node) {
                conditions.push(arm.flow_condition());
            }
        }
        let row = serialized_row(
            arm,
            path,
            self.db.guard_condition(Predicate::all(conditions)),
            edited,
            None,
        );
        self.stamped_serialized(row, placement, node)
    }

    fn serialized_containment_guard(
        &self,
        arm: &crate::value::use_policy::RelationshipUse<'_>,
        value: &crate::value::FrozenValue,
        cache: &mut Option<Predicate>,
    ) -> Option<Predicate> {
        if arm.kind != ValueKind::YamlSerialized {
            return None;
        }
        let contained = cache.get_or_insert_with(|| {
            self.query
                .borrow()
                .serialized_payload_contained(value, PLACEMENT_ALLOWANCE)
        });
        // `resolve_policy` already wraps non-merged, non-text-preimage whole-payload rows in
        // `MatchesValue(arm.source, Contained) => destination`; omit the extra guard only when
        // that self-containment already implies whole-payload containment.
        let redundant = arm.merged.is_none()
            && arm.text_preimage.is_none()
            && arm.output_path.is_empty()
            && implied_by_self_containment(contained, &arm.source);
        (!redundant).then(|| contained.clone())
    }

    /// The rows of one arm. A whole layer of a merged map types the sink exactly where the
    /// merged map is that layer, and declared members are typed per key where this layer
    /// supplies them.
    fn arm_rows(
        &self,
        arm: &crate::value::use_policy::RelationshipUse<'_>,
        conditions: Vec<Predicate>,
        edited: &EditedMembers,
        path: &YamlPath,
        placement: &PlacedSerialization<'_>,
        node: NodeIx,
    ) -> Vec<ContractUse> {
        let Some(merged) = &arm.merged else {
            return self.serialized_arm_rows(arm, conditions, edited, path, placement, node);
        };
        let whole = Predicate::all(
            conditions
                .iter()
                .cloned()
                .chain([merged.is_layer(arm.source.as_ref()).must])
                .collect(),
        );
        let row = serialized_row(arm, path, self.db.guard_condition(whole), edited, None);
        let mut rows = self.stamped_serialized(row, placement, node);
        let Some(member) = merged
            .selection(arm.source.as_ref())
            .and_then(crate::value::use_policy::member_guard)
        else {
            return rows;
        };
        let row = serialized_row(
            arm,
            path,
            self.db.guard_condition(Predicate::all(conditions)),
            edited,
            Some(helm_schema_core::MergeProjection::Selected { member }),
        );
        rows.extend(self.stamped_serialized(row, placement, node));
        rows
    }

    fn stamped_serialized(
        &self,
        mut row: ContractUse,
        placement: &PlacedSerialization<'_>,
        node: NodeIx,
    ) -> Vec<ContractUse> {
        let term = &placement.term;
        let mut result = Vec::new();
        if placement.sequence {
            row.condition = self.guard(&row.condition, placement.whole_value);
            if let Some(last) = row.path.0.pop() {
                if let Some(parent) = last.strip_suffix("[*]") {
                    if !parent.is_empty() {
                        row.path.0.push(parent.to_owned());
                    }
                } else {
                    row.path.0.push(last);
                }
            }
        }
        result.extend(self.stamp(row, term, node, None));
        result
    }

    fn captured(
        &self,
        graph: &std::rc::Rc<crate::value::TextBuffer>,
        outer: &PlacedTerm<'_>,
        node: NodeIx,
        path: &YamlPath,
        edited: &EditedMembers,
        ambient: &Predicate,
    ) -> Vec<ContractUse> {
        if self.depth >= 32 {
            return Vec::new();
        }
        let placement = self
            .execution
            .place_capture(graph, ambient, PLACEMENT_ALLOWANCE);
        let Some(placement) = placement else {
            return Vec::new();
        };
        let mut result = Vec::new();
        for document in placement.placed_documents() {
            let resources = if path.0.is_empty()
                && !edited.contains_key("apiVersion")
                && !edited.contains_key("kind")
            {
                crate::resource_identity::placed_resources_in(&document, self.execution, self.db)
            } else {
                Vec::new()
            };
            let complete = document.completion_guard();
            self.execution
                .with_relationship_query(PLACEMENT_ALLOWANCE, |query| {
                    let projection = Projection {
                        document,
                        query: RefCell::new(query),
                        execution: self.execution,
                        source_path: self.source_path,
                        source_offset: self.source_offset,
                        db: self.db,
                        resource_owners: RefCell::default(),
                        guarded_rows: self.guarded_rows,
                        resources,
                        depth: self.depth + 1,
                    };
                    let mut contract = Vec::new();
                    for index in projection.document.roots() {
                        projection.node(index, &YamlPath(Vec::new()), &complete, &mut contract);
                    }
                    for mut row in contract {
                        if !apply_capture_edits(&mut row, edited) {
                            continue;
                        }
                        row.path.0.splice(0..0, path.0.iter().cloned());
                        row.condition = self.guard(&row.condition, ambient);
                        result.extend(self.stamp(row, outer, node, None));
                    }
                });
        }
        let invalid = placement.invalid(self.db.predicate_memo());
        if invalid != Predicate::False && !edited.contains_key("Error") {
            let condition = self
                .db
                .predicate_memo()
                .normalize(Predicate::all(vec![ambient.clone(), invalid]));
            if condition != Predicate::False && !condition.contains_approximation() {
                let mut error_path = path.clone();
                error_path.0.push("Error".to_owned());
                let guard = self.db.guard_condition(condition.clone());
                for source in condition.value_paths() {
                    let mut row = ContractUse::with_condition_and_provenances(
                        source,
                        error_path.clone(),
                        ValueKind::Serialized,
                        guard.clone(),
                        None,
                        std::iter::empty(),
                    );
                    row.digest = true;
                    result.extend(self.stamp(row, outer, node, None));
                }
            }
        }
        result
    }

    fn visible(&self, term: &PlacedTerm<'_>, context: &BTreeSet<ObservationId>) -> bool {
        if self.depth != 0 {
            return true;
        }
        if context.is_empty() {
            term.occurrences()
                .any(|id| self.execution.is_root_observation(id))
        } else {
            context
                .iter()
                .any(|id| self.execution.is_root_observation(*id))
        }
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::fragment_eval::projection_work"
    )]
    fn scalar(
        &self,
        node: NodeIx,
        style: ScalarStyle,
        suppressed: bool,
        path: &YamlPath,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) {
        let terms = self.document.holes(node);
        let symbolic = terms.len();
        let prints = OnceCell::new();
        let mapping_key = path
            .0
            .last()
            .is_some_and(|segment| segment == DYNAMIC_MAPPING_KEY_SEGMENT);
        for term in &terms {
            let whole = symbolic == 1
                && self.document.covers(term, node)
                && style == ScalarStyle::Plain
                && !suppressed
                && (mapping_key || self.document.block_value(node));
            if mapping_key && !whole {
                continue;
            }
            let (kind, path) = scalar_placement(whole, suppressed, path);
            let target = ScalarTarget {
                path: &path,
                kind,
                whole_occ: whole,
                prints: (style == ScalarStyle::Plain
                    && !suppressed
                    && !mapping_key
                    && self.document.block_value(node))
                .then_some(&prints),
                mapping_key,
                in_parts: false,
            };
            self.scalar_rows(node, term, target, ambient, contract);
        }
        if style == ScalarStyle::Plain
            && !suppressed
            && !mapping_key
            && self.document.block_value(node)
            && let Some((id, hole)) = self.document.printed_text(node)
        {
            let context = hole.context().collect::<BTreeSet<_>>();
            let in_parts = terms
                .iter()
                .any(|term| term.occurrences().any(|id| !context.contains(&id)));
            if self.visible(&hole, &context) {
                self.printed_text_rows(node, &hole, (id, in_parts), path, ambient, contract);
            }
        }
    }

    fn printed_text_rows(
        &self,
        node: NodeIx,
        hole: &PlacedTerm<'_>,
        (id, in_parts): (ObservationId, bool),
        path: &YamlPath,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) {
        let target = ScalarTarget {
            path,
            kind: ValueKind::Scalar,
            whole_occ: true,
            prints: None,
            mapping_key: false,
            in_parts,
        };
        for observation in self.execution.observations(id) {
            let Observation::Value(site) = observation else {
                continue;
            };
            if !site.rendered() {
                continue;
            }
            let condition = Predicate::all(vec![ambient.clone(), site.condition()]);
            self.scalar_site_rows(node, hole, id, site, target, &condition, contract);
        }
    }

    fn scalar_rows(
        &self,
        node: NodeIx,
        term: &PlacedTerm<'_>,
        target: ScalarTarget<'_, 'a>,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) {
        let context = term.context().collect::<BTreeSet<_>>();
        if !self.visible(term, &context) {
            return;
        }
        if target.whole_occ && !target.mapping_key {
            contract.extend(self.range_key_rows(term, node, target.path, ambient));
        }
        let mut occurrences = BTreeSet::new();
        for id in term.occurrences().filter(|id| !context.contains(id)) {
            if !occurrences.insert(id) {
                continue;
            }
            let Some(guard) = term.occurrence_guard(id) else {
                continue;
            };
            for observation in self.execution.observations(id) {
                let Observation::Value(site) = observation else {
                    continue;
                };
                if !site.rendered() {
                    continue;
                }
                let whole_occ = target.whole_occ && term.occurrence_is_whole(id);
                let condition =
                    Predicate::all(vec![ambient.clone(), guard.clone(), site.condition()]);
                self.scalar_site_rows(
                    node,
                    term,
                    id,
                    site,
                    ScalarTarget {
                        whole_occ,
                        ..target
                    },
                    &condition,
                    contract,
                );
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scalar_site_rows projects one rendered site observation into contract uses"
    )]
    fn scalar_site_rows(
        &self,
        node: NodeIx,
        term: &PlacedTerm<'_>,
        id: ObservationId,
        site: &'a crate::value::ExecutedSite,
        target: ScalarTarget<'_, 'a>,
        condition: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) {
        let ScalarTarget {
            path,
            kind,
            whole_occ,
            prints,
            mapping_key,
            in_parts: _,
        } = target;
        let stamp = |row| {
            self.stamp_scalar(
                row,
                term,
                node,
                id,
                whole_occ && !mapping_key,
                site.validity(),
            )
        };
        let row_for = |source, kind, selected, placement| {
            ContractUse::with_condition_and_provenances(
                source,
                path.clone(),
                kind,
                self.db.guard_condition(Predicate::all(vec![
                    condition.clone(),
                    selected,
                    placement,
                ])),
                None,
                std::iter::empty(),
            )
        };
        let scalar_guard = site.scalar_guard();
        let scalar = OnceCell::new();
        for policy in self.payload(site.value()) {
            if !target.accepts(&policy) {
                continue;
            }
            let occ_kind = if whole_occ {
                kind
            } else {
                ValueKind::PartialScalar
            };
            let selected = if policy.stringified || policy.digest {
                policy.condition.clone()
            } else {
                let Some(proven) = scalar_guard
                    .as_ref()
                    .filter(|_| *scalar.get_or_init(|| site.rendered_scalar().is_some()))
                else {
                    continue;
                };
                Predicate::all(vec![policy.condition.clone(), proven.clone()])
            };
            let mut row = row_for(
                policy.source.as_ref().clone(),
                policy.row_kind(occ_kind),
                selected,
                if occ_kind == ValueKind::PartialScalar {
                    Predicate::True
                } else {
                    self.document.placement_guard(node)
                },
            );
            describe_text(&mut row, policy);
            if !whole_occ {
                row.text_preimage = None;
            }
            contract.extend(stamp(row));
        }
        let (Some(prints), Some(proven)) = (prints, scalar_guard) else {
            return;
        };
        self.formatted_scalar_rows(
            node,
            site,
            prints,
            whole_occ,
            |kind, source, input_condition, selection, text| {
                let mut row = row_for(
                    source.clone(),
                    kind,
                    Predicate::all(vec![input_condition.clone(), selection, proven.clone()]),
                    self.document.placement_guard(node),
                );
                row.stringified = text.is_some();
                row.text_preimage = text;
                contract.extend(stamp(row));
            },
        );
    }

    fn formatted_scalar_rows(
        &self,
        node: NodeIx,
        site: &crate::value::ExecutedSite,
        prints: &OnceCell<Vec<AffixedPrint<'a>>>,
        whole_occ: bool,
        mut emit: impl FnMut(
            ValueKind,
            &ValuesPath,
            &Predicate,
            Predicate,
            Option<helm_schema_core::TextPreimage>,
        ),
    ) {
        for input in site.formatted_inputs() {
            if whole_occ {
                for kind in [ValueKind::GoFormattedMap, ValueKind::GoFormattedSequence] {
                    emit(kind, &input.path, &input.condition, Predicate::True, None);
                }
            } else {
                for print in prints.get_or_init(|| self.literal_neighbours(node)) {
                    if print.input == site.value() {
                        emit(
                            ValueKind::PartialScalar,
                            &input.path,
                            &input.condition,
                            print.selected.clone(),
                            Some(print.text.clone()),
                        );
                    }
                }
            }
        }
    }

    fn literal_neighbours(&self, node: NodeIx) -> Vec<AffixedPrint<'a>> {
        self.document
            .expanded_pieces(node, self.db.predicate_memo())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(selected, pieces)| literal_affixes(selected, &pieces))
            .collect()
    }

    fn range_key_rows(
        &self,
        term: &PlacedTerm<'_>,
        node: NodeIx,
        path: &YamlPath,
        ambient: &Predicate,
    ) -> Vec<ContractUse> {
        let Some(alternatives) = term.frozen_alternatives() else {
            return Vec::new();
        };
        let memo = self.db.predicate_memo();
        let mut rows = Vec::new();
        for (guard, value) in alternatives {
            let Some((selected, collection)) = value.range_key() else {
                continue;
            };
            // Unquoted plain words retain their spelling if decoded as strings.
            // Empty words decode as null.
            // Quoting and comment syntax need their own pullback.
            let plain_keys = Predicate::from(helm_schema_core::Guard::CollectionPattern {
                path: collection.clone(),
                domain: helm_schema_core::CollectionDomain::ObjectKeys,
                quantifier: helm_schema_core::CollectionQuantifier::All,
                pattern: r"^(?:[A-Za-z0-9_./][A-Za-z0-9_./-]*)?$".to_owned(),
            });
            let mut row = ContractUse::with_condition_and_provenances(
                collection.clone(),
                path.clone(),
                ValueKind::Scalar,
                GuardDnf::from_conjunction([
                    ambient.clone(),
                    guard,
                    selected,
                    plain_keys,
                    self.document.placement_guard(node),
                    term.execution_guard(self.execution, memo, &mut { PLACEMENT_ALLOWANCE }),
                ]),
                None,
                std::iter::empty(),
            );
            row.range_key = true;
            row.plain_scalar_placement = helm_schema_core::PlainScalarPlacement::BlockValue;
            rows.extend(self.stamp(row, term, node, None));
        }
        rows
    }

    fn stamp_scalar(
        &self,
        mut row: ContractUse,
        term: &PlacedTerm<'_>,
        node: NodeIx,
        id: ObservationId,
        whole: bool,
        validity: Option<&helm_schema_core::Validity>,
    ) -> Vec<ContractUse> {
        if whole {
            row.plain_scalar_placement = helm_schema_core::PlainScalarPlacement::BlockValue;
        }
        row.validity = self
            .execution
            .joined_validity(self.document.validity, validity);
        self.stamp(row, term, node, Some(id))
    }

    fn guard(&self, condition: &GuardDnf, guard: &Predicate) -> GuardDnf {
        use std::hash::{BuildHasher, Hash, Hasher};

        if condition.is_never() || *guard == Predicate::False {
            return GuardDnf::never();
        }
        let mut hasher = ahash::RandomState::with_seeds(0, 0, 0, 0).build_hasher();
        condition.hash(&mut hasher);
        guard.hash(&mut hasher);
        let key_hash = hasher.finish();
        if let Some(entries) = self.guarded_rows.borrow().get(&key_hash)
            && let Some((_, _, cached)) =
                entries.iter().find(|(cached_condition, cached_guard, _)| {
                    cached_condition == condition && cached_guard == guard
                })
        {
            return cached.clone();
        }
        let computed = self.db.guard_condition(
            self.db
                .predicate_memo()
                .normalize(Predicate::all(vec![condition.predicate(), guard.clone()])),
        );
        self.guarded_rows
            .borrow_mut()
            .entry(key_hash)
            .or_default()
            .push((condition.clone(), guard.clone(), computed.clone()));
        computed
    }

    fn resource_owners(&self, node: NodeIx) -> Rc<[usize]> {
        self.resource_owners
            .borrow_mut()
            .entry(node)
            .or_insert_with(|| {
                let candidates = self
                    .resources
                    .iter()
                    .map(|resource| resource.node)
                    .collect::<Vec<_>>();
                let enclosing = self.document.innermost(node, &candidates);
                candidates
                    .iter()
                    .enumerate()
                    .filter_map(|(index, candidate)| enclosing.contains(candidate).then_some(index))
                    .collect()
            })
            .clone()
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::fragment_eval::projection_work"
    )]
    fn stamp(
        &self,
        mut row: ContractUse,
        term: &PlacedTerm<'_>,
        node: NodeIx,
        occurrence: Option<ObservationId>,
    ) -> Vec<ContractUse> {
        if row.validity.is_none() {
            row.validity = self.document.validity.cloned();
        }
        let provenance = occurrence
            .into_iter()
            .chain(term.occurrences())
            .flat_map(|id| self.execution.observations(id))
            .find_map(|observation| observation.provenance(self.source_path, self.source_offset));
        row.provenance.extend(provenance);
        if row.provenance.len() > 1 {
            row.provenance.sort();
            row.provenance.dedup();
        }
        if self.resources.is_empty() {
            return vec![row];
        }
        let owners = self.resource_owners(node);
        if owners.is_empty() {
            return vec![row];
        }
        let apply_resource = |mut row: ContractUse, resource: &PlacedResource| {
            row.condition = self.guard(&row.condition, &resource.condition);
            row.resource = Some(resource.resource.clone());
            if row.merge_layers.is_none()
                && !row.stringified
                && row.omitted_members.is_empty()
                && !row.path.0.is_empty()
            {
                row.condition = source_selection_guards(&row.condition, &row.source_expr);
            }

            if row.path.0.starts_with(&resource.path_prefix) {
                row.path.0.drain(..resource.path_prefix.len());
            }
            row
        };
        if let [single] = owners.as_ref() {
            return match self.resources.get(*single) {
                Some(resource) => vec![apply_resource(row, resource)],
                None => Vec::new(),
            };
        }
        owners
            .iter()
            .filter_map(|index| self.resources.get(*index))
            .map(|resource| apply_resource(row.clone(), resource))
            .collect()
    }
}

/// Records on `row` how the text it prints comes from its source.
fn describe_text(row: &mut ContractUse, policy: crate::value::use_policy::RelationshipUse<'_>) {
    row.text_preimage = policy.text_preimage;
    row.split_segment = policy.split_segment.cloned();
    row.stringified = true;
    row.digest = policy.digest;
    row.nil_omitting = policy.nil_omitting;
}

fn serialized_row(
    arm: &crate::value::use_policy::RelationshipUse<'_>,
    path: &YamlPath,
    condition: GuardDnf,
    edited: &EditedMembers,
    merge_layers: Option<helm_schema_core::MergeProjection>,
) -> ContractUse {
    let mut row = ContractUse::with_condition_and_provenances(
        arm.source.as_ref().clone(),
        YamlPath(path.0.iter().chain(&arm.output_path).cloned().collect()),
        arm.row_kind(arm.kind),
        condition,
        None,
        std::iter::empty(),
    );
    row.merge_layers = merge_layers;
    row.strip_marker = arm.strip_marker;
    row.stringified = arm.stringified;
    row.nil_omitting = arm.nil_omitting;
    row.digest = arm.digest;
    apply_edits(&mut row, edited);
    row
}

fn source_selection_guards(condition: &GuardDnf, source: &ValuesPath) -> GuardDnf {
    fn replacement<'a>(predicate: &'a Predicate, source: &ValuesPath) -> Option<&'a Predicate> {
        let PredicateKind::Approximate {
            marker: _,
            paths,
            role: helm_schema_core::ApproximationRole::OutputSelection,
            sound_subset: Some(subset),
        } = predicate.kind()
        else {
            return None;
        };
        paths.contains(source).then_some(subset)
    }

    let disjuncts = condition.disjuncts();
    if disjuncts
        .iter()
        .flatten()
        .any(|predicate| replacement(predicate, source).is_some())
    {
        return GuardDnf::from_disjunction(disjuncts.iter().map(|conjunction| {
            conjunction
                .iter()
                .map(|predicate| replacement(predicate, source).unwrap_or(predicate).clone())
        }));
    }
    condition.clone()
}

/// When the finished map lacks each member that an edit took from the input.
type EditedMembers = BTreeMap<String, GuardDnf>;

/// An edit hides the input's member, so only what the finished map lacks is still demanded.
fn apply_edits(row: &mut ContractUse, edited: &EditedMembers) {
    for (key, lacking) in edited {
        row.omitted_members.insert(key.clone(), GuardDnf::never());
        row.template_supplied_member_keys
            .insert(key.clone(), lacking.clone());
    }
}

fn apply_capture_edits(row: &mut ContractUse, edited: &EditedMembers) -> bool {
    if edited.is_empty() {
        return true;
    }
    if let Some(first) = row.path.0.first() {
        let root_key = first.strip_suffix("[*]").unwrap_or(first);
        return !root_key.is_empty()
            && root_key != DYNAMIC_MAPPING_KEY_SEGMENT
            && root_key != DYNAMIC_MAPPING_VALUE_SEGMENT
            && !edited.contains_key(root_key);
    }
    if row.kind == ValueKind::YamlSerialized {
        apply_edits(row, edited);
        true
    } else {
        false
    }
}

fn literal_affixes<'a>(
    selected: Predicate,
    pieces: &[EmittedPiece<'a>],
) -> Option<AffixedPrint<'a>> {
    let mut relation = helm_schema_core::TextPreimage::default();
    let mut input = None;
    for piece in pieces {
        match piece {
            EmittedPiece::Frozen(value) if input.is_none() => input = Some(*value),
            EmittedPiece::Frozen(_) => return None,
            EmittedPiece::Bytes(text) => {
                if !text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                {
                    return None;
                }
                if input.is_some() {
                    relation.after.push_str(text);
                } else {
                    relation.before.push_str(text);
                }
            }
        }
    }
    (!relation.before.is_empty() || !relation.after.is_empty()).then_some(AffixedPrint {
        input: input?,
        selected,
        text: relation,
    })
}

fn scalar_placement(whole: bool, suppressed: bool, path: &YamlPath) -> (ValueKind, YamlPath) {
    if suppressed {
        (ValueKind::Serialized, YamlPath(Vec::new()))
    } else if whole {
        (ValueKind::Scalar, path.clone())
    } else {
        (ValueKind::PartialScalar, path.clone())
    }
}

fn implied_by_self_containment(predicate: &Predicate, source: &ValuesPath) -> bool {
    match predicate.kind() {
        PredicateKind::True => true,
        PredicateKind::Guard(Guard::MatchesValue { path, pattern }) => {
            path == source && **pattern == ValuePattern::Contained
        }
        PredicateKind::Or(items) => items
            .iter()
            .any(|item| implied_by_self_containment(item, source)),
        PredicateKind::And(items) => items
            .iter()
            .all(|item| implied_by_self_containment(item, source)),
        PredicateKind::Not(inner) => refuted_by_self_containment(inner, source),
        PredicateKind::False
        | PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        }
        | PredicateKind::Guard(_) => false,
    }
}

fn refuted_by_self_containment(predicate: &Predicate, source: &ValuesPath) -> bool {
    match predicate.kind() {
        PredicateKind::False => true,
        PredicateKind::Not(inner) => implied_by_self_containment(inner, source),
        PredicateKind::And(items) => items
            .iter()
            .any(|item| refuted_by_self_containment(item, source)),
        PredicateKind::Or(items) => items
            .iter()
            .all(|item| refuted_by_self_containment(item, source)),
        PredicateKind::True
        | PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        }
        | PredicateKind::Guard(_) => false,
    }
}
