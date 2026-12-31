use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use std::sync::Arc;

use crate::{
    CollectionDomain, CollectionQuantifier, Guard, GuardConjunction, GuardValue, Predicate,
    ProviderSchemaUse, ValuePattern, ValuesPath,
};

/// Values-decidable guard expression that can be lowered into JSON Schema
/// conditionals.
#[derive(Debug, Clone, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionalGuard {
    /// The value at `path` is Helm-truthy.
    Truthy {
        /// Values path tested for truthiness.
        path: ValuesPath,
    },
    /// A `with` action selected the non-empty value at `path`.
    With {
        /// Values path selected by the action.
        path: ValuesPath,
    },
    /// The value at `path` equals a literal.
    Eq {
        /// Values path compared with the literal.
        path: ValuesPath,
        /// Literal required at the path.
        value: GuardValue,
    },
    /// The value at `path` differs from a literal.
    NotEq {
        /// Values path compared with the literal.
        path: ValuesPath,
        /// Literal excluded at the path.
        value: GuardValue,
    },
    /// The value at `path` is absent.
    Absent {
        /// Values path whose absence selects the branch.
        path: ValuesPath,
    },
    /// The value at `path` has a specific JSON Schema type.
    TypeIs {
        /// Values path subjected to the type test.
        path: ValuesPath,
        /// JSON Schema type name accepted by the branch.
        schema_type: String,
    },
    /// The string at `path` matches a regular expression.
    MatchesPattern {
        /// Values path subjected to the pattern test.
        path: ValuesPath,
        /// ECMA-compatible regular expression required by the branch.
        pattern: String,
    },
    /// A present value belongs to a typed structural pattern.
    MatchesValue {
        /// Values path tested for membership.
        path: ValuesPath,
        /// Structural pattern required at the path.
        pattern: Arc<ValuePattern>,
    },
    /// An exact string-pattern quantifier over a present collection of the selected kind.
    CollectionPattern {
        /// Values path containing the object.
        path: ValuesPath,
        /// Which collection members the pattern tests.
        domain: CollectionDomain,
        /// Whether every member or at least one must match.
        quantifier: CollectionQuantifier,
        /// ECMA-compatible regular expression tested against string members.
        pattern: String,
    },
    /// The path's RAW value is a JSON integer strictly greater than `bound`
    /// — a sound SUBSET of the Sprig coercion (`gt (int64 x) bound`) it
    /// stands in for, valid only where firing less often is safe.
    IntGt {
        /// Values path subjected to the integer comparison.
        path: ValuesPath,
        /// Exclusive lower bound.
        bound: i64,
    },
    /// The mirror of [`ConditionalGuard::IntGt`]: the path's RAW value is a
    /// JSON integer strictly less than `bound`, under the same sound-subset
    /// contract.
    IntLt {
        /// Values path subjected to the integer comparison.
        path: ValuesPath,
        /// Exclusive upper bound.
        bound: i64,
    },
    /// The mapping at `path` contains the literal member `key`. The key is
    /// an OPAQUE property name (it may contain dots), so it rides beside
    /// the segmented path instead of being appended to it.
    HasKey {
        /// Values path expected to hold a mapping.
        path: ValuesPath,
        /// Literal mapping key whose presence selects the branch.
        key: String,
    },
    /// SOME iterated item of the collection at `path` has `member` equal to
    /// `value` — the document-level meaning of a range-sentinel flag
    /// (`Range(path) ∧ Eq(path.*.member, value)`). Lowers to `contains`
    /// over the array lane and the double-negated member quantifier over
    /// the object lane.
    ContainsMemberEquals {
        /// Values path expected to hold the iterated collection.
        path: ValuesPath,
        /// Member name compared within each collection item.
        member: String,
        /// Literal that at least one member must equal.
        value: GuardValue,
    },
    /// SOME iterated item of the collection at `path` has a Helm-truthy
    /// `member` — the document-level meaning of a Boolean range sentinel
    /// (`Range(path) ∧ Truthy(path.*.member)`).
    ContainsTruthyMember {
        /// Values path expected to hold the iterated collection.
        path: ValuesPath,
        /// Member whose truthiness selects the sentinel state.
        member: String,
    },
    /// SOME item of the list at `path` deep-equals the scalar literal —
    /// Sprig `has LITERAL .Values.list`. `has` returns false on a nil
    /// haystack and aborts on non-lists, so the guard holds exactly for
    /// arrays carrying the literal; lowers to `contains` with a `const`
    /// item.
    ContainsEquals {
        /// Values path expected to hold the list.
        path: ValuesPath,
        /// Literal that at least one list item must equal.
        value: GuardValue,
    },
    /// The collection at `path` has at most one entry — the document-level
    /// form of "every iteration of this range is the first" (an
    /// empty-initialized dedup accumulator cannot have shadowed anything).
    /// A sound subset: it may only scope positive-polarity evidence.
    AtMostOneMember {
        /// Values path expected to hold the bounded collection.
        path: ValuesPath,
    },
    /// The value at `path` is a mapping with at least `bound` members
    /// (`gt (keys X | len) N`). Exact: both polarities encode.
    MinMembers {
        /// Values path expected to hold the mapping.
        path: ValuesPath,
        /// Inclusive minimum number of members.
        bound: i64,
    },
    /// A shared values-decidable decision graph exported from executed requirements.
    #[serde(skip_deserializing)]
    Decision(Arc<crate::RequirementGuard>),
    /// Logical negation of a guard.
    Not(Arc<ConditionalGuard>),
    /// Conjunction of every enclosed guard.
    AllOf(Arc<Vec<ConditionalGuard>>),
    /// Disjunction of the enclosed guards.
    AnyOf(Arc<Vec<ConditionalGuard>>),
    /// A shared projected condition exported from executed requirements.
    #[serde(skip_deserializing)]
    Requirement(crate::RequirementCondition),
    /// The analysis validity a fact was recorded under (ADR 0072 §2): encoded as one reference
    /// to the definition of its chain node, which implies the real validity.
    Validity(crate::Validity),
}

impl ConditionalGuard {
    fn variant_rank(&self) -> u8 {
        match self {
            Self::Truthy { .. } => 0,
            Self::With { .. } => 1,
            Self::Eq { .. } => 2,
            Self::NotEq { .. } => 3,
            Self::Absent { .. } => 4,
            Self::TypeIs { .. } => 5,
            Self::MatchesPattern { .. } => 6,
            Self::MatchesValue { .. } => 7,
            Self::CollectionPattern { .. } => 8,
            Self::IntGt { .. } => 9,
            Self::IntLt { .. } => 10,
            Self::HasKey { .. } => 11,
            Self::ContainsMemberEquals { .. } => 12,
            Self::ContainsTruthyMember { .. } => 13,
            Self::ContainsEquals { .. } => 14,
            Self::AtMostOneMember { .. } => 15,
            Self::MinMembers { .. } => 16,
            Self::Decision(_) => 17,
            Self::Not(_) => 18,
            Self::AllOf(_) => 19,
            Self::AnyOf(_) => 20,
            Self::Requirement(_) => 21,
            Self::Validity(_) => 22,
        }
    }
}

