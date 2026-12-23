//! Replace equivalent assertions by an earlier definition or a cheaper operand.
use std::collections::hash_map::Entry;

use ahash::AHashSet;
use helm_schema_json_schema_walk::{ReferenceSiblings, visit_subschemas_mut};
use serde_json::{Map, Value, json};

use super::predicates::{FastIntMap, Predicate, Predicates};
use crate::{
    ExactValueBucket, FastStrMap, assertion_keywords, compact_draft07::shortened_cost,
    value_eq_hash,
};

const COMBINE_BUDGET: usize = 48;
const IMPLIES_BUDGET: usize = 96;
const CARE_SET_MAX_ARMS: usize = 32;
const PRUNE_MAX_ARMS: usize = 64;

#[derive(Default)]
pub(super) struct Equivalence {
    diagrams: Predicates,
    atoms: FastIntMap<u64, ExactValueBucket<(Value, Predicate)>>,
    references: FastStrMap<String, Predicate>,
    names: FastIntMap<Predicate, String>,
    leaves: FastIntMap<Predicate, (Value, usize)>,
    type_object_predicate: Option<Predicate>,
    unsat_scratch: AHashSet<u64>,
}

impl Equivalence {
    pub(super) fn with_capacity(definitions: usize) -> Self {
        Self {
            diagrams: Predicates::with_capacity(definitions),
            atoms: FastIntMap::default(),
            references: FastStrMap::with_capacity_and_hasher(
                definitions,
                std::hash::BuildHasherDefault::default(),
            ),
            names: FastIntMap::with_capacity_and_hasher(
                definitions,
                std::hash::BuildHasherDefault::default(),
            ),
            leaves: FastIntMap::default(),
            type_object_predicate: None,
            unsat_scratch: AHashSet::new(),
        }
    }

    pub(super) fn define(&mut self, body: &mut Value, reference: &str) {
        if let Some(predicate) = self.reduce(body, true) {
            self.references.insert(reference.to_owned(), predicate);
            self.names
                .entry(predicate)
                .or_insert_with(|| reference.to_owned());
        }
    }

    pub(super) fn reduce(&mut self, schema: &mut Value, defining: bool) -> Option<Predicate> {
        if let Some(value) = schema.as_bool() {
            return Some(if value {
                Predicate::TRUE
            } else {
                Predicate::FALSE
            });
        }
        let object = schema.as_object()?;
        if object.is_empty() {
            return Some(Predicate::TRUE);
        }
        if object.len() == 1
            && let Some((only_key, only_val)) = object.iter().next()
        {
            let value = match only_key.as_str() {
                "$ref" => return self.references.get(only_val.as_str()?).copied(),
                "not" => {
                    let child = schema.as_object_mut()?.values_mut().next()?;
                    !self.reduce(child, false)?
                }
                "allOf" => self.junction(schema, "allOf", true)?,
                "anyOf" => self.junction(schema, "anyOf", false)?,
                "if" => self.conditional(schema)?,
                "properties" => self.conjunction(schema)?,
                "type" | "required" | "const" | "enum" | "pattern" | "multipleOf" | "maximum"
                | "minimum" | "exclusiveMaximum" | "exclusiveMinimum" | "minLength"
                | "maxLength" | "minProperties" | "maxProperties" | "minItems" | "maxItems"
                | "uniqueItems" => self.atom(schema),
                _ => self.reduce_opaque(schema)?,
            };
            self.replace(schema, value, defining);
            return Some(value);
        }
        if let Some(reference) = object.get("$ref") {
            return self.references.get(reference.as_str()?).copied();
        }
        let value = if object.contains_key("if")
            && object
                .keys()
                .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
        {
            self.conditional(schema)?
        } else if object.keys().all(|k| {
            matches!(
                k.as_str(),
                "properties"
                    | "not"
                    | "type"
                    | "required"
                    | "const"
                    | "enum"
                    | "pattern"
                    | "multipleOf"
                    | "maximum"
                    | "minimum"
                    | "exclusiveMaximum"
                    | "exclusiveMinimum"
                    | "minLength"
                    | "maxLength"
                    | "minProperties"
                    | "maxProperties"
                    | "minItems"
                    | "maxItems"
                    | "uniqueItems"
            )
        }) {
            self.conjunction(schema)?
        } else {
            self.reduce_opaque(schema)?
        };
        self.replace(schema, value, defining);
        Some(value)
    }

