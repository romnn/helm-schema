//! Boolean equivalence of assertion-only Draft-07 schemas.
//!
//! Every JSON instance assigns a truth value to each variable. Treating an
//! unrecognized or expensive subexpression as a fresh variable can miss an
//! equivalence, but equal diagrams still agree on every such assignment.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::ops::Not;

use ahash::AHashSet;
use serde_json::Value;

use crate::FastStrMap;

/// Fast non-cryptographic hasher for compact `u32`/`u16` BDD keys.
#[derive(Default)]
pub(super) struct FastIntHasher(u64);

impl Hasher for FastIntHasher {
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
    fn write_u16(&mut self, value: u16) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(value)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(value)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

pub(super) type FastIntMap<K, V> = HashMap<K, V, BuildHasherDefault<FastIntHasher>>;

#[inline]
fn hash_triple(ab: u64, c: u32) -> u64 {
    let mixed =
        ab.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(c).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    (mixed ^ (mixed >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93)
}

#[inline]
fn pack_u32_pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

#[inline]
fn mix_pair(a: u32, b: u32) -> u64 {
    let ab = (u64::from(a) << 32) | u64::from(b);
    let mut h = ab.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^ (h >> 31)
}

/// A complemented edge in the decision diagram. Slot zero is the true terminal.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Predicate(u32);

impl Predicate {
    pub(super) const TRUE: Self = Self(0);
    pub(super) const FALSE: Self = Self(1);

    pub(super) fn negative(self) -> bool {
        self.0 & 1 != 0
    }

    fn with_sign(self, negative: bool) -> Self {
        Self(self.0 ^ u32::from(negative))
    }
}

impl Not for Predicate {
    type Output = Self;

    fn not(self) -> Self {
        self.with_sign(true)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TripleSlot {
    ab: u64,
    c: u32,
    /// Non-zero stored value; `0` marks an empty slot.
    value: u32,
}

/// Zero-overflow 16-byte-per-slot open-addressing table for `(u32, u32, u32)` BDD keys.
///
/// Stores `(a, b)` packed into `ab: u64`, `c: u32`, and a strictly non-zero `value: u32`
/// with zero alignment padding and no fallback overflow map.
#[derive(Default)]
struct TripleTable {
    slots: Vec<TripleSlot>,
    len: usize,
    shift: u32,
}

impl TripleTable {
    fn with_capacity(expected: usize) -> Self {
        if expected == 0 {
            return Self::default();
        }
        let slots_len = expected
            .saturating_mul(3)
            .div_ceil(2)
            .next_power_of_two()
            .max(16);
        Self {
            slots: vec![TripleSlot::default(); slots_len],
            len: 0,
            shift: 64 - slots_len.trailing_zeros(),
        }
    }

    #[inline]
    fn get(&self, ab: u64, c: u32, hash: u64) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut index = usize::try_from(hash >> self.shift).unwrap_or(0);
        loop {
            let slot = self.slots.get(index)?;
            if slot.value == 0 {
                return None;
            }
            if slot.ab == ab && slot.c == c {
                return Some(slot.value);
            }
            index = (index + 1) & mask;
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
        let mut next = vec![TripleSlot::default(); new_len];
        for &entry in &self.slots {
            if entry.value == 0 {
                continue;
            }
            let mut index =
                usize::try_from(hash_triple(entry.ab, entry.c) >> new_shift).unwrap_or(0);
            while let Some(target) = next.get_mut(index) {
                if target.value == 0 {
                    *target = entry;
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        self.slots = next;
        self.shift = new_shift;
    }

    #[inline]
    fn insert(&mut self, ab: u64, c: u32, hash: u64, value: u32) {
        if self.slots.is_empty() || (self.len + 1) * 3 > self.slots.len() * 2 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut index = usize::try_from(hash >> self.shift).unwrap_or(0);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return;
            };
            if slot.value == 0 {
                *slot = TripleSlot { ab, c, value };
                self.len += 1;
                return;
            }
            if slot.ab == ab && slot.c == c {
                slot.value = value;
                return;
            }
            index = (index + 1) & mask;
        }
    }

    #[inline]
    fn get_or_insert(&mut self, ab: u64, c: u32, make_val: impl FnOnce() -> u32) -> u32 {
        if self.slots.is_empty() || (self.len + 1) * 3 > self.slots.len() * 2 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut index = usize::try_from(hash_triple(ab, c) >> self.shift).unwrap_or(0);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return make_val();
            };
            if slot.value == 0 {
                let value = make_val();
                *slot = TripleSlot { ab, c, value };
                self.len += 1;
                return value;
            }
            if slot.ab == ab && slot.c == c {
                return slot.value;
            }
            index = (index + 1) & mask;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Decision {
    variable: u32,
    yes: Predicate,
    no: Predicate,
}

const TERMINAL_DECISION: Decision = Decision {
    variable: u32::MAX,
    yes: Predicate::TRUE,
    no: Predicate::FALSE,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct PairKey(u32, u32);

impl Hash for PairKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(mix_pair(self.0, self.1));
    }
}

pub(super) struct Predicates {
    /// Slot 0 holds [`TERMINAL_DECISION`] so `decisions[(edge.0 >> 1) as usize]` is branchless.
    decisions: Vec<Decision>,
    interned: TripleTable,
    selections: TripleTable,
    next_variable: u32,
    kind_bits: Option<[Predicate; 4]>,
    masks: FastIntMap<u16, Predicate>,
    properties: FastStrMap<String, (u32, Predicate)>,
    child_variables: FastIntMap<PairKey, Predicate>,
    projected: FastIntMap<PairKey, Predicate>,
}

impl Default for Predicates {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

struct SelectCofactors {
    variable: u32,
    gt: Predicate,
    gf: Predicate,
    yt: Predicate,
    yf: Predicate,
    nt: Predicate,
    nf: Predicate,
}

impl Predicates {
    pub(super) fn with_capacity(definitions: usize) -> Self {
        let initial = if definitions == 0 {
            0
        } else {
            definitions.saturating_mul(2).clamp(64, 16_384)
        };
        let mut decisions = Vec::with_capacity(initial.saturating_add(1));
        decisions.push(TERMINAL_DECISION);
        Self {
            decisions,
            interned: TripleTable::with_capacity(initial),
            selections: TripleTable::with_capacity(initial),
            next_variable: 0,
            kind_bits: None,
            masks: FastIntMap::default(),
            properties: FastStrMap::default(),
            child_variables: FastIntMap::default(),
            projected: FastIntMap::default(),
        }
    }

    #[inline]
    fn decision_raw(&self, edge: Predicate) -> Decision {
        self.decisions
            .get((edge.0 >> 1) as usize)
            .copied()
            .unwrap_or(TERMINAL_DECISION)
    }

    #[inline]
    fn decision(&self, edge: Predicate) -> Option<Decision> {
        let index = (edge.0 >> 1) as usize;
        (index != 0)
            .then(|| self.decisions.get(index).copied())
            .flatten()
    }

    #[inline]
    fn intern(&mut self, variable: u32, yes: Predicate, no: Predicate) -> Predicate {
        if yes == no {
            return yes;
        }
        let negative = yes.negative();
        let yes_norm = yes.with_sign(negative);
        let no_norm = no.with_sign(negative);
        let decisions = &mut self.decisions;
        let make = || {
            let slot = u32::try_from(decisions.len()).unwrap_or((u32::MAX / 2) - 1);
            decisions.push(Decision {
                variable,
                yes: yes_norm,
                no: no_norm,
            });
            slot << 1
        };
        let ab = pack_u32_pair(variable, yes_norm.0);
        let raw_edge = self.interned.get_or_insert(ab, no_norm.0, make);
        Predicate(raw_edge).with_sign(negative)
    }

    pub(super) fn variable(&mut self) -> Predicate {
        let variable = self.next_variable;
        self.next_variable = self.next_variable.saturating_add(1);
        self.intern(variable, Predicate::TRUE, Predicate::FALSE)
    }

    pub(super) fn select(&mut self, guard: Predicate, yes: Predicate, no: Predicate) -> Predicate {
        self.try_select(guard, yes, no, &mut 100)
            .unwrap_or_else(|| self.variable())
    }

    pub(super) fn try_and(
        &mut self,
        left: Predicate,
        right: Predicate,
        budget: usize,
    ) -> Option<Predicate> {
        let mut remaining = budget;
        self.try_select(left, right, Predicate::FALSE, &mut remaining)
    }

    pub(super) fn try_or(
        &mut self,
        left: Predicate,
        right: Predicate,
        budget: usize,
    ) -> Option<Predicate> {
        let mut remaining = budget;
        self.try_select(left, Predicate::TRUE, right, &mut remaining)
    }

    pub(super) fn try_ite(
        &mut self,
        guard: Predicate,
        yes: Predicate,
        no: Predicate,
        budget: usize,
    ) -> Option<Predicate> {
        let mut remaining = budget;
        self.try_select(guard, yes, no, &mut remaining)
    }

    /// Checks `premise => conclusion` (`premise && !conclusion == FALSE`) without allocating BDD
    /// nodes or mutating the diagram tables. Reuses `proved_unsat` across calls to avoid
    /// per-query heap allocations. Returns `None` if `budget` steps are exhausted.
    pub(super) fn try_implies(
        &self,
        premise: Predicate,
        conclusion: Predicate,
        budget: usize,
        proved_unsat: &mut AHashSet<u64>,
    ) -> Option<bool> {
        if premise == conclusion || conclusion == Predicate::TRUE || premise == Predicate::FALSE {
            return Some(true);
        }
        if premise == Predicate::TRUE || conclusion == Predicate::FALSE {
            // Reduced BDD invariant: the only unsatisfiable edge is `Predicate::FALSE`.
            return Some(false);
        }
        proved_unsat.clear();
        let mut remaining = budget;
        self.check_unsat(premise, !conclusion, &mut remaining, proved_unsat)
    }

    fn check_unsat(
        &self,
        a: Predicate,
        b: Predicate,
        remaining: &mut usize,
        proved_unsat: &mut AHashSet<u64>,
    ) -> Option<bool> {
        if a == Predicate::FALSE || b == Predicate::FALSE || a == !b {
            return Some(true);
        }
        if a == Predicate::TRUE || b == Predicate::TRUE || a == b {
            return Some(false);
        }
        let key = if a.0 <= b.0 {
            pack_u32_pair(a.0, b.0)
        } else {
            pack_u32_pair(b.0, a.0)
        };
        if proved_unsat.contains(&key) {
            return Some(true);
        }
        if *remaining == 0 {
            return None;
        }
        *remaining -= 1;
        let da = self.decision_raw(a);
        let db = self.decision_raw(b);
        let var = da.variable.min(db.variable);
        let (at, af) = if da.variable == var {
            let neg = a.negative();
            (da.yes.with_sign(neg), da.no.with_sign(neg))
        } else {
            (a, a)
        };
        let (bt, bf) = if db.variable == var {
            let neg = b.negative();
            (db.yes.with_sign(neg), db.no.with_sign(neg))
        } else {
            (b, b)
        };
        if !self.check_unsat(at, bt, remaining, proved_unsat)? {
            return Some(false);
        }
        if !self.check_unsat(af, bf, remaining, proved_unsat)? {
            return Some(false);
        }
        proved_unsat.insert(key);
        Some(true)
    }

    #[inline]
    fn select_and_cofactors(&self, guard: Predicate, yes: Predicate) -> Option<SelectCofactors> {
        let dg = self.decision_raw(guard);
        let dy = self.decision_raw(yes);
        if dg.variable == u32::MAX || dy.variable == u32::MAX {
            return None;
        }
        Some(match dg.variable.cmp(&dy.variable) {
            std::cmp::Ordering::Less => SelectCofactors {
                variable: dg.variable,
                gt: dg.yes,
                gf: dg.no,
                yt: yes,
                yf: yes,
                nt: Predicate::FALSE,
                nf: Predicate::FALSE,
            },
            std::cmp::Ordering::Greater => SelectCofactors {
                variable: dy.variable,
                gt: guard,
                gf: guard,
                yt: dy.yes,
                yf: dy.no,
                nt: Predicate::FALSE,
                nf: Predicate::FALSE,
            },
            std::cmp::Ordering::Equal => SelectCofactors {
                variable: dg.variable,
                gt: dg.yes,
                gf: dg.no,
                yt: dy.yes,
                yf: dy.no,
                nt: Predicate::FALSE,
                nf: Predicate::FALSE,
            },
        })
    }

    #[inline]
    fn select_or_cofactors(&self, guard: Predicate, no: Predicate) -> Option<SelectCofactors> {
        let dg = self.decision_raw(guard);
        let dn = self.decision_raw(no);
        if dg.variable == u32::MAX || dn.variable == u32::MAX {
            return None;
        }
        let no_neg = no.negative();
        Some(match dg.variable.cmp(&dn.variable) {
            std::cmp::Ordering::Less => SelectCofactors {
                variable: dg.variable,
                gt: dg.yes,
                gf: dg.no,
                yt: Predicate::TRUE,
                yf: Predicate::TRUE,
                nt: no,
                nf: no,
            },
            std::cmp::Ordering::Greater => SelectCofactors {
                variable: dn.variable,
                gt: guard,
                gf: guard,
                yt: Predicate::TRUE,
                yf: Predicate::TRUE,
                nt: dn.yes.with_sign(no_neg),
                nf: dn.no.with_sign(no_neg),
            },
            std::cmp::Ordering::Equal => SelectCofactors {
                variable: dg.variable,
                gt: dg.yes,
                gf: dg.no,
                yt: Predicate::TRUE,
                yf: Predicate::TRUE,
                nt: dn.yes.with_sign(no_neg),
                nf: dn.no.with_sign(no_neg),
            },
        })
    }

    #[inline]
    fn select_implies_cofactors(
        &self,
        guard: Predicate,
        yes: Predicate,
    ) -> Option<SelectCofactors> {
        let dg = self.decision_raw(guard);
        let dy = self.decision_raw(yes);
        if dg.variable == u32::MAX || dy.variable == u32::MAX {
            return None;
        }
        Some(match dg.variable.cmp(&dy.variable) {
            std::cmp::Ordering::Less => SelectCofactors {
                variable: dg.variable,
                gt: dg.yes,
                gf: dg.no,
                yt: yes,
                yf: yes,
                nt: Predicate::TRUE,
                nf: Predicate::TRUE,
            },
            std::cmp::Ordering::Greater => SelectCofactors {
                variable: dy.variable,
                gt: guard,
                gf: guard,
                yt: dy.yes,
                yf: dy.no,
                nt: Predicate::TRUE,
                nf: Predicate::TRUE,
            },
            std::cmp::Ordering::Equal => SelectCofactors {
                variable: dg.variable,
                gt: dg.yes,
                gf: dg.no,
                yt: dy.yes,
                yf: dy.no,
                nt: Predicate::TRUE,
                nf: Predicate::TRUE,
            },
        })
    }

    #[inline]
    fn select_cofactors(
        &self,
        guard: Predicate,
        yes: Predicate,
        no: Predicate,
    ) -> Option<SelectCofactors> {
        if no == Predicate::FALSE {
            return self.select_and_cofactors(guard, yes);
        }
        if yes == Predicate::TRUE {
            return self.select_or_cofactors(guard, no);
        }
        if no == Predicate::TRUE {
            return self.select_implies_cofactors(guard, yes);
        }
        let dg = self.decision_raw(guard);
        let dy = self.decision_raw(yes);
        let dn = self.decision_raw(no);
        let variable = dg.variable.min(dy.variable).min(dn.variable);
        if variable == u32::MAX {
            return None;
        }
        let (gt, gf) = if dg.variable == variable {
            (dg.yes, dg.no)
        } else {
            (guard, guard)
        };
        let (yt, yf) = if dy.variable == variable {
            (dy.yes, dy.no)
        } else {
            (yes, yes)
        };
        let (nt, nf) = if dn.variable == variable {
            let no_neg = no.negative();
            (dn.yes.with_sign(no_neg), dn.no.with_sign(no_neg))
        } else {
            (no, no)
        };
        Some(SelectCofactors {
            variable,
            gt,
            gf,
            yt,
            yf,
            nt,
            nf,
        })
    }

    #[inline]
    fn terminal_select(guard: Predicate, yes: Predicate, no: Predicate) -> Option<Predicate> {
        if guard == Predicate::TRUE || yes == no {
            return Some(yes);
        }
        if guard == Predicate::FALSE {
            return Some(no);
        }
        if yes == Predicate::TRUE && no == Predicate::FALSE {
            return Some(guard);
        }
        if yes == Predicate::FALSE && no == Predicate::TRUE {
            return Some(!guard);
        }
        None
    }

    #[inline]
    fn try_select(
        &mut self,
        guard: Predicate,
        yes: Predicate,
        no: Predicate,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        if let Some(terminal) = Self::terminal_select(guard, yes, no) {
            return Some(terminal);
        }
        self.try_select_nonterminal(guard, yes, no, remaining)
    }

    #[inline]
    fn try_select_and_child(
        &mut self,
        guard: Predicate,
        yes: Predicate,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        if guard == Predicate::FALSE || yes == Predicate::FALSE {
            return Some(Predicate::FALSE);
        }
        if guard == Predicate::TRUE {
            return Some(yes);
        }
        if yes == Predicate::TRUE {
            return Some(guard);
        }
        self.try_select_nonterminal(guard, yes, Predicate::FALSE, remaining)
    }

    #[inline]
    fn try_select_or_child(
        &mut self,
        guard: Predicate,
        no: Predicate,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        if guard == Predicate::TRUE || no == Predicate::TRUE {
            return Some(Predicate::TRUE);
        }
        if guard == Predicate::FALSE {
            return Some(no);
        }
        if no == Predicate::FALSE {
            return Some(guard);
        }
        self.try_select_nonterminal(guard, Predicate::TRUE, no, remaining)
    }

    fn try_select_nonterminal(
        &mut self,
        mut guard: Predicate,
        mut yes: Predicate,
        mut no: Predicate,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        if guard.negative() {
            guard = !guard;
            std::mem::swap(&mut yes, &mut no);
        }
        let negate = yes.negative();
        if negate {
            yes = !yes;
            no = !no;
        }
        let ab = pack_u32_pair(guard.0, yes.0);
        let c = no.0;
        let hash = hash_triple(ab, c);
        if let Some(known_raw) = self.selections.get(ab, c, hash) {
            return Some(Predicate(known_raw - 1).with_sign(negate));
        }
        *remaining = remaining.checked_sub(1)?;
        let SelectCofactors {
            variable,
            gt,
            gf,
            yt,
            yf,
            nt,
            nf,
        } = self.select_cofactors(guard, yes, no)?;
        let (high, low) = if no == Predicate::FALSE {
            (
                self.try_select_and_child(gt, yt, remaining)?,
                self.try_select_and_child(gf, yf, remaining)?,
            )
        } else if yes == Predicate::TRUE {
            (
                self.try_select_or_child(gt, nt, remaining)?,
                self.try_select_or_child(gf, nf, remaining)?,
            )
        } else {
            let high = match Self::terminal_select(gt, yt, nt) {
                Some(terminal) => terminal,
                None => self.try_select_nonterminal(gt, yt, nt, remaining)?,
            };
            let low = match Self::terminal_select(gf, yf, nf) {
                Some(terminal) => terminal,
                None => self.try_select_nonterminal(gf, yf, nf, remaining)?,
            };
            (high, low)
        };
        let result = self.intern(variable, high, low);
        let stored = result.0.saturating_add(1);
        self.selections.insert(ab, c, hash, stored);
        Some(result.with_sign(negate))
    }

    fn mask(&mut self, mask: u16) -> Predicate {
        if mask == ALL {
            return Predicate::TRUE;
        }
        if mask == 0 {
            return Predicate::FALSE;
        }
        if let Some(&known) = self.masks.get(&mask) {
            return known;
        }
        let bits = self.kind_bits.unwrap_or_else(|| {
            let bits = std::array::from_fn(|_| self.variable());
            self.kind_bits = Some(bits);
            bits
        });
        let mut result = Predicate::FALSE;
        // The extra four bit patterns also denote null. Every assignment now
        // belongs to exactly one class, including under complement.
        for kind in 0..16 {
            let category = if kind < 12 { 1 << kind } else { NULL };
            if mask & category != 0 {
                let mut member = Predicate::TRUE;
                for (offset, bit) in bits.into_iter().enumerate() {
                    let test = bit.with_sign(kind & (1 << offset) == 0);
                    member = self.select(member, test, Predicate::FALSE);
                }
                result = self.select(result, Predicate::TRUE, member);
            }
        }
        self.masks.insert(mask, result);
        result
    }

    /// The scalar assertions and required names can share predicates with
    /// property tests. Other assertions remain independent variables.
    pub(super) fn assertions(&mut self, schema: &Value) -> Predicate {
        let Some(object) = schema.as_object() else {
            return self.variable();
        };
        let mut mask = ALL;
        for (keyword, value) in object {
            let part = match keyword.as_str() {
                "type" => value.as_array().map_or_else(
                    || type_mask(value),
                    |types| {
                        types
                            .iter()
                            .try_fold(0, |acc, ty| Some(acc | type_mask(ty)?))
                    },
                ),
                "enum" => value.as_array().and_then(|values| {
                    values
                        .iter()
                        .try_fold(0, |acc, v| Some(acc | literal_mask(v)?))
                }),
                "const" => literal_mask(value),
                "minItems" if value == 1 => Some(ALL ^ EMPTY_ARRAY),
                "maxItems" if value == 0 => Some(ALL ^ NONEMPTY_ARRAY),
                "minProperties" if value == 1 => Some(ALL ^ EMPTY_OBJECT),
                "maxProperties" if value == 0 => Some(ALL ^ NONEMPTY_OBJECT),
                "minLength" if value == 1 => Some(ALL ^ EMPTY_STRING),
                "maxLength" if value == 0 => Some(ALL ^ NONEMPTY_STRING),
                "required" if value.is_array() => Some(ALL),
                _ => None,
            };
            let Some(part) = part else {
                return self.variable();
            };
            mask &= part;
        }
        let mut result = self.mask(mask);
        if let Some(names) = object.get("required").and_then(Value::as_array) {
            let is_object = self.mask(EMPTY_OBJECT | NONEMPTY_OBJECT);
            for name in names {
                let Some(name) = name.as_str() else {
                    return self.variable();
                };
                let (_, present) = self.property_key(name);
                let required = self.select(is_object, present, Predicate::TRUE);
                result = self.select(result, required, Predicate::FALSE);
            }
        }
        result
    }

    fn property_key(&mut self, name: &str) -> (u32, Predicate) {
        if let Some(&known) = self.properties.get(name) {
            return known;
        }
        let object = self.mask(NONEMPTY_OBJECT);
        let contains = self.variable();
        let present = self.select(object, contains, Predicate::FALSE);
        let key = (
            u32::try_from(self.properties.len()).unwrap_or(u32::MAX),
            present,
        );
        self.properties.insert(name.to_owned(), key);
        key
    }

    /// A property applicator succeeds when the key is absent. Otherwise every
    /// variable in its child diagram reads the child instance.
    pub(super) fn property(&mut self, name: &str, child: Predicate) -> Predicate {
        if child == Predicate::TRUE {
            return Predicate::TRUE;
        }
        let (key, present) = self.property_key(name);
        let child = self.project(key, child, &mut 24);
        self.select(present, child, Predicate::TRUE)
    }

    fn project(&mut self, key: u32, child: Predicate, remaining: &mut usize) -> Predicate {
        if child.negative() {
            return !self.project(key, !child, remaining);
        }
        let Some(decision) = self.decision(child) else {
            return child;
        };
        let proj_key = PairKey(key, child.0);
        if let Some(&known) = self.projected.get(&proj_key) {
            return known;
        }
        let result = if let Some(rest) = remaining.checked_sub(1) {
            *remaining = rest;
            let position = PairKey(key, decision.variable);
            let variable = if let Some(&known) = self.child_variables.get(&position) {
                known
            } else {
                let fresh = self.variable();
                self.child_variables.insert(position, fresh);
                fresh
            };
            let yes = self.project(key, decision.yes, remaining);
            let no = self.project(key, decision.no, remaining);
            self.select(variable, yes, no)
        } else {
            self.variable()
        };
        self.projected.insert(proj_key, result);
        result
    }
}

// Disjoint classes of instances. Number includes integers and fractional values.
const NULL: u16 = 1;
const FALSE: u16 = 1 << 1;
const TRUE: u16 = 1 << 2;
const ZERO: u16 = 1 << 3;
const INTEGER: u16 = ZERO | (1 << 4);
const NUMBER: u16 = INTEGER | (1 << 5);
const EMPTY_STRING: u16 = 1 << 6;
const NONEMPTY_STRING: u16 = 1 << 7;
const EMPTY_ARRAY: u16 = 1 << 8;
const NONEMPTY_ARRAY: u16 = 1 << 9;
const EMPTY_OBJECT: u16 = 1 << 10;
const NONEMPTY_OBJECT: u16 = 1 << 11;
const ALL: u16 = (1 << 12) - 1;

fn type_mask(value: &Value) -> Option<u16> {
    Some(match value.as_str()? {
        "null" => NULL,
        "boolean" => FALSE | TRUE,
        "integer" => INTEGER,
        "number" => NUMBER,
        "string" => EMPTY_STRING | NONEMPTY_STRING,
        "array" => EMPTY_ARRAY | NONEMPTY_ARRAY,
        "object" => EMPTY_OBJECT | NONEMPTY_OBJECT,
        _ => return None,
    })
}

fn literal_mask(value: &Value) -> Option<u16> {
    match value {
        Value::Null => Some(NULL),
        Value::Bool(false) => Some(FALSE),
        Value::Bool(true) => Some(TRUE),
        Value::Number(n) if n.as_i64() == Some(0) => Some(ZERO),
        Value::String(s) if s.is_empty() => Some(EMPTY_STRING),
        Value::Array(a) if a.is_empty() => Some(EMPTY_ARRAY),
        Value::Object(o) if o.is_empty() => Some(EMPTY_OBJECT),
        _ => None,
    }
}
