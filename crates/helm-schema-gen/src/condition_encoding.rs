use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasher, BuildHasherDefault, Hash, Hasher};
use std::sync::Arc;

use ahash::{AHashMap, AHashSet};

use helm_schema_core::{
    CanonicalGuardComponents, CollectionDomain, CollectionQuantifier, ConditionalGuard,
    GuardConjunction, GuardPrefix, GuardValue, Predicate, RequirementCondition,
    RequirementConditionNode, RequirementDecision, ValuePattern, ValuesPath,
};
use serde_json::Value;
use serde_yaml::Value as YamlValue;

use crate::schema_model::guard_value_to_json;
use crate::schema_node::{JsonSchemaType, SchemaNode};
use crate::schema_tree::SchemaDocument;
use crate::schema_tree::TypePartitionMemo;
use crate::values_yaml::yaml_value_at_values_path as yaml_value_at_path;

mod condition_plan;
mod junctions;

pub(crate) use condition_plan::{EncodedConditionPlan, EncodedConjunction, EncodedPrefix};
use condition_plan::{EncodedFragment, PositionedFragment};
pub(crate) use junctions::compact_large_condition_definitions;

/// Which way a condition fragment may err where the encoding cannot be
/// exact.
///
/// A conditional ARM (`if C then S`) applies a claim, so its ordinary reach
/// leaves WIDEN while its analysis-validity atoms still NARROW (a positive
/// claim must prove its validity even under `AllOf`, `AnyOf`, or a
/// requirement graph). A TERMINAL clause (`if C then false`) asserts that
/// rendering aborts, so every leaf and validity atom must be SUFFICIENT: a
/// widened leaf would terminate documents that render. `not` swaps the
/// direction of both ordinary leaves and validity atoms below it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ConditionPolarity {
    /// Positive conditional claim (`if C then S`): ordinary leaves widen, validity narrows.
    Widen,
    /// Negated conditional claim: ordinary leaves narrow, validity widens.
    NegatedClaim,
    /// Positive terminal clause (`if C then false`): both ordinary leaves and validity narrow.
    Narrow,
    /// Negated terminal clause: both ordinary leaves and validity widen.
    NegatedTerminal,
    /// Every decision test is exact in both polarities.
    Exact,
}

impl ConditionPolarity {
    fn flipped(self) -> Self {
        match self {
            Self::Widen => Self::NegatedClaim,
            Self::NegatedClaim => Self::Widen,
            Self::Narrow => Self::NegatedTerminal,
            Self::NegatedTerminal => Self::Narrow,
            Self::Exact => Self::Exact,
        }
    }

    /// Canonical polarity for an ordinary leaf guard (independent of validity polarity).
    fn for_leaf(self) -> Self {
        match self {
            Self::Widen => Self::Widen,
            Self::NegatedTerminal => Self::NegatedTerminal,
            Self::Narrow | Self::NegatedClaim => Self::Narrow,
            Self::Exact => Self::Exact,
        }
    }