    fn reduce_opaque(&mut self, schema: &mut Value) -> Option<Predicate> {
        // An unrecognized applicator can be an opaque predicate if all of
        // its descendants are assertions. Annotation carriers stay in place.
        let mut pure = assertion_keywords(schema.as_object()?);
        visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
            pure &= self.reduce(child, false).is_some();
        });
        pure.then(|| self.atom(schema))
    }

    fn atom(&mut self, atom: &Value) -> Predicate {
        let hash = value_eq_hash(atom);
        if let Some(bucket) = self.atoms.get(&hash) {
            for (existing, predicate) in bucket.as_slice() {
                if existing == atom {
                    return *predicate;
                }
            }
        }
        let value = self.diagrams.assertions(atom);
        match self.atoms.entry(hash) {
            Entry::Occupied(mut entry) => entry.get_mut().push((atom.clone(), value)),
            Entry::Vacant(entry) => {
                entry.insert(ExactValueBucket::One((atom.clone(), value)));
            }
        }
        value
    }

    fn conjunction(&mut self, schema: &mut Value) -> Option<Predicate> {
        let object = schema.as_object()?;
        let has_not = object.contains_key("not");
        let has_props = object.contains_key("properties");
        if !has_not && !has_props {
            return Some(self.atom(schema));
        }
        let child_keys = usize::from(has_not) + usize::from(has_props);
        let scalar_count = object.len().saturating_sub(child_keys);
        let mut result = Some(if scalar_count == 0 {
            Predicate::TRUE
        } else if scalar_count == 1 && object.get("type").and_then(Value::as_str) == Some("object")
        {
            if let Some(known) = self.type_object_predicate {
                known
            } else {
                let pred = self.atom(&json!({"type": "object"}));
                self.type_object_predicate = Some(pred);
                pred
            }
        } else {
            let scalar = object
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "not" | "properties"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Map<_, _>>();
            self.atom(&Value::Object(scalar))
        });
        let object = schema.as_object_mut()?;
        if let Some(child) = object.get_mut("not") {
            let other = self.reduce(child, false);
            result = result
                .zip(other)
                .map(|(a, b)| self.diagrams.select(a, !b, Predicate::FALSE));
        }
        if let Some(properties) = object.get_mut("properties") {
            for (key, child) in properties.as_object_mut()? {
                let other = self
                    .reduce(child, false)
                    .map(|b| self.diagrams.property(key, b));
                result = result
                    .zip(other)
                    .map(|(a, b)| self.diagrams.select(a, b, Predicate::FALSE));
            }
        }
        result
    }

    fn junction(&mut self, schema: &mut Value, keyword: &str, all: bool) -> Option<Predicate> {
        let arms = schema.get_mut(keyword)?.as_array_mut()?;
        let mut result = if all {
            Predicate::TRUE
        } else {
            Predicate::FALSE
        };
        let mut retained = Vec::with_capacity(arms.len());
        let mut meanings = Vec::with_capacity(arms.len());
        let mut pure = true;
        for mut arm in std::mem::take(arms) {
            let other = self.reduce(&mut arm, false);
            if let Some(value) = other {
                let next = if all {
                    self.diagrams.select(result, value, Predicate::FALSE)
                } else {
                    self.diagrams.select(result, Predicate::TRUE, value)
                };
                if next == result {
                    continue;
                }
                result = next;
            } else {
                pure = false;
            }
            meanings.push(other);
            retained.push(arm);
        }
        if !pure {
            *arms = retained;
            return None;
        }
        let mut pure_meanings: Vec<Option<Predicate>> =
            meanings.into_iter().map(Option::unwrap).map(Some).collect();
        if retained.len() >= 2 && retained.len() == pure_meanings.len() {
            self.prune_redundant_arms(&mut retained, &mut pure_meanings, all, result);
            self.simplify_junction_care_sets(&mut retained, &mut pure_meanings, all);
        }
        if let Some(index) = pure_meanings.iter().position(|&v| v == Some(result))
            && let Some(operand) = retained.get_mut(index)
        {
            *schema = operand.take();
            return Some(result);
        }
        if retained.len() == 1
            && let Some(only) = retained.pop()
        {
            *schema = only;
            return Some(result);
        }
        *arms = retained;
        Some(result)
    }

    fn combine_try(&mut self, left: Predicate, right: Predicate, all: bool) -> Option<Predicate> {
        if all {
            self.diagrams.try_and(left, right, COMBINE_BUDGET)
        } else {
            self.diagrams.try_or(left, right, COMBINE_BUDGET)
        }
    }

    /// Drops any arm whose meaning is already implied (for `allOf`) or covered (for `anyOf`)
    /// by the combination of the remaining arms.
    fn prune_redundant_arms(
        &mut self,
        retained: &mut Vec<Value>,
        meanings: &mut Vec<Option<Predicate>>,
        all: bool,
        whole: Predicate,
    ) {
        let len = retained.len();
        if !(2..=PRUNE_MAX_ARMS).contains(&len) {
            return;
        }
        let identity = if all {
            Predicate::TRUE
        } else {
            Predicate::FALSE
        };
        let mut suffix: Vec<Option<Predicate>> = vec![None; len + 1];
        if let Some(slot) = suffix.get_mut(len) {
            *slot = Some(identity);
        }
        for i in (0..len).rev() {
            let Some(&next) = suffix.get(i + 1).and_then(Option::as_ref) else {
                break;
            };
            let Some(pred) = meanings.get(i).copied().flatten() else {
                break;
            };
            if let Some(combined) = self.combine_try(pred, next, all)
                && let Some(slot) = suffix.get_mut(i)
            {
                *slot = Some(combined);
            }
        }
        let mut prefix = Some(identity);
        let mut keep = vec![true; len];
        let mut dropped = false;
        for i in 0..len {
            let Some(pred) = meanings.get(i).copied().flatten() else {
                break;
            };
            let others = prefix
                .zip(suffix.get(i + 1).copied().flatten())
                .and_then(|(pre, suf)| self.combine_try(pre, suf, all));
            if others == Some(whole) {
                if let Some(slot) = keep.get_mut(i) {
                    *slot = false;
                    dropped = true;
                }
                continue;
            }
            prefix = prefix.and_then(|pre| self.combine_try(pre, pred, all));
        }
        if dropped {
            let mut idx = 0usize;
            retained.retain(|_| {
                let ok = keep.get(idx).copied().unwrap_or(true);
                idx += 1;
                ok
            });
            idx = 0;
            meanings.retain(|_| {
                let ok = keep.get(idx).copied().unwrap_or(true);
                idx += 1;
                ok
            });
        }
    }

    fn build_care_set_suffix(
        &mut self,
        meanings: &[Option<Predicate>],
        all: bool,
        identity: Predicate,
    ) -> Vec<Option<Predicate>> {
        let len = meanings.len();
        if len > CARE_SET_MAX_ARMS {
            return Vec::new();
        }
        let mut suf = vec![None; len + 1];
        if let Some(slot) = suf.get_mut(len) {
            *slot = Some(identity);
        }
        for i in (0..len).rev() {
            let Some(&next) = suf.get(i + 1).and_then(Option::as_ref) else {
                break;
            };
            let Some(pred) = meanings.get(i).copied().flatten() else {
                break;
            };
            if let Some(combined) = self.combine_try(pred, next, all)
                && let Some(slot) = suf.get_mut(i)
            {
                *slot = Some(combined);
            }
        }
        suf
    }

    /// Simplifies compound arms of a pure junction under the care-set implied by sibling arms.
    fn simplify_junction_care_sets(
        &mut self,
        retained: &mut Vec<Value>,
        meanings: &mut Vec<Option<Predicate>>,
        all: bool,
    ) {
        let len = retained.len();
        if len < 2 {
            return;
        }
        let identity = if all {
            Predicate::TRUE
        } else {
            Predicate::FALSE
        };
        let suffix = self.build_care_set_suffix(meanings, all, identity);
        let mut order: Vec<usize> = (0..len).collect();
        if len > CARE_SET_MAX_ARMS {
            order.sort_by_key(|&i| {
                retained
                    .get(i)
                    .map_or(0, helm_schema_json_schema_walk::compact_json_byte_len)
            });
        }
        let mut known_facts: AHashSet<Predicate> = AHashSet::new();
        let mut prefix = Some(identity);
        let mut any_dropped = false;
        let mut keep = vec![true; len];
        for i in order {
            let Some(orig_pred) = meanings.get(i).copied().flatten() else {
                prefix = None;
                continue;
            };
            let ctx = if len <= CARE_SET_MAX_ARMS {
                prefix
                    .zip(suffix.get(i + 1).copied().flatten())
                    .and_then(|(pre, suf)| self.combine_try(pre, suf, all))
                    .map_or(Predicate::TRUE, |others| if all { others } else { !others })
            } else {
                Predicate::TRUE
            };
            let is_compound = retained.get(i).is_some_and(is_inline_boolean_compound);
            let mut final_pred = Some(orig_pred);
            if is_compound
                && (ctx != Predicate::TRUE || !known_facts.is_empty())
                && let Some(arm) = retained.get_mut(i)
            {
                let (changed, new_pred_opt) =
                    self.simplify_under_context_inner(arm, ctx, &known_facts);
                if changed {
                    if let Some(new_pred) = new_pred_opt {
                        final_pred = Some(new_pred);
                        if let Some(slot) = meanings.get_mut(i) {
                            *slot = Some(new_pred);
                        }
                        if new_pred == identity {
                            if let Some(slot) = keep.get_mut(i) {
                                *slot = false;
                                any_dropped = true;
                            }
                            continue;
                        }
                    } else {
                        // A context-dependent rewrite whose new standalone predicate is unknown
                        // must invalidate `meanings[i]` and `prefix` so neither the single-arm
                        // collapse nor any later arm relies on the stale pre-rewrite meaning.
                        final_pred = None;
                        if let Some(slot) = meanings.get_mut(i) {
                            *slot = None;
                        }
                    }
                }
            }
            if let Some(pred) = final_pred {
                known_facts.insert(if all { pred } else { !pred });
                prefix = prefix.and_then(|pre| self.combine_try(pre, pred, all));
            } else {
                prefix = None;
            }
        }
        if any_dropped {
            let mut idx = 0usize;
            retained.retain(|_| {
                let ok = keep.get(idx).copied().unwrap_or(true);
                idx += 1;
                ok
            });
            idx = 0;
            meanings.retain(|_| {
                let ok = keep.get(idx).copied().unwrap_or(true);
                idx += 1;
                ok
            });
        }
    }

    fn lookup_atom(&self, schema: &Value) -> Option<Predicate> {
        let hash = value_eq_hash(schema);
        let bucket = self.atoms.get(&hash)?;
        for (existing, predicate) in bucket.as_slice() {
            if existing == schema {
                return Some(*predicate);
            }
        }
        None
    }

    fn implied_constant(
        &mut self,
        pred: Predicate,
        ctx: Predicate,
        facts: &AHashSet<Predicate>,
    ) -> Option<bool> {
        if pred == Predicate::TRUE
            || facts.contains(&pred)
            || (ctx != Predicate::TRUE
                && self
                    .diagrams
                    .try_implies(ctx, pred, IMPLIES_BUDGET, &mut self.unsat_scratch)
                    == Some(true))
        {
            return Some(true);
        }
        if pred == Predicate::FALSE
            || facts.contains(&!pred)
            || (ctx != Predicate::TRUE
                && self
                    .diagrams
                    .try_implies(ctx, !pred, IMPLIES_BUDGET, &mut self.unsat_scratch)
                    == Some(true))
        {
            return Some(false);
        }
        None
    }

    fn simplify_under_context(
        &mut self,
        node: &mut Value,
        ctx: Predicate,
        facts: &AHashSet<Predicate>,
    ) -> bool {
        self.simplify_under_context_inner(node, ctx, facts).0
    }

    /// Single-pass bottom-up context simplification: visits each subschema at most once,
    /// returning `(changed, pure_predicate)`.
    fn simplify_under_context_inner(
        &mut self,
        node: &mut Value,
        ctx: Predicate,
        facts: &AHashSet<Predicate>,
    ) -> (bool, Option<Predicate>) {
        if let Some(b) = node.as_bool() {
            return (
                false,
                Some(if b { Predicate::TRUE } else { Predicate::FALSE }),
            );
        }
        let Some(object) = node.as_object() else {
            return (false, None);
        };
        if object.is_empty() {
            return (false, Some(Predicate::TRUE));
        }
        if object.len() == 1
            && let Some((key, val)) = object.iter().next()
        {
            match key.as_str() {
                "$ref" => {
                    let pred = val.as_str().and_then(|r| self.references.get(r).copied());
                    if let Some(p) = pred
                        && let Some(b) = self.implied_constant(p, ctx, facts)
                    {
                        *node = Value::Bool(b);
                        return (
                            true,
                            Some(if b { Predicate::TRUE } else { Predicate::FALSE }),
                        );
                    }
                    return (false, pred);
                }
                "not" => {
                    let Some(inner) = node.as_object_mut().and_then(|o| o.get_mut("not")) else {
                        return (false, None);
                    };
                    let (mut changed, inner_pred) =
                        self.simplify_under_context_inner(inner, ctx, facts);
                    if changed {
                        if let Some(b) = inner.as_bool() {
                            *node = Value::Bool(!b);
                            return (
                                true,
                                Some(if b { Predicate::FALSE } else { Predicate::TRUE }),
                            );
                        }
                        if let Some(inner_obj) = inner.as_object_mut()
                            && inner_obj.len() == 1
                            && let Some(double_inner) = inner_obj.remove("not")
                        {
                            *node = double_inner;
                        }
                    }
                    let pred = inner_pred.map(|p| !p);
                    if let Some(p) = pred
                        && let Some(b) = self.implied_constant(p, ctx, facts)
                    {
                        *node = Value::Bool(b);
                        changed = true;
                        return (
                            changed,
                            Some(if b { Predicate::TRUE } else { Predicate::FALSE }),
                        );
                    }
                    return (changed, pred);
                }
                "allOf" | "anyOf" => {
                    let all = key == "allOf";
                    return self.simplify_junction_under_context(node, all, ctx, facts);
                }
                _ => {}
            }
        }
        if object.contains_key("if")
            && object
                .keys()
                .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
        {
            return self.simplify_if_under_context(node, ctx, facts);
        }
        let pred = self.lookup_atom(node);
        if let Some(p) = pred
            && let Some(b) = self.implied_constant(p, ctx, facts)
        {
            *node = Value::Bool(b);
            return (
                true,
                Some(if b { Predicate::TRUE } else { Predicate::FALSE }),
            );
        }
        (false, pred)
    }

    fn simplify_junction_under_context(
        &mut self,
        node: &mut Value,
        all: bool,
        ctx: Predicate,
        facts: &AHashSet<Predicate>,
    ) -> (bool, Option<Predicate>) {
        let kw = if all { "allOf" } else { "anyOf" };
        let Some(arms) = node.get_mut(kw).and_then(Value::as_array_mut) else {
            return (false, None);
        };
        let mut changed = false;
        let mut local_ctx = ctx;
        let refine_local = all && arms.len() <= 16;
        let mut all_pure = true;
        let mut combined = Some(if all {
            Predicate::TRUE
        } else {
            Predicate::FALSE
        });
        for arm in arms.iter_mut() {
            let (arm_changed, arm_pred) = self.simplify_under_context_inner(arm, local_ctx, facts);
            changed |= arm_changed;
            if let Some(p) = arm_pred {
                if refine_local && let Some(next) = self.diagrams.try_and(local_ctx, p, 32) {
                    local_ctx = next;
                }
                combined = combined.and_then(|acc| self.combine_try(acc, p, all));
            } else {
                all_pure = false;
                combined = None;
            }
        }
        if changed {
            let absorbing = !all;
            let identity = all;
            if arms.iter().any(|arm| arm.as_bool() == Some(absorbing)) && all_pure {
                *node = Value::Bool(absorbing);
                return (
                    true,
                    Some(if absorbing {
                        Predicate::TRUE
                    } else {
                        Predicate::FALSE
                    }),
                );
            }
            arms.retain(|arm| arm.as_bool() != Some(identity));
            if arms.is_empty() {
                *node = Value::Bool(identity);
                return (
                    true,
                    Some(if identity {
                        Predicate::TRUE
                    } else {
                        Predicate::FALSE
                    }),
                );
            }
            if arms.len() == 1
                && let Some(only) = arms.pop()
            {
                *node = only;
            }
        }
        if let Some(p) = combined
            && let Some(b) = self.implied_constant(p, ctx, facts)
        {
            *node = Value::Bool(b);
            return (
                true,
                Some(if b { Predicate::TRUE } else { Predicate::FALSE }),
            );
        }
        (changed, combined)
    }

    fn simplify_if_under_context(
        &mut self,
        node: &mut Value,
        ctx: Predicate,
        facts: &AHashSet<Predicate>,
    ) -> (bool, Option<Predicate>) {
        let Some(object) = node.as_object_mut() else {
            return (false, None);
        };
        let Some(cond) = object.get_mut("if") else {
            return (false, None);
        };
        let (mut changed, cond_pred) = self.simplify_under_context_inner(cond, ctx, facts);
        if let Some(b) = object.get("if").and_then(Value::as_bool) {
            let branch = if b {
                object.remove("then")
            } else {
                object.remove("else")
            };
            *node = branch.unwrap_or(Value::Bool(true));
            let (_, branch_pred) = self.simplify_under_context_inner(node, ctx, facts);
            return (true, branch_pred);
        }
        let then_ctx = cond_pred
            .and_then(|g| self.diagrams.try_and(ctx, g, 32))
            .unwrap_or(ctx);
        let else_ctx = cond_pred
            .and_then(|g| self.diagrams.try_and(ctx, !g, 32))
            .unwrap_or(ctx);
        let then_pred = if let Some(then_node) = object.get_mut("then") {
            let (c, p) = self.simplify_under_context_inner(then_node, then_ctx, facts);
            changed |= c;
            p
        } else {
            Some(Predicate::TRUE)
        };
        let else_pred = if let Some(else_node) = object.get_mut("else") {
            let (c, p) = self.simplify_under_context_inner(else_node, else_ctx, facts);
            changed |= c;
            p
        } else {
            Some(Predicate::TRUE)
        };
        let pred = cond_pred
            .zip(then_pred)
            .zip(else_pred)
            .and_then(|((g, y), n)| self.diagrams.try_ite(g, y, n, COMBINE_BUDGET));
        if let Some(p) = pred
            && let Some(b) = self.implied_constant(p, ctx, facts)
        {
            *node = Value::Bool(b);
            return (
                true,
                Some(if b { Predicate::TRUE } else { Predicate::FALSE }),
            );
        }
        (changed, pred)
    }

    fn conditional(&mut self, schema: &mut Value) -> Option<Predicate> {
        let guard = self.reduce(schema.get_mut("if")?, false);
        if let Some(guard_pred) = guard {
            let empty_facts = AHashSet::new();
            if let Some(then_node) = schema.get_mut("then")
                && is_inline_boolean_compound(then_node)
            {
                self.simplify_under_context(then_node, guard_pred, &empty_facts);
            }
            if let Some(else_node) = schema.get_mut("else")
                && is_inline_boolean_compound(else_node)
            {
                self.simplify_under_context(else_node, !guard_pred, &empty_facts);
            }
        }
        let yes = schema
            .get_mut("then")
            .map_or(Some(Predicate::TRUE), |child| self.reduce(child, false));
        let no = schema
            .get_mut("else")
            .map_or(Some(Predicate::TRUE), |child| self.reduce(child, false));
        let result = self.diagrams.select(guard?, yes?, no?);
        for (key, value) in [("if", guard), ("then", yes), ("else", no)] {
            if Some(result) == value
                && let Some(operand) = schema.get_mut(key)
            {
                *schema = operand.take();
                break;
            }
        }
        Some(result)
    }

    fn replace(&mut self, schema: &mut Value, value: Predicate, defining: bool) {
        if value == Predicate::TRUE || value == Predicate::FALSE {
            *schema = Value::Bool(value == Predicate::TRUE);
            return;
        }
        let cost = shortened_cost(schema);
        if cost < 19 {
            match self.leaves.entry(value) {
                Entry::Occupied(mut entry) => {
                    let (leaf, leaf_cost) = entry.get_mut();
                    if *leaf_cost > cost {
                        *leaf = schema.clone();
                        *leaf_cost = cost;
                    } else if *leaf_cost < cost {
                        schema.clone_from(leaf);
                        return;
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert((schema.clone(), cost));
                }
            }
            if defining && let Some(name) = self.names.get(&value) {
                *schema = json!({"$ref": name});
            }
            return;
        }
        if let Some((leaf, leaf_cost)) = self.leaves.get(&value)
            && *leaf_cost < cost
        {
            schema.clone_from(leaf);
        } else if let Some(name) = self.names.get(&value) {
            *schema = json!({"$ref": name});
        } else if cost > 27
            && let Some(name) = self.names.get(&!value)
        {
            *schema = json!({"not": {"$ref": name}});
        }
    }
}

fn is_inline_boolean_compound(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    if object.len() == 1 {
        return object
            .keys()
            .next()
            .is_some_and(|k| matches!(k.as_str(), "allOf" | "anyOf" | "not"));
    }
    object.contains_key("if")
        && object
            .keys()
            .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
}
