//! An assertion can use only facts that hold at every live use on the same instance.

use std::rc::Rc;

use ahash::{AHashMap, RandomState};
use indexmap::IndexMap;

use super::rule::{Op, Rule};

// Stop learning or proving when a condition is wide. Unknown tests stay in place.
const LIMIT: usize = 384;

#[derive(Default, Clone)]
struct Facts(Rc<IndexMap<usize, bool, RandomState>>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Proof {
    Known(bool),
    Test(usize),
}

impl Facts {
    fn learn(&mut self, rules: &[Rule], id: usize, value: bool) -> Option<()> {
        if self.0.len() >= LIMIT || self.0.contains_key(&id) {
            return Some(());
        }
        Rc::make_mut(&mut self.0).insert(id, value);
        let rule = rules.get(id)?;
        if rule.op == Op::Not {
            self.learn(rules, *rule.edges.first()?, !value)?;
        } else if rule.op == if value { Op::All } else { Op::Any } {
            for &edge in &rule.edges {
                self.learn(rules, edge, value)?;
                if self.0.len() >= LIMIT {
                    break;
                }
            }
        }
        Some(())
    }

    fn prove(&self, rules: &[Rule], id: usize, seen: &mut AHashMap<usize, Proof>) -> Option<Proof> {
        if let Some(&known) = self.0.get(&id) {
            return Some(Proof::Known(known));
        }
        if let Some(&known) = seen.get(&id) {
            return Some(known);
        }
        if self.0.is_empty() || seen.len() >= LIMIT {
            return Some(Proof::Test(id));
        }
        let rule = rules.get(id)?;
        let result = match rule.op {
            Op::Constant(value) => Proof::Known(value),
            Op::Not => {
                seen.insert(id, Proof::Test(id));
                match self.prove(rules, *rule.edges.first()?, seen)? {
                    Proof::Known(value) => Proof::Known(!value),
                    Proof::Test(_) => Proof::Test(id),
                }
            }
            Op::All | Op::Any => {
                seen.insert(id, Proof::Test(id));
                let neutral = rule.op == Op::All;
                let mut result = Proof::Known(neutral);
                for &edge in &rule.edges {
                    let child = self.prove(rules, edge, seen)?;
                    if child == Proof::Known(!neutral) {
                        result = child;
                        break;
                    }
                    if child != Proof::Known(neutral) {
                        result = if result == Proof::Known(neutral) || result == child {
                            child
                        } else {
                            Proof::Test(id)
                        };
                    }
                    if seen.len() >= LIMIT {
                        return Some(Proof::Test(id));
                    }
                }
                result
            }
            Op::Field(_) | Op::Branch | Op::Other(_) => return Some(Proof::Test(id)),
        };
        seen.insert(id, result);
        Some(result)
    }

    fn send(&self, rules: &[Rule], incoming: &mut [Option<Self>], id: usize) -> Option<()> {
        // Direct hits are settled by the parent. Leaves have no further uses to inform.
        if rules.get(id)?.edges.is_empty() {
            return Some(());
        }
        let slot = incoming.get_mut(id)?;
        if let Some(common) = slot {
            Rc::make_mut(&mut common.0).retain(|key, value| self.0.get(key) == Some(value));
        } else {
            *slot = Some(self.clone());
        }
        Some(())
    }

    fn visit(
        mut self,
        rules: &[Rule],
        parent: usize,
        changes: &mut Vec<(usize, Rule)>,
        incoming: &mut [Option<Self>],
    ) -> Option<()> {
        let rule = rules.get(parent)?;
        match &rule.op {
            Op::All | Op::Any => {
                let neutral = rule.op == Op::All;
                let mut seen = AHashMap::default();
                let mut kept = Vec::new();
                for &id in &rule.edges {
                    seen.clear();
                    match self.prove(rules, id, &mut seen)? {
                        Proof::Known(value) if value == neutral => {}
                        Proof::Known(value) => {
                            changes.push((
                                parent,
                                Rule {
                                    op: Op::Constant(value),
                                    edges: Vec::new(),
                                },
                            ));
                            return Some(());
                        }
                        Proof::Test(test) => {
                            self.send(rules, incoming, test)?;
                            kept.push(test);
                            self.learn(rules, id, neutral)?;
                        }
                    }
                }
                if kept != rule.edges {
                    let op = if neutral { Op::All } else { Op::Any };
                    changes.push((parent, Rule { op, edges: kept }));
                }
            }
            Op::Not => self.send(rules, incoming, *rule.edges.first()?)?,
            Op::Branch => {
                let [otherwise @ .., test, yes] = rule.edges.as_slice() else {
                    return None;
                };
                self.send(rules, incoming, *test)?;
                if let [no] = otherwise {
                    let mut negative = self.clone();
                    negative.learn(rules, *test, false)?;
                    negative.send(rules, incoming, *no)?;
                }
                self.learn(rules, *test, true)?;
                self.send(rules, incoming, *yes)?;
            }
            Op::Field(key) => {
                let mut field = Self::default();
                for (&id, &value) in self.0.iter() {
                    let known = rules.get(id)?;
                    if let Op::Field(name) = &known.op
                        && name == key
                    {
                        field.learn(rules, *known.edges.first()?, value)?;
                    }
                }
                field.send(rules, incoming, *rule.edges.first()?)?;
            }
            Op::Other(_) | Op::Constant(_) => {
                for &id in &rule.edges {
                    Self::default().send(rules, incoming, id)?;
                }
            }
        }
        Some(())
    }
}

pub(super) fn specialize(rules: &mut [Rule], root: usize, recursive: &[usize]) -> Option<()> {
    let mut incoming = vec![None; rules.len()];
    for &entry in recursive.iter().chain([&root]) {
        incoming.get_mut(entry)?.replace(Facts::default());
    }
    // A fact about an earlier sibling can name a rule anywhere in the graph.
    // Keep its original meaning until all callers have contributed their facts.
    let mut changes = Vec::new();
    for id in (0..rules.len()).rev() {
        let Some(facts) = incoming.get_mut(id)?.take() else {
            continue;
        };
        if let Some(&value) = facts.0.get(&id) {
            changes.push((
                id,
                Rule {
                    op: Op::Constant(value),
                    edges: Vec::new(),
                },
            ));
        } else {
            facts.visit(rules, id, &mut changes, &mut incoming)?;
        }
    }
    for (id, rule) in changes {
        *rules.get_mut(id)? = rule;
    }
    Some(())
}
