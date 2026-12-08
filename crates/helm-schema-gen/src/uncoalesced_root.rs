//! The documents `helm lint` validates, as further must-accept documents.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use ahash::{AHashMap, AHashSet};

use helm_schema_core::{
    ConditionalGuard, GuardConjunction, GuardPrefix, RequirementCondition,
    RequirementConditionBuilder, RequirementConditionNode, RequirementDecision, Segment,
    ValuesPath,
};
use serde_json::Value;
use serde_yaml::Value as YamlValue;

use crate::condition_encoding::{
    AbsenceDefaults, CompoundGuardId, ConditionFragmentCache, ConditionPolarity,
    DependencyPresence, EncodedConditionPlan, EncodedConjunction, input_path_present_condition,
};
use crate::emission_report::{LintDocument, LintOutcome, LintWithdrawal};
use crate::lint_validators::{ConstraintValidator, LintValidators};
use crate::schema_node::SchemaNode;
use crate::terminal_conditions::{ProofGuardRole, RequirementPartition, partition_requirement};

/// No unknown members: every constraint is judged on the lint documents.
static KNOWN: BTreeSet<Vec<String>> = BTreeSet::new();

/// How a constraint encodes its guards, so the lint projection is encoded
/// alike.
#[derive(Clone, Copy)]
pub(crate) struct GuardEncoding<'a> {
    pub(crate) values_yaml_doc: &'a YamlValue,
    pub(crate) absence: AbsenceDefaults<'a>,
    pub(crate) polarity: ConditionPolarity,
}

struct FloorPrefixFacts {
    prefix: GuardPrefix,
    held_prefix: GuardPrefix,
    table_paths: BTreeSet<ValuesPath>,
    anchored_bases: RefCell<BTreeMap<ValuesPath, Rc<Value>>>,
    dependency_boundaries: RefCell<Vec<(DependencyBoundaryKey, CachedPrefixBoundaries)>>,
}

#[derive(PartialEq, Eq)]
struct DependencyBoundaryKey {
    roots: BTreeSet<Vec<String>>,
    composed: usize,
    runtime: usize,
}

struct CachedPrefixBoundaries {
    touched_roots: Vec<ValuesPath>,
    member_boundaries: BTreeSet<ValuesPath>,
    member_leaves: BTreeSet<ValuesPath>,
}

struct TestedGuardPaths {
    _guard: ConditionalGuard,
    paths: Rc<BTreeSet<ValuesPath>>,
}

type DependencyGuardIgnoreCache =
    AHashMap<(CompoundGuardId, usize, usize), AHashMap<ValuesPath, bool>>;

#[derive(Default)]
struct FloorOverrideCache {
    bases: BTreeMap<BTreeSet<ValuesPath>, Rc<Value>>,
    created_bases: usize,
    hits: usize,
    shared_path_hits: usize,
    extra_full_clones: usize,
}

/// A condition whose successful or failed compilation is shared by one fact's checks.
enum LintCondition {
    Flat(Value),
    Planned(EncodedConjunction),
}

impl LintCondition {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Flat(left), Self::Flat(right)) => left == right,
            (Self::Planned(left), Self::Planned(right)) => left.legacy_eq(right),
            (Self::Flat(value), Self::Planned(plan)) | (Self::Planned(plan), Self::Flat(value)) => {
                *value == plan.flat_schema().into_value()
            }
        }
    }
}

struct LintConstraint {
    condition: LintCondition,
    validator: OnceCell<Option<ConstraintValidator>>,
}

#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LintGuardPaths {
    override_tables: BTreeSet<ValuesPath>,
}

impl LintGuardPaths {
    pub(crate) fn join(&self, other: &Self) -> Self {
        if self == other {
            return self.clone();
        }
        Self {
            override_tables: union(&self.override_tables, &other.override_tables),
        }
    }
}

fn union(left: &BTreeSet<ValuesPath>, right: &BTreeSet<ValuesPath>) -> BTreeSet<ValuesPath> {
    left.union(right).cloned().collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LintProofDocument {
    Raw,
    CoalescedLint,
    Coalesced,
    Floor,
    CreatedFloor,
    ProjectedCoalesced,
}

impl LintProofDocument {
    fn projects_guards(self) -> bool {
        matches!(
            self,
            Self::Floor | Self::CreatedFloor | Self::ProjectedCoalesced
        )
    }

    fn has_stable_address(self) -> bool {
        !matches!(self, Self::CreatedFloor)
    }
}

struct LintProofInstance<'a> {
    document: LintProofDocument,
    value: &'a Value,
}

#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct LintProofVerdict {
    disabled: BTreeSet<usize>,
    raw_uncompiled: bool,
    projection_uncompiled: bool,
}

#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct LintDecidingContext {
    boundaries: BTreeSet<ValuesPath>,
    paths: BTreeSet<ValuesPath>,
    absence_tests: BTreeSet<ValuesPath>,
}

impl LintDecidingContext {
    fn join(&self, other: &Self) -> Self {
        if self == other {
            return self.clone();
        }
        Self {
            boundaries: union(&self.boundaries, &other.boundaries),
            paths: union(&self.paths, &other.paths),
            absence_tests: union(&self.absence_tests, &other.absence_tests),
        }
    }
}

struct FailingLintProofDocuments<'a> {
    raw: Option<&'a Value>,
    coalesced_lint: Option<&'a Value>,
    floor: Vec<&'a Value>,
    terminal: bool,
    dependency_boundaries: Option<GuardEncoding<'a>>,
}

impl<'a> FailingLintProofDocuments<'a> {
    fn all_documents(&self) -> impl Iterator<Item = &'a Value> + '_ {
        self.raw
            .into_iter()
            .chain(self.coalesced_lint)
            .chain(self.floor.iter().copied())
    }

    fn document_kind(&self, has_then_paths: bool) -> Option<LintDocument> {
        if self.raw.is_some() || self.coalesced_lint.is_some() {
            Some(LintDocument::Root)
        } else if !self.floor.is_empty() || has_then_paths {
            Some(LintDocument::Floor)
        } else {
            None
        }
    }
}

fn non_graph_guards<'guard>(
    guards: &'guard GuardConjunction,
    graph: &RequirementCondition,
) -> Vec<&'guard ConditionalGuard> {
    guards
        .iter()
        .filter(|guard| {
            !matches!(guard, ConditionalGuard::Requirement(other) if std::ptr::eq(graph, other))
        })
        .collect()
}

struct LintSafeContext<'a> {
    anchor: &'a ValuesPath,
    ancestor_segments: &'a [String],
    guard_row: &'a GuardConjunction,
    constraint: &'a LintConstraint,
    then_value: &'a Value,
    coalesced_instances: &'a [&'a Value],
}

struct LintProofConstraint<'a> {
    ancestor: &'a [String],
    anchor: &'a ValuesPath,
    graph: &'a RequirementCondition,
    extra_guards: Vec<&'a ConditionalGuard>,
    then_value: &'a Value,
}

#[derive(Default)]
struct LintProofEmissions {
    kept: Vec<LintRequirement>,
    withdrawals: Vec<LintWithdrawal>,
}

impl LintProofVerdict {
    fn join(&self, other: &Self) -> Self {
        if self == other {
            return self.clone();
        }
        Self {
            disabled: self.disabled.union(&other.disabled).copied().collect(),
            raw_uncompiled: self.raw_uncompiled || other.raw_uncompiled,
            projection_uncompiled: self.projection_uncompiled || other.projection_uncompiled,
        }
    }

    fn fails_on(&self, instances: &[LintProofInstance<'_>], document: LintProofDocument) -> bool {
        let uncompiled = if document.projects_guards() {
            self.projection_uncompiled
        } else {
            self.raw_uncompiled
        };
        !uncompiled
            && instances.iter().enumerate().any(|(index, instance)| {
                instance.document == document && !self.disabled.contains(&index)
            })
    }
}

fn partition_lint_verdicts(
    graph: &RequirementCondition,
    instances: &[LintProofInstance<'_>],
    observe: impl Fn(&ConditionalGuard, ProofGuardRole) -> LintProofVerdict,
) -> Option<Vec<RequirementPartition<LintProofVerdict>>> {
    if !instances.is_empty() {
        return partition_requirement(graph, observe, LintProofVerdict::join);
    }
    // With no rejected instances, every guard has the same neutral verdict.
    let partition =
        (!matches!(graph.node(graph.root())?, RequirementConditionNode::False)).then(|| {
            RequirementPartition {
                context: LintProofVerdict::default(),
                condition: graph.clone(),
            }
        });
    Some(partition.into_iter().collect())
}

pub(crate) struct LintRequirement {
    pub(crate) guards: GuardConjunction,
    pub(crate) then_value: Value,
}

/// Relaxes constraints that `helm lint` documents fail.
///
/// `helm template` validates the coalesced values document, but `helm lint`
/// validates `CoalesceTables(overrides, values.yaml)`: the root values with
/// the user's override files and never with dependency defaults (Helm
/// v4.2.3 `pkg/chart/v2/lint/rules/values.go:62-68`). A constraint is
/// relaxed when one of two lint documents fails it while the coalesced
/// defaults satisfy it:
///
/// - the root `values.yaml` as written, judged by the whole constraint: the
///   document `helm lint` validates without overrides;
/// - the lint floor, the coalesced defaults restricted to the members the
///   root declares, with the root's nulls kept (`CoalesceTables` keeps
///   them where coalescing deletes them), judged by the constraint's lint
///   projection: the guards that already hold on the floor stay, and every
///   other guard is taken as switched on, since an override can set any
///   key, including one only a dependency declares. Setting a key creates
///   every table above it, so the floor is also judged with each table the
///   dependency defaults supply along the constraint's paths created empty:
///   the anchor and the parents of the members its guards test and its
///   `then` constrains, with every member table at a ranged segment.
///
/// A member contract, whose member conditions sit inside `then` where the
/// projection cannot switch them on, fails the lint floor at each key it
/// requires of a member that the floor lacks and the dependency defaults
/// supply: an override can switch the conditions on for that member.
///
/// The failing documents differ from the coalesced defaults only in the
/// presence of some of the constraint's paths: the ones only a dependency
/// supplies, and the root's nulls. The constraint is therefore conditioned
/// on those paths being present and non-null, which every failing lint
/// document falsifies, so its checks still apply wherever the values are
/// supplied. Only when no such path can be encoded is it withdrawn. Each
/// relaxation is recorded.
///
/// A constraint the coalesced defaults violate too is kept: the chart's own
/// defaults are rejected either way.
/// Guarded requirements also account for the deletion of a declared dependency
/// root. Terminal proofs additionally require the dependency-supplied members
/// absent from the raw defaults to be supplied.
/// An arbitrary override can delete a root or activate a dormant dependency;
/// judging only the default documents cannot establish its render-time guard.
pub(crate) struct UncoalescedRootGate<'a> {
    uncoalesced_root: Option<&'a Value>,
    /// Coalesced defaults with nested dependency `null` defaults preserved, as
    /// validated by `helm lint`'s template rule (`LintCoalescedTwice`) and by
    /// `helm template` with dependency overrides or grandchild subcharts.
    coalesced_lint_defaults: Option<&'a Value>,
    /// Members whose collision winners differ in either lint document. The gate withdraws a
    /// constraint whose guards or target overlap one.
    unknown: &'a BTreeSet<Vec<String>>,
    lint_floor: Option<(Rc<Value>, YamlValue)>,
    coalesced_defaults: &'a Value,
    relaxed: Vec<LintWithdrawal>,
    conditions: RefCell<ConditionFragmentCache>,
    validators: LintValidators<'a>,
    floor_prefixes: RefCell<AHashMap<usize, Rc<FloorPrefixFacts>>>,
    floor_overrides: RefCell<FloorOverrideCache>,
    tested_guard_paths: RefCell<AHashMap<CompoundGuardId, TestedGuardPaths>>,
    dependency_guard_ignores: RefCell<DependencyGuardIgnoreCache>,
    floor_validity_holds: RefCell<AHashMap<helm_schema_core::Validity, bool>>,
    floor_compound_holds: RefCell<AHashMap<CompoundGuardId, (ConditionalGuard, bool)>>,
    validity_overlaps_unknown: RefCell<AHashMap<helm_schema_core::Validity, bool>>,
}

impl<'a> UncoalescedRootGate<'a> {
    pub(crate) fn record_storage(&self) {
        self.conditions.borrow().record_storage();
        self.validators.record_storage();
        tracing::info_span!(
            target: "helm_schema_gen::counters", "lint_gate_storage",
            withdrawals = self.relaxed.len(), floor_prefixes = self.floor_prefixes.borrow().len(),
            floor_bases = self.floor_overrides.borrow().bases.len(),
        )
        .in_scope(|| {});
    }