impl ConditionalGuard {
    fn eq_extended(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::IntGt {
                    path: lp,
                    bound: lb,
                },
                Self::IntGt {
                    path: rp,
                    bound: rb,
                },
            )
            | (
                Self::IntLt {
                    path: lp,
                    bound: lb,
                },
                Self::IntLt {
                    path: rp,
                    bound: rb,
                },
            )
            | (
                Self::MinMembers {
                    path: lp,
                    bound: lb,
                },
                Self::MinMembers {
                    path: rp,
                    bound: rb,
                },
            ) => lp == rp && lb == rb,
            (Self::HasKey { path: lp, key: lk }, Self::HasKey { path: rp, key: rk }) => {
                lp == rp && lk == rk
            }
            (
                Self::ContainsMemberEquals {
                    path: lp,
                    member: lm,
                    value: lv,
                },
                Self::ContainsMemberEquals {
                    path: rp,
                    member: rm,
                    value: rv,
                },
            ) => lp == rp && lm == rm && lv == rv,
            (
                Self::ContainsTruthyMember {
                    path: lp,
                    member: lm,
                },
                Self::ContainsTruthyMember {
                    path: rp,
                    member: rm,
                },
            ) => lp == rp && lm == rm,
            (Self::Decision(l), Self::Decision(r)) => Arc::ptr_eq(l, r) || l == r,
            (Self::Not(l), Self::Not(r)) => Arc::ptr_eq(l, r) || l.eq_with_memo(r, &mut None),
            (Self::AllOf(l), Self::AllOf(r)) | (Self::AnyOf(l), Self::AnyOf(r)) => {
                Arc::ptr_eq(l, r) || Self::eq_slice_with_memo(l, r, &mut None)
            }
            (Self::Requirement(l), Self::Requirement(r)) => l == r,
            (Self::Validity(l), Self::Validity(r)) => l == r,
            _ => false,
        }
    }

    fn compound_ptr_key(&self) -> Option<(u8, usize)> {
        match self {
            Self::Not(inner) => Some((0, Arc::as_ptr(inner).addr())),
            Self::AllOf(members) => Some((1, Arc::as_ptr(members).addr())),
            Self::AnyOf(members) => Some((2, Arc::as_ptr(members).addr())),
            Self::Truthy { .. }
            | Self::With { .. }
            | Self::Eq { .. }
            | Self::NotEq { .. }
            | Self::Absent { .. }
            | Self::TypeIs { .. }
            | Self::MatchesPattern { .. }
            | Self::MatchesValue { .. }
            | Self::CollectionPattern { .. }
            | Self::IntGt { .. }
            | Self::IntLt { .. }
            | Self::HasKey { .. }
            | Self::ContainsMemberEquals { .. }
            | Self::ContainsTruthyMember { .. }
            | Self::ContainsEquals { .. }
            | Self::AtMostOneMember { .. }
            | Self::MinMembers { .. }
            | Self::Decision(_)
            | Self::Requirement(_)
            | Self::Validity(_) => None,
        }
    }

    fn eq_slice_with_memo(
        left: &[Self],
        right: &[Self],
        equal_pairs: &mut Option<ahash::AHashSet<(u8, usize, usize)>>,
    ) -> bool {
        left.len() == right.len()
            && left
                .iter()
                .zip(right.iter())
                .all(|(l, r)| l.eq_with_memo(r, equal_pairs))
    }

    fn eq_with_memo(
        &self,
        other: &Self,
        equal_pairs: &mut Option<ahash::AHashSet<(u8, usize, usize)>>,
    ) -> bool {
        if let (Some((lt, lp)), Some((rt, rp))) =
            (self.compound_ptr_key(), other.compound_ptr_key())
        {
            if lt != rt {
                return false;
            }
            if lp == rp {
                return true;
            }
            let key = (lt, lp, rp);
            if equal_pairs.as_ref().is_some_and(|seen| seen.contains(&key)) {
                return true;
            }
            let is_equal = match (self, other) {
                (Self::Not(l), Self::Not(r)) => l.eq_with_memo(r, equal_pairs),
                (Self::AllOf(l), Self::AllOf(r)) | (Self::AnyOf(l), Self::AnyOf(r)) => {
                    Self::eq_slice_with_memo(l, r, equal_pairs)
                }
                _ => false,
            };
            if is_equal {
                equal_pairs
                    .get_or_insert_with(ahash::AHashSet::new)
                    .insert(key);
            }
            return is_equal;
        }
        self == other
    }

    fn cmp_slice_with_memo(
        left: &[Self],
        right: &[Self],
        equal_pairs: &mut Option<ahash::AHashSet<(u8, usize, usize)>>,
    ) -> std::cmp::Ordering {
        for (l, r) in left.iter().zip(right.iter()) {
            let ordering = l.cmp_with_memo(r, equal_pairs);
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        left.len().cmp(&right.len())
    }

    fn cmp_with_memo(
        &self,
        other: &Self,
        equal_pairs: &mut Option<ahash::AHashSet<(u8, usize, usize)>>,
    ) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if let (Some((lt, lp)), Some((rt, rp))) =
            (self.compound_ptr_key(), other.compound_ptr_key())
        {
            if lt != rt {
                return self.variant_rank().cmp(&other.variant_rank());
            }
            if lp == rp {
                return Ordering::Equal;
            }
            let key = (lt, lp, rp);
            if equal_pairs.as_ref().is_some_and(|seen| seen.contains(&key)) {
                return Ordering::Equal;
            }
            let ordering = match (self, other) {
                (Self::Not(l), Self::Not(r)) => l.cmp_with_memo(r, equal_pairs),
                (Self::AllOf(l), Self::AllOf(r)) | (Self::AnyOf(l), Self::AnyOf(r)) => {
                    Self::cmp_slice_with_memo(l, r, equal_pairs)
                }
                _ => self.variant_rank().cmp(&other.variant_rank()),
            };
            if ordering == Ordering::Equal {
                equal_pairs
                    .get_or_insert_with(ahash::AHashSet::new)
                    .insert(key);
            }
            return ordering;
        }
        self.cmp(other)
    }

    fn hash_non_compound<H: std::hash::Hasher>(&self, state: &mut H) {
        use std::hash::Hash as _;
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Truthy { path }
            | Self::With { path }
            | Self::Absent { path }
            | Self::AtMostOneMember { path } => path.hash(state),
            Self::Eq { path, value }
            | Self::NotEq { path, value }
            | Self::ContainsEquals { path, value } => {
                path.hash(state);
                value.hash(state);
            }
            Self::TypeIs { path, schema_type } => {
                path.hash(state);
                schema_type.hash(state);
            }
            Self::MatchesPattern { path, pattern } => {
                path.hash(state);
                pattern.hash(state);
            }
            Self::MatchesValue { path, pattern } => {
                path.hash(state);
                pattern.hash(state);
            }
            Self::CollectionPattern {
                path,
                domain,
                quantifier,
                pattern,
            } => {
                path.hash(state);
                domain.hash(state);
                quantifier.hash(state);
                pattern.hash(state);
            }
            Self::IntGt { path, bound }
            | Self::IntLt { path, bound }
            | Self::MinMembers { path, bound } => {
                path.hash(state);
                bound.hash(state);
            }
            Self::HasKey { path, key } => {
                path.hash(state);
                key.hash(state);
            }
            Self::ContainsMemberEquals {
                path,
                member,
                value,
            } => {
                path.hash(state);
                member.hash(state);
                value.hash(state);
            }
            Self::ContainsTruthyMember { path, member } => {
                path.hash(state);
                member.hash(state);
            }
            Self::Decision(decision) => decision.hash(state),
            Self::Requirement(requirement) => requirement.hash(state),
            Self::Validity(validity) => validity.hash(state),
            Self::Not(_) | Self::AllOf(_) | Self::AnyOf(_) => {
                self.compound_structural_hash(&mut None).hash(state);
            }
        }
    }

    fn compound_structural_hash(
        &self,
        memo: &mut Option<ahash::AHashMap<(u8, usize), u64>>,
    ) -> u64 {
        use std::hash::{BuildHasher as _, Hash as _, Hasher as _};
        let ptr_key = self.compound_ptr_key();
        if let Some(key) = ptr_key
            && let Some(cached) = memo.as_ref().and_then(|table| table.get(&key).copied())
        {
            return cached;
        }
        let mut hasher = ahash::RandomState::with_seeds(
            0x243f_6a88_85a3_08d3,
            0x1319_8a2e_0370_7344,
            0xa409_3822_299f_31d0,
            0x082e_fa98_ec4e_6c89,
        )
        .build_hasher();
        match self {
            Self::Not(inner) => {
                std::mem::discriminant(self).hash(&mut hasher);
                if inner.compound_ptr_key().is_some() {
                    memo.get_or_insert_with(ahash::AHashMap::new);
                    inner.compound_structural_hash(memo).hash(&mut hasher);
                } else {
                    inner.hash_non_compound(&mut hasher);
                }
            }
            Self::AllOf(members) | Self::AnyOf(members) => {
                std::mem::discriminant(self).hash(&mut hasher);
                members.len().hash(&mut hasher);
                for member in members.iter() {
                    if member.compound_ptr_key().is_some() {
                        memo.get_or_insert_with(ahash::AHashMap::new);
                        member.compound_structural_hash(memo).hash(&mut hasher);
                    } else {
                        member.hash_non_compound(&mut hasher);
                    }
                }
            }
            other => other.hash_non_compound(&mut hasher),
        }
        let digest = hasher.finish();
        if let Some(key) = ptr_key
            && let Some(table) = memo.as_mut()
        {
            table.insert(key, digest);
        }
        digest
    }

    fn cmp_extended(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (
                Self::IntGt {
                    path: lp,
                    bound: lb,
                },
                Self::IntGt {
                    path: rp,
                    bound: rb,
                },
            )
            | (
                Self::IntLt {
                    path: lp,
                    bound: lb,
                },
                Self::IntLt {
                    path: rp,
                    bound: rb,
                },
            )
            | (
                Self::MinMembers {
                    path: lp,
                    bound: lb,
                },
                Self::MinMembers {
                    path: rp,
                    bound: rb,
                },
            ) => lp.cmp(rp).then_with(|| lb.cmp(rb)),
            (Self::HasKey { path: lp, key: lk }, Self::HasKey { path: rp, key: rk }) => {
                lp.cmp(rp).then_with(|| lk.cmp(rk))
            }
            (
                Self::ContainsMemberEquals {
                    path: lp,
                    member: lm,
                    value: lv,
                },
                Self::ContainsMemberEquals {
                    path: rp,
                    member: rm,
                    value: rv,
                },
            ) => lp.cmp(rp).then_with(|| lm.cmp(rm)).then_with(|| lv.cmp(rv)),
            (
                Self::ContainsTruthyMember {
                    path: lp,
                    member: lm,
                },
                Self::ContainsTruthyMember {
                    path: rp,
                    member: rm,
                },
            ) => lp.cmp(rp).then_with(|| lm.cmp(rm)),
            (Self::Decision(l), Self::Decision(r)) => {
                if Arc::ptr_eq(l, r) {
                    Ordering::Equal
                } else {
                    l.cmp(r)
                }
            }
            (Self::Not(l), Self::Not(r)) => {
                if Arc::ptr_eq(l, r) {
                    Ordering::Equal
                } else {
                    l.cmp_with_memo(r, &mut None)
                }
            }
            (Self::AllOf(l), Self::AllOf(r)) | (Self::AnyOf(l), Self::AnyOf(r)) => {
                if Arc::ptr_eq(l, r) {
                    Ordering::Equal
                } else {
                    Self::cmp_slice_with_memo(l, r, &mut None)
                }
            }
            (Self::Requirement(l), Self::Requirement(r)) => l.cmp(r),
            (Self::Validity(l), Self::Validity(r)) => l.cmp(r),
            _ => self.variant_rank().cmp(&other.variant_rank()),
        }
    }
}

impl std::hash::Hash for ConditionalGuard {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        if self.compound_ptr_key().is_some() {
            std::mem::discriminant(self).hash(state);
            self.compound_structural_hash(&mut None).hash(state);
        } else {
            self.hash_non_compound(state);
        }
    }
}

impl PartialEq for ConditionalGuard {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Truthy { path: l }, Self::Truthy { path: r })
            | (Self::With { path: l }, Self::With { path: r })
            | (Self::Absent { path: l }, Self::Absent { path: r })
            | (Self::AtMostOneMember { path: l }, Self::AtMostOneMember { path: r }) => l == r,
            (
                Self::Eq {
                    path: lp,
                    value: lv,
                },
                Self::Eq {
                    path: rp,
                    value: rv,
                },
            )
            | (
                Self::NotEq {
                    path: lp,
                    value: lv,
                },
                Self::NotEq {
                    path: rp,
                    value: rv,
                },
            )
            | (
                Self::ContainsEquals {
                    path: lp,
                    value: lv,
                },
                Self::ContainsEquals {
                    path: rp,
                    value: rv,
                },
            ) => lp == rp && lv == rv,
            (
                Self::TypeIs {
                    path: lp,
                    schema_type: lt,
                },
                Self::TypeIs {
                    path: rp,
                    schema_type: rt,
                },
            ) => lp == rp && lt == rt,
            (
                Self::MatchesPattern {
                    path: lp,
                    pattern: lpat,
                },
                Self::MatchesPattern {
                    path: rp,
                    pattern: rpat,
                },
            ) => lp == rp && lpat == rpat,
            (
                Self::MatchesValue {
                    path: lp,
                    pattern: lpat,
                },
                Self::MatchesValue {
                    path: rp,
                    pattern: rpat,
                },
            ) => lp == rp && (Arc::ptr_eq(lpat, rpat) || lpat == rpat),
            (
                Self::CollectionPattern {
                    path: lp,
                    domain: ld,
                    quantifier: lq,
                    pattern: lpat,
                },
                Self::CollectionPattern {
                    path: rp,
                    domain: rd,
                    quantifier: rq,
                    pattern: rpat,
                },
            ) => lp == rp && ld == rd && lq == rq && lpat == rpat,
            _ => self.eq_extended(other),
        }
    }
}

impl PartialOrd for ConditionalGuard {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ConditionalGuard {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Truthy { path: l }, Self::Truthy { path: r })
            | (Self::With { path: l }, Self::With { path: r })
            | (Self::Absent { path: l }, Self::Absent { path: r })
            | (Self::AtMostOneMember { path: l }, Self::AtMostOneMember { path: r }) => l.cmp(r),
            (
                Self::Eq {
                    path: lp,
                    value: lv,
                },
                Self::Eq {
                    path: rp,
                    value: rv,
                },
            )
            | (
                Self::NotEq {
                    path: lp,
                    value: lv,
                },
                Self::NotEq {
                    path: rp,
                    value: rv,
                },
            )
            | (
                Self::ContainsEquals {
                    path: lp,
                    value: lv,
                },
                Self::ContainsEquals {
                    path: rp,
                    value: rv,
                },
            ) => lp.cmp(rp).then_with(|| lv.cmp(rv)),
            (
                Self::TypeIs {
                    path: lp,
                    schema_type: lt,
                },
                Self::TypeIs {
                    path: rp,
                    schema_type: rt,
                },
            ) => lp.cmp(rp).then_with(|| lt.cmp(rt)),
            (
                Self::MatchesPattern {
                    path: lp,
                    pattern: lpat,
                },
                Self::MatchesPattern {
                    path: rp,
                    pattern: rpat,
                },
            ) => lp.cmp(rp).then_with(|| lpat.cmp(rpat)),
            (
                Self::MatchesValue {
                    path: lp,
                    pattern: lpat,
                },
                Self::MatchesValue {
                    path: rp,
                    pattern: rpat,
                },
            ) => lp.cmp(rp).then_with(|| {
                if Arc::ptr_eq(lpat, rpat) {
                    Ordering::Equal
                } else {
                    lpat.cmp(rpat)
                }
            }),
            (
                Self::CollectionPattern {
                    path: lp,
                    domain: ld,
                    quantifier: lq,
                    pattern: lpat,
                },
                Self::CollectionPattern {
                    path: rp,
                    domain: rd,
                    quantifier: rq,
                    pattern: rpat,
                },
            ) => lp
                .cmp(rp)
                .then_with(|| ld.cmp(rd))
                .then_with(|| lq.cmp(rq))
                .then_with(|| lpat.cmp(rpat)),
            _ => self.cmp_extended(other),
        }
    }
}

impl ConditionalGuard {
    /// Whether this atom has an exact encoding over coalesced values in both polarities.
    #[must_use]
    pub fn is_exact_requirement_atom(&self) -> bool {
        self.exact_requirement_encoding_cost().is_some()
    }

    /// Charges an exact atom's bounded encoding before copying it into a coverage proof.
    pub fn charge_requirement_inventory(&self, remaining: &mut usize) -> Option<()> {
        *remaining = remaining.checked_sub(1)?;
        let cost = self.exact_requirement_encoding_cost()?;
        *remaining = remaining.checked_sub(cost.div_ceil(16))?;
        Some(())
    }

    pub(crate) fn exact_requirement_encoding_cost(&self) -> Option<usize> {
        self.scoped_requirement_encoding_cost(None)
    }

