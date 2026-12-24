use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{GuardValue, Predicate};

use super::{Arena, Coverage, Datum, Field, FrozenTest, Leaf, Reach, ScalarType, Value, ValueNode};
use crate::value::scalar_value::ScalarContent;

impl FrozenTest {
    pub(super) fn constant_outcome(&self) -> Option<bool> {
        if self.coverage != Coverage::Exact {
            return None;
        }
        if self.when_true == Predicate::True && self.when_false == Predicate::False {
            Some(true)
        } else if self.when_false == Predicate::True && self.when_true == Predicate::False {
            Some(false)
        } else {
            None
        }
    }
}

impl Value {
    pub(super) fn scalar(go_type: ScalarType, content: Option<ScalarContent>) -> Self {
        Self::leaf(Datum::Scalar { go_type, content })
    }

    pub(super) fn string(text: &str) -> Self {
        Self::scalar(
            ScalarType::String,
            Some(ScalarContent::Literal(GuardValue::String(text.to_owned()))),
        )
    }

    pub(super) fn leaf(datum: Datum) -> Self {
        Self {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum,
                origin: super::Origin::default(),
            })),
        }
    }

    pub(super) fn unknown() -> Self {
        Self::leaf(Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Unresolved,
            aliases: Reach::Top,
        }))
    }

    /// A repeated decision selects its matching arm, retaining correlation without a product.
    pub(super) fn select(decision: Rc<FrozenTest>, mut yes: Self, mut no: Self) -> Self {
        if let Some(taken) = decision.constant_outcome() {
            return if taken {
                yes = yes.under(&decision, true);
                yes
            } else {
                no = no.under(&decision, false);
                no
            };
        }
        yes = yes.under(&decision, true);
        no = no.under(&decision, false);
        if yes == no {
            return yes;
        }
        Self {
            node: Rc::new(ValueNode::Select { decision, yes, no }),
        }
    }

    pub(super) fn under(&self, selected: &FrozenTest, taken: bool) -> Self {
        self.restricted(&|decision| selected.implies_outcome(taken, decision))
    }

    pub(super) fn under_runtime(&self, guard: &super::guard::RuntimeGuard) -> Self {
        self.restricted(&|decision| guard.implies_test(decision))
    }

    fn restricted(&self, outcome: &dyn Fn(&FrozenTest) -> Option<bool>) -> Self {
        match self.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => text.projected(self, outcome),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Map { view: _, target: _ }
                    | Datum::Sequence(_)
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
                    | Datum::Unknown(_),
                origin: _,
            }) => self.clone(),
            ValueNode::Select { decision, yes, no } => {
                if !matches!(yes.node.as_ref(), ValueNode::Select { .. })
                    && !matches!(no.node.as_ref(), ValueNode::Select { .. })
                {
                    return self.restricted_shallow(decision, yes, no, outcome);
                }
                if !dag_contains_text(self) {
                    let mut memo = AHashMap::new();
                    let mut outcomes = AHashMap::new();
                    return restricted_text_free(self, outcome, &mut memo, &mut outcomes);
                }
                self.restricted_with_text(outcome)
            }
        }
    }

    fn restricted_shallow(
        &self,
        decision: &Rc<FrozenTest>,
        yes: &Self,
        no: &Self,
        outcome: &dyn Fn(&FrozenTest) -> Option<bool>,
    ) -> Self {
        if let Some(taken) = outcome(decision) {
            return if taken {
                yes.restricted(outcome)
            } else {
                no.restricted(outcome)
            };
        }
        let selected_yes = match yes.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => text.projected(yes, &|test| {
                outcome(test).or_else(|| decision.implies_outcome(true, test))
            }),
            _ => yes.clone(),
        };
        let selected_no = match no.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => text.projected(no, &|test| {
                outcome(test).or_else(|| decision.implies_outcome(false, test))
            }),
            _ => no.clone(),
        };
        if Rc::ptr_eq(&yes.node, &selected_yes.node) && Rc::ptr_eq(&no.node, &selected_no.node) {
            return self.clone();
        }
        if selected_yes == selected_no {
            return selected_yes;
        }
        Self {
            node: Rc::new(ValueNode::Select {
                decision: Rc::clone(decision),
                yes: selected_yes,
                no: selected_no,
            }),
        }
    }

    fn restricted_with_text(&self, outcome: &dyn Fn(&FrozenTest) -> Option<bool>) -> Self {
        match self.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => text.projected(self, outcome),
            ValueNode::Leaf(_) => self.clone(),
            ValueNode::Select { decision, yes, no } => {
                if let Some(taken) = outcome(decision) {
                    if taken {
                        yes.restricted_with_text(outcome)
                    } else {
                        no.restricted_with_text(outcome)
                    }
                } else {
                    let selected_yes = yes.restricted_with_text(&|test| {
                        outcome(test).or_else(|| decision.implies_outcome(true, test))
                    });
                    let selected_no = no.restricted_with_text(&|test| {
                        outcome(test).or_else(|| decision.implies_outcome(false, test))
                    });
                    if Rc::ptr_eq(&yes.node, &selected_yes.node)
                        && Rc::ptr_eq(&no.node, &selected_no.node)
                    {
                        return self.clone();
                    }
                    if selected_yes == selected_no {
                        return selected_yes;
                    }
                    // Retain the enclosing decision while text queries specialize under its arms.
                    Self {
                        node: Rc::new(ValueNode::Select {
                            decision: Rc::clone(decision),
                            yes: selected_yes,
                            no: selected_no,
                        }),
                    }
                }
            }
        }
    }
}