    pub(crate) fn new(
        uncoalesced_root: Option<&'a Value>,
        coalesced_defaults: &'a Value,
        definitions: &'a BTreeMap<String, Value>,
    ) -> Self {
        let lint_floor = uncoalesced_root.map(|root| {
            let floor = root_declared_part(coalesced_defaults, root);
            let floor_yaml = serde_yaml::to_value(&floor).unwrap_or(YamlValue::Null);
            (Rc::new(floor), floor_yaml)
        });
        let mut conditions = ConditionFragmentCache::new();
        for (name, definition) in definitions {
            conditions.reserve(&serde_json::json!({ "$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(name) }));
            conditions.reserve(definition);
        }
        Self {
            uncoalesced_root,
            coalesced_lint_defaults: None,
            unknown: &KNOWN,
            lint_floor,
            coalesced_defaults,
            relaxed: Vec::new(),
            conditions: RefCell::new(conditions),
            validators: LintValidators::new(definitions),
            floor_prefixes: RefCell::new(AHashMap::new()),
            floor_overrides: RefCell::default(),
            tested_guard_paths: RefCell::default(),
            dependency_guard_ignores: RefCell::default(),
            floor_validity_holds: RefCell::default(),
            floor_compound_holds: RefCell::default(),
            validity_overlaps_unknown: RefCell::default(),
        }
    }

    /// Also checks `helm lint`'s twice-coalesced template-rule defaults when
    /// nested dependency `null` defaults survive coalescing.
    pub(crate) fn with_coalesced_lint_defaults(
        mut self,
        coalesced_lint_defaults: Option<&'a Value>,
    ) -> Self {
        self.coalesced_lint_defaults = coalesced_lint_defaults;
        self
    }

    /// Withdraws constraints whose guards or target overlap these unknown members.
    pub(crate) fn with_unknown(mut self, unknown: &'a BTreeSet<Vec<String>>) -> Self {
        self.unknown = unknown;
        self
    }

    pub(crate) fn reserve_condition_names(&self, schema: &Value) {
        self.conditions.borrow_mut().reserve(schema);
    }

    pub(crate) fn condition_clauses(
        &self,
        guards: &[ConditionalGuard],
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Vec<SchemaNode> {
        self.conditions
            .borrow_mut()
            .conjunction_clauses(guards, ancestor, values, absence, polarity)
    }

    pub(crate) fn planned_conjunction(
        &self,
        guards: &GuardConjunction,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> EncodedConjunction {
        self.conditions
            .borrow_mut()
            .planned_conjunction(guards, ancestor, values, absence, polarity)
    }

    pub(crate) fn supports_scope_guards<'guard>(
        &self,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
    ) -> bool {
        self.conditions.borrow().supports_scope_guards(guards)
    }

    pub(crate) fn requirements_encode_fully<'guard>(
        &self,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
        ancestor: &[String],
        encoding: GuardEncoding<'_>,
    ) -> bool {
        let GuardEncoding {
            values_yaml_doc,
            absence,
            polarity,
        } = encoding;
        let mut conditions = self.conditions.borrow_mut();
        guards.into_iter().all(|guard| {
            conditions.requirements_encode_fully(
                guard,
                ancestor,
                values_yaml_doc,
                absence,
                polarity,
            )
        })
    }

    pub(crate) fn allows_terminal_coalescing(&self) -> bool {
        self.conditions.borrow().allows_shared_conditions()
    }

    pub(crate) fn conjunction_is_type_partition(&self, condition: &EncodedConjunction) -> bool {
        let mut conditions = self.conditions.borrow_mut();
        condition.legacy_type_partition(|fragment| conditions.is_type_partition(fragment))
    }

    pub(crate) fn append_planned_conditional(
        &self,
        document: &mut crate::schema_tree::SchemaDocument,
        ancestor: &[String],
        plan: &EncodedConditionPlan,
        then_schema: SchemaNode,
    ) {
        let mut conditions = self.conditions.borrow_mut();
        let type_partition =
            plan.legacy_type_partition(|fragment| conditions.is_type_partition(fragment));
        let materializing = tracing::info_span!("materialize_planned_condition");
        let materializing_scope = materializing.enter();
        let condition = conditions.materialize_condition(plan);
        drop(materializing_scope);
        drop(materializing);
        let _append = tracing::info_span!("append_materialized_condition").entered();
        document.append_conditional_with_type_partition(
            ancestor,
            condition,
            then_schema,
            type_partition,
        );
    }

    #[tracing::instrument(skip_all, fields(anchor_depth = ancestor.len()))]
    pub(crate) fn append_conditional(
        &self,
        document: &mut crate::schema_tree::SchemaDocument,
        ancestor: &[String],
        condition: SchemaNode,
        then_schema: SchemaNode,
    ) {
        let type_partition = self.conditions.borrow_mut().is_type_partition(&condition);
        document.append_conditional_with_type_partition(
            ancestor,
            condition,
            then_schema,
            type_partition,
        );
    }

    pub(crate) fn compact_condition_junctions(
        &mut self,
        document: &crate::schema_tree::SchemaDocument,
    ) {
        self.conditions
            .get_mut()
            .compact_condition_junctions(document);
    }

    pub(crate) fn take_condition_definitions(&mut self) -> BTreeMap<String, Value> {
        self.conditions.borrow_mut().take_definitions()
    }

    pub(crate) fn begin_terminal_conditions(&mut self) {
        self.conditions.borrow_mut().begin_terminal_conditions();
    }

    /// Releases compiled judges after the conditional lint checks have completed.
    pub(crate) fn finish_conditional_lint(&mut self) {
        self.record_floor_override_cache();
        self.validators.release_compiled_parts();
        self.dependency_guard_ignores.get_mut().clear();
    }

    /// Releases lint and guard-encoding caches after terminal rows are prepared
    /// and before they are materialized into the output document.
    pub(crate) fn finish_terminal_lint(&mut self) {
        self.finish_conditional_lint();
        *self.floor_prefixes.get_mut() = AHashMap::new();
        *self.floor_overrides.get_mut() = FloorOverrideCache::default();
        *self.tested_guard_paths.get_mut() = AHashMap::new();
        *self.floor_validity_holds.get_mut() = AHashMap::new();
        *self.floor_compound_holds.get_mut() = AHashMap::new();
        *self.validity_overlaps_unknown.get_mut() = AHashMap::new();
        self.conditions.get_mut().clear_pre_materialization_caches();
    }

    /// The `then` part `if condition then then_value`, anchored at
    /// `ancestor_segments`, keeps under the lint contract: unchanged,
    /// conditioned on the paths the lint documents lack, or `None` when the
    /// constraint is withdrawn.
    /// `condition` encodes `guards` with `encoding`.
    #[tracing::instrument(skip_all, fields(guards = guard_row.len(), anchor_depth = ancestor_segments.len()))]
    pub(crate) fn lint_safe_then(
        &mut self,
        ancestor_segments: &[String],
        guard_row: &GuardConjunction,
        condition: &SchemaNode,
        then_value: Value,
        encoding: GuardEncoding<'_>,
    ) -> Option<Value> {
        if self.uncoalesced_root.is_none() && self.coalesced_lint_defaults.is_none() {
            return Some(then_value);
        }
        if self.overlaps_unknown(ancestor_segments, guard_row, &then_value) {
            self.withdraw_overlap(ancestor_segments);
            return None;
        }
        self.lint_safe_constraint(
            ancestor_segments,
            guard_row,
            &LintConstraint {
                condition: LintCondition::Flat(condition.clone().into_value()),
                validator: OnceCell::new(),
            },
            then_value,
            encoding,
        )
    }

    pub(crate) fn lint_safe_planned_then(
        &mut self,
        ancestor_segments: &[String],
        guard_row: &GuardConjunction,
        condition: &EncodedConjunction,
        then_value: Value,
        encoding: GuardEncoding<'_>,
    ) -> Option<Value> {
        if self.uncoalesced_root.is_none() && self.coalesced_lint_defaults.is_none() {
            return Some(then_value);
        }
        if self.overlaps_unknown(ancestor_segments, guard_row, &then_value) {
            self.withdraw_overlap(ancestor_segments);
            return None;
        }
        self.lint_safe_constraint(
            ancestor_segments,
            guard_row,
            &LintConstraint {
                condition: LintCondition::Planned(condition.clone()),
                validator: OnceCell::new(),
            },
            then_value,
            encoding,
        )
    }

    pub(crate) fn lint_guard_paths(&self, guard: &ConditionalGuard) -> LintGuardPaths {
        let Some((floor, _)) = self.lint_floor.as_ref() else {
            return LintGuardPaths::default();
        };
        if self.guard_overlaps_unknown(guard) {
            return LintGuardPaths::default();
        }
        let mut paths = LintGuardPaths::default();
        let collect_parent = |path: &ValuesPath, out: &mut BTreeSet<ValuesPath>| {
            if let Some(parent) = path.parent() {
                let segments = parent.segments().collect::<Vec<_>>();
                collect_missing_override_tables(
                    Some(floor),
                    self.coalesced_defaults,
                    &segments,
                    &ValuesPath::default(),
                    out,
                );
            }
        };
        for path in guard.value_paths() {
            collect_parent(&path, &mut paths.override_tables);
        }
        crate::condition_encoding::visit_guard_validities(guard, &mut |head| {
            for path in head.value_paths_ref() {
                collect_parent(path, &mut paths.override_tables);
            }
        });
        paths
    }

    /// Checks each shared proof region under its existing lint document judgments.
    ///
    /// The caller supplies a region with one set of floor override tables.
    /// Partition by guard truth at the comparison instances before choosing deciding paths.
    /// A coalesced failure in one alternative must not prevent
    /// relaxation of another alternative that fails only under lint.
    pub(crate) fn lint_requirement_partitions(
        &mut self,
        ancestor: &[String],
        guards: &GuardConjunction,
        graph: &RequirementCondition,
        then_value: Value,
        encoding: GuardEncoding<'_>,
    ) -> Vec<LintRequirement> {
        if (self.uncoalesced_root.is_some() || self.coalesced_lint_defaults.is_some())
            && self.overlaps_unknown(ancestor, guards, &then_value)
        {
            self.withdraw_overlap(ancestor);
            return Vec::new();
        }
        let Some((raw, (floor, floor_yaml))) = self.uncoalesced_root.zip(self.lint_floor.as_ref())
        else {
            let Some(coalesced_lint) = self.coalesced_lint_defaults else {
                return vec![LintRequirement {
                    guards: guards.clone(),
                    then_value,
                }];
            };
            return self.lint_requirement_partitions_coalesced_lint_only(
                ancestor,
                guards,
                graph,
                &then_value,
                encoding,
                coalesced_lint,
            );
        };
        let anchor = ValuesPath::from_segments(
            ancestor
                .iter()
                .map(|segment| Segment::from_encoded_component(segment)),
        );
        let mut created = Cow::Borrowed(floor.as_ref());
        self.create_requirement_floor_tables(&anchor, guards, &then_value, &mut created);
        let created_distinct = matches!(created, Cow::Owned(_));
        let proof_documents =
            self.raw_proof_documents(raw, floor.as_ref(), created.as_ref(), created_distinct);
        let instances = self.lint_proof_instances(proof_documents, ancestor, &then_value);
        let then_compiles = instances.is_some();
        let instances = instances.unwrap_or_default();
        let observe = |guard: &ConditionalGuard, role: ProofGuardRole| {
            self.lint_proof_guard_verdict(guard, role, ancestor, encoding, floor_yaml, &instances)
        };
        let extra_guards = non_graph_guards(guards, graph);
        let extras = extra_guards
            .iter()
            .fold(LintProofVerdict::default(), |combined, guard| {
                combined.join(&observe(guard, ProofGuardRole::Leaf))
            });
        let Some(partitions) = partition_lint_verdicts(graph, &instances, observe) else {
            return Vec::new();
        };
        let dependency_boundaries =
            (!encoding.absence.dependency_roots.is_empty()).then_some(encoding);
        let mut emissions = LintProofEmissions::default();
        for partition in partitions {
            let verdict = partition.context.join(&extras);
            let coalesced_holds = !verdict.fails_on(&instances, LintProofDocument::Coalesced);
            let raw_fails = coalesced_holds && verdict.fails_on(&instances, LintProofDocument::Raw);
            let coalesced_lint = self.coalesced_lint_defaults.filter(|_| {
                coalesced_holds && verdict.fails_on(&instances, LintProofDocument::CoalescedLint)
            });
            let projected_coalesced_holds =
                !verdict.fails_on(&instances, LintProofDocument::ProjectedCoalesced);
            let failing_floor = [
                (LintProofDocument::Floor, floor.as_ref()),
                (LintProofDocument::CreatedFloor, created.as_ref()),
            ]
            .into_iter()
            .filter_map(|(document, value)| {
                (projected_coalesced_holds && verdict.fails_on(&instances, document))
                    .then_some(value)
            })
            .collect::<Vec<_>>();
            let lacking = if coalesced_holds && then_compiles && !verdict.raw_uncompiled {
                self.member_requirements_the_floor_lacks(&anchor, &then_value)
            } else {
                BTreeSet::new()
            };
            let failing = FailingLintProofDocuments {
                raw: raw_fails.then_some(raw),
                coalesced_lint,
                floor: failing_floor,
                terminal: then_value == Value::Bool(false),
                dependency_boundaries,
            };
            self.emit_lint_proof(
                LintProofConstraint {
                    ancestor,
                    anchor: &anchor,
                    graph: &partition.condition,
                    extra_guards: extra_guards.clone(),
                    then_value: &then_value,
                },
                &failing,
                raw,
                floor_yaml,
                lacking,
                &mut emissions,
            );
        }
        self.relaxed.extend(emissions.withdrawals);
        emissions.kept
    }

    fn raw_proof_documents<'v>(
        &self,
        raw: &'v Value,
        floor: &'v Value,
        created: &'v Value,
        created_distinct: bool,
    ) -> Vec<(LintProofDocument, &'v Value)>
    where
        'a: 'v,
    {
        let mut documents = Vec::with_capacity(6);
        documents.push((LintProofDocument::Raw, raw));
        if let Some(coalesced_lint) = self.coalesced_lint_defaults {
            documents.push((LintProofDocument::CoalescedLint, coalesced_lint));
        }
        documents.push((LintProofDocument::Coalesced, self.coalesced_defaults));
        documents.push((LintProofDocument::Floor, floor));
        if created_distinct {
            documents.push((LintProofDocument::CreatedFloor, created));
        }
        documents.push((
            LintProofDocument::ProjectedCoalesced,
            self.coalesced_defaults,
        ));
        documents
    }

    fn lint_requirement_partitions_coalesced_lint_only(
        &mut self,
        ancestor: &[String],
        guards: &GuardConjunction,
        graph: &RequirementCondition,
        then_value: &Value,
        encoding: GuardEncoding<'_>,
        coalesced_lint: &'a Value,
    ) -> Vec<LintRequirement> {
        let anchor = ValuesPath::from_segments(
            ancestor
                .iter()
                .map(|segment| Segment::from_encoded_component(segment)),
        );
        let instances = self
            .lint_proof_instances(
                [
                    (LintProofDocument::CoalescedLint, coalesced_lint),
                    (LintProofDocument::Coalesced, self.coalesced_defaults),
                ],
                ancestor,
                then_value,
            )
            .unwrap_or_default();
        let empty_floor = YamlValue::Null;
        let observe = |guard: &ConditionalGuard, role: ProofGuardRole| {
            self.lint_proof_guard_verdict(guard, role, ancestor, encoding, &empty_floor, &instances)
        };
        let extra_guards = non_graph_guards(guards, graph);
        let extras = extra_guards
            .iter()
            .fold(LintProofVerdict::default(), |combined, guard| {
                combined.join(&observe(guard, ProofGuardRole::Leaf))
            });
        let Some(partitions) = partition_lint_verdicts(graph, &instances, observe) else {
            return Vec::new();
        };
        let mut emissions = LintProofEmissions::default();
        for partition in partitions {
            let verdict = partition.context.join(&extras);
            let coalesced_holds = !verdict.fails_on(&instances, LintProofDocument::Coalesced);
            let failing_coalesced_lint = (coalesced_holds
                && verdict.fails_on(&instances, LintProofDocument::CoalescedLint))
            .then_some(coalesced_lint);
            let failing = FailingLintProofDocuments {
                raw: None,
                coalesced_lint: failing_coalesced_lint,
                floor: Vec::new(),
                terminal: *then_value == Value::Bool(false),
                dependency_boundaries: None,
            };
            self.emit_lint_proof(
                LintProofConstraint {
                    ancestor,
                    anchor: &anchor,
                    graph: &partition.condition,
                    extra_guards: extra_guards.clone(),
                    then_value,
                },
                &failing,
                coalesced_lint,
                &empty_floor,
                BTreeSet::new(),
                &mut emissions,
            );
        }
        self.relaxed.extend(emissions.withdrawals);
        emissions.kept
    }

    fn emit_lint_proof(
        &self,
        proof: LintProofConstraint<'_>,
        failing: &FailingLintProofDocuments<'_>,
        raw: &Value,
        floor_yaml: &YamlValue,
        mut then_paths: BTreeSet<ValuesPath>,
        emissions: &mut LintProofEmissions,
    ) {
        let LintProofConstraint {
            ancestor,
            anchor,
            graph,
            extra_guards,
            then_value,
        } = proof;
        for document in failing.all_documents() {
            self.collect_deciding_paths(
                document,
                std::iter::empty(),
                then_value,
                anchor,
                &mut then_paths,
            );
        }
        let lint_document = failing.document_kind(!then_paths.is_empty());
        let row_with = |condition| -> GuardConjunction {
            extra_guards
                .iter()
                .map(|&guard| guard.clone())
                .chain(std::iter::once(ConditionalGuard::Requirement(condition)))
                .collect::<Vec<_>>()
                .into()
        };
        if lint_document.is_none() && failing.dependency_boundaries.is_none() {
            emissions.kept.push(LintRequirement {
                guards: row_with(graph.clone()),
                then_value: then_value.clone(),
            });
            return;
        }
        let observe = |guard: &ConditionalGuard, _role| {
            self.lint_deciding_context(anchor, guard, raw, floor_yaml, failing)
        };
        let Some(decisions) = partition_requirement(graph, observe, LintDecidingContext::join)
        else {
            return;
        };
        let extra_context = extra_guards
            .iter()
            .fold(LintDecidingContext::default(), |combined, guard| {
                combined.join(&observe(guard, ProofGuardRole::Leaf))
            });
        for decision in decisions {
            let LintDecidingContext {
                boundaries,
                mut paths,
                absence_tests,
            } = decision.context.join(&extra_context);
            let boundaries = dependency_boundary_leaves(boundaries.iter());
            let lint_document =
                lint_document.or_else(|| (!boundaries.is_empty()).then_some(LintDocument::Floor));
            paths.extend(boundaries);
            paths.extend(then_paths.iter().cloned());
            let guard_row = row_with(decision.condition);
            if let Some(document) = lint_document {
                let deciding_absence = !paths.is_disjoint(&absence_tests);
                let then_value = (!deciding_absence)
                    .then(|| {
                        condition_on_deciding_paths(
                            ancestor,
                            &guard_row,
                            &paths,
                            then_value.clone(),
                        )
                    })
                    .flatten();
                let outcome = if then_value.is_some() {
                    LintOutcome::Conditioned
                } else {
                    LintOutcome::Withdrawn
                };
                emissions.withdrawals.push(LintWithdrawal {
                    anchor: anchor.clone(),
                    document,
                    deciding_paths: paths.into_iter().collect(),
                    outcome,
                });
                if let Some(then_value) = then_value {
                    emissions.kept.push(LintRequirement {
                        guards: guard_row,
                        then_value,
                    });
                }
            } else {
                emissions.kept.push(LintRequirement {
                    guards: guard_row,
                    then_value: then_value.clone(),
                });
            }
        }
    }

    fn lint_deciding_context(
        &self,
        anchor: &ValuesPath,
        guard: &ConditionalGuard,
        raw: &Value,
        floor_yaml: &YamlValue,
        failing: &FailingLintProofDocuments<'_>,
    ) -> LintDecidingContext {
        let mut context = LintDecidingContext::default();
        if let Some(encoding) = failing.dependency_boundaries {
            context.boundaries = if failing.terminal {
                self.collect_dependency_boundaries(raw, anchor, std::iter::once(guard), encoding)
            } else {
                self.deletable_dependency_roots(raw, anchor, std::iter::once(guard), encoding)
            };
        }
        let keep_floor_guard =
            !failing.floor.is_empty() && self.guard_holds_on_floor(guard, floor_yaml);
        for document in failing
            .raw
            .into_iter()
            .chain(failing.coalesced_lint)
            .chain(failing.floor.iter().copied().filter(|_| keep_floor_guard))
        {
            self.collect_deciding_paths(
                document,
                std::iter::once(guard),
                &Value::Bool(false),
                &ValuesPath::default(),
                &mut context.paths,
            );
        }
        if let ConditionalGuard::Absent { path } = guard {
            context.absence_tests.insert(path.clone());
        }
        context
    }

    fn create_requirement_floor_tables(
        &self,
        anchor: &ValuesPath,
        guards: &GuardConjunction,
        then_value: &Value,
        created: &mut Cow<'_, Value>,
    ) {
        let mut tables = BTreeSet::from([anchor.clone()]);
        for guard in guards {
            tables.extend(guard.value_paths().iter().filter_map(ValuesPath::parent));
            crate::condition_encoding::visit_guard_validities(guard, &mut |head| {
                tables.extend(head.value_paths_ref().iter().filter_map(ValuesPath::parent));
            });
        }
        let mut paths = BTreeSet::new();
        collect_property_paths(then_value, anchor, &mut paths);
        tables.extend(paths.iter().filter_map(ValuesPath::parent));
        for path in tables {
            let segments = path.segments().collect::<Vec<_>>();
            create_override_tables(created, self.coalesced_defaults, &segments);
        }
    }

    fn lint_proof_instances<'v>(
        &self,
        documents: impl IntoIterator<Item = (LintProofDocument, &'v Value)>,
        ancestor: &[String],
        then_value: &Value,
    ) -> Option<Vec<LintProofInstance<'v>>> {
        let definitions = self.conditions.borrow();
        let validator = self.validators.constraint_validator(
            &Value::Bool(true),
            then_value,
            &definitions.definitions,
        )?;
        let mut picked = Vec::new();
        for (document, value) in documents {
            let stable = document.has_stable_address();
            let mut instances = Vec::new();
            collect_anchored_instances(value, ancestor, &mut instances);
            picked.extend(
                instances
                    .into_iter()
                    .filter(|instance| !self.is_valid_instance(&validator, instance, stable))
                    .map(|value| LintProofInstance { document, value }),
            );
        }
        Some(picked)
    }

    fn lint_proof_guard_verdict(
        &self,
        guard: &ConditionalGuard,
        role: ProofGuardRole,
        ancestor: &[String],
        encoding: GuardEncoding<'_>,
        floor: &YamlValue,
        instances: &[LintProofInstance<'_>],
    ) -> LintProofVerdict {
        if instances.is_empty() {
            return LintProofVerdict::default();
        }
        let condition = SchemaNode::all_of(self.condition_clauses(
            std::slice::from_ref(guard),
            ancestor,
            encoding.values_yaml_doc,
            encoding.absence,
            match role {
                ProofGuardRole::Leaf => encoding.polarity,
                ProofGuardRole::SplitTest => ConditionPolarity::Exact,
            },
        ))
        .into_value();
        let projected_away = !self.guard_holds_on_floor(guard, floor);
        let definitions = self.conditions.borrow();
        let Some(validator) = self.validators.constraint_validator(
            &condition,
            &Value::Bool(false),
            &definitions.definitions,
        ) else {
            return LintProofVerdict {
                raw_uncompiled: true,
                projection_uncompiled: !projected_away,
                ..LintProofVerdict::default()
            };
        };
        LintProofVerdict {
            disabled: instances
                .iter()
                .enumerate()
                .filter_map(|(index, instance)| {
                    (!(projected_away && instance.document.projects_guards())
                        && self.is_valid_instance(
                            &validator,
                            instance.value,
                            instance.document.has_stable_address(),
                        ))
                    .then_some(index)
                })
                .collect(),
            raw_uncompiled: false,
            projection_uncompiled: false,
        }
    }

    /// Whether a constraint's guards or target lie on an unknown member's path. Lint
    /// acceptance there is undecidable, so the gate withdraws the constraint. A `false` target
    /// rejects every instance and reads no member.
    fn overlaps_unknown(
        &self,
        ancestor_segments: &[String],
        guards: &GuardConjunction,
        then_value: &Value,
    ) -> bool {
        let target = ancestor_segments.iter().map(|segment| {
            Segment::from_encoded_component(segment)
                .literal()
                .map(str::to_owned)
        });
        guards
            .iter()
            .any(|guard| self.guard_overlaps_unknown(guard))
            || (*then_value != Value::Bool(false)
                && self
                    .unknown
                    .iter()
                    .any(|unknown| on_path(target.clone(), unknown)))
    }

    fn guard_overlaps_unknown(&self, guard: &ConditionalGuard) -> bool {
        if self.unknown.is_empty() {
            return false;
        }
        let path_overlaps = |path: &ValuesPath| {
            self.unknown.iter().any(|unknown| {
                on_path(
                    path.segments()
                        .map(|segment| segment.literal().map(str::to_owned)),
                    unknown,
                )
            })
        };
        if guard.value_paths().iter().any(path_overlaps) {
            return true;
        }
        let mut overlaps_validity = false;
        crate::condition_encoding::visit_guard_validities(guard, &mut |head| {
            if overlaps_validity {
                return;
            }
            let cached = self.validity_overlaps_unknown.borrow().get(head).copied();
            let overlaps = cached.unwrap_or_else(|| {
                let overlaps = head.value_paths_ref().iter().any(path_overlaps);
                self.validity_overlaps_unknown
                    .borrow_mut()
                    .insert(head.clone(), overlaps);
                overlaps
            });
            overlaps_validity = overlaps;
        });
        overlaps_validity
    }

    fn guard_holds_on_floor(&self, guard: &ConditionalGuard, floor: &YamlValue) -> bool {
        if let ConditionalGuard::Validity(head) = guard {
            if let Some(&cached) = self.floor_validity_holds.borrow().get(head) {
                return cached;
            }
            let holds = holds_on(guard, floor);
            self.floor_validity_holds
                .borrow_mut()
                .insert(head.clone(), holds);
            return holds;
        }
        if let Some(id) = CompoundGuardId::of(guard) {
            if let Some((_, cached)) = self.floor_compound_holds.borrow().get(&id) {
                return *cached;
            }
            let holds = holds_on(guard, floor);
            self.floor_compound_holds
                .borrow_mut()
                .insert(id, (guard.clone(), holds));
            return holds;
        }
        holds_on(guard, floor)
    }

    fn is_valid_instance(
        &self,
        validator: &ConstraintValidator,
        instance: &Value,
        stable: bool,
    ) -> bool {
        if stable {
            self.validators.is_valid_stable(validator, instance)
        } else {
            self.validators.is_valid_ephemeral(validator, instance)
        }
    }

    fn withdraw_overlap(&mut self, ancestor_segments: &[String]) {
        self.relaxed.push(LintWithdrawal {
            anchor: ValuesPath::from_segments(
                ancestor_segments
                    .iter()
                    .map(|segment| Segment::from_encoded_component(segment)),
            ),
            document: LintDocument::Root,
            deciding_paths: Vec::new(),
            outcome: LintOutcome::Withdrawn,
        });
    }

    fn lint_safe_constraint(
        &mut self,
        ancestor_segments: &[String],
        guard_row: &GuardConjunction,
        constraint: &LintConstraint,
        then_value: Value,
        encoding: GuardEncoding<'_>,
    ) -> Option<Value> {
        if self.uncoalesced_root.is_none() && self.coalesced_lint_defaults.is_none() {
            return Some(then_value);
        }
        let anchor = ValuesPath::from_segments(
            ancestor_segments
                .iter()
                .map(|segment| Segment::from_encoded_component(segment)),
        );
        let mut coalesced_instances = Vec::new();
        collect_anchored_instances(
            self.coalesced_defaults,
            ancestor_segments,
            &mut coalesced_instances,
        );
        let context = LintSafeContext {
            anchor: &anchor,
            ancestor_segments,
            guard_row,
            constraint,
            then_value: &then_value,
            coalesced_instances: &coalesced_instances,
        };
        let mut deciding_paths = BTreeSet::new();
        let mut document = None;
        if let Some(uncoalesced_root) = self.uncoalesced_root {
            self.collect_root_lint_failures(
                uncoalesced_root,
                &context,
                encoding,
                &mut deciding_paths,
                &mut document,
            );
        }
        if let Some(coalesced_lint) = self.coalesced_lint_defaults {
            self.collect_coalesced_lint_failure(
                coalesced_lint,
                &context,
                &mut deciding_paths,
                &mut document,
            );
        }
        let Some(document) = document else {
            return Some(then_value);
        };
        let kept =
            condition_on_deciding_paths(ancestor_segments, guard_row, &deciding_paths, then_value);
        let outcome = if kept.is_some() {
            LintOutcome::Conditioned
        } else {
            LintOutcome::Withdrawn
        };
        tracing::debug!(
            anchor = anchor.encode(),
            ?document,
            ?outcome,
            "relaxed a constraint that a helm lint document fails"
        );
        self.relaxed.push(LintWithdrawal {
            anchor,
            document,
            deciding_paths: deciding_paths.into_iter().collect(),
            outcome,
        });
        kept
    }

    fn collect_root_lint_failures(
        &self,
        uncoalesced_root: &Value,
        context: &LintSafeContext<'_>,
        encoding: GuardEncoding<'_>,
        deciding_paths: &mut BTreeSet<ValuesPath>,
        document: &mut Option<LintDocument>,
    ) {
        let LintSafeContext {
            anchor,
            ancestor_segments,
            guard_row,
            constraint,
            then_value,
            coalesced_instances,
        } = *context;
        *deciding_paths = if *then_value == Value::Bool(false) {
            self.dependency_boundary_paths(anchor, guard_row, encoding)
        } else {
            self.deletable_dependency_roots(uncoalesced_root, anchor, guard_row.iter(), encoding)
        };
        *document = (!deciding_paths.is_empty()).then_some(LintDocument::Floor);
        let mut instances = Vec::new();
        collect_anchored_instances(uncoalesced_root, ancestor_segments, &mut instances);
        if self.fails_only_lint(
            &instances,
            true,
            coalesced_instances,
            constraint,
            then_value,
        ) {
            *document = Some(LintDocument::Root);
            self.collect_deciding_paths(
                uncoalesced_root,
                guard_row,
                then_value,
                anchor,
                deciding_paths,
            );
        }
        if let Some((held, failing)) = self.floor_failure(
            anchor,
            ancestor_segments,
            guard_row,
            then_value,
            encoding,
            constraint,
        ) {
            document.get_or_insert(LintDocument::Floor);
            for floor in &failing {
                self.collect_deciding_paths(floor, &held, then_value, anchor, deciding_paths);
            }
        }
        let lacking = self.member_requirements_the_floor_lacks(anchor, then_value);
        if !lacking.is_empty()
            && self
                .prepared_validator(constraint, then_value)
                .is_some_and(|validator| {
                    coalesced_instances
                        .iter()
                        .all(|instance| self.validators.is_valid_stable(validator, instance))
                })
        {
            document.get_or_insert(LintDocument::Floor);
            deciding_paths.extend(lacking);
        }
    }

    fn collect_coalesced_lint_failure(
        &self,
        coalesced_lint: &Value,
        context: &LintSafeContext<'_>,
        deciding_paths: &mut BTreeSet<ValuesPath>,
        document: &mut Option<LintDocument>,
    ) {
        let LintSafeContext {
            anchor,
            ancestor_segments,
            guard_row,
            constraint,
            then_value,
            coalesced_instances,
        } = *context;
        let mut coalesced_lint_instances = Vec::new();
        collect_anchored_instances(
            coalesced_lint,
            ancestor_segments,
            &mut coalesced_lint_instances,
        );
        if self.fails_only_lint(
            &coalesced_lint_instances,
            true,
            coalesced_instances,
            constraint,
            then_value,
        ) {
            document.get_or_insert(LintDocument::Root);
            self.collect_deciding_paths(
                coalesced_lint,
                guard_row,
                then_value,
                anchor,
                deciding_paths,
            );
        }
    }

    /// Flat proofs already share their disjunction in the schema. An arm
    /// can relax only the presence tests imposed by its siblings.
    pub(crate) fn terminal_omission_alternatives(
        &self,
        ancestor: &[String],
        guards: &GuardConjunction,
        encoding: GuardEncoding<'_>,
    ) -> Vec<GuardConjunction> {
        let Some(raw) = self
            .uncoalesced_root
            .filter(|_| !encoding.absence.dependency_roots.is_empty())
        else {
            return Vec::new();
        };
        let Some((index, target_guard, arms)) =
            guards.iter().enumerate().find_map(|(offset, guard)| {
                if let ConditionalGuard::AnyOf(arms) = guard {
                    Some((offset, guard, arms))
                } else {
                    None
                }
            })
        else {
            return Vec::new();
        };
        let anchor = ValuesPath::from_segments(
            ancestor
                .iter()
                .map(|segment| Segment::from_encoded_component(segment)),
        );
        let joint = self.dependency_boundary_paths(&anchor, guards, encoding);
        if joint.is_empty() {
            return Vec::new();
        }
        let parsed_roots = parse_dependency_roots(encoding.absence.dependency_roots);
        let shared_boundaries = self.shared_omission_boundaries(
            raw,
            &anchor,
            guards,
            index,
            target_guard,
            &parsed_roots,
            encoding,
        );
        let mut independent = Vec::new();
        let mut arm_boundaries = BTreeSet::new();
        for arm in arms.iter() {
            arm_boundaries.clear();
            self.collect_arm_dependency_boundaries(
                raw,
                &anchor,
                arm,
                &parsed_roots,
                encoding,
                &mut arm_boundaries,
            );
            let boundaries = dependency_boundary_leaves(shared_boundaries.union(&arm_boundaries));
            if joint.iter().any(|path| {
                !boundaries
                    .iter()
                    .any(|kept| kept == path || kept.is_descendant_of(path))
            }) {
                let mut row = guards
                    .iter()
                    .enumerate()
                    .filter(|(offset, _)| *offset != index)
                    .map(|(_, guard)| guard.clone())
                    .collect::<Vec<_>>();
                if let ConditionalGuard::AllOf(members) = arm {
                    row.extend(members.iter().cloned());
                } else {
                    row.push(arm.clone());
                }
                independent.push(GuardConjunction::from(row));
            }
        }
        independent
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper sharing parsed dependency roots across terminal omission arms"
    )]
    fn shared_omission_boundaries(
        &self,
        raw: &Value,
        anchor: &ValuesPath,
        guards: &GuardConjunction,
        index: usize,
        target_guard: &ConditionalGuard,
        parsed_roots: &[ValuesPath],
        encoding: GuardEncoding<'_>,
    ) -> BTreeSet<ValuesPath> {
        if let Some(((prefix, extras), (_, floor))) =
            guards.canonical_parts().zip(self.lint_floor.as_ref())
            && prefix.canonical().binary_search(target_guard).is_err()
        {
            let mut combined = BTreeSet::new();
            let facts = self.floor_prefix_facts(prefix, floor);
            self.with_prefix_boundaries(&facts, raw, parsed_roots, encoding, |cached| {
                combined.clone_from(&cached.member_boundaries);
                for root in &cached.touched_roots {
                    if anchor != root && !anchor.is_descendant_of(root) {
                        combined.insert(root.clone());
                    }
                }
            });
            let mut skipped_target = false;
            for guard in extras {
                if !skipped_target && guard == target_guard {
                    skipped_target = true;
                    continue;
                }
                self.collect_guard_dependency_boundaries(
                    raw,
                    anchor,
                    guard,
                    parsed_roots,
                    encoding,
                    &mut combined,
                );
            }
            return combined;
        }
        self.collect_dependency_boundaries_with_roots(
            raw,
            anchor,
            guards
                .iter()
                .enumerate()
                .filter(|(offset, _)| *offset != index)
                .map(|(_, guard)| guard),
            parsed_roots,
            encoding,
        )
    }

    fn collect_arm_dependency_boundaries(
        &self,
        raw: &Value,
        anchor: &ValuesPath,
        arm: &ConditionalGuard,
        parsed_roots: &[ValuesPath],
        encoding: GuardEncoding<'_>,
        boundaries: &mut BTreeSet<ValuesPath>,
    ) {
        if let ConditionalGuard::AllOf(members) = arm {
            for member in members.iter() {
                self.collect_guard_dependency_boundaries(
                    raw,
                    anchor,
                    member,
                    parsed_roots,
                    encoding,
                    boundaries,
                );
            }
        } else {
            self.collect_guard_dependency_boundaries(
                raw,
                anchor,
                arm,
                parsed_roots,
                encoding,
                boundaries,
            );
        }
    }

    /// The inputs whose absence can select a dependency refill or a default
    /// omitted from raw lint values, independently of the defaults' liveness.
    ///
    /// A dependency root at or above `anchor` is none of them. The anchored
    /// clause is judged only on a supplied anchor table. Where the root values
    /// declare that table, lint coalescing deletes an override's null for it
    /// (Helm v4.2.3 `pkg/chart/common/util/coalesce.go:313-358`); where they do
    /// not, the members only the dependency supplies stay deciding.
    fn dependency_boundary_paths(
        &self,
        anchor: &ValuesPath,
        guards: &GuardConjunction,
        encoding: GuardEncoding<'_>,
    ) -> BTreeSet<ValuesPath> {
        let dependency_roots = encoding.absence.dependency_roots;
        let Some(raw) = self
            .uncoalesced_root
            .filter(|_| !dependency_roots.is_empty())
        else {
            return BTreeSet::new();
        };
        let Some(((prefix, extras), (_, floor))) =
            guards.canonical_parts().zip(self.lint_floor.as_ref())
        else {
            let parsed_roots = parse_dependency_roots(dependency_roots);
            let boundaries = self.collect_dependency_boundaries_with_roots(
                raw,
                anchor,
                guards,
                &parsed_roots,
                encoding,
            );
            return dependency_boundary_leaves(boundaries.iter());
        };
        let mut parsed_roots = None;
        let extra_boundaries = if extras.is_empty() {
            BTreeSet::new()
        } else {
            let roots =
                parsed_roots.get_or_insert_with(|| parse_dependency_roots(dependency_roots));
            self.collect_dependency_boundaries_with_roots(raw, anchor, extras, roots, encoding)
        };
        let facts = self.floor_prefix_facts(prefix, floor);
        let composed = std::ptr::from_ref(encoding.values_yaml_doc).addr();
        let runtime = std::ptr::from_ref(encoding.absence.runtime_defaults).addr();
        let mut cached = facts.dependency_boundaries.borrow_mut();
        let entry_idx = if let Some(pos) = cached.iter().position(|(key, _)| {
            key.composed == composed && key.runtime == runtime && key.roots == *dependency_roots
        }) {
            pos
        } else {
            let roots =
                parsed_roots.get_or_insert_with(|| parse_dependency_roots(dependency_roots));
            let computed = self.collect_prefix_dependency_boundaries(
                raw,
                prefix.canonical().iter(),
                roots,
                encoding,
            );
            cached.push((
                DependencyBoundaryKey {
                    roots: dependency_roots.clone(),
                    composed,
                    runtime,
                },
                computed,
            ));
            cached.len() - 1
        };
        let Some((_, prefix_boundaries)) = cached.get(entry_idx) else {
            return BTreeSet::new();
        };
        let mut has_active_root = false;
        for root in &prefix_boundaries.touched_roots {
            if anchor != root && !anchor.is_descendant_of(root) {
                has_active_root = true;
                break;
            }
        }
        if !has_active_root && extra_boundaries.is_empty() {
            return prefix_boundaries.member_leaves.clone();
        }
        if !has_active_root {
            return dependency_boundary_leaves(
                prefix_boundaries.member_boundaries.union(&extra_boundaries),
            );
        }
        let mut merged = prefix_boundaries.member_boundaries.clone();
        for root in &prefix_boundaries.touched_roots {
            if anchor != root && !anchor.is_descendant_of(root) {
                merged.insert(root.clone());
            }
        }
        if extra_boundaries.is_empty() {
            dependency_boundary_leaves(merged.iter())
        } else {
            dependency_boundary_leaves(merged.union(&extra_boundaries))
        }
    }

    fn with_prefix_boundaries(
        &self,
        facts: &FloorPrefixFacts,
        raw: &Value,
        parsed_roots: &[ValuesPath],
        encoding: GuardEncoding<'_>,
        visit: impl FnOnce(&CachedPrefixBoundaries),
    ) {
        let dependency_roots = encoding.absence.dependency_roots;
        let composed = std::ptr::from_ref(encoding.values_yaml_doc).addr();
        let runtime = std::ptr::from_ref(encoding.absence.runtime_defaults).addr();
        let mut cached = facts.dependency_boundaries.borrow_mut();
        let entry_idx = if let Some(pos) = cached.iter().position(|(key, _)| {
            key.composed == composed && key.runtime == runtime && key.roots == *dependency_roots
        }) {
            pos
        } else {
            let computed = self.collect_prefix_dependency_boundaries(
                raw,
                facts.prefix.canonical().iter(),
                parsed_roots,
                encoding,
            );
            cached.push((
                DependencyBoundaryKey {
                    roots: dependency_roots.clone(),
                    composed,
                    runtime,
                },
                computed,
            ));
            cached.len() - 1
        };
        if let Some((_, entry)) = cached.get(entry_idx) {
            visit(entry);
        }
    }

    fn tested_guard_paths(&self, guard: &ConditionalGuard) -> Rc<BTreeSet<ValuesPath>> {
        let collect = || {
            let mut paths = guard.value_paths();
            collect_tested_keys(guard, &mut paths, &mut AHashSet::new());
            Rc::new(paths)
        };
        let Some(id) = CompoundGuardId::of(guard) else {
            return collect();
        };
        self.tested_guard_paths
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| TestedGuardPaths {
                _guard: guard.clone(),
                paths: collect(),
            })
            .paths
            .clone()
    }

    /// A null override removes a declared dependency table from raw lint. Guards
    /// reading into it can then disagree with the reads from the refilled chart.
    /// A null for an undeclared key survives raw lint, and a supplied dependency
    /// keeps its own member-level checks.
    fn deletable_dependency_roots<'guard>(
        &self,
        raw: &Value,
        anchor: &ValuesPath,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
        encoding: GuardEncoding<'_>,
    ) -> BTreeSet<ValuesPath> {
        if encoding.absence.dependency_roots.is_empty() {
            return BTreeSet::new();
        }
        let roots = encoding
            .absence
            .dependency_roots
            .iter()
            .filter_map(|keys| {
                let root = ValuesPath::from_segments(keys.iter().cloned());
                let declared = keys.iter().try_fold(raw, |table, key| table.get(key));
                (declared.is_some_and(Value::is_object)
                    && anchor != &root
                    && !anchor.is_descendant_of(&root))
                .then_some(root)
            })
            .collect::<Vec<_>>();
        let mut deciding = BTreeSet::new();
        for guard in guards {
            let paths = self.tested_guard_paths(guard);
            deciding.extend(
                roots
                    .iter()
                    .filter(|root| {
                        paths
                            .iter()
                            .any(|path| path == *root || path.is_descendant_of(root))
                    })
                    .cloned(),
            );
        }
        deciding
    }

