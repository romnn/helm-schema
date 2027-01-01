//! Go template ordering comparisons and integer regions of numeric casts.
//!
//! `lt`/`le`/`gt`/`ge` compare two operands of one basic kind (integers of either sign compare
//! across). Other kinds abort the call. A comparison of a Sprig integer cast against a literal bound
//! lifts to its raw input as two sound subsets.
//! Exact integers keep their value, collections cast to zero and booleans to zero or one.
//! The generator also admits string spellings known to parse into each region.

use helm_schema_core::{Guard, GuardValue, Predicate};

use super::eval::normal;
use super::kinds::GoType;
use super::relationship::ValueOperation;
use super::{AbortReason, Coverage, Datum, Exit, Flow, Leaf, State, Value, ValueNode};
use crate::losses::lost;

/// Steps one comparison of a member count may take to find the input maps it counts.
const MAX_COUNTED_MAP_WORK: usize = 512;

/// One integer comparison against a literal bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Order {
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Equal,
    NotEqual,
}

impl Order {
    fn ordering(function: &str) -> Option<Self> {
        Some(match function {
            "lt" => Self::Less,
            "le" => Self::LessOrEqual,
            "gt" => Self::Greater,
            "ge" => Self::GreaterOrEqual,
            _ => return None,
        })
    }

    /// The same comparison with its operands swapped.
    fn mirrored(self) -> Self {
        match self {
            Self::Less => Self::Greater,
            Self::LessOrEqual => Self::GreaterOrEqual,
            Self::Greater => Self::Less,
            Self::GreaterOrEqual => Self::LessOrEqual,
            Self::Equal => Self::Equal,
            Self::NotEqual => Self::NotEqual,
        }
    }

    fn holds(self, value: i64, bound: i64) -> bool {
        match self {
            Self::Less => value < bound,
            Self::LessOrEqual => value <= bound,
            Self::Greater => value > bound,
            Self::GreaterOrEqual => value >= bound,
            Self::Equal => value == bound,
            Self::NotEqual => value != bound,
        }
    }