fn dag_contains_text(root: &Value) -> bool {
    let mut pending = vec![root];
    let mut seen: AHashSet<*const ValueNode> = AHashSet::new();
    while let Some(value) = pending.pop() {
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(_),
                origin: _,
            }) => return true,
            ValueNode::Leaf(_) => {}
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                if seen.insert(Rc::as_ptr(&value.node)) {
                    pending.push(no);
                    pending.push(yes);
                }
            }
        }
    }
    false
}

/// Restricts a text-free `Select` DAG in O(|V|): every `Select` constructor already
/// eliminates descendant tests implied by its own decision, so `outcome` stays flat
/// across the whole DAG and each shared `Rc<ValueNode>` is visited once.
fn restricted_text_free(
    value: &Value,
    outcome: &dyn Fn(&FrozenTest) -> Option<bool>,
    memo: &mut AHashMap<*const ValueNode, Value>,
    outcomes: &mut AHashMap<*const FrozenTest, Option<bool>>,
) -> Value {
    let ValueNode::Select { decision, yes, no } = value.node.as_ref() else {
        return value.clone();
    };
    let key = Rc::as_ptr(&value.node);
    if let Some(cached) = memo.get(&key) {
        return cached.clone();
    }
    let resolved = *outcomes
        .entry(Rc::as_ptr(decision))
        .or_insert_with(|| outcome(decision));
    let result = if let Some(taken) = resolved {
        if taken {
            restricted_text_free(yes, outcome, memo, outcomes)
        } else {
            restricted_text_free(no, outcome, memo, outcomes)
        }
    } else {
        let selected_yes = restricted_text_free(yes, outcome, memo, outcomes);
        let selected_no = restricted_text_free(no, outcome, memo, outcomes);
        if Rc::ptr_eq(&yes.node, &selected_yes.node) && Rc::ptr_eq(&no.node, &selected_no.node) {
            value.clone()
        } else if selected_yes == selected_no {
            selected_yes
        } else {
            Value {
                node: Rc::new(ValueNode::Select {
                    decision: Rc::clone(decision),
                    yes: selected_yes,
                    no: selected_no,
                }),
            }
        }
    };
    memo.insert(key, result.clone());
    result
}

impl Arena {
    pub(super) fn capability_test(&self, api: String) -> Rc<FrozenTest> {
        let mut test = self.decision(Predicate::False, Predicate::False, Coverage::Partial);
        Rc::make_mut(&mut test).capability = Some(helm_schema_core::CapabilityGuard::Has { api });
        test
    }

    pub(super) fn decision(
        &self,
        when_true: Predicate,
        when_false: Predicate,
        coverage: Coverage,
    ) -> Rc<FrozenTest> {
        let key = (coverage == Coverage::Exact).then(|| super::guard::ExactDecisionKey {
            when_true: when_true.clone(),
            when_false: when_false.clone(),
        });
        if let Some(key) = &key
            && let Some(test) = self
                .exact_decisions
                .borrow()
                .get(key)
                .and_then(std::rc::Weak::upgrade)
        {
            return test;
        }
        // Every join a certificate passes composes it again, and gives up on a large one.
        let [when_true, when_false] = if coverage == Coverage::CertifiedPartial {
            [when_true, when_false]
                .map(|certificate| self.predicate_memo.normalize_irredundant(certificate))
        } else {
            [when_true, when_false]
        };
        let id = self.next_decision.get();
        self.next_decision.set(id + 1);
        let test = Rc::new(FrozenTest {
            id,
            when_true,
            when_false,
            coverage,
            capability: None,
            runtime: None,
            string_check: None,
        });
        if let Some(key) = key {
            let mut exact = self.exact_decisions.borrow_mut();
            let limit = self.exact_decisions_limit.get().max(4_096);
            if exact.len() >= limit {
                exact.retain(|_, weak| weak.strong_count() != 0);
                self.exact_decisions_limit
                    .set(exact.len().saturating_mul(2).max(4_096));
            }
            exact.insert(key, Rc::downgrade(&test));
        }
        test
    }

    /// A partial decision that evaluates to `true` whenever `subject` holds a Go `string`.
    pub(super) fn string_check_decision(&self, subject: Rc<ValueNode>) -> Rc<FrozenTest> {
        let id = self.next_decision.get();
        self.next_decision.set(id + 1);
        Rc::new(FrozenTest {
            id,
            when_true: Predicate::True,
            when_false: Predicate::True,
            coverage: Coverage::Partial,
            capability: None,
            runtime: None,
            string_check: Some(subject),
        })
    }
}

impl Field {
    pub(super) fn shares_storage(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) | (Self::Unknown, Self::Unknown) => true,
            (Self::Present(left), Self::Present(right)) => Rc::ptr_eq(&left.node, &right.node),
            (
                Self::Select { decision, yes, no },
                Self::Select {
                    decision: other_decision,
                    yes: other_yes,
                    no: other_no,
                },
            ) => {
                Rc::ptr_eq(decision, other_decision)
                    && Rc::ptr_eq(yes, other_yes)
                    && Rc::ptr_eq(no, other_no)
            }
            _ => false,
        }
    }

    pub(super) fn select(decision: Rc<FrozenTest>, yes: Self, no: Self) -> Self {
        if let Some(taken) = decision.constant_outcome() {
            return if taken { yes } else { no };
        }
        if yes == no {
            return yes;
        }
        match (yes, no) {
            (Self::Present(yes), Self::Present(no)) => {
                Self::Present(Value::select(decision, yes, no))
            }
            (yes, no) => Self::Select {
                decision,
                yes: Rc::new(yes),
                no: Rc::new(no),
            },
        }
    }
}