    fn collect_prefix_dependency_boundaries<'guard>(
        &self,
        raw: &Value,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
        roots: &[ValuesPath],
        encoding: GuardEncoding<'_>,
    ) -> CachedPrefixBoundaries {
        let mut touched = vec![false; roots.len()];
        let mut member_boundaries = BTreeSet::new();
        let composed_addr = std::ptr::from_ref(encoding.values_yaml_doc).addr();
        let runtime_addr = std::ptr::from_ref(encoding.absence.runtime_defaults).addr();
        for guard in guards {
            let guard_id = CompoundGuardId::of(guard);
            let mut presence = None;
            for path in self.tested_guard_paths(guard).iter() {
                let mut under_dependency = false;
                for (root_idx, root) in roots.iter().enumerate() {
                    if path != root && !path.is_descendant_of(root) {
                        continue;
                    }
                    under_dependency = true;
                    if let Some(slot) = touched.get_mut(root_idx) {
                        *slot = true;
                    }
                }
                if under_dependency
                    && self.is_non_ignored_dependency_member(
                        raw,
                        path,
                        guard,
                        guard_id,
                        &mut presence,
                        composed_addr,
                        runtime_addr,
                        encoding,
                    )
                {
                    member_boundaries.insert(path.clone());
                }
            }
        }
        let touched_roots = roots
            .iter()
            .zip(touched)
            .filter(|&(_, was_touched)| was_touched)
            .map(|(root, _)| root.clone())
            .collect();
        let member_leaves = dependency_boundary_leaves(member_boundaries.iter());
        CachedPrefixBoundaries {
            touched_roots,
            member_boundaries,
            member_leaves,
        }
    }

