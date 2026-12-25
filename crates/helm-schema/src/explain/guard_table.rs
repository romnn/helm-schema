//! The guards one report cites, each written once.

use std::collections::HashMap;
use std::sync::Arc;

use helm_schema_core::{
    ConditionalGuard, GuardConjunction, RequirementCondition, RequirementConditionNode,
    RequirementDecision, RequirementGuard,
};
use serde_json::{Map, Value, json};

/// Executed requirements share most of their parts, and written out in place one path's guards
/// repeat them millions of times. A compound guard inside another one is an entry of this table
/// instead, and `{"guard": n}` cites entry `n`.
#[derive(Default)]
pub(crate) struct GuardTable<'a> {
    entries: Vec<Value>,
    positions: HashMap<String, usize>,
    operands: HashMap<OperandId, Value>,
    borrowed: std::marker::PhantomData<&'a ConditionalGuard>,
}

/// Where a shared operand is stored while the table borrows the evidence.
#[derive(PartialEq, Eq, Hash)]
enum OperandId {
    Guard(*const ConditionalGuard),
    Parts(*const Vec<ConditionalGuard>, Junction),
    Decisions(*const RequirementGuard),
    Node { arena: usize, id: usize },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Junction {
    All,
    Any,
}

impl Junction {
    fn write(self, parts: Vec<Value>) -> Value {
        let name = match self {
            Self::All => "all_of",
            Self::Any => "any_of",
        };
        Value::Object(Map::from_iter([(name.to_owned(), Value::Array(parts))]))
    }
}

impl<'a> GuardTable<'a> {
    pub(crate) fn into_entries(self) -> Vec<Value> {
        self.entries
    }

    pub(crate) fn conjunction(
        &mut self,
        guards: &'a GuardConjunction,
    ) -> Result<Vec<Value>, serde_json::Error> {
        guards.iter().map(|guard| self.guard(guard)).collect()
    }

    fn guard(&mut self, guard: &'a ConditionalGuard) -> Result<Value, serde_json::Error> {
        Ok(match guard {
            ConditionalGuard::Not(negated) => json!({ "not": self.operand(negated)? }),
            ConditionalGuard::AllOf(parts) => Junction::All.write(self.operands(parts)?),
            ConditionalGuard::AnyOf(parts) => Junction::Any.write(self.operands(parts)?),
            ConditionalGuard::Decision(graph) => json!({
                "decision": {
                    "root": self.decisions(graph)?,
                    "projection_exact": graph.projection_is_exact(),
                },
            }),
            ConditionalGuard::Requirement(condition) => json!({
                "requirement": {
                    "root": self.requirement(condition)?,
                    "projection_exact": condition.projection_is_exact(),
                },
            }),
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
            | ConditionalGuard::MinMembers { .. }
            | ConditionalGuard::Validity(_) => serde_json::to_value(guard)?,
        })
    }

    fn operands(&mut self, parts: &'a [ConditionalGuard]) -> Result<Vec<Value>, serde_json::Error> {
        parts.iter().map(|part| self.operand(part)).collect()
    }

    /// `guard` inside another guard: a compound one is cited, any other is written in place.
    fn operand(&mut self, guard: &'a ConditionalGuard) -> Result<Value, serde_json::Error> {
        let id = match guard {
            ConditionalGuard::Not(negated) => OperandId::Guard(Arc::as_ptr(negated)),
            ConditionalGuard::AllOf(parts) => OperandId::Parts(Arc::as_ptr(parts), Junction::All),
            ConditionalGuard::AnyOf(parts) => OperandId::Parts(Arc::as_ptr(parts), Junction::Any),
            ConditionalGuard::Decision(_) | ConditionalGuard::Requirement(_) => {
                let written = self.guard(guard)?;
                return Ok(self.cite(written));
            }
            _ => return self.guard(guard),
        };
        if let Some(cited) = self.operands.get(&id) {
            return Ok(cited.clone());
        }
        let written = self.guard(guard)?;
        let cited = self.cite(written);
        self.operands.insert(id, cited.clone());
        Ok(cited)
    }

    fn decisions(&mut self, graph: &'a Arc<RequirementGuard>) -> Result<Value, serde_json::Error> {
        let id = OperandId::Decisions(Arc::as_ptr(graph));
        if let Some(cited) = self.operands.get(&id) {
            return Ok(cited.clone());
        }
        // Positions zero and one are the terminals.
        let mut cited = vec![Value::Bool(false), Value::Bool(true)];
        for decision in graph.decisions() {
            let written = self.decision(decision, |child| {
                cited.get(child).cloned().unwrap_or(Value::Null)
            })?;
            cited.push(self.cite(json!({ "decision": written })));
        }
        let root = cited.get(graph.root()).cloned().unwrap_or(Value::Null);
        self.operands.insert(id, root.clone());
        Ok(root)
    }

    fn decision(
        &mut self,
        decision: &'a RequirementDecision,
        child: impl Fn(usize) -> Value,
    ) -> Result<Value, serde_json::Error> {
        let RequirementDecision {
            test,
            when_true,
            when_false,
        } = decision;
        Ok(json!({
            "test": self.operand(test)?,
            "when_true": child(*when_true),
            "when_false": child(*when_false),
        }))
    }

    fn requirement(
        &mut self,
        condition: &'a RequirementCondition,
    ) -> Result<Value, serde_json::Error> {
        let arena = condition.arena_id();
        let mut cited = HashMap::new();
        for id in condition.reachable_ids() {
            let Some(node) = condition.node(id) else {
                continue;
            };
            let key = OperandId::Node { arena, id };
            if let Some(known) = self.operands.get(&key) {
                cited.insert(id, known.clone());
                continue;
            }
            let child = |child: usize| cited.get(&child).cloned().unwrap_or(Value::Null);
            let children = |parts: &[usize]| parts.iter().copied().map(child).collect();
            let value = match node {
                RequirementConditionNode::False => Value::Bool(false),
                RequirementConditionNode::True => Value::Bool(true),
                RequirementConditionNode::Guard(guard) => self.operand(guard)?,
                RequirementConditionNode::And(parts) => {
                    self.cite(Junction::All.write(children(parts)))
                }
                RequirementConditionNode::Or(parts) => {
                    self.cite(Junction::Any.write(children(parts)))
                }
                RequirementConditionNode::Decision(decision) => {
                    let written = self.decision(decision, child)?;
                    self.cite(json!({ "decision": written }))
                }
                RequirementConditionNode::Split(decision) => {
                    let written = self.decision(decision, child)?;
                    self.cite(json!({ "split": written }))
                }
            };
            self.operands.insert(key, value.clone());
            cited.insert(id, value);
        }
        Ok(cited.get(&condition.root()).cloned().unwrap_or(Value::Null))
    }

    /// Two guards that read the same share one entry, whether or not they share their storage.
    fn cite(&mut self, written: Value) -> Value {
        let next = self.entries.len();
        let position = *self.positions.entry(written.to_string()).or_insert(next);
        if position == next {
            self.entries.push(written);
        }
        json!({ "guard": position })
    }
}
