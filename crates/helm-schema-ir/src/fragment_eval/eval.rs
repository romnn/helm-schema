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
use crate::value::validity::{predicate_about_one_round, under_approximate};
use crate::value::yaml::{PLACEMENT_ALLOWANCE, PayloadShape};

use crate::value::yaml::{EmittedPiece, NodeIx, PlacedDocument, PlacedSerialization, PlacedTerm};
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
}

impl ScalarTarget<'_, '_> {
    fn accepts(
        self,
        policy: &crate::value::use_policy::RelationshipUse<'_>,
        rendered_scalar: impl FnOnce() -> bool,
    ) -> bool {
        let known_key_text = !policy.digest
            && (!policy.stringified || policy.nil_omitting || policy.text_preimage.is_some());
        policy.capture.is_none()
            && policy.output_path.is_empty()
            && (!self.mapping_key || known_key_text)
            && (policy.split_segment.is_none() || self.whole_occ && !self.mapping_key)
            && (policy.stringified || policy.digest || rendered_scalar())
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
        let rows = self.serialized(index, path, &guard, text.as_ref(), contract);
        if !rows.is_empty() {
            for row in rows {
                contract.push(row);
            }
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

    fn literal_key(&self, index: NodeIx) -> Option<String> {
        self.document.literal_key(index).map(str::to_owned)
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
        let pairs = self.document.children(index);
        let sequences = self.document.indentless_sequences(index);
        let mut payloads = pairs
            .iter()
            .filter_map(|pair| {
                let rows = self.serialized(*pair, path, ambient, None, contract);
                (!rows.is_empty()).then_some((*pair, rows))
            })
            .collect::<BTreeMap<_, _>>();
        let siblings = pairs
            .iter()
            .filter(|pair| !payloads.contains_key(pair))
            .filter_map(|pair| {
                let key = self.document.mapping_key(*pair)?;
                Some(LiteralSibling {
                    pair: *pair,
                    name: self.literal_key(key)?,
                    written: self
                        .db
                        .predicate_memo()
                        .normalize(self.document.selection_guard(key)),
                })
            })
            .collect::<Vec<_>>();
        // A payload that is never a map has no row here, and it still names no unknown key.
        let active = pairs
            .iter()
            .filter_map(|pair| {
                let guard =
                    self.document
                        .splice_guard(*pair, self.execution, self.db.predicate_memo())?;
                Some((*pair, guard))
            })
            .collect::<BTreeMap<_, _>>();
        let survivors = self.document.mapping_survivors(
            pairs,
            &active,
            self.db.predicate_memo(),
            |pair, name| {
                self.document.splice_member_absent(
                    pair,
                    name,
                    &mut self.query.borrow_mut(),
                    self.db.predicate_memo(),
                )
            },
        );
        for pair in pairs {
            if self.document.in_repeat(*pair) {
                continue;
            }
            if let Some(rows) = payloads.remove(pair) {
                self.emit_serialized_payload_rows(*pair, pairs, rows, &active, &siblings, contract);
                continue;
            }
            let Some(key) = self.document.mapping_key(*pair) else {
                continue;
            };
            let splices = sequences.get(pair);
            let value = self.document.pair_value(*pair);
            let has_hole_child = value.is_some_and(|child| self.document.has_hole(child));
            if splices.is_none() && !has_hole_child {
                if self.document.literal_key(key).is_none() {
                    let _ = self.mapping_child_path(key, path, ambient, contract);
                }
                continue;
            }
            let child_path = self.mapping_child_path(key, path, ambient, contract);
            let survives = self.db.predicate_memo().normalize(Predicate::all(vec![
                ambient.clone(),
                self.document.placement_guard(key),
                survivors.get(pair).cloned().unwrap_or(Predicate::False),
            ]));
            if let Some(splices) = splices {
                contract.extend(self.indentless_items(splices, &child_path, &survives));
            }
            if let Some(child) = value {
                self.node(child, &child_path, &survives, contract);
            }
        }
    }

    fn emit_serialized_payload_rows(
        &self,
        pair: NodeIx,
        pairs: &[NodeIx],
        rows: Vec<ContractUse>,
        active: &BTreeMap<NodeIx, Predicate>,
        siblings: &[LiteralSibling],
        contract: &mut Vec<ContractUse>,
    ) {
        let mut inactive_others = Vec::new();
        for other in pairs {
            if *other == pair {
                continue;
            }
            if let Some(guard) = active.get(other) {
                inactive_others.push(guard.negated());
                continue;
            }
            if self.document.serialization(*other).is_some() {
                inactive_others.push(self.document.selection_guard(*other).negated());
                continue;
            }
            if let Some(key) = self.document.mapping_key(*other)
                && self.literal_key(key).is_none()
            {
                // A non-literal sibling key can overwrite or supply unknown members when live.
                inactive_others.push(self.document.selection_guard(key).negated());
            }
        }
        // A whole-input claim requires every other unknown member contribution to be inactive.
        let unique = self
            .db
            .predicate_memo()
            .normalize(Predicate::all(inactive_others));
        let unique = self
            .db
            .predicate_memo()
            .normalize(crate::value::under_approximate(&unique));
        if unique == Predicate::False {
            return;
        }
        for mut row in rows {
            row.condition = self.guard(&row.condition, &unique);
            if row.condition.is_never() {
                continue;
            }
            let printed = condition_predicate(&row.condition);
            for LiteralSibling {
                pair: sibling,
                name,
                written,
            } in siblings
            {
                // A key of the opposite branch is never beside this splice.
                if *written != Predicate::True
                    && !self
                        .db
                        .predicate_memo()
                        .may_be_true(Predicate::all(vec![printed.clone(), written.clone()]))
                {
                    continue;
                }
                if *sibling > pair && self.document.serialization(*sibling).is_none() {
                    row.omitted_members.insert(name.clone(), Vec::new());
                }
                row.template_supplied_member_keys.insert(name.clone());
            }
            contract.push(row);
        }
    }

    fn mapping_child_path(
        &self,
        key: NodeIx,
        path: &YamlPath,
        ambient: &Predicate,
        contract: &mut Vec<ContractUse>,
    ) -> YamlPath {
        if let Some(key) = self.literal_key(key) {
            return YamlPath(path.0.iter().cloned().chain([key]).collect());
        }
        if self.document.kind(key) == Some(YamlNodeKind::Scalar(ScalarStyle::Plain))
            && !self.document.flow_context(key)
        {
            let mut key_path = path.clone();
            key_path.0.push(DYNAMIC_MAPPING_KEY_SEGMENT.to_string());
            self.scalar(key, ScalarStyle::Plain, false, &key_path, ambient, contract);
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
    /// Where `text` holds, the slot prints a raw text instead. An input that comes in both forms gets
    /// one row. The rows of other texts go to `contract`: they do not say that anything is known of a
    /// serialized value.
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
        contract: &mut Vec<ContractUse>,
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
            let (mut texts, arms): (Vec<_>, Vec<_>) = self
                .payload(value)
                .into_iter()
                .partition(|arm| text.is_some() && arm.prints_text());
            for arm in arms {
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
                    let key = (ordinal, target, arm.omitted_members);
                    let condition = self.db.predicate_memo().normalize(Predicate::all(vec![
                        ambient.clone(),
                        guard.clone(),
                        occurrence.clone(),
                        arm.condition,
                        destination.clone(),
                    ]));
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
                let mut conditions = vec![
                    ambient.clone(),
                    guard.clone(),
                    occurrence.clone(),
                    arm.condition.clone(),
                    destination.clone(),
                ];
                if let Some(contained) =
                    self.serialized_containment_guard(&arm, value, &mut containment_cache)
                {
                    conditions.push(contained);
                }
                if let Some(merged) = &arm.merged {
                    rows.extend(self.merged_rows(&arm, merged, conditions, path, &placement, node));
                    continue;
                }
                let shared = texts.iter().position(|other| arm.is_serialized(other));
                // One row judges a text by what it prints raw, so no text may be serialized here.
                if let Some(text) = text
                    && let Some(index) = shared
                    && placement.whole
                    && placement.shape == PayloadShape::Mapping
                    && !self.db.predicate_memo().may_be_true(Predicate::all(vec![
                        guard.clone(),
                        arm.condition.clone(),
                        arm.text_condition(),
                    ]))
                    && let Some(printed) = texts.get(index)
                    && let Some(either) = self.either_condition([
                        Predicate::all(conditions.clone()),
                        Predicate::all(vec![
                            text.clone(),
                            guard.clone(),
                            occurrence.clone(),
                            printed.condition.clone(),
                        ]),
                    ])
                {
                    texts.swap_remove(index);
                    let mut row = serialized_row(&arm, path, self.db.guard_condition(either), None);
                    row.plain_scalar_placement =
                        helm_schema_core::PlainScalarPlacement::TextOrSerialized;
                    rows.extend(self.stamped_serialized(row, &placement, node));
                    continue;
                }
                rows.extend(self.serialized_arm_rows(&arm, conditions, path, &placement, node));
            }
            if let Some(text) = text {
                for arm in texts {
                    let condition = Predicate::all(vec![
                        text.clone(),
                        guard.clone(),
                        occurrence.clone(),
                        arm.condition.clone(),
                    ]);
                    contract.extend(self.slot_text(arm, path, condition, &placement, node));
                }
            }
        }
        for ((_, target, omitted), (graph, condition)) in captures {
            rows.extend(self.captured(graph, term, node, &YamlPath(target), &omitted, &condition));
        }
        rows.retain(|row| !row.condition.is_never());
        rows
    }

    /// Where one of two conditions holds, or `None` where one row for both would say less than a row
    /// for each.
    ///
    /// A row reads the proved part of an approximate condition only where that stands beside its
    /// other conditions, so each alternative is cut down to that part first. In the same way a
    /// condition about one round of a loop needs its loop beside it.
    fn either_condition(&self, alternatives: [Predicate; 2]) -> Option<Predicate> {
        if alternatives.iter().any(predicate_about_one_round) {
            return None;
        }
        let memo = self.db.predicate_memo();
        let proved =
            alternatives.map(|alternative| memo.normalize(under_approximate(&alternative)));
        (!proved.contains(&Predicate::False)).then(|| memo.normalize(Predicate::Or(proved.into())))
    }

    /// The rows of a raw text that a slot for a serialized value prints as the whole value at `path`.
    fn slot_text(
        &self,
        arm: crate::value::use_policy::RelationshipUse<'_>,
        path: &YamlPath,
        condition: Predicate,
        placement: &PlacedSerialization<'_>,
        node: NodeIx,
    ) -> Vec<ContractUse> {
        let mut row = ContractUse::with_condition_and_provenances(
            arm.source.as_ref().clone(),
            path.clone(),
            ValueKind::Scalar,
            self.db.guard_condition(condition),
            None,
            std::iter::empty(),
        );
        describe_text(&mut row, arm);
        row.plain_scalar_placement = helm_schema_core::PlainScalarPlacement::BlockValue;
        if row.condition.is_never() {
            return Vec::new();
        }
        self.stamp(row, &placement.term, node, None)
    }

    fn serialized_arm_rows(
        &self,
        arm: &crate::value::use_policy::RelationshipUse<'_>,
        mut conditions: Vec<Predicate>,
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

    /// The rows of one layer of a merged map: the whole layer types the sink exactly where the
    /// merged map is that layer, and declared members are typed per key where this layer
    /// supplies them.
    fn merged_rows(
        &self,
        arm: &crate::value::use_policy::RelationshipUse<'_>,
        merged: &crate::value::merged::MergedMember,
        conditions: Vec<Predicate>,
        path: &YamlPath,
        placement: &PlacedSerialization<'_>,
        node: NodeIx,
    ) -> Vec<ContractUse> {
        let whole = Predicate::all(
            conditions
                .iter()
                .cloned()
                .chain([merged.is_layer(arm.source.as_ref()).must])
                .collect(),
        );
        let row = serialized_row(arm, path, self.db.guard_condition(whole), None);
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
        omitted: &BTreeSet<String>,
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
                && !omitted.contains("apiVersion")
                && !omitted.contains("kind")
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
                        if !apply_capture_omissions(&mut row, omitted) {
                            continue;
                        }
                        row.path.0.splice(0..0, path.0.iter().cloned());
                        row.condition = self.guard(&row.condition, ambient);
                        result.extend(self.stamp(row, outer, node, None));
                    }
                });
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
            };
            self.scalar_rows(node, term, target, ambient, contract);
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
        let scalar = OnceCell::new();
        for policy in self.payload(site.value()) {
            if !target.accepts(&policy, || {
                *scalar.get_or_init(|| site.rendered_scalar().is_some())
            }) {
                continue;
            }
            let occ_kind = if whole_occ {
                kind
            } else {
                ValueKind::PartialScalar
            };
            let row_kind = policy.row_kind(occ_kind);
            let mut row = row_for(
                policy.source.as_ref().clone(),
                row_kind,
                policy.condition.clone(),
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
        let Some(prints) = prints else { return };
        for input in site.formatted_inputs() {
            let mut emit = |kind, selection, text: Option<helm_schema_core::TextPreimage>| {
                let mut row = row_for(
                    input.path.clone(),
                    kind,
                    Predicate::all(vec![input.condition.clone(), selection]),
                    self.document.placement_guard(node),
                );
                row.stringified = text.is_some();
                row.text_preimage = text;
                contract.extend(stamp(row));
            };
            if whole_occ {
                for kind in [ValueKind::GoFormattedMap, ValueKind::GoFormattedSequence] {
                    emit(kind, Predicate::True, None);
                }
            } else {
                for print in prints.get_or_init(|| self.literal_neighbours(node)) {
                    if print.input == site.value() {
                        emit(
                            ValueKind::PartialScalar,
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
        let computed = self
            .db
            .guard_condition(self.db.predicate_memo().normalize(Predicate::all(vec![
                condition_predicate(condition),
                guard.clone(),
            ])));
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
    row.omitted_members = arm
        .omitted_members
        .iter()
        .map(|key| (key.clone(), Vec::new()))
        .collect();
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

/// A key the template itself writes into the mapping of a splice.
struct LiteralSibling {
    pair: NodeIx,
    name: String,
    /// Where the template writes it.
    written: Predicate,
}

fn condition_predicate(condition: &GuardDnf) -> Predicate {
    Predicate::Or(
        condition
            .disjuncts()
            .iter()
            .map(|conjunction| Predicate::all(conjunction.iter().cloned().collect()))
            .collect(),
    )
}

fn apply_capture_omissions(row: &mut ContractUse, omitted: &BTreeSet<String>) -> bool {
    if omitted.is_empty() {
        return true;
    }
    if let Some(first) = row.path.0.first() {
        let root_key = first.strip_suffix("[*]").unwrap_or(first);
        return !root_key.is_empty()
            && root_key != DYNAMIC_MAPPING_KEY_SEGMENT
            && root_key != DYNAMIC_MAPPING_VALUE_SEGMENT
            && !omitted.contains(root_key);
    }
    if row.kind == ValueKind::YamlSerialized {
        row.omitted_members
            .extend(omitted.iter().cloned().map(|key| (key, Vec::new())));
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
