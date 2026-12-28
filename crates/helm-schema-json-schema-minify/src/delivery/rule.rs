//! Rebuild each assertion from the residual tests at its children.

use ahash::{AHashSet, RandomState};
use indexmap::IndexSet;
use serde_json::{Value, json};

#[derive(Debug, Hash, PartialEq, Eq)]
pub(super) enum Op {
    Constant(bool),
    Not,
    All,
    Any,
    Branch,
    Field(String),
    Other(Value),
}

#[derive(Debug, Hash, PartialEq, Eq)]
pub(super) struct Rule {
    pub op: Op,
    pub edges: Vec<usize>,
}

impl Rule {
    pub fn new(body: Value, edges: Vec<usize>) -> Self {
        let op = match &body {
            Value::Bool(value) => Op::Constant(*value),
            Value::Object(map) if map.is_empty() => Op::Constant(true),
            Value::Object(map) if map.len() == 1 && map.contains_key("not") => Op::Not,
            Value::Object(map) if map.len() == 1 && map.contains_key("allOf") => Op::All,
            Value::Object(map) if map.len() == 1 && map.contains_key("anyOf") => Op::Any,
            Value::Object(map)
                if map.keys().map(String::as_str).eq(["if", "then"])
                    || map.keys().map(String::as_str).eq(["else", "if", "then"]) =>
            {
                Op::Branch
            }
            Value::Object(map)
                if map.len() == 1
                    && let Some(fields) = map.get("properties").and_then(Value::as_object)
                    && fields.len() == 1
                    && edges.len() == 1
                    && let Some(key) = fields.keys().next() =>
            {
                Op::Field(key.clone())
            }
            _ => Op::Other(body),
        };
        Self { op, edges }
    }

    pub fn into_parts(self) -> (Value, Vec<usize>) {
        let Self { op, edges } = self;
        let body = match op {
            Op::Constant(value) => Value::Bool(value),
            Op::All => json!({"allOf":vec![false;edges.len()]}),
            Op::Any => json!({"anyOf":vec![false;edges.len()]}),
            Op::Branch if edges.len() == 3 => json!({"else":false,"if":false,"then":false}),
            Op::Branch => json!({"if":false,"then":false}),
            Op::Not => json!({"not":false}),
            Op::Field(key) => json!({"properties":{(key):false}}),
            Op::Other(body) => body,
        };
        (body, edges)
    }
}

#[derive(Default)]
pub(super) struct Rules(IndexSet<Rule, RandomState>);

impl Rules {
    pub fn insert(&mut self, rule: Rule) -> usize {
        let (id, _) = self.0.insert_full(rule);
        id
    }

    pub fn ordered(self) -> impl Iterator<Item = Rule> {
        self.0.into_iter()
    }

    fn get(&self, id: usize) -> Option<&Rule> {
        self.0.get_index(id)
    }

    fn constant(&mut self, value: bool) -> usize {
        self.insert(Rule {
            op: Op::Constant(value),
            edges: Vec::new(),
        })
    }

    fn negate(&mut self, id: usize) -> Option<usize> {
        let child = self.get(id)?;
        Some(match child.op {
            Op::Constant(value) => self.constant(!value),
            Op::Not => *child.edges.first()?,
            _ => self.insert(Rule {
                op: Op::Not,
                edges: vec![id],
            }),
        })
    }

    pub fn reduce(&mut self, mut rule: Rule) -> Option<usize> {
        match rule.op {
            Op::Not => return self.negate(*rule.edges.first()?),
            Op::All | Op::Any => {
                let neutral = rule.op == Op::All;
                let mut seen = AHashSet::default();
                rule.edges.retain(|&id| {
                    seen.insert(id) && !self.get(id).is_some_and(|r| r.op == Op::Constant(neutral))
                });
                for &id in &rule.edges {
                    let child = self.get(id)?;
                    if child.op == Op::Constant(!neutral)
                        || child.op == Op::Not && seen.contains(child.edges.first()?)
                    {
                        return Some(self.constant(!neutral));
                    }
                }
                match rule.edges.as_slice() {
                    [] => return Some(self.constant(neutral)),
                    [only] => return Some(*only),
                    _ => {}
                }
            }
            Op::Branch => {
                let [otherwise @ .., test, yes] = rule.edges.as_slice() else {
                    return None;
                };
                let no = otherwise
                    .first()
                    .copied()
                    .unwrap_or_else(|| self.constant(true));
                if no == *yes || self.get(*test)?.op == Op::Constant(true) {
                    return Some(*yes);
                }
                if self.get(*test)?.op == Op::Constant(false) {
                    return Some(no);
                }
                if !otherwise.is_empty() && self.get(no)?.op == Op::Constant(true) {
                    rule.edges.remove(0);
                }
            }
            Op::Field(_) | Op::Constant(_) | Op::Other(_) => {}
        }
        Some(self.insert(rule))
    }
}
