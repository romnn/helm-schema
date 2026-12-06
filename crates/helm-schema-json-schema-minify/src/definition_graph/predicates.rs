//! Boolean equivalence of assertion-only Draft-07 schemas.
//!
//! Every JSON instance assigns a truth value to each variable. Treating an
//! unrecognized or expensive subexpression as a fresh variable can miss an
//! equivalence, but equal diagrams still agree on every such assignment.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::ops::Not;

use ahash::AHashMap;
use serde_json::Value;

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
fn mix_triple(a: u32, b: u32, c: u32) -> u64 {
    let ab = (u64::from(a) << 32) | u64::from(b);
    let mut h =
        ab.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(c).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 30;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct Decision {
    variable: u32,
    yes: Predicate,
    no: Predicate,
}

impl Hash for Decision {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(mix_triple(self.variable, self.yes.0, self.no.0));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SelectKey(Predicate, Predicate, Predicate);

impl Hash for SelectKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(mix_triple(self.0.0, self.1.0, self.2.0));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PairKey(u32, u32);

impl Hash for PairKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(mix_pair(self.0, self.1));
    }
}

#[derive(Default)]
pub(super) struct Predicates {
    decisions: Vec<Decision>,
    interned: FastIntMap<Decision, Predicate>,
    selections: FastIntMap<SelectKey, Predicate>,
    next_variable: u32,
    kind_bits: Option<[Predicate; 4]>,
    masks: FastIntMap<u16, Predicate>,
    properties: AHashMap<String, (u32, Predicate)>,
    child_variables: FastIntMap<PairKey, Predicate>,
    projected: FastIntMap<PairKey, Predicate>,
}

impl Predicates {
    pub(super) fn with_capacity(definitions: usize) -> Self {
        let initial = definitions.saturating_mul(4).clamp(64, 131_072);
        Self {
            decisions: Vec::with_capacity(initial),
            interned: FastIntMap::with_capacity_and_hasher(initial, BuildHasherDefault::default()),
            selections: FastIntMap::with_capacity_and_hasher(
                initial.saturating_mul(2),
                BuildHasherDefault::default(),
            ),
            next_variable: 0,
            kind_bits: None,
            masks: FastIntMap::default(),
            properties: AHashMap::default(),
            child_variables: FastIntMap::default(),
            projected: FastIntMap::default(),
        }
    }

    #[inline]
    fn decision(&self, edge: Predicate) -> Option<Decision> {
        self.decisions
            .get(((edge.0 >> 1) as usize).checked_sub(1)?)
            .copied()
    }

    fn intern(&mut self, variable: u32, yes: Predicate, no: Predicate) -> Predicate {
        if yes == no {
            return yes;
        }
        let negative = yes.negative();
        let decision = Decision {
            variable,
            yes: yes.with_sign(negative),
            no: no.with_sign(negative),
        };
        let edge = self.interned.entry(decision).or_insert_with(|| {
            self.decisions.push(decision);
            let slot = u32::try_from(self.decisions.len()).unwrap_or(u32::MAX / 2);
            Predicate(slot << 1)
        });
        edge.with_sign(negative)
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

    fn try_select(
        &mut self,
        mut guard: Predicate,
        mut yes: Predicate,
        mut no: Predicate,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        if guard == Predicate::TRUE || yes == no {
            return Some(yes);
        }
        if guard == Predicate::FALSE {
            return Some(no);
        }
        if guard.negative() {
            guard = !guard;
            std::mem::swap(&mut yes, &mut no);
        }
        let negate = yes.negative();
        if negate {
            yes = !yes;
            no = !no;
        }
        if yes == Predicate::TRUE && no == Predicate::FALSE {
            return Some(guard.with_sign(negate));
        }
        let key = SelectKey(guard, yes, no);
        if let Some(&known) = self.selections.get(&key) {
            return Some(known.with_sign(negate));
        }
        *remaining = remaining.checked_sub(1)?;
        let dg = self.decision(guard);
        let dy = self.decision(yes);
        let dn = self.decision(no);
        let mut variable = u32::MAX;
        if let Some(d) = dg {
            variable = variable.min(d.variable);
        }
        if let Some(d) = dy {
            variable = variable.min(d.variable);
        }
        if let Some(d) = dn {
            variable = variable.min(d.variable);
        }
        if variable == u32::MAX {
            return None;
        }
        let (gt, gf) = match dg {
            Some(d) if d.variable == variable => (d.yes, d.no),
            _ => (guard, guard),
        };
        let (yt, yf) = match dy {
            Some(d) if d.variable == variable => (d.yes, d.no),
            _ => (yes, yes),
        };
        let (nt, nf) = match dn {
            Some(d) if d.variable == variable => {
                let no_neg = no.negative();
                (d.yes.with_sign(no_neg), d.no.with_sign(no_neg))
            }
            _ => (no, no),
        };
        let high = self.try_select(gt, yt, nt, remaining)?;
        let low = self.try_select(gf, yf, nf, remaining)?;
        let result = self.intern(variable, high, low);
        self.selections.insert(key, result);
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