    pub(crate) fn scoped_requirement_encoding_cost(
        &self,
        member: Option<&ValuesPath>,
    ) -> Option<usize> {
        self.exact_requirement_encoding_cost_at_depth(member, 64)
    }

    fn exact_requirement_encoding_cost_at_depth(
        &self,
        member: Option<&ValuesPath>,
        depth: usize,
    ) -> Option<usize> {
        let depth = depth.checked_sub(1)?;
        let (path, payload) = match self {
            Self::Truthy { path } | Self::With { path } => (path, 0),
            Self::AtMostOneMember { path }
                if member.is_some_and(|member| member.item_parent().as_ref() == Some(path)) =>
            {
                (path, 0)
            }
            // Template execution safety enters the fold through Validity.
            Self::MatchesValue { path, pattern }
                if pattern.is_action_free_except_literals()
                    && member.is_some_and(|member| member.item_parent().as_ref() == Some(path)) =>
            {
                (path, 0)
            }
            Self::MatchesValue { path, pattern } => {
                let size = value_pattern_exact_encoding_cost(pattern, depth)?;
                return Self::requirement_path_encoding_cost_with_cap(path, None, size, 1, 32_768);
            }
            Self::MatchesPattern { path, pattern }
                if crate::re2_to_ecma_pattern(pattern)
                    .and_then(|ecma| crate::compiled_regex(&ecma))
                    .is_some() =>
            {
                return Self::requirement_path_encoding_cost_with_cap(
                    path,
                    member,
                    pattern.len(),
                    1,
                    32_768,
                );
            }
            Self::Absent { path } if path.segments().next().is_some() => (path, 0),
            Self::TypeIs { path, schema_type }
                if matches!(
                    schema_type.as_str(),
                    "null" | "boolean" | "integer" | "number" | "string" | "array" | "object"
                ) =>
            {
                (path, schema_type.len())
            }
            Self::HasKey { path, key } => (path, key.len()),
            Self::CollectionPattern {
                path,
                domain: crate::CollectionDomain::ObjectKeys,
                quantifier: crate::CollectionQuantifier::Any,
                pattern,
            } if path.segments().all(|segment| !segment.is_each_member())
                && crate::re2_to_ecma_pattern(pattern).is_some() =>
            {
                (path, pattern.len())
            }
            Self::Eq { path, value } | Self::NotEq { path, value } => {
                let size = match value {
                    GuardValue::String(value) => value.len(),
                    GuardValue::Float(value) => {
                        if value.len() > 64 || !value.parse::<f64>().ok()?.is_finite() {
                            return None;
                        }
                        value.len()
                    }
                    GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) => 32,
                };
                (path, size)
            }
            Self::Not(inner) => {
                return inner
                    .exact_requirement_encoding_cost_at_depth(member, depth)?
                    .checked_add(64)
                    .filter(|cost| *cost <= 32_768);
            }
            Self::AllOf(parts) | Self::AnyOf(parts) => {
                if parts.len() > 64 {
                    return None;
                }
                let cost = parts.iter().try_fold(128_usize, |cost, part| {
                    cost.checked_add(part.exact_requirement_encoding_cost_at_depth(member, depth)?)
                })?;
                return (cost <= 32_768).then_some(cost);
            }
            Self::Absent { .. }
            | Self::TypeIs { .. }
            | Self::Decision(_)
            | Self::Requirement(_)
            | Self::MatchesPattern { .. }
            | Self::CollectionPattern { .. }
            | Self::IntGt { .. }
            | Self::IntLt { .. }
            | Self::ContainsMemberEquals { .. }
            | Self::ContainsTruthyMember { .. }
            | Self::AtMostOneMember { .. }
            | Self::ContainsEquals { .. }
            | Self::MinMembers { .. } => return None,
            Self::Validity(_) => return Some(256),
        };
        Self::requirement_path_encoding_cost(path, member, payload)
    }

    fn requirement_path_encoding_cost(
        path: &ValuesPath,
        member: Option<&ValuesPath>,
        payload: usize,
    ) -> Option<usize> {
        Self::requirement_path_encoding_cost_with_cap(path, member, payload, 8, 8192)
    }

    fn requirement_path_encoding_cost_with_cap(
        path: &ValuesPath,
        member: Option<&ValuesPath>,
        payload: usize,
        payload_weight: usize,
        cap: usize,
    ) -> Option<usize> {
        let mut cost = 256_usize.checked_add(payload.checked_mul(payload_weight)?)?;
        if cost > cap {
            return None;
        }
        let member_index = member
            .filter(|member| path == *member || path.is_descendant_of(member))
            .and_then(|member| member.segments().len().checked_sub(1));
        for (depth, segment) in path.segments().enumerate() {
            if depth >= 64 {
                return None;
            }
            let length = match segment {
                crate::Segment::Literal(literal) => literal.len(),
                crate::Segment::EachMember if member_index == Some(depth) => 1,
                crate::Segment::EachMember => return None,
            };
            cost = cost.checked_add(96 + length.checked_mul(12)?)?;
            if cost > cap {
                return None;
            }
        }
        Some(cost)
    }

    fn conjunction(guards: &[Guard]) -> Result<Self, ()> {
        guards
            .iter()
            .map(Self::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map(|guards| Self::AllOf(guards.into()))
    }

    /// Canonicalizes a guard conjunction and every nested Boolean guard set.
    pub fn canonicalize_conjunction(guards: &mut Vec<Self>) {
        let mut canonical = GuardCanonicalization::default();
        for guard in guards.iter_mut() {
            if let Some(replacement) = canonical.replacement(guard) {
                *guard = replacement;
            }
        }
        guards.sort();
        guards.dedup();
    }

    pub(crate) fn canonicalize_nested(&mut self) {
        if let Some(replacement) = GuardCanonicalization::default().replacement(self) {
            *self = replacement;
        }
    }

    /// Reports whether this guard tests the target's own Helm truthiness.
    #[must_use]
    pub fn is_self_truthy_for(&self, target: &ValuesPath) -> bool {
        match self {
            Self::Truthy { path } | Self::With { path } => path == target,
            Self::Decision(_) | Self::Requirement(_) => {
                self.excludes_atom_value(
                    &Self::Truthy {
                        path: target.clone(),
                    },
                    false,
                ) || self.excludes_atom_value(
                    &Self::With {
                        path: target.clone(),
                    },
                    false,
                )
            }
            _ => false,
        }
    }

    /// Reports whether this guard can hold only while the target path exists.
    #[must_use]
    pub fn is_self_presence_for(&self, target: &ValuesPath) -> bool {
        match self {
            Self::Decision(_) | Self::Requirement(_) => self.excludes_atom_value(
                &Self::Absent {
                    path: target.clone(),
                },
                true,
            ),
            Self::Not(inner) => {
                matches!(inner.as_ref(), Self::Absent { path } if path == target)
            }
            Self::HasKey { path, key } => {
                // The opaque member name must remain one structural segment.
                let mut guarded = path.clone();
                guarded.push(key.clone());
                &guarded == target
            }
            _ => false,
        }
    }

    pub(crate) fn excludes_atom_value(&self, atom: &Self, value: bool) -> bool {
        if self == atom {
            return !value;
        }
        match self {
            Self::Decision(graph) => graph.excludes_atom_value(atom, value),
            Self::Requirement(graph) => graph.excludes_atom_value(atom, value),
            Self::Not(inner) => inner.as_ref() == atom && value,
            Self::AllOf(parts) => parts
                .iter()
                .any(|part| part.excludes_atom_value(atom, value)),
            Self::AnyOf(parts) => parts
                .iter()
                .all(|part| part.excludes_atom_value(atom, value)),
            Self::HasKey { .. } => {
                matches!(atom, Self::Absent { path } if value && self.is_self_presence_for(path))
            }
            Self::Truthy { .. }
            | Self::With { .. }
            | Self::Eq { .. }
            | Self::NotEq { .. }
            | Self::Absent { .. }
            | Self::TypeIs { .. }
            | Self::MatchesPattern { .. }
            | Self::MatchesValue { .. }
            | Self::CollectionPattern { .. }
            | Self::IntGt { .. }
            | Self::IntLt { .. }
            | Self::ContainsMemberEquals { .. }
            | Self::ContainsTruthyMember { .. }
            | Self::ContainsEquals { .. }
            | Self::AtMostOneMember { .. }
            | Self::MinMembers { .. }
            | Self::Validity(_) => false,
        }
    }

    /// Reconstructs the exact Boolean predicate represented by this schema guard.
    #[must_use]
    pub fn predicate(&self) -> Predicate {
        self.shared_predicate(&mut ahash::AHashMap::new())
    }

    pub(crate) fn shared_predicate(
        &self,
        projected: &mut ahash::AHashMap<GuardIdentity, Predicate>,
    ) -> Predicate {
        let key = self.guard_identity();
        if let Some(predicate) = projected.get(&key) {
            return predicate.clone();
        }
        let predicate = match self {
            Self::Truthy { path } => Predicate::from(Guard::Truthy { path: path.clone() }),
            Self::With { path } => Predicate::from(Guard::With { path: path.clone() }),
            Self::Eq { path, value } => Predicate::from(Guard::Eq {
                path: path.clone(),
                value: value.clone(),
            }),
            Self::NotEq { path, value } => Predicate::from(Guard::NotEq {
                path: path.clone(),
                value: value.clone(),
            }),
            Self::Absent { path } => Predicate::from(Guard::Absent { path: path.clone() }),
            Self::TypeIs { path, schema_type } => Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: schema_type.clone(),
            }),
            Self::MatchesPattern { path, pattern } => Predicate::from(Guard::MatchesPattern {
                path: path.clone(),
                pattern: pattern.clone(),
                templated: false,
            }),
            Self::MatchesValue { path, pattern } => Predicate::from(Guard::MatchesValue {
                path: path.clone(),
                pattern: Arc::clone(pattern),
            }),
            Self::CollectionPattern {
                path,
                domain,
                quantifier,
                pattern,
            } => Predicate::from(Guard::CollectionPattern {
                path: path.clone(),
                domain: *domain,
                quantifier: *quantifier,
                pattern: pattern.clone(),
            }),
            Self::IntGt { path, bound } => Predicate::from(Guard::IntGt {
                path: path.clone(),
                bound: *bound,
            }),
            Self::IntLt { path, bound } => Predicate::from(Guard::IntLt {
                path: path.clone(),
                bound: *bound,
            }),
            Self::HasKey { path, key } => Predicate::from(Guard::HasKey {
                path: path.clone(),
                key: key.clone(),
            }),
            Self::ContainsMemberEquals {
                path,
                member,
                value,
            } => Predicate::from(Guard::ContainsMemberEquals {
                path: path.clone(),
                member: member.clone(),
                value: value.clone(),
            }),
            Self::ContainsTruthyMember { path, member } => {
                Predicate::from(Guard::ContainsTruthyMember {
                    path: path.clone(),
                    member: member.clone(),
                })
            }
            Self::ContainsEquals { path, value } => Predicate::from(Guard::ContainsEquals {
                path: path.clone(),
                value: value.clone(),
            }),
            Self::AtMostOneMember { path } => {
                Predicate::from(Guard::AtMostOneMember { path: path.clone() })
            }
            Self::MinMembers { path, bound } => Predicate::from(Guard::MinMembers {
                path: path.clone(),
                bound: *bound,
            }),
            Self::Decision(graph) => graph.predicate(),
            Self::Requirement(graph) => graph.predicate(),
            Self::Validity(validity) => Predicate::from(Guard::Validity(validity.clone())),
            Self::Not(inner) => inner.shared_predicate(projected).negated(),
            Self::AllOf(guards) => Predicate::all(
                guards
                    .iter()
                    .map(|guard| guard.shared_predicate(projected))
                    .collect(),
            ),
            Self::AnyOf(guards) => Predicate::Or(
                guards
                    .iter()
                    .map(|guard| guard.shared_predicate(projected))
                    .collect(),
            ),
        };
        projected.insert(key, predicate.clone());
        predicate
    }
}

/// Remembers the canonical form of each immutable subtree visited in this pass.
#[derive(Default)]
struct GuardCanonicalization {
    negations: ahash::AHashMap<usize, CanonicalGuardTree<ConditionalGuard>>,
    junctions: ahash::AHashMap<usize, CanonicalGuardTree<Vec<ConditionalGuard>>>,
}

