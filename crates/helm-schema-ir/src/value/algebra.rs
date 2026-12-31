use std::cell::RefCell;
use std::rc::Rc;

use ahash::AHashMap;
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
        Self::choice(decision, yes, no)
    }

    fn choice(decision: Rc<FrozenTest>, yes: Self, no: Self) -> Self {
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

    pub(super) fn restricted(&self, outcome: &dyn Fn(&FrozenTest) -> Option<bool>) -> Self {
        let mut budget = super::work::WorkBudget::new(super::work::OBJECT_WORK);
        if let ValueNode::Select { yes, no, .. } = self.node.as_ref()
            && (matches!(yes.node.as_ref(), ValueNode::Select { .. })
                || matches!(no.node.as_ref(), ValueNode::Select { .. }))
        {
            let outcomes = RefCell::new(AHashMap::new());
            let resolve = |test: &FrozenTest| {
                *outcomes
                    .borrow_mut()
                    .entry(std::ptr::from_ref(test))
                    .or_insert_with(|| outcome(test))
            };
            return self
                .restrict_choices(&resolve, &mut AHashMap::new(), &mut budget)
                .unwrap_or_else(|| self.clone());
        }
        super::heap_select::restricted(self, outcome, &mut budget).unwrap_or_else(|| self.clone())
    }

    /// Apply the enclosing restriction once per node. A choice already specializes its arms.
    fn restrict_choices(
        &self,
        resolve: &impl Fn(&FrozenTest) -> Option<bool>,
        memo: &mut AHashMap<*const ValueNode, Self>,
        budget: &mut super::work::WorkBudget,
    ) -> Option<Self> {
        let key = Rc::as_ptr(&self.node);
        if let Some(value) = memo.get(&key) {
            return Some(value.clone());
        }
        if !budget.charge(1) {
            return None;
        }
        let result = match self.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => text.projected_with_budget(self, resolve, budget)?,
            ValueNode::Leaf(_) => self.clone(),
            ValueNode::Select { decision, yes, no } => {
                if let Some(taken) = resolve(decision) {
                    let arm = if taken { yes } else { no };
                    arm.restrict_choices(resolve, memo, budget)?
                } else {
                    let left = yes.restrict_choices(resolve, memo, budget)?;
                    let right = no.restrict_choices(resolve, memo, budget)?;
                    if Rc::ptr_eq(&yes.node, &left.node) && Rc::ptr_eq(&no.node, &right.node) {
                        self.clone()
                    } else {
                        Self::choice(Rc::clone(decision), left, right)
                    }
                }
            }
        };
        memo.insert(key, result.clone());
        Some(result)
    }

    /// Keep a shared operand shared after a leaf transform.
    pub(super) fn map_choices(&self, map: impl Fn(&Self) -> Self) -> Self {
        fn visit(
            value: &Value,
            map: &impl Fn(&Value) -> Value,
            mapped: &mut AHashMap<*const ValueNode, Value>,
        ) -> Value {
            let key = Rc::as_ptr(&value.node);
            if let Some(result) = mapped.get(&key) {
                return result.clone();
            }
            let result = match value.node.as_ref() {
                ValueNode::Leaf(_) => map(value),
                ValueNode::Select { decision, yes, no } => {
                    let left = visit(yes, map, mapped);
                    let right = visit(no, map, mapped);
                    if Rc::ptr_eq(&left.node, &yes.node) && Rc::ptr_eq(&right.node, &no.node) {
                        value.clone()
                    } else {
                        Value::choice(Rc::clone(decision), left, right)
                    }
                }
            };
            mapped.insert(key, result.clone());
            result
        }
        if let ValueNode::Leaf(_) = self.node.as_ref() {
            return map(self);
        }
        visit(self, &map, &mut AHashMap::new())
    }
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