    fn collect_dependency_boundaries<'guard>(
        &self,
        raw: &Value,
        anchor: &ValuesPath,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
        encoding: GuardEncoding<'_>,
    ) -> BTreeSet<ValuesPath> {
        let roots = parse_dependency_roots(encoding.absence.dependency_roots);
        self.collect_dependency_boundaries_with_roots(raw, anchor, guards, &roots, encoding)
    }

    fn collect_dependency_boundaries_with_roots<'guard>(
        &self,
        raw: &Value,
        anchor: &ValuesPath,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
        roots: &[ValuesPath],
        encoding: GuardEncoding<'_>,
    ) -> BTreeSet<ValuesPath> {
        let mut boundaries = BTreeSet::new();
        for guard in guards {
            self.collect_guard_dependency_boundaries(
                raw,
                anchor,
                guard,
                roots,
                encoding,
                &mut boundaries,
            );
        }
        boundaries
    }

    fn collect_guard_dependency_boundaries(
        &self,
        raw: &Value,
        anchor: &ValuesPath,
        guard: &ConditionalGuard,
        roots: &[ValuesPath],
        encoding: GuardEncoding<'_>,
        boundaries: &mut BTreeSet<ValuesPath>,
    ) {
        let composed_addr = std::ptr::from_ref(encoding.values_yaml_doc).addr();
        let runtime_addr = std::ptr::from_ref(encoding.absence.runtime_defaults).addr();
        let guard_id = CompoundGuardId::of(guard);
        let mut presence = None;
        for path in self.tested_guard_paths(guard).iter() {
            let mut under_dependency = false;
            for root in roots {
                if path != root && !path.is_descendant_of(root) {
                    continue;
                }
                under_dependency = true;
                // A missing dependency root can be recreated before template execution.
                if anchor != root && !anchor.is_descendant_of(root) {
                    boundaries.insert(root.clone());
                }
            }
            if under_dependency
                && self.is_non_ignored_dependency_member(
                    raw,
                    path,
                    guard,
                    guard_id,
                    &mut presence,
                    composed_addr,
                    runtime_addr,
                    encoding,
                )
            {
                boundaries.insert(path.clone());
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper sharing per-guard presence cache across prefix and flat walks"
    )]
    fn is_non_ignored_dependency_member<'guard>(
        &self,
        raw: &Value,
        path: &ValuesPath,
        guard: &'guard ConditionalGuard,
        guard_id: Option<CompoundGuardId>,
        presence: &mut Option<DependencyPresence<'guard>>,
        composed_addr: usize,
        runtime_addr: usize,
        encoding: GuardEncoding<'_>,
    ) -> bool {
        let segments = path.as_slice();
        if presence_at(raw, segments) == Presence::Value
            || presence_at(self.coalesced_defaults, segments) != Presence::Value
        {
            return false;
        }
        let ignores = if let Some(id) = guard_id {
            let group_key = (id, composed_addr, runtime_addr);
            if let Some(&cached) = self
                .dependency_guard_ignores
                .borrow()
                .get(&group_key)
                .and_then(|by_path| by_path.get(path))
            {
                cached
            } else {
                let result = presence
                    .get_or_insert_with(|| DependencyPresence::new(guard))
                    .ignores(
                        path,
                        encoding.values_yaml_doc,
                        encoding.absence.runtime_defaults,
                    );
                self.dependency_guard_ignores
                    .borrow_mut()
                    .entry(group_key)
                    .or_default()
                    .insert(path.clone(), result);
                result
            }
        } else {
            presence
                .get_or_insert_with(|| DependencyPresence::new(guard))
                .ignores(
                    path,
                    encoding.values_yaml_doc,
                    encoding.absence.runtime_defaults,
                )
        };
        !ignores
    }

    /// Adds the constraint's paths whose presence differs between `judged`
    /// and the coalesced defaults: absent or null in `judged` where the
    /// defaults supply a value, or a null in `judged` that coalescing
    /// deletes.
    fn collect_deciding_paths<'guard>(
        &self,
        judged: &Value,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
        then_value: &Value,
        anchor: &ValuesPath,
        deciding_paths: &mut BTreeSet<ValuesPath>,
    ) {
        let mut candidates = BTreeSet::new();
        for guard in guards {
            candidates.extend(self.tested_guard_paths(guard).iter().cloned());
        }
        collect_property_paths(then_value, anchor, &mut candidates);
        for path in candidates {
            let segments = path.as_slice();
            let judged_state = presence_at(judged, segments);
            let coalesced_state = presence_at(self.coalesced_defaults, segments);
            let differs = matches!(
                (judged_state, coalesced_state),
                (Presence::Missing | Presence::Null, Presence::Value)
                    | (Presence::Null, Presence::Missing)
            );
            if differs {
                deciding_paths.insert(path);
            }
        }
    }

    fn floor_prefix_facts(&self, prefix: &GuardPrefix, floor: &YamlValue) -> Rc<FloorPrefixFacts> {
        let address = prefix.as_slice().as_ptr().addr();
        let mut prefixes = self.floor_prefixes.borrow_mut();
        let facts = prefixes.entry(address).or_insert_with(|| {
            let canonical = prefix.canonical();
            let mut held = Vec::new();
            let mut table_paths = BTreeSet::new();
            for guard in canonical.iter() {
                if self.guard_holds_on_floor(guard, floor) {
                    held.push(guard.clone());
                }
                table_paths.extend(guard.value_paths().iter().filter_map(ValuesPath::parent));
                crate::condition_encoding::visit_guard_validities(guard, &mut |head| {
                    table_paths
                        .extend(head.value_paths_ref().iter().filter_map(ValuesPath::parent));
                });
            }
            let held_prefix = if held.len() == canonical.len() {
                prefix.clone()
            } else {
                GuardPrefix::new(held)
            };
            Rc::new(FloorPrefixFacts {
                prefix: prefix.clone(),
                held_prefix,
                table_paths,
                anchored_bases: RefCell::default(),
                dependency_boundaries: RefCell::default(),
            })
        });
        debug_assert!(facts.prefix.shares_storage(prefix));
        Rc::clone(facts)
    }

    fn floor_with_prefix(
        &self,
        floor: &Rc<Value>,
        anchor: &ValuesPath,
        facts: &FloorPrefixFacts,
    ) -> Rc<Value> {
        let mut anchored = facts.anchored_bases.borrow_mut();
        let mut overrides = self.floor_overrides.borrow_mut();
        if let Some(base) = anchored.get(anchor) {
            overrides.hits += 1;
            return Rc::clone(base);
        }

        let mut paths = facts.table_paths.clone();
        paths.insert(anchor.clone());
        let base = if let Some(base) = overrides.bases.get(&paths).cloned() {
            overrides.hits += 1;
            overrides.shared_path_hits += 1;
            base
        } else {
            // Every request creates its own parents and leaves existing values alone.
            // Applying the same set of requests therefore makes the same document.
            let mut created = Cow::Borrowed(floor.as_ref());
            for path in &paths {
                let segments = path.segments().collect::<Vec<_>>();
                create_override_tables(&mut created, self.coalesced_defaults, &segments);
            }
            let base = match created {
                Cow::Borrowed(_) => Rc::clone(floor),
                Cow::Owned(value) => {
                    overrides.created_bases += 1;
                    Rc::new(value)
                }
            };
            overrides.bases.insert(paths, Rc::clone(&base));
            base
        };
        anchored.insert(anchor.clone(), Rc::clone(&base));
        base
    }

    fn record_floor_override_cache(&self) {
        let overrides = self.floor_overrides.borrow();
        tracing::info_span!(
            target: "helm_schema_gen::counters",
            "lint_floor_override_cache",
            lint_enabled = self.uncoalesced_root.is_some(),
            requested_sets = overrides.bases.len(),
            created_bases = overrides.created_bases,
            cache_hits = overrides.hits,
            shared_path_hits = overrides.shared_path_hits,
            extra_full_clones = overrides.extra_full_clones,
        )
        .in_scope(|| {});
    }

    /// The guards already holding on the lint floor and the floor documents
    /// failing the constraint's lint projection (those guards, every other
    /// guard switched on): the floor itself and the floor with the tables
    /// an override creates along the constraint's paths.
    fn floor_failure(
        &self,
        anchor: &ValuesPath,
        ancestor_segments: &[String],
        guard_row: &GuardConjunction,
        then_value: &Value,
        encoding: GuardEncoding<'_>,
        constraint: &LintConstraint,
    ) -> Option<(Vec<ConditionalGuard>, Vec<Rc<Value>>)> {
        let (floor, floor_yaml) = self.lint_floor.as_ref()?;
        let parts = guard_row.canonical_parts();
        let prepared = parts.map(|(prefix, _)| self.floor_prefix_facts(prefix, floor_yaml));
        let base = prepared.as_deref().map_or_else(
            || Rc::clone(floor),
            |facts| self.floor_with_prefix(floor, anchor, facts),
        );
        let mut held_extras = Vec::new();
        let mut created = Cow::Borrowed(base.as_ref());
        if prepared.is_none() {
            let anchor_segments = anchor.segments().collect::<Vec<_>>();
            create_override_tables(&mut created, self.coalesced_defaults, &anchor_segments);
        }
        let (extras, flat_guards) = match parts {
            Some((_, extras)) => (Some(extras.iter()), None),
            None => (None, Some(guard_row.iter())),
        };
        for guard in extras
            .into_iter()
            .flatten()
            .chain(flat_guards.into_iter().flatten())
        {
            if let ConditionalGuard::Requirement(graph) = guard {
                if let Some(projected) = requirement_on_lint_floor(graph, floor_yaml) {
                    held_extras.push(projected);
                }
            } else if self.guard_holds_on_floor(guard, floor_yaml) {
                held_extras.push(guard.clone());
            }
            create_guard_override_tables(guard, self.coalesced_defaults, &mut created);
        }
        let mut member_paths = BTreeSet::new();
        collect_property_paths(then_value, anchor, &mut member_paths);
        for path in member_paths {
            let segments = path.segments().collect::<Vec<_>>();
            if let Some((_, parents)) = segments.split_last() {
                create_override_tables(&mut created, self.coalesced_defaults, parents);
            }
        }
        let held_row = if let Some(prepared) = prepared.as_ref() {
            GuardConjunction::prefixed(held_extras, prepared.held_prefix.clone(), Vec::new())
                .canonicalized()
        } else {
            held_extras.into()
        };
        let projected = LintConstraint {
            condition: LintCondition::Planned(self.planned_conjunction(
                &held_row,
                ancestor_segments,
                encoding.values_yaml_doc,
                encoding.absence,
                encoding.polarity,
            )),
            validator: OnceCell::new(),
        };
        let constraint = if projected.condition.matches(&constraint.condition) {
            constraint
        } else {
            &projected
        };
        let mut coalesced_instances = Vec::new();
        collect_anchored_instances(
            self.coalesced_defaults,
            ancestor_segments,
            &mut coalesced_instances,
        );
        let mut failing = Vec::new();
        let created_stable = matches!(created, Cow::Borrowed(_));
        let created = match created {
            Cow::Borrowed(_) => Rc::clone(&base),
            Cow::Owned(value) => {
                if prepared.is_some() {
                    self.floor_overrides.borrow_mut().extra_full_clones += 1;
                }
                Rc::new(value)
            }
        };
        for (document, stable) in std::iter::once((Rc::clone(floor), true))
            .chain((!Rc::ptr_eq(&created, floor)).then_some((created, created_stable)))
        {
            let mut instances = Vec::new();
            collect_anchored_instances(&document, ancestor_segments, &mut instances);
            if self.fails_only_lint(
                &instances,
                stable,
                &coalesced_instances,
                constraint,
                then_value,
            ) {
                failing.push(document);
            }
        }
        if failing.is_empty() {
            None
        } else {
            Some((held_row.to_vec(), failing))
        }
    }

    /// The member paths the constraint's member contracts require that the
    /// lint floor lacks while the coalesced defaults supply them, each
    /// ranged member named by its key.
    ///
    /// A member contract carries its member conditions inside `then` (JSON
    /// Schema cannot navigate from a member back to the document), where
    /// the lint projection cannot switch them on. An override can set any
    /// member key, including a member only a dependency declares, which
    /// Helm then coalesces with the dependency's member. So every presence
    /// requirement of the switched-on contract on a key the dependency
    /// supplies fails a lint document `helm template` renders.
    fn member_requirements_the_floor_lacks(
        &self,
        anchor: &ValuesPath,
        then_value: &Value,
    ) -> BTreeSet<ValuesPath> {
        let mut lacking = BTreeSet::new();
        let Some((floor, _)) = &self.lint_floor else {
            return lacking;
        };
        let mut required = BTreeSet::new();
        collect_member_requirements(then_value, anchor, false, &mut required);
        let anchor_depth = anchor.segments().count();
        for path in required {
            let segments = path.segments().collect::<Vec<_>>();
            collect_lacking_instances(
                Some(floor),
                self.coalesced_defaults,
                &segments,
                anchor_depth,
                &ValuesPath::default(),
                &mut lacking,
            );
        }
        lacking
    }

    /// Whether the validator rejects one of
    /// `lint_instances` while every one of `coalesced_instances` satisfies
    /// it; both are values at the constraint's anchor.
    fn fails_only_lint(
        &self,
        lint_instances: &[&Value],
        lint_stable: bool,
        coalesced_instances: &[&Value],
        constraint: &LintConstraint,
        then_value: &Value,
    ) -> bool {
        if lint_instances.is_empty() {
            return false;
        }
        let Some(validator) = self.prepared_validator(constraint, then_value) else {
            return false;
        };
        lint_instances
            .iter()
            .any(|instance| !self.is_valid_instance(validator, instance, lint_stable))
            && coalesced_instances
                .iter()
                .all(|instance| self.validators.is_valid_stable(validator, instance))
    }

    fn prepared_validator<'b>(
        &self,
        constraint: &'b LintConstraint,
        then_value: &Value,
    ) -> Option<&'b ConstraintValidator> {
        constraint
            .validator
            .get_or_init(|| {
                let conditions = self.conditions.borrow();
                match &constraint.condition {
                    LintCondition::Flat(condition) => self.validators.constraint_validator(
                        condition,
                        then_value,
                        &conditions.definitions,
                    ),
                    LintCondition::Planned(condition) => {
                        self.validators.planned_constraint_validator(
                            condition,
                            then_value,
                            &conditions.definitions,
                        )
                    }
                }
            })
            .as_ref()
    }

    /// The relaxed constraints, in relaxation order.
    pub(crate) fn into_relaxed(self) -> Vec<LintWithdrawal> {
        self.record_floor_override_cache();
        self.relaxed
    }
}