struct CanonicalGuardTree<T> {
    // Keep the address alive even when its parent is replaced.
    _source: Arc<T>,
    replacement: Option<Arc<T>>,
}

impl GuardCanonicalization {
    fn replacement(&mut self, guard: &ConditionalGuard) -> Option<ConditionalGuard> {
        match guard {
            ConditionalGuard::Not(inner) => {
                let key = Arc::as_ptr(inner).addr();
                if let Some(tree) = self.negations.get(&key) {
                    return tree.replacement.clone().map(ConditionalGuard::Not);
                }
                let replacement = self.replacement(inner).map(Arc::new);
                self.negations.insert(
                    key,
                    CanonicalGuardTree {
                        _source: Arc::clone(inner),
                        replacement: replacement.clone(),
                    },
                );
                replacement.map(ConditionalGuard::Not)
            }
            ConditionalGuard::AllOf(guards) | ConditionalGuard::AnyOf(guards) => {
                let key = Arc::as_ptr(guards).addr();
                let replacement = if let Some(tree) = self.junctions.get(&key) {
                    tree.replacement.clone()
                } else {
                    let replacement = self.junction_replacement(guards).map(Arc::new);
                    self.junctions.insert(
                        key,
                        CanonicalGuardTree {
                            _source: Arc::clone(guards),
                            replacement: replacement.clone(),
                        },
                    );
                    replacement
                };
                replacement.map(|guards| {
                    if matches!(guard, ConditionalGuard::AllOf(_)) {
                        ConditionalGuard::AllOf(guards)
                    } else {
                        ConditionalGuard::AnyOf(guards)
                    }
                })
            }
            _ => None,
        }
    }

    fn junction_replacement(
        &mut self,
        guards: &[ConditionalGuard],
    ) -> Option<Vec<ConditionalGuard>> {
        let mut replacement: Option<Vec<_>> = None;
        for (index, guard) in guards.iter().enumerate() {
            if let Some(guard) = self.replacement(guard) {
                let replacement = replacement.get_or_insert_with(|| guards.to_vec());
                *replacement.get_mut(index)? = guard;
            }
        }
        if replacement.is_none() && guards.is_sorted_by(|left, right| left < right) {
            return None;
        }
        let mut replacement = replacement.unwrap_or_else(|| guards.to_vec());
        replacement.sort();
        replacement.dedup();
        Some(replacement)
    }
}

impl TryFrom<&Guard> for ConditionalGuard {
    type Error = ();

    #[expect(
        clippy::too_many_lines,
        reason = "keep the exhaustive Guard-to-ConditionalGuard mapping together"
    )]
    fn try_from(guard: &Guard) -> Result<Self, Self::Error> {
        Ok(match guard {
            Guard::Truthy { path } => Self::Truthy { path: path.clone() },
            Guard::Not { path } => Self::Not(Arc::new(Self::Truthy { path: path.clone() })),
            Guard::Eq { path, value } => Self::Eq {
                path: path.clone(),
                value: value.clone(),
            },
            Guard::NotEq { path, value } => Self::NotEq {
                path: path.clone(),
                value: value.clone(),
            },
            Guard::Absent { path } => Self::Absent { path: path.clone() },
            Guard::MatchesPattern {
                path,
                pattern,
                templated: false,
            } => Self::MatchesPattern {
                path: path.clone(),
                pattern: pattern.clone(),
            },
            Guard::NotMatchesPattern { path, pattern } => Self::AllOf(
                vec![
                    Self::TypeIs {
                        path: path.clone(),
                        schema_type: "string".to_owned(),
                    },
                    Self::Not(Arc::new(Self::MatchesPattern {
                        path: path.clone(),
                        pattern: pattern.clone(),
                    })),
                ]
                .into(),
            ),
            Guard::MatchesValue { path, pattern } => Self::MatchesValue {
                path: path.clone(),
                pattern: Arc::clone(pattern),
            },
            Guard::CollectionPattern {
                path,
                domain,
                quantifier,
                pattern,
            } => Self::CollectionPattern {
                path: path.clone(),
                domain: *domain,
                quantifier: *quantifier,
                pattern: pattern.clone(),
            },
            Guard::Or { paths } => Self::AnyOf(
                paths
                    .iter()
                    .map(|path| Self::Truthy { path: path.clone() })
                    .collect::<Vec<_>>()
                    .into(),
            ),
            Guard::AnyOf { alternatives } => Self::AnyOf(
                alternatives
                    .iter()
                    .map(|guards| Self::conjunction(guards))
                    .collect::<Result<Vec<_>, _>>()?
                    .into(),
            ),
            Guard::With { path } => Self::With { path: path.clone() },
            Guard::TypeIs { path, schema_type } => Self::TypeIs {
                path: path.clone(),
                schema_type: schema_type.clone(),
            },
            Guard::NotTypeIs { path, schema_type } => Self::Not(Arc::new(Self::TypeIs {
                path: path.clone(),
                schema_type: schema_type.clone(),
            })),
            Guard::IntGt { path, bound } => Self::IntGt {
                path: path.clone(),
                bound: *bound,
            },
            Guard::IntLt { path, bound } => Self::IntLt {
                path: path.clone(),
                bound: *bound,
            },
            Guard::AtMostOneMember { path } => Self::AtMostOneMember { path: path.clone() },
            Guard::MinMembers { path, bound } => Self::MinMembers {
                path: path.clone(),
                bound: *bound,
            },
            Guard::HasKey { path, key } => Self::HasKey {
                path: path.clone(),
                key: key.clone(),
            },
            Guard::NotHasKey { path, key } => Self::Not(Arc::new(Self::HasKey {
                path: path.clone(),
                key: key.clone(),
            })),
            Guard::ContainsEquals { path, value } => Self::ContainsEquals {
                path: path.clone(),
                value: value.clone(),
            },
            Guard::ContainsMemberEquals {
                path,
                member,
                value,
            } => Self::ContainsMemberEquals {
                path: path.clone(),
                member: member.clone(),
                value: value.clone(),
            },
            Guard::ContainsTruthyMember { path, member } => Self::ContainsTruthyMember {
                path: path.clone(),
                member: member.clone(),
            },
            Guard::MatchesPattern {
                templated: true, ..
            }
            | Guard::RangeKeyPrefix { .. }
            | Guard::RangeKeyEquals { .. }
            | Guard::RangeKeyMatches { .. }
            | Guard::Range { .. }
            | Guard::Default { .. } => return Err(()),
            Guard::Validity(validity) => Self::Validity(validity.clone()),
        })
    }
}

impl ConditionalGuard {
    /// Returns every values path referenced by this guard tree.
    #[must_use]
    pub fn value_paths(&self) -> BTreeSet<ValuesPath> {
        match self {
            Self::Truthy { path }
            | Self::With { path }
            | Self::Eq { path, .. }
            | Self::NotEq { path, .. }
            | Self::Absent { path }
            | Self::TypeIs { path, .. }
            | Self::MatchesPattern { path, .. }
            | Self::MatchesValue { path, pattern: _ }
            | Self::CollectionPattern {
                path,
                domain: _,
                quantifier: _,
                pattern: _,
            }
            | Self::IntGt { path, .. }
            | Self::IntLt { path, .. }
            | Self::HasKey { path, .. }
            | Self::ContainsMemberEquals { path, .. }
            | Self::ContainsTruthyMember { path, .. }
            | Self::ContainsEquals { path, .. }
            | Self::AtMostOneMember { path }
            | Self::MinMembers { path, .. } => BTreeSet::from([path.clone()]),
            Self::Validity(_) => BTreeSet::new(),
            Self::Decision(graph) => graph.value_paths(),
            Self::Requirement(graph) => graph.value_paths(),
            Self::Not(_) | Self::AllOf(_) | Self::AnyOf(_) => {
                let mut paths = BTreeSet::new();
                self.collect_value_paths(&mut paths, &mut ahash::AHashSet::new());
                paths
            }
        }
    }

    /// Rewrite the values paths carried by this guard (and every nested
    /// guard).
    #[must_use]
    pub fn map_value_paths<F>(self, map: &mut F) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        self.map_value_paths_changed(map, None).0
    }

    /// Rewrites the paths, sharing what `mapped` already holds when the mapping is deterministic.
    #[must_use]
    pub(crate) fn map_value_paths_changed<F>(
        self,
        map: &mut F,
        mut mapped: Option<&mut crate::PathMapping>,
    ) -> (Self, bool)
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let identity = self.guard_identity();
        if matches!(identity, GuardIdentity::Slot(_)) {
            return self.rewrite_value_paths(map, mapped);
        }
        if let Some((_, rewritten)) = mapped
            .as_deref()
            .and_then(|mapped| mapped.guards.get(&identity))
        {
            return (rewritten.clone(), rewritten.guard_identity() != identity);
        }
        let original = self.clone();
        let (rewritten, changed) = self.rewrite_value_paths(map, mapped.as_deref_mut());
        if let Some(mapped) = mapped {
            mapped
                .guards
                .insert(identity, (original, rewritten.clone()));
        }
        (rewritten, changed)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keeping the exhaustive path rewrite in one match makes variant coverage auditable"
    )]
    fn rewrite_value_paths<F>(
        self,
        map: &mut F,
        mapped: Option<&mut crate::PathMapping>,
    ) -> (Self, bool)
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        use crate::guard::map_values_path_changed;

        match self {
            Self::Truthy { path } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::Truthy { path }, changed)
            }
            Self::With { path } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::With { path }, changed)
            }
            Self::Eq { path, value } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::Eq { path, value }, changed)
            }
            Self::NotEq { path, value } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::NotEq { path, value }, changed)
            }
            Self::Absent { path } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::Absent { path }, changed)
            }
            Self::TypeIs { path, schema_type } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::TypeIs { path, schema_type }, changed)
            }
            Self::MatchesPattern { path, pattern } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::MatchesPattern { path, pattern }, changed)
            }
            Self::MatchesValue { path, pattern } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::MatchesValue { path, pattern }, changed)
            }
            Self::CollectionPattern {
                path,
                domain,
                quantifier,
                pattern,
            } => {
                let (path, changed) = map_values_path_changed(path, map);
                (
                    Self::CollectionPattern {
                        path,
                        domain,
                        quantifier,
                        pattern,
                    },
                    changed,
                )
            }
            Self::IntGt { path, bound } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::IntGt { path, bound }, changed)
            }
            Self::IntLt { path, bound } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::IntLt { path, bound }, changed)
            }
            Self::HasKey { path, key } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::HasKey { path, key }, changed)
            }
            Self::ContainsMemberEquals {
                path,
                member,
                value,
            } => {
                let (path, changed) = map_values_path_changed(path, map);
                (
                    Self::ContainsMemberEquals {
                        path,
                        member,
                        value,
                    },
                    changed,
                )
            }
            Self::ContainsTruthyMember { path, member } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::ContainsTruthyMember { path, member }, changed)
            }
            Self::ContainsEquals { path, value } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::ContainsEquals { path, value }, changed)
            }
            Self::AtMostOneMember { path } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::AtMostOneMember { path }, changed)
            }
            Self::MinMembers { path, bound } => {
                let (path, changed) = map_values_path_changed(path, map);
                (Self::MinMembers { path, bound }, changed)
            }
            Self::Decision(graph) => match graph.map_value_paths_if_changed(map, mapped) {
                Some(graph) => (Self::Decision(Arc::new(graph)), true),
                None => (Self::Decision(graph), false),
            },
            Self::Requirement(graph) => {
                let (graph, changed) = graph.map_value_paths_changed(map, mapped);
                (Self::Requirement(graph), changed)
            }
            Self::Validity(validity) => {
                let (validity, changed) = validity.map_value_paths_changed(map, mapped);
                (Self::Validity(validity), changed)
            }
            Self::Not(inner) => {
                let (guard, changed) = inner.as_ref().clone().map_value_paths_changed(map, mapped);
                if changed {
                    (Self::Not(Arc::new(guard)), true)
                } else {
                    (Self::Not(inner), false)
                }
            }
            Self::AllOf(guards) => {
                let (guards, changed) = map_guard_arc_vec_changed(guards, map, mapped);
                (Self::AllOf(guards), changed)
            }
            Self::AnyOf(guards) => {
                let (guards, changed) = map_guard_arc_vec_changed(guards, map, mapped);
                (Self::AnyOf(guards), changed)
            }
        }
    }

    pub(crate) fn collect_value_paths(
        &self,
        paths: &mut BTreeSet<ValuesPath>,
        visited: &mut ahash::AHashSet<GuardIdentity>,
    ) {
        match self {
            Self::Truthy { path }
            | Self::With { path }
            | Self::Eq { path, .. }
            | Self::NotEq { path, .. }
            | Self::Absent { path }
            | Self::TypeIs { path, .. }
            | Self::MatchesPattern { path, .. }
            | Self::MatchesValue { path, pattern: _ }
            | Self::CollectionPattern {
                path,
                domain: _,
                quantifier: _,
                pattern: _,
            }
            | Self::IntGt { path, .. }
            | Self::IntLt { path, .. }
            | Self::HasKey { path, .. }
            | Self::ContainsMemberEquals { path, .. }
            | Self::ContainsTruthyMember { path, .. }
            | Self::ContainsEquals { path, .. }
            | Self::AtMostOneMember { path }
            | Self::MinMembers { path, .. } => {
                paths.insert(path.clone());
            }
            Self::Validity(_) => {}
            Self::Decision(graph) => {
                if visited.insert(self.guard_identity()) {
                    for decision in graph.decisions() {
                        decision.test.collect_value_paths(paths, visited);
                    }
                }
            }
            Self::Requirement(graph) => {
                if visited.insert(self.guard_identity()) {
                    for test in graph.guards() {
                        test.collect_value_paths(paths, visited);
                    }
                }
            }
            Self::Not(inner) => {
                if visited.insert(self.guard_identity()) {
                    inner.collect_value_paths(paths, visited);
                }
            }
            Self::AllOf(guards) | Self::AnyOf(guards) => {
                if visited.insert(self.guard_identity()) {
                    for guard in guards.iter() {
                        guard.collect_value_paths(paths, visited);
                    }
                }
            }
        }
    }

    fn guard_identity(&self) -> GuardIdentity {
        match self {
            Self::Decision(graph) => GuardIdentity::Decision(Arc::as_ptr(graph).addr()),
            Self::Requirement(graph) => GuardIdentity::Requirement(graph.arena_id(), graph.root()),
            Self::Not(inner) => GuardIdentity::Not(Arc::as_ptr(inner).addr()),
            Self::AllOf(guards) => GuardIdentity::AllOf(Arc::as_ptr(guards).addr()),
            Self::AnyOf(guards) => GuardIdentity::AnyOf(Arc::as_ptr(guards).addr()),
            _ => GuardIdentity::Slot(std::ptr::from_ref(self).addr()),
        }
    }
}