    /// Canonical polarity for an analysis-validity node: positive claims (both top-level and
    /// nested under `AllOf`/`AnyOf`) narrow (`Narrow`) so an unstated `ok` is never dropped as
    /// valid; negated positions widen validity (`NegatedTerminal`).
    fn for_validity(self) -> Self {
        match self {
            Self::Widen | Self::Narrow => Self::Narrow,
            Self::NegatedClaim | Self::NegatedTerminal => Self::NegatedTerminal,
            Self::Exact => Self::Exact,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ContextId(u32);

impl ContextId {
    fn index(self) -> usize {
        let Self(index) = self;
        index as usize
    }
}

struct ConditionContextKey {
    values_document: usize,
    runtime_defaults: usize,
    dependency_refill: usize,
    dependency_roots: usize,
    ancestor: Vec<String>,
    polarity: ConditionPolarity,
}

#[derive(Clone, Copy)]
struct ConditionContextRef<'a> {
    values_document: usize,
    runtime_defaults: usize,
    dependency_refill: usize,
    dependency_roots: usize,
    ancestor: &'a [String],
    polarity: ConditionPolarity,
}

impl<'a> ConditionContextRef<'a> {
    fn new(
        ancestor: &'a [String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Self {
        // The projection keeps these documents immutable and alive across every encoding.
        Self {
            values_document: std::ptr::from_ref(values).addr(),
            runtime_defaults: std::ptr::from_ref(absence.runtime_defaults).addr(),
            dependency_refill: std::ptr::from_ref(absence.dependency_refill).addr(),
            dependency_roots: std::ptr::from_ref(absence.dependency_roots).addr(),
            ancestor,
            polarity,
        }
    }

    fn matches(self, key: &ConditionContextKey) -> bool {
        self.values_document == key.values_document
            && self.runtime_defaults == key.runtime_defaults
            && self.dependency_refill == key.dependency_refill
            && self.dependency_roots == key.dependency_roots
            && self.polarity == key.polarity
            && self.ancestor == key.ancestor.as_slice()
    }

    fn hash_value(self) -> u64 {
        let mut hasher = fixed_ahasher();
        self.values_document.hash(&mut hasher);
        self.runtime_defaults.hash(&mut hasher);
        self.dependency_refill.hash(&mut hasher);
        self.dependency_roots.hash(&mut hasher);
        self.ancestor.hash(&mut hasher);
        self.polarity.hash(&mut hasher);
        hasher.finish()
    }

    fn to_owned_key(self) -> ConditionContextKey {
        ConditionContextKey {
            values_document: self.values_document,
            runtime_defaults: self.runtime_defaults,
            dependency_refill: self.dependency_refill,
            dependency_roots: self.dependency_roots,
            ancestor: self.ancestor.to_vec(),
            polarity: self.polarity,
        }
    }
}

#[derive(Default)]
struct ContextInterner {
    entries: Vec<ConditionContextKey>,
    by_hash: AHashMap<u64, Vec<ContextId>>,
    last: Option<ContextId>,
}

impl ContextInterner {
    fn intern(&mut self, query: ConditionContextRef<'_>) -> ContextId {
        if let Some(last) = self.last
            && self
                .entries
                .get(last.index())
                .is_some_and(|entry| query.matches(entry))
        {
            return last;
        }
        let hash = query.hash_value();
        if let Some(bucket) = self.by_hash.get(&hash) {
            for &id in bucket {
                if self
                    .entries
                    .get(id.index())
                    .is_some_and(|entry| query.matches(entry))
                {
                    self.last = Some(id);
                    return id;
                }
            }
        }
        let id = ContextId(u32::try_from(self.entries.len()).unwrap_or(u32::MAX));
        self.entries.push(query.to_owned_key());
        self.by_hash.entry(hash).or_default().push(id);
        self.last = Some(id);
        id
    }
}

#[derive(Default)]
struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<IdentityU64Hasher>>;

fn fixed_ahasher() -> ahash::AHasher {
    ahash::RandomState::with_seeds(
        0x243f_6a88_85a3_08d3,
        0x1319_8a2e_0370_7344,
        0xa409_3822_299f_31d0,
        0x082e_fa98_ec4e_6c89,
    )
    .build_hasher()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CompoundGuardId {
    Decision(usize),
    Not(usize),
    AllOf(usize),
    AnyOf(usize),
}

impl CompoundGuardId {
    pub(crate) fn of(guard: &ConditionalGuard) -> Option<Self> {
        match guard {
            ConditionalGuard::Decision(graph) => Some(Self::Decision(Arc::as_ptr(graph).addr())),
            ConditionalGuard::Not(inner) => Some(Self::Not(Arc::as_ptr(inner).addr())),
            ConditionalGuard::AllOf(guards) => Some(Self::AllOf(Arc::as_ptr(guards).addr())),
            ConditionalGuard::AnyOf(guards) => Some(Self::AnyOf(Arc::as_ptr(guards).addr())),
            _ => None,
        }
    }
}

/// Visits every [`helm_schema_core::Validity`] node reachable inside `guard` (top-level or
/// nested beneath `Not`, `AllOf`, `AnyOf`, `Requirement`, or `Decision`), deduplicating shared
/// compound guards across DAGs. Leaf guards perform zero allocations.
pub(crate) fn visit_guard_validities<'guard>(
    guard: &'guard ConditionalGuard,
    visit: &mut impl FnMut(&'guard helm_schema_core::Validity),
) {
    fn walk<'guard>(
        guard: &'guard ConditionalGuard,
        visited: &mut AHashSet<CompoundGuardId>,
        visit: &mut impl FnMut(&'guard helm_schema_core::Validity),
    ) {
        if let Some(id) = CompoundGuardId::of(guard)
            && !visited.insert(id)
        {
            return;
        }
        match guard {
            ConditionalGuard::Validity(head) => visit(head),
            ConditionalGuard::Not(inner) => walk(inner, visited, visit),
            ConditionalGuard::AllOf(parts) | ConditionalGuard::AnyOf(parts) => {
                for part in parts.iter() {
                    walk(part, visited, visit);
                }
            }
            ConditionalGuard::Requirement(graph) => {
                for test in graph.guards() {
                    walk(test, visited, visit);
                }
            }
            ConditionalGuard::Decision(graph) => {
                for decision in graph.decisions() {
                    walk(&decision.test, visited, visit);
                }
            }
            ConditionalGuard::Truthy { .. }
            | ConditionalGuard::With { .. }
            | ConditionalGuard::Eq { .. }
            | ConditionalGuard::NotEq { .. }
            | ConditionalGuard::Absent { .. }
            | ConditionalGuard::TypeIs { .. }
            | ConditionalGuard::MatchesPattern { .. }
            | ConditionalGuard::MatchesValue { .. }
            | ConditionalGuard::CollectionPattern { .. }
            | ConditionalGuard::IntGt { .. }
            | ConditionalGuard::IntLt { .. }
            | ConditionalGuard::HasKey { .. }
            | ConditionalGuard::ContainsMemberEquals { .. }
            | ConditionalGuard::ContainsTruthyMember { .. }
            | ConditionalGuard::ContainsEquals { .. }
            | ConditionalGuard::AtMostOneMember { .. }
            | ConditionalGuard::MinMembers { .. } => {}
        }
    }

    match guard {
        ConditionalGuard::Validity(head) => visit(head),
        ConditionalGuard::Not(_)
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_)
        | ConditionalGuard::Requirement(_)
        | ConditionalGuard::Decision(_) => {
            walk(guard, &mut AHashSet::new(), visit);
        }
        ConditionalGuard::Truthy { .. }
        | ConditionalGuard::With { .. }
        | ConditionalGuard::Eq { .. }
        | ConditionalGuard::NotEq { .. }
        | ConditionalGuard::Absent { .. }
        | ConditionalGuard::TypeIs { .. }
        | ConditionalGuard::MatchesPattern { .. }
        | ConditionalGuard::MatchesValue { .. }
        | ConditionalGuard::CollectionPattern { .. }
        | ConditionalGuard::IntGt { .. }
        | ConditionalGuard::IntLt { .. }
        | ConditionalGuard::HasKey { .. }
        | ConditionalGuard::ContainsMemberEquals { .. }
        | ConditionalGuard::ContainsTruthyMember { .. }
        | ConditionalGuard::ContainsEquals { .. }
        | ConditionalGuard::AtMostOneMember { .. }
        | ConditionalGuard::MinMembers { .. } => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GuardVisitKey {
    Compound(CompoundGuardId),
    Slot(usize),
}

impl GuardVisitKey {
    fn of(guard: &ConditionalGuard) -> Self {
        CompoundGuardId::of(guard).map_or_else(
            || Self::Slot(std::ptr::from_ref(guard).addr()),
            Self::Compound,
        )
    }
}

enum CachedFragment {
    Unqueried,
    Unavailable,
    Available(Arc<EncodedFragment>),
}

struct CompoundGuardEntry {
    // Retain the immutable allocation identified by the key.
    _guard: ConditionalGuard,
    available: Option<bool>,
    fragment: CachedFragment,
}

impl CompoundGuardEntry {
    fn new(guard: &ConditionalGuard) -> Self {
        Self {
            _guard: guard.clone(),
            available: None,
            fragment: CachedFragment::Unqueried,
        }
    }
}

struct CachedPrefix<T> {
    // Keep the prefix allocation alive for as long as its pointer identity is cached.
    prefix: GuardPrefix,
    value: T,
}

struct RequirementNodes<T> {
    // Keep the arena alive for as long as its allocation identity is cached.
    #[expect(
        dead_code,
        reason = "the retained graph prevents cached arena and node identities from being recycled"
    )]
    graph: RequirementCondition,
    nodes: AHashMap<usize, T>,
}

impl<T> RequirementNodes<T> {
    fn new(graph: &RequirementCondition) -> Self {
        Self {
            graph: graph.clone(),
            nodes: AHashMap::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct RequirementEncoding<'a> {
    ancestor: &'a [String],
    values: &'a YamlValue,
    absence: AbsenceDefaults<'a>,
    polarity: ConditionPolarity,
}

struct MaterializedPrefix {
    prefix: Arc<EncodedPrefix>,
    reference: Arc<SchemaNode>,
}

#[derive(Clone)]
struct EncodedValidityBlock {
    node_key: u64,
    effective_len: usize,
    prefix: SchemaNode,
    top_block: SchemaNode,
    jump: Option<u64>,
}

#[derive(Clone)]
enum EncodedValidityNode {
    Empty,
    False,
    NonEmpty(Arc<EncodedValidityBlock>),
}

impl EncodedValidityNode {
    fn prefix_schema(&self) -> SchemaNode {
        match self {
            Self::Empty => SchemaNode::all_of(Vec::new()),
            Self::False => SchemaNode::foreign(Value::Bool(false)),
            Self::NonEmpty(block) => {
                let EncodedValidityBlock {
                    node_key: _,
                    effective_len: _,
                    prefix,
                    top_block: _,
                    jump: _,
                } = block.as_ref();
                prefix.clone()
            }
        }
    }
}

/// One projection's condition encodings and private Boolean definitions.
#[derive(Default)]
pub(crate) struct ConditionFragmentCache {
    contexts: ContextInterner,
    /// O(1)-hashable guards (flat leaf guards, pre-hashed validity chains, and fingerprinted
    /// requirement DAGs).
    fragments: Vec<AHashMap<ConditionalGuard, Option<Arc<EncodedFragment>>>>,
    /// Recursive/shared-DAG guards (`Not`, `AllOf`, `AnyOf`, `Decision`, and pattern trees)
    /// whose `Ord` short-circuits via `Arc::ptr_eq`, avoiding exponential tree hashing.
    compound_fragments: Vec<BTreeMap<ConditionalGuard, Option<Arc<EncodedFragment>>>>,
    compounds: Vec<AHashMap<(CompoundGuardId, bool), CompoundGuardEntry>>,
    prefixes: AHashMap<(ContextId, usize), CachedPrefix<Arc<EncodedPrefix>>>,
    validity_prefixes: AHashMap<usize, Arc<EncodedPrefix>>,
    prefix_availability: AHashMap<(ContextId, usize), CachedPrefix<bool>>,
    requirements: AHashMap<(usize, ContextId), RequirementNodes<Option<Arc<EncodedFragment>>>>,
    requirement_availability: AHashMap<(usize, ContextId), RequirementNodes<bool>>,
    requirement_encoding_visits: usize,
    requirement_availability_visits: usize,
    compact_prefixes: AHashMap<usize, MaterializedPrefix>,
    prefix_definitions: BTreeMap<String, Arc<SchemaNode>>,
    pub(crate) definitions: BTreeMap<String, Value>,
    type_partitions: TypePartitionMemo,
    reserved: BTreeSet<String>,
    shared: bool,
    inline_decisions: bool,
    decision_nodes: FastU64Map<Vec<String>>,
    terminal_conditions: bool,
    /// The schema of each distinct value pattern, bucketed by bottom-up structural hash.
    pattern_schemas: AHashMap<u64, Vec<(ValuePattern, Option<Value>)>>,
    pattern_schema_count: usize,
    /// Pointer fast path into `pattern_schemas` for shared `Arc<ValuePattern>` guards.
    pattern_schemas_by_ptr: AHashMap<usize, (Arc<ValuePattern>, Option<Value>)>,
    /// Pointer fast path for whether a shared `Arc<ValuePattern>` encodes without JSON allocation.
    pattern_encodable_by_ptr: AHashMap<usize, (Arc<ValuePattern>, bool)>,
    /// Cached analysis-validity nodes as a persistent binary-indexed (Fenwick) prefix DAG, by
    /// encoding context.
    validity_nodes: AHashMap<(u64, ContextId), EncodedValidityNode>,
    /// Monotonic ordinal for generated `helm-validity-*` definitions.
    validity_definition_count: usize,
    /// The reference to each analysis-validity atom's definition, by encoding context; `None`
    /// where a widening position leaves the atom out.
    validity_atoms: AHashMap<(u64, ContextId), Option<SchemaNode>>,
    /// Cached `has_unknown` verdict per immutable YAML document pointer address.
    document_unknowns: AHashMap<usize, bool>,
}

impl ConditionFragmentCache {
    fn intern_context(
        &mut self,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> ContextId {
        let id = self.contexts.intern(ConditionContextRef::new(
            ancestor, values, absence, polarity,
        ));
        if id.index() >= self.fragments.len() {
            self.fragments.resize_with(id.index() + 1, AHashMap::new);
            self.compound_fragments
                .resize_with(id.index() + 1, BTreeMap::new);
            self.compounds.resize_with(id.index() + 1, AHashMap::new);
        }
        id
    }

    pub(crate) fn record_storage(&self) {
        tracing::info_span!(
            target: "helm_schema_gen::counters", "condition_encoding_storage",
            fragments = self.fragments.iter().map(|entries| entries.len()).sum::<usize>()
                + self
                    .compound_fragments
                    .iter()
                    .map(BTreeMap::len)
                    .sum::<usize>(),
            prefixes = self.prefixes.len(),
            definitions = self.definitions.len(), compact_prefixes = self.prefix_definitions.len(),
            requirement_encoding_visits = self.requirement_encoding_visits,
            requirement_availability_visits = self.requirement_availability_visits,
            type_partition_definition_visits = self.type_partitions.definition_visits(),
        )
        .in_scope(|| {});
    }

    pub(crate) fn begin_terminal_conditions(&mut self) {
        self.terminal_conditions = true;
    }

    pub(crate) fn supports_scope_guards<'guard>(
        &self,
        guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
    ) -> bool {
        self.shared || guards.into_iter().all(guard_needs_no_private_decisions)
    }

    pub(crate) fn allows_shared_conditions(&self) -> bool {
        self.shared
    }

    fn supports_decision(&self, graph: &helm_schema_core::RequirementGuard) -> bool {
        self.shared
            || graph.decisions().is_empty()
            || (self.inline_decisions && decision_fits_inline(graph))
    }

    pub(crate) fn new() -> Self {
        Self {
            shared: true,
            ..Self::default()
        }
    }

    pub(crate) fn inline_local() -> Self {
        Self {
            inline_decisions: true,
            ..Self::default()
        }
    }

    pub(crate) fn reserve(&mut self, value: &Value) {
        if let Some(object) = value.as_object() {
            // Fragment references cannot cross a nested resource's identifier scope.
            if object.contains_key("$id") || object.contains_key("id") {
                self.shared = false;
            }
            for keyword in helm_schema_json_schema_walk::DefinitionsKeyword::ALL {
                if let Some(definitions) = object.get(keyword.as_str()).and_then(Value::as_object) {
                    self.reserved.extend(definitions.keys().cloned());
                }
            }
            for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
                if let Some(reference) = object.get(keyword).and_then(Value::as_str) {
                    if let Some(reference) =
                        helm_schema_json_schema_walk::parse_definition_reference_parts(reference)
                    {
                        // An input reference to any part of a definition reserves
                        // the whole name before the encoder allocates private junctions.
                        if !self.reserved.contains(reference.name.as_ref()) {
                            self.reserved.insert(reference.name.into_owned());
                        }
                    } else {
                        self.shared = false;
                    }
                }
            }
        }
        helm_schema_json_schema_walk::visit_subschemas(
            value,
            helm_schema_json_schema_walk::ReferenceSiblings::Visit,
            &mut |child| self.reserve(child),
        );
    }

    fn pattern_schema_arc(&mut self, pattern: &Arc<ValuePattern>) -> Option<Value> {
        let addr = Arc::as_ptr(pattern).addr();
        if let Some((cached_pattern, schema)) = self.pattern_schemas_by_ptr.get(&addr) {
            debug_assert!(Arc::ptr_eq(cached_pattern, pattern));
            return schema.clone();
        }
        let schema = self.pattern_schema(pattern);
        self.pattern_schemas_by_ptr
            .insert(addr, (Arc::clone(pattern), schema.clone()));
        schema
    }

    fn pattern_encodes_fully(&mut self, pattern: &Arc<ValuePattern>) -> bool {
        let addr = Arc::as_ptr(pattern).addr();
        if let Some((cached_pattern, encodable)) = self.pattern_encodable_by_ptr.get(&addr) {
            debug_assert!(Arc::ptr_eq(cached_pattern, pattern));
            return *encodable;
        }
        let encodable = value_pattern_encodes_fully(pattern);
        self.pattern_encodable_by_ptr
            .insert(addr, (Arc::clone(pattern), encodable));
        encodable
    }

    fn pattern_schema(&mut self, pattern: &ValuePattern) -> Option<Value> {
        let mut hashes = AHashMap::new();
        hash_value_pattern_tree(pattern, &mut hashes);
        self.pattern_schema_with_hashes(pattern, &hashes)
    }

    fn pattern_schema_with_hashes(
        &mut self,
        pattern: &ValuePattern,
        hashes: &AHashMap<usize, u64>,
    ) -> Option<Value> {
        let hash = hashes
            .get(&std::ptr::from_ref(pattern).addr())
            .copied()
            .unwrap_or_else(|| hash_value_pattern_single(pattern));
        if let Some(bucket) = self.pattern_schemas.get(&hash)
            && let Some((_, schema)) = bucket.iter().find(|(cached, _)| cached == pattern)
        {
            return schema.clone();
        }
        let schema = value_pattern_schema(pattern, |child| {
            self.pattern_schema_with_hashes(child, hashes)
        })
        .map(|body| {
            if self.shared && body.is_object() && body.get("$ref").is_none() {
                self.define_condition("helm-value-pattern-", self.pattern_schema_count, body)
                    .into_value()
            } else {
                body
            }
        });
        self.pattern_schemas
            .entry(hash)
            .or_default()
            .push((pattern.clone(), schema.clone()));
        self.pattern_schema_count += 1;
        schema
    }

    #[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn clauses(
        &mut self,
        guards: &[ConditionalGuard],
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Vec<SchemaNode> {
        guards
            .iter()
            .filter_map(|guard| self.fragment(guard, ancestor, values, absence, polarity))
            .collect()
    }

    pub(crate) fn conjunction_clauses(
        &mut self,
        guards: &[ConditionalGuard],
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Vec<SchemaNode> {
        guards
            .iter()
            .filter_map(|guard| {
                self.conjunct_fragment(guard, ancestor, values, absence, polarity)
                    .map(|fragment| fragment.schema.clone())
            })
            .collect()
    }

    // A positive claim needs proof of its validity even when its ordinary reach is widened.
    fn conjunct_fragment(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Option<Arc<EncodedFragment>> {
        let polarity = if matches!(guard, ConditionalGuard::Validity(_)) {
            ConditionPolarity::Narrow
        } else {
            polarity
        };
        self.encoded_fragment(guard, ancestor, values, absence, polarity)
    }

    /// Encodes a guard row without copying its shared prefix fragments.
    pub(crate) fn planned_conjunction(
        &mut self,
        guards: &GuardConjunction,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> EncodedConjunction {
        let Some(CanonicalGuardComponents {
            prefix,
            extras,
            tail,
        }) = guards.canonical_prefix_components().filter(|_| self.shared)
        else {
            return self.planned_flat_conjunction(guards, ancestor, values, absence, polarity);
        };
        let context = self.intern_context(ancestor, values, absence, polarity);
        let key = (context, prefix.as_slice().as_ptr().addr());
        let canonical_prefix = prefix.canonical();
        if let Some(cached) = self.prefixes.get(&key) {
            debug_assert!(cached.prefix.shares_storage(prefix));
            let encoded = Arc::clone(&cached.value);
            let mut fragments = extras
                .iter()
                .filter_map(|guard| {
                    let fragment =
                        self.conjunct_fragment(guard, ancestor, values, absence, polarity)?;
                    let position =
                        canonical_prefix.partition_point(|prefix_guard| prefix_guard < guard);
                    Some(PositionedFragment {
                        preceding_prefix: encoded.preceding_count(position),
                        fragment,
                    })
                })
                .collect::<Vec<_>>();
            let preceding_prefix = encoded.preceding_count(canonical_prefix.len());
            fragments.extend(tail.iter().filter_map(|guard| {
                self.conjunct_fragment(guard, ancestor, values, absence, polarity)
                    .map(|fragment| PositionedFragment {
                        preceding_prefix,
                        fragment,
                    })
            }));
            return EncodedConjunction::new(Some(encoded), fragments);
        }

        // A fresh prefix must allocate definitions in the complete row's original order.
        let mut prefix_guards = canonical_prefix.iter().peekable();
        let mut encoded = Vec::with_capacity(canonical_prefix.len());
        let mut fragments = Vec::with_capacity(extras.len() + tail.len());
        let mut preceding_prefix = 0;
        for guard in guards {
            let fragment = self.conjunct_fragment(guard, ancestor, values, absence, polarity);
            if prefix_guards
                .next_if(|prefix_guard| std::ptr::eq(*prefix_guard, guard))
                .is_some()
            {
                preceding_prefix += usize::from(fragment.is_some());
                encoded.push(fragment);
            } else if let Some(fragment) = fragment {
                fragments.push(PositionedFragment {
                    preceding_prefix,
                    fragment,
                });
            }
        }
        let encoded = Arc::new(EncodedPrefix::new(encoded));
        self.prefixes.insert(
            key,
            CachedPrefix {
                prefix: prefix.clone(),
                value: Arc::clone(&encoded),
            },
        );
        EncodedConjunction::new(Some(encoded), fragments)
    }

    fn planned_flat_conjunction(
        &mut self,
        guards: &GuardConjunction,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> EncodedConjunction {
        let mut prefix = None;
        let mut fragments = Vec::new();
        let validities = guards
            .iter()
            .filter_map(|guard| {
                if let ConditionalGuard::Validity(validity) = guard {
                    Some(validity)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        if let Some(merged) = helm_schema_core::Validity::conjoin(validities) {
            let guard = ConditionalGuard::Validity(merged);
            if let Some(fragment) =
                self.conjunct_fragment(&guard, ancestor, values, absence, polarity)
            {
                if self.shared {
                    if !fragment.schema.is_empty_schema() {
                        let address = Arc::as_ptr(&fragment).addr();
                        let encoded = self
                            .validity_prefixes
                            .entry(address)
                            .or_insert_with(|| Arc::new(EncodedPrefix::new(vec![Some(fragment)])));
                        prefix = Some(Arc::clone(encoded));
                    }
                } else {
                    fragments.push(PositionedFragment {
                        preceding_prefix: 0,
                        fragment,
                    });
                }
            }
        }
        for guard in guards {
            if matches!(guard, ConditionalGuard::Validity(_)) {
                continue;
            }
            let Some(fragment) = self.conjunct_fragment(guard, ancestor, values, absence, polarity)
            else {
                continue;
            };
            fragments.push(PositionedFragment {
                preceding_prefix: usize::from(prefix.is_some()),
                fragment,
            });
        }
        EncodedConjunction::new(prefix, fragments)
    }

    /// Emits a condition plan after its legacy identity has been used for grouping.
    pub(crate) fn materialize_condition(&mut self, plan: &EncodedConditionPlan) -> SchemaNode {
        plan.materialize(self)
    }

    pub(crate) fn is_type_partition(&mut self, condition: &SchemaNode) -> bool {
        self.type_partitions
            .classify(&condition.clone().into_value(), &self.definitions)
    }

    pub(crate) fn compact_condition_junctions(&mut self, document: &SchemaDocument) {
        self.clear_encoding_caches();
        junctions::compact(document, &mut self.definitions);
    }

    pub(crate) fn clear_pre_materialization_caches(&mut self) {
        self.contexts = ContextInterner::default();
        self.fragments = Vec::new();
        self.compound_fragments = Vec::new();
        self.compounds = Vec::new();
        self.prefixes = AHashMap::new();
        self.validity_prefixes = AHashMap::new();
        self.prefix_availability = AHashMap::new();
        self.requirements = AHashMap::new();
        self.requirement_availability = AHashMap::new();
        self.decision_nodes = FastU64Map::default();
        self.pattern_schemas = AHashMap::new();
        self.pattern_schema_count = 0;
        self.pattern_schemas_by_ptr = AHashMap::new();
        self.pattern_encodable_by_ptr = AHashMap::new();
        self.validity_nodes = AHashMap::new();
        self.validity_atoms = AHashMap::new();
        self.document_unknowns = AHashMap::new();
    }

    fn document_has_unknown(&mut self, doc: &YamlValue) -> bool {
        let addr = std::ptr::from_ref(doc).addr();
        *self
            .document_unknowns
            .entry(addr)
            .or_insert_with(|| crate::values_yaml::has_unknown(doc))
    }

    fn clear_encoding_caches(&mut self) {
        self.clear_pre_materialization_caches();
        self.compact_prefixes = AHashMap::new();
        self.prefix_definitions = BTreeMap::new();
    }

    pub(crate) fn take_definitions(&mut self) -> BTreeMap<String, Value> {
        self.type_partitions = TypePartitionMemo::default();
        std::mem::take(&mut self.definitions)
    }

    fn compact_prefix_reference(&mut self, prefix: &Arc<EncodedPrefix>) -> Arc<SchemaNode> {
        let address = Arc::as_ptr(prefix).addr();
        if let Some(cached) = self.compact_prefixes.get(&address) {
            debug_assert!(Arc::ptr_eq(&cached.prefix, prefix));
            return Arc::clone(&cached.reference);
        }
        let reference = if prefix.is_single() {
            Arc::new(prefix.flat_schema())
        } else {
            let body = prefix.flat_schema().into_value();
            let canonical = helm_schema_json_schema_walk::canonical_json_string(&body);
            if let Some(reference) = self.prefix_definitions.get(&canonical) {
                Arc::clone(reference)
            } else {
                let reference = Arc::new(self.define_condition(
                    "helm-condition-prefix-",
                    self.prefix_definitions.len(),
                    body,
                ));
                self.prefix_definitions
                    .insert(canonical, Arc::clone(&reference));
                reference
            }
        };
        self.compact_prefixes.insert(
            address,
            MaterializedPrefix {
                prefix: Arc::clone(prefix),
                reference: Arc::clone(&reference),
            },
        );
        reference
    }

    /// One reference to the definition of an analysis-validity node (ADR 0072 §2), built with
    /// its anchors' and atoms' definitions the first time the node is encoded in this context.
    ///
    /// Prefix conjunctions over the ancestry are encoded as a persistent binary-indexed (Fenwick)
    /// DAG: each non-empty node at 1-indexed effective length `len` builds an aligned trailing
    /// block of size `2^tz` (`tz = len.trailing_zeros()`) and conjoins it with the prefix at
    /// `len - 2^tz`. Every atom in the ancestry is visited once and maximum `$ref` depth stays
    /// `O(log N)` instead of `O(N)`, preventing recursive Draft-07 validators from overflowing
    /// their call stack on long validity chains.
    ///
    /// Narrowing positions (terminal clauses, exact decision tests) need a definition that implies
    /// the node: a condition that does not encode drops out of the `anyOf`, and an atom with
    /// neither part is `false`. A widening position needs one the node implies: an atom whose
    /// reach is inexact or whose parts do not both encode is left out.
    fn validity_fragment(
        &mut self,
        validity: &helm_schema_core::Validity,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Option<SchemaNode> {
        if !self.shared {
            return None;
        }
        let polarity = polarity.for_validity();
        let context = self.intern_context(ancestor, values, absence, polarity);
        let pending = validity
            .ancestry()
            .take_while(|node| !self.validity_nodes.contains_key(&(node.key(), context)))
            .cloned()
            .collect::<Vec<_>>();
        for node in pending.into_iter().rev() {
            let anchor_state = match node.anchor() {
                Some(anchor) => Some(self.validity_nodes.get(&(anchor.key(), context))?.clone()),
                None => None,
            };
            let (prev_len, prev_key) = match &anchor_state {
                Some(EncodedValidityNode::False) => {
                    self.validity_nodes
                        .insert((node.key(), context), EncodedValidityNode::False);
                    continue;
                }
                None | Some(EncodedValidityNode::Empty) => (0_usize, None),
                Some(EncodedValidityNode::NonEmpty(block)) => {
                    let EncodedValidityBlock {
                        node_key,
                        effective_len,
                        prefix: _,
                        top_block: _,
                        jump: _,
                    } = block.as_ref();
                    (*effective_len, Some(*node_key))
                }
            };
            let mut atom_parts = Vec::with_capacity(node.atoms().len());
            for atom in node.atoms() {
                atom_parts.extend(self.validity_atom(atom, ancestor, values, absence, polarity));
            }
            atom_parts.retain(|part| !part.is_empty_schema());
            if atom_parts.iter().any(SchemaNode::is_false_schema) {
                self.validity_nodes
                    .insert((node.key(), context), EncodedValidityNode::False);
                continue;
            }
            if atom_parts.is_empty() {
                let inherited = anchor_state.unwrap_or(EncodedValidityNode::Empty);
                self.validity_nodes.insert((node.key(), context), inherited);
                continue;
            }
            let encoded = self.encode_nonempty_validity_node(
                node.key(),
                context,
                prev_len,
                prev_key,
                atom_parts,
            )?;
            self.validity_nodes.insert((node.key(), context), encoded);
        }
        self.validity_nodes
            .get(&(validity.key(), context))
            .map(EncodedValidityNode::prefix_schema)
    }

    fn encode_nonempty_validity_node(
        &mut self,
        node_key: u64,
        context: ContextId,
        prev_len: usize,
        prev_key: Option<u64>,
        atom_parts: Vec<SchemaNode>,
    ) -> Option<EncodedValidityNode> {
        let effective_len = prev_len + 1;
        let trailing_zeros = effective_len.trailing_zeros();
        let mut left_blocks = Vec::with_capacity(trailing_zeros as usize);
        let mut cursor = prev_key;
        for _ in 0..trailing_zeros {
            let left_key = cursor?;
            let EncodedValidityNode::NonEmpty(block) =
                self.validity_nodes.get(&(left_key, context))?
            else {
                return None;
            };
            let EncodedValidityBlock {
                node_key: _,
                effective_len: _,
                prefix: _,
                top_block,
                jump,
            } = block.as_ref();
            left_blocks.push(top_block.clone());
            cursor = *jump;
        }
        left_blocks.reverse();
        let top_block = if left_blocks.is_empty() {
            if atom_parts.len() < 2 {
                SchemaNode::all_of(atom_parts)
            } else {
                self.define_validity(SchemaNode::all_of(atom_parts))
            }
        } else {
            left_blocks.extend(atom_parts);
            self.define_validity(SchemaNode::all_of(left_blocks))
        };
        let prefix = match cursor {
            None => top_block.clone(),
            Some(jump_key) => {
                let jump_prefix = self
                    .validity_nodes
                    .get(&(jump_key, context))?
                    .prefix_schema();
                self.define_validity(SchemaNode::all_of(vec![jump_prefix, top_block.clone()]))
            }
        };
        Some(EncodedValidityNode::NonEmpty(Arc::new(
            EncodedValidityBlock {
                node_key,
                effective_len,
                prefix,
                top_block,
                jump: cursor,
            },
        )))
    }

    fn define_validity(&mut self, body: SchemaNode) -> SchemaNode {
        let ordinal = self.validity_definition_count;
        self.validity_definition_count += 1;
        self.define_condition("helm-validity-", ordinal, body.into_value())
    }

    /// The reference to one validity atom's definition in this context, or `None` where a
    /// widening position leaves the atom out.
    fn validity_atom(
        &mut self,
        atom: &helm_schema_core::ValidityAtom,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Option<SchemaNode> {
        let context = self.intern_context(ancestor, values, absence, polarity);
        let key = (atom.key(), context);
        if let Some(reference) = self.validity_atoms.get(&key) {
            return reference.clone();
        }
        let always_reached = *atom.reach() == helm_schema_core::Predicate::True;
        let lowered = atom.lowered();
        let mut encode = |guard: Option<&ConditionalGuard>, polarity| {
            guard.and_then(|guard| self.fragment(guard, ancestor, values, absence, polarity))
        };
        let (reach_polarity, ok_polarity) = (polarity.flipped(), polarity);
        let not_reach = if always_reached {
            Some(SchemaNode::foreign(Value::Bool(false)))
        } else {
            encode(lowered.reach.as_ref(), reach_polarity).map(SchemaNode::not)
        };
        let ok = encode(lowered.ok.as_ref(), ok_polarity);
        let body = match polarity {
            ConditionPolarity::Widen | ConditionPolarity::Narrow | ConditionPolarity::Exact => {
                let alternatives = not_reach.into_iter().chain(ok).collect::<Vec<_>>();
                Some(if alternatives.is_empty() {
                    let _bound = tracing::debug_span!(
                        target: "helm_schema_gen::counters",
                        "validity_atom_false"
                    )
                    .entered();
                    SchemaNode::foreign(Value::Bool(false))
                } else {
                    SchemaNode::any_of(alternatives)
                })
            }
            ConditionPolarity::NegatedClaim | ConditionPolarity::NegatedTerminal => {
                match (not_reach, ok) {
                    (Some(not_reach), Some(ok)) if atom.exact_reach() && atom.exact_ok() => {
                        Some(SchemaNode::any_of(vec![not_reach, ok]))
                    }
                    _ => None,
                }
            }
        };
        let reference = body.map(|body| {
            if body.is_false_schema() || body.is_empty_schema() {
                return body;
            }
            let ordinal = self.validity_atoms.len();
            self.define_condition("helm-validity-atom-", ordinal, body.into_value())
        });
        self.validity_atoms.insert(key, reference.clone());
        reference
    }

    fn define_leaf_condition(&mut self, body: Value) -> SchemaNode {
        let hash = condition_body_hash(&body);
        self.define_leaf_condition_with_hash(body, hash)
    }

    fn define_leaf_condition_with_hash(&mut self, body: Value, body_hash: u64) -> SchemaNode {
        // Compact references use their own namespace and do not advance leaf ordinals.
        let ordinal = self
            .definitions
            .len()
            .saturating_sub(self.prefix_definitions.len());
        self.define_condition_with_hash("helm-condition-", ordinal, body, body_hash)
    }

    fn existing_decision_with_hash(&self, body: &Value, body_hash: u64) -> Option<SchemaNode> {
        let names = self.decision_nodes.get(&body_hash)?;
        let name = names
            .iter()
            .find(|name| self.definitions.get(*name) == Some(body))?;
        Some(condition_reference(name))
    }

    fn define_decision_condition(&mut self, body: Value) -> SchemaNode {
        let body_hash = condition_body_hash(&body);
        if let Some(existing) = self.existing_decision_with_hash(&body, body_hash) {
            if self.terminal_conditions {
                return existing;
            }
            // Conditional host grouping observes the root name. Its body can still be shared.
            return self.define_leaf_condition(existing.into_value());
        }
        self.define_leaf_condition_with_hash(body, body_hash)
    }

    fn define_condition(&mut self, stem: &str, ordinal: usize, body: Value) -> SchemaNode {
        let body_hash = condition_body_hash(&body);
        self.define_condition_with_hash(stem, ordinal, body, body_hash)
    }

    fn define_condition_with_hash(
        &mut self,
        stem: &str,
        mut ordinal: usize,
        body: Value,
        body_hash: u64,
    ) -> SchemaNode {
        let name = loop {
            let name = format!("{stem}{ordinal}");
            if !self.definitions.contains_key(&name) && self.reserved.insert(name.clone()) {
                break name;
            }
            ordinal += 1;
        };
        self.decision_nodes
            .entry(body_hash)
            .or_default()
            .push(name.clone());
        self.definitions.insert(name.clone(), body);
        condition_reference(&name)
    }

    pub(crate) fn conjunction_encodes_fully(
        &mut self,
        guards: &GuardConjunction,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
    ) -> bool {
        let context = self.intern_context(ancestor, values, absence, ConditionPolarity::Widen);
        let Some(CanonicalGuardComponents {
            prefix,
            extras,
            tail,
        }) = guards
            .canonical_prefix_components()
            .filter(|_| !self.shared)
        else {
            return guards.iter().all(|guard| {
                self.encodes_fully_in_context(guard, ancestor, values, absence, context)
            });
        };
        let key = (context, prefix.as_slice().as_ptr().addr());
        let available = if let Some(cached) = self.prefix_availability.get(&key) {
            debug_assert!(cached.prefix.shares_storage(prefix));
            cached.value
        } else {
            let available = prefix.canonical().iter().all(|guard| {
                self.encodes_fully_in_context(guard, ancestor, values, absence, context)
            });
            self.prefix_availability.insert(
                key,
                CachedPrefix {
                    prefix: prefix.clone(),
                    value: available,
                },
            );
            available
        };
        available
            && extras.iter().chain(tail).all(|guard| {
                self.encodes_fully_in_context(guard, ancestor, values, absence, context)
            })
    }

    pub(crate) fn encodes_fully(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
    ) -> bool {
        let context = self.intern_context(ancestor, values, absence, ConditionPolarity::Widen);
        self.encodes_fully_in_context(guard, ancestor, values, absence, context)
    }

    fn encodes_fully_in_context(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        context: ContextId,
    ) -> bool {
        let compound =
            CompoundGuardId::of(guard).map(|id| (id, self.shared || self.inline_decisions));
        if let Some(available) = compound
            .and_then(|key| self.compounds.get(context.index())?.get(&key))
            .and_then(|entry| entry.available)
        {
            return available;
        }
        let available = match guard {
            ConditionalGuard::Validity(_) => true,
            ConditionalGuard::Decision(graph) => {
                (!self.inline_decisions || decision_fits_inline(graph))
                    && graph.decisions().iter().all(|node| {
                        node.test.is_exact_requirement_atom()
                            && self.encodes_fully_in_context(
                                &node.test, ancestor, values, absence, context,
                            )
                    })
            }
            ConditionalGuard::Requirement(graph) => {
                self.requirement_encodes_fully(graph, ancestor, values, absence)
            }
            ConditionalGuard::Not(inner) => {
                self.encodes_fully_in_context(inner, ancestor, values, absence, context)
            }
            ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => {
                !guards.is_empty()
                    && guards.iter().all(|guard| {
                        self.encodes_fully_in_context(guard, ancestor, values, absence, context)
                    })
            }
            other => self.leaf_encodes_fully(other, ancestor, values, absence),
        };
        if let Some(key) = compound
            && let Some(entries) = self.compounds.get_mut(context.index())
        {
            entries
                .entry(key)
                .or_insert_with(|| CompoundGuardEntry::new(guard))
                .available = Some(available);
        }
        available
    }

    fn leaf_encodes_fully(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
    ) -> bool {
        let docs = [values, absence.runtime_defaults, absence.dependency_refill];
        let any_unknown_doc = docs.into_iter().any(|doc| self.document_has_unknown(doc));
        let path_ok = |path: &ValuesPath| {
            path_starts_with_ancestor(path, ancestor)
                && (!any_unknown_doc
                    || !docs.into_iter().any(|doc| {
                        yaml_value_at_path(doc, path).is_some_and(crate::values_yaml::has_unknown)
                    }))
        };
        match guard {
            ConditionalGuard::Truthy { path }
            | ConditionalGuard::With { path }
            | ConditionalGuard::TypeIs {
                path,
                schema_type: _,
            }
            | ConditionalGuard::HasKey { path, key: _ }
            | ConditionalGuard::IntGt { path, bound: _ }
            | ConditionalGuard::IntLt { path, bound: _ }
            | ConditionalGuard::ContainsTruthyMember { path, member: _ }
            | ConditionalGuard::AtMostOneMember { path }
            | ConditionalGuard::MinMembers { path, bound: _ } => path_ok(path),
            ConditionalGuard::Eq { path, value }
            | ConditionalGuard::NotEq { path, value }
            | ConditionalGuard::ContainsMemberEquals {
                path,
                member: _,
                value,
            }
            | ConditionalGuard::ContainsEquals { path, value } => {
                guard_value_to_json(value).is_some() && path_ok(path)
            }
            ConditionalGuard::Absent { path } => path.segments().next().is_some() && path_ok(path),
            ConditionalGuard::MatchesPattern { path, pattern } => {
                path_ok(path)
                    && helm_schema_core::re2_to_ecma_pattern(pattern)
                        .and_then(|ecma| helm_schema_core::compiled_regex(&ecma))
                        .is_some()
            }
            ConditionalGuard::MatchesValue { path, pattern } => {
                !path
                    .segments()
                    .any(helm_schema_core::Segment::is_each_member)
                    && path_ok(path)
                    && self.pattern_encodes_fully(pattern)
                    && value_pattern_on_yaml(
                        pattern,
                        yaml_value_at_path(absence.runtime_defaults, path),
                    )
                    .is_some()
            }
            ConditionalGuard::CollectionPattern {
                path,
                domain,
                quantifier,
                pattern,
            } => {
                !path
                    .segments()
                    .any(helm_schema_core::Segment::is_each_member)
                    && path_ok(path)
                    && helm_schema_core::re2_to_ecma_pattern(pattern)
                        .and_then(|ecma| helm_schema_core::compiled_regex(&ecma))
                        .and_then(|regular| {
                            collection_pattern_matches(
                                yaml_value_at_path(absence.runtime_defaults, path),
                                *domain,
                                *quantifier,
                                &regular,
                            )
                        })
                        .is_some()
            }
            ConditionalGuard::Validity(_)
            | ConditionalGuard::Decision(_)
            | ConditionalGuard::Requirement(_)
            | ConditionalGuard::Not(_)
            | ConditionalGuard::AllOf(_)
            | ConditionalGuard::AnyOf(_) => self
                .fragment(guard, ancestor, values, absence, ConditionPolarity::Widen)
                .is_some(),
        }
    }

    fn requirement_encodes_fully(
        &mut self,
        graph: &RequirementCondition,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
    ) -> bool {
        let context = self.intern_context(ancestor, values, absence, ConditionPolarity::Widen);
        let key = (graph.arena_id(), context);
        if let Some(&available) = self
            .requirement_availability
            .get(&key)
            .and_then(|cached| cached.nodes.get(&graph.root()))
        {
            return available;
        }
        let mut cached = self
            .requirement_availability
            .remove(&key)
            .unwrap_or_else(|| RequirementNodes::new(graph));
        let visits = complete_requirement_nodes(
            graph,
            &mut cached.nodes,
            |available| !available,
            |node, _| match node {
                RequirementConditionNode::Guard(guard)
                | RequirementConditionNode::Decision(RequirementDecision {
                    test: guard,
                    when_true: _,
                    when_false: _,
                })
                | RequirementConditionNode::Split(RequirementDecision {
                    test: guard,
                    when_true: _,
                    when_false: _,
                }) => self.encodes_fully(guard, ancestor, values, absence),
                RequirementConditionNode::False
                | RequirementConditionNode::True
                | RequirementConditionNode::And(_)
                | RequirementConditionNode::Or(_) => true,
            },
        );
        self.requirement_availability_visits += visits;
        let available = cached.nodes.get(&graph.root()).copied().unwrap_or(false);
        self.requirement_availability.insert(key, cached);
        available
    }

    pub(crate) fn requirements_encode_fully(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> bool {
        self.check_requirements_encoding(
            guard,
            RequirementEncoding {
                ancestor,
                values,
                absence,
                polarity,
            },
            &mut AHashSet::new(),
        )
    }

    fn check_requirements_encoding(
        &mut self,
        guard: &ConditionalGuard,
        encoding: RequirementEncoding<'_>,
        visited: &mut AHashSet<(GuardVisitKey, ConditionPolarity)>,
    ) -> bool {
        match guard {
            ConditionalGuard::Requirement(graph) => {
                self.encode_requirement(graph, encoding).is_some()
            }
            ConditionalGuard::Not(inner) => {
                !visited.insert((GuardVisitKey::of(guard), encoding.polarity))
                    || self.check_requirements_encoding(
                        inner,
                        RequirementEncoding {
                            polarity: encoding.polarity.flipped(),
                            ..encoding
                        },
                        visited,
                    )
            }
            ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => {
                !visited.insert((GuardVisitKey::of(guard), encoding.polarity))
                    || guards
                        .iter()
                        .all(|guard| self.check_requirements_encoding(guard, encoding, visited))
            }
            _ => true,
        }
    }

    fn fragment(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Option<SchemaNode> {
        self.encoded_fragment(guard, ancestor, values, absence, polarity)
            .map(|fragment| fragment.schema.clone())
    }

    fn encoded_fragment(
        &mut self,
        guard: &ConditionalGuard,
        ancestor: &[String],
        values: &YamlValue,
        absence: AbsenceDefaults<'_>,
        polarity: ConditionPolarity,
    ) -> Option<Arc<EncodedFragment>> {
        if let ConditionalGuard::Requirement(graph) = guard {
            return self.encode_requirement(
                graph,
                RequirementEncoding {
                    ancestor,
                    values,
                    absence,
                    polarity,
                },
            );
        }
        let context_polarity = match guard {
            ConditionalGuard::Validity(_) => polarity.for_validity(),
            ConditionalGuard::Not(_)
            | ConditionalGuard::AllOf(_)
            | ConditionalGuard::AnyOf(_)
            | ConditionalGuard::Decision(_)
            | ConditionalGuard::Requirement(_) => polarity,
            _ => polarity.for_leaf(),
        };
        let context = self.intern_context(ancestor, values, absence, context_polarity);
        let compound =
            CompoundGuardId::of(guard).map(|id| (id, self.shared || self.inline_decisions));
        if let Some(entry) = compound.and_then(|key| self.compounds.get(context.index())?.get(&key))
        {
            match &entry.fragment {
                CachedFragment::Unqueried => {}
                CachedFragment::Unavailable => return None,
                CachedFragment::Available(fragment) => return Some(fragment.clone()),
            }
        }
        let hashable = is_o1_hashable_fragment_guard(guard);
        let cached = if hashable {
            self.fragments
                .get(context.index())
                .and_then(|guards| guards.get(guard))
                .cloned()
        } else {
            self.compound_fragments
                .get(context.index())
                .and_then(|guards| guards.get(guard))
                .cloned()
        };
        let fragment = cached.unwrap_or_else(|| {
            let mut fragment =
                build_single_condition_fragment(guard, ancestor, values, absence, polarity, self);
            if self.shared
                && matches!(
                    guard,
                    ConditionalGuard::Not(_)
                        | ConditionalGuard::AllOf(_)
                        | ConditionalGuard::AnyOf(_)
                )
                && let Some(body) = fragment.take()
            {
                fragment = Some(self.define_decision_condition(body.into_value()));
            }
            let fragment = fragment.map(|schema| Arc::new(EncodedFragment::new(schema)));
            if hashable {
                if let Some(guards) = self.fragments.get_mut(context.index()) {
                    guards.insert(guard.clone(), fragment.clone());
                }
            } else if let Some(guards) = self.compound_fragments.get_mut(context.index()) {
                guards.insert(guard.clone(), fragment.clone());
            }
            fragment
        });
        if let Some(compound) = compound
            && let Some(entries) = self.compounds.get_mut(context.index())
        {
            entries
                .entry(compound)
                .or_insert_with(|| CompoundGuardEntry::new(guard))
                .fragment = fragment
                .clone()
                .map_or(CachedFragment::Unavailable, CachedFragment::Available);
        }
        fragment
    }

    fn encode_requirement(
        &mut self,
        graph: &RequirementCondition,
        encoding: RequirementEncoding<'_>,
    ) -> Option<Arc<EncodedFragment>> {
        if !self.shared && !requirement_needs_no_private_decisions(graph) {
            return None;
        }
        let RequirementEncoding {
            ancestor,
            values,
            absence,
            polarity,
        } = encoding;
        let context = self.intern_context(ancestor, values, absence, polarity);
        let key = (graph.arena_id(), context);
        if let Some(fragment) = self
            .requirements
            .get(&key)
            .and_then(|cached| cached.nodes.get(&graph.root()))
        {
            return fragment.clone();
        }
        let mut cached = self
            .requirements
            .remove(&key)
            .unwrap_or_else(|| RequirementNodes::new(graph));
        let visits = complete_requirement_nodes(
            graph,
            &mut cached.nodes,
            |_| false,
            |node, children| self.encode_requirement_node(node, children, encoding),
        );
        self.requirement_encoding_visits += visits;
        let root = cached.nodes.get(&graph.root()).and_then(Clone::clone);
        self.requirements.insert(key, cached);
        root
    }

    fn encode_requirement_node(
        &mut self,
        node: &RequirementConditionNode,
        children: &AHashMap<usize, Option<Arc<EncodedFragment>>>,
        encoding: RequirementEncoding<'_>,
    ) -> Option<Arc<EncodedFragment>> {
        let RequirementEncoding {
            ancestor,
            values,
            absence,
            polarity,
        } = encoding;
        let child_schema = |id| {
            children
                .get(id)?
                .as_ref()
                .map(|fragment| fragment.schema.clone())
        };
        let body = match node {
            RequirementConditionNode::False => SchemaNode::foreign(Value::Bool(false)),
            RequirementConditionNode::True => SchemaNode::foreign(Value::Bool(true)),
            RequirementConditionNode::Guard(guard) => {
                if !self.encodes_fully(guard, ancestor, values, absence) {
                    return None;
                }
                return self.encoded_fragment(guard, ancestor, values, absence, polarity);
            }
            RequirementConditionNode::And(ids) | RequirementConditionNode::Or(ids) => {
                let items = ids.iter().map(child_schema).collect::<Option<Vec<_>>>()?;
                let junction = if matches!(node, RequirementConditionNode::And(_)) {
                    SchemaNode::all_of(items)
                } else {
                    SchemaNode::any_of(items)
                };
                self.define_decision_condition(junction.into_value())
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
                if !exact_requirement_test(test) {
                    return None;
                }
                let test =
                    self.fragment(test, ancestor, values, absence, ConditionPolarity::Exact)?;
                let yes = child_schema(when_true)?.into_value();
                let no = child_schema(when_false)?.into_value();
                self.define_decision_condition(
                    serde_json::json!({ "if": test.into_value(), "then": yes, "else": no }),
                )
            }
        };
        Some(Arc::new(EncodedFragment::new(body)))
    }
}

enum RequirementVisit<'a> {
    Enter(usize),
    Finish {
        id: usize,
        node: &'a RequirementConditionNode,
    },
}

fn complete_requirement_nodes<T: Clone>(
    graph: &RequirementCondition,
    nodes: &mut AHashMap<usize, T>,
    stops: impl Fn(&T) -> bool,
    mut resolve: impl FnMut(&RequirementConditionNode, &AHashMap<usize, T>) -> T,
) -> usize {
    let mut visits = 0;
    let mut pending = vec![RequirementVisit::Enter(graph.root())];
    while let Some(visit) = pending.pop() {
        let stop = match visit {
            RequirementVisit::Enter(id) => {
                visits += 1;
                if let Some(value) = nodes.get(&id) {
                    stops(value).then(|| value.clone())
                } else {
                    let Some(node) = graph.node(id) else {
                        continue;
                    };
                    pending.push(RequirementVisit::Finish { id, node });
                    pending.extend(node.children().rev().map(RequirementVisit::Enter));
                    None
                }
            }
            RequirementVisit::Finish { id, node } => {
                let value = resolve(node, nodes);
                let stop = stops(&value).then(|| value.clone());
                nodes.insert(id, value);
                stop
            }
        };
        if let Some(stop) = stop {
            // Only active ancestors inherit a failed availability check.
            for visit in pending {
                if let RequirementVisit::Finish { id, node: _ } = visit {
                    nodes.insert(id, stop.clone());
                }
            }
            break;
        }
    }
    visits
}

fn mix_pattern_u64(state: u64, value: u64) -> u64 {
    let mixed = state.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ value;
    mixed.rotate_left(27).wrapping_mul(0xd6e8_feb8_6659_fd93)
}

fn mix_pattern_bytes(mut state: u64, bytes: &[u8]) -> u64 {
    state = mix_pattern_u64(state, bytes.len() as u64);
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for word in chunks {
        state = mix_pattern_u64(state, u64::from_le_bytes(*word));
    }
    if !remainder.is_empty() {
        let mut tail = 0_u64;
        for (shift, byte) in remainder.iter().enumerate() {
            tail |= u64::from(*byte) << (shift * 8);
        }
        state = mix_pattern_u64(state, tail);
    }
    state
}

fn hash_value_pattern_tree(pattern: &ValuePattern, hashes: &mut AHashMap<usize, u64>) -> u64 {
    let addr = std::ptr::from_ref(pattern).addr();
    if let Some(&cached) = hashes.get(&addr) {
        return cached;
    }
    let hash = match pattern {
        ValuePattern::Any => 1,
        ValuePattern::Null => 2,
        ValuePattern::Scalar => 3,
        ValuePattern::TemplateActionFree => 5,
        ValuePattern::Contained => 18,
        ValuePattern::TemplateContained => 19,
        ValuePattern::YamlFlowStable => 7,
        ValuePattern::StringMap => 8,
        ValuePattern::String { pattern } => mix_pattern_bytes(9, pattern.as_bytes()),
        ValuePattern::StringEnum(values) => {
            let mut state = mix_pattern_u64(16, values.len() as u64);
            for value in values {
                state = mix_pattern_bytes(state, value.as_bytes());
            }
            state
        }
        ValuePattern::Array { prefix, items } => {
            let mut state = mix_pattern_u64(10, prefix.len() as u64);
            for item in prefix {
                state = mix_pattern_u64(state, hash_value_pattern_tree(item, hashes));
            }
            if let Some(items) = items {
                state = mix_pattern_u64(state, 1);
                state = mix_pattern_u64(state, hash_value_pattern_tree(items, hashes));
            } else {
                state = mix_pattern_u64(state, 0);
            }
            state
        }
        ValuePattern::Object { keys, values } => {
            let state = mix_pattern_u64(11, hash_value_pattern_tree(keys, hashes));
            mix_pattern_u64(state, hash_value_pattern_tree(values, hashes))
        }
        ValuePattern::Literal(literal) => {
            use std::hash::{Hash as _, Hasher as _};
            let mut digest = std::hash::DefaultHasher::new();
            literal.hash(&mut digest);
            mix_pattern_u64(17, digest.finish())
        }
        ValuePattern::Not(inner) => mix_pattern_u64(12, hash_value_pattern_tree(inner, hashes)),
        ValuePattern::AllOf(parts) => {
            let mut state = mix_pattern_u64(13, parts.len() as u64);
            for part in parts {
                state = mix_pattern_u64(state, hash_value_pattern_tree(part, hashes));
            }
            state
        }
        ValuePattern::Contains(inner) => {
            mix_pattern_u64(14, hash_value_pattern_tree(inner, hashes))
        }
        ValuePattern::AnyOf(parts) => {
            let mut state = mix_pattern_u64(15, parts.len() as u64);
            for part in parts {
                state = mix_pattern_u64(state, hash_value_pattern_tree(part, hashes));
            }
            state
        }
    };
    hashes.insert(addr, hash);
    hash
}

fn hash_value_pattern_single(pattern: &ValuePattern) -> u64 {
    let mut hashes = AHashMap::new();
    hash_value_pattern_tree(pattern, &mut hashes)
}

const BODY_HASH_SEED: u64 = 0x2d35_8dcc_aa6c_78a5;
const BODY_HASH_S0: u64 = 0xa076_1d64_78bd_642f;
const BODY_HASH_S1: u64 = 0xe703_7ed1_a0b4_28db;
const BODY_HASH_S2: u64 = 0x8ebc_6af0_9c88_c6e3;

#[inline]
const fn body_wy_mix(a: u64, b: u64) -> u64 {
    let [
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        b6,
        b7,
        b8,
        b9,
        b10,
        b11,
        b12,
        b13,
        b14,
        b15,
    ] = (a as u128).wrapping_mul(b as u128).to_le_bytes();
    let lo = u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]);
    let hi = u64::from_le_bytes([b8, b9, b10, b11, b12, b13, b14, b15]);
    lo ^ hi
}

#[inline]
const fn body_hash_u64(state: u64, value: u64) -> u64 {
    body_wy_mix(state ^ value, BODY_HASH_S0)
}

#[inline]
fn body_hash_bytes(state: u64, bytes: &[u8]) -> u64 {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if let (Some(&head), Some(&tail)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
        if bytes.len() == 8 {
            return body_wy_mix(state ^ u64::from_le_bytes(head), BODY_HASH_S1 ^ 8);
        }
        if bytes.len() <= 16 {
            let a = u64::from_le_bytes(head);
            let b = u64::from_le_bytes(tail);
            return body_wy_mix(state ^ a, BODY_HASH_S1 ^ b ^ len);
        }
        let mut acc = state;
        let (chunks, _) = bytes.as_chunks::<8>();
        for &arr in chunks {
            acc = body_wy_mix(acc ^ u64::from_le_bytes(arr), BODY_HASH_S1);
        }
        return body_wy_mix(acc ^ u64::from_le_bytes(tail), BODY_HASH_S2 ^ len);
    }
    if let (Some(&head), Some(&tail)) = (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
        let word =
            u64::from(u32::from_le_bytes(head)) | (u64::from(u32::from_le_bytes(tail)) << 32);
        return body_wy_mix(state ^ word, BODY_HASH_S1 ^ len);
    }
    if let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) {
        let mid = bytes.get(bytes.len() >> 1).copied().unwrap_or(0);
        let word = u64::from(first) | (u64::from(mid) << 8) | (u64::from(last) << 16);
        return body_wy_mix(state ^ word, BODY_HASH_S2 ^ len);
    }
    body_wy_mix(state, BODY_HASH_S0)
}

fn condition_body_hash(body: &Value) -> u64 {
    fn hash_into(mut state: u64, value: &Value) -> u64 {
        match value {
            Value::Null => body_hash_u64(state, 0),
            Value::Bool(b) => body_hash_u64(state, 1 + u64::from(*b)),
            Value::Number(n) => {
                state = body_hash_u64(state, 10);
                if let Some(u) = n.as_u64() {
                    body_hash_u64(body_hash_u64(state, 0), u)
                } else if let Some(i) = n.as_i64() {
                    body_hash_u64(body_hash_u64(state, 1), i.cast_unsigned())
                } else if let Some(f) = n.as_f64() {
                    let bits = if f == 0.0 {
                        0.0_f64.to_bits()
                    } else {
                        f.to_bits()
                    };
                    body_hash_u64(body_hash_u64(state, 2), bits)
                } else {
                    body_hash_bytes(body_hash_u64(state, 3), n.to_string().as_bytes())
                }
            }
            Value::String(s) => body_hash_bytes(body_hash_u64(state, 3), s.as_bytes()),
            Value::Array(items) => {
                state = body_hash_u64(
                    body_hash_u64(state, 4),
                    u64::try_from(items.len()).unwrap_or(u64::MAX),
                );
                for item in items {
                    state = hash_into(state, item);
                }
                state
            }
            Value::Object(map) => {
                state = body_hash_u64(
                    body_hash_u64(state, 5),
                    u64::try_from(map.len()).unwrap_or(u64::MAX),
                );
                if helm_schema_json_schema_walk::map_is_always_sorted() {
                    for (key, val) in map {
                        state = body_hash_bytes(state, key.as_bytes());
                        state = hash_into(state, val);
                    }
                } else {
                    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    for key in keys {
                        state = body_hash_bytes(state, key.as_bytes());
                        if let Some(val) = map.get(key) {
                            state = hash_into(state, val);
                        }
                    }
                }
                state
            }
        }
    }

    hash_into(BODY_HASH_SEED, body)
}

fn exact_requirement_test(guard: &ConditionalGuard) -> bool {
    match guard {
        ConditionalGuard::Decision(graph) => {
            graph.projection_is_exact()
                && graph.root() > 1
                && graph
                    .decisions()
                    .iter()
                    .all(|node| node.test.is_exact_requirement_atom())
        }
        _ => guard.is_exact_requirement_atom(),
    }
}

fn condition_reference(name: &str) -> SchemaNode {
    SchemaNode::foreign(serde_json::json!({
        "$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(name),
    }))
}

const MAX_INLINE_DECISION_NODES: usize = 128;

fn decision_fits_inline(graph: &helm_schema_core::RequirementGuard) -> bool {
    let mut sizes = Vec::with_capacity(graph.decisions().len() + 2);
    sizes.push(1_usize);
    sizes.push(1_usize);
    for node in graph.decisions() {
        let Some(&yes) = sizes.get(node.when_true) else {
            return false;
        };
        let Some(&no) = sizes.get(node.when_false) else {
            return false;
        };
        sizes.push(1_usize.saturating_add(yes).saturating_add(no));
    }
    sizes
        .get(graph.root())
        .is_some_and(|&size| size <= MAX_INLINE_DECISION_NODES)
}

fn inline_decision_node(test: SchemaNode, yes: SchemaNode, no: SchemaNode) -> SchemaNode {
    match (yes.into_value(), no.into_value()) {
        (Value::Bool(true), Value::Bool(false)) => test,
        (Value::Bool(false), Value::Bool(true)) => SchemaNode::not(test),
        (yes, Value::Bool(false)) => SchemaNode::all_of(vec![test, SchemaNode::foreign(yes)]),
        (Value::Bool(true), no) => SchemaNode::any_of(vec![test, SchemaNode::foreign(no)]),
        (Value::Bool(false), no) => {
            SchemaNode::all_of(vec![SchemaNode::not(test), SchemaNode::foreign(no)])
        }
        (yes, Value::Bool(true)) => {
            SchemaNode::any_of(vec![SchemaNode::not(test), SchemaNode::foreign(yes)])
        }
        (yes, no) => SchemaNode::foreign(serde_json::json!({
            "if": test.into_value(),
            "then": yes,
            "else": no,
        })),
    }
}

fn guard_needs_no_private_decisions(guard: &ConditionalGuard) -> bool {
    guard_needs_no_private_decisions_memo(guard, &mut None)
}

fn guard_needs_no_private_decisions_memo(
    guard: &ConditionalGuard,
    visited: &mut Option<AHashSet<CompoundGuardId>>,
) -> bool {
    if let Some(id) = CompoundGuardId::of(guard)
        && !visited.get_or_insert_with(AHashSet::new).insert(id)
    {
        return true;
    }
    match guard {
        ConditionalGuard::Validity(_) => false,
        ConditionalGuard::Decision(graph) => graph.decisions().is_empty(),
        ConditionalGuard::Requirement(graph) => {
            requirement_needs_no_private_decisions_memo(graph, visited)
        }
        ConditionalGuard::Not(inner) => guard_needs_no_private_decisions_memo(inner, visited),
        ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => guards
            .iter()
            .all(|child| guard_needs_no_private_decisions_memo(child, visited)),
        ConditionalGuard::Truthy { path: _ }
        | ConditionalGuard::With { path: _ }
        | ConditionalGuard::Eq { path: _, value: _ }
        | ConditionalGuard::NotEq { path: _, value: _ }
        | ConditionalGuard::Absent { path: _ }
        | ConditionalGuard::TypeIs {
            path: _,
            schema_type: _,
        }
        | ConditionalGuard::MatchesPattern {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::MatchesValue {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | ConditionalGuard::IntGt { path: _, bound: _ }
        | ConditionalGuard::IntLt { path: _, bound: _ }
        | ConditionalGuard::HasKey { path: _, key: _ }
        | ConditionalGuard::ContainsMemberEquals {
            path: _,
            member: _,
            value: _,
        }
        | ConditionalGuard::ContainsTruthyMember { path: _, member: _ }
        | ConditionalGuard::ContainsEquals { path: _, value: _ }
        | ConditionalGuard::AtMostOneMember { path: _ }
        | ConditionalGuard::MinMembers { path: _, bound: _ } => true,
    }
}

fn requirement_needs_no_private_decisions(graph: &RequirementCondition) -> bool {
    requirement_needs_no_private_decisions_memo(graph, &mut None)
}

fn requirement_needs_no_private_decisions_memo(
    graph: &RequirementCondition,
    visited: &mut Option<AHashSet<CompoundGuardId>>,
) -> bool {
    match graph.node(graph.root()) {
        Some(RequirementConditionNode::False | RequirementConditionNode::True) => true,
        Some(RequirementConditionNode::Guard(guard)) => {
            guard_needs_no_private_decisions_memo(guard, visited)
        }
        Some(
            RequirementConditionNode::And(_)
            | RequirementConditionNode::Or(_)
            | RequirementConditionNode::Decision(_)
            | RequirementConditionNode::Split(_),
        )
        | None => false,
    }
}

/// What a values document reads where it supplies nothing itself.
#[derive(Clone, Copy)]
pub(crate) struct AbsenceDefaults<'a> {
    /// The values a RENDER-TIME merge inside the templates supplies at
    /// paths the coalesced document omits, and nothing else. The schema
    /// validates the coalesced document, in which every declared default
    /// has already been applied, so a key missing from it was null-deleted
    /// and reads nil no matter which chart declared it — the subchart's own
    /// default does not resurrect it (helm v4.2.3). A key covered here is
    /// the one exception: `mustMergeOverwrite`-style merges run after
    /// coalescing, so they refill what the document dropped.
    pub runtime_defaults: &'a YamlValue,
    /// The dependency charts' own composed defaults: what helm hands a
    /// DELETED dependency values root (`coalesceDeps` recreates the table
    /// and coalesces the subchart's values into it, while the parent's
    /// defaults for that root went with the deletion).
    pub dependency_refill: &'a YamlValue,
    /// The values roots those dependency charts own.
    pub dependency_roots: &'a BTreeSet<Vec<String>>,
}

#[expect(
    clippy::too_many_lines,
    reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
)]
fn build_single_condition_fragment(
    guard: &ConditionalGuard,
    ancestor_segments: &[String],
    values_yaml_doc: &YamlValue,
    absence: AbsenceDefaults<'_>,
    polarity: ConditionPolarity,
    cache: &mut ConditionFragmentCache,
) -> Option<SchemaNode> {
    let docs = [
        values_yaml_doc,
        absence.runtime_defaults,
        absence.dependency_refill,
    ];
    if docs.into_iter().any(|doc| cache.document_has_unknown(doc))
        && guard.value_paths().iter().any(|path| {
            docs.into_iter().any(|doc| {
                yaml_value_at_path(doc, path).is_some_and(crate::values_yaml::has_unknown)
            })
        })
    {
        return None;
    }
    let runtime_defaults_doc = absence.runtime_defaults;
    let dependency_roots = absence.dependency_roots;
    match guard {
        ConditionalGuard::Validity(validity) => cache.validity_fragment(
            validity,
            ancestor_segments,
            values_yaml_doc,
            absence,
            polarity,
        ),
        ConditionalGuard::Truthy { path } | ConditionalGuard::With { path } => {
            // Positive conditional claims (`Widen`) retain mapping-default widening
            // against `values_yaml_doc`. In negated terminal clauses (`NegatedTerminal`,
            // e.g. `if not .Values.global then fail`), schemas validate the coalesced
            // values document (ADR 0054), where a coalesced `{}` is falsy and aborts
            // Helm; only post-validation refills (`runtime_defaults` or raw-lint
            // `dependency_refill`) coalesce `{}` back into a truthy non-empty mapping.
            let default_is_nonempty_mapping = match polarity {
                ConditionPolarity::Widen => matches!(
                    yaml_value_at_path(values_yaml_doc, path),
                    Some(YamlValue::Mapping(mapping)) if !mapping.is_empty()
                ),
                ConditionPolarity::NegatedTerminal => {
                    [absence.runtime_defaults, absence.dependency_refill]
                        .into_iter()
                        .any(|doc| {
                            matches!(
                                yaml_value_at_path(doc, path),
                                Some(YamlValue::Mapping(mapping)) if !mapping.is_empty()
                            )
                        })
                }
                ConditionPolarity::NegatedClaim
                | ConditionPolarity::Narrow
                | ConditionPolarity::Exact => false,
            };
            let truthy = if default_is_nonempty_mapping {
                SchemaNode::any_of(vec![SchemaNode::object(), helm_truthy_condition_schema()])
            } else {
                helm_truthy_condition_schema()
            };
            // A missing key was null-deleted and reads as nil — Helm-falsy
            // — unless a render-time merge refills it.
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                truthy,
                yaml_value_at_path(runtime_defaults_doc, path).is_some_and(yaml_value_is_truthy),
            )
        }
        ConditionalGuard::Eq { path, value } => build_default_aware_leaf_condition_fragment(
            path,
            ancestor_segments,
            guard_value_enum_schema(value)?,
            match yaml_value_at_path(runtime_defaults_doc, path) {
                Some(default) => guard_value_matches_optional_yaml(value, Some(default)),
                None => matches!(value, GuardValue::Null),
            },
        ),
        // A missing key reads as nil, which differs from every non-null
        // literal (cilium's kvstoreMode membership rejects a document whose
        // null-deletion left the mode nil); a refilled one reads its merge.
        ConditionalGuard::NotEq { path, value } => build_default_aware_leaf_condition_fragment(
            path,
            ancestor_segments,
            guard_value_enum_schema(value).map(SchemaNode::not)?,
            match yaml_value_at_path(runtime_defaults_doc, path) {
                Some(default) => !guard_value_matches_optional_yaml(value, Some(default)),
                None => !matches!(value, GuardValue::Null),
            },
        ),
        // The member key is an OPAQUE property name (it may contain dots),
        // so it becomes a literal `required` entry below the segmented
        // collection path. A missing collection reads as nil, which holds
        // no keys; a refilled one holds exactly the merged default's keys.
        ConditionalGuard::HasKey { path, key } => build_default_aware_leaf_condition_fragment(
            path,
            ancestor_segments,
            SchemaNode::foreign(serde_json::json!({
                "type": "object",
                "required": [key],
            })),
            matches!(
                yaml_value_at_path(runtime_defaults_doc, path),
                Some(YamlValue::Mapping(mapping))
                    if mapping.contains_key(YamlValue::String(key.clone()))
            ),
        ),
        // The guard is a sound SUBSET of its Sprig coercion by definition:
        // the explicit test admits raw integers, plus the string spellings
        // the coercion provably parses into the claimed region (jenkins'
        // `"5"` replicas abort like `5`; a mixed-sign region also collects
        // every unparsable spelling through the complement lane). A
        // missing key reads as nil and coerces to 0, so it satisfies the
        // region exactly when 0 does; a refilled one coerces its merge.
        ConditionalGuard::IntGt { path, bound } => build_default_aware_leaf_condition_fragment(
            path,
            ancestor_segments,
            int_bound_leaf_schema(
                "exclusiveMinimum",
                *bound,
                int_region_string_preimage(true, *bound),
            ),
            int_region_holds(yaml_value_at_path(runtime_defaults_doc, path), true, *bound)
                == Some(true),
        ),
        ConditionalGuard::IntLt { path, bound } => build_default_aware_leaf_condition_fragment(
            path,
            ancestor_segments,
            int_bound_leaf_schema(
                "exclusiveMaximum",
                *bound,
                int_region_string_preimage(false, *bound),
            ),
            int_region_holds(
                yaml_value_at_path(runtime_defaults_doc, path),
                false,
                *bound,
            ) == Some(true),
        ),
        ConditionalGuard::Absent { path } => {
            let segments = path
                .segments()
                .map(helm_schema_core::Segment::encode_component)
                .collect::<Vec<_>>();
            let relative_segments = strip_ancestor_prefix(&segments, ancestor_segments)?;
            if relative_segments.is_empty() {
                // Root shape belongs to authoring policy; a root has no enclosing property.
                // A nested current node is present, so only its nil spelling satisfies absence.
                return (!segments.is_empty()).then(|| SchemaNode::enum_values(vec![Value::Null]));
            }
            // Helm validates the COALESCED values — the same document the
            // templates render from — so a missing key means the render
            // reads nil, whichever chart declared a default for it:
            // coalescing already filled every declared default, and the
            // only way such a key goes missing is the user's explicit
            // `null` deleting it. That deletion also survives the SUBCHART
            // stage, because helm coalesces the subchart's own values into
            // the parent's table with the deletion already recorded there
            // (helm v4.2.3 `coalesceValues`; verified by rendering a
            // parent/subchart pair with `--set kid.grp=null` under every
            // declaration split). Only a render-time merge inside the
            // templates refills such a key, and those are `runtime_defaults`.
            // The explicit-null arm covers the surviving-null spelling, for
            // keys no chart declares a default for. `Absent` deliberately
            // counts null as absent — the nil-safe selector lanes
            // (`(.Values.x).leaf`) render at null exactly like at a missing
            // key. Strict key-presence (Sprig `hasKey`/`dig` observability,
            // where a present nil is PRESENT) is the separate `HasKey`
            // guard.
            // That deletion sticks below a dependency root too, but only
            // while the root SURVIVES: deleting the root hands the whole
            // subtree back to the subchart's defaults. The arms therefore
            // build inside the root's own schema, under its presence and
            // table type — a fragment already anchored below the root needs
            // neither, since the enclosing `properties` chain stops at a
            // null root before reaching it.
            let root_relative = enclosing_dependency_root(dependency_roots, &segments)
                .and_then(|root| strip_ancestor_prefix(root, ancestor_segments));
            let arm_segments =
                relative_segments.get(root_relative.as_ref().map_or(0, Vec::len)..)?;
            let explicit_null = build_required_condition_fragment(
                arm_segments,
                SchemaNode::enum_values(vec![Value::Null]),
            )?;
            let runtime_default_fills = matches!(yaml_value_at_path(runtime_defaults_doc, path), Some(value) if !matches!(value, YamlValue::Null));
            let deleted = if runtime_default_fills {
                explicit_null
            } else {
                let missing = SchemaNode::not(build_required_condition_fragment(
                    arm_segments,
                    SchemaNode::empty(),
                )?);
                SchemaNode::any_of(vec![missing, explicit_null])
            };
            let Some(root_relative) = root_relative else {
                return Some(deleted);
            };
            let live_root = SchemaNode::all_of(vec![SchemaNode::type_named("object"), deleted]);
            if root_relative.is_empty() {
                // The clause anchors AT the root, so the fragment states the
                // root's own table state and the refilled states stay out of
                // its reach.
                return Some(live_root);
            }
            let under_live_root = build_required_condition_fragment(&root_relative, live_root)?;
            let refill_fills = matches!(yaml_value_at_path(absence.dependency_refill, path), Some(value) if !matches!(value, YamlValue::Null));
            if refill_fills {
                return Some(under_live_root);
            }
            // A parent-only key the subchart never declares stays gone
            // through the refill too, so the deleted root reads nil as
            // well (kube-prometheus-stack's `grafana.operator.*`, which
            // the grafana chart knows nothing about).
            let root_gone = dependency_root_gone_condition(&root_relative)?;
            Some(SchemaNode::any_of(vec![under_live_root, root_gone]))
        }
        ConditionalGuard::TypeIs { path, schema_type } => {
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::type_named(schema_type),
                match yaml_value_at_path(runtime_defaults_doc, path) {
                    Some(default) => matches_yaml_schema_type(default, schema_type),
                    None => schema_type == "null",
                },
            )
        }
        ConditionalGuard::MatchesPattern { path, pattern } => {
            let ecma_pattern = helm_schema_core::re2_to_ecma_pattern(pattern)?;
            let regex = helm_schema_core::compiled_regex(&ecma_pattern)?;
            let absent_matches = yaml_value_at_path(runtime_defaults_doc, path)
                .and_then(YamlValue::as_str)
                .is_some_and(|value| regex.is_match(value));
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(serde_json::json!({
                    "pattern": ecma_pattern,
                    "type": "string",
                })),
                absent_matches,
            )
        }
        ConditionalGuard::MatchesValue { path, pattern } => {
            if path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
            {
                return None;
            }
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(cache.pattern_schema_arc(pattern)?),
                value_pattern_on_yaml(pattern, yaml_value_at_path(runtime_defaults_doc, path))?,
            )
        }
        ConditionalGuard::CollectionPattern {
            path,
            domain,
            quantifier,
            pattern,
        } => {
            if path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
            {
                return None;
            }
            let pattern = helm_schema_core::re2_to_ecma_pattern(pattern)?;
            let regular = helm_schema_core::compiled_regex(&pattern)?;
            let member = serde_json::json!({ "type": "string", "pattern": pattern });
            let leaf = match (domain, quantifier) {
                (CollectionDomain::ObjectValues, CollectionQuantifier::All) => {
                    serde_json::json!({ "type": "object", "additionalProperties": member })
                }
                (CollectionDomain::ObjectValues, CollectionQuantifier::Any) => {
                    serde_json::json!({ "type": "object", "not": { "additionalProperties": { "not": member } } })
                }
                (CollectionDomain::ObjectKeys, CollectionQuantifier::All) => {
                    serde_json::json!({ "type": "object", "propertyNames": member })
                }
                (CollectionDomain::ObjectKeys, CollectionQuantifier::Any) => {
                    serde_json::json!({ "type": "object", "not": { "propertyNames": { "not": member } } })
                }
            };
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(leaf),
                collection_pattern_matches(
                    yaml_value_at_path(runtime_defaults_doc, path),
                    *domain,
                    *quantifier,
                    &regular,
                )?,
            )
        }
        // The existential over iterated items: `contains` covers the array
        // lane; the object lane quantifies member values through the
        // double negation (∃ member P = ¬∀ member ¬P).
        ConditionalGuard::ContainsMemberEquals {
            path,
            member,
            value,
        } => {
            let item = SchemaNode::foreign(serde_json::json!({
                "type": "object",
                "properties": { member: guard_value_enum_schema(value)?.into_value() },
                "required": [member],
            }))
            .into_value();
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(serde_json::json!({
                    "anyOf": [
                        { "type": "array", "contains": item },
                        { "type": "object", "not": { "additionalProperties": { "not": item } } },
                    ]
                })),
                declared_collection_contains_member_equals(
                    yaml_value_at_path(runtime_defaults_doc, path),
                    member,
                    value,
                ),
            )
        }
        ConditionalGuard::ContainsTruthyMember { path, member } => {
            let item = SchemaNode::foreign(serde_json::json!({
                "type": "object",
                "properties": { member: helm_truthy_condition_schema().into_value() },
                "required": [member],
            }))
            .into_value();
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(serde_json::json!({
                    "anyOf": [
                        { "type": "array", "contains": item },
                        { "type": "object", "not": { "additionalProperties": { "not": item } } },
                    ]
                })),
                declared_collection_contains_truthy_member(
                    yaml_value_at_path(runtime_defaults_doc, path),
                    member,
                ),
            )
        }
        // Sprig `has` over a values list: false on nil, abort on
        // non-lists, so the guard holds exactly for arrays carrying the
        // literal. A missing key reads as nil (never a member); a refilled
        // one reads its merged list.
        ConditionalGuard::ContainsEquals { path, value } => {
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(serde_json::json!({
                    "type": "array",
                    "contains": guard_value_enum_schema(value)?.into_value(),
                })),
                declared_list_contains_value(yaml_value_at_path(runtime_defaults_doc, path), value),
            )
        }
        // A non-collection value never iterates, so the "at most one
        // member" bound constrains only maps and lists; both size keywords
        // are no-ops on other instance types.
        ConditionalGuard::AtMostOneMember { path } => build_default_aware_leaf_condition_fragment(
            path,
            ancestor_segments,
            SchemaNode::foreign(serde_json::json!({
                "maxProperties": 1,
                "maxItems": 1,
            })),
            match yaml_value_at_path(runtime_defaults_doc, path) {
                Some(YamlValue::Mapping(mapping)) => mapping.len() <= 1,
                Some(YamlValue::Sequence(items)) => items.len() <= 1,
                _ => true,
            },
        ),
        // Exact: `keys X` aborts rendering for non-maps, so the body runs
        // only for mappings with enough members.
        ConditionalGuard::MinMembers { path, bound } => {
            build_default_aware_leaf_condition_fragment(
                path,
                ancestor_segments,
                SchemaNode::foreign(serde_json::json!({
                    "type": "object",
                    "minProperties": bound.max(&0),
                })),
                matches!(
                    yaml_value_at_path(runtime_defaults_doc, path),
                    Some(YamlValue::Mapping(mapping))
                        if *bound <= 0
                            || usize::try_from(*bound).is_ok_and(|bound| mapping.len() >= bound)
                ),
            )
        }
        ConditionalGuard::Not(inner) => {
            let negated = SchemaNode::not(cache.fragment(
                inner,
                ancestor_segments,
                values_yaml_doc,
                absence,
                polarity.flipped(),
            )?);
            // A negated MEMBER-quantified guard admits a second exact arm:
            // beside "not every member satisfies it" (which is vacuously
            // FALSE on an empty or absent collection), "every member
            // violates it" holds vacuously TRUE there. Both arms fire only
            // on states where some iteration escapes the guard, so the
            // disjunction stays inside the if-position discipline — an arm
            // firing on fewer states than the real per-member condition is
            // safe — while covering airflow's default empty
            // `workers.celery.sets`, whose per-set merge leaves every
            // deeper layer unshadowed.
            if ancestor_segments.is_empty()
                && let Some(quantified) = negated_member_guard_fragment(inner)
            {
                return Some(SchemaNode::any_of(vec![negated, quantified]));
            }
            Some(negated)
        }
        ConditionalGuard::Decision(graph) => {
            if !cache.supports_decision(graph) {
                return None;
            }
            let mut nodes = vec![
                SchemaNode::foreign(Value::Bool(false)),
                SchemaNode::foreign(Value::Bool(true)),
            ];
            for helm_schema_core::RequirementDecision {
                test,
                when_true,
                when_false,
            } in graph.decisions()
            {
                if !test.is_exact_requirement_atom() {
                    return None;
                }
                let test = cache.fragment(
                    test,
                    ancestor_segments,
                    values_yaml_doc,
                    absence,
                    ConditionPolarity::Exact,
                )?;
                let yes = nodes.get(*when_true)?.clone();
                let no = nodes.get(*when_false)?.clone();
                let reference = if cache.shared {
                    let body = serde_json::json!({
                        "if": test.into_value(),
                        "then": yes.into_value(),
                        "else": no.into_value(),
                    });
                    if nodes.len() == graph.root() {
                        cache.define_decision_condition(body)
                    } else {
                        let body_hash = condition_body_hash(&body);
                        cache
                            .existing_decision_with_hash(&body, body_hash)
                            .unwrap_or_else(|| {
                                cache.define_leaf_condition_with_hash(body, body_hash)
                            })
                    }
                } else {
                    inline_decision_node(test, yes, no)
                };
                nodes.push(reference);
            }
            nodes.get(graph.root()).cloned()
        }
        ConditionalGuard::Requirement(graph) => cache
            .encode_requirement(
                graph,
                RequirementEncoding {
                    ancestor: ancestor_segments,
                    values: values_yaml_doc,
                    absence,
                    polarity,
                },
            )
            .map(|fragment| fragment.schema.clone()),
        ConditionalGuard::AllOf(guards) => {
            if guards.is_empty() && polarity == ConditionPolarity::Exact {
                return Some(SchemaNode::foreign(Value::Bool(true)));
            }
            let validities = guards
                .iter()
                .filter_map(|guard| {
                    if let ConditionalGuard::Validity(validity) = guard {
                        Some(validity)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            let (expected_len, clauses) = if validities.len() >= 2 {
                let mut merged = Vec::with_capacity(guards.len() - validities.len() + 1);
                if let Some(validity) = helm_schema_core::Validity::conjoin(validities) {
                    merged.push(ConditionalGuard::Validity(validity));
                }
                merged.extend(
                    guards
                        .iter()
                        .filter(|guard| !matches!(guard, ConditionalGuard::Validity(_)))
                        .cloned(),
                );
                let clauses = cache.clauses(
                    &merged,
                    ancestor_segments,
                    values_yaml_doc,
                    absence,
                    polarity,
                );
                (merged.len(), clauses)
            } else {
                let clauses = cache.clauses(
                    guards,
                    ancestor_segments,
                    values_yaml_doc,
                    absence,
                    polarity,
                );
                (guards.len(), clauses)
            };
            (!clauses.is_empty()
                && (polarity != ConditionPolarity::Exact || clauses.len() == expected_len))
                .then(|| SchemaNode::all_of(clauses))
        }
        ConditionalGuard::AnyOf(guards) => {
            if guards.is_empty() && polarity == ConditionPolarity::Exact {
                return Some(SchemaNode::foreign(Value::Bool(false)));
            }
            let clauses = cache.clauses(
                guards,
                ancestor_segments,
                values_yaml_doc,
                absence,
                polarity,
            );
            (!clauses.is_empty()
                && (polarity != ConditionPolarity::Exact || clauses.len() == guards.len()))
            .then(|| SchemaNode::any_of(clauses))
        }
    }
}

/// Whether a guard (and every nested guard) produces a condition fragment.
/// Condition encoding filters unencodable guards, which is
/// safe for `if/then` arms (a narrower `if` applies the arm less often) but
/// unsound for terminal `then: false` clauses, where a dropped conjunct
/// widens the rejected set. Mirrors `build_single_condition_fragment`.
#[tracing::instrument(skip_all, level = "debug")]
pub(crate) fn guard_encodes_fully(
    guard: &ConditionalGuard,
    ancestor_segments: &[String],
    values_yaml_doc: &YamlValue,
    absence: AbsenceDefaults<'_>,
) -> bool {
    ConditionFragmentCache::default().encodes_fully(
        guard,
        ancestor_segments,
        values_yaml_doc,
        absence,
    )
}

/// The document says a dependency values root is gone: absent, null, or a
/// non-table `coalesceDeps` refuses outright. Helm recreates the root in
/// each of those states and coalesces the subchart's own values into it.
pub(crate) fn dependency_root_gone_condition(root_segments: &[String]) -> Option<SchemaNode> {
    build_required_condition_fragment(root_segments, SchemaNode::type_named("object"))
        .map(SchemaNode::not)
}

/// The dependency values root whose DELETION this terminal clause proves
/// fatal. Everything under a deleted root reads the refill — the subchart's
/// own values, with the parent's defaults for that root gone — so a clause
/// whose guards ALL hold there terminates the render whatever the rest of
/// the document says. That is a document-level fact, and a clause anchored
/// under `properties.<root>` (its guards share an ancestor inside the root)
/// can never state it: no document missing the root enters that subschema.
///
/// A guard reaching outside the root abstains, since its truth is the
/// document's rather than the refill's. So does a re-rooted `global`
/// spelling — helm injects the PARENT's globals into the recreated table —
/// and a wildcard path, which names no single value to read.
pub(crate) fn deleted_dependency_root_terminates<'a, 'guard>(
    guards: impl Clone + IntoIterator<Item = &'guard ConditionalGuard>,
    absence: AbsenceDefaults<'a>,
) -> Option<&'a [String]> {
    let paths = guards
        .clone()
        .into_iter()
        .flat_map(ConditionalGuard::value_paths)
        .map(|path| {
            path.segments()
                .map(helm_schema_core::Segment::encode_component)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    if paths.is_empty()
        || paths.iter().any(|path| {
            path.iter()
                .any(|segment| segment == "*" || segment == "global")
        })
    {
        return None;
    }
    let root = absence
        .dependency_roots
        .iter()
        .filter(|root| paths.iter().all(|path| path.starts_with(root)))
        .max_by_key(|root| root.len())?;
    (evaluate_guard_set_on_values(guards, absence.dependency_refill) == Some(true))
        .then_some(root.as_slice())
}

/// The deepest dependency values root STRICTLY enclosing `segments`, whose
/// presence every absence claim below it hangs on. Nested subcharts own
/// nested roots (`clickhouse.zookeeper`), and each refills independently,
/// so the innermost one carries the claim — its own required chain already
/// keeps the outer roots present.
fn enclosing_dependency_root<'a>(
    dependency_roots: &'a BTreeSet<Vec<String>>,
    segments: &[String],
) -> Option<&'a [String]> {
    dependency_roots
        .iter()
        .filter(|root| root.len() < segments.len() && segments.starts_with(root))
        .max_by_key(|root| root.len())
        .map(Vec::as_slice)
}

fn guard_value_enum_schema(value: &GuardValue) -> Option<SchemaNode> {
    guard_value_to_json(value).map(|value| SchemaNode::enum_values(vec![value]))
}

/// String spellings provably landing in (or out of) an int-cast region.
pub(crate) enum IntStringPreimage {
    /// Spellings certainly COERCING INTO the region (single-sign regions:
    /// the value must parse, so only clean bounded spellings qualify).
    Within(String),
    /// Spellings certainly coercing into the region are everything OUTSIDE
    /// this overapproximated escape language (mixed-sign regions contain
    /// 0, where every unparsable or overflowing spelling lands).
    Excluding(String),
}

/// The typed-integer bound leaf, widened with the string preimage when one
/// is representable.
fn int_bound_leaf_schema(
    keyword: &str,
    bound: i64,
    preimage: Option<IntStringPreimage>,
) -> SchemaNode {
    let integer = serde_json::json!({ "type": "integer", (keyword): bound });
    match preimage {
        Some(IntStringPreimage::Within(pattern)) => SchemaNode::foreign(serde_json::json!({
            "anyOf": [integer, { "type": "string", "pattern": pattern }]
        })),
        Some(IntStringPreimage::Excluding(pattern)) => SchemaNode::foreign(serde_json::json!({
            "anyOf": [integer, { "type": "string", "not": { "pattern": pattern } }]
        })),
        None => SchemaNode::foreign(integer),
    }
}

/// The string preimage of the `IntGt`/`IntLt` regions under Sprig's
/// `int`/`int64` coercion (`strconv.ParseInt` base 0 after trimming a
/// zero decimal tail; every parse failure and overflow coerces to 0).
///
/// Single-sign regions (0 outside the region) claim only spellings that
/// certainly PARSE into the region — clean decimal and radix forms with
/// enough significant digits. Mixed-sign regions (a positive `IntLt`
/// bound, a negative `IntGt` bound) contain 0, so every spelling except
/// a successful parse beyond the bound lands inside: they claim the
/// COMPLEMENT of an overapproximated escape language instead.
pub(crate) fn int_region_string_preimage(greater: bool, bound: i64) -> Option<IntStringPreimage> {
    match (greater, bound) {
        (true, 0..) => decimal_strings_above(bound).map(IntStringPreimage::Within),
        (false, ..=0) => decimal_strings_below(bound).map(IntStringPreimage::Within),
        _ => {
            let negative = greater;
            let sign = if negative { "-" } else { "\\+?" };
            let escape = parse_magnitude_reaching(bound.unsigned_abs(), negative);
            Some(IntStringPreimage::Excluding(format!(
                "^{sign}({escape}){CAST_ZERO_DECIMAL_TAIL}$"
            )))
        }
    }
}

// cast scans dots and zeros backwards; a successful parse can strip zeros followed by dots.
const CAST_ZERO_DECIMAL_TAIL: &str = r"(\.0+\.*)?";

const MIN_INT_BINARY_OCTAL: [&str; 2] = ["0[bB]0*10{63}", "0[oO]?0*10{21}"];

/// Overapproximation of every spelling whose successful parse reaches a
/// magnitude of at least `bound` (`bound ≥ 1`): the EXACT clean-spelling
/// windows strictly above `bound − 1` per radix family, plus a bounded
/// residue for the spellings the windows deliberately abstain on —
/// underscored forms (Go permits `2_55`) and the one boundary length per
/// family where a maximal-length spelling may or may not overflow int64.
/// A longer spelling stays outside the escape unless it spells the exact signed minimum.
fn parse_magnitude_reaching(bound: u64, negative: bool) -> String {
    let mut alternates = magnitude_windows_above(bound.saturating_sub(1));
    // Underscored spellings parse to at most their digit reading, but the
    // windows cannot see through the insertions, so any underscored form
    // carrying a nonzero digit stays a possible escape.
    for (prefix, digit, nonzero) in [
        ("", "[0-9_]", "[1-9]"),
        ("0[xX]", "[0-9a-fA-F_]", "[1-9a-fA-F]"),
        ("0[bB]", "[01_]", "1"),
        ("0[oO]?", "[0-7_]", "[1-7]"),
    ] {
        alternates.push(format!("{prefix}{digit}*{nonzero}{digit}*_{digit}*"));
        alternates.push(format!("{prefix}{digit}*_{digit}*{nonzero}{digit}*"));
    }
    // Boundary lengths: one significant digit past each family's certain
    // cap, where the parse may still land within int64 (a 19-digit decimal
    // reaches 9.2e18 or overflows, depending on the digits).
    alternates.push("[1-9][0-9]{18}".to_string());
    alternates.push("0[xX]0*[1-9a-fA-F][0-9a-fA-F]{15}".to_string());
    alternates.push("0[bB]0*1[01]{62}".to_string());
    alternates.push("0[oO]?0*[1-7][0-7]{20}".to_string());
    if negative {
        alternates.extend(MIN_INT_BINARY_OCTAL.map(str::to_owned));
    }
    alternates.join("|")
}

/// Exact unsigned windows strictly above `bound` across every radix
/// family Go's base-0 parse accepts: clean decimal (no leading zero) plus
/// zero-pad-tolerant hex, binary, and octal (explicit `0o` and legacy
/// leading-zero) forms. Every claimed spelling certainly parses within
/// int64, so the windows are usable in claim position.
fn magnitude_windows_above(bound: u64) -> Vec<String> {
    let mut alternates = Vec::new();
    alternates.extend(radix_windows_above(bound, "", 10, 18, false));
    alternates.extend(radix_windows_above(bound, "0[xX]", 16, 15, true));
    alternates.extend(radix_windows_above(bound, "0[bB]", 2, 62, true));
    alternates.extend(radix_windows_above(bound, "0[oO]?", 8, 20, true));
    alternates
}

/// Per-position digit windows matching exactly the `prefix`-family
/// spellings whose value is strictly above `bound`, capped at `max_digits`
/// significant digits so every match parses without int64 overflow. The
/// zero-pad lane admits `0x0ff`-style padding, which Go reads without a
/// value change; decimal must stay unpadded (a leading zero flips the
/// base to octal).
fn radix_windows_above(
    bound: u64,
    prefix: &str,
    radix: u64,
    max_digits: usize,
    zero_padded: bool,
) -> Vec<String> {
    let pad = if zero_padded { "0*" } else { "" };
    let digits = radix_digits(bound, radix);
    let mut alternates = Vec::new();
    // Longer spellings: a nonzero lead with more significant digits than
    // the bound is strictly above it.
    if digits.len() < max_digits {
        let lead = radix_digit_range(1, radix).unwrap_or_default();
        let any = radix_digit_range(0, radix).unwrap_or_default();
        let low = digits.len();
        let high = max_digits - 1;
        let tail = if low == high {
            format!("{any}{{{low}}}")
        } else {
            format!("{any}{{{low},{high}}}")
        };
        alternates.push(format!("{prefix}{pad}{lead}{tail}"));
    }
    // Same-length windows: literal bound digits up to position `i`, one
    // digit strictly above the bound's, then any digits.
    if digits.len() <= max_digits {
        for index in 0..digits.len() {
            let Some(digit) = digits.get(index) else {
                continue;
            };
            let Some(class) = radix_digit_range(*digit + 1, radix) else {
                continue;
            };
            let Some(prefix_digits) = digits.get(..index) else {
                continue;
            };
            let lead: String = prefix_digits
                .iter()
                .map(|&digit| radix_digit(digit))
                .collect();
            let any = radix_digit_range(0, radix).unwrap_or_default();
            let suffix = match digits.len() - index - 1 {
                0 => String::new(),
                1 => any,
                count => format!("{any}{{{count}}}"),
            };
            alternates.push(format!("{prefix}{pad}{lead}{class}{suffix}"));
        }
    }
    alternates
}

/// The radix digits of `value`, most significant first (`[0]` for zero).
fn radix_digits(value: u64, radix: u64) -> Vec<u64> {
    let mut digits = Vec::new();
    let mut rest = value;
    loop {
        digits.push(rest % radix);
        rest /= radix;
        if rest == 0 {
            break;
        }
    }
    digits.reverse();
    digits
}

/// One literal radix digit as pattern text; hex letters match both cases.
fn radix_digit(value: u64) -> String {
    if let 0..=9 = value {
        value.to_string()
    } else {
        let letter = char::from(b'a' + u8::try_from(value - 10).unwrap_or(0));
        format!("[{letter}{}]", letter.to_ascii_uppercase())
    }
}

/// The digit class `[low ..= radix-1]` as pattern text, or `None` when the
/// range is empty; hex letter digits match both cases.
fn radix_digit_range(low: u64, radix: u64) -> Option<String> {
    let high = radix - 1;
    if low > high {
        return None;
    }
    if radix <= 10 {
        return Some(match (low, high) {
            (low, high) if low == high => low.to_string(),
            (low, high) => format!("[{low}-{high}]"),
        });
    }
    let decimal_part = match low {
        0..=8 => format!("{low}-9"),
        9 => "9".to_string(),
        _ => String::new(),
    };
    let letter_low = char::from(b'a' + u8::try_from(low.max(10) - 10).unwrap_or(0));
    let letter_part = if letter_low == 'f' {
        "fF".to_string()
    } else {
        format!("{letter_low}-f{}-F", letter_low.to_ascii_uppercase())
    };
    Some(format!("[{decimal_part}{letter_part}]"))
}

// Sprig's `int`/`int64` coercion parses strings through `strconv.ParseInt`
// with base detection, so a leading zero flips the base to octal and a
// non-decimal spelling coerces to 0. The single-sign preimage patterns
// below therefore claim clean spellings only — optional sign, no
// underscores — whose parsed value provably lands in the claimed region;
// ambiguous spellings abstain. Mixed-sign regions ride the complement
// lane in `int_region_string_preimage` instead.

/// String spellings certainly parsing strictly above `bound`; only
/// non-negative bounds have a single-sign region.
pub(crate) fn decimal_strings_above(bound: i64) -> Option<String> {
    let bound = u64::try_from(bound).ok()?;
    let alternates = magnitude_windows_above(bound);
    if alternates.is_empty() {
        return None;
    }
    Some(format!(
        "^\\+?({}){CAST_ZERO_DECIMAL_TAIL}$",
        alternates.join("|")
    ))
}

/// String spellings certainly parsing strictly below `bound`; only
/// non-positive bounds have a single-sign region.
pub(crate) fn decimal_strings_below(bound: i64) -> Option<String> {
    if bound > 0 || bound == i64::MIN {
        return None;
    }
    let mut alternates = magnitude_windows_above(bound.unsigned_abs());
    alternates.extend(["9223372036854775808", "0[xX]0*80{15}"].map(str::to_owned));
    alternates.extend(MIN_INT_BINARY_OCTAL.map(str::to_owned));
    Some(format!(
        "^-({}){CAST_ZERO_DECIMAL_TAIL}$",
        alternates.join("|")
    ))
}

/// A leaf condition over the COALESCED values document helm validates.
/// `absent_holds` states whether the guard is satisfied when the key is
/// MISSING there: coalescing already filled every declared default, so a
/// missing key always reads as nil at render (helm null-deletion is the
/// only way a declared key goes missing), and each guard decides what nil
/// means for it — Helm-falsy for truthiness, 0 for the int-cast regions,
/// equal only to the null literal for equalities.
fn build_default_aware_leaf_condition_fragment(
    value_path: &ValuesPath,
    ancestor_segments: &[String],
    leaf_schema: SchemaNode,
    absent_holds: bool,
) -> Option<SchemaNode> {
    let segments = value_path
        .segments()
        .map(helm_schema_core::Segment::encode_component)
        .collect::<Vec<_>>();
    let relative_segments = strip_ancestor_prefix(&segments, ancestor_segments)?;
    if relative_segments.is_empty() {
        return Some(leaf_schema);
    }
    let explicit = build_required_condition_fragment(&relative_segments, leaf_schema)?;
    if !absent_holds {
        return Some(explicit);
    }
    let absent = build_required_condition_fragment(&relative_segments, SchemaNode::empty())
        .map(SchemaNode::not)?;
    Some(SchemaNode::any_of(vec![absent, explicit]))
}

const HELM_TRUTHY_REFERENCE: &str = "#/definitions/t";

const _: () = {
    assert!(matches!(HELM_TRUTHY_DEFINITION_NAME.as_bytes(), b"t"));
    assert!(matches!(
        helm_schema_json_schema_walk::GENERATED_DEFINITIONS
            .as_str()
            .as_bytes(),
        b"definitions"
    ));
};

pub(crate) fn value_references_helm_truthy(value: &Value) -> bool {
    let Value::Object(object) = value else {
        return false;
    };
    if object.len() == 1
        && let Some((key, child)) = object.iter().next()
        && key == "$ref"
    {
        return child.as_str() == Some(HELM_TRUTHY_REFERENCE);
    }
    for (key, child) in object {
        match key.as_str() {
            "$ref" => {
                if child.as_str() == Some(HELM_TRUTHY_REFERENCE) {
                    return true;
                }
            }
            "properties" => {
                if let Value::Object(properties) = child
                    && properties.values().any(value_references_helm_truthy)
                {
                    return true;
                }
            }
            "additionalProperties" | "items" | "not" | "if" | "then" | "else" => {
                if value_references_helm_truthy(child) {
                    return true;
                }
            }
            "allOf" | "anyOf" | "oneOf" => {
                if let Value::Array(items) = child
                    && items.iter().any(value_references_helm_truthy)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn path_starts_with_ancestor(path: &ValuesPath, ancestor: &[String]) -> bool {
    let mut segments = path.segments();
    for expected in ancestor {
        let Some(segment) = segments.next() else {
            return false;
        };
        if segment.encode_component() != *expected {
            return false;
        }
    }
    true
}

fn value_pattern_encodes_fully(pattern: &ValuePattern) -> bool {
    match pattern {
        ValuePattern::Any
        | ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::TemplateContained
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringMap
        | ValuePattern::StringEnum(_)
        | ValuePattern::Literal(_) => true,
        ValuePattern::String { pattern } => {
            helm_schema_core::re2_to_ecma_pattern(pattern).is_some()
        }
        ValuePattern::Array { prefix, items } => {
            prefix.iter().all(value_pattern_encodes_fully)
                && items.as_deref().is_none_or(value_pattern_encodes_fully)
        }
        ValuePattern::Object { keys, values } => {
            value_pattern_encodes_fully(keys) && value_pattern_encodes_fully(values)
        }
        ValuePattern::Not(inner) | ValuePattern::Contains(inner) => {
            value_pattern_encodes_fully(inner)
        }
        ValuePattern::AllOf(patterns) | ValuePattern::AnyOf(patterns) => {
            patterns.iter().all(value_pattern_encodes_fully)
        }
    }
}

/// Helm truthiness as one shared definition: every truthy/with condition
/// references it, which keeps the emitted `if` blocks small on charts with
/// many guarded renders.
pub(crate) const HELM_TRUTHY_DEFINITION_NAME: &str = "t";

pub(crate) fn helm_truthy_condition_schema() -> SchemaNode {
    SchemaNode::reference(
        helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(HELM_TRUTHY_DEFINITION_NAME),
    )
}

pub(crate) fn helm_truthy_definition_schema() -> Value {
    SchemaNode::any_of(vec![
        SchemaNode::const_value(Value::Bool(true)),
        SchemaNode::typed(JsonSchemaType::Number).typed_keyword(
            "not",
            SchemaNode::const_value(Value::Number(0.into())).into_value(),
        ),
        SchemaNode::typed(JsonSchemaType::String)
            .typed_keyword("minLength", Value::Number(1.into())),
        SchemaNode::array().min_items(1),
        SchemaNode::object().min_properties(1),
    ])
    .into_value()
}

/// The "every member VIOLATES the guard" fragment of a member-quantified
/// leaf guard (`Truthy`/`With`/`HasKey` at a `parent.*.suffix` path):
/// the chain above the star carries no presence requirement — an absent
/// or empty collection satisfies the universal vacuously — while each
/// member's suffix keeps the positive fragment's requirements under the
/// negation, so a member that satisfies the guard falsifies the whole
/// fragment. `None` for guards outside the supported leaves or without a
/// member wildcard.
fn negated_member_guard_fragment(guard: &ConditionalGuard) -> Option<SchemaNode> {
    let (path, leaf) = match guard {
        ConditionalGuard::Truthy { path } | ConditionalGuard::With { path } => {
            (path, helm_truthy_condition_schema())
        }
        ConditionalGuard::HasKey { path, key } => (path, SchemaNode::object().require(key.clone())),
        _ => return None,
    };
    let segments = path
        .segments()
        .map(helm_schema_core::Segment::encode_component)
        .collect::<Vec<_>>();
    let star = segments.iter().position(|segment| segment == "*")?;
    let suffix = segments.get(star + 1..)?;
    let member_positive = if suffix.is_empty() {
        leaf
    } else {
        build_required_condition_fragment(suffix, leaf)?
    };
    let member = SchemaNode::not(member_positive).into_value();
    let mut fragment = SchemaNode::foreign(serde_json::json!({
        "additionalProperties": member,
        "items": member,
    }));
    for segment in segments.get(..star)?.iter().rev() {
        fragment = SchemaNode::object().property(segment.clone(), fragment);
    }
    Some(fragment)
}

fn build_required_condition_fragment(
    path_segments: &[String],
    leaf_schema: SchemaNode,
) -> Option<SchemaNode> {
    let (head, tail) = path_segments.split_first()?;
    let child = if tail.is_empty() {
        leaf_schema
    } else {
        build_required_condition_fragment(tail, leaf_schema)?
    };
    // A member wildcard quantifies over EVERY iterated member: the
    // document-level if-side cannot address "the current member" of a
    // per-member dispatch, and an arm firing on fewer states than the real
    // condition is safe here (under a sibling `AtMostOneMember` bound the
    // universal test is exact — the signoz singleton env lane).
    if head == "*" {
        let child = child.into_value();
        return Some(SchemaNode::foreign(serde_json::json!({
            "additionalProperties": child,
            "items": child,
        })));
    }
    Some(
        SchemaNode::object()
            .require(head.clone())
            .property(head.clone(), child),
    )
}

/// The raw input path is missing or null before any chart-authored values
/// reconstruction supplies a fallback.
pub(crate) fn input_path_absent_condition(value_path: &ValuesPath) -> Option<SchemaNode> {
    input_path_present_condition(value_path, &[]).map(SchemaNode::not)
}

/// `value_path`, relative to `ancestor_segments`, holds a non-null value.
pub(crate) fn input_path_present_condition(
    value_path: &ValuesPath,
    ancestor_segments: &[String],
) -> Option<SchemaNode> {
    let segments = value_path
        .segments()
        .map(helm_schema_core::Segment::encode_component)
        .collect::<Vec<_>>();
    let relative_segments = strip_ancestor_prefix(&segments, ancestor_segments)?;
    build_required_condition_fragment(
        &relative_segments,
        SchemaNode::not(SchemaNode::enum_values(vec![Value::Null])),
    )
}

/// Reusable per-document evaluation cache for shared compound guards and validity nodes.
///
/// Retains `Arc`-backed clones of cached compound guards and validity nodes so pointer keys stay
/// live and unique across repeated queries on the same immutable values document.
#[derive(Default)]
pub(crate) struct GuardValueEvalCache {
    evaluated_compound: AHashMap<CompoundGuardId, (ConditionalGuard, Option<bool>)>,
    checked_unknown_compound: AHashMap<CompoundGuardId, (ConditionalGuard, bool)>,
    evaluated_validities: AHashMap<u64, Vec<(helm_schema_core::Validity, Option<bool>)>>,
    evaluated_atoms: AHashMap<u64, Vec<(helm_schema_core::ValidityAtom, Option<bool>)>>,
}

/// Checks a guard conjunction on a values document, abstaining on unknown conditions.
#[tracing::instrument(skip_all, level = "debug")]
pub fn evaluate_guard_set_on_values<'guard>(
    guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
    values_yaml_doc: &YamlValue,
) -> Option<bool> {
    let mut cache = GuardValueEvalCache::default();
    evaluate_guard_set_on_values_with_cache(guards, values_yaml_doc, &mut cache)
}

/// Checks a guard conjunction on an immutable values document, reusing cached compound-guard and
/// validity evaluations across overlays.
#[tracing::instrument(skip_all, level = "debug")]
pub(crate) fn evaluate_guard_set_on_values_with_cache<'guard>(
    guards: impl IntoIterator<Item = &'guard ConditionalGuard>,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
) -> Option<bool> {
    let mut all = true;
    for guard in guards {
        let holds = evaluate_guard_on_values_cached(guard, values_yaml_doc, cache, true)?;
        all &= holds;
    }
    Some(all)
}

/// Evaluates one guard against a document already guaranteed free of unknown YAML tags.
pub(crate) fn evaluate_guard_on_known_values(
    guard: &ConditionalGuard,
    values_yaml_doc: &YamlValue,
) -> Option<bool> {
    let mut cache = GuardValueEvalCache::default();
    evaluate_known_guard_on_values(guard, values_yaml_doc, &mut cache, false)
}

pub(crate) fn encode_value_pattern_schema(pattern: &ValuePattern) -> Option<Value> {
    value_pattern_schema(pattern, encode_value_pattern_schema)
}

fn value_pattern_schema(
    pattern: &ValuePattern,
    mut child_schema: impl FnMut(&ValuePattern) -> Option<Value>,
) -> Option<Value> {
    Some(match pattern {
        ValuePattern::Any => Value::Bool(true),
        ValuePattern::Null => serde_json::json!({"type": "null"}),
        ValuePattern::Scalar => serde_json::json!({"type": ["null", "boolean", "number"]}),
        ValuePattern::TemplateActionFree => {
            serde_json::json!({"$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(crate::resolve_policy::scalar_preimage::NO_TEMPLATE_ACTIONS_DEFINITION_NAME)})
        }
        ValuePattern::Contained => serde_json::json!({
            "$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(
                crate::resolve_policy::scalar_preimage::CONTAINED_DEFINITION_NAME,
            )
        }),
        ValuePattern::TemplateContained => serde_json::json!({
            "$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(
                crate::resolve_policy::scalar_preimage::TEMPLATE_CONTAINED_DEFINITION_NAME,
            )
        }),
        ValuePattern::YamlFlowStable => {
            serde_json::json!({"$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(crate::resolve_policy::scalar_preimage::YAML_FLOW_STABLE_DEFINITION_NAME)})
        }
        ValuePattern::StringMap => crate::path_resolver::serialized_string_map_schema(),
        ValuePattern::String { pattern } if pattern.is_empty() => {
            serde_json::json!({"type": "string"})
        }
        ValuePattern::String { pattern } => {
            serde_json::json!({"type": "string", "pattern": helm_schema_core::re2_to_ecma_pattern(pattern)?})
        }
        ValuePattern::StringEnum(values) if values.is_empty() => Value::Bool(false),
        ValuePattern::StringEnum(values) => serde_json::json!({
            "enum": values.iter().cloned().map(Value::String).collect::<Vec<_>>()
        }),
        ValuePattern::Array { prefix, items } => {
            let prefix = prefix
                .iter()
                .map(&mut child_schema)
                .collect::<Option<Vec<_>>>()?;
            let items = match items.as_deref() {
                Some(items) => Some(child_schema(items)?),
                None => None,
            };
            if prefix.is_empty() {
                match items {
                    Some(items) => serde_json::json!({"type": "array", "items": items}),
                    None => serde_json::json!({"type": "array", "maxItems": 0}),
                }
            } else {
                serde_json::json!({"type": "array", "minItems": prefix.len(), "items": prefix, "additionalItems": items.unwrap_or(Value::Bool(false))})
            }
        }
        ValuePattern::Object { keys, values } => serde_json::json!({
            "type": "object", "propertyNames": child_schema(keys)?,
            "additionalProperties": child_schema(values)?,
        }),
        ValuePattern::Literal(literal) => {
            serde_json::json!({"const": serde_json::to_value(literal).ok()?})
        }
        ValuePattern::Not(pattern) => serde_json::json!({"not": child_schema(pattern)?}),
        ValuePattern::AllOf(patterns) if patterns.is_empty() => Value::Bool(true),
        ValuePattern::AllOf(patterns) => {
            serde_json::json!({"allOf": patterns.iter().map(&mut child_schema).collect::<Option<Vec<_>>>()?})
        }
        // An array containing any item is a nonempty array; `minItems` says so
        // with a keyword every Draft-07 consumer evaluates.
        ValuePattern::Contains(pattern) => match child_schema(pattern)? {
            Value::Bool(true) => serde_json::json!({"type": "array", "minItems": 1}),
            item => serde_json::json!({"type": "array", "contains": item}),
        },
        ValuePattern::AnyOf(patterns) if patterns.is_empty() => Value::Bool(false),
        ValuePattern::AnyOf(patterns) => {
            serde_json::json!({"anyOf": patterns.iter().map(&mut child_schema).collect::<Option<Vec<_>>>()?})
        }
    })
}

fn value_pattern_on_yaml(pattern: &ValuePattern, value: Option<&YamlValue>) -> Option<bool> {
    match value {
        Some(value) => pattern.matches(&serde_json::to_value(value).ok()?),
        None => Some(false),
    }
}

fn collection_pattern_matches(
    value: Option<&YamlValue>,
    domain: CollectionDomain,
    quantifier: CollectionQuantifier,
    pattern: &regex::Regex,
) -> Option<bool> {
    let matches = |member: &YamlValue| member.as_str().is_some_and(|text| pattern.is_match(text));
    Some(match (domain, value) {
        (CollectionDomain::ObjectValues, Some(YamlValue::Mapping(mapping))) => {
            quantify_members(quantifier, mapping.values().map(matches))
        }
        (CollectionDomain::ObjectKeys, Some(YamlValue::Mapping(mapping))) => {
            if mapping.keys().any(|key| !key.is_string()) {
                return None;
            }
            quantify_members(quantifier, mapping.keys().map(matches))
        }
        (CollectionDomain::ObjectValues | CollectionDomain::ObjectKeys, _) => false,
    })
}

fn quantify_members(
    quantifier: CollectionQuantifier,
    mut matches: impl Iterator<Item = bool>,
) -> bool {
    match quantifier {
        CollectionQuantifier::All => matches.all(std::convert::identity),
        CollectionQuantifier::Any => matches.any(std::convert::identity),
    }
}

fn evaluate_requirement_guard(
    graph: &helm_schema_core::RequirementGuard,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    let mut current = graph.root();
    while current > 1 {
        let node = graph.decisions().get(current.checked_sub(2)?)?;
        current = if evaluate_guard_on_values_cached(
            &node.test,
            values_yaml_doc,
            cache,
            check_unknown,
        )? {
            node.when_true
        } else {
            node.when_false
        };
    }
    Some(current == 1)
}

fn evaluate_requirement_condition(
    graph: &RequirementCondition,
    values: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    let mut nodes = AHashMap::<usize, Option<bool>>::new();
    for id in graph.reachable_ids() {
        let value = match graph.node(id)? {
            RequirementConditionNode::False => Some(false),
            RequirementConditionNode::True => Some(true),
            RequirementConditionNode::Guard(guard) => {
                evaluate_guard_on_values_cached(guard, values, cache, check_unknown)
            }
            RequirementConditionNode::And(ids) | RequirementConditionNode::Or(ids) => {
                let decisive = matches!(graph.node(id)?, RequirementConditionNode::Or(_));
                let mut outcome = Some(!decisive);
                for child in ids {
                    match nodes.get(child).copied().flatten() {
                        Some(value) if value == decisive => {
                            outcome = Some(decisive);
                            break;
                        }
                        Some(_) => {}
                        None => outcome = None,
                    }
                }
                outcome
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
                let yes = nodes.get(when_true).copied().flatten();
                let no = nodes.get(when_false).copied().flatten();
                match evaluate_guard_on_values_cached(test, values, cache, check_unknown) {
                    Some(true) => yes,
                    Some(false) => no,
                    None if yes == no => yes,
                    None => None,
                }
            }
        };
        nodes.insert(id, value);
    }
    nodes.get(&graph.root()).copied().flatten()
}

fn evaluate_guard_on_values(guard: &ConditionalGuard, values_yaml_doc: &YamlValue) -> Option<bool> {
    let mut cache = GuardValueEvalCache::default();
    evaluate_guard_on_values_cached(guard, values_yaml_doc, &mut cache, true)
}

fn evaluate_guard_on_values_cached(
    guard: &ConditionalGuard,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    if check_unknown && guard_has_unknown_path(guard, values_yaml_doc, cache) {
        return None;
    }
    evaluate_known_guard_on_values(guard, values_yaml_doc, cache, check_unknown)
}

fn guard_has_unknown_path(
    guard: &ConditionalGuard,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
) -> bool {
    if matches!(
        values_yaml_doc,
        YamlValue::Null | YamlValue::Bool(_) | YamlValue::Number(_) | YamlValue::String(_)
    ) {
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
            yaml_value_at_path(values_yaml_doc, path).is_some_and(crate::values_yaml::has_unknown)
        }
        ConditionalGuard::Validity(_) => false,
        ConditionalGuard::Not(_)
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_)
        | ConditionalGuard::Decision(_)
        | ConditionalGuard::Requirement(_) => {
            let compound = CompoundGuardId::of(guard);
            if let Some(id) = compound
                && let Some(&(_, has_unknown)) = cache.checked_unknown_compound.get(&id)
            {
                return has_unknown;
            }
            let has_unknown = match guard {
                ConditionalGuard::Not(inner) => {
                    guard_has_unknown_path(inner, values_yaml_doc, cache)
                }
                ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => guards
                    .iter()
                    .any(|child| guard_has_unknown_path(child, values_yaml_doc, cache)),
                ConditionalGuard::Decision(graph) => graph
                    .decisions()
                    .iter()
                    .any(|node| guard_has_unknown_path(&node.test, values_yaml_doc, cache)),
                ConditionalGuard::Requirement(graph) => graph
                    .guards()
                    .any(|child| guard_has_unknown_path(child, values_yaml_doc, cache)),
                _ => false,
            };
            if let Some(id) = compound {
                cache
                    .checked_unknown_compound
                    .insert(id, (guard.clone(), has_unknown));
            }
            has_unknown
        }
    }
}

/// Cofactors of one guard, sharing its original subgraphs across tested dependency paths.
pub(crate) struct DependencyPresence<'a> {
    guard: &'a ConditionalGuard,
    paths: AHashMap<GuardVisitKey, Arc<BTreeSet<ValuesPath>>>,
    predicates: AHashMap<GuardVisitKey, Predicate>,
    normalizer: helm_schema_core::PredicateMemo,
    root_has_approximation: Option<bool>,
    scopes: AHashMap<GuardVisitKey, DependencyScope>,
    specialized: AHashMap<GuardVisitKey, Option<Predicate>>,
}

impl<'a> DependencyPresence<'a> {
    pub(crate) fn new(guard: &'a ConditionalGuard) -> Self {
        Self {
            guard,
            paths: AHashMap::new(),
            predicates: AHashMap::new(),
            normalizer: helm_schema_core::PredicateMemo::new(),
            root_has_approximation: None,
            scopes: AHashMap::new(),
            specialized: AHashMap::new(),
        }
    }

    fn root_contains_approximation(&mut self) -> bool {
        if let Some(has_approx) = self.root_has_approximation {
            return has_approx;
        }
        let has_approx = self.predicate(self.guard).contains_approximation();
        self.root_has_approximation = Some(has_approx);
        has_approx
    }

    /// Whether filling or deleting this scalar leaves the guard unchanged.
    pub(crate) fn ignores(
        &mut self,
        subject: &ValuesPath,
        values: &YamlValue,
        runtime_defaults: &YamlValue,
    ) -> bool {
        if !subject
            .segments()
            .all(|segment| segment.literal().is_some())
            || !matches!(
                yaml_value_at_path(values, subject),
                Some(YamlValue::String(_) | YamlValue::Bool(_) | YamlValue::Number(_))
            )
        {
            return false;
        }
        if let ConditionalGuard::Validity(validity) = self.guard {
            let unrelated = validity.value_paths_ref().iter().all(|path| {
                path != subject
                    && !path.is_descendant_of(subject)
                    && !subject.is_descendant_of(path)
            });
            return unrelated && !self.root_contains_approximation();
        }
        if matches!(
            self.classify_scope(self.guard, subject),
            DependencyScope::Unrelated
        ) {
            return !self.root_contains_approximation();
        }
        let mut scopes = std::mem::take(&mut self.scopes);
        scopes.clear();
        let mut specialized = std::mem::take(&mut self.specialized);
        let result = (|| {
            let Some(omitted) =
                self.cofactor(subject, &YamlValue::Null, &mut scopes, &mut specialized)
            else {
                return false;
            };
            let mut normalized_omitted = None;
            let mut equivalent = |document: &YamlValue| {
                self.cofactor(subject, document, &mut scopes, &mut specialized)
                    .is_some_and(|present| {
                        present == omitted
                            || self.normalizer.normalize(present)
                                == *normalized_omitted.get_or_insert_with(|| {
                                    self.normalizer.normalize(omitted.clone())
                                })
                    })
            };
            if !equivalent(values) || !equivalent(runtime_defaults) {
                return false;
            }
            let null_leaf = subject
                .segments()
                .rev()
                .try_fold(YamlValue::Null, |value, segment| {
                    let key = YamlValue::String(segment.literal()?.to_owned());
                    Some(YamlValue::Mapping(serde_yaml::Mapping::from_iter([(
                        key, value,
                    )])))
                });
            null_leaf.is_some_and(|document| equivalent(&document))
        })();
        self.scopes = scopes;
        self.specialized = specialized;
        result
    }

    fn cofactor(
        &mut self,
        subject: &ValuesPath,
        values: &YamlValue,
        scopes: &mut AHashMap<GuardVisitKey, DependencyScope>,
        specialized: &mut AHashMap<GuardVisitKey, Option<Predicate>>,
    ) -> Option<Predicate> {
        specialized.clear();
        self.specialize(self.guard, subject, values, scopes, specialized)
            .filter(|predicate| !predicate.contains_approximation())
    }

    fn classify_scope(
        &mut self,
        guard: &'a ConditionalGuard,
        subject: &ValuesPath,
    ) -> DependencyScope {
        if let Some(path) = single_guard_path(guard) {
            return if path == subject || path.is_descendant_of(subject) {
                DependencyScope::Subject
            } else if subject.is_descendant_of(path) {
                DependencyScope::Mixed
            } else {
                DependencyScope::Unrelated
            };
        }
        let paths = self.paths(guard);
        let mut all_subject = true;
        let mut all_unrelated = true;
        for path in paths.iter() {
            if path == subject || path.is_descendant_of(subject) {
                all_unrelated = false;
            } else if subject.is_descendant_of(path) {
                return DependencyScope::Mixed;
            } else {
                all_subject = false;
            }
            if !all_subject && !all_unrelated {
                return DependencyScope::Mixed;
            }
        }
        if all_subject {
            DependencyScope::Subject
        } else if all_unrelated {
            DependencyScope::Unrelated
        } else {
            DependencyScope::Mixed
        }
    }

    fn paths(&mut self, guard: &'a ConditionalGuard) -> Arc<BTreeSet<ValuesPath>> {
        let key = GuardVisitKey::of(guard);
        if let Some(paths) = self.paths.get(&key) {
            return Arc::clone(paths);
        }
        let paths = match guard {
            ConditionalGuard::Not(inner) => self.paths(inner),
            ConditionalGuard::AllOf(parts) | ConditionalGuard::AnyOf(parts) => {
                let mut paths = BTreeSet::new();
                for part in parts.iter() {
                    if let Some(path) = single_guard_path(part) {
                        paths.insert(path.clone());
                    } else {
                        paths.extend(self.paths(part).iter().cloned());
                    }
                }
                Arc::new(paths)
            }
            ConditionalGuard::Validity(validity) => validity.value_paths_arc(),
            ConditionalGuard::Requirement(graph) => {
                let mut paths = BTreeSet::new();
                for test in graph.guards() {
                    paths.extend(self.paths(test).iter().cloned());
                }
                Arc::new(paths)
            }
            ConditionalGuard::Decision(graph) => {
                let mut paths = BTreeSet::new();
                for decision in graph.decisions() {
                    paths.extend(self.paths(&decision.test).iter().cloned());
                }
                Arc::new(paths)
            }
            other => Arc::new(other.value_paths()),
        };
        self.paths.insert(key, Arc::clone(&paths));
        paths
    }

    fn predicate(&mut self, guard: &'a ConditionalGuard) -> Predicate {
        let key = GuardVisitKey::of(guard);
        if let Some(predicate) = self.predicates.get(&key) {
            return predicate.clone();
        }
        let predicate = match guard {
            ConditionalGuard::Not(inner) => self.predicate(inner).negated(),
            ConditionalGuard::AllOf(parts) => {
                Predicate::all(parts.iter().map(|part| self.predicate(part)).collect())
            }
            ConditionalGuard::AnyOf(parts) => {
                Predicate::Or(parts.iter().map(|part| self.predicate(part)).collect())
            }
            other => other.predicate(),
        };
        self.predicates.insert(key, predicate.clone());
        predicate
    }

    fn specialize(
        &mut self,
        guard: &'a ConditionalGuard,
        subject: &ValuesPath,
        values: &YamlValue,
        scopes: &mut AHashMap<GuardVisitKey, DependencyScope>,
        specialized: &mut AHashMap<GuardVisitKey, Option<Predicate>>,
    ) -> Option<Predicate> {
        if let Some(path) = single_guard_path(guard) {
            return if path == subject || path.is_descendant_of(subject) {
                evaluate_guard_on_values(guard, values).map(|holds| {
                    if holds {
                        Predicate::True
                    } else {
                        Predicate::False
                    }
                })
            } else if subject.is_descendant_of(path) {
                None
            } else {
                Some(self.predicate(guard))
            };
        }
        let key = GuardVisitKey::of(guard);
        if let Some(predicate) = specialized.get(&key) {
            return predicate.clone();
        }
        if let ConditionalGuard::Validity(validity) = guard {
            return validity
                .value_paths_ref()
                .iter()
                .all(|path| {
                    path != subject
                        && !path.is_descendant_of(subject)
                        && !subject.is_descendant_of(path)
                })
                .then(|| self.predicate(guard));
        }
        let scope = if let Some(&scope) = scopes.get(&key) {
            scope
        } else {
            let scope = self.classify_scope(guard, subject);
            scopes.insert(key, scope);
            scope
        };
        let predicate = match scope {
            DependencyScope::Subject => evaluate_guard_on_values(guard, values).map(|holds| {
                if holds {
                    Predicate::True
                } else {
                    Predicate::False
                }
            }),
            DependencyScope::Unrelated => Some(self.predicate(guard)),
            DependencyScope::Mixed => specialize_mixed_guard(guard, |child| {
                self.specialize(child, subject, values, scopes, specialized)
            }),
        };
        specialized.insert(key, predicate.clone());
        predicate
    }
}

fn is_o1_hashable_fragment_guard(guard: &ConditionalGuard) -> bool {
    match guard {
        ConditionalGuard::Truthy { path: _ }
        | ConditionalGuard::With { path: _ }
        | ConditionalGuard::Eq { path: _, value: _ }
        | ConditionalGuard::NotEq { path: _, value: _ }
        | ConditionalGuard::Absent { path: _ }
        | ConditionalGuard::TypeIs {
            path: _,
            schema_type: _,
        }
        | ConditionalGuard::MatchesPattern {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::IntGt { path: _, bound: _ }
        | ConditionalGuard::IntLt { path: _, bound: _ }
        | ConditionalGuard::HasKey { path: _, key: _ }
        | ConditionalGuard::ContainsMemberEquals {
            path: _,
            member: _,
            value: _,
        }
        | ConditionalGuard::ContainsTruthyMember { path: _, member: _ }
        | ConditionalGuard::ContainsEquals { path: _, value: _ }
        | ConditionalGuard::AtMostOneMember { path: _ }
        | ConditionalGuard::MinMembers { path: _, bound: _ }
        | ConditionalGuard::Requirement(_)
        | ConditionalGuard::Validity(_) => true,
        ConditionalGuard::MatchesValue {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | ConditionalGuard::Decision(_)
        | ConditionalGuard::Not(_)
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_) => false,
    }
}

fn single_guard_path(guard: &ConditionalGuard) -> Option<&ValuesPath> {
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
        | ConditionalGuard::MinMembers { path, bound: _ } => Some(path),
        ConditionalGuard::Decision(_)
        | ConditionalGuard::Requirement(_)
        | ConditionalGuard::Validity(_)
        | ConditionalGuard::Not(_)
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_) => None,
    }
}

#[derive(Clone, Copy)]
enum DependencyScope {
    Subject,
    Unrelated,
    Mixed,
}

fn specialize_mixed_guard<'a>(
    guard: &'a ConditionalGuard,
    mut specialize: impl FnMut(&'a ConditionalGuard) -> Option<Predicate>,
) -> Option<Predicate> {
    match guard {
        ConditionalGuard::Not(inner) => Some(specialize(inner.as_ref())?.negated()),
        ConditionalGuard::AllOf(parts) | ConditionalGuard::AnyOf(parts) => {
            let parts = parts.iter().map(specialize).collect::<Option<Vec<_>>>()?;
            Some(if matches!(guard, ConditionalGuard::AllOf(_)) {
                Predicate::all(parts)
            } else {
                Predicate::Or(parts)
            })
        }
        ConditionalGuard::Decision(graph) => {
            let mut nodes = vec![Predicate::False, Predicate::True];
            for RequirementDecision {
                test,
                when_true,
                when_false,
            } in graph.decisions()
            {
                let test = specialize(test)?;
                let yes = nodes.get(*when_true)?;
                let no = nodes.get(*when_false)?;
                nodes.push(if test == Predicate::True || yes == no {
                    yes.clone()
                } else if test == Predicate::False {
                    no.clone()
                } else if *yes == Predicate::True && *no == Predicate::False {
                    test
                } else if *yes == Predicate::False && *no == Predicate::True {
                    test.negated()
                } else if *yes == Predicate::True {
                    Predicate::Or(vec![test, no.clone()])
                } else if *no == Predicate::False {
                    Predicate::all(vec![test, yes.clone()])
                } else if *yes == Predicate::False {
                    Predicate::all(vec![test.negated(), no.clone()])
                } else if *no == Predicate::True {
                    Predicate::Or(vec![test.negated(), yes.clone()])
                } else {
                    Predicate::Or(vec![
                        Predicate::all(vec![test.clone(), yes.clone()]),
                        Predicate::all(vec![test.negated(), no.clone()]),
                    ])
                });
            }
            nodes.get(graph.root()).cloned()
        }
        _ => None,
    }
}

fn evaluate_known_guard_on_values(
    guard: &ConditionalGuard,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    let compound = CompoundGuardId::of(guard);
    if let Some(id) = compound
        && let Some(&(_, result)) = cache.evaluated_compound.get(&id)
    {
        return result;
    }
    let result = evaluate_known_guard_node(guard, values_yaml_doc, cache, check_unknown);
    if let Some(id) = compound {
        cache.evaluated_compound.insert(id, (guard.clone(), result));
    }
    result
}

fn evaluate_known_guard_node(
    guard: &ConditionalGuard,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    match guard {
        ConditionalGuard::Truthy { path } | ConditionalGuard::With { path } => {
            Some(yaml_value_at_path(values_yaml_doc, path).is_some_and(yaml_value_is_truthy))
        }
        ConditionalGuard::Eq { path, value } | ConditionalGuard::NotEq { path, value } => Some(
            guard_value_matches_optional_yaml(value, yaml_value_at_path(values_yaml_doc, path))
                == matches!(guard, ConditionalGuard::Eq { .. }),
        ),
        ConditionalGuard::Absent { path } => {
            Some(yaml_value_at_path(values_yaml_doc, path).is_none())
        }
        ConditionalGuard::IntGt { path, bound } => {
            int_region_holds(yaml_value_at_path(values_yaml_doc, path), true, *bound)
        }
        ConditionalGuard::IntLt { path, bound } => {
            int_region_holds(yaml_value_at_path(values_yaml_doc, path), false, *bound)
        }
        ConditionalGuard::HasKey { path, key } => Some(matches!(
            yaml_value_at_path(values_yaml_doc, path),
            Some(YamlValue::Mapping(mapping))
                if mapping.contains_key(YamlValue::String(key.clone()))
        )),
        ConditionalGuard::TypeIs { path, schema_type } => {
            let Some(value) = yaml_value_at_path(values_yaml_doc, path) else {
                return Some(false);
            };
            Some(matches_yaml_schema_type(value, schema_type))
        }
        ConditionalGuard::MatchesPattern { path, pattern } => {
            let regex =
                helm_schema_core::compiled_regex(&helm_schema_core::re2_to_ecma_pattern(pattern)?)?;
            match yaml_value_at_path(values_yaml_doc, path) {
                Some(value) if crate::values_yaml::has_unknown(value) => None,
                Some(YamlValue::String(text)) => Some(regex.is_match(text)),
                _ => Some(false),
            }
        }
        ConditionalGuard::MatchesValue { path, pattern } => {
            value_pattern_on_yaml(pattern, yaml_value_at_path(values_yaml_doc, path))
        }
        ConditionalGuard::Not(inner) => {
            evaluate_known_guard_on_values(inner, values_yaml_doc, cache, check_unknown).map(|v| !v)
        }
        ConditionalGuard::Decision(graph) => {
            evaluate_requirement_guard(graph, values_yaml_doc, cache, check_unknown)
        }
        ConditionalGuard::Requirement(graph) => {
            evaluate_requirement_condition(graph, values_yaml_doc, cache, check_unknown)
        }
        ConditionalGuard::Validity(validity) => {
            evaluate_validity(validity, values_yaml_doc, cache, check_unknown)
        }
        ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => {
            evaluate_known_guard_junction(
                guards,
                matches!(guard, ConditionalGuard::AllOf(_)),
                values_yaml_doc,
                cache,
                check_unknown,
            )
        }
        _ => evaluate_known_collection_guard(guard, values_yaml_doc),
    }
}

fn evaluate_known_collection_guard(
    guard: &ConditionalGuard,
    values_yaml_doc: &YamlValue,
) -> Option<bool> {
    match guard {
        ConditionalGuard::CollectionPattern {
            path,
            domain,
            quantifier,
            pattern,
        } => collection_pattern_matches(
            yaml_value_at_path(values_yaml_doc, path),
            *domain,
            *quantifier,
            helm_schema_core::compiled_regex(&helm_schema_core::re2_to_ecma_pattern(pattern)?)?
                .as_ref(),
        ),
        ConditionalGuard::ContainsMemberEquals {
            path,
            member,
            value,
        } => Some(declared_collection_contains_member_equals(
            yaml_value_at_path(values_yaml_doc, path),
            member,
            value,
        )),
        ConditionalGuard::ContainsTruthyMember { path, member } => {
            Some(declared_collection_contains_truthy_member(
                yaml_value_at_path(values_yaml_doc, path),
                member,
            ))
        }
        ConditionalGuard::ContainsEquals { path, value } => Some(declared_list_contains_value(
            yaml_value_at_path(values_yaml_doc, path),
            value,
        )),
        ConditionalGuard::AtMostOneMember { path } => {
            Some(match yaml_value_at_path(values_yaml_doc, path) {
                Some(YamlValue::Mapping(mapping)) => mapping.len() <= 1,
                Some(YamlValue::Sequence(items)) => items.len() <= 1,
                _ => true,
            })
        }
        ConditionalGuard::MinMembers { path, bound } => Some(matches!(
            yaml_value_at_path(values_yaml_doc, path),
            Some(YamlValue::Mapping(mapping))
                if *bound <= 0
                    || usize::try_from(*bound).is_ok_and(|bound| mapping.len() >= bound)
        )),
        _ => None,
    }
}

fn evaluate_known_guard_junction(
    guards: &[ConditionalGuard],
    conjunction: bool,
    values: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    let mut outcome = conjunction;
    for child in guards {
        let result = evaluate_known_guard_on_values(child, values, cache, check_unknown)?;
        outcome = if conjunction {
            outcome && result
        } else {
            outcome || result
        };
    }
    Some(outcome)
}

/// Evaluates the definition an analysis-validity node encodes to in a narrowing position.
fn evaluate_validity(
    validity: &helm_schema_core::Validity,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    let mut chain = Vec::new();
    let mut current = Some(validity);
    let mut base = Some(true);
    while let Some(node) = current {
        let key = node.key();
        if let Some(bucket) = cache.evaluated_validities.get(&key)
            && let Some((_, result)) = bucket.iter().find(|(cached, _)| cached.ptr_eq(node))
        {
            base = *result;
            break;
        }
        chain.push(node);
        current = node.anchor();
    }
    let mut result = base;
    for node in chain.into_iter().rev() {
        result = result.and_then(|mut holds| {
            for atom in node.atoms() {
                holds &= evaluate_validity_atom(atom, values_yaml_doc, cache, check_unknown)?;
            }
            Some(holds)
        });
        cache
            .evaluated_validities
            .entry(node.key())
            .or_default()
            .push((node.clone(), result));
    }
    result
}

fn evaluate_validity_atom(
    atom: &helm_schema_core::ValidityAtom,
    values_yaml_doc: &YamlValue,
    cache: &mut GuardValueEvalCache,
    check_unknown: bool,
) -> Option<bool> {
    let key = atom.key();
    if let Some(bucket) = cache.evaluated_atoms.get(&key)
        && let Some((_, result)) = bucket.iter().find(|(cached, _)| cached == atom)
    {
        return *result;
    }
    let result = (|| {
        let lowered = atom.lowered();
        let not_reach = if *atom.reach() == helm_schema_core::Predicate::True {
            Some(false)
        } else {
            match lowered.reach.as_ref() {
                Some(guard) => Some(!evaluate_guard_on_values_cached(
                    guard,
                    values_yaml_doc,
                    cache,
                    check_unknown,
                )?),
                None => None,
            }
        };
        let ok = match lowered.ok.as_ref() {
            Some(guard) => Some(evaluate_guard_on_values_cached(
                guard,
                values_yaml_doc,
                cache,
                check_unknown,
            )?),
            None => None,
        };
        Some(not_reach.unwrap_or(false) || ok.unwrap_or(false))
    })();
    cache
        .evaluated_atoms
        .entry(key)
        .or_default()
        .push((atom.clone(), result));
    result
}

/// Whether the declared list carries an item equal to the scalar literal
/// (Sprig `has` deep equality; non-lists never hold a member).
fn declared_list_contains_value(yaml: Option<&YamlValue>, value: &GuardValue) -> bool {
    matches!(yaml, Some(YamlValue::Sequence(items))
        if items
            .iter()
            .any(|item| guard_value_matches_optional_yaml(value, Some(item))))
}

/// Whether the declared collection already carries an iterated item whose
/// `member` equals `value` (list items or mapping member values).
fn declared_collection_contains_member_equals(
    yaml: Option<&YamlValue>,
    member: &str,
    value: &GuardValue,
) -> bool {
    let items: Vec<&YamlValue> = match yaml {
        Some(YamlValue::Sequence(items)) => items.iter().collect(),
        Some(YamlValue::Mapping(mapping)) => mapping.values().collect(),
        _ => return false,
    };
    items.iter().any(|item| {
        matches!(item, YamlValue::Mapping(mapping)
        if guard_value_matches_optional_yaml(
            value,
            mapping.get(YamlValue::String(member.to_string())),
        ))
    })
}

fn declared_collection_contains_truthy_member(yaml: Option<&YamlValue>, member: &str) -> bool {
    let items: Vec<&YamlValue> = match yaml {
        Some(YamlValue::Sequence(items)) => items.iter().collect(),
        Some(YamlValue::Mapping(mapping)) => mapping.values().collect(),
        _ => return false,
    };
    items.iter().any(|item| {
        matches!(item, YamlValue::Mapping(mapping)
            if mapping
                .get(YamlValue::String(member.to_string()))
                .is_some_and(yaml_value_is_truthy))
    })
}

fn guard_value_matches_optional_yaml(value: &GuardValue, yaml: Option<&YamlValue>) -> bool {
    let Some(yaml) = yaml else {
        return matches!(value, GuardValue::Null);
    };
    match value {
        GuardValue::String(expected) => yaml.as_str() == Some(expected.as_str()),
        GuardValue::Bool(expected) => yaml.as_bool() == Some(*expected),
        GuardValue::Int(expected) => {
            yaml.as_i64() == Some(*expected)
                || u64::try_from(*expected).is_ok_and(|expected| yaml.as_u64() == Some(expected))
        }
        GuardValue::Float(expected) => {
            let Some(expected) = expected.parse::<f64>().ok() else {
                return false;
            };
            yaml.as_f64() == Some(expected)
        }
        GuardValue::Null => matches!(yaml, YamlValue::Null),
    }
}

fn yaml_value_is_truthy(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null | YamlValue::Tagged(_) => false,
        YamlValue::Bool(value) => *value,
        YamlValue::Number(value) => {
            value.as_i64().is_some_and(|value| value != 0)
                || value.as_u64().is_some_and(|value| value != 0)
                || value.as_f64().is_some_and(|value| value != 0.0)
        }
        YamlValue::String(value) => !value.is_empty(),
        YamlValue::Sequence(value) => !value.is_empty(),
        YamlValue::Mapping(value) => !value.is_empty(),
    }
}

/// Whether `value` lies in the `IntGt` (`greater`) or `IntLt` region of
/// `bound` as the guard's encoding judges it: a missing key reads nil and
/// coerces to 0, an integer compares, a string lies in the region's string
/// preimage, and anything else lies outside. `None` when the preimage
/// pattern does not compile.
fn int_region_holds(value: Option<&YamlValue>, greater: bool, bound: i64) -> Option<bool> {
    let in_region = |number: i64| {
        if greater {
            number > bound
        } else {
            number < bound
        }
    };
    match value {
        None => Some(in_region(0)),
        Some(YamlValue::Number(number)) => Some(number.as_i64().is_some_and(in_region)),
        Some(YamlValue::String(text)) => match int_region_string_preimage(greater, bound)? {
            IntStringPreimage::Within(pattern) => regex::Regex::new(&pattern)
                .ok()
                .map(|regex| regex.is_match(text)),
            IntStringPreimage::Excluding(pattern) => regex::Regex::new(&pattern)
                .ok()
                .map(|regex| !regex.is_match(text)),
        },
        Some(_) => Some(false),
    }
}

fn matches_yaml_schema_type(value: &YamlValue, schema_type: &str) -> bool {
    match schema_type {
        "array" => matches!(value, YamlValue::Sequence(_)),
        "boolean" => value.as_bool().is_some(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.as_f64().is_some(),
        "object" => matches!(value, YamlValue::Mapping(_)),
        "string" => value.as_str().is_some(),
        _ => false,
    }
}

fn strip_ancestor_prefix(
    path_segments: &[String],
    ancestor_segments: &[String],
) -> Option<Vec<String>> {
    path_segments
        .strip_prefix(ancestor_segments)
        .map(<[String]>::to_vec)
}