fn requirement_on_lint_floor(
    graph: &RequirementCondition,
    floor: &YamlValue,
) -> Option<ConditionalGuard> {
    let mut builder = RequirementConditionBuilder::default();
    let mut projected = AHashMap::<usize, usize>::new();
    for id in graph.reachable_ids() {
        let result = match graph.node(id)? {
            RequirementConditionNode::False => RequirementConditionBuilder::FALSE,
            RequirementConditionNode::True => RequirementConditionBuilder::TRUE,
            RequirementConditionNode::Guard(guard) => {
                if holds_on(guard, floor) {
                    builder.guard(guard.clone())
                } else {
                    RequirementConditionBuilder::TRUE
                }
            }
            RequirementConditionNode::And(children) => {
                let children = children
                    .iter()
                    .map(|child| projected.get(child).copied())
                    .collect::<Option<Vec<_>>>()?;
                builder.and(children)
            }
            RequirementConditionNode::Or(children) => {
                let children = children
                    .iter()
                    .map(|child| projected.get(child).copied())
                    .collect::<Option<Vec<_>>>()?;
                builder.union(children)
            }
            RequirementConditionNode::Decision(RequirementDecision {
                test,
                when_true,
                when_false,
            })
            | RequirementConditionNode::Split(RequirementDecision {
                test,
                when_true,
                when_false,
            }) => {
                let yes = *projected.get(when_true)?;
                let no = *projected.get(when_false)?;
                let positive = if holds_on(test, floor) {
                    builder.split(test.clone(), yes, RequirementConditionBuilder::FALSE)
                } else {
                    yes
                };
                let negated = ConditionalGuard::Not(Arc::new(test.clone()));
                let negative = if holds_on(&negated, floor) {
                    builder.split(test.clone(), RequirementConditionBuilder::FALSE, no)
                } else {
                    no
                };
                builder.union([positive, negative])
            }
        };
        projected.insert(id, result);
    }
    let root = *projected.get(&graph.root())?;
    Some(ConditionalGuard::Requirement(
        builder.freeze().root(root, false),
    ))
}