fn map_guard_arc_vec_changed<F>(
    guards: Arc<Vec<ConditionalGuard>>,
    map: &mut F,
    mut mapped: Option<&mut crate::PathMapping>,
) -> (Arc<Vec<ConditionalGuard>>, bool)
where
    F: FnMut(ValuesPath) -> ValuesPath,
{
    let mut rewritten: Option<Vec<ConditionalGuard>> = None;
    for (index, guard) in guards.iter().enumerate() {
        let (guard, changed) = guard
            .clone()
            .map_value_paths_changed(map, mapped.as_deref_mut());
        if changed {
            let vec = rewritten.get_or_insert_with(|| {
                let mut prefix = Vec::with_capacity(guards.len());
                if let Some(unchanged) = guards.get(..index) {
                    prefix.extend(unchanged.iter().cloned());
                }
                prefix
            });
            vec.push(guard);
        } else if let Some(vec) = &mut rewritten {
            vec.push(guard);
        }
    }
    match rewritten {
        Some(items) => (Arc::new(items), true),
        None => (guards, false),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum GuardIdentity {
    Decision(usize),
    Requirement(usize, usize),
    Not(usize),
    AllOf(usize),
    AnyOf(usize),
    Slot(usize),
}

/// Semantic source of one conditional evidence branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConditionalOverlayFlavor {
    /// Evidence selected by ordinary values control flow.
    Ordinary,
    /// Evidence tied to one producer-known Kubernetes kind alternative.
    KindBranch,
}

/// Conditionally-scoped values path whose schema can be lowered under a
/// values-decidable guard set.
///
/// Multiple entries in `guards` mean conjunction: all guards in the set must
/// hold for the overlay to apply.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConditionalPathOverlay {
    /// Conjoined conditions that select this overlay.
    pub guards: Vec<ConditionalGuard>,
    /// Schema evidence that applies while the guards hold.
    pub evidence: ConditionalOverlayEvidence,
    /// Keep the unconditional/base schema for this path alongside the guarded
    /// overlay because the contract also observed an unguarded use.
    pub preserve_base_schema: bool,
    /// Semantic origin of the conditional evidence.
    pub flavor: ConditionalOverlayFlavor,
}

impl ConditionalPathOverlay {
    /// Creates an overlay with its guard conjunction in canonical order.
    #[must_use]
    pub fn new(
        mut guards: Vec<ConditionalGuard>,
        evidence: ConditionalOverlayEvidence,
        preserve_base_schema: bool,
        flavor: ConditionalOverlayFlavor,
    ) -> Self {
        ConditionalGuard::canonicalize_conjunction(&mut guards);
        Self {
            guards,
            evidence,
            preserve_base_schema,
            flavor,
        }
    }

    /// Adds one guard while preserving the canonical conjunction order.
    pub fn insert_guard(&mut self, mut guard: ConditionalGuard) {
        guard.canonicalize_nested();
        if let Err(index) = self.guards.binary_search(&guard) {
            self.guards.insert(index, guard);
        }
    }
}

/// Branch-local evidence for one conditional schema overlay.
///
/// The target path is implicit from the enclosing [`ContractPathSchemaEvidence`]
/// entry that owns the overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConditionalOverlayEvidence {
    /// Behavioral facts observed in the selected branch.
    pub facts: ContractValuePathFacts,
    /// Kubernetes metadata field roles reached in the branch.
    pub metadata_field_kinds: BTreeSet<MetadataFieldKind>,
    /// JSON Schema type names implied by branch-local consumers.
    pub type_hints: BTreeSet<String>,
    /// Resource-schema sinks reached in the selected branch.
    pub provider_schema_uses: Vec<ProviderSchemaUse>,
}

impl ConditionalOverlayEvidence {
    /// Materializes this branch-local evidence as path-local evidence.
    #[must_use]
    pub fn as_path_evidence(&self) -> ContractPathSchemaEvidence {
        ContractPathSchemaEvidence {
            is_referenced_value_path: true,
            facts: self.facts,
            guard_predicates: Vec::new(),
            metadata_field_kinds: self.metadata_field_kinds.clone(),
            type_hints: self.type_hints.clone(),
            guarded_type_hints: BTreeSet::new(),
            fallback_type_hints: BTreeSet::new(),
            provider_schema_uses: self.provider_schema_uses.clone(),
            requiredness: ContractRequirednessEvidence::default(),
            conditional_overlays: Vec::new(),
            requirement_implications: Vec::new(),
            opaque_consumption_guards: None,
            has_unlowerable_serialized_use: false,
        }
    }
}

/// Kubernetes `metadata.*` field shape referenced by a values path.
///
/// The contract layer records the field category structurally from the
/// rendered document path. JSON Schema lowering remains a generator policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MetadataFieldKind {
    /// `metadata.labels` and `metadata.annotations`.
    StringMap,
    /// `metadata.name`.
    Name,
    /// `metadata.namespace`.
    Namespace,
}

/// All schema-lowering evidence for one values path.
///
/// The contract layer owns this view so downstream generation can consume one
/// path-local static-analysis fact instead of reassembling meaning from
/// several parallel maps.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractPathSchemaEvidence {
    /// Whether template analysis directly referenced this path.
    pub is_referenced_value_path: bool,
    /// Aggregate behavioral facts observed for the path.
    pub facts: ContractValuePathFacts,
    /// Tests of the path in the guards of rows. They tell arms apart and demand nothing, so they may
    /// widen the path's typing and never supply it.
    pub guard_predicates: Vec<ConditionalGuard>,
    /// Kubernetes metadata field roles reached from the path.
    pub metadata_field_kinds: BTreeSet<MetadataFieldKind>,
    /// Unconditional JSON Schema type hints.
    pub type_hints: BTreeSet<String>,
    /// Hints observed only under branch predicates. At the path level these
    /// may only WIDEN (add accepted alternatives to an otherwise-typed
    /// base): `allOf` branches can narrow but never re-widen a base, so a
    /// branch-scoped domain alternative must surface here.
    pub guarded_type_hints: BTreeSet<String>,
    /// Hints from literal `default`/`coalesce` fallbacks. The selection call
    /// never consumes the raw value — every Helm-empty input takes the
    /// fallback — so these type only the truthy arm and base lowering must
    /// keep the whole Helm-falsy set open beside them.
    pub fallback_type_hints: BTreeSet<String>,
    /// Resource-schema sinks that consume the path.
    pub provider_schema_uses: Vec<ProviderSchemaUse>,
    /// Facts used by optional required-property inference.
    pub requiredness: ContractRequirednessEvidence,
    /// Branch-local evidence keyed by values-decidable guards.
    pub conditional_overlays: Vec<ConditionalPathOverlay>,
    /// Runtime-hard requirements that must hold wherever their outer guards
    /// do. They may come from an explicit abort path or another producer that
    /// proves the same rendering requirement, so lowering must not let weaker
    /// evidence suppress them.
    pub requirement_implications: Vec<ContractRequirementImplication>,
    /// Positive opaque consumptions at this exact input path. An empty
    /// recorded set means export exhausted its budget and asserts no policy.
    pub opaque_consumption_guards: Option<Vec<GuardConjunction>>,
    /// A serialized use whose guard could not be encoded.
    ///
    /// It withholds declared-default typing without owning descendant contracts.
    pub has_unlowerable_serialized_use: bool,
}

/// A chart-wide default subtree merged into an effective `.Values` subtree.
///
/// The target remains user-overridable; the source supplies only keys absent
/// from the target, matching `mustMergeOverwrite SOURCE TARGET` before the
/// result replaces a root or nested `Values` object.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValuesDefaultSource {
    /// Effective values subtree receiving defaults, with an empty path denoting `.Values`.
    pub target_path: crate::ValuesPath,
    /// Chart values subtree supplying defaults.
    pub source_path: crate::ValuesPath,
}

/// A chart-wide default source that executes only in one activation branch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuardedValuesDefaultSource {
    /// Chart activation conditions under which the runtime merge executes.
    pub outer_guards: Vec<ConditionalGuard>,
    /// Target/source pair applied while the guards hold.
    pub source: ValuesDefaultSource,
}

/// One guarded runtime requirement on a values path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractRequirementImplication {
    /// Conditions outside the requirement; empty means it binds the path
    /// unconditionally.
    pub outer_guards: GuardConjunction,
    /// The runtime value affected by the requirement.
    pub target: ContractRequirementTarget,
    /// Conjunction of requirements the affected value must satisfy.
    pub requirements: Vec<FailValueRequirement>,
}

impl ContractRequirementImplication {
    /// Creates an implication with both conjunctions in canonical order.
    #[must_use]
    pub fn new(
        outer_guards: Vec<ConditionalGuard>,
        target: ContractRequirementTarget,
        requirements: Vec<FailValueRequirement>,
    ) -> Self {
        Self::from_conjunction(outer_guards.into(), target, requirements)
    }

    /// Canonicalizes both conjunctions while retaining shared guard storage.
    #[must_use]
    pub fn from_conjunction(
        mut outer_guards: GuardConjunction,
        target: ContractRequirementTarget,
        mut requirements: Vec<FailValueRequirement>,
    ) -> Self {
        outer_guards.canonicalize();
        requirements.sort();
        requirements.dedup();
        Self {
            outer_guards,
            target,
            requirements,
        }
    }
}

