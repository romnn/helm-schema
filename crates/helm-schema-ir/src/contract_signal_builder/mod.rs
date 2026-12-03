use std::collections::{BTreeMap, BTreeSet};

use crate::scalar_value::TruthCondition;
use crate::{Guard, ProviderSchemaUse, ValueKind, contract::ContractUse};
use helm_schema_core::{
    ApproximationRole, ConditionalGuard, ConditionalOverlayEvidence, ConditionalOverlayFlavor,
    ConditionalPathOverlay, ContractPathSchemaEvidence, ContractRequirednessEvidence,
    ContractRequirementImplication, ContractRequirementTarget, ContractSchemaSignals,
    ContractValuePathFacts, FailValueRequirement, GuardDnf, GuardValue, MetadataFieldKind,
    Predicate, RangeDomain, ValuesPath,
};

mod conditional_overlays;
mod contract_rows;
mod executed_requirements;
mod final_signals;
mod input_channels;
mod requirements;

use conditional_overlays::{
    collapse_layered_truthy_gates, collect_paths_with_descendants, extend_lowerable_predicate,
    hard_negation_paths, lowerable_conditional_guard_set, lowerable_conditional_guard_subset,
    member_local_truthy_selector, path_contains_wildcard, predicate_is_structural_ancestor_guard,
    predicate_to_guard, provider_schema_use, range_guard_is_iteration_ancestor,
    ranged_member_parent,
};
use contract_rows::{
    ContractPathAccumulator, MemberAccessConditions, PathSchemaFactsAccumulator,
    record_contract_use, remove_redundant_approximate_conditions,
};
use final_signals::{SourceUseFactSplit, finish_schema_signals, path_accumulator};
pub(crate) use input_channels::derive_schema_signals_from_contract_parts;

/// The document-level encoding of one condition of an analysis-validity atom, or `None` when the
/// seam cannot encode it exactly (ADR 0072 §2). A dependency's `global` map is projected through
/// Helm's coalesce after analysis, so a condition reading below one has no exact encoding here.
pub(crate) fn validity_condition(predicate: &Predicate) -> Option<ConditionalGuard> {
    if predicate.value_paths().iter().any(|path| {
        path.segments()
            .skip(1)
            .any(|segment| segment.literal() == Some("global"))
    }) {
        return None;
    }
    predicate_to_guard(predicate, None)
}
use requirements::{record_fail_conjunction, record_member_access_implications};

#[cfg(test)]
#[path = "../tests/guard_projection.rs"]
mod tests;