fn parse_dependency_roots(roots: &BTreeSet<Vec<String>>) -> Vec<ValuesPath> {
    roots
        .iter()
        .map(|root| ValuesPath::from_segments(root.iter().cloned().map(Segment::from)))
        .collect()
}

fn dependency_boundary_leaves<'a>(
    boundaries: impl Iterator<Item = &'a ValuesPath>,
) -> BTreeSet<ValuesPath> {
    // A supplied descendant requires its tables. Prune in the complete path order so a
    // sibling such as `kid-aux` between `kid` and `kid.leaf` keeps the original decision.
    let mut ordered = boundaries.peekable();
    let mut leaves = BTreeSet::new();
    while let Some(path) = ordered.next() {
        if ordered
            .peek()
            .is_none_or(|next| !next.is_descendant_of(path))
        {
            leaves.insert(path.clone());
        }
    }
    leaves
}

fn condition_on_deciding_paths<'guard>(
    ancestor_segments: &[String],
    guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
    deciding_paths: &BTreeSet<ValuesPath>,
    then_value: Value,
) -> Option<Value> {
    // A guard testing a deciding path for absence contradicts its
    // presence: conditioning would leave a constraint that never fires.
    if deciding_paths.is_empty()
        || guards.into_iter().any(|guard| match guard {
            ConditionalGuard::Absent { path } => deciding_paths.contains(path),
            ConditionalGuard::Requirement(graph) => {
                requirement_requires_a_deciding_absence(graph, deciding_paths)
            }
            _ => false,
        })
    {
        return None;
    }
    let mut presence = Vec::new();
    for path in deciding_paths {
        presence.push(input_path_present_condition(path, ancestor_segments)?);
    }
    let mut conditioned = serde_json::Map::new();
    conditioned.insert("if".to_string(), SchemaNode::all_of(presence).into_value());
    conditioned.insert("then".to_string(), then_value);
    Some(Value::Object(conditioned))
}