/// Runtime value within a values-path contract that must satisfy a requirement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContractRequirementTarget {
    /// The values path itself.
    Value,
    /// Every value produced by ranging the path.
    ///
    /// `allow_integer` describes the range header's own integer lane. It is
    /// false for a two-variable range, even when the member requirement would
    /// otherwise accept integer values.
    Members {
        /// Whether Helm's integer-count range form remains accepted.
        allow_integer: bool,
    },
    /// Every ranged member except named object entries supplied by a deeper
    /// values layer. Array members and newly added object entries still bind.
    MembersExceptKeys {
        /// Object keys whose member requirement is satisfied after values
        /// layering even when the parent layer omits the required leaf.
        keys: BTreeSet<String>,
        /// Whether Helm's integer-count range form remains accepted.
        allow_integer: bool,
    },
    /// Values of object entries whose keys start with the literal prefix.
    /// Empty arrays and null remain valid because they execute no range body.
    MembersMatchingPrefix {
        /// Literal key prefix selecting affected object entries.
        prefix: String,
    },
    /// Each ranged member whose literal sibling equals `value` must satisfy
    /// the requirements at `target_path`, both relative to that member.
    MembersWhereEquals {
        /// Relative member path used as the selector.
        guard_path: Vec<String>,
        /// Literal required at the selector path.
        value: GuardValue,
        /// Relative member path constrained by the requirement.
        target_path: Vec<String>,
    },
    /// Every ranged member must CONTAIN `target_path` and its value there
    /// must satisfy the requirements — an unconditional per-member field
    /// read by a strict consumer (`tpl $member.url` fails on a missing or
    /// non-string field). `allow_integer` mirrors [`Self::Members`].
    MembersAt {
        /// Relative member path that must exist.
        target_path: Vec<String>,
        /// Whether Helm's integer-count range form remains accepted.
        allow_integer: bool,
    },
    /// A requirement reached under a condition on an individual range member.
    MembersAtWhere {
        /// Condition evaluated relative to this member.
        guard: ConditionalGuard,
        /// Relative member path the requirements constrain; empty when they
        /// constrain the selected member itself.
        target_path: Vec<String>,
        /// Whether Helm's integer-count range form remains accepted.
        allow_integer: bool,
    },
    /// Every key produced by ranging the path.
    Keys,
}

/// A regular expression carried by a contract requirement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RequirementPattern {
    /// A pattern with the semantics of Go's regexp engine.
    Go(String),
    /// A pattern already expressed in the schema's ECMA-262 dialect.
    Ecma(String),
}

impl RequirementPattern {
    /// Returns the schema spelling. Unknown Go syntax has no proved spelling.
    #[must_use]
    pub fn ecma_pattern(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Go(pattern) => crate::re2_to_ecma_pattern(pattern).map(Cow::Owned),
            Self::Ecma(pattern) => Some(Cow::Borrowed(pattern)),
        }
    }
}

/// One requirement a `fail` branch imposes on an affected value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FailValueRequirement {
    /// The value must be of this JSON Schema type.
    SchemaType(String),
    /// The consumer receives the element at this ordinal of an array.
    AtIndex {
        /// Zero-based index read by the template.
        index: usize,
        /// Domain required of that element when present.
        requirement: Box<Self>,
    },
    /// The domain of a field selected from this value, when it exists.
    AtField {
        /// Literal key selected by the template.
        key: String,
        /// Domain required of the selected value.
        requirement: Box<Self>,
    },
    /// The value must be of this JSON Schema type EVEN WHEN NULL: the
    /// consumer type-asserts before any nil check (Sprig `dig` subjects),
    /// so an explicit null aborts while structural absence stays open
    /// through the arm's properties anchoring.
    SchemaTypeEvenNull(String),
    /// The value must be of this JSON Schema type only when Helm-truthy:
    /// every falsy spelling escapes through the consumer's own truthiness
    /// selection (a ranged ACL member's `default ""` password reaching
    /// `sha256sum` behind `if $password`).
    TruthyImpliesSchemaType(String),
    /// The value must be Helm-truthy (sealed-secrets aborts on any falsy
    /// `privateKeyAnnotations` member, including the empty string).
    HelmTruthy,
    /// The value must be Helm-FALSY — the negation of a member's own
    /// truthiness test inside a compound ranged terminal: the fail fires
    /// only for truthy members, so falsiness is one escape alternative
    /// (traefik's `if $config` gate around the http3-without-tls abort).
    HelmFalsy,
    /// The value's field at `path`, when present, must be Helm-FALSY: the
    /// failing test fired on the field's truthiness (oauth2-proxy aborts
    /// when a legacy `extraPaths[].backend.serviceName` is set under the
    /// `networking.k8s.io/v1` Ingress api).
    FieldHelmFalsy {
        /// Relative field path constrained to Helm-falsy values.
        path: Vec<String>,
    },
    /// The value must be an object whose field at `path` is present and
    /// equals the literal: the failing test's negation held an equality on
    /// the field (traefik's `eq $plugin.type "hostPath"` dispatch arm; Go's
    /// `eq` aborts on a nil operand, so presence rides along).
    FieldEquals {
        /// Relative field path compared with the literal.
        path: Vec<String>,
        /// Literal required at the field path.
        value: GuardValue,
    },
    /// The value must be an object whose field at `path` is present and
    /// non-null: a ranged member's leaf renders into a provider-REQUIRED
    /// resource field, where a missing or null source emits an explicit
    /// null the provider rejects (promtail's extra Service `port`).
    FieldPresentNotNull {
        /// Relative field path that must contain a non-null value.
        path: Vec<String>,
    },
    /// The value must be an object whose field at `path` is present and
    /// Helm-truthy — the positive mirror of [`Self::FieldHelmFalsy`], used
    /// as the ESCAPE alternative when a member-scoped branch guard selects
    /// another render for truthy fields (promtail's `service` arm renders
    /// its own port instead of `containerPort`).
    FieldHelmTruthy {
        /// Relative field path constrained to Helm-truthy values.
        path: Vec<String>,
    },
    /// At least one alternative (each a conjunction of requirements) must
    /// hold. A `fail` whose test conjoins several member conditions negates
    /// to the DISJUNCTION of their negations — traefik's local plugins
    /// render with a truthy `type` OR a legacy truthy `hostPath`, and
    /// conjoining those requirements rejected both documented shapes.
    AnyOf(Vec<Vec<FailValueRequirement>>),
    /// Applies a requirement when an exact condition holds on the ranged member.
    When {
        /// Paths are relative to the member.
        guard: ConditionalGuard,
        /// The requirement on that member.
        requirement: Box<FailValueRequirement>,
    },
    /// The value must not equal this literal (cilium forbids ranged
    /// `extraEnv` names colliding with its own backoff variables).
    NotEquals(GuardValue),
    /// The value's field at `path`, when present, must differ from the
    /// literal — the negation of a member-field equality test. Absent and
    /// null fields differ from every literal (Helm's `eq` compares `nil`
    /// without aborting), so no presence requirement rides along
    /// (traefik's HTTPS-protocol listeners must carry `certificateRefs`;
    /// non-HTTPS listeners escape through this arm).
    FieldNotEquals {
        /// Relative field path compared with the literal.
        path: Vec<String>,
        /// Literal excluded at the field path.
        value: GuardValue,
    },
    /// The value must NOT be of this JSON Schema type.
    NotSchemaType(String),
    /// The value must be an object containing this member.
    HasMember(String),
    /// The value must be an object containing this member EVEN when the
    /// chart's own defaults supply it: the consumer aborts on an absent
    /// subject (a nil `dig` dict), and under coalesced-document semantics
    /// the member is absent exactly when a user null-deletes it — the
    /// state the requirement must reject. Exempt from the
    /// default-supplied `required` relaxation that render-grade presence
    /// claims get.
    HasMemberEvenDefaulted(String),
    /// The value must be a string matching this regular expression
    /// (`regexMatch` type-asserts a string subject, so string-ness rides
    /// along).
    MatchesPattern {
        /// Regular expression the string must match.
        pattern: RequirementPattern,
        /// Whether the pattern originated from a templated expression.
        templated: bool,
    },
    /// The value must be a string NOT matching this regular expression —
    /// the failing test fired on matches, and its `regexMatch` still
    /// type-asserts a string subject (traefik's uppercase key gate).
    NotMatchesPattern {
        /// Regular expression the string must not match.
        pattern: RequirementPattern,
    },
    /// The value must be a string whose length lies inside the window — a
    /// provider key slot's `minLength`/`maxLength` projected onto a ranged
    /// collection's keys (traefik's Gateway listener names).
    StringLengthBounds {
        /// Inclusive minimum length, when one is known.
        min: Option<u64>,
        /// Inclusive maximum length, when one is known.
        max: Option<u64>,
    },
    /// The value HOSTS literal member reads: it must be an object — or one
    /// of the kinds the chart's own type dispatch provably handles before
    /// the reads run (nack converts the string image form with `set`).
    MemberHost {
        /// Non-object JSON kinds explicitly handled by chart dispatch.
        handled_kinds: Vec<String>,
        /// Whether this arm belongs to the exact, complete access domain.
        /// A sound-subset arm may reject states where navigation certainly
        /// executes, but it must not decide ownership of the path's base.
        complete_domain: bool,
    },
    /// The value must match this exact structural JSON pattern (e.g. parser
    /// grammars, transformed lexical preimages, or typed collection items).
    MatchesValue(Arc<ValuePattern>),
    /// The value is iterated by `range`: collections and nil render, and
    /// integer counts iterate when the loop body has no member structure.
    Iterable {
        /// Whether Helm's integer-count range form remains accepted.
        allow_integer: bool,
    },
}

fn value_pattern_exact_encoding_cost(pattern: &ValuePattern, depth: usize) -> Option<usize> {
    let depth = depth.checked_sub(1)?;
    match pattern {
        ValuePattern::Any | ValuePattern::Null | ValuePattern::Scalar => Some(32),
        ValuePattern::IntegerRange { .. } => Some(96),
        ValuePattern::Contained
        | ValuePattern::TemplateActionFree
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringMap => None,
        ValuePattern::String { pattern } => {
            let ecma = crate::re2_to_ecma_pattern(pattern)?;
            crate::compiled_regex(&ecma)?;
            crate::compiled_regex(pattern)?;
            32_usize.checked_add(pattern.len())
        }
        ValuePattern::StringEnum(values) => {
            if values.len() > 256 {
                return None;
            }
            values.iter().try_fold(32_usize, |size, value| {
                size.checked_add(value.len().checked_add(8)?)
            })
        }
        ValuePattern::Array { prefix, items } => {
            if prefix.len() > 64 {
                return None;
            }
            let mut size = 32_usize;
            for item in prefix {
                size = size.checked_add(value_pattern_exact_encoding_cost(item, depth)?)?;
            }
            if let Some(items) = items {
                size = size.checked_add(value_pattern_exact_encoding_cost(items, depth)?)?;
            }
            Some(size)
        }
        ValuePattern::Object { keys, values } => 32_usize
            .checked_add(value_pattern_exact_encoding_cost(keys, depth)?)?
            .checked_add(value_pattern_exact_encoding_cost(values, depth)?),
        ValuePattern::Field { key, value } => 64_usize
            .checked_add(key.len().checked_mul(2)?)?
            .checked_add(value_pattern_exact_encoding_cost(value, depth)?),
        ValuePattern::Literal(literal) => value_literal_exact_encoding_cost(literal, depth),
        ValuePattern::Not(inner) | ValuePattern::Contains(inner) => {
            32_usize.checked_add(value_pattern_exact_encoding_cost(inner, depth)?)
        }
        ValuePattern::AllOf(parts) | ValuePattern::AnyOf(parts) => {
            if parts.len() > 64 {
                return None;
            }
            parts.iter().try_fold(32_usize, |size, part| {
                size.checked_add(value_pattern_exact_encoding_cost(part, depth)?)
            })
        }
    }
}

