use ahash::AHashMap;

use crate::contract_signals::GuardIdentity;
use crate::{ConditionalGuard, Predicate, Validity};

/// What one deterministic path mapping has rewritten, so parts that were shared stay shared.
///
/// Each part is held with its original, which keeps the original's address unique while the mapping
/// runs.
#[derive(Default)]
pub struct PathMapping {
    pub(crate) predicates: AHashMap<usize, (Predicate, Predicate)>,
    pub(crate) validities: AHashMap<usize, (Validity, Validity)>,
    pub(crate) guards: AHashMap<GuardIdentity, (ConditionalGuard, ConditionalGuard)>,
}