fn requirement_requires_a_deciding_absence(
    graph: &RequirementCondition,
    deciding_paths: &BTreeSet<ValuesPath>,
) -> bool {
    let tests_absence = |guard: &ConditionalGuard| match guard {
        ConditionalGuard::Absent { path } => deciding_paths.contains(path),
        _ => false,
    };
    let mut possible = AHashMap::<usize, bool>::new();
    for id in graph.reachable_ids() {
        let Some(node) = graph.node(id) else {
            return false;
        };
        let child = |child| possible.get(child).copied().unwrap_or(true);
        let holds_without_absence = match node {
            RequirementConditionNode::False => false,
            RequirementConditionNode::True => true,
            RequirementConditionNode::Guard(guard) => !tests_absence(guard),
            RequirementConditionNode::And(children) => children.iter().all(child),
            RequirementConditionNode::Or(children) => children.iter().any(child),
            RequirementConditionNode::Decision(RequirementDecision {
                test,
                when_true,
                when_false,
            })
            | RequirementConditionNode::Split(RequirementDecision {
                test,
                when_true,
                when_false,
            }) => (!tests_absence(test) && child(when_true)) || child(when_false),
        };
        possible.insert(id, holds_without_absence);
    }
    possible.get(&graph.root()) == Some(&false)
}

/// Whether `guard` already holds on the lint floor, so no override is
/// needed to switch it on. A guard over ranged members, or one the typed
/// evaluator cannot decide, counts as switchable.
fn holds_on(guard: &ConditionalGuard, floor: &YamlValue) -> bool {
    if guard_has_each_member(guard, &mut AHashSet::new()) {
        return false;
    }
    crate::condition_encoding::evaluate_guard_on_known_values(guard, floor) == Some(true)
}