fn value_literal_exact_encoding_cost(literal: &crate::ValueLiteral, depth: usize) -> Option<usize> {
    let depth = depth.checked_sub(1)?;
    match literal {
        crate::ValueLiteral::Scalar(GuardValue::String(text)) => 16_usize.checked_add(text.len()),
        crate::ValueLiteral::Scalar(GuardValue::Float(text)) => {
            if text.len() > 64 || !text.parse::<f64>().ok()?.is_finite() {
                return None;
            }
            16_usize.checked_add(text.len())
        }
        crate::ValueLiteral::Scalar(
            GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_),
        ) => Some(32),
        crate::ValueLiteral::Array(items) => {
            if items.len() > 64 {
                return None;
            }
            items.iter().try_fold(32_usize, |size, item| {
                size.checked_add(value_literal_exact_encoding_cost(item, depth)?)
            })
        }
        crate::ValueLiteral::Object(fields) => {
            if fields.len() > 64 {
                return None;
            }
            fields.iter().try_fold(32_usize, |size, (key, value)| {
                size.checked_add(key.len().checked_add(8)?)?
                    .checked_add(value_literal_exact_encoding_cost(value, depth)?)
            })
        }
    }
}

impl ContractPathSchemaEvidence {
    /// Whether an executed raw consumer requires a string on every execution.
    #[must_use]
    pub fn has_unconditional_string_requirement(&self) -> bool {
        self.requirement_implications.iter().any(|implication| {
            implication.outer_guards.is_empty()
                && matches!(implication.target, ContractRequirementTarget::Value)
                && implication.requirements.iter().any(|requirement| {
                    matches!(requirement, FailValueRequirement::SchemaTypeEvenNull(kind) if kind == "string")
                })
        })
    }

    /// Whether a runtime collection iteration directly demands this input on every execution.
    #[must_use]
    pub fn has_unconditional_range(&self) -> bool {
        self.requirement_implications.iter().any(|implication| {
            implication.outer_guards.is_empty()
                && matches!(implication.target, ContractRequirementTarget::Value)
                && implication
                    .requirements
                    .iter()
                    .any(|requirement| matches!(requirement, FailValueRequirement::Iterable { .. }))
        })
    }

    /// Whether an executed range may accept Helm's integer input channel.
    #[must_use]
    pub fn may_admit_integer_range(&self) -> bool {
        let mut admits_integer = false;
        for implication in &self.requirement_implications {
            if !matches!(implication.target, ContractRequirementTarget::Value) {
                continue;
            }
            for requirement in &implication.requirements {
                if let FailValueRequirement::Iterable { allow_integer } = requirement {
                    if *allow_integer {
                        admits_integer = true;
                    } else if implication.outer_guards.is_empty() {
                        return false;
                    }
                }
            }
        }
        admits_integer
    }

    /// Reports whether positive, unconditional evidence can make the path required.
    #[must_use]
    pub fn is_required_inference_candidate(&self) -> bool {
        self.requiredness.is_positive_header
            && !self.requiredness.has_default_fallback
            && !self.requiredness.is_conditionally_optional
            && self.facts.has_non_self_guarded_render_use()
    }
}

/// A resource header observed in executed output, independently of value slots.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResourceObservation {
    /// The resource identity recovered from the executed YAML placement.
    pub resource: crate::ResourceRef,
    /// A sufficient condition for emission; an empty conjunction is unconditional.
    /// `None` retains diagnostic evidence without asserting activation.
    pub activation: Option<Vec<ConditionalGuard>>,
}

/// Contract-derived facts consumed by core values-schema generation.
///
/// This is the typed boundary between static template interpretation and JSON
/// Schema lowering. Optional post-passes can ask for their own projections,
/// but core schema generation should consume this artifact rather than
/// re-reading raw contract claims.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContractSchemaSignals {
    observed_resources: BTreeSet<ResourceObservation>,
    schema_evidence_by_value_path: BTreeMap<crate::ValuesPath, ContractPathSchemaEvidence>,
    referenced_value_paths: BTreeSet<crate::ValuesPath>,
    pruned_parent_value_paths: BTreeSet<crate::ValuesPath>,
    unconditionally_omitted_value_paths: BTreeSet<crate::ValuesPath>,
    direct_ranged_value_paths: BTreeSet<crate::ValuesPath>,
    opaque_values_root_paths: BTreeSet<crate::ValuesPath>,
    values_default_sources: BTreeSet<ValuesDefaultSource>,
    guarded_values_default_sources: BTreeSet<GuardedValuesDefaultSource>,
    /// Terminating validator formulas: rendering aborts whenever ALL guards
    /// of one clause hold, so no valid values document may satisfy them
    /// (`fail`/`required` under fully lowerable conditions). An empty clause
    /// is an unconditional termination.
    terminal_clauses: Vec<GuardConjunction>,
}

impl ContractSchemaSignals {
    /// Builds a stable signal set from path evidence and terminal clauses.
    /// Canonicalizes each terminal conjunction without changing clause order or multiplicity.
    #[must_use]
    pub fn new(
        schema_evidence_by_value_path: BTreeMap<crate::ValuesPath, ContractPathSchemaEvidence>,
        terminal_clauses: Vec<Vec<ConditionalGuard>>,
    ) -> Self {
        Self::from_conjunctions(
            schema_evidence_by_value_path,
            terminal_clauses
                .into_iter()
                .map(GuardConjunction::from)
                .collect(),
        )
    }

    /// Builds signals while retaining shared guard storage in terminal clauses.
    ///
    /// Canonicalizes each terminal conjunction without changing clause order or multiplicity.
    #[must_use]
    pub fn from_conjunctions(
        schema_evidence_by_value_path: BTreeMap<crate::ValuesPath, ContractPathSchemaEvidence>,
        mut terminal_clauses: Vec<GuardConjunction>,
    ) -> Self {
        for guards in &mut terminal_clauses {
            guards.canonicalize();
        }
        let referenced_value_paths: BTreeSet<crate::ValuesPath> = schema_evidence_by_value_path
            .iter()
            .filter(|(_, evidence)| evidence.is_referenced_value_path)
            .map(|(path, _)| path.clone())
            .collect();
        let pruned_parent_value_paths = schema_evidence_by_value_path
            .iter()
            .filter(|(_, evidence)| {
                evidence.facts.has_referenced_descendants && !evidence.facts.used_as_fragment
            })
            .map(|(path, _)| path.clone())
            .collect();
        let unconditionally_omitted_value_paths = schema_evidence_by_value_path
            .iter()
            .flat_map(|(path, evidence)| {
                let mut provider_uses = evidence.provider_schema_uses.iter().chain(
                    evidence
                        .conditional_overlays
                        .iter()
                        .flat_map(|overlay| overlay.evidence.provider_schema_uses.iter()),
                );
                let Some(first_use) = provider_uses.next() else {
                    return BTreeSet::new();
                };
                let mut omitted_members = first_use
                    .omitted_members
                    .iter()
                    .filter(|(_, reach)| !matches!(reach, crate::MemberReach::When(_)))
                    .map(|(member, _)| member.clone())
                    .collect::<BTreeSet<_>>();
                for provider_use in provider_uses {
                    omitted_members.retain(|member| {
                        provider_use
                            .omitted_members
                            .get(member)
                            .is_some_and(|reach| !matches!(reach, crate::MemberReach::When(_)))
                    });
                }
                omitted_members
                    .into_iter()
                    .map(|member| {
                        let mut member_path = path.clone();
                        member_path.push(member);
                        member_path
                    })
                    .filter(|member_path| referenced_value_paths.contains(member_path))
                    .collect()
            })
            .collect();
        let direct_ranged_value_paths = schema_evidence_by_value_path
            .iter()
            .filter(|(_, evidence)| evidence.has_unconditional_range())
            .map(|(path, _)| path.clone())
            .collect();
        Self {
            schema_evidence_by_value_path,
            observed_resources: BTreeSet::new(),
            referenced_value_paths,
            pruned_parent_value_paths,
            unconditionally_omitted_value_paths,
            direct_ranged_value_paths,
            opaque_values_root_paths: BTreeSet::new(),
            values_default_sources: BTreeSet::new(),
            guarded_values_default_sources: BTreeSet::new(),
            terminal_clauses,
        }
    }

    /// Attaches potentially emitted resources for diagnostics, independently of value-slot evidence.
    #[must_use]
    pub fn with_observed_resources(
        mut self,
        resources: impl IntoIterator<Item = crate::ResourceRef>,
    ) -> Self {
        self.observed_resources
            .extend(resources.into_iter().map(|resource| ResourceObservation {
                resource,
                activation: None,
            }));
        self
    }

    /// Attaches executed resource observations with their sufficient activation guards.
    #[must_use]
    pub fn with_resource_observations(
        mut self,
        resources: impl IntoIterator<Item = ResourceObservation>,
    ) -> Self {
        self.observed_resources.extend(resources);
        self
    }

    /// Resource observations, including diagnostic-only headers without activation proofs.
    #[must_use]
    pub fn observed_resources(&self) -> &BTreeSet<ResourceObservation> {
        &self.observed_resources
    }

    /// Attaches input regions feeding values-root replacements with unresolved key domains.
    #[must_use]
    pub fn with_opaque_values_root_paths(
        mut self,
        paths: impl IntoIterator<Item = crate::ValuesPath>,
    ) -> Self {
        self.opaque_values_root_paths.extend(paths);
        self
    }

    /// Input containers whose key closure is unknown across an executed values-root replacement.
    #[must_use]
    pub fn opaque_values_root_paths(&self) -> &BTreeSet<crate::ValuesPath> {
        &self.opaque_values_root_paths
    }

    /// Attaches chart subtrees that supply runtime defaults to effective values paths.
    #[must_use]
    pub fn with_values_default_sources(
        mut self,
        sources: impl IntoIterator<Item = ValuesDefaultSource>,
    ) -> Self {
        self.values_default_sources.extend(sources);
        self
    }

    /// Default subtrees applied to effective values before templates consume them.
    #[must_use]
    pub fn values_default_sources(&self) -> &BTreeSet<ValuesDefaultSource> {
        &self.values_default_sources
    }

    /// Attaches runtime default sources scoped by chart activation.
    #[must_use]
    pub fn with_guarded_values_default_sources(
        mut self,
        sources: impl IntoIterator<Item = GuardedValuesDefaultSource>,
    ) -> Self {
        self.guarded_values_default_sources.extend(sources);
        self
    }

    /// Runtime default sources that must not enter unconditional composition.
    #[must_use]
    pub fn guarded_values_default_sources(&self) -> &BTreeSet<GuardedValuesDefaultSource> {
        &self.guarded_values_default_sources
    }

    /// Projects fail-grade contracts on effective-root paths onto their
    /// prefixed spellings for every in-place root overlay
    /// (`mustMergeOverwrite $.Values (index $.Values "pilot")`): a member
    /// the user writes under the prefix overwrites its effective-root twin
    /// before any consumer reads it, so the same abort-grade requirements
    /// bind the prefixed path (istiod's `pilot.env: "oops"` aborts exactly
    /// like `env: "oops"`). Guards about the subject path or its
    /// descendants move to the prefixed spelling; foreign guard paths keep
    /// their root spellings — a bounded reading that assumes cross-path
    /// conditions are supplied at the root, not through the same overlay.
    #[must_use]
    pub fn with_root_overlay_requirement_implications(
        self,
        prefixes: impl IntoIterator<Item = crate::ValuesPath>,
    ) -> Self {
        self.with_guarded_root_overlay_requirement_implications(
            prefixes
                .into_iter()
                .map(|prefix| (Vec::<ConditionalGuard>::new(), prefix)),
        )
    }

    /// Projects abort-grade root-overlay requirements under activation guards.
    #[must_use]
    pub fn with_guarded_root_overlay_requirement_implications(
        self,
        overlays: impl IntoIterator<Item = (Vec<ConditionalGuard>, crate::ValuesPath)>,
    ) -> Self {
        self.with_scoped_guarded_root_overlay_requirement_implications(
            overlays
                .into_iter()
                .map(|(guards, source_path)| (guards, crate::ValuesPath::default(), source_path)),
        )
    }

    /// Projects abort-grade requirements across a scoped in-place values overlay.
    #[must_use]
    pub fn with_scoped_guarded_root_overlay_requirement_implications(
        mut self,
        overlays: impl IntoIterator<
            Item = (Vec<ConditionalGuard>, crate::ValuesPath, crate::ValuesPath),
        >,
    ) -> Self {
        for (activation_guards, target_path, source_path) in overlays {
            self.project_root_overlay_requirements(&target_path, &source_path, &activation_guards);
        }
        self
    }