    /// Raw inputs for which the integer comparison certainly holds or certainly fails.
    fn regions(self, path: &helm_schema_core::ValuesPath, bound: i64) -> Option<[Predicate; 2]> {
        // The cast is the identity on integers represented exactly in both JSON and Go.
        // Keep their exact interval separate from the one-sided coercion proof. The
        // requirement fold cannot negate that proof and has to forget its outcome.
        const LIMIT: i64 = (1_i64 << 53) - 1;
        let region = |minimum: i64, maximum: i64, coercion: Guard| {
            let minimum = minimum.max(-LIMIT);
            let maximum = maximum.min(LIMIT);
            let integers = if minimum <= maximum {
                Predicate::from(Guard::MatchesValue {
                    path: path.clone(),
                    pattern: helm_schema_core::ValuePattern::IntegerRange { minimum, maximum }
                        .into(),
                })
            } else {
                Predicate::False
            };
            Predicate::Or(vec![integers, Predicate::from(coercion)])
        };
        let above = |bound: i64| {
            region(
                bound.saturating_add(1),
                LIMIT,
                Guard::IntGt {
                    path: path.clone(),
                    bound,
                },
            )
        };
        let below = |bound: i64| {
            region(
                -LIMIT,
                bound.saturating_sub(1),
                Guard::IntLt {
                    path: path.clone(),
                    bound,
                },
            )
        };
        let next = bound.checked_add(1)?;
        let previous = bound.checked_sub(1)?;
        let equal = Predicate::all(vec![above(previous), below(next)]);
        let different = Predicate::Or(vec![above(bound), below(bound)]);
        let [holds, fails] = match self {
            Self::Less => [below(bound), above(previous)],
            Self::LessOrEqual => [below(next), above(bound)],
            Self::Greater => [above(bound), below(next)],
            Self::GreaterOrEqual => [above(previous), below(bound)],
            Self::Equal => [equal, different],
            Self::NotEqual => [different, equal],
        };
        let mut holds = vec![holds];
        let mut fails = vec![fails];
        let zero = if self.holds(0, bound) {
            &mut holds
        } else {
            &mut fails
        };
        // Sprig discards the cast error for a map or list and returns zero.
        for schema_type in ["object", "array"] {
            zero.push(Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: schema_type.to_owned(),
            }));
        }
        zero.push(Predicate::from(Guard::Eq {
            path: path.clone(),
            value: GuardValue::Bool(false),
        }));
        let one = if self.holds(1, bound) {
            &mut holds
        } else {
            &mut fails
        };
        one.push(Predicate::from(Guard::Eq {
            path: path.clone(),
            value: GuardValue::Bool(true),
        }));
        Some([Predicate::Or(holds), Predicate::Or(fails)])
    }

    /// Where the number of members of a map at `path` compares as asked against `bound`.
    fn member_count(self, path: &helm_schema_core::ValuesPath, bound: i64) -> Option<Predicate> {
        let at_least = |bound: i64| {
            if bound <= 0 {
                Predicate::True
            } else {
                Predicate::from(Guard::MinMembers {
                    path: path.clone(),
                    bound,
                })
            }
        };
        let next = bound.checked_add(1)?;
        Some(match self {
            Self::Less => at_least(bound).negated(),
            Self::LessOrEqual => at_least(next).negated(),
            Self::Greater => at_least(next),
            Self::GreaterOrEqual => at_least(bound),
            Self::Equal => Predicate::all(vec![at_least(bound), at_least(next).negated()]),
            Self::NotEqual => Predicate::Or(vec![at_least(bound).negated(), at_least(next)]),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BasicKind {
    Integer,
    Unsigned,
    Float,
    Text,
}

/// Go's `basicKind`: `Err` marks kinds every ordering comparison rejects.
fn basic_kind(kind: GoType) -> Option<Result<BasicKind, ()>> {
    Some(match kind {
        GoType::Int | GoType::Int64 => Ok(BasicKind::Integer),
        GoType::Uint64 => Ok(BasicKind::Unsigned),
        GoType::Float64 => Ok(BasicKind::Float),
        GoType::String => Ok(BasicKind::Text),
        GoType::Nil | GoType::Bool | GoType::Map | GoType::Slice => Err(()),
        GoType::Unknown => return None,
    })
}

/// Executes `lt`, `le`, `gt` or `ge`.
pub(super) fn ordering_invocation(state: State, function: &str, arguments: &[Value]) -> Vec<Exit> {
    let (Some(order), [left, right]) = (Order::ordering(function), arguments) else {
        let value = Value::influenced(
            super::operations::inputs(arguments, &state),
            lost!(flat Comparison),
        );
        return normal(state, value);
    };
    let left = state.consumed(left);
    let right = state.consumed(right);
    let kinds = [&left, &right].map(|value| basic_kind(state.heap.freeze(value).go_type()));
    let comparable = match kinds {
        [Some(Err(())), _] | [_, Some(Err(()))] => false,
        [Some(Ok(left)), Some(Ok(right))] => {
            left == right
                || matches!(
                    (left, right),
                    (BasicKind::Integer, BasicKind::Unsigned)
                        | (BasicKind::Unsigned, BasicKind::Integer)
                )
        }
        [Some(Ok(_)) | None, None] | [None, Some(Ok(_))] => true,
    };
    if !comparable {
        return vec![Exit {
            state,
            flow: Flow::Abort(AbortReason::Type),
        }];
    }
    let value = ordered_value(&state, order, &left, &right).unwrap_or_else(|| {
        Value::influenced(
            super::operations::inputs(&[left.clone(), right.clone()], &state),
            lost!(flat Comparison),
        )
    });
    normal(state, value)
}

pub(super) fn ordered_value(
    state: &State,
    order: Order,
    left: &Value,
    right: &Value,
) -> Option<Value> {
    match (left.constant(), right.constant()) {
        (Some(GuardValue::Int(left)), Some(GuardValue::Int(right))) => {
            return Some(Value::literal(GuardValue::Bool(order.holds(*left, *right))));
        }
        (Some(GuardValue::String(left)), Some(GuardValue::String(right))) => {
            let holds = match order {
                Order::Less => left < right,
                Order::LessOrEqual => left <= right,
                Order::Greater => left > right,
                Order::GreaterOrEqual => left >= right,
                Order::Equal => left == right,
                Order::NotEqual => left != right,
            };
            return Some(Value::literal(GuardValue::Bool(holds)));
        }
        _ => {}
    }
    if let Some(GuardValue::Int(bound)) = right.constant() {
        return integer_comparison(state, left, order, *bound);
    }
    if let Some(GuardValue::Int(bound)) = left.constant() {
        return integer_comparison(state, right, order.mirrored(), *bound);
    }
    None
}

struct Region {
    holds: Vec<Predicate>,
    fails: Vec<Predicate>,
    exact: bool,
    remaining: usize,
}

impl Region {
    fn record(&mut self, condition: Predicate, holds: bool) {
        if holds {
            self.holds.push(condition);
        } else {
            self.fails.push(condition);
        }
    }
}

/// Lifts `value OP bound` over an integer-valued operand to its inputs, or `None` when nothing
/// about the operand's inputs decides it.
pub(super) fn integer_comparison(
    state: &State,
    value: &Value,
    order: Order,
    bound: i64,
) -> Option<Value> {
    if let Some(super::relationship::Derivation {
        operation: ValueOperation::Length(tests),
        source: _,
    }) = value.operation_preimage()
        && let Some(multiple) = &tests.multiple
        && (bound <= 1 || (bound == 2 && matches!(order, Order::Less | Order::GreaterOrEqual)))
    {
        let verdict = |count| Value::literal(GuardValue::Bool(order.holds(count, bound)));
        return Some(Value::select(
            std::rc::Rc::clone(multiple),
            verdict(2),
            verdict(1),
        ));
    }
    let mut region = Region {
        holds: Vec::new(),
        fails: Vec::new(),
        exact: true,
        remaining: super::MAX_SCALAR_DISPATCH_STATES,
    };
    integer_arm(
        state,
        &mut region,
        value,
        &Predicate::True,
        order,
        bound,
        false,
    );
    let memo = &state.heap.arena.predicate_memo;
    let holds = memo.normalize(Predicate::Or(region.holds));
    let fails = memo.normalize(Predicate::Or(region.fails));
    if !region.exact && holds == Predicate::False && fails == Predicate::False {
        return None;
    }
    let influences = super::operations::inputs(std::slice::from_ref(value), state);
    Some(certified_truth(
        state,
        holds,
        fails,
        region.exact,
        influences,
    ))
}

/// A Boolean that is certainly true on `holds` and certainly false on `fails`.
///
/// Each certificate is its own exact decision, so control flow under it stays exact; the rest of
/// an inexact domain keeps an unknown Boolean over the operand's inputs.
pub(super) fn certified_truth(
    state: &State,
    holds: Predicate,
    fails: Predicate,
    exact: bool,
    influences: std::collections::BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    let literal = |truth| Value::literal(GuardValue::Bool(truth));
    let select = |predicate: Predicate, yes: Value, no: Value| {
        if predicate == Predicate::False {
            return no;
        }
        let negated = predicate.clone().negated();
        Value::select(
            state
                .heap
                .arena
                .decision(predicate, negated, Coverage::Exact),
            yes,
            no,
        )
    };
    if exact {
        return select(holds, literal(true), literal(false));
    }
    let unknown = Value::scalar(super::ScalarType::Bool, None)
        .with_influences(influences, lost!(flat Comparison));
    select(holds, literal(true), select(fails, literal(false), unknown))
}

/// Walks one alternative; `cast` marks values read through a Sprig integer cast.
fn integer_arm(
    state: &State,
    region: &mut Region,
    value: &Value,
    condition: &Predicate,
    order: Order,
    bound: i64,
    cast: bool,
) {
    if region.remaining == 0 {
        region.exact = false;
        return;
    }
    region.remaining -= 1;
    let (datum, origin) = match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            match decision.coverage {
                Coverage::Exact => {}
                Coverage::CertifiedPartial => region.exact = false,
                Coverage::Partial => {
                    region.exact = false;
                    return;
                }
            }
            if decision.when_true.contains_approximation()
                || decision.when_false.contains_approximation()
            {
                region.exact = false;
                return;
            }
            for (taken, arm) in [(&decision.when_true, yes), (&decision.when_false, no)] {
                let condition = Predicate::all(vec![condition.clone(), taken.clone()]);
                integer_arm(state, region, arm, &condition, order, bound, cast);
            }
            return;
        }
        ValueNode::Leaf(Leaf { datum, origin }) => (datum, origin),
    };
    let integer = match (value.constant(), cast) {
        (Some(GuardValue::Int(integer)), _) => Some(*integer),
        (Some(GuardValue::Null), true) => Some(0),
        (Some(GuardValue::Bool(truth)), true) => Some(i64::from(*truth)),
        _ => None,
    };
    if let Some(integer) = integer {
        region.record(condition.clone(), order.holds(integer, bound));
        return;
    }
    if cast
        && matches!(
            datum,
            Datum::Unknown(_)
                | Datum::Scalar {
                    go_type: _,
                    content: None
                }
        )
        && let Some(path) = origin.identity.as_ref()
        && let Some([holds, fails]) = order.regions(path, bound)
    {
        region.exact = false;
        for (guard, holds) in [(holds, true), (fails, false)] {
            region.record(Predicate::all(vec![condition.clone(), guard]), holds);
        }
        return;
    }
    match origin.derivation.as_deref() {
        Some(super::relationship::Derivation {
            source,
            operation: ValueOperation::Length(_),
        }) if bound != 0 || counted_keys(source).is_some() => {
            member_count_arm(state, region, source, condition, order, bound);
        }
        Some(super::relationship::Derivation {
            source: _,
            operation: ValueOperation::Length(tests),
        }) => {
            let nonempty = &tests.nonempty;
            // Every positive length compares to zero like one.
            let empty_holds = order.holds(0, bound);
            let nonempty_holds = order.holds(1, bound);
            if empty_holds == nonempty_holds {
                region.record(condition.clone(), empty_holds);
            } else if let Some([when_nonempty, when_empty]) = nonempty.certified_guards() {
                region.exact &= nonempty.coverage == Coverage::Exact;
                for (guard, holds) in [(when_nonempty, nonempty_holds), (when_empty, empty_holds)] {
                    region.record(
                        Predicate::all(vec![condition.clone(), guard.clone()]),
                        holds,
                    );
                }
            } else {
                region.exact = false;
            }
        }
        Some(derivation)
            if !cast
                && matches!(
                    derivation.operation,
                    ValueOperation::Numeric(super::ScalarType::Int | super::ScalarType::Int64)
                ) =>
        {
            let source = &derivation.source.value;
            integer_arm(state, region, source, condition, order, bound, true);
        }
        Some(_) | None => region.exact = false,
    }
}

/// The map whose keys `value` lists.
fn counted_keys(value: &super::FrozenValue) -> Option<&super::FrozenValue> {
    let derivation = value.value.operation_preimage()?;
    (derivation.operation == ValueOperation::Keys).then_some(&derivation.source)
}

/// Lifts the length of an input map, or of the list of its keys, to the number of its members.
fn member_count_arm(
    state: &State,
    region: &mut Region,
    operand: &super::FrozenValue,
    condition: &Predicate,
    order: Order,
    bound: i64,
) {
    // `keys` aborts for everything but a map, so its result always counts members. `len` also
    // takes lists and texts, whose lengths stay undecided.
    let keys = counted_keys(operand);
    let always_counts_members = keys.is_some();
    let map = keys.unwrap_or(operand);
    let inputs = state.heap.arena.input_objects.borrow();
    let sources = super::relationship::RelationshipQuery::new(
        &inputs,
        &state.heap.arena.predicate_memo,
        MAX_COUNTED_MAP_WORK,
    )
    .raw_format_inputs(map);
    region.exact &= always_counts_members
        && matches!(sources.as_slice(), [source] if source.condition == Predicate::True);
    for super::relationship::RawFormatInput {
        condition: unchanged,
        path,
    } in sources
    {
        let Some(holds) = order.member_count(&path, bound) else {
            region.exact = false;
            continue;
        };
        let mut counted = vec![condition.clone(), unchanged];
        if !always_counts_members {
            counted.push(Predicate::from(Guard::TypeIs {
                path,
                schema_type: "object".to_owned(),
            }));
        }
        let counted = Predicate::all(counted);
        region
            .holds
            .push(Predicate::all(vec![counted.clone(), holds.clone()]));
        region
            .fails
            .push(Predicate::all(vec![counted, holds.negated()]));
    }
}