fn guard_has_each_member(
    guard: &ConditionalGuard,
    visited: &mut AHashSet<CompoundGuardId>,
) -> bool {
    if let Some(id) = CompoundGuardId::of(guard)
        && !visited.insert(id)
    {
        return false;
    }
    match guard {
        ConditionalGuard::Truthy { path }
        | ConditionalGuard::With { path }
        | ConditionalGuard::Eq { path, value: _ }
        | ConditionalGuard::NotEq { path, value: _ }
        | ConditionalGuard::Absent { path }
        | ConditionalGuard::TypeIs {
            path,
            schema_type: _,
        }
        | ConditionalGuard::MatchesPattern { path, pattern: _ }
        | ConditionalGuard::MatchesValue { path, pattern: _ }
        | ConditionalGuard::CollectionPattern {
            path,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | ConditionalGuard::IntGt { path, bound: _ }
        | ConditionalGuard::IntLt { path, bound: _ }
        | ConditionalGuard::HasKey { path, key: _ }
        | ConditionalGuard::ContainsMemberEquals {
            path,
            member: _,
            value: _,
        }
        | ConditionalGuard::ContainsTruthyMember { path, member: _ }
        | ConditionalGuard::ContainsEquals { path, value: _ }
        | ConditionalGuard::AtMostOneMember { path }
        | ConditionalGuard::MinMembers { path, bound: _ } => {
            path.segments().any(Segment::is_each_member)
        }
        ConditionalGuard::Validity(head) => head
            .value_paths_ref()
            .iter()
            .any(|path| path.segments().any(Segment::is_each_member)),
        ConditionalGuard::Not(inner) => guard_has_each_member(inner, visited),
        ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => guards
            .iter()
            .any(|child| guard_has_each_member(child, visited)),
        ConditionalGuard::Decision(graph) => graph
            .decisions()
            .iter()
            .any(|node| guard_has_each_member(&node.test, visited)),
        ConditionalGuard::Requirement(graph) => graph
            .guards()
            .any(|child| guard_has_each_member(child, visited)),
    }
}

/// The members a `hasKey` test inside `guard` looks up.
fn collect_tested_keys(
    guard: &ConditionalGuard,
    paths: &mut BTreeSet<ValuesPath>,
    visited: &mut AHashSet<CompoundGuardId>,
) {
    if let Some(id) = CompoundGuardId::of(guard)
        && !visited.insert(id)
    {
        return;
    }
    match guard {
        ConditionalGuard::HasKey { path, key } => {
            let mut member = path.clone();
            member.push(key.as_str());
            paths.insert(member);
        }
        ConditionalGuard::Not(inner) => collect_tested_keys(inner, paths, visited),
        ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => {
            for guard in guards.iter() {
                collect_tested_keys(guard, paths, visited);
            }
        }
        ConditionalGuard::Decision(graph) => {
            for RequirementDecision {
                test,
                when_true: _,
                when_false: _,
            } in graph.decisions()
            {
                collect_tested_keys(test, paths, visited);
            }
        }
        ConditionalGuard::Requirement(graph) => {
            for guard in graph.guards() {
                collect_tested_keys(guard, paths, visited);
            }
        }
        _ => {}
    }
}

/// Creates, along `segments`, each table the coalesced defaults hold where
/// `document` has nothing: the table an override setting a member below it
/// creates. A ranged segment creates every member table the coalesced
/// defaults hold, as an override naming that member does. A null or scalar
/// the document holds stops the walk.
pub(crate) fn create_override_tables(
    document: &mut Cow<'_, Value>,
    coalesced: &Value,
    segments: &[&Segment],
) {
    if matches!(document, Cow::Borrowed(_))
        && !override_tables_missing(document, coalesced, segments)
    {
        return;
    }
    create_override_tables_in(document.to_mut(), coalesced, segments);
}

fn override_tables_missing(document: &Value, coalesced: &Value, segments: &[&Segment]) -> bool {
    let Some((head, tail)) = segments.split_first() else {
        return false;
    };
    let (Value::Object(members), Value::Object(coalesced_members)) = (document, coalesced) else {
        return false;
    };
    if let Some(key) = head.literal() {
        let Some(coalesced_member @ Value::Object(_)) = coalesced_members.get(key) else {
            return false;
        };
        return members
            .get(key)
            .is_none_or(|member| override_tables_missing(member, coalesced_member, tail));
    }
    coalesced_members.iter().any(|(key, coalesced_member)| {
        coalesced_member.is_object()
            && members
                .get(key)
                .is_none_or(|member| override_tables_missing(member, coalesced_member, tail))
    })
}

fn collect_missing_override_tables(
    document: Option<&Value>,
    coalesced: &Value,
    segments: &[&Segment],
    prefix: &ValuesPath,
    tables: &mut BTreeSet<ValuesPath>,
) {
    let Some((head, tail)) = segments.split_first() else {
        return;
    };
    if document.is_some_and(|value| !value.is_object()) {
        return;
    }
    let Some(coalesced) = coalesced.as_object() else {
        return;
    };
    for (key, value) in coalesced {
        if !value.is_object() || head.literal().is_some_and(|literal| literal != key) {
            continue;
        }
        let mut path = prefix.clone();
        path.push(key.as_str());
        let declared = document.and_then(|instance| instance.get(key));
        if declared.is_none() {
            tables.insert(path.clone());
        }
        collect_missing_override_tables(declared, value, tail, &path, tables);
    }
}

fn create_guard_override_tables(
    guard: &ConditionalGuard,
    coalesced: &Value,
    created: &mut Cow<'_, Value>,
) {
    let mut create_for_path = |path: &ValuesPath| {
        let segments = path.segments().collect::<Vec<_>>();
        if let Some((_, parents)) = segments.split_last() {
            create_override_tables(created, coalesced, parents);
        }
    };
    for path in guard.value_paths() {
        create_for_path(&path);
    }
    crate::condition_encoding::visit_guard_validities(guard, &mut |head| {
        for path in head.value_paths_ref() {
            create_for_path(path);
        }
    });
}

fn create_override_tables_in(document: &mut Value, coalesced: &Value, segments: &[&Segment]) {
    let Some((head, tail)) = segments.split_first() else {
        return;
    };
    let (Value::Object(members), Value::Object(coalesced_members)) = (document, coalesced) else {
        return;
    };
    if let Some(key) = head.literal() {
        if let Some(coalesced_member @ Value::Object(_)) = coalesced_members.get(key) {
            let member = members
                .entry(key.to_string())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            create_override_tables_in(member, coalesced_member, tail);
        }
        return;
    }
    for (key, coalesced_member) in coalesced_members {
        if coalesced_member.is_object() {
            let member = members
                .entry(key.clone())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            create_override_tables_in(member, coalesced_member, tail);
        }
    }
}

/// The member paths `schema` requires below a ranged member (`in_member`),
/// through `properties`, `additionalProperties` (the ranged member),
/// `allOf`, `anyOf`, `oneOf`, `then` and `else`: every branch, since an
/// override can switch on each member condition.
fn collect_member_requirements(
    schema: &Value,
    at: &ValuesPath,
    in_member: bool,
    paths: &mut BTreeSet<ValuesPath>,
) {
    let Value::Object(keywords) = schema else {
        return;
    };
    if in_member && let Some(Value::Array(names)) = keywords.get("required") {
        for name in names {
            if let Some(name) = name.as_str() {
                let mut path = at.clone();
                path.push(name);
                paths.insert(path);
            }
        }
    }
    if let Some(Value::Object(properties)) = keywords.get("properties") {
        for (name, property) in properties {
            let mut path = at.clone();
            path.push(name.as_str());
            collect_member_requirements(property, &path, in_member, paths);
        }
    }
    if let Some(member) = keywords.get("additionalProperties") {
        let mut path = at.clone();
        path.push_each_member();
        collect_member_requirements(member, &path, true, paths);
    }
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = keywords.get(keyword) {
            for branch in branches {
                collect_member_requirements(branch, at, in_member, paths);
            }
        }
    }
    for keyword in ["then", "else"] {
        if let Some(branch) = keywords.get(keyword) {
            collect_member_requirements(branch, at, in_member, paths);
        }
    }
}

/// Adds each instance of the path `segments` spell, below `at`, that
/// `judged` lacks (missing or null) while `coalesced` supplies a value. A
/// ranged segment below the anchor (the first `anchor_depth` segments)
/// names each member the coalesced defaults hold; one within the anchor
/// stays ranged, since the constraint quantifies over those members itself.
fn collect_lacking_instances(
    judged: Option<&Value>,
    coalesced: &Value,
    segments: &[&Segment],
    anchor_depth: usize,
    at: &ValuesPath,
    paths: &mut BTreeSet<ValuesPath>,
) {
    let Some((head, tail)) = segments.split_first() else {
        if !coalesced.is_null() && judged.is_none_or(Value::is_null) {
            paths.insert(at.clone());
        }
        return;
    };
    let Value::Object(coalesced_members) = coalesced else {
        return;
    };
    let judged_members = judged.and_then(Value::as_object);
    let judged_member = |key: &str| judged_members.and_then(|members| members.get(key));
    if let Some(key) = head.literal() {
        if let Some(coalesced_member) = coalesced_members.get(key) {
            let mut member_at = at.clone();
            member_at.push(key);
            collect_lacking_instances(
                judged_member(key),
                coalesced_member,
                tail,
                anchor_depth,
                &member_at,
                paths,
            );
        }
        return;
    }
    let within_anchor = at.segments().count() < anchor_depth;
    for (key, coalesced_member) in coalesced_members {
        let mut member_at = at.clone();
        if within_anchor {
            member_at.push_each_member();
        } else {
            member_at.push(key.as_str());
        }
        collect_lacking_instances(
            judged_member(key),
            coalesced_member,
            tail,
            anchor_depth,
            &member_at,
            paths,
        );
    }
}

/// The members `schema` requires or constrains under `at`, through
/// `required`, `properties` and `allOf`.
fn collect_property_paths(schema: &Value, at: &ValuesPath, paths: &mut BTreeSet<ValuesPath>) {
    let Value::Object(keywords) = schema else {
        return;
    };
    if let Some(Value::Array(names)) = keywords.get("required") {
        for name in names {
            if let Some(name) = name.as_str() {
                let mut path = at.clone();
                path.push(name);
                paths.insert(path);
            }
        }
    }
    if let Some(Value::Object(properties)) = keywords.get("properties") {
        for (name, property) in properties {
            let mut path = at.clone();
            path.push(name.as_str());
            paths.insert(path.clone());
            collect_property_paths(property, &path, paths);
        }
    }
    if let Some(Value::Array(branches)) = keywords.get("allOf") {
        for branch in branches {
            collect_property_paths(branch, at, paths);
        }
    }
}

/// The coalesced defaults restricted to the members `root` declares, with
/// the root's nulls kept: the lint document whose overrides leave every
/// dependency default out.
fn root_declared_part(coalesced: &Value, root: &Value) -> Value {
    let (Value::Object(coalesced_members), Value::Object(root_members)) = (coalesced, root) else {
        return coalesced.clone();
    };
    let mut declared = serde_json::Map::new();
    for (key, root_value) in root_members {
        match (root_value, coalesced_members.get(key)) {
            (Value::Null, _) => {
                declared.insert(key.clone(), Value::Null);
            }
            (_, Some(value)) => {
                declared.insert(key.clone(), root_declared_part(value, root_value));
            }
            (_, None) => {}
        }
    }
    Value::Object(declared)
}

/// Whether a document holds a value at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Missing,
    Null,
    Value,
}

/// What `value` holds at `segments`; a ranged segment asks whether any
/// member holds a value there.
fn presence_at(value: &Value, segments: &[Segment]) -> Presence {
    let Some((head, tail)) = segments.split_first() else {
        return match value {
            Value::Null => Presence::Null,
            _ => Presence::Value,
        };
    };
    let Value::Object(members) = value else {
        return Presence::Missing;
    };
    if let Some(key) = head.literal() {
        return match members.get(key) {
            Some(member) => presence_at(member, tail),
            None => Presence::Missing,
        };
    }
    let any_value = members
        .values()
        .any(|member| presence_at(member, tail) == Presence::Value);
    if any_value {
        Presence::Value
    } else {
        Presence::Missing
    }
}

/// The values a constraint anchored at `ancestor_segments` applies to: the
/// constraint lands under `properties` (and under `additionalProperties`
/// for a `*` segment), so a missing key leaves nothing to validate.
fn collect_anchored_instances<'v>(
    value: &'v Value,
    ancestor_segments: &[String],
    instances: &mut Vec<&'v Value>,
) {
    let Some((head, tail)) = ancestor_segments.split_first() else {
        instances.push(value);
        return;
    };
    let Value::Object(members) = value else {
        return;
    };
    match Segment::from_encoded_component(head).literal() {
        Some(key) => {
            if let Some(member) = members.get(key) {
                collect_anchored_instances(member, tail, instances);
            }
        }
        None => {
            for member in members.values() {
                collect_anchored_instances(member, tail, instances);
            }
        }
    }
}

/// Whether a constraint path, whose `None` segments match any member, and a literal document
/// path lie on one root-to-leaf line.
fn on_path(pattern: impl Iterator<Item = Option<String>>, path: &[String]) -> bool {
    pattern
        .zip(path)
        .all(|(segment, key)| segment.is_none_or(|segment| segment == *key))
}