    fn project_root_overlay_requirements(
        &mut self,
        target_path: &crate::ValuesPath,
        source_path: &crate::ValuesPath,
        activation_guards: &[ConditionalGuard],
    ) {
        if source_path.segments().next().is_none() {
            return;
        }
        let twins: Vec<(crate::ValuesPath, Vec<ContractRequirementImplication>)> = self
            .schema_evidence_by_value_path
            .iter()
            .filter(|(path, evidence)| {
                !evidence.requirement_implications.is_empty()
                    && (*path == target_path || path.is_descendant_of(target_path))
                    && *path != source_path
                    && !path.is_descendant_of(source_path)
                    && !source_path.is_descendant_of(path)
            })
            .map(|(path, evidence)| {
                let implications = evidence
                    .requirement_implications
                    .iter()
                    .map(|implication| {
                        let mut twin = implication.clone();
                        let mut guards = implication
                            .outer_guards
                            .iter()
                            .cloned()
                            .map(|guard| {
                                guard.map_value_paths(&mut |guard_path| {
                                    if &guard_path == path || guard_path.is_descendant_of(path) {
                                        overlay_source_value_path(
                                            target_path,
                                            source_path,
                                            &guard_path,
                                        )
                                    } else {
                                        guard_path
                                    }
                                })
                            })
                            .chain(activation_guards.iter().cloned())
                            .collect::<Vec<_>>();
                        guards.sort();
                        guards.dedup();
                        if implication.outer_guards != guards {
                            twin.outer_guards = guards.into();
                        }
                        twin
                    })
                    .collect();
                (
                    overlay_source_value_path(target_path, source_path, path),
                    implications,
                )
            })
            .collect();
        for (twin_path, implications) in twins {
            let entry = self
                .schema_evidence_by_value_path
                .entry(twin_path)
                .or_default();
            for implication in implications {
                if !entry.requirement_implications.contains(&implication) {
                    entry.requirement_implications.push(implication);
                }
            }
        }
    }

    /// Paths the chart ranges DIRECTLY: their runtime iterable domain is
    /// wider than any declared shape, so ancestor subtree schemas must not
    /// shadow their own resolutions.
    #[must_use]
    pub fn direct_ranged_value_paths(&self) -> &BTreeSet<crate::ValuesPath> {
        &self.direct_ranged_value_paths
    }

    /// Terminating validator formulas: no valid values document satisfies
    /// all guards of one clause.
    #[must_use]
    pub fn terminal_clauses(&self) -> &[GuardConjunction] {
        &self.terminal_clauses
    }

    /// Returns schema-lowering evidence indexed by canonical values path.
    #[must_use]
    pub fn schema_evidence_by_value_path(
        &self,
    ) -> &BTreeMap<crate::ValuesPath, ContractPathSchemaEvidence> {
        &self.schema_evidence_by_value_path
    }

    /// Values paths the contract directly referenced, in stable order.
    #[must_use]
    pub fn referenced_value_paths(&self) -> &BTreeSet<crate::ValuesPath> {
        &self.referenced_value_paths
    }

    /// Non-fragment parent paths whose referenced descendants own their own
    /// schema evidence, so parent-level defaults must not restate them.
    #[must_use]
    pub fn pruned_parent_value_paths(&self) -> &BTreeSet<crate::ValuesPath> {
        &self.pruned_parent_value_paths
    }

    /// Referenced members removed before every provider sink of their parent.
    #[must_use]
    pub fn unconditionally_omitted_value_paths(&self) -> &BTreeSet<crate::ValuesPath> {
        &self.unconditionally_omitted_value_paths
    }

    /// Returns schema evidence for one canonical values path.
    #[must_use]
    pub fn evidence_for(
        &self,
        value_path: &crate::ValuesPath,
    ) -> Option<&ContractPathSchemaEvidence> {
        self.schema_evidence_by_value_path.get(value_path)
    }
}

fn overlay_source_value_path(
    target_path: &crate::ValuesPath,
    source_path: &crate::ValuesPath,
    path: &crate::ValuesPath,
) -> crate::ValuesPath {
    let target_segments = target_path.segments().collect::<Vec<_>>();
    let path_segments = path.segments().collect::<Vec<_>>();
    let suffix = path_segments
        .strip_prefix(target_segments.as_slice())
        .unwrap_or(path_segments.as_slice());
    crate::ValuesPath::from_segments(source_path.segments().chain(suffix.iter().copied()))
}

/// Universally quantified fact whose empty-set identity is `true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AllUses(bool);

impl Default for AllUses {
    fn default() -> Self {
        Self(true)
    }
}

impl AllUses {
    /// Creates a universal fact from an already-aggregated result.
    #[must_use]
    pub const fn new(value: bool) -> Self {
        Self(value)
    }

    /// Returns the quantified Boolean result.
    #[must_use]
    pub const fn holds(self) -> bool {
        self.0
    }
}

impl std::ops::BitAndAssign<bool> for AllUses {
    fn bitand_assign(&mut self, rhs: bool) {
        self.0 &= rhs;
    }
}

impl std::ops::BitAndAssign<Self> for AllUses {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// Schema-generation facts for one input values path.
///
/// This bundles the contract-owned path state that schema lowering needs, so
/// generator code does not have to reconstruct semantic facts from multiple
/// lower-level projections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractValuePathFacts {
    /// Execution may read unnamed members in this region.
    pub has_unknown_read_region: bool,
    /// Whether analysis observed referenced paths below this path.
    pub has_referenced_descendants: bool,
    /// Descendant rows that continue through a `*` item segment. Item rows
    /// describe a ranged collection's element shape; a literal member read
    /// (e.g. a guard probing one key of a user-populated map) does not.
    pub has_item_descendants: bool,
    /// Item descendants that continue INTO element structure (`p.*.field`).
    /// A bare `p.*` value row proves no LIST shape: `range` iterates maps
    /// too, so declared-empty maps with only bare member-value rows stay
    /// user-populated.
    pub has_structured_item_descendants: bool,
    /// Whether the path renders as a structural YAML fragment.
    pub used_as_fragment: bool,
    /// The path renders through a serializing or total-stringification sink
    /// (`tpl (toYaml …)`, `quote`, `toString`, `join`): any input type
    /// renders, so the use exposes provenance but no input shape.
    pub used_as_serialized: bool,
    /// The path is rendered through `toYaml`. The input kind is unrestricted,
    /// while the resulting YAML fragment still obeys structural placement.
    pub used_as_yaml_serialized: bool,
    /// Some `path.*` member row carries a runtime string contract (`tpl`
    /// over each ranged member): integer iteration yields int members the
    /// contract rejects, so the integer lane closes.
    pub has_string_contract_items: bool,
    /// Whether fragment rendering lost a precise output location.
    pub used_as_pathless_fragment: bool,
    /// Whether the path may supply the chart's complete values-root fragment.
    pub accepted_values_root_fragment: bool,
    /// Whether the path may supply a dependency values-root fragment.
    pub accepted_dependency_values_root_fragment: bool,
    /// Whether the path contributes only part of a rendered scalar token.
    pub is_partial_scalar_value_path: bool,
    /// Whether any rendering sink consumes the path.
    pub has_render_use: bool,
    /// Whether any use consumes the value rather than merely testing it in a
    /// positive control-flow header.
    pub has_non_control_use: bool,
    /// Whether a rendering sink consumes the path without a branch guard.
    pub has_unconditional_render_use: bool,
    /// Whether any rendering sink is guarded by this path's own truthiness.
    pub has_self_guarded_render_use: bool,
    /// Whether every rendering sink is guarded by this path's own truthiness.
    pub all_render_uses_self_guarded: AllUses,
    /// Every render use either sits behind the path's own truthy selection or
    /// cannot reject a Helm-falsy value at all: a `merge` operand's strict
    /// map contract rides its requirement implication (which keys on the call's live
    /// gate), and a checksum digest row hashes re-rendered text without
    /// consuming the raw value. Unlike `all_render_uses_self_guarded`, this
    /// bit feeds ONLY the base falsy escape — never overlay-branch routing or
    /// declared-default placement.
    pub all_render_uses_falsy_tolerant: AllUses,
    /// Whether a direct range guard protects a rendering sink for this path.
    pub has_self_range_guard_render_use: bool,
    /// Whether observed semantics explicitly admit null.
    pub is_nullable: bool,
}

#[expect(
    clippy::derivable_impls,
    reason = "the exhaustive field list makes every new semantic fact choose its aggregation identity"
)]
impl Default for ContractValuePathFacts {
    fn default() -> Self {
        Self {
            has_unknown_read_region: false,
            has_referenced_descendants: false,
            has_item_descendants: false,
            has_structured_item_descendants: false,
            used_as_fragment: false,
            used_as_serialized: false,
            used_as_yaml_serialized: false,
            has_string_contract_items: false,
            used_as_pathless_fragment: false,
            accepted_values_root_fragment: false,
            accepted_dependency_values_root_fragment: false,
            is_partial_scalar_value_path: false,
            has_render_use: false,
            has_non_control_use: false,
            has_unconditional_render_use: false,
            has_self_guarded_render_use: false,
            all_render_uses_self_guarded: AllUses::default(),
            all_render_uses_falsy_tolerant: AllUses::default(),
            has_self_range_guard_render_use: false,
            is_nullable: false,
        }
    }
}

impl ContractValuePathFacts {
    /// Incorporates one rendering use into the aggregate path facts.
    pub fn record_render_use(
        &mut self,
        range_guarded: bool,
        self_guarded: Option<bool>,
        falsy_tolerant: Option<bool>,
    ) {
        if !self.has_render_use {
            self.all_render_uses_self_guarded = AllUses::default();
            self.all_render_uses_falsy_tolerant = AllUses::default();
        }
        self.has_render_use = true;
        self.has_self_range_guard_render_use |= range_guarded;
        if let Some(self_guarded) = self_guarded {
            self.has_self_guarded_render_use |= self_guarded;
            self.all_render_uses_self_guarded &= self_guarded;
        }
        if let Some(falsy_tolerant) = falsy_tolerant {
            self.all_render_uses_falsy_tolerant &= falsy_tolerant;
        }
    }

    /// Merges rendering facts collected by another analysis branch.
    pub fn merge_render_use_facts(&mut self, other: Self) {
        let Self {
            has_unknown_read_region: _,
            has_referenced_descendants: _,
            has_item_descendants: _,
            has_structured_item_descendants: _,
            used_as_fragment: _,
            used_as_serialized: _,
            used_as_yaml_serialized: _,
            has_string_contract_items: _,
            used_as_pathless_fragment: _,
            accepted_values_root_fragment: _,
            accepted_dependency_values_root_fragment: _,
            is_partial_scalar_value_path: _,
            has_render_use,
            has_non_control_use: _,
            has_unconditional_render_use,
            has_self_guarded_render_use,
            all_render_uses_self_guarded,
            all_render_uses_falsy_tolerant,
            has_self_range_guard_render_use,
            is_nullable: _,
        } = other;
        if !has_render_use {
            return;
        }
        if !self.has_render_use {
            self.all_render_uses_self_guarded = AllUses::default();
            self.all_render_uses_falsy_tolerant = AllUses::default();
        }
        self.has_render_use = true;
        self.has_unconditional_render_use |= has_unconditional_render_use;
        self.has_self_guarded_render_use |= has_self_guarded_render_use;
        self.has_self_range_guard_render_use |= has_self_range_guard_render_use;
        self.all_render_uses_self_guarded &= all_render_uses_self_guarded;
        self.all_render_uses_falsy_tolerant &= all_render_uses_falsy_tolerant;
    }

    #[must_use]
    pub(crate) fn has_non_self_guarded_render_use(self) -> bool {
        self.has_render_use
            && !self.has_self_guarded_render_use
            && !self.all_render_uses_self_guarded.holds()
    }
}

/// Path-local evidence consumed by the optional `--infer-required` post-pass.
///
/// These are still static-analysis facts, not a decision that the path must be
/// required. The generator combines them with render-use facts and chart
/// defaults before mutating the JSON Schema.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractRequirednessEvidence {
    /// Whether the path appears in a positive control-flow header.
    pub is_positive_header: bool,
    /// Whether some branch permits the path to remain absent.
    pub is_conditionally_optional: bool,
    /// Whether a defaulting operation supplies an absent value.
    pub has_default_fallback: bool,
}
