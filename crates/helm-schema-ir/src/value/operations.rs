use super::relationship::{Decoder, Item, ValueOperation};
use super::text::TextTerm;
use super::{
    AbortReason, Datum, Field, Leaf, MapType, ObjectData, ObjectVersion, Remainder, State,
    TextPart, Value, ValueNode,
};
use crate::losses::lost;
use helm_schema_core::{Guard, GuardValue, Predicate, ValuePattern, ValuesPath};
use helm_schema_syntax::{HelmYamlDocument, HelmYamlError, helm_yaml_document};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

#[derive(Debug, thiserror::Error)]
pub(super) enum TransferDemand {
    #[error("transfer aborted: {0:?}")]
    Abort(AbortReason),
    #[error("transfer requires a member choice")]
    Choice(Rc<super::FrozenTest>),
    #[error("transfer requires a surviving type check")]
    Survival(Rc<super::FrozenTest>),
}

pub(super) fn transfer(
    invocation: &super::Invocation,
    state: &mut State,
) -> Result<Value, TransferDemand> {
    let Some(function) = invocation.callee.function_name() else {
        return Ok(Value::unknown());
    };
    let observes_contents =
        invocation.callee.semantics().input_read == crate::function_semantics::InputRead::Contents;
    let values: Vec<_> = invocation
        .operands
        .iter()
        .map(|operand| {
            if observes_contents {
                state.consumed_contents(&operand.value)
            } else {
                operand.value.clone()
            }
        })
        .collect();
    let arguments = values.as_slice();
    let influences = inputs(arguments, state);
    let first = arguments.first().cloned().unwrap_or_else(Value::unknown);
    let last = arguments.last().cloned().unwrap_or_else(Value::unknown);
    let input = TransferInput {
        function,
        arguments,
        influences,
        first,
        last,
    };
    let result = transfer_known(input, state)?;
    Ok(bounded_result(result, arguments, state))
}

/// A Go template function returns only values it creates or references its arguments reach, so
/// an unknown result of unrecorded reach may reference only those objects.
fn bounded_result(result: Value, arguments: &[Value], state: &mut State) -> Value {
    fn unbounded(value: &Value) -> bool {
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => unbounded(yes) || unbounded(no),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(super::UnknownValue {
                        types: _,
                        aliases: super::Reach::Top,
                    }),
                origin,
            }) => origin.identity.is_none(),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) => false,
        }
    }
    fn bounded(value: &Value, reach: &super::Reach) -> Value {
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                Value::select(Rc::clone(decision), bounded(yes, reach), bounded(no, reach))
            }
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(super::UnknownValue {
                        types,
                        aliases: super::Reach::Top,
                    }),
                origin,
            }) if origin.identity.is_none() => Value {
                node: Rc::new(ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(super::UnknownValue {
                        types: types.clone(),
                        aliases: if matches!(types, super::TypeCoverage::Scalar(_)) {
                            super::Reach::empty()
                        } else {
                            reach.clone()
                        },
                    }),
                    origin: origin.clone(),
                })),
            },
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) => value.clone(),
        }
    }
    if !unbounded(&result) {
        return result;
    }
    let Reached {
        objects,
        inputs,
        bounded: known,
        undecided: _,
    } = reached_objects(arguments, state, ReachMode::ReadOnly);
    if !known {
        return result;
    }
    bounded(
        &result,
        &super::Reach::bounded(objects.into_iter().collect(), inputs),
    )
}

/// Records what a call demands of its operands before it executes: catalog parsers abort outside
/// their grammar, and printing and serialization need a known operand.
fn record_operand_demands(function: &str, arguments: &[Value], state: &mut State) {
    record_parser_failures(function, arguments, state);
    if matches!(
        function,
        "quote" | "squote" | "toString" | "toYaml" | "toJson" | "toPrettyJson" | "toRawJson"
    ) {
        for argument in arguments {
            state.record_requirement(
                argument,
                &super::Predicate::True,
                super::query::RequirementKind::KnownAny,
            );
        }
    }
}

fn transfer_known(input: TransferInput<'_>, state: &mut State) -> Result<Value, TransferDemand> {
    let function = input.function;
    record_operand_demands(function, input.arguments, state);
    match crate::function_semantics::function_semantics(function).behavior {
        crate::function_semantics::OutputBehavior::Encoded(alphabet) => {
            return Ok(transfer_encoded(input, state, alphabet));
        }
        crate::function_semantics::OutputBehavior::Opaque
        | crate::function_semantics::OutputBehavior::NonEmpty
        | crate::function_semantics::OutputBehavior::Transform
        | crate::function_semantics::OutputBehavior::Stringify
        | crate::function_semantics::OutputBehavior::NumericCast
        | crate::function_semantics::OutputBehavior::Arithmetic => {}
    }
    match function {
        "semverCompare" => Ok(transfer_semver_compare(input, state)),
        "regexFind" | "mustRegexFind" => Ok(transfer_find(input, state)),
        "contains" => Ok(transfer_contains(input, state)),
        "regexMatch" | "mustRegexMatch" | "hasPrefix" | "hasSuffix" => {
            Ok(transfer_string_match(input, state))
        }
        "dict" => Ok(transfer_dictionary(input, state)),
        "list" | "tuple" => Ok(transfer_sequence(input)),
        "until" | "untilStep" => Ok(transfer_int_progression(input, state)),
        "seq" => Ok(transfer_seq(input)),
        "set" | "unset" => transfer_write_map(input, state),
        "get" => {
            if let Some(GuardValue::String(key)) = input.last.constant() {
                return Ok(state.get_field(&input.first, key));
            }
            let receiver = &input.first;
            let entry = state.at_symbolic_key(receiver, &input.last, |state, key| {
                state.get_field(receiver, key)
            });
            Ok(entry.unwrap_or_else(|lost| unknown_entry(&input, lost, state)))
        }
        "dig" => return transfer_dig(input, state),
        "toStrings" | "sortAlpha" => return string_slice(input.function, &input.first, state),
        "index" => return transfer_index(input, state),
        "first" | "last" => transfer_sequence_edge(input, state),
        "without" | "mustWithout" => return transfer_without(input, state),
        "append" | "mustAppend" | "push" | "prepend" | "mustPrepend" | "reverse"
        | "mustReverse" | "rest" | "mustRest" | "compact" | "mustCompact" | "uniq" | "mustUniq" => {
            transfer_sequence_edit(input, state)
        }
        "initial" | "mustInitial" => return transfer_initial(input, state),
        "concat" => transfer_concat(input, state),
        "split" | "splitn" => Ok(split_map(input.function, input.arguments, state)),
        "splitList" => Ok(transfer_split_list(input, state)),
        "regexSplit" => Ok(transfer_regex_split(input, state)),
        "join" => return transfer_join(input, state),
        "pick" | "omit" => Ok(select_map(input.function, input.arguments, state)),
        "pluck" => Ok(pluck(input.arguments, state)),
        "merge" | "mustMerge" | "mergeOverwrite" | "mustMergeOverwrite" => {
            return Ok(merge(
                input.arguments,
                state,
                input.function.contains("Overwrite"),
            ));
        }
        "slice" | "mustSlice" => slice(input.arguments, state),
        "keys" => {
            let mut length = Value::literal(GuardValue::Int(0));
            for argument in input.arguments {
                let Some(next) = state.map_length(argument) else {
                    let keys = Value::influenced(input.influences, lost!(flat Keys));
                    return Ok(match input.arguments {
                        [map] => {
                            let map = state.heap.freeze(&state.consumed(map));
                            keys.derived(map, ValueOperation::Keys)
                        }
                        _ => keys,
                    });
                };
                length = super::query::add_lengths(&length, &next, &mut 255);
            }
            Ok(keys_with_length(&length, state, &mut 255))
        }
        "len" => transfer_length(input, state),
        "toJson" | "mustToJson" | "toPrettyJson" | "toRawJson" | "mustToRawJson" | "toYaml"
        | "toYamlPretty" => return transfer_serialize(input, state),
        "fromJson" | "mustFromJson" | "fromYaml" | "fromYamlArray" | "fromJsonArray" => {
            Ok(transfer_deserialize(input, state))
        }
        "deepCopy" | "mustDeepCopy" => Ok(copy(&input.first, state, &mut BTreeSet::new(), 0)),
        "quote" | "squote" => Ok(transfer_quote(input, state)),
        "cat" => Ok(transfer_cat(input, state)),
        "int" | "int64" | "float64" => Ok(transfer_numeric_cast(input, state)),
        "upper" | "lower" | "trim" | "toString" => Ok(transfer_string_transform(input, state)),
        "print" | "println" => Ok(transfer_print(input, state)),
        "printf" => Ok(transfer_printf(input, state)),
        "trunc" | "trimSuffix" | "trimPrefix" | "trimAll" | "replace" | "base" | "dir" => {
            Ok(transfer_text_edit(input, state))
        }
        "sub" | "add1" => Ok(transfer_integer_arithmetic(input, state)),
        "regexReplaceAll"
        | "regexReplaceAllLiteral"
        | "mustRegexReplaceAll"
        | "mustRegexReplaceAllLiteral" => Ok(transfer_regex_replace(input, state)),
        "indent" | "nindent" => Ok(transfer_indent(input, state)),
        "repeat" => Ok(transfer_repeat(input, state)),
        "semver" => transfer_semver(&input, state),
        "urlParse" => Ok(transfer_url_parse(&input, state)),
        "lookup" => Ok(transfer_lookup(input, state)),
        "b64dec" => Ok(transfer_base64_decode(input, state)),
        "randAlpha" | "randAlphaNum" | "randNumeric" | "randBytes" => {
            Ok(transfer_random_string(input, state))
        }
        _ => Ok(transfer_fallback(input, state)),
    }
    .map_err(TransferDemand::Abort)
}

fn transfer_encoded(
    input: TransferInput<'_>,
    state: &State,
    alphabet: crate::function_semantics::OutputAlphabet,
) -> Value {
    let extra = (input.arguments.len() > 1).then(|| input.influences.clone());
    let mut value = Value::frozen_text(
        super::text::TextTerm::Encoded {
            value: state.heap.freeze(&input.first),
            alphabet,
        },
        input.influences,
    );
    if let Some(extra) = extra {
        value = value.with_influences(extra, lost!(flat TextCapture));
    }
    value
}

/// A Sprig random-string generator whose character alphabet excludes template actions.
fn transfer_random_string(input: TransferInput<'_>, state: &mut State) -> Value {
    let pattern = match input.function {
        "randAlpha" => "[A-Za-z]*",
        "randAlphaNum" => "[0-9A-Za-z]*",
        "randNumeric" => "[0-9]*",
        "randBytes" => "[A-Za-z0-9+/=]*",
        _ => return transfer_fallback(input, state),
    };
    Value::scalar(
        super::ScalarType::String,
        Some(super::scalar_value::ScalarContent::StringDomain {
            pattern: std::borrow::Cow::Borrowed(pattern),
            min_bytes: 0,
            max_bytes: usize::MAX,
        }),
    )
    .with_influences(
        input.influences,
        crate::losses::uncatalogued_call(input.function),
    )
}

/// An object of the cluster, or nothing, as Helm finds offline.
/// Its strings are assumed to hold no template action (ADR 0072 §8).
fn transfer_lookup(input: TransferInput<'_>, state: &State) -> Value {
    let strings = super::string_contents::StringContents {
        action_free: super::Predicate::True,
        read_only: None,
        yaml_escape_free: None,
        contained: None,
        from_cluster: true,
        unbounded_writes: state.heap.version.unbounded_writes,
        read_at: state.heap.version.id,
    };
    known_by_its_strings(
        &Rc::new(strings),
        input.influences,
        crate::losses::uncatalogued_call(input.function),
        state,
    )
}

/// Decoded values may hold any action; a Secret's data is the cluster's before and after.
fn transfer_base64_decode(input: TransferInput<'_>, state: &mut State) -> Value {
    let Some(strings) = cluster_strings(&input.first) else {
        return transfer_fallback(input, state);
    };
    known_by_its_strings(
        &strings,
        input.influences,
        crate::losses::uncatalogued_call(input.function),
        state,
    )
}

/// What holds of the cluster's strings when `value` is one of them.
fn cluster_strings(value: &Value) -> Option<Rc<super::string_contents::StringContents>> {
    let mut derivation = value.operation_preimage()?;
    while matches!(
        derivation.operation,
        ValueOperation::Member(_) | ValueOperation::Item(_)
    ) {
        derivation = derivation.source.value.operation_preimage()?;
    }
    let ValueOperation::Summarized(strings) = &derivation.operation else {
        return None;
    };
    strings.from_cluster.then(|| Rc::clone(strings))
}

/// A call without an executed transfer: its catalog heap effect, and a result influenced by its
/// operands.
fn transfer_fallback(input: TransferInput<'_>, state: &mut State) -> Value {
    match crate::function_semantics::function_semantics(input.function).heap_effect {
        crate::function_semantics::HeapEffect::ReadOnly => {}
        crate::function_semantics::HeapEffect::Operands
        | crate::function_semantics::HeapEffect::Unknown => {
            // Direct functions receive the evaluated operands. The caller's lexical bindings
            // are accessible only through values passed to the call.
            widen_operands(
                input.arguments,
                state,
                crate::losses::uncatalogued_call(input.function),
            );
        }
    }
    // The call may return a fresh value or a reference reached through its operands.
    super::heap::unknown_member(
        input.arguments,
        input.influences,
        crate::losses::uncatalogued_call(input.function),
    )
}

fn transfer_integer_arithmetic(input: TransferInput<'_>, state: &mut State) -> Value {
    let result = match (
        input.function,
        input.first.constant(),
        input.last.constant(),
    ) {
        ("add1", Some(GuardValue::Int(value)), _) => value.wrapping_add(1),
        ("sub", Some(GuardValue::Int(left)), Some(GuardValue::Int(right))) => {
            left.wrapping_sub(*right)
        }
        _ => return transfer_fallback(input, state),
    };
    Value::scalar(
        super::ScalarType::Int64,
        Some(super::scalar_value::ScalarContent::Literal(
            GuardValue::Int(result),
        )),
    )
    .with_influences(input.influences, lost!(flat Arithmetic))
}
struct TransferInput<'a> {
    function: &'a str,
    arguments: &'a [Value],
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    first: Value,
    last: Value,
}

fn transfer_dig(input: TransferInput<'_>, state: &mut State) -> Result<Value, TransferDemand> {
    let Some((subject, prefix)) = input.arguments.split_last() else {
        return Err(TransferDemand::Abort(AbortReason::Type));
    };
    let Some((fallback, keys)) = prefix.split_last().filter(|(_, keys)| !keys.is_empty()) else {
        return Err(TransferDemand::Abort(AbortReason::Type));
    };
    if keys.len() > super::MAX_SCALAR_DISPATCH_STATES
        || keys
            .iter()
            .any(|key| !matches!(key.constant(), Some(GuardValue::String(_))))
    {
        return Ok(Value::influenced(input.influences, lost!(flat Dig)));
    }
    let mut value = subject.clone();
    for key in keys {
        value = state.consumed(&value);
        if state.heap.freeze(&value).go_type() != super::kinds::GoType::Map
            && let ValueNode::Select {
                decision,
                yes: _,
                no: _,
            } = value.node.as_ref()
        {
            return Err(TransferDemand::Choice(Rc::clone(decision)));
        }
        state.record_requirement(
            &value,
            &super::Predicate::True,
            super::query::RequirementKind::MapArgument { allows_nil: false },
        );
        match state.heap.freeze(&value).go_type() {
            super::kinds::GoType::Map => {}
            super::kinds::GoType::Unknown => {
                let Some(path) = value.identity() else {
                    return Ok(Value::influenced(input.influences, lost!(flat Dig)));
                };
                let accepted = super::Predicate::from(helm_schema_core::Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "object".to_owned(),
                });
                let decision = state.heap.arena.decision(
                    accepted.clone(),
                    accepted.negated(),
                    super::Coverage::Exact,
                );
                match state
                    .heap
                    .arena
                    .path_guard(&state.active)
                    .implies_test(&decision)
                {
                    Some(true) => {}
                    Some(false) => return Err(TransferDemand::Abort(AbortReason::Type)),
                    None => return Err(TransferDemand::Survival(decision)),
                }
            }
            super::kinds::GoType::Nil
            | super::kinds::GoType::Bool
            | super::kinds::GoType::String
            | super::kinds::GoType::Slice
            | super::kinds::GoType::Int
            | super::kinds::GoType::Int64
            | super::kinds::GoType::Uint64
            | super::kinds::GoType::Float64 => {
                return Err(TransferDemand::Abort(AbortReason::Type));
            }
        }
        let Some(GuardValue::String(key)) = key.constant() else {
            return Ok(Value::influenced(input.influences, lost!(flat Dig)));
        };
        let present = state.field_presence(&value, key);
        // Testing an unknown leaf would create a fresh decision on every retry.
        if matches!(
            present.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(_),
                origin: _,
            })
        ) {
            return Ok(Value::influenced(input.influences, lost!(flat Dig)));
        }
        let decision = state.test(&present);
        match decision.constant_outcome().or_else(|| {
            state
                .heap
                .arena
                .path_guard(&state.active)
                .implies_test(&decision)
        }) {
            Some(true) => value = state.field(&value, key),
            Some(false) => return Ok(fallback.clone()),
            None => return Err(TransferDemand::Choice(decision)),
        }
    }
    Ok(value)
}

fn transfer_find(input: TransferInput<'_>, state: &State) -> Value {
    let part = Value::scalar(super::ScalarType::String, None)
        .with_influences(input.influences, lost!(flat StringMatch));
    if let Some(GuardValue::String(pattern)) = input.first.constant() {
        return part.derived(
            state.heap.freeze(&input.last),
            super::relationship::ValueOperation::Text(
                super::relationship::TextTransform::RegexFind(pattern.clone()),
            ),
        );
    }
    // A match in an empty text is empty too.
    // Test the text after conversion, since zero and false both print nonempty text.
    Value::select(state.test(&input.last), part, Value::string(""))
}

fn transfer_sequence(input: TransferInput<'_>) -> Value {
    let TransferInput {
        arguments,
        influences,
        function: _,
        first: _,
        last: _,
    } = input;
    if arguments.len() > 128 {
        tracing::debug!(reason = ?super::BoundReason::StringSlots, "widen sequence");
        Value::influenced(influences, lost!(flat List))
    } else {
        Value::sequence(arguments.to_vec())
    }
}

fn transfer_int_progression(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;
    let nonempty = match arguments {
        [count] => state.test(count),
        [start, limit, stride] => progression_nonempty(state, start, limit, stride),
        _ => return Value::unknown(),
    };
    Value::leaf(Datum::Unknown(super::UnknownValue {
        types: super::TypeCoverage::Sequence,
        aliases: super::Reach::empty(),
    }))
    .derived_with_inputs(
        state.heap.freeze(&Value::sequence(arguments.to_vec())),
        ValueOperation::IntProgression { nonempty },
        influences,
    )
}

impl super::relationship::IntProgression<'_> {
    pub(super) fn items(&self) -> Option<Vec<i64>> {
        let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = self.operands.node.as_ref()
        else {
            return None;
        };
        let (start, limit, stride) = match sequence.items()? {
            [count] => {
                let count = int_literal(count)?;
                (0, count, if count < 0 { -1 } else { 1 })
            }
            [start, limit, stride] => (
                int_literal(start)?,
                int_literal(limit)?,
                int_literal(stride)?,
            ),
            _ => return None,
        };
        progression_items(start, limit, stride)
    }
}

fn progression_nonempty(
    state: &State,
    start: &Value,
    limit: &Value,
    stride: &Value,
) -> Rc<super::FrozenTest> {
    use super::ordering::{Order, ordered_value};

    let compare = |order, left, right| {
        let condition = ordered_value(state, order, left, right)
            .unwrap_or_else(|| Value::scalar(super::ScalarType::Bool, None));
        state.test(&condition)
    };
    let zero = Value::literal(GuardValue::Int(0));
    let no = state.test(&Value::literal(GuardValue::Bool(false)));
    let arena = &state.heap.arena;
    let descending = arena.choose_test(
        compare(Order::Less, stride, &zero),
        compare(Order::Greater, start, limit),
        no,
    );
    arena.choose_test(
        compare(Order::Greater, stride, &zero),
        compare(Order::Less, start, limit),
        descending,
    )
}

fn transfer_seq(input: TransferInput<'_>) -> Value {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;
    if arguments.is_empty() || arguments.len() > 3 {
        return Value::string("");
    }
    let unknown = || {
        Value::scalar(super::ScalarType::String, None)
            .with_influences(influences.clone(), lost!(flat Arithmetic))
    };
    let Some(arguments) = arguments
        .iter()
        .map(int_literal)
        .collect::<Option<Vec<_>>>()
    else {
        return unknown();
    };
    let (start, end, step) = match *arguments.as_slice() {
        [end] => (1, end, None),
        [start, end] => (start, end, None),
        [start, step, end] if end >= start || step <= 0 => (start, end, Some(step)),
        _ => return Value::string(""),
    };
    // Sprig's inclusive endpoint adjustment wraps before untilStep checks the direction.
    let increment = if end < start { -1 } else { 1 };
    progression_items(
        start,
        end.wrapping_add(increment),
        step.unwrap_or(increment),
    )
    .map_or_else(unknown, |items| {
        Value::string(
            &items
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        )
    })
}

fn int_literal(value: &Value) -> Option<i64> {
    if let Some(GuardValue::Int(n)) = value.constant() {
        Some(*n)
    } else {
        None
    }
}

fn progression_items(start: i64, limit: i64, stride: i64) -> Option<Vec<i64>> {
    use std::cmp::Ordering;

    let in_range: fn(i64, i64) -> bool = match stride.cmp(&0) {
        Ordering::Less => |current, limit| current > limit,
        Ordering::Greater => |current, limit| current < limit,
        Ordering::Equal => return Some(Vec::new()),
    };
    let mut items = Vec::new();
    let mut current = start;
    while in_range(current, limit) {
        if items.len() == 32 {
            return None;
        }
        items.push(current);
        current = current.wrapping_add(stride);
    }
    Some(items)
}

/// Records the abort of every strict parser operand outside its grammar (catalog grammar column).
///
/// No abort exit is built here: the failure is recorded as its proved input preimage, and the
/// continuing state keeps the inputs the grammar admits.
fn record_parser_failures(function: &str, arguments: &[Value], state: &mut State) {
    use helm_schema_core::ValuePattern;

    let semantics = crate::function_semantics::function_semantics(function);
    let mut demands = Vec::new();
    if let Some((index, pattern)) =
        crate::function_semantics::strict_parser_operand_pattern(semantics, arguments.len())
    {
        demands.push((index, pattern));
    }
    for index in 0..arguments.len() {
        if let Some(grammar) =
            crate::function_semantics::strict_collection_item_pattern(semantics, index)
        {
            demands.push((
                index,
                ValuePattern::Array {
                    prefix: Vec::new(),
                    items: Some(Box::new(ValuePattern::String {
                        pattern: grammar.to_owned(),
                    })),
                },
            ));
        }
    }
    for (index, pattern) in demands {
        let Some(operand) = arguments.get(index) else {
            continue;
        };
        if let Some(preimage) = lexical_preimage(state, operand, &pattern) {
            record_lexical_failure(state, &preimage.unmatched);
        }
    }
}

/// Records a lexical preimage failure on its target input path when the failure constrains one
/// values path, falling back to a root `KnownFailure` for multi-path or constant aborts.
pub(super) fn record_lexical_failure(state: &mut State, unmatched: &Predicate) {
    if unmatched == &Predicate::False {
        return;
    }
    if let Some((path, required, requires_presence)) = single_path_required_value_pattern(unmatched)
        && path
            .segments()
            .filter(|segment| segment.is_each_member())
            .count()
            <= 1
    {
        let condition = super::output::RuntimeCondition::at_requirement(state);
        let binder = state.body_loops();
        state.record_consumption(
            path,
            super::ConsumptionDomain::Known {
                preimage: helm_schema_core::FailValueRequirement::MatchesValue(
                    std::sync::Arc::new(required),
                ),
                requires_presence,
            },
            &[],
            &Predicate::True,
            &condition,
            &binder,
        );
        return;
    }
    state.record_failure(unmatched);
}

fn single_path_required_value_pattern(
    unmatched: &Predicate,
) -> Option<(ValuesPath, ValuePattern, bool)> {
    let paths = unmatched.value_paths();
    if paths.len() != 1 {
        return None;
    }
    let path = paths.into_iter().next()?;
    path.segments().next()?;
    let (present_bad, absent_bad) = predicate_to_path_pattern(unmatched, &path, 64)?;
    let required = negate_value_pattern(present_bad);
    Some((path, required, absent_bad))
}

fn negate_value_pattern(pattern: ValuePattern) -> ValuePattern {
    match pattern {
        ValuePattern::Not(inner) => *inner,
        ValuePattern::Any => ValuePattern::AnyOf(Vec::new()),
        ValuePattern::AnyOf(parts) if parts.is_empty() => ValuePattern::Any,
        ValuePattern::AllOf(parts) if parts.is_empty() => ValuePattern::AnyOf(Vec::new()),
        ValuePattern::AnyOf(parts) => {
            ValuePattern::AllOf(parts.into_iter().map(negate_value_pattern).collect())
        }
        ValuePattern::AllOf(parts) => {
            ValuePattern::AnyOf(parts.into_iter().map(negate_value_pattern).collect())
        }
        other => ValuePattern::Not(Box::new(other)),
    }
}

fn helm_falsy_value_pattern() -> ValuePattern {
    ValuePattern::AnyOf(vec![
        ValuePattern::Null,
        ValuePattern::Literal(helm_schema_core::ValueLiteral::Scalar(GuardValue::Bool(
            false,
        ))),
        ValuePattern::Literal(helm_schema_core::ValueLiteral::Scalar(GuardValue::Int(0))),
        ValuePattern::String {
            pattern: "^$".to_owned(),
        },
        ValuePattern::Array {
            prefix: Vec::new(),
            items: None,
        },
        ValuePattern::Object {
            keys: Box::new(ValuePattern::AnyOf(Vec::new())),
            values: Box::new(ValuePattern::Any),
        },
    ])
}

fn predicate_to_path_pattern(
    predicate: &Predicate,
    path: &ValuesPath,
    depth: usize,
) -> Option<(ValuePattern, bool)> {
    let depth = depth.checked_sub(1)?;
    match predicate.kind() {
        helm_schema_core::PredicateKind::True => Some((ValuePattern::Any, true)),
        helm_schema_core::PredicateKind::False => Some((ValuePattern::AnyOf(Vec::new()), false)),
        helm_schema_core::PredicateKind::Not(inner) => {
            let (present, absent) = predicate_to_path_pattern(inner, path, depth)?;
            Some((negate_value_pattern(present), !absent))
        }
        helm_schema_core::PredicateKind::And(parts) => {
            let mut present = Vec::with_capacity(parts.len());
            let mut present_false = false;
            let mut absent = true;
            for part in parts {
                let (part_present, part_absent) = predicate_to_path_pattern(part, path, depth)?;
                absent &= part_absent;
                if matches!(&part_present, ValuePattern::AnyOf(items) if items.is_empty()) {
                    present_false = true;
                } else if !present_false && part_present != ValuePattern::Any {
                    present.push(part_present);
                }
            }
            let combined = if present_false {
                ValuePattern::AnyOf(Vec::new())
            } else {
                match present.len() {
                    0 => ValuePattern::Any,
                    1 => present.remove(0),
                    _ => ValuePattern::AllOf(present),
                }
            };
            Some((combined, absent))
        }
        helm_schema_core::PredicateKind::Or(parts) => {
            let mut present = Vec::with_capacity(parts.len());
            let mut present_true = false;
            let mut absent = false;
            for part in parts {
                let (part_present, part_absent) = predicate_to_path_pattern(part, path, depth)?;
                absent |= part_absent;
                if part_present == ValuePattern::Any {
                    present_true = true;
                } else if !present_true
                    && !matches!(&part_present, ValuePattern::AnyOf(items) if items.is_empty())
                {
                    present.push(part_present);
                }
            }
            let combined = if present_true {
                ValuePattern::Any
            } else {
                match present.len() {
                    0 => ValuePattern::AnyOf(Vec::new()),
                    1 => present.remove(0),
                    _ => ValuePattern::AnyOf(present),
                }
            };
            Some((combined, absent))
        }
        helm_schema_core::PredicateKind::Guard(guard) => guard_to_path_pattern(guard, path),
        helm_schema_core::PredicateKind::Approximate { .. } => None,
    }
}

fn guard_to_path_pattern(guard: &Guard, path: &ValuesPath) -> Option<(ValuePattern, bool)> {
    match guard {
        Guard::MatchesValue {
            path: target,
            pattern,
        } if target == path => Some((pattern.as_ref().clone(), false)),
        Guard::MatchesPattern {
            path: target,
            pattern,
            templated: false,
        } if target == path => Some((
            ValuePattern::String {
                pattern: pattern.clone(),
            },
            false,
        )),
        Guard::NotMatchesPattern {
            path: target,
            pattern,
        } if target == path => Some((
            ValuePattern::AllOf(vec![
                ValuePattern::String {
                    pattern: String::new(),
                },
                ValuePattern::Not(Box::new(ValuePattern::String {
                    pattern: pattern.clone(),
                })),
            ]),
            false,
        )),
        Guard::Absent { path: target } if target == path => Some((ValuePattern::Null, true)),
        Guard::Truthy { path: target } | Guard::With { path: target } if target == path => Some((
            ValuePattern::Not(Box::new(helm_falsy_value_pattern())),
            false,
        )),
        Guard::Not { path: target } if target == path => Some((helm_falsy_value_pattern(), true)),
        Guard::Eq {
            path: target,
            value,
        } if target == path => {
            let absent = matches!(value, GuardValue::Null);
            let pattern = if absent {
                ValuePattern::Null
            } else {
                ValuePattern::Literal(helm_schema_core::ValueLiteral::Scalar(value.clone()))
            };
            Some((pattern, absent))
        }
        Guard::NotEq {
            path: target,
            value,
        } if target == path => {
            let is_null = matches!(value, GuardValue::Null);
            let pattern = if is_null {
                ValuePattern::Not(Box::new(ValuePattern::Null))
            } else {
                ValuePattern::Not(Box::new(ValuePattern::Literal(
                    helm_schema_core::ValueLiteral::Scalar(value.clone()),
                )))
            };
            Some((pattern, !is_null))
        }
        Guard::TypeIs {
            path: target,
            schema_type,
        } if target == path => Some((
            schema_type_value_pattern(schema_type)?,
            schema_type == "null",
        )),
        Guard::NotTypeIs {
            path: target,
            schema_type,
        } if target == path => Some((
            negate_value_pattern(schema_type_value_pattern(schema_type)?),
            schema_type != "null",
        )),
        _ => None,
    }
}

fn schema_type_value_pattern(schema_type: &str) -> Option<ValuePattern> {
    Some(match schema_type {
        "null" => ValuePattern::Null,
        "boolean" => ValuePattern::AnyOf(vec![
            ValuePattern::Literal(helm_schema_core::ValueLiteral::Scalar(GuardValue::Bool(
                true,
            ))),
            ValuePattern::Literal(helm_schema_core::ValueLiteral::Scalar(GuardValue::Bool(
                false,
            ))),
        ]),
        "number" => crate::function_semantics::number_value_pattern(),
        "string" => ValuePattern::String {
            pattern: String::new(),
        },
        "array" => ValuePattern::Array {
            prefix: Vec::new(),
            items: Some(Box::new(ValuePattern::Any)),
        },
        "object" => ValuePattern::Object {
            keys: Box::new(ValuePattern::Any),
            values: Box::new(ValuePattern::Any),
        },
        _ => return None,
    })
}

pub(super) fn lexical_preimage(
    state: &State,
    value: &Value,
    pattern: &helm_schema_core::ValuePattern,
) -> Option<super::relationship::LexicalPreimage> {
    let frozen = state.heap.freeze(value);
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query =
        super::relationship::RelationshipQuery::new(&inputs, &state.heap.arena.predicate_memo, 512);
    let ambient = state.heap.arena.path_guard(&state.active);
    query.lexical_preimage(&frozen, pattern, &ambient)
}

/// Compares through the constraint's exact version language, lifted to the version's inputs.
fn transfer_semver_compare(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first,
        last: _,
    } = input;

    let Some(GuardValue::String(constraint)) = first.constant() else {
        return Value::influenced(influences, lost!(flat SemverCompare));
    };
    let Some(version) = arguments.get(1) else {
        return Value::influenced(influences, lost!(flat SemverCompare));
    };
    if let Some(GuardValue::String(version)) = version.constant() {
        let result = helm_schema_ast::semver_constraint_matches_version(constraint, version);
        return Value::with_influences(
            result.map_or_else(
                || Value::scalar(super::ScalarType::Bool, None),
                |result| Value::literal(GuardValue::Bool(result)),
            ),
            influences,
            lost!(flat SemverCompare),
        );
    }
    // Spellings outside the parser's grammar abort through the recorded parse failure, so on
    // every live path the constraint's language alone decides the comparison.
    let Some(accepted) = helm_schema_ast::semver_constraint_match_pattern(constraint) else {
        return Value::with_influences(
            Value::scalar(super::ScalarType::Bool, None),
            influences,
            lost!(flat SemverCompare),
        );
    };
    let Some(preimage) = lexical_preimage(state, version, &accepted) else {
        return Value::with_influences(
            Value::scalar(super::ScalarType::Bool, None),
            influences,
            lost!(flat SemverCompare),
        );
    };
    let super::relationship::LexicalPreimage {
        matched,
        unmatched,
        exact,
    } = preimage;
    super::ordering::certified_truth(state, matched, unmatched, exact, influences)
}

fn transfer_dictionary(input: TransferInput<'_>, state: &mut State) -> Value {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;

    let value = state.heap.map(Remainder::Closed);
    if let Some(id) = state.map_target(&value) {
        for pair in arguments.chunks(2) {
            let Some(key) = pair.first().and_then(scalar_text) else {
                let inputs = Rc::new(influences.clone());
                crate::losses::record_region(&inputs, lost!(flat Dictionary));
                state.heap.install(
                    id.clone(),
                    ObjectVersion {
                        revision: state.heap.arena.snapshot(),
                        multiplicity: super::Multiplicity::Singleton,
                        data: ObjectData::Widened {
                            inputs,
                            reachable: super::heap::values_reach(arguments),
                        },
                        strings: None,
                    },
                );
                return value;
            };
            let value = pair.get(1).cloned().unwrap_or_else(|| Value::string(""));
            state.heap.write(&id, &key, Field::Present(value));
        }
    }
    value
}

fn transfer_write_map(input: TransferInput<'_>, state: &mut State) -> Result<Value, AbortReason> {
    let TransferInput {
        function,
        arguments,
        influences,
        first,
        last: _,
    } = input;

    // `set` and `unset` abort on a non-map receiver, and `set` also aborts on a nil map, so only
    // a surviving map arm writes.
    let first = if function == "set" {
        super::layers::writable_map_operand(&first)
    } else {
        super::layers::map_operand(&first)
    }
    .unwrap_or(first);
    if super::layers::known_non_map(&first) {
        return Err(AbortReason::Type);
    }
    if matches!(
        first.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _
            },
            origin: _
        })
    ) {
        return if function == "set" {
            Err(AbortReason::Type)
        } else {
            Ok(first)
        };
    }
    let Some(key) = arguments
        .get(1)
        .and_then(Value::constant)
        .and_then(|value| match value {
            GuardValue::String(key) => Some(key),
            GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_) => {
                None
            }
        })
    else {
        if let Some(target) = state.map_target(&first) {
            widen_map(
                &target,
                &influences,
                arguments.get(1..).unwrap_or_default(),
                state,
            );
            let returned = Value::leaf(Datum::Map {
                view: MapType::Interface,
                target: Some(target),
            });
            return Ok(returned.with_influences(influences, lost!(flat SetUnset)));
        }
        // `set` and `unset` write only their receiver: an unresolved one widens what it reaches.
        let lost = lost!(flat SetUnset);
        move_strings(std::slice::from_ref(&first), arguments, state, lost);
        return Ok(Value::influenced(influences, lost));
    };
    let Some(id) = state.map_target(&first) else {
        let lost = lost!(flat SetUnset);
        move_strings(std::slice::from_ref(&first), arguments, state, lost);
        return Ok(Value::influenced(influences, lost));
    };
    let field = if function == "unset" {
        Field::Absent
    } else {
        Field::Present(arguments.get(2).cloned().unwrap_or_else(Value::unknown))
    };
    let stated = state
        .heap
        .version
        .object(&id)
        .and_then(|object| object.strings.clone())
        .filter(|_| function == "set")
        .and_then(|strings| {
            entry_strings(
                Some(strings.as_ref().clone()),
                arguments.get(1..).unwrap_or_default(),
                state,
            )
        });
    state.heap.write(&id, key, field);
    if let Some(strings) = stated {
        state.heap.state_strings(&id, strings);
    }
    let returned_inputs = state.heap.freeze(&first).inputs();
    let mut returned = Value::leaf(Datum::Map {
        view: MapType::Interface,
        target: Some(id),
    });
    if !returned_inputs.is_empty()
        && let ValueNode::Leaf(Leaf { datum: _, origin }) = Rc::make_mut(&mut returned.node)
    {
        origin.influences.extend(returned_inputs);
    }
    Ok(returned)
}

fn transfer_index(input: TransferInput<'_>, state: &mut State) -> Result<Value, TransferDemand> {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first,
        last: _,
    } = input;

    let mut value = first;
    for key in arguments.iter().skip(1) {
        value = match key.constant() {
            Some(GuardValue::String(key)) => {
                state.record_requirement(
                    &value,
                    &super::Predicate::True,
                    super::query::RequirementKind::StringIndex,
                );
                match state.heap.freeze(&value).go_type() {
                    super::kinds::GoType::Map | super::kinds::GoType::Unknown => {}
                    super::kinds::GoType::Nil
                    | super::kinds::GoType::Bool
                    | super::kinds::GoType::String
                    | super::kinds::GoType::Slice
                    | super::kinds::GoType::Int
                    | super::kinds::GoType::Int64
                    | super::kinds::GoType::Uint64
                    | super::kinds::GoType::Float64 => {
                        return Err(TransferDemand::Abort(AbortReason::Type));
                    }
                }
                state.field(&value, key)
            }
            Some(GuardValue::Int(index)) => transfer_int_index(&value, *index, &influences, state)
                .map_err(TransferDemand::Abort)?,
            Some(GuardValue::Null | GuardValue::Bool(_) | GuardValue::Float(_)) | None => {
                index_symbolic_key(&value, key, &influences, state)?
            }
        };
    }
    state.record_value_read(&value, super::ReadCoverage::ExactPath);
    Ok(value)
}

/// `index` at a key the analysis does not know. A map converts no key: any other key than a string
/// aborts, and a string it does not hold reads the zero value of its element type.
fn index_symbolic_key(
    value: &Value,
    key: &Value,
    influences: &BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Result<Value, TransferDemand> {
    let value = state.consumed(value);
    if let ValueNode::Select {
        decision,
        yes: _,
        no: _,
    } = value.node.as_ref()
    {
        return Err(TransferDemand::Choice(Rc::clone(decision)));
    }
    let mut lost = lost!(flat Index);
    if state.heap.freeze(&value).go_type() == super::kinds::GoType::Map {
        match state.heap.freeze(key).go_type() {
            super::kinds::GoType::String | super::kinds::GoType::Unknown => {}
            super::kinds::GoType::Nil
            | super::kinds::GoType::Bool
            | super::kinds::GoType::Int
            | super::kinds::GoType::Int64
            | super::kinds::GoType::Uint64
            | super::kinds::GoType::Float64
            | super::kinds::GoType::Map
            | super::kinds::GoType::Slice => {
                state.record_failure(&Predicate::True);
                return Err(TransferDemand::Abort(AbortReason::Type));
            }
        }
        state.record_requirement(
            key,
            &Predicate::True,
            super::query::RequirementKind::StrictArgument {
                kind: super::kinds::GoType::String,
                allows_nil: false,
            },
        );
        demand_input_type(key, "string", state)?;
        match state.at_symbolic_key(&value, key, |state, key| state.field(&value, key)) {
            Ok(member) => return Ok(member),
            Err(unanswered) => lost = unanswered,
        }
    }
    Ok(super::heap::unknown_member(
        std::slice::from_ref(&value),
        influences.clone(),
        lost,
    ))
}

/// The call survives only where an untyped input operand has `schema_type`.
fn demand_input_type(
    subject: &Value,
    schema_type: &str,
    state: &State,
) -> Result<(), TransferDemand> {
    let Some(path) = subject
        .identity()
        .filter(|_| state.heap.freeze(subject).go_type() == super::kinds::GoType::Unknown)
    else {
        return Ok(());
    };
    let accepted = Predicate::from(Guard::TypeIs {
        path: path.clone(),
        schema_type: schema_type.to_owned(),
    });
    let test =
        state
            .heap
            .arena
            .decision(accepted.clone(), accepted.negated(), super::Coverage::Exact);
    match state
        .heap
        .arena
        .path_guard(&state.active)
        .implies_test(&test)
    {
        Some(true) => Ok(()),
        Some(false) => Err(TransferDemand::Abort(AbortReason::Type)),
        None => Err(TransferDemand::Survival(test)),
    }
}

fn transfer_int_index(
    value: &Value,
    index: i64,
    influences: &BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Result<Value, AbortReason> {
    let Ok(index) = usize::try_from(index) else {
        state.record_failure(&Predicate::True);
        return Err(AbortReason::Type);
    };
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => {
            if index >= slice.length {
                state.record_failure(&Predicate::True);
                return Err(AbortReason::Type);
            }
            Ok(Value::leaf(Datum::Slot {
                backing: slice.backing.clone(),
                index: slice.start + index,
            }))
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => {
            if index >= sequence.length {
                state.record_failure(&Predicate::True);
                return Err(AbortReason::Type);
            }
            Ok(sequence
                .items()
                .and_then(|items| items.get(index))
                .cloned()
                .unwrap_or_else(|| {
                    super::heap::unknown_member(
                        std::slice::from_ref(value),
                        influences.clone(),
                        lost!(flat Index),
                    )
                }))
        }
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => {
            state.record_requirement(
                value,
                &Predicate::True,
                super::query::RequirementKind::IntIndex { index },
            );
            if index == 0
                && let Some(piece) = first_piece(value)
            {
                return Ok(piece);
            }
            let source = state.heap.freeze(value);
            match source.go_type() {
                super::kinds::GoType::Nil
                | super::kinds::GoType::Bool
                | super::kinds::GoType::Int
                | super::kinds::GoType::Int64
                | super::kinds::GoType::Uint64
                | super::kinds::GoType::Float64
                | super::kinds::GoType::Map => {
                    if value.is_invalid() || value.identity().is_none() {
                        state.record_failure(&Predicate::True);
                    }
                    Err(AbortReason::Type)
                }
                super::kinds::GoType::String
                | super::kinds::GoType::Slice
                | super::kinds::GoType::Unknown => {
                    if let Some(GuardValue::String(text)) = value.constant() {
                        let Some(&byte) = text.as_bytes().get(index) else {
                            state.record_failure(&Predicate::True);
                            return Err(AbortReason::Type);
                        };
                        return Ok(Value::scalar(
                            super::ScalarType::Uint8,
                            Some(super::scalar_value::ScalarContent::Literal(
                                GuardValue::Int(i64::from(byte)),
                            )),
                        ));
                    }
                    Ok(super::heap::unknown_member(
                        std::slice::from_ref(value),
                        influences.clone(),
                        lost!(flat Index),
                    )
                    .derived(source, ValueOperation::Item(Item::Index(index))))
                }
            }
        }
    }
}

/// The first entry of a text split at a literal, which every text has.
fn first_piece(list: &Value) -> Option<Value> {
    let super::relationship::Derivation {
        source,
        operation: super::relationship::ValueOperation::SplitLiteral { separator },
    } = list.operation_preimage()?
    else {
        return None;
    };
    Some(Value::scalar(super::ScalarType::String, None).derived(
        source.clone(),
        super::relationship::ValueOperation::Text(super::relationship::TextTransform::Cut(
            separator.clone(),
        )),
    ))
}

fn transfer_sequence_edge(
    input: TransferInput<'_>,
    state: &mut State,
) -> Result<Value, AbortReason> {
    let TransferInput {
        function,
        arguments: _,
        influences,
        first,
        last: _,
    } = input;

    state.record_requirement(
        &first,
        &Predicate::True,
        super::query::RequirementKind::StrictArgument {
            kind: super::kinds::GoType::Slice,
            allows_nil: false,
        },
    );

    if first
        .operation_preimage()
        .and_then(super::relationship::Derivation::int_progression)
        .is_some_and(|progression| progression.is_proven_empty())
    {
        return Ok(Value::nil());
    }

    if function == "first"
        && let Some(piece) = first_piece(&first)
    {
        return Ok(piece);
    }
    if function == "last"
        && let Some(super::relationship::Derivation {
            source,
            operation: super::relationship::ValueOperation::SplitLiteral { separator },
        }) = first.operation_preimage()
    {
        if let Some(GuardValue::String(text)) = source.value.constant()
            && let Some(segment) = text.split(separator.as_str()).last()
        {
            return Ok(Value::string(segment));
        }
        return Ok(Value::scalar(super::ScalarType::String, None).derived(
            source.clone(),
            super::relationship::ValueOperation::SplitSegment(helm_schema_core::SplitSegmentUse {
                separator: separator.clone(),
                last: true,
            }),
        ));
    }

    if let ValueNode::Leaf(Leaf {
        datum: Datum::Strings(slice),
        origin: _,
    }) = first.node.as_ref()
    {
        if slice.length == 0 {
            return Ok(Value::nil());
        }
        let index = slice.start
            + if function == "first" {
                0
            } else {
                slice.length - 1
            };
        return Ok(state.consumed(&Value::leaf(Datum::Slot {
            backing: slice.backing.clone(),
            index,
        })));
    }
    let Some(items) = sequence_items(&first, state) else {
        if known_non_sequence(&first, state) {
            return Err(AbortReason::Type);
        }
        return Ok(Value::influenced(
            influences.clone(),
            lost!(flat SequenceEdge),
        ));
    };
    Ok(if function == "first" {
        items.first()
    } else {
        items.last()
    }
    .cloned()
    .unwrap_or_else(Value::nil))
}

fn transfer_concat(input: TransferInput<'_>, state: &mut State) -> Result<Value, AbortReason> {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;

    for operand in arguments {
        state.record_requirement(
            operand,
            &Predicate::True,
            super::query::RequirementKind::StrictArgument {
                kind: super::kinds::GoType::Slice,
                allows_nil: false,
            },
        );
    }

    let mut result = Some(Vec::new());
    for operand in arguments {
        if let Some(items) = result.as_mut()
            && let Some(next) = sequence_items(operand, state)
        {
            items.extend(next);
            if items.len() <= 128 {
                continue;
            }
        } else if known_non_sequence(operand, state) {
            return Err(AbortReason::Type);
        }
        result = None;
    }
    Ok(match result {
        Some(items) if items.is_empty() => Value::nil_sequence(),
        Some(items) => sequence_with_unknown_capacity(items),
        None => attach_sequence_parts(
            super::heap::unknown_member(arguments, influences, lost!(flat Concat)),
            arguments,
            super::relationship::SequencePartsPreservation::AllSlices,
            state,
        ),
    })
}

fn transfer_initial(input: TransferInput<'_>, state: &mut State) -> Result<Value, TransferDemand> {
    use super::kinds::GoType;

    let subject = &input.first;
    state.record_requirement(
        subject,
        &Predicate::True,
        super::query::RequirementKind::StrictArgument {
            kind: GoType::Slice,
            allows_nil: false,
        },
    );
    demand_input_type(subject, "array", state)?;
    transfer_sequence_edit(input, state).map_err(TransferDemand::Abort)
}

fn attach_sequence_parts(
    value: Value,
    parts: &[Value],
    preservation: super::relationship::SequencePartsPreservation,
    state: &State,
) -> Value {
    let mut budget = 32_usize;
    if !parts
        .iter()
        .all(|part| can_track_sequence_parts(part, 0, &mut budget))
    {
        // Past the bound the list keeps what holds of every string in its parts.
        let strings = parts
            .iter()
            .map(|part| super::string_contents::StringContents::of(part, state))
            .reduce(|held, added| held?.and(&added?, &state.heap.arena.predicate_memo))
            .flatten();
        return match strings {
            Some(strings) => Rc::new(strings).describe(value, &state.heap),
            None => value,
        };
    }
    value.derived(
        state.heap.freeze(&Value::sequence(parts.to_vec())),
        super::relationship::ValueOperation::SequenceParts(preservation),
    )
}

/// Whether `value` carries concrete or traceable operands worth retaining on a `SequenceParts`
/// derivation without pinning loop-widened summaries across heap versions.
fn can_track_sequence_parts(value: &Value, seq_depth: usize, budget: &mut usize) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            can_track_sequence_parts(yes, seq_depth, budget)
                && can_track_sequence_parts(no, seq_depth, budget)
        }
        ValueNode::Leaf(Leaf { datum, origin }) => {
            if let Some(derivation) = &origin.derivation {
                match &derivation.operation {
                    super::relationship::ValueOperation::SequenceParts(_) => {
                        return seq_depth < 3
                            && can_track_sequence_parts(
                                &derivation.source.value,
                                seq_depth + 1,
                                budget,
                            );
                    }
                    super::relationship::ValueOperation::Summarized(_) => return true,
                    _ => {}
                }
            }
            if origin.identity.is_some() {
                return true;
            }
            !matches!(
                datum,
                Datum::Unknown(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    }
            ) || origin.derivation.is_some()
        }
    }
}

fn transfer_sequence_edit(
    input: TransferInput<'_>,
    state: &mut State,
) -> Result<Value, AbortReason> {
    let TransferInput {
        function,
        arguments: _,
        influences,
        first,
        last,
    } = input;

    state.record_requirement(
        &first,
        &Predicate::True,
        super::query::RequirementKind::StrictArgument {
            kind: super::kinds::GoType::Slice,
            allows_nil: false,
        },
    );

    let fallback = |state: &State| {
        let (parts, preservation) = match function {
            "append" | "mustAppend" | "push" | "prepend" | "mustPrepend" => (
                vec![first.clone(), last.clone()],
                super::relationship::SequencePartsPreservation::SliceAndItem,
            ),
            "reverse" | "mustReverse" => (
                vec![first.clone()],
                super::relationship::SequencePartsPreservation::AllSlices,
            ),
            "rest" | "mustRest" | "initial" | "mustInitial" | "compact" | "mustCompact"
            | "uniq" | "mustUniq" => (
                vec![first.clone()],
                super::relationship::SequencePartsPreservation::SubsetOrTransformed,
            ),
            _ => return Value::influenced(influences.clone(), lost!(flat SequenceEdit)),
        };
        let value =
            super::heap::unknown_member(&parts, influences.clone(), lost!(flat SequenceEdit));
        attach_sequence_parts(value, &parts, preservation, state)
    };
    let Some(mut items) = sequence_items(&first, state) else {
        if known_non_sequence(&first, state) {
            return Err(AbortReason::Type);
        }
        return Ok(fallback(state));
    };
    match function {
        "append" | "mustAppend" | "push" => items.push(last.clone()),
        "prepend" | "mustPrepend" => items.insert(0, last.clone()),
        "reverse" | "mustReverse" => items.reverse(),
        "rest" | "mustRest" => {
            if items.is_empty() {
                return Ok(Value::nil_sequence());
            }
            if !items.is_empty() {
                items.remove(0);
            }
        }
        "initial" | "mustInitial" => {
            if items.is_empty() {
                return Ok(Value::nil_sequence());
            }
            items.truncate(items.len().saturating_sub(1));
        }
        "compact" | "mustCompact" | "uniq" | "mustUniq" => {
            let Some(kept) = kept_entries(function, items, state) else {
                return Ok(fallback(state));
            };
            items = kept;
        }
        _ => {
            return Ok(Value::influenced(
                influences.clone(),
                lost!(flat SequenceEdit),
            ));
        }
    }
    if items.len() > 128 {
        return Ok(fallback(state));
    }
    Ok(
        if matches!(
            function,
            "append" | "mustAppend" | "push" | "prepend" | "mustPrepend"
        ) {
            sequence_with_unknown_capacity(items)
        } else {
            Value::sequence(items)
        },
    )
}

/// The entries `compact` or `uniq` keeps, where that is decided for each of them.
fn kept_entries(function: &str, items: Vec<Value>, state: &State) -> Option<Vec<Value>> {
    if matches!(function, "uniq" | "mustUniq") {
        return (items.len() <= 1).then_some(items);
    }
    let mut kept = Vec::with_capacity(items.len());
    for item in items {
        if state.truth(&item)? {
            kept.push(item);
        }
    }
    Some(kept)
}

fn sequence_with_unknown_capacity(items: Vec<Value>) -> Value {
    let mut result = Value::sequence(items);
    if let ValueNode::Leaf(Leaf {
        datum: Datum::Sequence(sequence),
        origin: _,
    }) = Rc::make_mut(&mut result.node)
    {
        sequence.capacity = None;
    }
    result
}

fn transfer_without(input: TransferInput<'_>, state: &State) -> Result<Value, TransferDemand> {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first,
        last: _,
    } = input;
    let unknown = || {
        attach_sequence_parts(
            super::heap::unknown_member(
                std::slice::from_ref(&first),
                influences.clone(),
                lost!(flat Without),
            ),
            std::slice::from_ref(&first),
            super::relationship::SequencePartsPreservation::SubsetOrTransformed,
            state,
        )
    };
    let Some(items) = sequence_items(&first, state) else {
        return if known_non_sequence(&first, state) {
            Err(TransferDemand::Abort(AbortReason::Type))
        } else {
            Ok(unknown())
        };
    };
    let omitted = arguments.get(1..).unwrap_or_default();
    if items.len().saturating_mul(omitted.len()) > 128 {
        return Ok(unknown());
    }
    let mut retained = Vec::new();
    'items: for item in items {
        for omit in omitted {
            let equality =
                super::invoke::deep_equal(state, omit, &item).map(|value| state.consumed(&value));
            match equality.as_ref().and_then(Value::constant) {
                Some(GuardValue::Bool(true)) => continue 'items,
                Some(GuardValue::Bool(false)) => {}
                _ => {
                    for value in equality.iter().chain(std::iter::once(&item)) {
                        if let ValueNode::Select {
                            decision,
                            yes: _,
                            no: _,
                        } = value.node.as_ref()
                        {
                            return Err(TransferDemand::Choice(Rc::clone(decision)));
                        }
                    }
                    return Ok(unknown());
                }
            }
        }
        retained.push(item);
    }
    Ok(Value::sequence(retained))
}

fn transfer_split_list(input: TransferInput<'_>, state: &mut State) -> Value {
    let TransferInput {
        function: _,
        arguments: _,
        influences,
        first,
        last,
    } = input;

    let guard = state.heap.arena.path_guard(&state.active);
    let mut budget = super::work::WorkBudget::new(4096);
    let first = state.consumed(&first);
    let first =
        super::heap_select::restricted(&first, &|test| guard.implies_test(test), &mut budget)
            .unwrap_or(first);
    let last = state.consumed(&last);
    let last = super::heap_select::restricted(&last, &|test| guard.implies_test(test), &mut budget)
        .unwrap_or(last);
    let mut remaining_leaves = 32_usize;
    split_list_with_separator(
        &first,
        &last,
        &guard,
        &influences,
        state,
        &mut remaining_leaves,
    )
    .unwrap_or_else(|| Value::influenced(influences.clone(), lost!(flat Split)))
}

fn split_list_with_separator(
    separator: &Value,
    value: &Value,
    guard: &super::guard::RuntimeGuard,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    remaining_leaves: &mut usize,
) -> Option<Value> {
    match separator.node.as_ref() {
        ValueNode::Select { decision, yes, no } => match guard.implies_test(decision) {
            Some(true) => {
                split_list_with_separator(yes, value, guard, influences, state, remaining_leaves)
            }
            Some(false) => {
                split_list_with_separator(no, value, guard, influences, state, remaining_leaves)
            }
            None => {
                let yes_split = split_list_with_separator(
                    yes,
                    value,
                    guard,
                    influences,
                    state,
                    remaining_leaves,
                );
                let no_split = split_list_with_separator(
                    no,
                    value,
                    guard,
                    influences,
                    state,
                    remaining_leaves,
                );
                if yes_split.is_none() && no_split.is_none() {
                    return None;
                }
                let fallback = || Value::influenced(influences.clone(), lost!(flat Split));
                Some(Value::select(
                    Rc::clone(decision),
                    yes_split.unwrap_or_else(&fallback),
                    no_split.unwrap_or_else(&fallback),
                ))
            }
        },
        ValueNode::Leaf(_) => {
            let GuardValue::String(separator) = separator.constant()? else {
                return None;
            };
            split_list_value(value, separator, guard, influences, state, remaining_leaves)
        }
    }
}

fn split_list_value(
    value: &Value,
    separator: &str,
    guard: &super::guard::RuntimeGuard,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    remaining_leaves: &mut usize,
) -> Option<Value> {
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => match guard.implies_test(decision) {
            Some(true) => {
                split_list_value(yes, separator, guard, influences, state, remaining_leaves)
            }
            Some(false) => {
                split_list_value(no, separator, guard, influences, state, remaining_leaves)
            }
            None => {
                let yes_split =
                    split_list_value(yes, separator, guard, influences, state, remaining_leaves);
                let no_split =
                    split_list_value(no, separator, guard, influences, state, remaining_leaves);
                if yes_split.is_none() && no_split.is_none() {
                    return None;
                }
                let fallback = || Value::influenced(influences.clone(), lost!(flat Split));
                Some(Value::select(
                    Rc::clone(decision),
                    yes_split.unwrap_or_else(&fallback),
                    no_split.unwrap_or_else(&fallback),
                ))
            }
        },
        ValueNode::Leaf(_) => match value.constant() {
            Some(GuardValue::String(text)) => {
                let next = remaining_leaves.checked_sub(1)?;
                *remaining_leaves = next;
                let slots: Vec<Value> = split_parts(text, separator, None)
                    .into_iter()
                    .map(|part| Value::string(&part))
                    .collect();
                let length = slots.len();
                let backing = state
                    .heap
                    .allocate(ObjectData::Strings(slots), super::Multiplicity::Singleton);
                Some(Value::strings(backing, length))
            }
            None if !separator.is_empty() => Some(
                Value::leaf(Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Sequence,
                    aliases: super::Reach::empty(),
                }))
                .with_influences(influences.clone(), lost!(flat Split))
                .derived(
                    state.heap.freeze(value),
                    super::relationship::ValueOperation::SplitLiteral {
                        separator: separator.to_owned(),
                    },
                ),
            ),
            Some(_) | None => None,
        },
    }
}

fn transfer_regex_split(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function: _,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;

    let [pattern, source, limit] = arguments else {
        return Value::influenced(influences, lost!(flat Split));
    };
    let Some(GuardValue::Int(limit)) = limit.constant() else {
        return Value::influenced(influences, lost!(flat Split));
    };
    let Some(GuardValue::String(pattern)) = pattern.constant().filter(|_| *limit < 0) else {
        return Value::influenced(influences, lost!(flat Split));
    };
    let Some(pattern) = helm_schema_core::re2_to_ecma_pattern(pattern) else {
        return Value::influenced(influences, lost!(flat Split));
    };
    let Ok(parsed) = regex_syntax::Parser::new().parse(&pattern) else {
        return Value::influenced(influences, lost!(flat Split));
    };
    let regex_syntax::hir::HirKind::Literal(literal) = parsed.kind() else {
        return Value::influenced(influences, lost!(flat Split));
    };
    let Ok(separator) = std::str::from_utf8(&literal.0) else {
        return Value::influenced(influences, lost!(flat Split));
    };
    if helm_schema_core::escape_regex_literal(separator) != pattern {
        return Value::influenced(influences, lost!(flat Split));
    }
    Value::leaf(Datum::Unknown(super::UnknownValue {
        types: super::TypeCoverage::Sequence,
        aliases: super::Reach::empty(),
    }))
    .with_influences(influences, lost!(flat Split))
    .derived(
        state.heap.freeze(source),
        super::relationship::ValueOperation::SplitLiteral {
            separator: separator.to_owned(),
        },
    )
}

fn transfer_join(input: TransferInput<'_>, state: &mut State) -> Result<Value, TransferDemand> {
    let TransferInput {
        function: _,
        arguments: _,
        influences,
        first,
        last,
    } = input;

    // The joined text references no object.
    let text = || super::heap::unknown_member(&[], influences.clone(), lost!(flat Join));
    let Some(GuardValue::String(separator)) = first.constant() else {
        return Ok(text());
    };
    if matches!(
        last.node.as_ref(),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        }
    ) {
        let guard = state.heap.arena.path_guard(&state.active);
        let mut memo = ahash::AHashMap::new();
        let mut budget = 256_usize;
        let mut any_const = false;
        if let Some(joined) = join_selected_value(
            separator,
            &last,
            &guard,
            &influences,
            state,
            &mut memo,
            &mut budget,
            &mut any_const,
        ) && any_const
        {
            return Ok(joined);
        }
        return Ok(unknown_join(separator, &last, influences, state));
    }
    if let Some(items) = sequence_items(&last, state)
        && let Some(strings) = string_members(&items, state)?
    {
        return Ok(Value::string(&strings.join(separator)));
    }
    Ok(unknown_join(separator, &last, influences, state))
}

fn unknown_join(
    separator: &str,
    source: &Value,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &State,
) -> Value {
    Value::with_influences(
        Value::leaf(Datum::Scalar {
            go_type: super::ScalarType::String,
            content: None,
        }),
        influences,
        lost!(flat Join),
    )
    .derived(
        state.heap.freeze(source),
        super::relationship::ValueOperation::Join {
            separator: separator.to_owned(),
        },
    )
}

fn string_members_const(values: &[Value], state: &State) -> Option<Vec<String>> {
    let mut strings = Vec::new();
    for value in values {
        let value = selected_member(value, state);
        if value.constant() == Some(&GuardValue::Null) {
            continue;
        }
        strings.push(scalar_text(&value)?);
    }
    Some(strings)
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive memoized join folder threads separator, guard, influences, budget, and const flag"
)]
fn join_selected_value(
    separator: &str,
    value: &Value,
    guard: &super::guard::RuntimeGuard,
    influences: &BTreeSet<helm_schema_core::ValuesPath>,
    state: &State,
    memo: &mut ahash::AHashMap<*const ValueNode, Value>,
    budget: &mut usize,
    any_const: &mut bool,
) -> Option<Value> {
    let key = Rc::as_ptr(&value.node);
    if let Some(cached) = memo.get(&key) {
        return Some(cached.clone());
    }
    let next = budget.checked_sub(1)?;
    *budget = next;
    let result = match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            match decision
                .constant_outcome()
                .or_else(|| guard.implies_test(decision))
            {
                Some(true) => join_selected_value(
                    separator, yes, guard, influences, state, memo, budget, any_const,
                )?,
                Some(false) => join_selected_value(
                    separator, no, guard, influences, state, memo, budget, any_const,
                )?,
                None => {
                    let yes = join_selected_value(
                        separator, yes, guard, influences, state, memo, budget, any_const,
                    )?;
                    let no = join_selected_value(
                        separator, no, guard, influences, state, memo, budget, any_const,
                    )?;
                    if Rc::ptr_eq(&yes.node, &no.node)
                        || (yes.constant().is_some() && yes.constant() == no.constant())
                    {
                        yes
                    } else {
                        Value::select(Rc::clone(decision), yes, no)
                    }
                }
            }
        }
        ValueNode::Leaf(_) => {
            if let Some(items) = sequence_items(value, state)
                && let Some(strings) = string_members_const(&items, state)
            {
                *any_const = true;
                Value::string(&strings.join(separator))
            } else {
                unknown_join(separator, value, influences.clone(), state)
            }
        }
    };
    memo.insert(key, result.clone());
    Some(result)
}

fn transfer_length(input: TransferInput<'_>, state: &mut State) -> Result<Value, AbortReason> {
    use super::kinds::GoType;

    let TransferInput {
        function: _,
        arguments: _,
        influences: _,
        first,
        last: _,
    } = input;

    state.record_requirement(
        &first,
        &Predicate::True,
        super::query::RequirementKind::Length,
    );
    if let ValueNode::Leaf(Leaf { datum, origin: _ }) = first.node.as_ref()
        && !can_have_length(datum)
    {
        return Err(AbortReason::Type);
    }
    let operand = state.heap.freeze(&first);
    let count = if operand.go_type() == GoType::Map {
        state.map_length(&first)
    } else {
        let length = match first.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Sequence(sequence),
                origin: _,
            }) => Some(sequence.length),
            ValueNode::Leaf(Leaf {
                datum: Datum::Strings(slice),
                origin: _,
            }) => Some(slice.length),
            _ => match first.constant() {
                Some(GuardValue::String(text)) => Some(text.len()),
                _ => None,
            },
        };
        length
            .and_then(|length| i64::try_from(length).ok())
            .map(|length| Value::literal(GuardValue::Int(length)))
    };
    let nonempty = state.test(count.as_ref().unwrap_or(&first));
    let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
    let length = count
        .filter(|count| exact_length(count, &mut remaining))
        .unwrap_or_else(|| Value::scalar(super::ScalarType::Int, None));
    Ok(length.derived(operand, ValueOperation::Length { nonempty }))
}

fn exact_length(value: &Value, remaining: &mut usize) -> bool {
    if *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            decision.coverage == super::Coverage::Exact
                && decision.certified_guards().is_some()
                && exact_length(yes, remaining)
                && exact_length(no, remaining)
        }
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => {
            matches!(value.constant(), Some(GuardValue::Int(_)))
        }
    }
}

fn can_have_length(datum: &Datum) -> bool {
    use super::kinds::GoType;
    use super::{ScalarType, TypeCoverage, UnknownValue};

    match datum {
        Datum::Scalar {
            go_type,
            content: _,
        }
        | Datum::Unknown(UnknownValue {
            types: TypeCoverage::Scalar(go_type),
            aliases: _,
        }) => *go_type == ScalarType::String,
        Datum::Map { view, target: _ }
        | Datum::Unknown(UnknownValue {
            types: TypeCoverage::Map(view),
            aliases: _,
        }) => matches!(super::hosts::go_type(*view), GoType::Map | GoType::Slice),
        Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Text(_)
        | Datum::Slot {
            backing: _,
            index: _,
        }
        | Datum::Unknown(UnknownValue {
            types: TypeCoverage::Sequence | TypeCoverage::Unresolved | TypeCoverage::InputNonMap,
            aliases: _,
        }) => true,
    }
}

fn transfer_serialize(
    input: TransferInput<'_>,
    state: &mut State,
) -> Result<Value, TransferDemand> {
    let TransferInput {
        function,
        arguments: _,
        influences,
        first,
        last: _,
    } = input;

    if matches!(function, "toYaml" | "toYamlPretty") {
        // A serializer has one operand. Keep its choices in the value graph so every
        // reader sees the same frozen operand on a given arm without forking execution.
        let first = with_undecided_maps_joined(&first, state, &mut ahash::AHashMap::new());
        return Ok(first.map_choices(|leaf| {
            let value = state.heap.freeze(leaf);
            let inputs = value.inputs();
            Value::frozen_text(
                TextTerm::Yaml {
                    value,
                    pretty: function == "toYamlPretty",
                },
                inputs,
            )
        }));
    }
    let frozen = state.heap.freeze(&first);
    let guard = state.heap.arena.path_guard(&state.active);
    let mut remaining = 4096;
    let mut query = super::output::JsonQuery {
        preserve_nil_collections: false,
        remaining: Some(&mut remaining),
        outcome: &|test| guard.implies_test(test),
        choice: None,
        leaf: None,
    };
    let Some(json) = frozen.json_with(&mut query) else {
        return match query.choice {
            Some(decision) if !decision.is_opaque_choice() => Err(TransferDemand::Choice(decision)),
            Some(_) | None => Ok(Value::frozen_text(
                super::text::TextTerm::Json {
                    value: frozen,
                    pretty: function == "toPrettyJson",
                    escape_html: matches!(function, "toJson" | "mustToJson" | "toPrettyJson"),
                    literal: None,
                },
                influences.clone(),
            )),
        };
    };
    let text = if function == "toPrettyJson" {
        serde_json::to_string_pretty(&json).ok()
    } else {
        serde_json::to_string(&json).ok()
    };
    let text = text.map(|text| {
        let text = text
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        if matches!(function, "toJson" | "mustToJson" | "toPrettyJson") {
            text.replace('<', "\\u003c")
                .replace('>', "\\u003e")
                .replace('&', "\\u0026")
        } else {
            text
        }
    });
    Ok(Value::frozen_text(
        super::text::TextTerm::Json {
            value: frozen,
            pretty: function == "toPrettyJson",
            escape_html: matches!(function, "toJson" | "mustToJson" | "toPrettyJson"),
            literal: text.map(GuardValue::String),
        },
        influences.clone(),
    ))
}

fn transfer_contains(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function: _,
        arguments: _,
        influences,
        first,
        last,
    } = input;
    let Some(GuardValue::String(needle)) = first.constant() else {
        return Value::influenced(influences, lost!(flat StringMatch));
    };
    if needle.is_empty() {
        return Value::literal(GuardValue::Bool(true));
    }
    super::text_actions::contains_with(&last, needle, state, false)
        .or_else(|| {
            string_language_truth(
                state,
                &last,
                helm_schema_core::escape_regex_literal(needle),
                influences.clone(),
            )
        })
        .unwrap_or_else(|| super::text_actions::contains(&last, needle, state))
}

/// `regexMatch`, `hasPrefix` and `hasSuffix`: membership of the string subject (the last operand)
/// in the language the literal first operand names, lifted to the subject's inputs through its
/// executed text transforms. Every other subject kind aborts the call before it decides.
fn transfer_string_match(input: TransferInput<'_>, state: &mut State) -> Value {
    let (Some(GuardValue::String(operand)), [_, subject]) =
        (input.first.constant(), input.arguments)
    else {
        return transfer_fallback(input, state);
    };
    let pattern = match input.function {
        "hasPrefix" => format!("^{}", helm_schema_core::escape_regex_literal(operand)),
        "hasSuffix" => format!("{}$", helm_schema_core::escape_regex_literal(operand)),
        _ => {
            let Some(pattern) = helm_schema_core::re2_to_ecma_pattern(operand) else {
                return transfer_fallback(input, state);
            };
            pattern
        }
    };
    string_language_truth(state, subject, pattern, input.influences.clone())
        .unwrap_or_else(|| transfer_fallback(input, state))
}

/// The truth of a string subject's membership in a regex language, when its lift decides any
/// input.
pub(super) fn string_language_truth(
    state: &State,
    subject: &Value,
    pattern: String,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
) -> Option<Value> {
    regex::Regex::new(&pattern).ok()?;
    let super::relationship::LexicalPreimage {
        matched,
        unmatched,
        exact,
    } = lexical_preimage(
        state,
        subject,
        &helm_schema_core::ValuePattern::String { pattern },
    )?;
    if !exact && matched == super::Predicate::False && unmatched == super::Predicate::False {
        return None;
    }
    Some(super::ordering::certified_truth(
        state, matched, unmatched, exact, influences,
    ))
}

fn transfer_deserialize(input: TransferInput<'_>, state: &mut State) -> Value {
    let TransferInput {
        function,
        arguments: _,
        influences,
        first,
        last: _,
    } = input;

    let decoder = match function {
        "fromYaml" => Decoder::YamlMap,
        "fromYamlArray" => Decoder::YamlSequence,
        "fromJson" => Decoder::JsonMap,
        "fromJsonArray" => Decoder::JsonSequence,
        _ => Decoder::JsonValue,
    };
    let frozen = state.heap.freeze(&first);
    deserialize_value(decoder, function, &frozen, &influences, state, 0)
}

/// Decodes a frozen text arm against the heap it captured.
pub(super) fn deserialize_value(
    decoder: Decoder,
    function: &str,
    frozen: &super::FrozenValue,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    depth: usize,
) -> Value {
    deserialize_value_inner(
        decoder, function, frozen, None, influences, state, depth, false,
    )
}

pub(super) fn deserialize_fallback(
    decoder: Decoder,
    function: &str,
    frozen: &super::FrozenValue,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
) -> Value {
    unknown_decoded_from(decoder, function, frozen, influences.clone(), state)
        .derived(frozen.clone(), ValueOperation::Decode(decoder))
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads fallback_source and indentation through recursive text decoding without a wrapper struct"
)]
fn deserialize_value_inner(
    decoder: Decoder,
    function: &str,
    frozen: &super::FrozenValue,
    fallback_source: Option<&super::FrozenValue>,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    depth: usize,
    indented: bool,
) -> Value {
    let source = fallback_source.unwrap_or(frozen);
    if depth > 16 {
        return deserialize_fallback(decoder, function, source, influences, state);
    }
    if !indented && let Some(constant) = frozen.value.constant() {
        let GuardValue::String(text) = constant else {
            return unknown_decoded(function, influences.clone(), state);
        };
        return decode_literal(decoder, text, state)
            .unwrap_or_else(|| deserialize_fallback(decoder, function, source, influences, state));
    }
    match frozen.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let decode = |value: &Value, state: &mut State| {
                let arm = super::FrozenValue::at(Rc::clone(&frozen.heap), value.clone());
                deserialize_value_inner(
                    decoder,
                    function,
                    &arm,
                    fallback_source,
                    influences,
                    state,
                    depth + 1,
                    indented,
                )
            };
            match state
                .heap
                .arena
                .path_guard(&state.active)
                .implies_test(decision)
            {
                Some(true) => decode(yes, state),
                Some(false) => decode(no, state),
                None => Value::select(Rc::clone(decision), decode(yes, state), decode(no, state)),
            }
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(_),
            origin: _,
        }) => deserialize_value_text(
            decoder,
            function,
            frozen,
            fallback_source,
            influences,
            state,
            depth,
            indented,
        ),
        ValueNode::Leaf(_) => deserialize_fallback(decoder, function, source, influences, state),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads fallback_source and indentation through recursive text decoding without a wrapper struct"
)]
fn deserialize_value_text(
    decoder: Decoder,
    function: &str,
    frozen: &super::FrozenValue,
    fallback_source: Option<&super::FrozenValue>,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    depth: usize,
    indented: bool,
) -> Value {
    let source = fallback_source.unwrap_or(frozen);
    let ValueNode::Leaf(Leaf {
        datum: Datum::Text(text),
        origin: _,
    }) = frozen.value.node.as_ref()
    else {
        return deserialize_fallback(decoder, function, source, influences, state);
    };
    let operand = match text.term() {
        TextTerm::Yaml {
            value,
            pretty: false,
        } if matches!(decoder, Decoder::YamlMap | Decoder::YamlSequence) => value,
        TextTerm::Json {
            value,
            pretty: _,
            escape_html: _,
            literal: None,
        } => value,
        TextTerm::Capture {
            graph,
            strip_marker: false,
        } if !indented => {
            return deserialize_buffer(
                decoder,
                function,
                graph,
                frozen,
                fallback_source,
                influences,
                state,
                depth,
            );
        }
        TextTerm::Tpl { source: _, result } => {
            return deserialize_value_inner(
                decoder,
                function,
                result,
                Some(source),
                influences,
                state,
                depth + 1,
                indented,
            );
        }
        TextTerm::Indent {
            value,
            width,
            newline: _,
        } => {
            let child_indented = indented
                || (*width > 0 && matches!(decoder, Decoder::YamlMap | Decoder::YamlSequence));
            return deserialize_value_inner(
                decoder,
                function,
                value,
                fallback_source,
                influences,
                state,
                depth + 1,
                child_indented,
            );
        }
        TextTerm::Resolved {
            term: _,
            literal: _,
        }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        }
        | TextTerm::Capture {
            graph: _,
            strip_marker: _,
        }
        | TextTerm::Quote { value: _ }
        | TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        } => return deserialize_fallback(decoder, function, source, influences, state),
    };
    deserialize_encoded_snapshot(
        decoder, function, operand, frozen, influences, state, indented,
    )
    .unwrap_or_else(|| deserialize_fallback(decoder, function, source, influences, state))
}

/// Decodes a serialized YAML value node (such as `toYaml $x | indent N` under a mapping key)
/// into any structured `Value` (map, sequence, scalar, or `nil`).
pub(super) fn deserialize_yaml_node(
    frozen: &super::FrozenValue,
    state: &mut State,
    depth: usize,
) -> Option<Value> {
    deserialize_yaml_node_inner(frozen, state, depth, false)
}

fn deserialize_yaml_node_inner(
    frozen: &super::FrozenValue,
    state: &mut State,
    depth: usize,
    indented: bool,
) -> Option<Value> {
    if depth > 16 {
        return None;
    }
    if !indented && let Some(GuardValue::String(text)) = frozen.value.constant() {
        let HelmYamlDocument::Decoded {
            value: parsed,
            unknown,
        } = helm_yaml_document(text)
        else {
            return None;
        };
        if !unknown.is_empty() {
            return None;
        }
        return Some(decode(&parsed, state));
    }
    let term = match frozen.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let decode_arm = |value: &Value, state: &mut State| {
                let arm = super::FrozenValue::at(Rc::clone(&frozen.heap), value.clone());
                deserialize_yaml_node_inner(&arm, state, depth + 1, indented)
            };
            return match state
                .heap
                .arena
                .path_guard(&state.active)
                .implies_test(decision)
            {
                Some(true) => decode_arm(yes, state),
                Some(false) => decode_arm(no, state),
                None => Some(Value::select(
                    Rc::clone(decision),
                    decode_arm(yes, state)?,
                    decode_arm(no, state)?,
                )),
            };
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => text.term(),
        ValueNode::Leaf(_) => return None,
    };
    match term {
        TextTerm::Yaml {
            value: operand,
            pretty: false,
        }
        | TextTerm::Json {
            value: operand,
            pretty: _,
            escape_html: _,
            literal: None,
        } => deserialize_yaml_node_snapshot(operand, frozen, state, indented),
        TextTerm::Indent {
            value,
            width,
            newline: _,
        } => deserialize_yaml_node_inner(value, state, depth + 1, indented || *width > 0),
        TextTerm::Tpl { source: _, result } => {
            deserialize_yaml_node_inner(result, state, depth + 1, indented)
        }
        TextTerm::Capture {
            graph,
            strip_marker: false,
        } if !indented => deserialize_yaml_node_capture(graph, frozen, state, depth),
        TextTerm::Resolved {
            term: _,
            literal: _,
        }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        }
        | TextTerm::Capture {
            graph: _,
            strip_marker: _,
        }
        | TextTerm::Quote { value: _ }
        | TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        } => None,
    }
}

fn deserialize_yaml_node_snapshot(
    operand: &super::FrozenValue,
    frozen: &super::FrozenValue,
    state: &mut State,
    indented: bool,
) -> Option<Value> {
    let mut projection = DecodeSnapshot {
        heap: &operand.heap,
        decoder: Decoder::YamlMap,
        indented,
        yaml_inputs: BTreeSet::new(),
        unchanged_guards: Vec::new(),
        budget: super::work::WorkBudget::new(4096),
        guard: state.heap.arena.path_guard(&state.active),
        open: None,
    };
    let projected = projection.value(&operand.value, state, 0)?;
    let stable = projection.yaml_stability();
    if stable == Predicate::True {
        return Some(projected);
    }
    let decision =
        state
            .heap
            .arena
            .decision(stable.clone(), stable.negated(), super::Coverage::Exact);
    let unknown = super::heap::unknown_member(&[], frozen.inputs(), lost!(flat Decode));
    Some(Value::select(decision, projected, unknown))
}

fn deserialize_yaml_node_capture(
    graph: &super::TextBuffer,
    frozen: &super::FrozenValue,
    state: &mut State,
    depth: usize,
) -> Option<Value> {
    let mut significant = None;
    for part in &graph.parts {
        match part.content() {
            TextPart::Bytes(bytes) if bytes.bytes().all(|byte| matches!(byte, b'\n' | b'\r')) => {}
            other => {
                if significant.is_some() {
                    return None;
                }
                significant = Some(other);
            }
        }
    }
    match significant {
        None => Some(Value::nil()),
        Some(TextPart::Bytes(bytes)) => {
            let HelmYamlDocument::Decoded {
                value: parsed,
                unknown,
            } = helm_yaml_document(bytes)
            else {
                return None;
            };
            if !unknown.is_empty() {
                return None;
            }
            Some(decode(&parsed, state))
        }
        Some(TextPart::Frozen(inner)) => {
            deserialize_yaml_node_inner(inner, state, depth + 1, false)
        }
        Some(TextPart::Select { decision, yes, no }) => {
            let decode_arm = |graph: &super::TextBuffer, state: &mut State| {
                let arm = super::FrozenValue::at(
                    Rc::clone(&frozen.heap),
                    super::text::capture(graph, false),
                );
                deserialize_yaml_node_inner(&arm, state, depth + 1, false)
            };
            match state
                .heap
                .arena
                .path_guard(&state.active)
                .implies_test(decision)
            {
                Some(true) => decode_arm(yes, state),
                Some(false) => decode_arm(no, state),
                None => Some(Value::select(
                    Rc::clone(decision),
                    decode_arm(yes, state)?,
                    decode_arm(no, state)?,
                )),
            }
        }
        Some(TextPart::Unknown(_) | TextPart::Repeat(_)) => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads fallback_source through capture decoding without a wrapper struct"
)]
fn deserialize_buffer(
    decoder: Decoder,
    function: &str,
    graph: &Rc<super::TextBuffer>,
    frozen: &super::FrozenValue,
    fallback_source: Option<&super::FrozenValue>,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    depth: usize,
) -> Value {
    let source = fallback_source.unwrap_or(frozen);
    let fallback =
        |state: &mut State| deserialize_fallback(decoder, function, source, influences, state);
    let mut significant = None;
    for part in &graph.parts {
        match part.content() {
            TextPart::Bytes(bytes) if bytes.bytes().all(|byte| matches!(byte, b'\n' | b'\r')) => {}
            other => {
                if significant.is_some() {
                    return super::decode_yaml::decode_yaml_capture(
                        decoder, function, graph, source, influences, state, depth,
                    );
                }
                significant = Some(other);
            }
        }
    }
    match significant {
        None => decode_literal(decoder, "", state).unwrap_or_else(|| fallback(state)),
        Some(TextPart::Bytes(bytes)) => {
            decode_literal(decoder, bytes, state).unwrap_or_else(|| fallback(state))
        }
        Some(TextPart::Frozen(inner)) => deserialize_value_inner(
            decoder,
            function,
            inner,
            fallback_source,
            influences,
            state,
            depth + 1,
            false,
        ),
        Some(TextPart::Select { decision, yes, no }) => {
            let decode = |graph: &super::TextBuffer, state: &mut State| {
                let arm = super::FrozenValue::at(
                    Rc::clone(&frozen.heap),
                    super::text::capture(graph, false),
                );
                deserialize_value_inner(
                    decoder,
                    function,
                    &arm,
                    fallback_source,
                    influences,
                    state,
                    depth + 1,
                    false,
                )
            };
            match state
                .heap
                .arena
                .path_guard(&state.active)
                .implies_test(decision)
            {
                Some(true) => decode(yes, state),
                Some(false) => decode(no, state),
                None => Value::select(Rc::clone(decision), decode(yes, state), decode(no, state)),
            }
        }
        Some(TextPart::Unknown(_) | TextPart::Repeat(_)) => fallback(state),
    }
}

fn deserialize_encoded_snapshot(
    decoder: Decoder,
    function: &str,
    operand: &super::FrozenValue,
    frozen_outer: &super::FrozenValue,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    indented: bool,
) -> Option<Value> {
    let result = decoded_encoded_snapshot(
        decoder,
        function,
        operand,
        frozen_outer,
        influences,
        state,
        indented,
    )?;
    // Decoding what an encoder printed returns the strings of its operand.
    let stated = map_leaves(&operand.value).iter().any(|map| {
        operand
            .heap
            .borrowed_object(map)
            .is_some_and(|object| object.strings.is_some())
    });
    let strings = stated
        .then(|| {
            super::text_actions::string_contents(
                operand,
                &state.heap.arena.input_objects.borrow(),
                &state.heap.arena.predicate_memo,
                state.read_only_defaults(),
            )
        })
        .flatten();
    if let Some(strings) = strings {
        for map in map_leaves(&result) {
            // The decoded maps are new, whatever was written since the text was printed.
            let strings = super::string_contents::StringContents {
                unbounded_writes: state.heap.version.unbounded_writes,
                read_at: state.heap.version.id,
                ..strings.clone()
            };
            state.heap.state_strings(&map, strings);
        }
    }
    Some(result)
}

/// The maps a value may be, over its choices.
pub(super) fn map_leaves(value: &Value) -> Vec<super::ObjectId> {
    let mut maps = Vec::new();
    let mut seen = ahash::AHashSet::new();
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        if !seen.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes, no]),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: Some(target),
                    },
                origin: _,
            }) => maps.push(target.clone()),
            ValueNode::Leaf(_) => {}
        }
    }
    maps
}

fn decoded_encoded_snapshot(
    decoder: Decoder,
    function: &str,
    operand: &super::FrozenValue,
    frozen_outer: &super::FrozenValue,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    indented: bool,
) -> Option<Value> {
    let mut projection = DecodeSnapshot {
        heap: &operand.heap,
        decoder,
        indented,
        yaml_inputs: BTreeSet::new(),
        unchanged_guards: Vec::new(),
        budget: super::work::WorkBudget::new(4096),
        guard: state.heap.arena.path_guard(&state.active),
        open: None,
    };
    // A source without known keys costs only the branch outcome it was merged under.
    let mut open = Vec::new();
    let mut projected = loop {
        if let Some(projected) = projection.result(&operand.value, frozen_outer, state) {
            break projected;
        }
        let edge = projection.open.take()?;
        let other = super::DecisionEdge {
            test: Rc::clone(&edge.test),
            taken: !edge.taken,
        };
        projection.guard = state.heap.arena.conjoin_edge(&projection.guard, &other);
        if projection.guard.implies_test(&other.test) != Some(other.taken) {
            return None;
        }
        open.push(edge);
    };
    let stable = projection.yaml_stability();
    if open.is_empty() && stable == Predicate::True {
        return Some(projected);
    }
    let unknown = unknown_decoded_from(decoder, function, frozen_outer, influences.clone(), state);
    for edge in open.into_iter().rev() {
        projected = if edge.taken {
            Value::select(edge.test, unknown.clone(), projected)
        } else {
            Value::select(edge.test, projected, unknown.clone())
        };
    }
    if stable == Predicate::True {
        return Some(projected);
    }
    let decision =
        state
            .heap
            .arena
            .decision(stable.clone(), stable.negated(), super::Coverage::Exact);
    Some(Value::select(decision, projected, unknown))
}

pub(super) fn decode_literal(decoder: Decoder, text: &str, state: &mut State) -> Option<Value> {
    let parsed = match decoder {
        Decoder::YamlMap | Decoder::YamlSequence => match helm_yaml_document(text) {
            HelmYamlDocument::Decoded { value, unknown } if unknown.is_empty() => Some(value),
            HelmYamlDocument::Failed(HelmYamlError::Rejected) if decoder == Decoder::YamlMap => {
                return Some(decoded_error_map(state));
            }
            HelmYamlDocument::Failed(HelmYamlError::Rejected)
                if decoder == Decoder::YamlSequence =>
            {
                return Some(decoded_error_sequence(state));
            }
            HelmYamlDocument::Decoded {
                value: _,
                unknown: _,
            }
            | HelmYamlDocument::Failed(_) => None,
        },
        Decoder::JsonMap | Decoder::JsonSequence | Decoder::JsonValue => {
            serde_json::from_str::<serde_json::Value>(text).ok()
        }
    }?;
    if parsed.is_null() {
        return Some(match decoder {
            Decoder::YamlMap | Decoder::JsonMap => decoded_null_map(decoder, state),
            Decoder::YamlSequence => Value::sequence(Vec::new()),
            Decoder::JsonSequence => Value::nil_sequence(),
            Decoder::JsonValue => Value::nil(),
        });
    }
    match decoder {
        Decoder::YamlMap | Decoder::JsonMap if !parsed.is_object() => {
            Some(decoded_error_map(state))
        }
        Decoder::YamlSequence | Decoder::JsonSequence if !parsed.is_array() => {
            Some(decoded_error_sequence(state))
        }
        Decoder::YamlMap
        | Decoder::JsonMap
        | Decoder::YamlSequence
        | Decoder::JsonSequence
        | Decoder::JsonValue => Some(decode(&parsed, state)),
    }
}

pub(super) fn decoded_null_map(decoder: Decoder, state: &mut State) -> Value {
    if decoder == Decoder::YamlMap {
        state.heap.map(Remainder::Closed)
    } else {
        Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: None,
        })
    }
}

pub(super) fn decoded_error_map(state: &mut State) -> Value {
    decoded_map_with_error(state, Value::scalar(super::ScalarType::String, None))
}

/// Real Helm 4.2.3 `fromYamlArray` and `fromJsonArray` return a 1-element slice containing the
/// unmarshal error string when the input is non-null and not a JSON/YAML sequence.
pub(super) fn decoded_error_sequence(state: &mut State) -> Value {
    let mut seq = Value::sequence(vec![Value::scalar(super::ScalarType::String, None)]);
    if let ValueNode::Leaf(Leaf {
        datum: Datum::Sequence(sequence),
        origin: _,
    }) = Rc::make_mut(&mut seq.node)
    {
        sequence.capacity = None;
    }
    let _ = state;
    seq
}

fn decoded_map_with_error(state: &mut State, error: Value) -> Value {
    fresh_map(
        MapFields {
            fields: BTreeMap::from([("Error".to_owned(), Field::Present(error))]),
            remainder: Remainder::Closed,
        },
        BTreeSet::new(),
        state,
    )
}

struct DecodeSnapshot<'a> {
    heap: &'a Rc<super::HeapVersion>,
    decoder: Decoder,
    indented: bool,
    yaml_inputs: BTreeSet<ValuesPath>,
    unchanged_guards: Vec<Predicate>,
    budget: super::work::WorkBudget,
    /// What holds where the projection is read.
    guard: super::guard::RuntimeGuard,
    /// The branch outcome behind which a merged source lists no keys.
    open: Option<super::DecisionEdge>,
}

impl DecodeSnapshot<'_> {
    fn result(
        &mut self,
        operand: &Value,
        text: &super::FrozenValue,
        state: &mut State,
    ) -> Option<Value> {
        if let Some(path) = self.pristine_input(operand, state) {
            return match self.decoder {
                Decoder::YamlMap | Decoder::JsonMap => {
                    let decoded = state
                        .decoded_input_map(&path)
                        .derived(text.clone(), ValueOperation::Decode(self.decoder));
                    if known_input_map(operand, &path) {
                        return Some(decoded);
                    }
                    let object = state.input_decision(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "object".to_owned(),
                    });
                    let nil = super::kinds::input_nil_predicate(&path);
                    let nil = state.heap.arena.decision(
                        nil.clone(),
                        nil.negated(),
                        super::Coverage::Exact,
                    );
                    let missing = decoded_null_map(self.decoder, state)
                        .with_influences(BTreeSet::from([path.clone()]), lost!(flat Decode));
                    // The input kind fills one word of Go's type error. The input text
                    // itself never enters the diagnostic, including when it contains a template.
                    let mut diagnostic = super::TextBuffer::default();
                    if self.decoder == Decoder::YamlMap {
                        diagnostic.bytes("error unmarshaling JSON: while decoding JSON: ");
                    }
                    diagnostic.bytes("json: cannot unmarshal ");
                    let kind = Value::scalar(
                        super::ScalarType::String,
                        Some(super::scalar_value::ScalarContent::StringDomain {
                            pattern: std::borrow::Cow::Borrowed("array|bool|number|string"),
                            min_bytes: 4,
                            max_bytes: 6,
                        }),
                    );
                    diagnostic.emit(state.heap.freeze(&kind));
                    diagnostic.bytes(" into Go value of type map[string]interface {}");
                    let error =
                        decoded_map_with_error(state, super::text::capture(&diagnostic, false))
                            .with_influences(BTreeSet::from([path]), lost!(flat Decode));
                    Some(Value::select(
                        object,
                        decoded,
                        Value::select(nil, missing, error),
                    ))
                }
                Decoder::YamlSequence | Decoder::JsonSequence => {
                    let array = state.input_decision(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "array".to_owned(),
                    });
                    let nil = super::kinds::input_nil_predicate(&path);
                    let nil = state.heap.arena.decision(
                        nil.clone(),
                        nil.negated(),
                        super::Coverage::Exact,
                    );
                    let seq = Value {
                        node: Rc::new(ValueNode::Leaf(Leaf {
                            datum: Datum::Unknown(super::UnknownValue {
                                types: super::TypeCoverage::Sequence,
                                aliases: super::Reach::empty(),
                            }),
                            origin: super::Origin {
                                identity: Some(path.clone()),
                                ..super::Origin::default()
                            },
                        })),
                    }
                    .derived(text.clone(), ValueOperation::Decode(self.decoder));
                    let missing = if self.decoder == Decoder::YamlSequence {
                        Value::sequence(Vec::new())
                    } else {
                        Value::nil_sequence()
                    }
                    .with_influences(BTreeSet::from([path.clone()]), lost!(flat Decode));
                    let error = decoded_error_sequence(state)
                        .with_influences(BTreeSet::from([path]), lost!(flat Decode));
                    Some(Value::select(
                        array,
                        seq,
                        Value::select(nil, missing, error),
                    ))
                }
                Decoder::JsonValue => {
                    let map = state.decoded_input_map(&path);
                    let decoded = if known_input_map(operand, &path) {
                        map
                    } else {
                        state.decoded_input_member(&path, map)
                    };
                    Some(decoded.derived(text.clone(), ValueOperation::Decode(self.decoder)))
                }
            };
        }
        // An unsupported sibling can cause encoding to fail before any key reaches the decoder.
        let value = self.value(operand, state, 0)?;
        self.finish_result(value, text, state, 0)
    }

    fn finish_result(
        &mut self,
        value: Value,
        text: &super::FrozenValue,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        if depth >= 8 {
            return None;
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            return Some(Value::select(
                Rc::clone(decision),
                self.finish_result(yes.clone(), text, state, depth + 1)?,
                self.finish_result(no.clone(), text, state, depth + 1)?,
            ));
        }
        match self.decoder {
            Decoder::YamlMap | Decoder::JsonMap => match value.node.as_ref() {
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Map {
                            view: _,
                            target: Some(_),
                        },
                    origin: _,
                }) => Some(value.derived(text.clone(), ValueOperation::Decode(self.decoder))),
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Scalar {
                            go_type: super::ScalarType::Nil,
                            content: _,
                        },
                    origin: _,
                }) => Some(decoded_null_map(self.decoder, state)),
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Scalar {
                            go_type: _,
                            content: _,
                        }
                        | Datum::Sequence(_)
                        | Datum::Text(_),
                    origin: _,
                }) => Some(decoded_error_map(state)),
                _ => None,
            },
            Decoder::YamlSequence | Decoder::JsonSequence => match value.node.as_ref() {
                ValueNode::Leaf(Leaf {
                    datum: Datum::Sequence(_),
                    origin: _,
                }) => Some(value.derived(text.clone(), ValueOperation::Decode(self.decoder))),
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Scalar {
                            go_type: super::ScalarType::Nil,
                            content: _,
                        },
                    origin: _,
                }) => Some(if self.decoder == Decoder::YamlSequence {
                    Value::sequence(Vec::new())
                } else {
                    Value::nil_sequence()
                }),
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Scalar {
                            go_type: _,
                            content: _,
                        }
                        | Datum::Map { view: _, target: _ }
                        | Datum::Text(_),
                    origin: _,
                }) => Some(decoded_error_sequence(state)),
                _ => None,
            },
            Decoder::JsonValue => match value.node.as_ref() {
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Map { view: _, target: _ }
                        | Datum::Sequence(_)
                        | Datum::Scalar {
                            go_type: _,
                            content: _,
                        }
                        | Datum::Text(_),
                    origin: _,
                }) => Some(value.derived(text.clone(), ValueOperation::Decode(self.decoder))),
                _ => None,
            },
        }
    }

    fn yaml_stability(&self) -> Predicate {
        // YAML can interpret an input key as a merge. The existing flow-stability proof excludes
        // merge keys at every depth. Outside its domain the result stays unknown.
        let mut parts: Vec<Predicate> = self
            .yaml_inputs
            .iter()
            .map(|path| {
                let stable = Predicate::from(Guard::MatchesValue {
                    path: path.clone(),
                    pattern: ValuePattern::YamlFlowStable.into(),
                });
                if path.segments().next().is_none() {
                    stable
                } else {
                    Predicate::Or(vec![
                        Predicate::from(Guard::Absent { path: path.clone() }),
                        stable,
                    ])
                }
            })
            .collect();
        parts.extend(self.unchanged_guards.iter().cloned());
        Predicate::all(parts).normalize_boolean()
    }

    fn pristine_input(&mut self, value: &Value, state: &State) -> Option<ValuesPath> {
        if let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: MapType::Interface | MapType::Values,
                    target: Some(id),
                },
            origin: _,
        }) = value.node.as_ref()
            && self.heap.input_paths.get(id).is_none()
            && let Some(object) = self.heap.borrowed_object(id)
            && let ObjectData::Map {
                fields,
                remainder: Remainder::Layered(layers),
            } = &object.data
            && fields.is_empty()
            && !layers.has_merges()
            && let Some(path) = layers.decoded_input()
            && self
                .heap
                .decoded_copy_unchanged(id, || self.budget.charge(1))
        {
            if matches!(self.decoder, Decoder::YamlMap | Decoder::YamlSequence) {
                self.yaml_inputs.insert(path.clone());
            }
            return Some(path.clone());
        }
        let path = match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: MapType::Interface | MapType::Values,
                        target: Some(id),
                    },
                origin: _,
            }) => self.heap.input_paths.get(id).cloned(),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(super::UnknownValue {
                        types:
                            super::TypeCoverage::Unresolved
                            | super::TypeCoverage::Map(MapType::Interface | MapType::Values),
                        aliases: _,
                    }),
                origin: _,
            }) => value.identity().cloned(),
            _ => None,
        }?;
        let inputs = state.heap.arena.input_objects.borrow();
        let guard = super::relationship::RelationshipQuery::new(
            &inputs,
            &state.heap.arena.predicate_memo,
            1024,
        )
        .original_unchanged_guard(&path, self.heap)?;
        if guard != Predicate::True {
            guard.node_work(1024)?;
            if !self.unchanged_guards.contains(&guard) {
                self.unchanged_guards.push(guard);
            }
        }
        if matches!(self.decoder, Decoder::YamlMap | Decoder::YamlSequence) {
            self.yaml_inputs.insert(path.clone());
        }
        Some(path)
    }

    fn value(&mut self, value: &Value, state: &mut State, depth: usize) -> Option<Value> {
        if depth >= 32 {
            self.budget.exhaust();
            return None;
        }
        if !self.budget.charge(1) {
            return None;
        }
        if let Some(path) = self.pristine_input(value, state) {
            let map = state.decoded_input_map(&path);
            return Some(if known_input_map(value, &path) {
                map
            } else {
                state.decoded_input_member(&path, map)
            });
        }
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => match self.guard.implies_test(decision) {
                Some(taken) => self.value(if taken { yes } else { no }, state, depth + 1),
                None => Some(Value::select(
                    Rc::clone(decision),
                    self.value(yes, state, depth + 1)?,
                    self.value(no, state, depth + 1)?,
                )),
            },
            ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
                Datum::Map { view, target } => match view {
                    MapType::Interface | MapType::Values => match target {
                        Some(id) => self.map(id, state, depth + 1),
                        None => Some(Value::nil()),
                    },
                    MapType::Files
                    | MapType::ApiVersions
                    | MapType::Capabilities
                    | MapType::KubeVersion
                    | MapType::Semver
                    | MapType::String => None,
                },
                Datum::Sequence(sequence) => match &sequence.storage {
                    None => Some(Value::nil()),
                    Some(storage) if storage.is_nil() => Some(Value::nil()),
                    Some(storage) if storage.is_bytes() => None,
                    Some(_) => self.sequence(sequence, state, depth + 1),
                },
                Datum::Scalar {
                    go_type,
                    content: _,
                } => self.scalar(*go_type, value),
                Datum::Text(text) => {
                    if let Some(exact) = text.exact_text() {
                        if self.indented && exact.ends_with('\n') {
                            return None;
                        }
                        if exact.is_ascii() && !exact.contains('\r') {
                            return Some(value.clone());
                        }
                    }
                    if matches!(
                        self.decoder,
                        Decoder::JsonMap | Decoder::JsonSequence | Decoder::JsonValue
                    ) && is_known_valid_utf8(value, &mut 64)
                    {
                        return Some(value.clone());
                    }
                    if self.indented {
                        self.yaml_inputs.extend(value.inputs());
                    }
                    Some(
                        Value::scalar(super::ScalarType::String, None)
                            .with_influences(value.inputs(), lost!(flat Decode))
                            .derived(
                                super::FrozenValue::at(Rc::clone(self.heap), value.clone()),
                                ValueOperation::Text(
                                    super::relationship::TextTransform::CodecRoundTrip,
                                ),
                            ),
                    )
                }
                Datum::Unknown(super::UnknownValue { types, aliases })
                    if aliases.is_empty()
                        && matches!(
                            types,
                            super::TypeCoverage::InputNonMap | super::TypeCoverage::Sequence
                        ) =>
                {
                    if matches!(self.decoder, Decoder::YamlMap | Decoder::YamlSequence)
                        && (self.indented || *types == super::TypeCoverage::Sequence)
                    {
                        self.yaml_inputs.extend(value.inputs());
                    }
                    Some(value.clone())
                }
                Datum::Unknown(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                } => None,
            },
        }
    }

    fn scalar(&mut self, go_type: super::ScalarType, value: &Value) -> Option<Value> {
        use super::ScalarType;
        // Both codecs return float64, and YAML can drop the sign of zero.
        let number = || {
            Value::scalar(ScalarType::Float64, None)
                .with_influences(value.inputs(), lost!(flat Decode))
        };
        match go_type {
            ScalarType::Invalid | ScalarType::Nil => Some(Value::nil()),
            ScalarType::Bool => Some(value.clone()),
            ScalarType::String => {
                if self.indented {
                    if let Some(GuardValue::String(text)) = value.constant() {
                        if text.ends_with('\n') {
                            return None;
                        }
                        return Some(value.clone());
                    }
                    self.yaml_inputs.extend(value.inputs());
                }
                Some(value.clone())
            }
            ScalarType::Int | ScalarType::Int64 | ScalarType::Uint8 | ScalarType::Uint64 => {
                Some(number())
            }
            ScalarType::Float64 => {
                if matches!(
                    value
                        .operation_preimage()
                        .map(|derivation| &derivation.operation),
                    Some(ValueOperation::DecodedNumber | ValueOperation::DecodedMember(_))
                ) {
                    Some(value.clone())
                } else {
                    value.constant().and_then(|literal| {
                        let GuardValue::Float(text) = literal else {
                            return None;
                        };
                        text.parse::<f64>().is_ok_and(f64::is_finite).then(number)
                    })
                }
            }
        }
    }

    fn map(&mut self, id: &super::ObjectId, state: &mut State, depth: usize) -> Option<Value> {
        let object = self.heap.borrowed_object(id)?;
        let ObjectData::Map { fields, remainder } = &object.data else {
            return None;
        };
        let mut decoded = BTreeMap::new();
        match remainder {
            Remainder::Closed => {
                for (key, field) in fields.iter() {
                    decoded.insert(key.clone(), self.field(field, state, depth)?);
                }
            }
            Remainder::Layered(_) => {
                let map = super::FrozenValue::at(
                    Rc::clone(self.heap),
                    Value::leaf(Datum::Map {
                        view: MapType::Interface,
                        target: Some(id.clone()),
                    }),
                );
                let mut read = super::layers::KeyRead {
                    guard: &self.guard,
                    budget: &mut self.budget,
                    keys: BTreeSet::new(),
                };
                if let Err(open) = read.map(&map, None) {
                    self.open = open;
                    return None;
                }
                for key in read.keys {
                    let field = state.member_at(&map, &key);
                    decoded.insert(key, self.field(&field, state, depth)?);
                }
            }
            Remainder::Open
            | Remainder::Input
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }
            | Remainder::Unknown { inputs: _ } => return None,
        }
        if matches!(self.decoder, Decoder::YamlMap | Decoder::YamlSequence)
            && decoded.contains_key("<<")
        {
            return None;
        }
        Some(fresh_map(
            MapFields {
                fields: decoded,
                remainder: Remainder::Closed,
            },
            BTreeSet::new(),
            state,
        ))
    }

    fn sequence(
        &mut self,
        sequence: &super::InterfaceSequence,
        state: &mut State,
        depth: usize,
    ) -> Option<Value> {
        let items = sequence
            .items()?
            .iter()
            .map(|item| self.value(item, state, depth))
            .collect::<Option<Vec<_>>>()?;
        let mut decoded = Value::sequence(items);
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = Rc::make_mut(&mut decoded.node)
        {
            sequence.capacity = None;
        }
        Some(decoded)
    }

    fn field(&mut self, field: &Field, state: &mut State, depth: usize) -> Option<Field> {
        if depth >= 32 {
            self.budget.exhaust();
            return None;
        }
        if !self.budget.charge(1) {
            return None;
        }
        match field {
            Field::Present(value) => Some(Field::Present(self.value(value, state, depth + 1)?)),
            Field::Absent => Some(Field::Absent),
            Field::Unknown => None,
            Field::Select { decision, yes, no } => match self.guard.implies_test(decision) {
                Some(taken) => self.field(if taken { yes } else { no }, state, depth + 1),
                None => Some(Field::select(
                    Rc::clone(decision),
                    self.field(yes, state, depth + 1)?,
                    self.field(no, state, depth + 1)?,
                )),
            },
        }
    }
}

fn known_input_map(value: &Value, path: &ValuesPath) -> bool {
    path.segments().next().is_none()
        || matches!(
            value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Map {
                    view: _,
                    target: Some(_)
                } | Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Map(_),
                    aliases: _
                }),
                origin: _,
            })
        )
}

/// Whether every Go string rendered from `value` is guaranteed valid UTF-8, so `toJson | fromJson`
/// preserves it byte-for-byte (unlike YAML 1.1, JSON does not normalize U+0085 NEL and only alters
/// invalid UTF-8 bytes from operations such as `trunc` or `b64dec`).
fn is_known_valid_utf8(value: &Value, budget: &mut usize) -> bool {
    let Some(remaining) = budget.checked_sub(1) else {
        return false;
    };
    *budget = remaining;
    if value.constant().is_some() {
        return true;
    }
    let Leaf { datum, origin } = match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => return is_known_valid_utf8(yes, budget) && is_known_valid_utf8(no, budget),
        ValueNode::Leaf(leaf) => leaf,
    };
    if origin.identity.is_some() && origin.derivation.is_none() {
        return true;
    }
    match datum {
        Datum::Text(text) => match text.term() {
            TextTerm::Resolved {
                term: _,
                literal: _,
            }
            | TextTerm::Encoded {
                value: _,
                alphabet: _,
            }
            | TextTerm::Quote { value: _ }
            | TextTerm::Yaml {
                value: _,
                pretty: _,
            }
            | TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            } => true,
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            }
            | TextTerm::Tpl {
                source: _,
                result: value,
            } => is_known_valid_utf8(&value.value, budget),
            TextTerm::Capture {
                graph,
                strip_marker: _,
            } => buffer_known_valid_utf8(graph, budget),
        },
        Datum::Scalar {
            go_type,
            content: _,
        } => !matches!(go_type, super::ScalarType::String),
        Datum::Map { view: _, target: _ }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Unknown(_)
        | Datum::Slot {
            backing: _,
            index: _,
        } => false,
    }
}

fn buffer_known_valid_utf8(buffer: &super::TextBuffer, budget: &mut usize) -> bool {
    buffer.parts.iter().all(|part| {
        let Some(remaining) = budget.checked_sub(1) else {
            return false;
        };
        *budget = remaining;
        match part.content() {
            TextPart::Bytes(_) => true,
            TextPart::Frozen(value) => is_known_valid_utf8(&value.value, budget),
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => buffer_known_valid_utf8(yes, budget) && buffer_known_valid_utf8(no, budget),
            TextPart::Repeat(repeat) => {
                repeat
                    .bodies
                    .iter()
                    .all(|body| buffer_known_valid_utf8(body, budget))
                    && repeat
                        .breaks
                        .iter()
                        .all(|body| buffer_known_valid_utf8(body, budget))
            }
            TextPart::Unknown(_) => false,
        }
    })
}

fn transfer_quote(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;

    if function == "quote" && arguments.len() > 1 {
        let joined = join_present(arguments, state, |frozen| {
            let argument = &frozen.value;
            transfer_quote(
                TransferInput {
                    function,
                    arguments: std::slice::from_ref(argument),
                    influences: frozen.inputs(),
                    first: argument.clone(),
                    last: argument.clone(),
                },
                state,
            )
        });
        return joined
            .unwrap_or_else(Value::unknown)
            .with_influences(influences, lost!(flat Quote));
    }
    let mut output = Vec::new();
    for value in arguments {
        if value.constant() == Some(&GuardValue::Null) {
            continue;
        }
        let Some(text) = scalar_text(value) else {
            return if function == "quote" && arguments.len() == 1 {
                Value::frozen_text(
                    super::text::TextTerm::Quote {
                        value: state.heap.freeze(value),
                    },
                    influences.clone(),
                )
            } else {
                Value::influenced(influences.clone(), lost!(flat Quote))
            };
        };
        if function == "quote"
            && (!text.is_ascii()
                || text.chars().any(|character| {
                    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
                }))
        {
            return Value::frozen_text(
                super::text::TextTerm::Quote {
                    value: state.heap.freeze(value),
                },
                influences,
            );
        }
        let quoted = if function == "quote" {
            serde_json::to_string(&text).ok()
        } else {
            Some(format!("'{text}'"))
        };
        let Some(quoted) = quoted else {
            return Value::unknown();
        };
        output.push(quoted);
    }
    Value::string(&output.join(" "))
}

fn transfer_cat(input: TransferInput<'_>, state: &State) -> Value {
    use helm_schema_ast::{PrintfPart, PrintfVerb};

    let joined = join_present(input.arguments, state, |frozen| {
        let argument = &frozen.value;
        format_printf_values(
            &[PrintfPart::Substitution(PrintfVerb::Value)],
            std::slice::from_ref(argument),
            state,
            &input.influences,
        )
    });
    joined
        .unwrap_or_else(Value::unknown)
        .with_influences(input.influences, lost!(flat Concat))
}

fn join_present(
    arguments: &[Value],
    state: &State,
    render: impl Fn(&super::FrozenValue) -> Value,
) -> Option<Value> {
    let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
    let mut output = super::TextBuffer::default();
    let mut emitted = Value::literal(GuardValue::Bool(false));
    for argument in arguments {
        let frozen = state.heap.freeze(argument);
        let nil = super::text::quote_nil_condition(&frozen);
        if nil == Some(super::Predicate::True) {
            continue;
        }
        remaining = remaining.checked_sub(1)?;
        let mut next = super::TextBuffer::default();
        let separator = Value::select(state.test(&emitted), Value::string(" "), Value::string(""));
        next.emit(state.heap.freeze(&separator));
        next.emit(state.heap.freeze(&render(&frozen)));
        let next = super::text::capture(&next, false);
        let next = if nil == Some(super::Predicate::False) {
            emitted = Value::literal(GuardValue::Bool(true));
            next
        } else {
            let decision = match nil {
                Some(predicate) => state.heap.arena.decision(
                    predicate.clone(),
                    predicate.negated(),
                    super::Coverage::Exact,
                ),
                None => state.heap.arena.decision(
                    super::Predicate::False,
                    super::Predicate::False,
                    super::Coverage::Partial,
                ),
            };
            emitted = Value::select(
                Rc::clone(&decision),
                emitted,
                Value::literal(GuardValue::Bool(true)),
            );
            Value::select(decision, Value::string(""), next)
        };
        output.emit(state.heap.freeze(&next));
    }
    Some(super::text::capture(&output, false))
}

fn transfer_numeric_cast(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function,
        arguments: _,
        influences,
        first,
        last: _,
    } = input;

    let kind = match function {
        "int" => super::ScalarType::Int,
        "int64" => super::ScalarType::Int64,
        "float64" => super::ScalarType::Float64,
        _ => return Value::influenced(influences.clone(), lost!(flat NumericCast)),
    };
    let content = match first.constant() {
        Some(GuardValue::Null) => Some(GuardValue::Int(0)),
        Some(GuardValue::Bool(value)) => Some(GuardValue::Int(i64::from(*value))),
        Some(GuardValue::Int(value))
            if function != "float64" || value.unsigned_abs() <= 9_007_199_254_740_991 =>
        {
            Some(GuardValue::Int(*value))
        }
        Some(GuardValue::Float(value)) if function != "float64" => {
            truncated_float(value).map(GuardValue::Int)
        }
        Some(GuardValue::Float(value)) => Some(GuardValue::Float(value.clone())),
        Some(GuardValue::Int(_) | GuardValue::String(_)) | None => None,
    };
    let content = content.map(|value| {
        if function == "float64" {
            match value {
                GuardValue::Int(value) => GuardValue::Float(value.to_string()),
                value => value,
            }
        } else {
            value
        }
    });
    Value {
        node: Rc::new(ValueNode::Leaf(Leaf {
            datum: Datum::Scalar {
                go_type: kind,
                content: content.map(super::scalar_value::ScalarContent::Literal),
            },
            origin: super::Origin {
                lost: Some(lost!(flat NumericCast)),
                read: None,
                derivation: None,
                identity: None,
                influences,
            },
        })),
    }
    .derived(
        state.heap.freeze(&first),
        super::relationship::ValueOperation::Numeric(kind),
    )
}

fn transfer_string_transform(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function,
        arguments: _,
        influences,
        first: _,
        last,
    } = input;

    if function == "toString"
        && let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = last.node.as_ref()
        && let Some(bytes) = super::hosts::sequence_bytes(sequence)
    {
        return std::str::from_utf8(bytes).map_or_else(
            |_| Value::influenced(influences.clone(), lost!(flat TextEdit)),
            Value::string,
        );
    }
    if function == "toString"
        && matches!(
            last.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(_),
                origin: _,
            })
        )
    {
        return last;
    }
    if function == "toString" {
        let value = scalar_text(&last).map_or_else(
            || {
                Value::scalar(super::ScalarType::String, None)
                    .with_influences(influences, lost!(flat TextEdit))
            },
            |text| Value::string(&text),
        );
        return value.derived(
            state.heap.freeze(&last),
            super::relationship::ValueOperation::Format(super::relationship::TextFormat::Value),
        );
    }
    if function == "trim" {
        return transfer_trim(&last, influences, state);
    }
    let (transform, case_transform) = if function == "upper" {
        (
            super::relationship::TextTransform::Upper,
            helm_schema_core::AsciiStringTransform::Upper,
        )
    } else {
        (
            super::relationship::TextTransform::Lower,
            helm_schema_core::AsciiStringTransform::Lower,
        )
    };
    if matches!(
        last.node.as_ref(),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        }
    ) && let Some(folded) =
        apply_case_transform_to_select(&last, &transform, case_transform, state)
    {
        return folded.with_influences(influences, lost!(flat TextEdit));
    }
    scalar_text(&last)
        .and_then(|text| transform.apply(&text, 64 * 1024))
        .map_or_else(
            || {
                let domain = transform_leaf_string_domain(&last, case_transform);
                Value::scalar(super::ScalarType::String, domain)
                    .with_influences(influences, lost!(flat TextEdit))
            },
            |text| Value::string(&text),
        )
        .derived(
            state.heap.freeze(&last),
            super::relationship::ValueOperation::Text(transform),
        )
}

fn transfer_trim(last: &Value, influences: BTreeSet<ValuesPath>, state: &State) -> Value {
    let source = state.heap.freeze(last);
    let remaining = std::cell::Cell::new(64);
    trim_value(&source, &remaining).with_influences(influences, lost!(flat TextEdit))
}

fn trim_value(source: &super::FrozenValue, remaining: &std::cell::Cell<usize>) -> Value {
    let freeze = |leaf| super::FrozenValue::at(Rc::clone(&source.heap), leaf);
    source.value.map_choices(|leaf| {
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            ..
        }) = leaf.node.as_ref()
        {
            match text.term() {
                TextTerm::Capture {
                    graph,
                    strip_marker: false,
                } => {
                    if let Some(trimmed) = trim_span(graph, &source.heap, remaining) {
                        return super::text::capture(&trimmed, false);
                    }
                }
                TextTerm::Indent {
                    value,
                    width,
                    newline,
                } if matches!(value.value.node.as_ref(), ValueNode::Select { .. }) => {
                    return value.value.map_choices(|part| {
                        let line = Value::frozen_text(
                            TextTerm::Indent {
                                value: super::FrozenValue::at(Rc::clone(&value.heap), part.clone()),
                                width: *width,
                                newline: *newline,
                            },
                            part.inputs(),
                        );
                        trim_leaf(freeze(line))
                    });
                }
                _ => {}
            }
        }
        trim_leaf(freeze(leaf.clone()))
    })
}

/// A choice at an edge can be empty. Trim its whole arm with its neighbours
/// so a newline between two nonempty parts stays inside the string.
fn trim_span(
    graph: &super::TextBuffer,
    heap: &Rc<super::HeapVersion>,
    remaining: &std::cell::Cell<usize>,
) -> Option<Rc<super::TextBuffer>> {
    remaining.set(remaining.get().checked_sub(1 + graph.parts.len())?);
    let nodes = graph.parts.iter().collect::<Vec<_>>();
    let mut parts = nodes.iter().copied().enumerate().filter(
        |(_, node)| !matches!(node.content(), TextPart::Bytes(text) if text.trim().is_empty()),
    );
    let first = parts.next();
    let last = parts.next_back();
    let edge = match last {
        None => first,
        Some((_, node)) if matches!(node.content(), TextPart::Bytes(_)) => first,
        _ => last,
    };
    if let Some((at, edge)) = edge
        && let TextPart::Select { decision, yes, no } = edge.content()
    {
        let arm = |child: &super::TextBuffer| {
            if nodes.len() + child.parts.len() > remaining.get() {
                return None;
            }
            let joined = super::TextBuffer::immutable_text(
                nodes
                    .get(..at)?
                    .iter()
                    .copied()
                    .chain(child.parts.iter())
                    .chain(nodes.get(at + 1..)?.iter().copied())
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            if let Some(trimmed) = trim_span(&joined, heap, remaining) {
                return Some(trimmed);
            }
            let freeze = |value| super::FrozenValue::at(Rc::clone(heap), value);
            let edited = trim_leaf(freeze(super::text::capture(&joined, false)));
            Some(Rc::new(super::TextBuffer::immutable_text(vec![
                TextPart::Frozen(freeze(edited)).into(),
            ])))
        };
        return Some(Rc::new(super::TextBuffer::immutable_text(vec![
            super::OutputNode {
                occurrences: edge.occurrences.clone(),
                part: TextPart::Select {
                    decision: Rc::clone(decision),
                    yes: arm(yes)?,
                    no: arm(no)?,
                },
            },
        ])));
    }
    let part = match (first.map(|(_, node)| node.content()), last) {
        (None, _) => TextPart::Bytes(String::new()),
        (Some(TextPart::Frozen(value)), None)
            if value.go_type() == super::kinds::GoType::String =>
        {
            TextPart::Frozen(super::FrozenValue::at(
                Rc::clone(&value.heap),
                trim_value(value, remaining),
            ))
        }
        _ => return None,
    };
    let occurrences = graph
        .parts
        .iter()
        .flat_map(|node| node.occurrences.iter().copied())
        .collect();
    Some(Rc::new(super::TextBuffer::immutable_text(vec![
        super::OutputNode { occurrences, part },
    ])))
}

fn trim_leaf(source: super::FrozenValue) -> Value {
    let leaf = &source.value;
    let result = if let Some(text) = scalar_text(leaf) {
        Value::string(text.trim())
    } else {
        let domain =
            transform_leaf_string_domain(leaf, helm_schema_core::AsciiStringTransform::Trim);
        Value::scalar(super::ScalarType::String, domain)
    };
    result.derived(source, ValueOperation::Trim)
}

fn transform_leaf_string_domain(
    leaf: &Value,
    transform: helm_schema_core::AsciiStringTransform<'_>,
) -> Option<super::scalar_value::ScalarContent> {
    let ValueNode::Leaf(Leaf {
        datum:
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content:
                    Some(super::scalar_value::ScalarContent::StringDomain {
                        pattern,
                        min_bytes,
                        max_bytes,
                    }),
            },
        origin: _,
    }) = leaf.node.as_ref()
    else {
        return None;
    };
    let domain =
        helm_schema_core::transform_string_domain(pattern, *min_bytes, *max_bytes, transform)?;
    Some(super::scalar_value::ScalarContent::StringDomain {
        pattern: std::borrow::Cow::Owned(domain.pattern),
        min_bytes: domain.min_bytes,
        max_bytes: domain.max_bytes,
    })
}

fn transfer_print(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function,
        arguments,
        influences,
        first: _,
        last: _,
    } = input;

    let mut graph = super::TextBuffer::default();
    let mut previous_type = super::kinds::GoType::String;
    for (index, value) in arguments.iter().enumerate() {
        let current_type = state.heap.freeze(value).go_type();
        let is_string = current_type == super::kinds::GoType::String;
        let previous_string = previous_type == super::kinds::GoType::String;
        if function == "print"
            && index > 0
            && !previous_string
            && !is_string
            && [previous_type, current_type].contains(&super::kinds::GoType::Unknown)
        {
            // Go `fmt.Sprint` inserts a space only when neither adjacent operand is a string.
            let separator_omitted = state.heap.arena.decision(
                Predicate::False,
                Predicate::False,
                super::Coverage::Partial,
            );
            let mut space = super::TextBuffer::default();
            space.bytes(" ");
            graph.select(separator_omitted, super::TextBuffer::default(), space);
        } else if index > 0 && (function == "println" || !previous_string && !is_string) {
            graph.bytes(" ");
        }
        if let Some(text) = scalar_text(value) {
            graph.bytes(&text);
        } else {
            graph.emit(state.heap.freeze(value));
        }
        previous_type = current_type;
    }
    if function == "println" {
        graph.bytes("\n");
    }
    super::text::capture(&graph, false).with_influences(influences, lost!(flat Printf))
}

/// Pure text operations that keep a selector unsplit instead of lifting every arm.
///
/// Parameter types have already been validated before `transfer_values` runs, so none of these
/// calls can abort on an arm, and their downstream text/lexical/YAML consumers traverse
/// [`ValueNode::Select`] directly.
pub(super) fn preserves_selected_text(invocation: &super::Invocation, state: &State) -> bool {
    use helm_schema_ast::{PrintfPart, PrintfVerb, parse_supported_printf_format};

    let Some(function) = invocation.callee.function_name() else {
        return false;
    };
    let operands = invocation.operands.as_slice();
    match (function, operands) {
        ("printf", [format, arguments @ ..]) => {
            let Some(GuardValue::String(format)) = format.value.constant() else {
                return false;
            };
            let Some(parts) = parse_supported_printf_format(format) else {
                return false;
            };
            let mut arguments = arguments.iter();
            for part in parts {
                match part {
                    PrintfPart::Literal(_) => {}
                    PrintfPart::Substitution(
                        PrintfVerb::String | PrintfVerb::Value | PrintfVerb::Quoted,
                    ) => {
                        if arguments.next().is_none() {
                            return false;
                        }
                    }
                    PrintfPart::Substitution(PrintfVerb::Decimal | PrintfVerb::Type) => {
                        let Some(operand) = arguments.next() else {
                            return false;
                        };
                        if matches!(
                            operand.value.node.as_ref(),
                            ValueNode::Select {
                                decision: _,
                                yes: _,
                                no: _,
                            }
                        ) {
                            return false;
                        }
                    }
                }
            }
            arguments.next().is_none()
        }
        ("indent" | "nindent", [width, _]) => {
            matches!(width.value.constant(), Some(GuardValue::Int(w)) if (0..=4096).contains(w))
        }
        ("trunc", [width, _]) => matches!(width.value.constant(), Some(GuardValue::Int(_))),
        ("trimSuffix" | "trimPrefix" | "trimAll", [arg, _]) => {
            matches!(arg.value.constant(), Some(GuardValue::String(_)))
        }
        ("replace", [from, to, _]) => {
            matches!(from.value.constant(), Some(GuardValue::String(_)))
                && matches!(to.value.constant(), Some(GuardValue::String(_)))
        }
        (
            "base" | "dir" | "upper" | "lower" | "trim" | "toString" | "toYaml" | "toYamlPretty",
            [_],
        ) => true,
        ("print" | "println", args) => {
            // `TextBuffer::emit` resolves `Nil` as `"<no value>"`, whereas Go
            // `fmt.Sprint`/`fmt.Sprintln` formats `nil` as `"<nil>"`. Only preserve `Select`
            // operands whose arms are all non-`Nil` Go scalars with identical formatting.
            let safe_selects = args.iter().all(|arg| {
                !matches!(
                    arg.value.node.as_ref(),
                    ValueNode::Select {
                        decision: _,
                        yes: _,
                        no: _,
                    }
                ) || matches!(
                    state.heap.freeze(&arg.value).go_type(),
                    super::kinds::GoType::String
                        | super::kinds::GoType::Bool
                        | super::kinds::GoType::Int
                        | super::kinds::GoType::Int64
                        | super::kinds::GoType::Uint64
                )
            });
            safe_selects
                && (function == "println"
                    || args.iter().zip(args.iter().skip(1)).all(|(left, right)| {
                        state.heap.freeze(&left.value).go_type() == super::kinds::GoType::String
                            || state.heap.freeze(&right.value).go_type()
                                == super::kinds::GoType::String
                    }))
        }
        ("join", [separator, _]) => {
            matches!(separator.value.constant(), Some(GuardValue::String(_)))
        }
        (_, [_]) => matches!(
            invocation.callee.semantics().behavior,
            crate::function_semantics::OutputBehavior::Encoded(_)
        ),
        _ => false,
    }
}

/// Maps a leaf transform over a `Select` tree without forking paths or duplicating reads.
fn map_selected_leaves(
    value: &Value,
    map: &impl Fn(&Value, &Datum, &super::Origin) -> Option<Value>,
    budget: &mut usize,
) -> Option<Value> {
    *budget = budget.checked_sub(1)?;
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let yes = map_selected_leaves(yes, map, budget)?;
            let no = map_selected_leaves(no, map, budget)?;
            Some(Value::select(Rc::clone(decision), yes, no))
        }
        ValueNode::Leaf(Leaf { datum, origin }) => map(value, datum, origin),
    }
}

/// Applies `upper`/`lower` to a `Select` tree whose leaves are constants or `StringDomain`s.
fn apply_case_transform_to_select(
    value: &Value,
    transform: &super::relationship::TextTransform,
    case_transform: helm_schema_core::AsciiStringTransform<'_>,
    state: &State,
) -> Option<Value> {
    map_selected_leaves(
        value,
        &|leaf, datum, origin| {
            if origin.identity.is_some() {
                return None;
            }
            if let Some(text) = scalar_text(leaf) {
                let edited = transform.apply(&text, 64 * 1024)?;
                return Some(
                    Value::string(&edited)
                        .with_influences(origin.influences.clone(), lost!(flat TextEdit)),
                );
            }
            if matches!(
                datum,
                Datum::Scalar {
                    go_type: _,
                    content: Some(super::scalar_value::ScalarContent::StringDomain {
                        pattern: _,
                        min_bytes: _,
                        max_bytes: _,
                    }),
                }
            ) {
                let domain = transform_leaf_string_domain(leaf, case_transform);
                return Some(
                    Value::scalar(super::ScalarType::String, domain)
                        .with_influences(origin.influences.clone(), lost!(flat TextEdit))
                        .derived(
                            state.heap.freeze(leaf),
                            super::relationship::ValueOperation::Text(transform.clone()),
                        ),
                );
            }
            None
        },
        &mut 64,
    )
}

/// Maps a pure leaf transfer structurally over a small `ValueNode::Select` tree without forking
/// paths, returning `None` if the tree exceeds `budget` nodes.
fn map_select_value(
    value: &Value,
    budget: &mut usize,
    map: &mut impl FnMut(&Value) -> Value,
) -> Option<Value> {
    *budget = budget.checked_sub(1)?;
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let yes = map_select_value(yes, budget, map)?;
            let no = map_select_value(no, budget, map)?;
            Some(Value::select(Rc::clone(decision), yes, no))
        }
        ValueNode::Leaf(_) => Some(map(value)),
    }
}

fn transfer_printf(input: TransferInput<'_>, state: &State) -> Value {
    use helm_schema_ast::{PrintfPart, PrintfVerb, parse_supported_printf_format};

    let TransferInput {
        function: _,
        arguments,
        influences,
        first,
        last: _,
    } = input;

    let Some(GuardValue::String(format)) = first.constant() else {
        // Go `fmt.Sprintf(s)` with no extra arguments is the identity on every `%`-free string
        // (such as `.Release.Name` and `.Release.Namespace` DNS-label domains).
        if arguments.len() == 1 {
            let mut preserved = false;
            let mapped = map_select_value(&first, &mut 16, &mut |leaf| {
                let mut budget = 64;
                if is_percent_free_string(leaf, &mut budget) {
                    preserved = true;
                    leaf.clone()
                } else {
                    Value::influenced(leaf.inputs(), lost!(flat Printf))
                }
            });
            if let Some(mapped) = mapped
                && preserved
            {
                return mapped;
            }
        }
        return Value::influenced(influences, lost!(flat Printf));
    };
    let Some(parts) = parse_supported_printf_format(format) else {
        return Value::influenced(influences, lost!(flat Printf));
    };
    let values = arguments.get(1..).unwrap_or(&[]);
    if let ([PrintfPart::Substitution(PrintfVerb::Type)], [value]) = (parts.as_slice(), values) {
        return type_name(value, state);
    }
    // Distribute only a single flat 2-arm selector where at least one arm is a constant string
    // (such as `default .Chart.Name .Values.nameOverride`): downstream `trunc`/`trimSuffix` can
    // then keep the bounded default arm single-line without expanding nested selectors.
    let mut single_select = None;
    let mut flat_single = true;
    for (index, value) in values.iter().enumerate() {
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            let both_leaves = matches!(yes.node.as_ref(), ValueNode::Leaf(_))
                && matches!(no.node.as_ref(), ValueNode::Leaf(_));
            let has_constant = scalar_text(yes).is_some() || scalar_text(no).is_some();
            if single_select.is_some() || !both_leaves || !has_constant {
                flat_single = false;
                break;
            }
            single_select = Some((index, decision, yes, no));
        }
    }
    if flat_single && let Some((index, decision, yes, no)) = single_select {
        let mut yes_values = values.to_vec();
        if let Some(slot) = yes_values.get_mut(index) {
            *slot = yes.clone();
        }
        let mut no_values = values.to_vec();
        if let Some(slot) = no_values.get_mut(index) {
            *slot = no.clone();
        }
        let yes_out = format_printf_values(&parts, &yes_values, state, &influences);
        let no_out = format_printf_values(&parts, &no_values, state, &influences);
        return Value::select(Rc::clone(decision), yes_out, no_out);
    }
    format_printf_values(&parts, values, state, &influences)
}

fn format_printf_values(
    parts: &[helm_schema_ast::PrintfPart<'_>],
    values: &[Value],
    state: &State,
    fallback_influences: &BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    use super::kinds::GoType;
    use super::relationship::{TextFormat, ValueOperation};
    use helm_schema_ast::{PrintfPart, PrintfVerb};

    let mut graph = super::TextBuffer::default();
    let mut arguments = values.iter();
    for part in parts {
        match part {
            PrintfPart::Literal(text) => graph.bytes(text),
            PrintfPart::Substitution(verb) => {
                let Some(value) = arguments.next() else {
                    return Value::influenced(fallback_influences.clone(), lost!(flat Printf));
                };
                let frozen = state.heap.freeze(value);
                match (verb, frozen.go_type()) {
                    (PrintfVerb::String | PrintfVerb::Value, GoType::String)
                    | (PrintfVerb::Decimal, GoType::Int | GoType::Int64 | GoType::Uint64) => {
                        if let Some(text) = scalar_text(value) {
                            graph.bytes(&text);
                        } else {
                            graph.emit(frozen);
                        }
                    }
                    (PrintfVerb::String, _) => {
                        graph.emit(state.heap.freeze(&printf_string(value, state)));
                    }
                    (PrintfVerb::Value, _) => {
                        let formatted = scalar_text(&frozen.value).map_or_else(
                            || Value::scalar(super::ScalarType::String, None),
                            |text| Value::string(&text),
                        );
                        let formatted =
                            formatted.derived(frozen, ValueOperation::Format(TextFormat::Value));
                        graph.emit(state.heap.freeze(&formatted));
                    }
                    (PrintfVerb::Quoted, _) => {
                        graph.emit(state.heap.freeze(&printf_quoted(value, state, &mut 128)));
                    }
                    (PrintfVerb::Type, _) => {
                        let name = type_name(value, state);
                        if let Some(text) = scalar_text(&name) {
                            graph.bytes(&text);
                        } else {
                            graph.emit(state.heap.freeze(&name));
                        }
                    }
                    (PrintfVerb::Decimal, _) => {
                        let Some(text) = printf_decimal(value, state) else {
                            return Value::influenced(
                                fallback_influences.clone(),
                                lost!(flat Printf),
                            );
                        };
                        graph.emit(state.heap.freeze(&text));
                    }
                }
            }
        }
    }
    if arguments.next().is_some() {
        return Value::influenced(fallback_influences.clone(), lost!(flat Printf));
    }
    super::text::capture(&graph, false)
}

/// What `%d` prints of a value that may be no integer: `%!d(string=…)` around each string it
/// holds.
fn printf_decimal(value: &Value, state: &State) -> Option<Value> {
    let strings = super::string_contents::StringContents {
        yaml_escape_free: None,
        ..super::string_contents::StringContents::of(value, state)?
    };
    let text = Value::scalar(super::ScalarType::String, None)
        .with_influences(value.inputs(), lost!(flat Printf));
    Some(Rc::new(strings.of_one_string()).describe(text, &state.heap))
}

/// What `%T` prints. Sprig's `typeOf` is `fmt.Sprintf("%T", value)` (`reflect.go`).
fn type_name(value: &Value, state: &State) -> Value {
    super::kinds::descriptor(state, "typeOf", std::slice::from_ref(value))
}

/// `%q` spells a string as `quote` does (Go `fmt/print.go`, `fmtQ`). Any other operand has a
/// spelling of its own: an integer prints a character literal, a float a `%!q` diagnostic.
fn printf_quoted(value: &Value, state: &State, remaining: &mut usize) -> Value {
    let unknown = || {
        Value::scalar(
            super::ScalarType::String,
            Some(super::scalar_value::ScalarContent::StringDomain {
                pattern: std::borrow::Cow::Borrowed(r"[\s\S]*"),
                min_bytes: 2,
                max_bytes: usize::MAX,
            }),
        )
        .with_influences(value.inputs(), lost!(flat Printf))
    };
    let Some(next) = remaining.checked_sub(1) else {
        return unknown();
    };
    *remaining = next;
    if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
        let yes = printf_quoted(yes, state, remaining);
        let no = printf_quoted(no, state, remaining);
        return Value::select(Rc::clone(decision), yes, no);
    }
    let quoted = |text: Value| {
        let influences = text.inputs();
        transfer_quote(
            TransferInput {
                function: "quote",
                first: text.clone(),
                last: text.clone(),
                arguments: &[text],
                influences,
            },
            state,
        )
    };
    if state.heap.freeze(value).go_type() == super::kinds::GoType::String {
        return quoted(value.clone());
    }
    let Some(path) = value.identity() else {
        return unknown();
    };
    let string = helm_schema_core::Predicate::from(helm_schema_core::Guard::TypeIs {
        path: path.clone(),
        schema_type: "string".to_owned(),
    });
    Value::select(
        state
            .heap
            .arena
            .decision(string.clone(), string.negated(), super::Coverage::Exact),
        quoted(super::kinds::refined_parameter(
            value,
            super::kinds::GoType::String,
        )),
        unknown(),
    )
}

fn printf_string(value: &Value, state: &State) -> Value {
    printf_string_with_budget(value, state, &mut 128)
}

fn printf_string_with_budget(value: &Value, state: &State, remaining: &mut usize) -> Value {
    use helm_schema_core::{Guard, Predicate};
    if *remaining == 0 {
        return Value::influenced(value.inputs(), lost!(flat Printf));
    }
    *remaining -= 1;
    if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
        let yes = printf_string_with_budget(yes, state, remaining);
        let no = printf_string_with_budget(no, state, remaining);
        return Value::select(Rc::clone(decision), yes, no);
    }
    if state.heap.freeze(value).go_type() == super::kinds::GoType::String {
        return value.clone();
    }
    // Formatted text references no object.
    let Some(path) = value.identity() else {
        return super::heap::unknown_member(&[], value.inputs(), lost!(flat Printf)).derived(
            state.heap.freeze(value),
            super::relationship::ValueOperation::Format(super::relationship::TextFormat::String),
        );
    };
    let string = Predicate::from(Guard::TypeIs {
        path: path.clone(),
        schema_type: "string".to_owned(),
    });
    let (scalar, scalar_mismatch) = printf_string_scalar_mismatch(path, value, state);
    let empty_sequence = helm_schema_core::Predicate::from(helm_schema_core::Guard::MatchesValue {
        path: path.clone(),
        pattern: helm_schema_core::ValuePattern::Array {
            prefix: Vec::new(),
            items: None,
        }
        .into(),
    });
    let container = Value::select(
        state.heap.arena.decision(
            empty_sequence.clone(),
            empty_sequence.negated(),
            super::Coverage::Exact,
        ),
        Value::string("[]"),
        Value::scalar(
            super::ScalarType::String,
            // A map prints `map[...]` and a nonempty slice `[...]`.
            Some(super::scalar_value::ScalarContent::StringDomain {
                pattern: std::borrow::Cow::Borrowed(r"(?:map)?\[[\s\S]*"),
                min_bytes: 2,
                max_bytes: usize::MAX,
            }),
        )
        .with_influences(value.inputs(), lost!(flat Printf)),
    )
    .derived(
        state.heap.freeze(value),
        super::relationship::ValueOperation::Format(super::relationship::TextFormat::String),
    );
    let mismatch = Value::select(
        state
            .heap
            .arena
            .decision(scalar.clone(), scalar.negated(), super::Coverage::Exact),
        scalar_mismatch,
        container,
    );
    Value::select(
        state
            .heap
            .arena
            .decision(string.clone(), string.negated(), super::Coverage::Exact),
        super::kinds::refined_parameter(value, super::kinds::GoType::String),
        mismatch,
    )
}

/// Scalar `printf "%s"` mismatches have a mandatory diagnostic prefix (`%!s(<nil>)`,
/// `%!s(bool=...)`, `%!s(float64=...)`). Keep `%!s(` as a separate leading literal so
/// prefix-only edits preserve it, and retain the exact ASCII body domain for lexical transfers.
fn printf_string_scalar_mismatch(
    path: &ValuesPath,
    value: &Value,
    state: &State,
) -> (Predicate, Value) {
    let nil_or_absent = Predicate::Or(vec![
        Predicate::from(Guard::Absent { path: path.clone() }),
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "null".to_owned(),
        }),
    ]);
    let bool_or_number = Predicate::Or(vec![
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "boolean".to_owned(),
        }),
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "number".to_owned(),
        }),
    ]);
    let scalar = Predicate::Or(vec![nil_or_absent.clone(), bool_or_number]);
    let nil_diagnostic =
        Value::string("%!s(<nil>)").with_influences(value.inputs(), lost!(flat Printf));
    let mut scalar_diagnostic = super::TextBuffer::default();
    scalar_diagnostic.bytes("%!s(");
    scalar_diagnostic.emit(
        state.heap.freeze(
            &Value::scalar(
                super::ScalarType::String,
                Some(super::scalar_value::ScalarContent::StringDomain {
                    pattern: std::borrow::Cow::Borrowed(
                        r"(?:bool=(?:true|false)|(?:float64|int|int64|uint64)=[0-9A-Za-z.+-]+)",
                    ),
                    min_bytes: 5,
                    max_bytes: usize::MAX,
                }),
            )
            .with_influences(value.inputs(), lost!(flat Printf)),
        ),
    );
    scalar_diagnostic.bytes(")");
    let mismatch = Value::select(
        state.heap.arena.decision(
            nil_or_absent.clone(),
            nil_or_absent.negated(),
            super::Coverage::Exact,
        ),
        nil_diagnostic,
        super::text::capture(&scalar_diagnostic, false),
    );
    (scalar, mismatch)
}

fn transfer_text_edit(input: TransferInput<'_>, state: &State) -> Value {
    use super::relationship::TextTransform;
    let transform = match (input.function, input.first.constant()) {
        ("trunc", Some(GuardValue::Int(length))) => TextTransform::Truncate(*length),
        ("trimSuffix", Some(GuardValue::String(suffix))) => {
            TextTransform::TrimSuffix(suffix.clone())
        }
        ("trimPrefix", Some(GuardValue::String(prefix))) => {
            TextTransform::TrimPrefix(prefix.clone())
        }
        ("trimAll", Some(GuardValue::String(cutset))) => TextTransform::TrimAll(cutset.clone()),
        ("base", _) => TextTransform::PathBase,
        ("dir", _) => TextTransform::PathDir,
        ("replace", Some(GuardValue::String(from))) => {
            let Some(GuardValue::String(to)) = input.arguments.get(1).and_then(Value::constant)
            else {
                return Value::influenced(input.influences, lost!(flat TextEdit));
            };
            TextTransform::Replace {
                from: from.clone(),
                to: to.clone(),
            }
        }
        _ => return Value::influenced(input.influences, lost!(flat TextEdit)),
    };
    let ascii_transform = text_edit_ascii_transform(&transform);
    let arg_influences = input
        .arguments
        .iter()
        .take(input.arguments.len().saturating_sub(1))
        .flat_map(Value::inputs)
        .collect::<BTreeSet<_>>();
    if matches!(
        input.last.node.as_ref(),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        }
    ) {
        if let Some(folded) = map_selected_leaves(
            &input.last,
            &|leaf, _, origin| {
                if origin.identity.is_some() {
                    return None;
                }
                if let Some(text) = scalar_text(leaf) {
                    let edited = transform.apply(&text, 64 * 1024)?;
                    return Some(
                        Value::string(&edited)
                            .with_influences(origin.influences.clone(), lost!(flat TextEdit)),
                    );
                }
                if edit_keeps_every_spelling(&transform, leaf) {
                    return Some(leaf.clone());
                }
                None
            },
            &mut 64,
        ) {
            return folded.with_influences(input.influences, lost!(flat TextEdit));
        }
        let mut simplified = false;
        let mapped = map_select_value(&input.last, &mut 7, &mut |leaf| {
            let (value, hit) =
                apply_text_edit_leaf(leaf, &transform, ascii_transform, &arg_influences, state);
            simplified |= hit;
            value
        });
        if let Some(mapped) = mapped
            && simplified
        {
            return mapped;
        }
    }
    apply_text_edit_leaf(
        &input.last,
        &transform,
        ascii_transform,
        &arg_influences,
        state,
    )
    .0
    .with_influences(input.influences, lost!(flat TextEdit))
}

fn text_edit_ascii_transform(
    transform: &super::relationship::TextTransform,
) -> Option<helm_schema_core::AsciiStringTransform<'_>> {
    use super::relationship::TextTransform;
    match transform {
        TextTransform::Truncate(length) => {
            Some(helm_schema_core::AsciiStringTransform::Truncate(*length))
        }
        TextTransform::TrimPrefix(prefix) => {
            Some(helm_schema_core::AsciiStringTransform::TrimPrefix(prefix))
        }
        TextTransform::TrimSuffix(suffix) => {
            Some(helm_schema_core::AsciiStringTransform::TrimSuffix(suffix))
        }
        TextTransform::Replace { from, to } => {
            Some(helm_schema_core::AsciiStringTransform::Replace { from, to })
        }
        TextTransform::Upper
        | TextTransform::Lower
        | TextTransform::TrimAll(_)
        | TextTransform::PathBase
        | TextTransform::PathDir
        | TextTransform::Cut(_)
        | TextTransform::RegexFind(_)
        | TextTransform::RegexReplace {
            pattern: _,
            replacement: _,
        }
        | TextTransform::CodecRoundTrip => None,
    }
}

fn apply_text_edit_leaf(
    leaf: &Value,
    transform: &super::relationship::TextTransform,
    ascii_transform: Option<helm_schema_core::AsciiStringTransform<'_>>,
    arg_influences: &BTreeSet<helm_schema_core::ValuesPath>,
    state: &State,
) -> (Value, bool) {
    let frozen = state.heap.freeze(leaf);
    let text = scalar_text(leaf).and_then(|text| transform.apply(&text, 64 * 1024));
    if text.is_none() && edit_keeps_every_spelling(transform, &frozen.value) {
        // The whole operand is the result: its own choices, parts and provenance stay intact.
        let kept = if arg_influences.is_empty() {
            leaf.clone()
        } else {
            leaf.clone()
                .with_influences(arg_influences.clone(), lost!(flat TextEdit))
        };
        return (kept, true);
    }
    let domain = if text.is_none() {
        ascii_transform
            .and_then(|ascii_transform| transform_leaf_string_domain(leaf, ascii_transform))
    } else {
        None
    };
    let simplified = text.is_some() || domain.is_some();
    let mut leaf_influences = leaf.inputs();
    leaf_influences.extend(arg_influences.iter().cloned());
    let value = text.map_or_else(
        || {
            Value::scalar(super::ScalarType::String, domain)
                .with_influences(leaf_influences.clone(), lost!(flat TextEdit))
        },
        |text| {
            let mut value = Value::string(&text);
            if !leaf_influences.is_empty() {
                value = value.with_influences(leaf_influences.clone(), lost!(flat TextEdit));
            }
            value
        },
    );
    (
        value.derived(
            frozen,
            super::relationship::ValueOperation::Text(transform.clone()),
        ),
        simplified,
    )
}

/// Whether a whole-text edit returns every possible spelling of `value` unchanged: Sprig's
/// `trunc` slices bytes and keeps a text no longer than its width, and a trim keeps a text that
/// cannot carry its affix.
fn edit_keeps_every_spelling(
    transform: &super::relationship::TextTransform,
    value: &Value,
) -> bool {
    use super::relationship::TextTransform;
    let mut budget = 256;
    match transform {
        TextTransform::Truncate(width) => usize::try_from(width.unsigned_abs())
            .is_ok_and(|width| max_bytes(value, &mut budget).is_some_and(|bound| bound <= width)),
        TextTransform::TrimPrefix(affix) => {
            affix.is_empty() || lacks_affix(value, affix, TextEnd::Start, &mut budget)
        }
        TextTransform::TrimSuffix(affix) => {
            affix.is_empty() || lacks_affix(value, affix, TextEnd::End, &mut budget)
        }
        TextTransform::TrimAll(cutset) => cutset.is_empty(),
        TextTransform::Upper
        | TextTransform::Lower
        | TextTransform::PathBase
        | TextTransform::PathDir
        | TextTransform::Replace { from: _, to: _ }
        | TextTransform::Cut(_)
        | TextTransform::RegexFind(_)
        | TextTransform::RegexReplace {
            pattern: _,
            replacement: _,
        }
        | TextTransform::CodecRoundTrip => false,
    }
}

/// An upper bound on the bytes of every spelling, or `None` when there is none.
fn max_bytes(value: &Value, budget: &mut usize) -> Option<usize> {
    *budget = budget.checked_sub(1)?;
    if let Some(GuardValue::String(text)) = value.constant() {
        return Some(text.len());
    }
    let (datum, origin) = match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => return Some(max_bytes(yes, budget)?.max(max_bytes(no, budget)?)),
        ValueNode::Leaf(Leaf { datum, origin }) => (datum, origin),
    };
    if let Some(derivation) = origin.derivation.as_deref()
        && let Some(bound) = derivation_max_bytes(derivation, budget)
    {
        return Some(bound);
    }
    match datum {
        Datum::Scalar {
            go_type: _,
            content:
                Some(super::scalar_value::ScalarContent::StringDomain {
                    pattern: _,
                    min_bytes: _,
                    max_bytes,
                }),
        } => Some(*max_bytes),
        Datum::Text(text) => match text.term() {
            super::text::TextTerm::Resolved { term: _, literal } => Some(literal.to_string().len()),
            super::text::TextTerm::Capture {
                graph,
                strip_marker: _,
            } => buffer_max_bytes(graph, budget),
            super::text::TextTerm::Encoded {
                value: _,
                alphabet: _,
            }
            | super::text::TextTerm::Quote { value: _ }
            | super::text::TextTerm::Yaml {
                value: _,
                pretty: _,
            }
            | super::text::TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | super::text::TextTerm::Tpl {
                source: _,
                result: _,
            }
            | super::text::TextTerm::Indent {
                value: _,
                width: _,
                newline: _,
            } => None,
        },
        Datum::Scalar {
            go_type: _,
            content:
                None
                | Some(
                    super::scalar_value::ScalarContent::Literal(_)
                    | super::scalar_value::ScalarContent::Identity(_)
                    | super::scalar_value::ScalarContent::RangeKey(_),
                ),
        }
        | Datum::Map { view: _, target: _ }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Slot {
            backing: _,
            index: _,
        }
        | Datum::Unknown(_) => None,
    }
}

/// Byte-length upper bound recovered directly from a string derivation.
fn derivation_max_bytes(
    derivation: &super::relationship::Derivation,
    budget: &mut usize,
) -> Option<usize> {
    match &derivation.operation {
        super::relationship::ValueOperation::Text(
            super::relationship::TextTransform::Truncate(width),
        ) => {
            let bound = usize::try_from(width.unsigned_abs()).ok()?;
            Some(
                max_bytes(&derivation.source.value, budget)
                    .map_or(bound, |source| source.min(bound)),
            )
        }
        super::relationship::ValueOperation::Text(
            super::relationship::TextTransform::TrimPrefix(_)
            | super::relationship::TextTransform::TrimSuffix(_)
            | super::relationship::TextTransform::TrimAll(_)
            | super::relationship::TextTransform::RegexFind(_),
        )
        | super::relationship::ValueOperation::Trim => max_bytes(&derivation.source.value, budget),
        super::relationship::ValueOperation::Text(
            super::relationship::TextTransform::Upper
            | super::relationship::TextTransform::Lower
            | super::relationship::TextTransform::PathBase
            | super::relationship::TextTransform::PathDir
            | super::relationship::TextTransform::Replace { from: _, to: _ }
            | super::relationship::TextTransform::Cut(_)
            | super::relationship::TextTransform::RegexReplace {
                pattern: _,
                replacement: _,
            }
            | super::relationship::TextTransform::CodecRoundTrip,
        )
        | super::relationship::ValueOperation::Format(_)
        | super::relationship::ValueOperation::Capability { decision: _ }
        | super::relationship::ValueOperation::Length { nonempty: _ }
        | super::relationship::ValueOperation::Keys
        | super::relationship::ValueOperation::Decode(_)
        | super::relationship::ValueOperation::DecodeCapture {
            decoder: _,
            sealed: _,
        }
        | super::relationship::ValueOperation::IntProgression { nonempty: _ }
        | super::relationship::ValueOperation::SplitLiteral { separator: _ }
        | super::relationship::ValueOperation::SplitSegment(_)
        | super::relationship::ValueOperation::Join { separator: _ }
        | super::relationship::ValueOperation::DecodedMember(_)
        | super::relationship::ValueOperation::Numeric(_)
        | super::relationship::ValueOperation::DecodedNumber
        | super::relationship::ValueOperation::Descriptor { kind_only: _ }
        | super::relationship::ValueOperation::Item(_)
        | super::relationship::ValueOperation::Member(_)
        | super::relationship::ValueOperation::Copy
        | super::relationship::ValueOperation::Pick(_)
        | super::relationship::ValueOperation::SequenceParts(_)
        | super::relationship::ValueOperation::MergedParts { post_heap: _ }
        | super::relationship::ValueOperation::JoinedParts {
            join_id: _,
            unknown_writes: _,
            input_path: _,
            layers: _,
        }
        | super::relationship::ValueOperation::Summarized(_) => None,
    }
}

/// The sum of the parts' bounds; stripping Helm's marker only shortens a text.
fn buffer_max_bytes(buffer: &super::TextBuffer, budget: &mut usize) -> Option<usize> {
    buffer.parts.iter().try_fold(0_usize, |total, node| {
        *budget = budget.checked_sub(1)?;
        let part = match node.content() {
            TextPart::Bytes(text) => text.len(),
            TextPart::Frozen(value) => max_bytes(&value.value, budget)?,
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => buffer_max_bytes(yes, budget)?.max(buffer_max_bytes(no, budget)?),
            TextPart::Unknown(_) | TextPart::Repeat(_) => return None,
        };
        total.checked_add(part)
    })
}

#[derive(Clone, Copy)]
enum TextEnd {
    Start,
    End,
}

/// Whether no spelling of `value` starts or ends with `affix`, decided on its first or last
/// part. A part shorter than the affix leaves the neighbouring part undecided, so it decides
/// nothing.
fn lacks_affix(value: &Value, affix: &str, end: TextEnd, budget: &mut usize) -> bool {
    let Some(rest) = budget.checked_sub(1) else {
        return false;
    };
    *budget = rest;
    if let Some(GuardValue::String(text)) = value.constant() {
        return bytes_lack_affix(text, affix, end);
    }
    let datum = match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            return lacks_affix(yes, affix, end, budget) && lacks_affix(no, affix, end, budget);
        }
        ValueNode::Leaf(Leaf { datum, origin: _ }) => datum,
    };
    match datum {
        Datum::Scalar {
            go_type: _,
            content:
                Some(super::scalar_value::ScalarContent::StringDomain {
                    pattern,
                    min_bytes,
                    max_bytes: _,
                }),
        } => *min_bytes >= affix.len() && domain_lacks_affix(pattern, affix, end),
        Datum::Text(text) => match text.term() {
            super::text::TextTerm::Resolved { term: _, literal } => {
                bytes_lack_affix(&literal.to_string(), affix, end)
            }
            super::text::TextTerm::Capture {
                graph,
                strip_marker: false,
            } => buffer_lacks_affix(graph, affix, end, budget),
            super::text::TextTerm::Capture {
                graph: _,
                strip_marker: true,
            }
            | super::text::TextTerm::Encoded {
                value: _,
                alphabet: _,
            }
            | super::text::TextTerm::Quote { value: _ }
            | super::text::TextTerm::Yaml {
                value: _,
                pretty: _,
            }
            | super::text::TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | super::text::TextTerm::Tpl {
                source: _,
                result: _,
            }
            | super::text::TextTerm::Indent {
                value: _,
                width: _,
                newline: _,
            } => false,
        },
        Datum::Scalar {
            go_type: _,
            content:
                None
                | Some(
                    super::scalar_value::ScalarContent::Literal(_)
                    | super::scalar_value::ScalarContent::Identity(_)
                    | super::scalar_value::ScalarContent::RangeKey(_),
                ),
        }
        | Datum::Map { view: _, target: _ }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Slot {
            backing: _,
            index: _,
        }
        | Datum::Unknown(_) => false,
    }
}

fn buffer_lacks_affix(
    buffer: &super::TextBuffer,
    affix: &str,
    end: TextEnd,
    budget: &mut usize,
) -> bool {
    let Some(rest) = budget.checked_sub(1) else {
        return false;
    };
    *budget = rest;
    let part = match end {
        TextEnd::Start => buffer.parts.iter().next(),
        TextEnd::End => buffer.parts.iter().next_back(),
    };
    let Some(part) = part else {
        return false;
    };
    match part.content() {
        TextPart::Bytes(text) => bytes_lack_affix(text, affix, end),
        TextPart::Frozen(value) => lacks_affix(&value.value, affix, end, budget),
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => {
            buffer_lacks_affix(yes, affix, end, budget)
                && buffer_lacks_affix(no, affix, end, budget)
        }
        TextPart::Unknown(_) | TextPart::Repeat(_) => false,
    }
}

fn bytes_lack_affix(text: &str, affix: &str, end: TextEnd) -> bool {
    text.len() >= affix.len()
        && match end {
            TextEnd::Start => !text.starts_with(affix),
            TextEnd::End => !text.ends_with(affix),
        }
}

/// Whether `value` is provably a Go `string` whose every possible spelling contains no `'%'`.
fn is_percent_free_string(value: &Value, budget: &mut usize) -> bool {
    let Some(rest) = budget.checked_sub(1) else {
        return false;
    };
    *budget = rest;
    if let Some(constant) = value.constant() {
        return matches!(constant, GuardValue::String(text) if !text.contains('%'));
    }
    let datum = match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            return is_percent_free_string(yes, budget) && is_percent_free_string(no, budget);
        }
        ValueNode::Leaf(Leaf { datum, origin: _ }) => datum,
    };
    match datum {
        Datum::Scalar {
            go_type: super::ScalarType::String,
            content:
                Some(super::scalar_value::ScalarContent::StringDomain {
                    pattern,
                    min_bytes: _,
                    max_bytes: _,
                }),
        } => domain_lacks_char(pattern, '%'),
        Datum::Text(text) => match text.term() {
            super::text::TextTerm::Encoded {
                value: _,
                alphabet:
                    crate::function_semantics::OutputAlphabet::Hexadecimal
                    | crate::function_semantics::OutputAlphabet::Decimal
                    | crate::function_semantics::OutputAlphabet::Base64,
            } => true,
            super::text::TextTerm::Capture {
                graph,
                strip_marker: _,
            } => buffer_is_percent_free(graph, budget),
            super::text::TextTerm::Resolved {
                term: _,
                literal: _,
            }
            | super::text::TextTerm::Quote { value: _ }
            | super::text::TextTerm::Yaml {
                value: _,
                pretty: _,
            }
            | super::text::TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | super::text::TextTerm::Tpl {
                source: _,
                result: _,
            }
            | super::text::TextTerm::Indent {
                value: _,
                width: _,
                newline: _,
            } => false,
        },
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
        | Datum::Unknown(_) => false,
    }
}

fn buffer_is_percent_free(buffer: &super::TextBuffer, budget: &mut usize) -> bool {
    let Some(rest) = budget.checked_sub(1) else {
        return false;
    };
    *budget = rest;
    buffer.parts.iter().all(|part| match part.content() {
        TextPart::Bytes(text) => !text.contains('%'),
        TextPart::Frozen(value) => is_percent_free_string(&value.value, budget),
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => buffer_is_percent_free(yes, budget) && buffer_is_percent_free(no, budget),
        TextPart::Unknown(_) | TextPart::Repeat(_) => false,
    })
}

/// Whether no word of a full-match language contains `forbidden`.
fn domain_lacks_char(pattern: &str, forbidden: char) -> bool {
    let ends = helm_schema_core::pattern_end_states(
        pattern,
        false,
        |&seen, character| Some(seen || character == forbidden),
        4096,
    );
    ends.is_some_and(|ends| ends.iter().all(|seen| *seen == Some(false)))
}

/// Whether no word of a full-match language starts or ends with `affix`.
fn domain_lacks_affix(pattern: &str, affix: &str, end: TextEnd) -> bool {
    let width = affix.chars().count();
    // Each word's first or last `width` characters (words are ASCII here).
    let ends = helm_schema_core::pattern_end_states(
        pattern,
        String::new(),
        |seen, character| {
            let mut seen = seen.clone();
            match end {
                TextEnd::End => seen.push(character),
                TextEnd::Start if seen.len() < width => seen.push(character),
                TextEnd::Start => {}
            }
            if seen.len() > width {
                seen.remove(0);
            }
            Some(seen)
        },
        4096,
    );
    ends.is_some_and(|ends| {
        ends.iter()
            .all(|seen| seen.as_deref().is_some_and(|seen| seen != affix))
    })
}

/// `semver VERSION`: a parsed `*semver.Version` whose accessor methods read as fields.
fn transfer_semver(input: &TransferInput<'_>, state: &mut State) -> Result<Value, AbortReason> {
    let parsed = match input.first.constant() {
        Some(GuardValue::String(text)) => Some((
            helm_schema_ast::parse_semver_version(text).ok_or(AbortReason::Type)?,
            text.clone(),
        )),
        Some(
            GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_),
        ) => return Err(AbortReason::Type),
        None => None,
    };
    let scalar = |kind, content: Option<GuardValue>| {
        Value::scalar(
            kind,
            content.map(super::scalar_value::ScalarContent::Literal),
        )
        .with_influences(input.influences.clone(), lost!(flat Semver))
    };
    let mut fields = Vec::new();
    for (index, name) in ["Major", "Minor", "Patch"].into_iter().enumerate() {
        let component = parsed
            .as_ref()
            .and_then(|(parsed, _)| parsed.core.get(index))
            .and_then(|component| i64::try_from(*component).ok())
            .map(GuardValue::Int);
        fields.push((name, scalar(super::ScalarType::Uint64, component)));
    }
    for (name, text) in [
        (
            "Prerelease",
            parsed.as_ref().map(|(parsed, _)| parsed.prerelease.clone()),
        ),
        (
            "Metadata",
            parsed.as_ref().map(|(parsed, _)| parsed.metadata.clone()),
        ),
        (
            "Original",
            parsed.as_ref().map(|(_, original)| original.clone()),
        ),
    ] {
        fields.push((
            name,
            scalar(super::ScalarType::String, text.map(GuardValue::String)),
        ));
    }
    let value = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&value) {
        for (name, field) in fields {
            state.heap.write(&target, name, Field::Present(field));
        }
    }
    Ok(super::hosts::typed_map(
        value,
        MapType::Semver,
        &state.heap.arena,
    ))
}

/// `urlParse` returns a new map of eight texts, and refuses a text that is no URL before.
///
/// The path and the host are what is left of the URL when the other parts are taken out, unless it
/// has escapes, which Go decodes.
fn transfer_url_parse(input: &TransferInput<'_>, state: &mut State) -> Value {
    /// What stands beside the path: all of `scheme:opaque`, the query and the fragment, the scheme
    /// with its authority, and an authority alone.
    /// Go reads three slashes as a path.
    const BESIDE_PATH: &str = concat!(
        r"^[A-Za-z][A-Za-z0-9+.-]*:[^/?#][\s\S]*$|[?#][\s\S]*$",
        r"|^[A-Za-z][A-Za-z0-9+.-]*:(?://[^/?#]*)?",
        r"|^//[^/?#]+|^//$|^//[?#][\s\S]*$",
    );
    /// What stands beside the host: the scheme and the user, what follows the authority, and all of
    /// a URL without one.
    const BESIDE_HOST: &str = concat!(
        r"^(?:[A-Za-z][A-Za-z0-9+.-]*:)?//(?:[^/?#]*@)?",
        r"|[/?#][\s\S]*$|^[^/?#][\s\S]*$",
    );
    let url = &input.first;
    let text = || {
        Value::scalar(super::ScalarType::String, None)
            .with_influences(input.influences.clone(), lost!(flat Split))
    };
    let escaped = state.test(&transfer_contains(
        TransferInput {
            function: "contains",
            arguments: &[],
            influences: input.influences.clone(),
            first: Value::string("%"),
            last: url.clone(),
        },
        state,
    ));
    let without = |beside: &str| {
        let [first, last] = [beside, ""].map(Value::string);
        let part = transfer_regex_replace(
            TransferInput {
                function: "regexReplaceAll",
                arguments: &[first.clone(), url.clone(), last.clone()],
                influences: input.influences.clone(),
                first,
                last,
            },
            state,
        );
        Value::select(Rc::clone(&escaped), text(), part)
    };
    let fields = [
        ("fragment", text()),
        ("host", without(BESIDE_HOST)),
        ("hostname", text()),
        ("opaque", text()),
        ("path", without(BESIDE_PATH)),
        ("query", text()),
        ("scheme", text()),
        ("userinfo", text()),
    ];
    let value = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&value) {
        for (name, field) in fields {
            state.heap.write(&target, name, Field::Present(field));
        }
    }
    value
}

/// `strings.Repeat` over literal operands; a negative count panics and aborts the call.
fn transfer_repeat(input: TransferInput<'_>, state: &mut State) -> Value {
    if let (Some(GuardValue::Int(count)), Some(GuardValue::String(text))) =
        (input.first.constant(), input.last.constant())
        && let Ok(count) = usize::try_from(*count)
        && text.len().saturating_mul(count) <= 64 * 1024
    {
        return Value::string(&text.repeat(count));
    }
    transfer_fallback(input, state)
}

/// `regexReplaceAll REGEX text REPLACEMENT`: the subject is the middle operand.
fn transfer_regex_replace(input: TransferInput<'_>, state: &State) -> Value {
    use super::relationship::{TextTransform, ValueOperation};

    let [pattern_arg, subject, replacement_arg] = input.arguments else {
        return Value::influenced(input.influences, lost!(flat TextEdit));
    };
    let (Some(GuardValue::String(pattern)), Some(GuardValue::String(replacement))) =
        (pattern_arg.constant(), replacement_arg.constant())
    else {
        return Value::influenced(input.influences, lost!(flat TextEdit));
    };
    let literal_replacement = input.function.ends_with("Literal");
    let operation = ValueOperation::Text(TextTransform::RegexReplace {
        pattern: pattern.clone(),
        replacement: if literal_replacement {
            replacement.replace('$', "$$")
        } else {
            replacement.clone()
        },
    });
    let value = if subject.identity().is_none()
        && let Some(GuardValue::String(text)) = subject.constant()
        && let Some(folded) = helm_schema_core::regex_replace_constant(
            pattern,
            text,
            replacement,
            literal_replacement,
            64 * 1024,
        ) {
        Value::string(&folded)
    } else {
        let subject_domain = match subject.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Scalar {
                        go_type: super::ScalarType::String,
                        content:
                            Some(super::scalar_value::ScalarContent::StringDomain {
                                pattern,
                                min_bytes,
                                max_bytes,
                            }),
                    },
                origin: _,
            }) => Some((pattern.as_ref(), *min_bytes, *max_bytes)),
            _ => None,
        };
        let content = helm_schema_core::regex_replace_output_domain(
            pattern,
            replacement,
            literal_replacement,
            subject_domain,
        )
        .map(|domain| super::scalar_value::ScalarContent::StringDomain {
            pattern: std::borrow::Cow::Owned(domain.pattern),
            min_bytes: domain.min_bytes,
            max_bytes: domain.max_bytes,
        });
        Value::scalar(super::ScalarType::String, content)
    };
    value
        .with_influences(input.influences, lost!(flat TextEdit))
        .derived(state.heap.freeze(subject), operation)
}

fn foldable_indent_input(value: &Value) -> Option<&str> {
    if let ValueNode::Leaf(Leaf {
        datum: Datum::Text(text),
        origin: _,
    }) = value.node.as_ref()
        && super::text::serializes_decoded_capture(text.term())
    {
        return None;
    }
    let GuardValue::String(text) = value.constant()? else {
        return None;
    };
    Some(text)
}

fn transfer_indent(input: TransferInput<'_>, state: &State) -> Value {
    let TransferInput {
        function,
        arguments,
        influences,
        first,
        last,
    } = input;

    let Some(GuardValue::Int(width)) = first.constant() else {
        return Value::influenced(last.inputs(), lost!(flat Indent));
    };
    let Some(width) = usize::try_from(*width).ok().filter(|width| *width <= 4096) else {
        return Value::unknown();
    };
    let newline = function == "nindent";
    let apply_leaf = |leaf: &Value| {
        if let Some(text) = foldable_indent_input(leaf) {
            return Value::string(&super::text::indent(text, width, newline))
                .with_influences(leaf.inputs(), lost!(flat Indent));
        }
        let value = state.heap.freeze(leaf);
        let inputs = value.inputs();
        Value::frozen_text(
            super::text::TextTerm::Indent {
                value,
                width,
                newline,
            },
            inputs,
        )
    };
    if let ValueNode::Select { decision, yes, no } = last.node.as_ref() {
        if let Some(folded) = map_selected_leaves(
            &last,
            &|leaf, _, origin| {
                let text = foldable_indent_input(leaf)?;
                (origin.identity.is_none()).then(|| {
                    Value::string(&super::text::indent(text, width, newline))
                        .with_influences(origin.influences.clone(), lost!(flat Indent))
                })
            },
            &mut 64,
        ) {
            return folded.with_influences(influences, lost!(flat Indent));
        }
        // Only distribute a flat 2-arm selector when at least one arm is a constant string (such
        // as `with $labels { toYaml $labels }` yielding `toYaml` vs `""`), so YAML placement sees
        // the constant arm directly without splitting nested capture selectors.
        if matches!(yes.node.as_ref(), ValueNode::Leaf(_))
            && matches!(no.node.as_ref(), ValueNode::Leaf(_))
            && (foldable_indent_input(yes).is_some() || foldable_indent_input(no).is_some())
        {
            return Value::select(Rc::clone(decision), apply_leaf(yes), apply_leaf(no));
        }
    }
    let extra = if arguments.len() == 2 {
        first.inputs()
    } else {
        influences
    };
    apply_leaf(&last).with_influences(extra, lost!(flat Indent))
}

#[tracing::instrument(skip_all, level = "debug", fields(arguments = arguments.len()))]
pub(super) fn inputs(arguments: &[Value], state: &State) -> BTreeSet<helm_schema_core::ValuesPath> {
    arguments
        .iter()
        .flat_map(|value| state.heap.freeze(value).inputs())
        .collect()
}

/// What holds of the strings of a map that held `kept` once the key and value `entry` join it.
fn entry_strings(
    kept: Option<super::string_contents::StringContents>,
    entry: &[Value],
    state: &State,
) -> Option<super::string_contents::StringContents> {
    entry
        .iter()
        .fold(kept, |kept, added| {
            kept?.and(
                &super::string_contents::StringContents::of(added, state)?,
                &state.heap.arena.predicate_memo,
            )
        })
        .map(|strings| strings.with_entry_key(entry.first()))
}

fn widen_map(
    target: &super::ObjectId,
    influences: &BTreeSet<helm_schema_core::ValuesPath>,
    entry: &[Value],
    state: &mut State,
) {
    let input_path = state.heap.arena.input_paths.borrow().get(target).cloned();
    if let Some(path) = input_path {
        let condition = state.path_predicate();
        let validity = state.validity_reading_path(&condition, &path);
        state.reads.insert(super::RuntimeRead {
            path,
            condition,
            validity,
            coverage: super::ReadCoverage::UnknownRegion,
        });
    }
    let value = Value::leaf(Datum::Map {
        view: MapType::Interface,
        target: Some(target.clone()),
    });
    let inputs = state
        .heap
        .freeze(&value)
        .inputs()
        .union(influences)
        .cloned()
        .collect();
    let Some(object) = state.heap.version.object(target) else {
        return;
    };
    let multiplicity = object.multiplicity;
    let inputs = Rc::new(inputs);
    let strings = super::string_contents::StringContents::of(&value, state);
    let strings = entry_strings(strings, entry, state).map(Rc::new);
    crate::losses::record_region(&inputs, lost!(flat SetUnset));
    state.heap.install(
        target.clone(),
        ObjectVersion {
            revision: state.heap.arena.snapshot(),
            multiplicity,
            data: ObjectData::Widened {
                inputs,
                reachable: super::heap::data_reach(&object.data)
                    .union(&super::heap::values_reach(entry)),
            },
            strings,
        },
    );
}
/// The unknown write of the code running on the current frames (ADR 0072 §5).
///
/// Helm executes every file and helper against its own context, so an unknown writer reaches
/// only what the frames reach; another chart instance's values and allocations keep their
/// contents.
pub(super) fn invalidate(state: &mut State, lost: &'static crate::losses::Lost) {
    let roots: Vec<Value> = state
        .frames
        .iter()
        .flat_map(|frame| frame.bindings.values().chain(frame.dot.iter()).cloned())
        .collect();
    let input_regions = unknown_write(&roots, &roots, state, lost);
    forget_frame_scalars(state, &input_regions);
}

/// Widens what `targets` reach, every object depending on the inputs `sources` reach.
///
/// Helm runs an unknown program against its data argument alone, so it can write only what
/// that argument reaches when the call begins (`engine.go` `tpl`); whatever it stores may then
/// reference any of those objects. Where an unknown part may reference objects nothing records,
/// the writer may reach any object.
fn unknown_write(
    targets: &[Value],
    sources: &[Value],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> Rc<BTreeSet<helm_schema_core::ValuesPath>> {
    let reached = reached_objects(targets, state, ReachMode::ForWrite);
    let owners = Vec::from_iter(executing_values_path(state));
    write_reached(reached, sources, &owners, state, lost)
}

/// [`unknown_write`] over what its targets were already found to reach.
fn write_reached(
    reached: Reached,
    sources: &[Value],
    owners: &[helm_schema_core::ValuesPath],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> Rc<BTreeSet<helm_schema_core::ValuesPath>> {
    write_reached_with_extra(
        reached,
        sources,
        &super::Reach::empty(),
        owners,
        state,
        lost,
    )
}

fn write_reached_with_extra(
    reached: Reached,
    sources: &[Value],
    extra_reachable: &super::Reach,
    owners: &[helm_schema_core::ValuesPath],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> Rc<BTreeSet<helm_schema_core::ValuesPath>> {
    if reached.bounded {
        state.heap.note_unknown_write();
    } else {
        state.heap.note_unbounded_write();
    }
    let Reached {
        objects,
        inputs: reached_inputs,
        bounded,
        undecided: _,
    } = reached;
    let mut objects = objects.into_iter().collect::<BTreeSet<_>>();
    let mut influences = inputs(sources, state);
    influences.extend(reached_inputs.iter().cloned());
    let reachable = if bounded {
        super::Reach::bounded(objects.clone(), reached_inputs)
    } else {
        // An unknown part may reference objects nothing records. Until every summary keeps its
        // references, such a writer is scoped to the instances that run it: it may reach any
        // object except another instance's values maps and render-context maps.
        if owners.is_empty() {
            return invalidate_all(state, lost);
        }
        let owned = |path: &helm_schema_core::ValuesPath| {
            owners
                .iter()
                .any(|own| path == own || path.is_descendant_of(own))
        };
        let outside = |path: &helm_schema_core::ValuesPath| !owned(path);
        let input_paths = state.heap.arena.input_paths.borrow();
        let instance_objects = state.heap.arena.instance_objects.borrow();
        for id in state.heap.version.store.objects() {
            let foreign = input_paths.get(&id).is_some_and(outside)
                || instance_objects.get(&id).is_some_and(outside);
            if !foreign {
                objects.insert(id);
            }
        }
        drop(input_paths);
        drop(instance_objects);
        influences.extend(
            state
                .heap
                .freeze(&Value::unknown())
                .reachable_inputs()
                .into_iter()
                .filter(|path| owned(path)),
        );
        super::Reach::Top
    };
    // Objects one earlier writer widened share its input set; each set is merged once.
    let mut merged = ahash::AHashSet::new();
    for id in &objects {
        if let Some(object) = state.heap.version.object(id)
            && let ObjectData::Widened {
                inputs,
                reachable: _,
            } = &object.data
            && merged.insert(Rc::as_ptr(inputs))
        {
            influences.extend(inputs.iter().cloned());
        }
    }
    // A template writes only `map[string]interface{}` maps; the host structs keep their fields.
    let read_only = state.heap.arena.read_only_objects.borrow();
    let written = objects
        .into_iter()
        .filter(|id| !read_only.contains(id))
        .collect();
    drop(read_only);
    let reachable = reachable.union(extra_reachable);
    let influences = Rc::new(influences);
    widen_objects(written, &influences, &reachable, state);
    crate::losses::record_region(&influences, lost);
    influences
}

/// The effect of an unknown program run against `argument`, reading `sources`: one
/// continuation per outcome of the open decisions that select what the argument reaches, each
/// writing only what its own path reaches (Helm runs `tpl` and `include` against their data
/// argument alone, `engine.go`).
pub(super) fn opaque_call(
    argument: &Value,
    sources: &[Value],
    state: State,
    lost: &'static crate::losses::Lost,
) -> Vec<State> {
    const MAX_REACH_FORKS: usize = 3;
    let mut pending = vec![(state, 0)];
    let mut done = Vec::new();
    while let Some((mut state, depth)) = pending.pop() {
        let reached = reached_objects(
            std::slice::from_ref(argument),
            &mut state,
            ReachMode::ProbeWrite,
        );
        match reached.undecided.first() {
            Some(decision) if reached.bounded && depth < MAX_REACH_FORKS => {
                for taken in [true, false] {
                    let fork = state.fork(Rc::clone(decision), taken);
                    if !fork.path_is_infeasible() {
                        pending.push((fork, depth + 1));
                    }
                }
            }
            Some(_) | None => {
                let reached = if reached.bounded && !reached.inputs.is_empty() {
                    reached_objects(
                        std::slice::from_ref(argument),
                        &mut state,
                        ReachMode::ForWrite,
                    )
                } else {
                    reached
                };
                let owner = instance_values_path(argument, &state)
                    .or_else(|| executing_values_path(&state));
                let owners = Vec::from_iter(owner);
                let versions = reached_versions(argument, &mut state);
                let influences = write_reached(reached, sources, &owners, &mut state, lost);
                state
                    .heap
                    .widen(versions, super::Reach::empty(), influences);
                done.push(state);
            }
        }
    }
    done
}

/// The parsed versions an unknown program run against `argument` reaches.
fn reached_versions(argument: &Value, state: &mut State) -> BTreeSet<super::ObjectId> {
    if state.heap.arena.versions.borrow().is_empty() {
        return BTreeSet::new();
    }
    let reached = reached_objects(std::slice::from_ref(argument), state, ReachMode::ReadOnly);
    let versions = state.heap.arena.versions.borrow();
    versions
        .iter()
        .filter(|id| !reached.bounded || reached.objects.contains(*id))
        .cloned()
        .collect()
}

/// How an unknown `tpl` call against `argument` can write heap storage.
pub(super) enum TplWriteEffect {
    /// Every reached object is read-only (for example `.Chart` or `.Files`) or a scalar: writes
    /// nothing.
    ReadOnly,
    /// Reaches only a bounded set of non-instance objects (for example a `deepCopy` or local
    /// `dict`, possibly referencing non-instance input subtrees) with no chart-instance root
    /// reachable: widen those objects directly via [`opaque_call`] without polluting any chart
    /// instance's validity chain.
    BoundedNonInstance,
    /// Reaches chart-instance storage or unmodified non-instance input subtrees covered by these
    /// validity scopes.
    Scoped(Vec<helm_schema_core::ValuesPath>),
}

/// Classifies the write reach of an unknown `tpl` call against `argument`.
///
/// When `argument` reaches only a bounded set of non-root, non-instance unmodified input-map
/// subtrees (for example `.Values.scratch`), returns [`TplWriteEffect::Scoped`] over just those
/// minimal input paths so sibling values stay unaffected without mutating or widening the heap
/// (ADR 0072 §2, §5). When it reaches a bounded non-instance set that includes freshly allocated
/// or already-mutated local maps (for example `deepCopy .` or `dict`), returns
/// [`TplWriteEffect::BoundedNonInstance`] so [`opaque_call`] widens only those objects and leaves
/// every chart instance's `.Values` and validity chain untouched.
pub(super) fn tpl_write_effect(argument: &Value, state: &mut State) -> TplWriteEffect {
    if instance_values_path(argument, state).is_some() {
        return TplWriteEffect::Scoped(validity_scopes(argument, state));
    }
    let reached = reached_objects(std::slice::from_ref(argument), state, ReachMode::ReadOnly);
    if !reached.bounded {
        return TplWriteEffect::Scoped(validity_scopes(argument, state));
    }
    let read_only = state.heap.arena.read_only_objects.borrow();
    let versions = state.heap.arena.versions.borrow();
    let instance_objects = state.heap.arena.instance_objects.borrow();
    let input_paths = state.heap.arena.input_paths.borrow();
    let covers_instance = |path: &helm_schema_core::ValuesPath| {
        path.segments().next().is_none()
            || instance_objects
                .values()
                .any(|root| path == root || root.is_descendant_of(path))
    };
    let mut writable_count = 0_usize;
    let mut non_input_writable = Vec::new();
    let mut reaches_instance = reached.inputs.iter().any(covers_instance);
    let mut all_unmodified_inputs = true;
    let mut scoped_inputs = BTreeSet::new();
    for id in &reached.objects {
        if read_only.contains(id) && !versions.contains(id) {
            continue;
        }
        writable_count += 1;
        if instance_objects.contains_key(id) {
            reaches_instance = true;
            all_unmodified_inputs = false;
            continue;
        }
        if let Some(path) = input_paths.get(id) {
            if covers_instance(path) {
                reaches_instance = true;
                all_unmodified_inputs = false;
                continue;
            }
            let unmodified = state
                .heap
                .version
                .borrowed_object(id)
                .is_some_and(|object| {
                    matches!(
                        &object.data,
                        ObjectData::Map {
                            fields,
                            remainder: Remainder::Input,
                        } if fields.is_empty()
                    )
                });
            if unmodified {
                scoped_inputs.insert(path.clone());
            } else {
                all_unmodified_inputs = false;
            }
        } else {
            non_input_writable.push(id.clone());
        }
    }
    if writable_count == 0 && reached.inputs.is_empty() {
        // Every reached object is read-only (e.g. `.Chart`, `.Files`) or a scalar: writes nothing.
        return TplWriteEffect::ReadOnly;
    }
    drop(input_paths);
    drop(instance_objects);
    drop(read_only);
    drop(versions);
    if !reaches_instance {
        let live_local = !non_input_writable.is_empty()
            && any_object_live_in_caller_frames(&non_input_writable, state);
        if !live_local && all_unmodified_inputs {
            scoped_inputs.extend(reached.inputs);
            let scopes = scoped_inputs
                .iter()
                .filter(|scope| {
                    !scoped_inputs
                        .iter()
                        .any(|other| *other != **scope && scope.is_descendant_of(other))
                })
                .cloned()
                .collect::<Vec<_>>();
            if scopes.is_empty() {
                // Every writable object is an unreachable ephemeral dict/copy with no input
                // backing (for example `tpl .Values.note (dict "k" "v")`): mutations die on return.
                return TplWriteEffect::ReadOnly;
            }
            return TplWriteEffect::Scoped(scopes);
        }
        return TplWriteEffect::BoundedNonInstance;
    }
    TplWriteEffect::Scoped(validity_scopes(argument, state))
}

/// Whether any object in `objects` is still reachable from the caller's live template frames
/// (excluding the callee frame pushed by `enter_call`, which is popped on return), or a live
/// widened/unknown mutable object could alias it.
fn any_object_live_in_caller_frames(objects: &[super::ObjectId], state: &mut State) -> bool {
    let caller_frames = state
        .frames
        .len()
        .checked_sub(1)
        .and_then(|len| state.frames.get(..len))
        .unwrap_or_default();
    let live_roots: Vec<Value> = caller_frames
        .iter()
        .flat_map(|frame| frame.bindings.values().chain(frame.dot.iter()))
        .cloned()
        .collect();
    let live = reached_objects(&live_roots, state, ReachMode::ReadScopes);
    if objects.iter().any(|id| live.objects.contains(id)) {
        return true;
    }
    let read_only = state.heap.arena.read_only_objects.borrow();
    live.objects.iter().any(|id| {
        !read_only.contains(id)
            && state
                .heap
                .version
                .borrowed_object(id)
                .is_some_and(|object| {
                    matches!(
                        &object.data,
                        ObjectData::Widened {
                            inputs: _,
                            reachable: _,
                        } | ObjectData::Map {
                            fields: _,
                            remainder: Remainder::Unknown { inputs: _ },
                        }
                    )
                })
    })
}

/// The values path of the chart instance whose file is executing.
pub(super) fn executing_values_path(state: &State) -> Option<helm_schema_core::ValuesPath> {
    instance_values_path(state.executing_root()?, state)
}

/// The maps of other charts that an unknown program may have written, under an assumption that
/// what a call with `argument` writes would not carry.
pub(super) fn maps_assumed_elsewhere(argument: &Value, state: &mut State) -> ahash::AHashSet<u64> {
    if !state.validity.has_instance_scopes() {
        return ahash::AHashSet::new();
    }
    let scopes = validity_scopes(argument, state);
    let roots: Vec<_> = state
        .heap
        .arena
        .instance_objects
        .borrow()
        .iter()
        .filter(|(_, path)| {
            state.validity.get(path).is_some()
                && !scopes
                    .iter()
                    .all(|scope| scope == *path || scope.is_descendant_of(path))
        })
        .map(|(root, _)| root.clone())
        .collect();
    let mut values = Vec::new();
    for root in &roots {
        if let Some(object) = state.heap.version.object(root)
            && let ObjectData::Map {
                fields,
                remainder: _,
            } = &object.data
            && let Some(field) = fields.get("Values")
        {
            values.extend(super::loops::field_values(field));
        }
    }
    reached_objects(&values, state, ReachMode::ReadScopes)
        .objects
        .into_iter()
        .chain(roots)
        .map(|map| map.ordinal)
        .collect()
}

/// The chart-instance validity scopes an assumed action-free `tpl` call against `argument` may
/// write if the assumption fails.
///
/// Normally a subchart's root `$` reaches only its own instance objects, its own values subtree
/// and the shared `Release` map. References stored in any of those objects can bring another
/// instance into scope.
pub(super) fn validity_scopes(
    argument: &Value,
    state: &mut State,
) -> Vec<helm_schema_core::ValuesPath> {
    let primary = instance_values_path(argument, state)
        .or_else(|| executing_values_path(state))
        .unwrap_or_default();
    if primary.segments().next().is_none() {
        return vec![primary];
    }
    let reached = reached_objects(std::slice::from_ref(argument), state, ReachMode::ReadScopes);
    let mut scopes = BTreeSet::from([primary.clone()]);
    let read_only = state.heap.arena.read_only_objects.borrow();
    let input_paths = state.heap.arena.input_paths.borrow();
    let instance_objects = state.heap.arena.instance_objects.borrow();
    let owned =
        |path: &helm_schema_core::ValuesPath| path == &primary || path.is_descendant_of(&primary);
    scopes.extend(reached.inputs.into_iter().filter(|path| !owned(path)));
    for id in &reached.objects {
        if read_only.contains(id) {
            continue;
        }
        if let Some(path) = input_paths.get(id)
            && !owned(path)
        {
            scopes.insert(path.clone());
        }
        if let Some(path) = instance_objects.get(id)
            && !owned(path)
        {
            scopes.insert(path.clone());
        }
    }
    if scopes.iter().any(|scope| scope.segments().next().is_none()) {
        return vec![helm_schema_core::ValuesPath::default()];
    }
    scopes
        .iter()
        .filter(|scope| {
            !scopes
                .iter()
                .any(|other| *other != **scope && scope.is_descendant_of(other))
        })
        .cloned()
        .collect()
}

/// Collects the mutable objects that [`widen_instance_values`] widens for a chart instance rooted
/// at `owner` when scanning from `root`, together with whether reachability from `root` stayed
/// bounded.
fn instance_values_write_targets(
    owner: &helm_schema_core::ValuesPath,
    root: &Value,
    state: &mut State,
) -> (BTreeSet<super::ObjectId>, bool) {
    let map_target_ref = |value: &Value| {
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: _,
                    target: Some(id),
                },
            origin: _,
        }) = value.node.as_ref()
        else {
            return None;
        };
        Some(id.clone())
    };
    let release_id = state
        .frames
        .first()
        .and_then(|frame| frame.bindings.get("$"))
        .and_then(map_target_ref)
        .and_then(|root_id| {
            let object = state.heap.version.borrowed_object(&root_id)?;
            let ObjectData::Map {
                fields,
                remainder: _,
            } = &object.data
            else {
                return None;
            };
            let Field::Present(release) = fields.get("Release")? else {
                return None;
            };
            map_target_ref(release)
        });
    let in_subtree =
        |path: &helm_schema_core::ValuesPath| path == owner || path.is_descendant_of(owner);
    let mut objects = BTreeSet::new();
    let reached = reached_objects(std::slice::from_ref(root), state, ReachMode::ForWrite);
    let input_paths = state.heap.arena.input_paths.borrow();
    let instance_objects = state.heap.arena.instance_objects.borrow();
    for id in reached.objects {
        if release_id.as_ref() == Some(&id) {
            continue;
        }
        let foreign = input_paths.get(&id).is_some_and(|path| {
            !in_subtree(path) && !super::validity::path_is_shared_global_container(path)
        }) || instance_objects
            .get(&id)
            .is_some_and(|path| !in_subtree(path));
        if !foreign {
            objects.insert(id);
        }
    }
    for id in state.heap.version.store.objects() {
        if input_paths.get(&id).is_some_and(|path| {
            in_subtree(path) || super::validity::path_is_shared_global_container(path)
        }) {
            objects.insert(id);
        }
    }
    drop(input_paths);
    drop(instance_objects);
    let read_only = state.heap.arena.read_only_objects.borrow();
    let written = objects
        .into_iter()
        .filter(|id| !read_only.contains(id))
        .collect();
    (written, reached.bounded)
}

/// Widens only a subchart instance's own `.Values` subtree (and non-foreign objects reachable
/// through it, excluding shared `.Release`), keeping `Reach::Bounded` so shared `.Release` stays
/// intact for other chart instances.
pub(super) fn widen_instance_values(
    argument: &Value,
    sources: &[Value],
    mut state: State,
    lost: &'static crate::losses::Lost,
) -> Vec<State> {
    let Some(owner) =
        instance_values_path(argument, &state).filter(|path| path.segments().next().is_some())
    else {
        return opaque_call(argument, sources, state, lost);
    };
    let Some(values) = instance_values_object(argument, &state) else {
        return opaque_call(argument, sources, state, lost);
    };
    let versions = reached_versions(argument, &mut state);
    let (written, _) = instance_values_write_targets(&owner, &values, &mut state);
    let mut influences = inputs(sources, &state);
    influences.insert(owner.clone());
    let mut merged = ahash::AHashSet::new();
    for id in &written {
        if let Some(object) = state.heap.version.object(id)
            && let ObjectData::Widened {
                inputs,
                reachable: _,
            } = &object.data
            && merged.insert(Rc::as_ptr(inputs))
        {
            influences.extend(inputs.iter().cloned());
        }
    }
    let reachable = super::Reach::bounded(written.clone(), BTreeSet::from([owner]));
    let influences = Rc::new(influences);
    widen_objects(written, &influences, &reachable, &mut state);
    state
        .heap
        .widen(versions, super::Reach::empty(), Rc::clone(&influences));
    crate::losses::record_region(&influences, lost);
    vec![state]
}

/// Returns the `.Values` map stored on `argument` when `argument` is a chart-instance root (`$`).
pub(super) fn instance_values_object(argument: &Value, state: &State) -> Option<Value> {
    instance_values_path(argument, state)?;
    let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            view: _,
            target: Some(target),
        },
        origin: _,
    }) = argument.node.as_ref()
    else {
        return None;
    };
    let object = state.heap.version.borrowed_object(target)?;
    let ObjectData::Map {
        fields,
        remainder: _,
    } = &object.data
    else {
        return None;
    };
    let Field::Present(values) = fields.get("Values")? else {
        return None;
    };
    Some(values.clone())
}

fn field_is_unknown_under(field: &Field, guard: &super::guard::RuntimeGuard, depth: usize) -> bool {
    if depth == 0 {
        return false;
    }
    match field {
        Field::Unknown => true,
        Field::Absent | Field::Present(_) => false,
        Field::Select { decision, yes, no } => match guard.implies_test(decision) {
            Some(true) => field_is_unknown_under(yes, guard, depth - 1),
            Some(false) => field_is_unknown_under(no, guard, depth - 1),
            None => {
                field_is_unknown_under(yes, guard, depth - 1)
                    && field_is_unknown_under(no, guard, depth - 1)
            }
        },
    }
}

fn object_is_widened(
    id: &super::ObjectId,
    state: &State,
    guard: &super::guard::RuntimeGuard,
) -> bool {
    let Some(object) = state.heap.version.borrowed_object(id) else {
        return false;
    };
    match &object.data {
        ObjectData::Widened {
            inputs: _,
            reachable: _,
        } => true,
        ObjectData::Map { fields, remainder } => {
            super::layers::remainder_is_widened(remainder, guard)
                && fields
                    .values()
                    .all(|field| field_is_unknown_under(field, guard, 32))
        }
        ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ } => false,
    }
}

/// Returns `true` when `argument` is a chart-instance root whose own `.Values` map and every
/// mutable object that [`widen_instance_values`] would widen (including template-created objects
/// reachable from `.Values`) are already completely widened (no exact fields or concrete merge
/// layers written since widening) on every live arm of `state.active`.
pub(super) fn tpl_context_already_widened(argument: &Value, state: &mut State) -> bool {
    // Only skip recording validity atoms when `argument` is an actual chart-instance root whose
    // own `.Values` subtree is already widened. A loop-widened local `deepCopy .` must not trigger
    // `opaque_call` fallback onto the enclosing chart instance.
    let Some(owner) = instance_values_path(argument, state) else {
        return false;
    };
    let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            view: _,
            target: Some(target),
        },
        origin: _,
    }) = argument.node.as_ref()
    else {
        return false;
    };
    let guard = state.heap.arena.path_guard(&state.active);
    let scan_root = if object_is_widened(target, state, &guard) {
        argument.clone()
    } else {
        let Some(values) = instance_values_object(argument, state) else {
            return false;
        };
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: _,
                    target: Some(values_target),
                },
            origin: _,
        }) = values.node.as_ref()
        else {
            return false;
        };
        if !object_is_widened(values_target, state, &guard) {
            return false;
        }
        values
    };
    let in_subtree =
        |path: &helm_schema_core::ValuesPath| path == &owner || path.is_descendant_of(&owner);
    let input_paths = state.heap.arena.input_paths.borrow();
    let read_only = state.heap.arena.read_only_objects.borrow();
    let input_objects_widened = state.heap.version.store.objects().into_iter().all(|id| {
        if read_only.contains(&id) {
            return true;
        }
        let in_scope = input_paths.get(&id).is_some_and(|path| {
            in_subtree(path) || super::validity::path_is_shared_global_container(path)
        });
        !in_scope || object_is_widened(&id, state, &guard)
    });
    drop(read_only);
    drop(input_paths);
    if !input_objects_widened {
        return false;
    }
    let (targets, bounded) = instance_values_write_targets(&owner, &scan_root, state);
    if owner.segments().next().is_some() && !bounded {
        return false;
    }
    let guard = state.heap.arena.path_guard(&state.active);
    targets
        .iter()
        .all(|id| object_is_widened(id, state, &guard))
}

/// The values path of the chart instance whose root map is `root`.
pub(super) fn instance_values_path(
    root: &Value,
    state: &State,
) -> Option<helm_schema_core::ValuesPath> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            view: _,
            target: Some(target),
        },
        origin: _,
    }) = root.node.as_ref()
    else {
        return None;
    };
    state
        .heap
        .arena
        .instance_objects
        .borrow()
        .get(target)
        .cloned()
}

/// Frame values that are not map references now depend on everything the writer read.
fn forget_frame_scalars(state: &mut State, input_regions: &BTreeSet<helm_schema_core::ValuesPath>) {
    for frame in &mut state.frames {
        let frame = Rc::make_mut(frame);
        for value in frame.bindings.values_mut() {
            if !matches!(
                value.node.as_ref(),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Map { view: _, target: _ },
                    origin: _,
                })
            ) {
                // The value still references only what it did.
                *value = super::heap::unknown_member(
                    std::slice::from_ref(value),
                    input_regions.union(&value.inputs()).cloned().collect(),
                    lost!(flat FrameJoin),
                );
            }
        }
    }
}

/// An unknown write to every object, reading every input the heap reaches.
pub(super) fn invalidate_all(
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> Rc<BTreeSet<helm_schema_core::ValuesPath>> {
    let input_regions = Rc::new(state.heap.freeze(&Value::unknown()).reachable_inputs());
    crate::losses::record_region(&input_regions, lost);
    let condition = state.path_predicate();
    for path in input_regions.iter() {
        let validity = state.validity_reading_path(&condition, path);
        state.reads.insert(super::RuntimeRead {
            path: path.clone(),
            condition: condition.clone(),
            validity,
            coverage: super::ReadCoverage::UnknownRegion,
        });
    }
    // A template writes only `map[string]interface{}` maps; the host structs keep their fields.
    let kept = state
        .heap
        .arena
        .read_only_objects
        .borrow()
        .iter()
        .filter_map(|id| Some((id.clone(), state.heap.version.object(id)?)))
        .collect::<Vec<_>>();
    // An unknown writer can insert or delete keys as well as replace their contents.
    state.heap.unknown_write(Rc::clone(&input_regions));
    for (id, object) in kept {
        state.heap.install(id, object.as_ref().clone());
    }
    input_regions
}

pub(super) fn decode(value: &serde_json::Value, state: &mut State) -> Value {
    match value {
        serde_json::Value::Object(fields) => {
            let value = state.heap.map(Remainder::Closed);
            if let Some(id) = state.map_target(&value) {
                for (key, value) in fields {
                    let value = decode(value, state);
                    state.heap.write(&id, key, Field::Present(value));
                }
            }
            value
        }
        serde_json::Value::Array(items) => {
            let mut value =
                Value::sequence(items.iter().map(|value| decode(value, state)).collect());
            if let ValueNode::Leaf(Leaf {
                datum: Datum::Sequence(sequence),
                origin: _,
            }) = Rc::make_mut(&mut value.node)
            {
                sequence.capacity = None;
            }
            value
        }
        serde_json::Value::Null => Value::nil(),
        serde_json::Value::Bool(value) => Value::literal(GuardValue::Bool(*value)),
        serde_json::Value::String(value) => Value::string(value),
        // The Go type is exact; numeric content still lacks Go-compatible serialization.
        serde_json::Value::Number(_) => Value::scalar(super::ScalarType::Float64, None),
    }
}

pub(super) fn deep_copy(value: &Value, state: &mut State) -> Value {
    copy(value, state, &mut BTreeSet::new(), 0)
}

fn copy(
    value: &Value,
    state: &mut State,
    seen: &mut BTreeSet<super::ObjectId>,
    depth: usize,
) -> Value {
    let value = state.consumed_contents(value);
    let frozen = state.heap.freeze(&value);
    let influences = frozen.inputs();
    if depth > 32 {
        return isolated_copy(super::TypeCoverage::Unresolved, influences, state);
    }
    let copied = match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => copy_string_slice(slice, state, influences.clone()),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view,
                    target: Some(id),
                },
            origin: _,
        }) => {
            if !seen.insert(id.clone()) {
                return isolated_copy(super::TypeCoverage::Map(*view), influences, state);
            }
            if let Some(copied) = state.copy_unchanged_copy(id, *view) {
                return Value::with_influences(copied, influences, lost!(flat DeepCopy))
                    .derived(frozen, super::relationship::ValueOperation::Copy);
            }
            let Some(ObjectVersion {
                data: ObjectData::Map { fields, remainder },
                revision: _,
                multiplicity: _,
                strings: _,
            }) = state.heap.version.object(id).as_deref().cloned()
            else {
                return isolated_copy(super::TypeCoverage::Map(*view), influences, state);
            };
            let copied = fields
                .iter()
                .map(|(key, field)| (key.clone(), copy_field(field, state, seen, depth + 1)))
                .collect();
            let remainder = state.copy_remainder(&frozen, &remainder);
            let target = state.heap.allocate(
                ObjectData::Map {
                    fields: Rc::new(copied),
                    remainder,
                },
                super::Multiplicity::Singleton,
            );
            Value::leaf(Datum::Map {
                view: *view,
                target: Some(target),
            })
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => copy_sequence(sequence, state, seen, depth, influences.clone()),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Map {
                    target: None,
                    view: _,
                }
                | Datum::Slot {
                    backing: _,
                    index: _,
                }
                | Datum::Unknown(_),
            origin: _,
        }) => copy_unstructured(&value, state, &influences),
        ValueNode::Select { decision, yes, no } => {
            let mut memo = ahash::AHashMap::new();
            Value::select(
                Rc::clone(decision),
                copy_select_arm(yes, state, seen, depth + 1, &mut memo),
                copy_select_arm(no, state, seen, depth + 1, &mut memo),
            )
        }
    };
    Value::with_influences(copied, influences, lost!(flat DeepCopy))
        .derived(frozen, super::relationship::ValueOperation::Copy)
}

fn copy_select_arm(
    value: &Value,
    state: &mut State,
    seen: &BTreeSet<super::ObjectId>,
    depth: usize,
    memo: &mut ahash::AHashMap<usize, Value>,
) -> Value {
    let addr = Rc::as_ptr(&value.node).addr();
    if let Some(cached) = memo.get(&addr) {
        return cached.clone();
    }
    let copied = if depth > 32 {
        isolated_copy(
            super::TypeCoverage::Unresolved,
            state.heap.freeze(value).inputs(),
            state,
        )
    } else if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
        Value::select(
            Rc::clone(decision),
            copy_select_arm(yes, state, seen, depth + 1, memo),
            copy_select_arm(no, state, seen, depth + 1, memo),
        )
    } else {
        copy(value, state, &mut seen.clone(), depth)
    };
    memo.insert(addr, copied.clone());
    copied
}

fn copy_sequence(
    sequence: &super::InterfaceSequence,
    state: &mut State,
    seen: &BTreeSet<super::ObjectId>,
    depth: usize,
    influences: BTreeSet<ValuesPath>,
) -> Value {
    if sequence
        .storage
        .as_ref()
        .is_some_and(|storage| storage.is_bytes())
    {
        return Value::with_influences(
            Value::leaf(Datum::Sequence(sequence.clone())),
            influences,
            lost!(flat DeepCopy),
        );
    }
    if sequence.storage.is_none() {
        return Value::with_influences(Value::nil_sequence(), influences, lost!(flat DeepCopy));
    }
    let Some(items) = sequence.items() else {
        return isolated_copy(super::TypeCoverage::Sequence, influences, state);
    };
    let mut copied: Vec<_> = items
        .iter()
        .map(|value| copy(value, state, &mut seen.clone(), depth + 1))
        .collect();
    if let Some(capacity) = sequence.capacity {
        copied.resize_with(capacity, Value::nil);
    }
    Value::leaf(Datum::Sequence(super::InterfaceSequence {
        storage: Some(Rc::new(super::SequenceStorage::Interfaces {
            values: copied,
        })),
        start: 0,
        length: sequence.length,
        capacity: sequence.capacity,
    }))
}

/// An unknown value produced by `deepCopy`: it aliases no pre-existing heap object.
fn isolated_copy(
    types: super::TypeCoverage,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Value {
    let aliases = if matches!(types, super::TypeCoverage::Scalar(_)) {
        super::Reach::empty()
    } else {
        let region = state.heap.allocate(
            ObjectData::Opaque {
                reachable: super::Reach::empty(),
            },
            super::Multiplicity::Singleton,
        );
        super::Reach::objects(BTreeSet::from([region]))
    };
    Value {
        node: Rc::new(ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(super::UnknownValue { types, aliases }),
            origin: super::Origin {
                lost: Some(lost!(flat DeepCopy)),
                read: None,
                derivation: None,
                identity: None,
                influences,
            },
        })),
    }
}

fn copy_unstructured(
    value: &Value,
    state: &mut State,
    influences: &BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    if matches!(
        value.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Map {
                    target: None,
                    view: _,
                },
            origin: _,
        })
    ) {
        return state.consumed(value);
    }
    if value.identity().is_some() {
        if matches!(
            value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Map(_),
                    aliases: _
                }),
                origin: _,
            })
        ) || value
            .identity()
            .is_some_and(|path| path.segments().next().is_none())
        {
            return state
                .copy_open_map(value)
                .unwrap_or_else(|| state.heap.map(Remainder::Open));
        }
        if let Some(copy) = state.copy_open_map(value) {
            return copy;
        }
    }
    let types = match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(super::UnknownValue { types, aliases: _ }),
            origin: _,
        }) => types.clone(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Slot {
                backing: _,
                index: _,
            },
            origin: _,
        }) => super::TypeCoverage::Scalar(super::ScalarType::String),
        ValueNode::Leaf(_)
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => super::TypeCoverage::Unresolved,
    };
    isolated_copy(types, influences.clone(), state)
}

fn copy_field(
    field: &Field,
    state: &mut State,
    seen: &mut BTreeSet<super::ObjectId>,
    depth: usize,
) -> Field {
    let mut memo = ahash::AHashMap::new();
    copy_field_memo(field, state, seen, depth, &mut memo)
}

fn copy_field_memo(
    field: &Field,
    state: &mut State,
    seen: &BTreeSet<super::ObjectId>,
    depth: usize,
    memo: &mut ahash::AHashMap<usize, Field>,
) -> Field {
    match field {
        Field::Absent => Field::Absent,
        Field::Unknown => Field::Unknown,
        Field::Present(value) => Field::Present(copy(value, state, &mut seen.clone(), depth)),
        Field::Select { decision, yes, no } => {
            let yes_addr = Rc::as_ptr(yes).addr();
            let yes = if let Some(cached) = memo.get(&yes_addr) {
                cached.clone()
            } else {
                let copied = copy_field_memo(yes, state, seen, depth + 1, memo);
                memo.insert(yes_addr, copied.clone());
                copied
            };
            let no_addr = Rc::as_ptr(no).addr();
            let no = if let Some(cached) = memo.get(&no_addr) {
                cached.clone()
            } else {
                let copied = copy_field_memo(no, state, seen, depth + 1, memo);
                memo.insert(no_addr, copied.clone());
                copied
            };
            Field::select(Rc::clone(decision), yes, no)
        }
    }
}

fn string_slice(function: &str, first: &Value, state: &mut State) -> Result<Value, TransferDemand> {
    let influences = state.heap.freeze(first).inputs();
    let value = if matches!(
        first.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(_),
            origin: _
        })
    ) {
        first.clone()
    } else {
        let values = if let Some(values) = sequence_items(first, state) {
            values
        } else if first.constant() == Some(&GuardValue::Null) {
            Vec::new()
        } else if first.constant().is_some() {
            vec![first.clone()]
        } else if known_non_sequence(first, state) {
            let lost = lost!(flat StringSlice);
            let inputs = Rc::new(influences.clone());
            crate::losses::record_region(&inputs, lost);
            let backing = state.heap.allocate(
                ObjectData::Widened {
                    inputs,
                    reachable: super::heap::values_reach([first]),
                },
                super::Multiplicity::Singleton,
            );
            return Ok(Value::with_influences(
                Value::strings(backing, 1),
                influences,
                lost,
            ));
        } else {
            // `sortAlpha` sorts a `[]string` operand in place (`sprig` `strslice`), leaving
            // `[]interface{}` slices (including `.Values` and `list`) untouched.
            if function == "sortAlpha" {
                widen_string_slice_targets(first, &influences, state);
            }
            return Ok(attach_sequence_parts(
                string_slice_unknown(influences),
                std::slice::from_ref(first),
                super::relationship::SequencePartsPreservation::SubsetOrTransformed,
                state,
            ));
        };
        let capacity = values.len();
        let Some(strings) = string_members(&values, state)? else {
            return Ok(attach_sequence_parts(
                string_slice_unknown(influences),
                std::slice::from_ref(first),
                super::relationship::SequencePartsPreservation::SubsetOrTransformed,
                state,
            ));
        };
        let mut strings: Vec<_> = strings.iter().map(|text| Value::string(text)).collect();
        let length = strings.len();
        strings.resize_with(capacity, || Value::string(""));
        let backing = state
            .heap
            .allocate(ObjectData::Strings(strings), super::Multiplicity::Singleton);
        Value::with_influences(
            Value::leaf(Datum::Strings(super::StringSlice {
                backing,
                start: 0,
                length,
                capacity: Some(capacity),
            })),
            influences.clone(),
            lost!(flat StringSlice),
        )
    };
    if function == "sortAlpha" {
        sort_strings_in_place(&value, influences, state)?;
    }
    Ok(value)
}

/// Unknown `[]string` slice result: strings are immutable scalars and alias no heap objects.
fn string_slice_unknown(influences: BTreeSet<helm_schema_core::ValuesPath>) -> Value {
    Value::with_influences(
        Value::leaf(Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Sequence,
            aliases: super::Reach::empty(),
        })),
        influences,
        lost!(flat StringSlice),
    )
}

/// Widens only non-input `[]string` (or opaque/widened non-input) backing arrays that
/// `sortAlpha` can mutate in place (`sprig` `strslice`). `.Values` YAML arrays are
/// `[]interface{}` in Helm and are copied rather than mutated.
fn widen_string_slice_targets(
    first: &Value,
    influences: &BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) {
    let Reached {
        objects,
        inputs: _,
        bounded,
        undecided: _,
    } = reached_objects(std::slice::from_ref(first), state, ReachMode::ReadOnly);
    let is_string_slice_target = |id: &super::ObjectId| {
        state.heap.version.input_paths.get(id).is_none()
            && state.heap.version.object(id).is_some_and(|object| {
                matches!(
                    object.data,
                    ObjectData::Strings(_)
                        | ObjectData::Opaque { .. }
                        | ObjectData::Widened {
                            inputs: _,
                            reachable: _,
                        }
                )
            })
    };
    let targets: BTreeSet<_> = if bounded {
        objects.into_iter().filter(is_string_slice_target).collect()
    } else {
        state
            .heap
            .version
            .store
            .objects()
            .into_iter()
            .filter(is_string_slice_target)
            .collect()
    };
    if targets.is_empty() {
        return;
    }
    let influences = Rc::new(influences.clone());
    crate::losses::record_region(&influences, lost!(flat StringSlice));
    widen_objects(targets, &influences, &super::Reach::empty(), state);
}

/// Sorts a `[]string` in place, as `sortAlpha` does (`sprig` `strslice`).
fn sort_strings_in_place(
    value: &Value,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Result<(), TransferDemand> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Strings(slice),
        origin: _,
    }) = value.node.as_ref()
    else {
        return Ok(());
    };
    let storage = state.heap.version.object(&slice.backing);
    let Some(ObjectVersion {
        data: ObjectData::Strings(slots),
        revision: _,
        multiplicity: _,
        strings: _,
    }) = storage.as_deref()
    else {
        return Ok(());
    };
    let sorted = slots
        .get(slice.start..slice.start.saturating_add(slice.length))
        .map(|slots| string_members(slots, state))
        .transpose()?
        .flatten();
    let Some(mut sorted) = sorted else {
        let multiplicity = state
            .heap
            .version
            .object(&slice.backing)
            .map_or(super::Multiplicity::Summary, |object| object.multiplicity);
        let inputs = Rc::new(influences);
        crate::losses::record_region(&inputs, lost!(flat StringSlice));
        state.heap.install(
            slice.backing.clone(),
            ObjectVersion {
                revision: state.heap.arena.snapshot(),
                multiplicity,
                data: ObjectData::Widened {
                    inputs,
                    // String slots reference no object.
                    reachable: super::Reach::empty(),
                },
                strings: None,
            },
        );
        return Ok(());
    };
    sorted.sort();
    for (index, text) in sorted.iter().enumerate() {
        state
            .heap
            .write_slot(&slice.backing, slice.start + index, Value::string(text));
    }
    Ok(())
}

fn selected_member(value: &Value, state: &State) -> Value {
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => state.consumed(value),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => value.clone(),
    }
}

fn select_string_has_const(value: &Value, limit: usize) -> Option<bool> {
    let mut leaves = 0_usize;
    let mut has_const = false;
    let mut stack = vec![value];
    while let Some(current) = stack.pop() {
        match current.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                stack.push(yes);
                stack.push(no);
            }
            ValueNode::Leaf(_) => {
                leaves += 1;
                if leaves > limit {
                    return None;
                }
                if current.constant() == Some(&GuardValue::Null) || scalar_text(current).is_some() {
                    has_const = true;
                }
            }
        }
    }
    Some(has_const)
}

fn string_members(values: &[Value], state: &State) -> Result<Option<Vec<String>>, TransferDemand> {
    let mut strings = Vec::new();
    let mut first_choice = None;
    for value in values {
        let value = selected_member(value, state);
        if let ValueNode::Select {
            decision,
            yes: _,
            no: _,
        } = value.node.as_ref()
        {
            if !select_string_has_const(&value, 128).unwrap_or(false) {
                return Ok(None);
            }
            if first_choice.is_none() {
                first_choice = Some(Rc::clone(decision));
            }
            continue;
        }
        if value.constant() == Some(&GuardValue::Null) {
            continue;
        }
        let Some(text) = scalar_text(&value) else {
            return Ok(None);
        };
        if first_choice.is_none() {
            strings.push(text);
        }
    }
    if let Some(decision) = first_choice {
        return Err(TransferDemand::Choice(decision));
    }
    Ok(Some(strings))
}

pub(super) fn scalar_text(value: &Value) -> Option<String> {
    if matches!(value.constant(), Some(GuardValue::Float(_))) {
        return None;
    }
    value.constant().map(|value| match value {
        GuardValue::Null => "<nil>".to_owned(),
        GuardValue::String(text) => text.clone(),
        GuardValue::Bool(value) => value.to_string(),
        GuardValue::Int(value) => value.to_string(),
        GuardValue::Float(value) => value.clone(),
    })
}

pub(super) struct MapFields {
    pub(super) fields: BTreeMap<String, Field>,
    pub(super) remainder: Remainder,
}

pub(super) fn map_fields(value: &Value, state: &State) -> Option<MapFields> {
    let value = state.consumed_contents(value);
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _,
            },
            origin: _,
        }) => Some(MapFields {
            fields: BTreeMap::new(),
            remainder: Remainder::Closed,
        }),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(id),
                    view: _,
                },
            origin: _,
        }) => match &state.heap.version.object(id)?.data {
            ObjectData::Map { fields, remainder } => Some(MapFields {
                fields: fields
                    .iter()
                    .map(|(key, field)| (key.clone(), state.consumed_field(field)))
                    .collect(),
                remainder: remainder.clone(),
            }),
            ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ }
            | ObjectData::Widened {
                inputs: _,
                reachable: _,
            } => None,
        },
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}

pub(super) fn sequence_items(value: &Value, state: &State) -> Option<Vec<Value>> {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => Some(
            sequence
                .items()?
                .iter()
                .map(|value| state.consumed(value))
                .collect(),
        ),
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => {
            let storage = state.heap.version.object(&slice.backing)?;
            let ObjectData::Strings(slots) = &storage.data else {
                return None;
            };
            Some(
                slots
                    .get(slice.start..slice.start.checked_add(slice.length)?)?
                    .iter()
                    .map(|value| state.consumed(value))
                    .collect(),
            )
        }
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}

pub(super) fn fresh_map(
    map: MapFields,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Value {
    let MapFields { fields, remainder } = map;
    let target = state.heap.allocate(
        ObjectData::Map {
            fields: Rc::new(fields.into()),
            remainder,
        },
        super::Multiplicity::Singleton,
    );
    Value {
        node: Rc::new(ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                view: MapType::Interface,
                target: Some(target),
            },
            origin: super::Origin {
                lost: None,
                read: None,
                derivation: None,
                identity: None,
                influences,
            },
        })),
    }
}

fn select_map(function: &str, arguments: &[Value], state: &mut State) -> Value {
    let influences = inputs(arguments, state);
    let Some(first) = arguments.first() else {
        return Value::influenced(influences, lost!(flat PickOmit));
    };
    let keys = arguments
        .iter()
        .skip(1)
        .map(|value| match value.constant() {
            Some(GuardValue::String(key)) => Some(key.clone()),
            Some(
                GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_),
            )
            | None => None,
        })
        .collect::<Option<BTreeSet<_>>>();
    let Some(keys) = keys else {
        return Value::influenced(influences, lost!(flat PickOmit));
    };
    let first = state.consumed(first);
    if function == "omit" {
        let mut budget = super::work::WorkBudget::new(MAX_OMIT_WORK);
        omit(&first, &keys, &influences, state, &mut budget)
    } else {
        pick(&first, &keys, &influences, state, 0)
    }
}

/// `value` with each choice between maps that the input does not decide as one map, whose members
/// carry the choice. Both print the same text, and a member the choice leaves alone keeps its
/// source on either side.
fn with_undecided_maps_joined(
    value: &Value,
    state: &mut State,
    known: &mut ahash::AHashMap<*const ValueNode, Value>,
) -> Value {
    let ValueNode::Select { decision, yes, no } = value.node.as_ref() else {
        return value.clone();
    };
    if let Some(result) = known.get(&Rc::as_ptr(&value.node)) {
        return result.clone();
    }
    let sides = [yes, no].map(|side| with_undecided_maps_joined(side, state, known));
    let [joined_yes, joined_no] = &sides;
    let mut join = MapJoin {
        choice: value,
        decision,
        map: None,
        budget: super::work::WorkBudget::new(MAX_OMIT_WORK),
    };
    let joined = (decision.coverage != super::Coverage::Exact)
        .then(|| join.over(sides.each_ref(), state))
        .flatten()
        .filter(|_| join.map.is_some());
    let result = if let Some(joined) = joined {
        joined
    } else if Rc::ptr_eq(&joined_yes.node, &yes.node) && Rc::ptr_eq(&joined_no.node, &no.node) {
        value.clone()
    } else {
        Value::select(Rc::clone(decision), joined_yes.clone(), joined_no.clone())
    };
    known.insert(Rc::as_ptr(&value.node), result.clone());
    result
}

/// The one map an undecided choice between maps prints, made when a pair of maps needs it.
struct MapJoin<'a> {
    choice: &'a Value,
    decision: &'a Rc<super::FrozenTest>,
    map: Option<Value>,
    budget: super::work::WorkBudget,
}

impl MapJoin<'_> {
    /// The joined map where the input makes both sides maps, and the choice between them
    /// elsewhere: an edit takes maps only, while the untouched side may hold any value.
    fn over(&mut self, sides: [&Value; 2], state: &mut State) -> Option<Value> {
        if !self.budget.charge(1) {
            return None;
        }
        let [yes, no] = sides;
        for side in sides {
            if let ValueNode::Select {
                decision: kind,
                yes: _,
                no: _,
            } = side.node.as_ref()
                && kind.coverage == super::Coverage::Exact
            {
                let mut taking =
                    |taken| self.over([&yes.under(kind, taken), &no.under(kind, taken)], state);
                let (when_true, when_false) = (taking(true)?, taking(false)?);
                return Some(Value::select(Rc::clone(kind), when_true, when_false));
            }
        }
        if !self.is_map(yes)? || !self.is_map(no)? {
            return Some(Value::select(
                Rc::clone(self.decision),
                yes.clone(),
                no.clone(),
            ));
        }
        if self.map.is_none() {
            let view = state.map_view(self.choice, &mut self.budget)?;
            let influences = inputs(std::slice::from_ref(self.choice), state);
            self.map = Some(fresh_map(view, influences, state));
        }
        self.map.clone()
    }

    fn is_map(&mut self, value: &Value) -> Option<bool> {
        if !self.budget.charge(1) {
            return None;
        }
        Some(match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => self.is_map(yes)? && self.is_map(no)?,
            ValueNode::Leaf(Leaf { datum, origin: _ }) => matches!(
                datum,
                Datum::Map {
                    view: _,
                    target: Some(_),
                }
            ),
        })
    }
}

/// Steps one `omit` may take over the alternatives and written members of its operand.
const MAX_OMIT_WORK: usize = 256;

/// A shallow copy without `keys`. A choice of maps stays one map with guarded members.
fn omit(
    map: &Value,
    keys: &BTreeSet<String>,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    budget: &mut super::work::WorkBudget,
) -> Value {
    if let Some(mut view) = state.map_view(map, budget) {
        for key in keys {
            view.fields.insert(key.clone(), Field::Absent);
        }
        return fresh_map(view, influences.clone(), state);
    }
    // Alternatives whose sources a write separates stay a choice of copies; an exhausted budget
    // abstains.
    let choice = match map.node.as_ref() {
        ValueNode::Select { decision, yes, no } if budget.charge(1) => (decision, yes, no),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        }
        | ValueNode::Leaf(_) => {
            return Value::influenced(influences.clone(), lost!(flat PickOmit, Alternatives));
        }
    };
    let (decision, yes, no) = choice;
    Value::select(
        Rc::clone(decision),
        omit(yes, keys, influences, state, budget),
        omit(no, keys, influences, state, budget),
    )
}

fn pick(
    first: &Value,
    keys: &BTreeSet<String>,
    influences: &BTreeSet<ValuesPath>,
    state: &mut State,
    depth: usize,
) -> Value {
    if depth < 8
        && let ValueNode::Select { decision, yes, no } = first.node.as_ref()
    {
        return match state
            .heap
            .arena
            .path_guard(&state.active)
            .implies_test(decision)
        {
            Some(true) => pick(yes, keys, influences, state, depth + 1),
            Some(false) => pick(no, keys, influences, state, depth + 1),
            None => Value::select(
                Rc::clone(decision),
                pick(yes, keys, influences, state, depth + 1),
                pick(no, keys, influences, state, depth + 1),
            ),
        };
    }
    let first = if state.map_target(first).is_some() {
        state.consumed(first)
    } else {
        first.clone()
    };
    let frozen = state.heap.freeze(&first);
    let operation = ValueOperation::Pick(keys.clone());
    let Some(mut map) = map_fields(&first, state) else {
        return Value::influenced(influences.clone(), lost!(flat PickOmit))
            .derived(frozen, operation);
    };
    map.fields.retain(|key, _| keys.contains(key));
    for key in keys {
        if matches!(map.fields.get(key), Some(Field::Unknown))
            || !map.fields.contains_key(key) && map.remainder != Remainder::Closed
        {
            let present = state.field_presence(&first, key);
            let value = state.field(&first, key);
            map.fields.insert(
                key.clone(),
                Field::select(state.test(&present), Field::Present(value), Field::Absent),
            );
        }
    }
    map.remainder = Remainder::Closed;
    fresh_map(map, influences.clone(), state).derived(frozen, operation)
}

fn pluck(arguments: &[Value], state: &mut State) -> Value {
    let influences = inputs(arguments, state);
    let Some(GuardValue::String(key)) = arguments.first().and_then(Value::constant) else {
        for value in arguments.iter().skip(1) {
            state.record_container_read(value);
        }
        return Value::influenced(influences, lost!(flat Pluck));
    };
    let mut items = Vec::new();
    for value in arguments.iter().skip(1) {
        state.record_field_read(value, key);
        let Some(map) = map_fields(value, state) else {
            return Value::influenced(influences, lost!(flat Pluck));
        };
        match map.fields.get(key) {
            Some(Field::Present(value)) => items.push(state.consumed(value)),
            Some(Field::Absent) => {}
            None if map.remainder == Remainder::Closed => {}
            Some(
                Field::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }
                | Field::Unknown,
            )
            | None => {
                return Value::influenced(influences, lost!(flat Pluck));
            }
        }
    }
    if items.len() > 128 {
        return Value::influenced(influences, lost!(flat Pluck));
    }
    Value::sequence(items)
}

fn slice_index_arg(value: &Value) -> Option<i64> {
    match value.constant() {
        Some(GuardValue::Int(value)) => Some(*value),
        Some(GuardValue::String(value)) => {
            let digits = value
                .strip_prefix('-')
                .or_else(|| value.strip_prefix('+'))
                .unwrap_or(value);
            if digits.len() > 1 && digits.starts_with('0') {
                None
            } else {
                value.parse::<i64>().ok()
            }
        }
        Some(GuardValue::Bool(value)) => Some(i64::from(*value)),
        Some(GuardValue::Null) => Some(0),
        Some(GuardValue::Float(value)) => truncated_float(value),
        None => None,
    }
}

fn slice_fallback(first: &Value, influences: BTreeSet<ValuesPath>, state: &State) -> Value {
    let value = Value::influenced(influences, lost!(flat Slice));
    // Go reslicing can expose backing elements beyond the visible contents up to capacity.
    let Some(SequenceBounds {
        length,
        capacity: Some(capacity),
        known_capacity: _,
    }) = sequence_bounds(first, state)
    else {
        return value;
    };
    if capacity != length {
        return value;
    }
    attach_sequence_parts(
        value,
        std::slice::from_ref(first),
        super::relationship::SequencePartsPreservation::SubsetOrTransformed,
        state,
    )
}

fn slice(arguments: &[Value], state: &mut State) -> Result<Value, AbortReason> {
    let influences = inputs(arguments, state);
    let Some(first) = arguments.first() else {
        return Ok(Value::influenced(influences, lost!(flat Slice)));
    };
    if first.constant() == Some(&GuardValue::Null) {
        return Err(AbortReason::Type);
    }
    let Some(SequenceBounds {
        length,
        capacity,
        known_capacity,
    }) = sequence_bounds(first, state)
    else {
        return if known_non_sequence(first, state) {
            Err(AbortReason::Type)
        } else {
            Ok(super::heap::unknown_member(
                std::slice::from_ref(first),
                influences,
                lost!(flat Slice),
            ))
        };
    };
    if length == 0 {
        return Ok(Value::nil());
    }
    let known_capacity = capacity.unwrap_or(known_capacity.max(length));
    let mut indices = [0, length];
    for (index, value) in arguments.iter().skip(1).take(2).enumerate() {
        let Some(number) = slice_index_arg(value) else {
            return Ok(slice_fallback(first, influences, state));
        };
        let Ok(number) = usize::try_from(number) else {
            return Err(AbortReason::Type);
        };
        let Some(slot) = indices.get_mut(index) else {
            return Ok(slice_fallback(first, influences, state));
        };
        *slot = number;
    }
    let [start, end] = indices;
    if start > end || capacity.is_some_and(|capacity| end > capacity) {
        return Err(AbortReason::Type);
    }
    if end > known_capacity {
        return Ok(slice_fallback(first, influences, state));
    }
    Ok(match first.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => Value::with_influences(
            Value::leaf(Datum::Sequence(super::InterfaceSequence {
                storage: sequence.storage.clone(),
                start: sequence.start + start,
                length: end - start,
                capacity: sequence.capacity.map(|capacity| capacity - start),
            })),
            influences,
            lost!(flat Slice),
        ),
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => Value::with_influences(
            Value::leaf(Datum::Strings(super::StringSlice {
                backing: slice.backing.clone(),
                start: slice.start + start,
                length: end - start,
                capacity: slice.capacity.map(|capacity| capacity - start),
            })),
            influences,
            lost!(flat Slice),
        ),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => Value::influenced(influences, lost!(flat Slice)),
    })
}

struct MergeCall<'a> {
    sources: &'a [Value],
    all_arguments: &'a [Value],
    influences: &'a BTreeSet<ValuesPath>,
    overwrite: bool,
}

fn merge(arguments: &[Value], state: &mut State, overwrite: bool) -> Value {
    let influences = inputs(arguments, state);
    let Some((first, sources)) = arguments.split_first() else {
        return Value::influenced(influences, lost!(flat Merge));
    };
    if sources.is_empty() {
        return interface_map_view(first, state);
    }
    let destination = state.consumed(first);
    let call = MergeCall {
        sources,
        all_arguments: arguments,
        influences: &influences,
        overwrite,
    };
    let result = merge_destination(&destination, &call, state, &Rc::default(), 0);
    // The merged map is influenced by every operand, not only by its destination.
    result.with_influences(influences, lost!(flat Merge))
}

fn merge_destination(
    destination: &Value,
    call: &MergeCall<'_>,
    state: &mut State,
    guard: &super::layers::Outcomes,
    depth: usize,
) -> Value {
    if let ValueNode::Select { decision, yes, no } = destination.node.as_ref() {
        if let Some((_, taken)) = guard.iter().find(|(test, _)| Rc::ptr_eq(test, decision)) {
            return merge_destination(if *taken { yes } else { no }, call, state, guard, depth);
        }
        if same_map_structure(yes, no, 4) {
            return merge_destination(yes, call, state, guard, depth);
        }
        match state
            .heap
            .arena
            .path_guard(&state.active)
            .implies_test(decision)
        {
            Some(true) => return merge_destination(yes, call, state, guard, depth),
            Some(false) => return merge_destination(no, call, state, guard, depth),
            None => {
                let yes_nonmap = super::layers::is_known_nonmap(yes);
                let no_nonmap = super::layers::is_known_nonmap(no);
                if yes_nonmap && !no_nonmap {
                    return merge_destination(no, call, state, guard, depth);
                }
                if no_nonmap && !yes_nonmap {
                    return merge_destination(yes, call, state, guard, depth);
                }
                if depth < 4 {
                    let yes_guard = super::layers::extended(guard, decision, true);
                    let no_guard = super::layers::extended(guard, decision, false);
                    let merged_yes = merge_destination(yes, call, state, &yes_guard, depth + 1);
                    let merged_no = merge_destination(no, call, state, &no_guard, depth + 1);
                    return Value::select(Rc::clone(decision), merged_yes, merged_no);
                }
            }
        }
    }
    let nil_destination = matches!(
        destination.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _,
            },
            origin: _,
        })
    );
    if nil_destination {
        let nil_result = Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: None,
        });
        return match sources_all_nil_map(call.sources, state, guard) {
            AllNilStatus::AlwaysNil => nil_result,
            AllNilStatus::NeverNil => {
                let fresh = state.heap.map(Remainder::Closed);
                merge_sources_into_destination(&fresh, call, state, guard)
            }
            AllNilStatus::Conditional(all_nil) => {
                let fresh = state.heap.map(Remainder::Closed);
                let merged = merge_sources_into_destination(&fresh, call, state, guard);
                Value::select(all_nil, nil_result, merged)
            }
        };
    }
    merge_sources_into_destination(destination, call, state, guard)
}

enum SourceNilStatus {
    AlwaysNil,
    NeverNil,
    Aborts,
    Conditional(Rc<super::FrozenTest>),
}

enum AllNilStatus {
    AlwaysNil,
    NeverNil,
    Conditional(Rc<super::FrozenTest>),
}

/// Computes whether every merge source operand evaluates to a typed Go nil map (`target: None`).
fn sources_all_nil_map(
    sources: &[Value],
    state: &State,
    guard: &super::layers::Outcomes,
) -> AllNilStatus {
    let mut active = state.heap.arena.path_guard(&state.active);
    for (decision, taken) in guard.iter() {
        active = state.heap.arena.conjoin_edge(
            &active,
            &super::DecisionEdge {
                test: Rc::clone(decision),
                taken: *taken,
            },
        );
    }
    let mut combined = AllNilStatus::AlwaysNil;
    let mut budget = 64_usize;
    for source in sources {
        let consumed = state.consumed(source);
        let status = value_nil_map_status(&consumed, state, guard, &active, &mut budget);
        match status {
            SourceNilStatus::AlwaysNil => {}
            SourceNilStatus::NeverNil | SourceNilStatus::Aborts => {
                return AllNilStatus::NeverNil;
            }
            SourceNilStatus::Conditional(next) => {
                combined = match combined {
                    AllNilStatus::AlwaysNil => AllNilStatus::Conditional(next),
                    AllNilStatus::NeverNil => return AllNilStatus::NeverNil,
                    AllNilStatus::Conditional(prev) => {
                        let both =
                            state
                                .heap
                                .arena
                                .choose_test(prev, next, state.constant_test(false));
                        match both.constant_outcome() {
                            Some(true) => AllNilStatus::AlwaysNil,
                            Some(false) => return AllNilStatus::NeverNil,
                            None => AllNilStatus::Conditional(both),
                        }
                    }
                };
            }
        }
    }
    combined
}

fn leaf_nil_map_status(datum: &Datum, origin: &super::Origin, state: &State) -> SourceNilStatus {
    match datum {
        Datum::Map {
            target: None,
            view: _,
        } => SourceNilStatus::AlwaysNil,
        Datum::Map {
            target: Some(_),
            view: _,
        } => SourceNilStatus::NeverNil,
        Datum::Scalar {
            go_type: _,
            content: _,
        }
        | Datum::Text(_)
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Unknown(super::UnknownValue {
            types:
                super::TypeCoverage::InputNonMap
                | super::TypeCoverage::Scalar(_)
                | super::TypeCoverage::Sequence,
            aliases: _,
        }) => SourceNilStatus::Aborts,
        Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Unresolved | super::TypeCoverage::Map(_),
            aliases: _,
        }) => {
            // Direct YAML `.Values` inputs unmarshal `null` as untyped `interface{}(nil)`
            // (which aborts `merge`) and `{}` as a non-nil map, never a typed Go nil map.
            if origin.identity.is_some()
                && origin.derivation.is_none()
                && !state.heap.version.store.has_unknown_write()
            {
                SourceNilStatus::NeverNil
            } else {
                SourceNilStatus::Conditional(state.unknown_test())
            }
        }
        Datum::Slot {
            backing: _,
            index: _,
        } => SourceNilStatus::Conditional(state.unknown_test()),
    }
}

fn value_nil_map_status(
    value: &Value,
    state: &State,
    guard: &super::layers::Outcomes,
    active: &super::guard::RuntimeGuard,
    budget: &mut usize,
) -> SourceNilStatus {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf { datum, origin }) => leaf_nil_map_status(datum, origin, state),
        ValueNode::Select { decision, yes, no } => {
            if let Some((_, taken)) = guard.iter().find(|(test, _)| Rc::ptr_eq(test, decision)) {
                return value_nil_map_status(
                    if *taken { yes } else { no },
                    state,
                    guard,
                    active,
                    budget,
                );
            }
            if let Some(taken) = decision
                .constant_outcome()
                .or_else(|| active.implies_test(decision))
            {
                return value_nil_map_status(
                    if taken { yes } else { no },
                    state,
                    guard,
                    active,
                    budget,
                );
            }
            let Some(next) = budget.checked_sub(1) else {
                return SourceNilStatus::Conditional(state.unknown_test());
            };
            *budget = next;
            let yes_guard = super::layers::extended(guard, decision, true);
            let yes_active = state.heap.arena.conjoin_edge(
                active,
                &super::DecisionEdge {
                    test: Rc::clone(decision),
                    taken: true,
                },
            );
            let no_guard = super::layers::extended(guard, decision, false);
            let no_active = state.heap.arena.conjoin_edge(
                active,
                &super::DecisionEdge {
                    test: Rc::clone(decision),
                    taken: false,
                },
            );
            let yes_status = value_nil_map_status(yes, state, &yes_guard, &yes_active, budget);
            let no_status = value_nil_map_status(no, state, &no_guard, &no_active, budget);
            match (yes_status, no_status) {
                (SourceNilStatus::Aborts, other) | (other, SourceNilStatus::Aborts) => other,
                (SourceNilStatus::AlwaysNil, SourceNilStatus::AlwaysNil) => {
                    SourceNilStatus::AlwaysNil
                }
                (SourceNilStatus::NeverNil, SourceNilStatus::NeverNil) => SourceNilStatus::NeverNil,
                (yes_status, no_status) => {
                    let status_test = |status| match status {
                        SourceNilStatus::AlwaysNil => state.constant_test(true),
                        SourceNilStatus::NeverNil | SourceNilStatus::Aborts => {
                            state.constant_test(false)
                        }
                        SourceNilStatus::Conditional(test) => test,
                    };
                    let chosen = state.heap.arena.choose_test(
                        Rc::clone(decision),
                        status_test(yes_status),
                        status_test(no_status),
                    );
                    match chosen.constant_outcome() {
                        Some(true) => SourceNilStatus::AlwaysNil,
                        Some(false) => SourceNilStatus::NeverNil,
                        None => SourceNilStatus::Conditional(chosen),
                    }
                }
            }
        }
    }
}

fn merge_sources_into_destination(
    destination: &Value,
    call: &MergeCall<'_>,
    state: &mut State,
    guard: &super::layers::Outcomes,
) -> Value {
    let (destination, target) = if let Some(target) = state.map_target(destination) {
        (destination.clone(), target)
    } else if let Some((materialized, target)) = materialize_merge_destination(destination, state) {
        (materialized, target)
    } else {
        // Mergo writes only the destination, but nested source maps alias into the result.
        let lost = lost!(flat Merge);
        let aliases =
            widen_merge_target(destination, call.sources, call.all_arguments, state, lost);
        return Value::with_influences(
            Value::leaf(Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Unresolved,
                aliases,
            })),
            call.influences.clone(),
            lost,
        );
    };
    for source in call.sources {
        let consumed_source = state.consumed(source);
        // Self-merge (`merge $d $d` / `mergeOverwrite $d $d`) is a no-op in mergo.
        if is_same_map_target(&consumed_source, &target, state) {
            continue;
        }
        // A source sharing the destination's object would be walked while it changes.
        if value_mentions_target(&consumed_source, &target, state)
            || !state.merge_into(&target, &consumed_source, call.overwrite, 0, guard)
        {
            // Mergo writes only the destination; nested source maps still alias into it.
            let mut combined = call.all_arguments.to_vec();
            combined.push(destination.clone());
            let _ = widen_merge_target(
                &destination,
                call.sources,
                &combined,
                state,
                lost!(flat Merge),
            );
            break;
        }
    }
    interface_map_view(&destination, state)
}

fn same_map_structure(left: &Value, right: &Value, depth: usize) -> bool {
    if Rc::ptr_eq(&left.node, &right.node) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match (left.node.as_ref(), right.node.as_ref()) {
        (
            ValueNode::Leaf(Leaf {
                datum: left_datum,
                origin: left_origin,
            }),
            ValueNode::Leaf(Leaf {
                datum: right_datum,
                origin: right_origin,
            }),
        ) => {
            left_datum == right_datum
                && left_origin.identity == right_origin.identity
                && left_origin.derivation == right_origin.derivation
        }
        (
            ValueNode::Select {
                decision: left_decision,
                yes: left_yes,
                no: left_no,
            },
            ValueNode::Select {
                decision: right_decision,
                yes: right_yes,
                no: right_no,
            },
        ) => {
            Rc::ptr_eq(left_decision, right_decision)
                && same_map_structure(left_yes, right_yes, depth - 1)
                && same_map_structure(left_no, right_no, depth - 1)
        }
        _ => false,
    }
}

fn materialize_merge_destination(
    destination: &Value,
    state: &mut State,
) -> Option<(Value, super::ObjectId)> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Unknown(super::UnknownValue { types, aliases }),
        origin,
    }) = destination.node.as_ref()
    else {
        return None;
    };
    if !matches!(
        types,
        super::TypeCoverage::Unresolved | super::TypeCoverage::Map(_)
    ) {
        return None;
    }
    if let Some(path) = &origin.identity {
        let target = state.input_object(path);
        return Some((
            Value::leaf(Datum::Map {
                view: MapType::Interface,
                target: Some(target.clone()),
            }),
            target,
        ));
    }
    if aliases.is_empty() {
        let remainder = if origin.influences.is_empty() {
            Remainder::Open
        } else {
            super::layers::unknown_members(
                &Rc::new(origin.influences.clone()),
                &super::Reach::empty(),
            )
        };
        let fresh = state.heap.map(remainder);
        let target = state.map_target(&fresh)?;
        return Some((fresh, target));
    }
    None
}

fn is_same_map_target(value: &Value, target: &super::ObjectId, state: &mut State) -> bool {
    if state
        .map_target(value)
        .is_some_and(|source_id| source_id == *target)
    {
        return true;
    }
    matches!(
        value.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Unresolved | super::TypeCoverage::Map(_),
                aliases: _,
            }),
            origin,
        }) if origin
            .identity
            .as_ref()
            .is_some_and(|path| state.heap.version.input_paths.get(target) == Some(path))
    )
}

fn value_mentions_target(value: &Value, target: &super::ObjectId, state: &mut State) -> bool {
    let mut pending = vec![state.consumed(value)];
    let mut steps = 0usize;
    while let Some(current) = pending.pop() {
        if steps >= 64 {
            return true;
        }
        steps += 1;
        match current.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                pending.push(yes.clone());
                pending.push(no.clone());
            }
            ValueNode::Leaf(_) => {
                if state
                    .map_target(&current)
                    .is_some_and(|object| object == *target)
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn widen_operands(
    arguments: &[Value],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) {
    widen_targets(arguments, arguments, state, lost);
}

/// Widens only the first operand (mergo's destination) when a merge cannot split further,
/// unioning nested source aliases into the destination's and result's reach.
pub(super) fn widen_merge_destination(
    arguments: &[Value],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> Value {
    let influences = inputs(arguments, state);
    let Some((first, sources)) = arguments.split_first() else {
        return Value::influenced(influences, lost);
    };
    let aliases = widen_merge_target(first, sources, arguments, state, lost);
    Value::with_influences(
        Value::leaf(Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Unresolved,
            aliases,
        })),
        influences,
        lost,
    )
}

/// Widens only `destination`, recording nested `sources` aliases in both the widened destination's
/// reach and the returned alias reach (mergo shares nested source maps with the destination).
fn widen_merge_target(
    destination: &Value,
    sources: &[Value],
    all_arguments: &[Value],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> super::Reach {
    let mut source_aliases = super::Reach::empty();
    for source in sources {
        source_aliases = source_aliases.union(&member_aliases(source, state));
    }
    let reached = reached_objects(
        std::slice::from_ref(destination),
        state,
        ReachMode::ForWrite,
    );
    let owners = Vec::from_iter(executing_values_path(state));
    let moved = MovedStrings::of(&reached, all_arguments, state);
    write_reached_with_extra(
        reached,
        all_arguments,
        &source_aliases,
        &owners,
        state,
        lost,
    );
    moved.state(state);
    member_aliases(destination, state).union(&source_aliases)
}

/// Widens only the bounded objects and input prefixes a single unknown map entry may alias,
/// leaving its enclosing map and sibling keys untouched. Returns `false` if expanding those
/// aliases hits an unbounded reach.
pub(super) fn widen_key_aliases(
    reach: &super::ReachSet,
    source: &Value,
    state: &mut State,
    lost: &'static crate::losses::Lost,
) -> bool {
    if reach.objects.is_empty() && reach.inputs.is_empty() {
        return true;
    }
    let mut seed = Vec::with_capacity(reach.objects.len() + reach.inputs.len());
    for object in &reach.objects {
        seed.push(Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: Some(object.clone()),
        }));
    }
    for prefix in &reach.inputs {
        if prefix.segments().next().is_none() {
            return false;
        }
        seed.push(Value::input(prefix.clone()));
    }
    let reached = reached_objects(&seed, state, ReachMode::ForWrite);
    if !reached.bounded {
        return false;
    }
    let source_reach = reached_objects(std::slice::from_ref(source), state, ReachMode::ReadOnly);
    let extra_reachable = if source_reach.bounded {
        super::Reach::bounded(
            source_reach.objects.into_iter().collect(),
            source_reach.inputs,
        )
    } else {
        super::Reach::Top
    };
    let owners = Vec::from_iter(executing_values_path(state));
    let moved = MovedStrings::of(&reached, std::slice::from_ref(source), state);
    write_reached_with_extra(
        reached,
        std::slice::from_ref(source),
        &extra_reachable,
        &owners,
        state,
        lost,
    );
    moved.state(state);
    true
}

/// `set` or `unset` on a receiver only its reach is known of.
fn move_strings(
    targets: &[Value],
    sources: &[Value],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) {
    let reached = reached_objects(targets, state, ReachMode::ForWrite);
    let owners = Vec::from_iter(executing_values_path(state));
    let mut moved = MovedStrings::of(&reached, sources, state);
    moved.strings = moved
        .strings
        .map(|strings| strings.with_entry_key(sources.get(1)));
    write_reached(reached, sources, &owners, state, lost);
    moved.state(state);
}

/// What holds of the strings in the maps a write reaches where the writer only moves strings of
/// its operands, as `set` and the merges do.
struct MovedStrings {
    maps: Vec<super::ObjectId>,
    strings: Option<super::string_contents::StringContents>,
}

impl MovedStrings {
    fn of(reached: &Reached, sources: &[Value], state: &State) -> Self {
        let read_only = state.heap.arena.read_only_objects.borrow();
        let maps: Vec<_> = reached
            .objects
            .iter()
            .filter(|map| !read_only.contains(map))
            .cloned()
            .collect();
        let strings = (reached.bounded && maps.len() <= 8)
            .then(|| {
                maps.iter()
                    .map(|map| {
                        Value::leaf(Datum::Map {
                            view: MapType::Interface,
                            target: Some(map.clone()),
                        })
                    })
                    .chain(sources.iter().cloned())
                    .map(|held| super::string_contents::StringContents::of(&held, state))
                    .reduce(|held, added| held?.and(&added?, &state.heap.arena.predicate_memo))
                    .flatten()
            })
            .flatten();
        Self { maps, strings }
    }

    /// States it of the maps the write left unknown.
    fn state(self, state: &mut State) {
        let Self { maps, strings } = self;
        let Some(strings) = strings else {
            return;
        };
        for map in maps {
            let strings = super::string_contents::StringContents {
                read_at: state.heap.version.id,
                ..strings.clone()
            };
            state.heap.state_strings(&map, strings);
        }
    }
}

/// Widens the objects reachable from `targets`; their unknown contents depend on every input
/// of `sources`.
fn widen_targets(
    targets: &[Value],
    sources: &[Value],
    state: &mut State,
    lost: &'static crate::losses::Lost,
) {
    unknown_write(targets, sources, state, lost);
}

/// Replaces each object by an unknown one depending on `influences`, recording the read.
pub(super) fn widen_objects(
    objects: BTreeSet<super::ObjectId>,
    influences: &Rc<BTreeSet<helm_schema_core::ValuesPath>>,
    reachable: &super::Reach,
    state: &mut State,
) {
    if !objects.is_empty() {
        state.heap.arena.layered.set(true);
        state
            .heap
            .widen(objects, reachable.clone(), Rc::clone(influences));
    }
    if influences.is_empty() {
        return;
    }
    let condition = state.path_predicate();
    for path in influences.iter() {
        let validity = state.validity_reading_path(&condition, path);
        state.reads.insert(super::RuntimeRead {
            path: path.clone(),
            condition: condition.clone(),
            validity,
            coverage: super::ReadCoverage::UnknownRegion,
        });
    }
}

/// `get` of a key only the inputs decide: any member of the map, or the empty string.
fn unknown_entry(
    input: &TransferInput<'_>,
    lost: &'static crate::losses::Lost,
    state: &State,
) -> Value {
    let member = Value::influenced(input.influences.clone(), lost);
    match super::string_contents::StringContents::of(&input.first, state) {
        Some(strings) => Rc::new(strings).describe(member, &state.heap),
        None => member,
    }
}

/// A value of which only what holds of its strings is known, and that it references nothing.
pub(super) fn known_by_its_strings(
    strings: &Rc<super::string_contents::StringContents>,
    influences: BTreeSet<ValuesPath>,
    lost: &'static crate::losses::Lost,
    state: &State,
) -> Value {
    strings.describe(
        Value::with_influences(
            Value::leaf(Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Unresolved,
                aliases: super::Reach::empty(),
            })),
            influences,
            lost,
        ),
        &state.heap,
    )
}

/// The text `encoder` prints of a value of which only what holds of its strings is known.
pub(super) fn encoded_strings(
    encoder: &str,
    strings: &Rc<super::string_contents::StringContents>,
    influences: BTreeSet<ValuesPath>,
    lost: &'static crate::losses::Lost,
    state: &mut State,
) -> Option<Value> {
    let printed = known_by_its_strings(strings, influences.clone(), lost, state);
    transfer_serialize(
        TransferInput {
            function: encoder,
            arguments: std::slice::from_ref(&printed),
            influences,
            first: printed.clone(),
            last: printed.clone(),
        },
        state,
    )
    .ok()
}

/// The objects and input subtrees a member of `collection` may reference on the current path.
pub(super) fn member_aliases(collection: &Value, state: &mut State) -> super::Reach {
    let Reached {
        objects,
        inputs,
        bounded,
        undecided: _,
    } = reached_objects(std::slice::from_ref(collection), state, ReachMode::ReadOnly);
    if bounded {
        super::Reach::bounded(objects.into_iter().collect(), inputs)
    } else {
        super::Reach::Top
    }
}

/// What a reachability query needs from the heap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReachMode {
    /// Collects a bounded set without mutating heap state.
    ReadOnly,
    /// Also records the open decisions a writer may need to split on.
    ProbeWrite,
    /// Collects all named regions for validity, even when some references are unknown.
    ReadScopes,
    /// Allocates each reached input prefix's object so a writer widens the subtree.
    ForWrite,
}

impl ReachMode {
    fn requires_bounded(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ProbeWrite)
    }
}

/// What a writer's argument reaches on the current path.
struct Reached {
    objects: ahash::AHashSet<super::ObjectId>,
    /// Input subtrees reached without necessarily having an allocated object yet.
    inputs: BTreeSet<helm_schema_core::ValuesPath>,
    /// False when an unknown part may reference objects nothing records.
    bounded: bool,
    /// The decisions the path leaves open that select a reached reference.
    undecided: Vec<Rc<super::FrozenTest>>,
}

enum ReachItem {
    Value(Value),
    Object(super::ObjectId),
    Aliases(*const super::ReachSet),
}

struct AliasCursor {
    set: Rc<super::ReachSet>,
    last: Option<super::ObjectId>,
}

impl AliasCursor {
    // The stack visits the highest ID first.
    // Other groups can reach an object before this set resumes.
    fn next(&mut self, reach: &Reached) -> Option<super::ObjectId> {
        let mut ids = self.set.objects.range(..=self.last.take()?).rev();
        let id = ids.find(|id| !reach.objects.contains(*id))?;
        self.last = ids.next().cloned();
        Some(id.clone())
    }
}

#[derive(Default)]
struct ReachPending {
    items: Vec<ReachItem>,
    inputs: Vec<ValuesPath>,
    aliases: ahash::AHashMap<*const super::ReachSet, AliasCursor>,
}

impl ReachPending {
    fn enqueue_aliases(&mut self, aliases: &super::Reach, mode: ReachMode) -> bool {
        use std::collections::hash_map::Entry;

        let super::Reach::Bounded(set) = aliases else {
            return false;
        };
        let key = Rc::as_ptr(set);
        match self.aliases.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(AliasCursor {
                    set: Rc::clone(set),
                    last: set.objects.last().cloned(),
                });
            }
            // A probe observes the first open decision in stack order.
            // A later reference moves the remaining objects ahead of other work.
            Entry::Occupied(_) if mode != ReachMode::ProbeWrite => return true,
            Entry::Occupied(_) => {}
        }
        self.items.push(ReachItem::Aliases(key));
        self.inputs.extend(set.inputs.iter().cloned());
        true
    }
}

impl Extend<Value> for ReachPending {
    fn extend<T: IntoIterator<Item = Value>>(&mut self, values: T) {
        self.items.extend(values.into_iter().map(ReachItem::Value));
    }
}

/// Read-only view of state, path guard, and traversal mode while walking reachable objects.
struct ReachContext<'a> {
    state: &'a State,
    guard: &'a super::guard::RuntimeGuard,
    mode: ReachMode,
}

/// The objects and input subtrees `targets` may reach on the current path through known fields,
/// slots, merge layers, the references unknown contents keep and the input maps beneath reached
/// input subtrees.
fn reached_objects(targets: &[Value], state: &mut State, mode: ReachMode) -> Reached {
    let guard = state.heap.arena.path_guard(&state.active);
    let mut reach = Reached {
        objects: ahash::AHashSet::new(),
        inputs: BTreeSet::new(),
        bounded: true,
        undecided: Vec::new(),
    };
    let mut pending = ReachPending::default();
    pending.extend(targets.iter().cloned());
    let mut expanded_inputs: BTreeSet<helm_schema_core::ValuesPath> = BTreeSet::new();
    let mut expanded_choices = ahash::AHashMap::new();
    while !pending.items.is_empty() || !pending.inputs.is_empty() {
        let context = ReachContext {
            state,
            guard: &guard,
            mode,
        };
        if !drain_pending_values(&context, &mut reach, &mut pending, &mut expanded_choices) {
            return reach;
        }
        while let Some(prefix) = pending.inputs.pop() {
            let Some(found) =
                next_input_prefix_objects(&prefix, state, mode, &mut expanded_inputs, &mut reach)
            else {
                return reach;
            };
            let context = ReachContext {
                state,
                guard: &guard,
                mode,
            };
            for target in &found {
                expand_reached_object(target, &context, &mut reach, &mut pending);
                if mode.requires_bounded() && !reach.bounded {
                    return reach;
                }
            }
        }
    }
    reach
}

fn drain_pending_values(
    context: &ReachContext<'_>,
    reach: &mut Reached,
    pending: &mut ReachPending,
    expanded_choices: &mut ahash::AHashMap<*const ValueNode, Rc<ValueNode>>,
) -> bool {
    let mut targets = Vec::new();
    let mut inputs = Vec::new();
    while let Some(item) = pending.items.pop() {
        let value = match item {
            ReachItem::Value(value) => value,
            ReachItem::Aliases(key) => {
                if let Some(cursor) = pending.aliases.get_mut(&key)
                    && let Some(id) = cursor.next(reach)
                {
                    if cursor.last.is_some() {
                        pending.items.push(ReachItem::Aliases(key));
                    }
                    pending.items.push(ReachItem::Object(id));
                }
                continue;
            }
            ReachItem::Object(target) => {
                expand_reached_object(&target, context, reach, pending);
                if context.mode.requires_bounded() && !reach.bounded {
                    return false;
                }
                continue;
            }
        };
        // A choice the path decides holds only its own arm; a choice between different
        // references leaves what is reached open.
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            // A shared choice has the same reachable arms under this traversal's guard.
            if expanded_choices
                .insert(Rc::as_ptr(&value.node), Rc::clone(&value.node))
                .is_some()
            {
                continue;
            }
            match context.guard.implies_test(decision) {
                Some(true) => pending.extend([yes.clone()]),
                Some(false) => pending.extend([no.clone()]),
                None => {
                    if context.mode == ReachMode::ProbeWrite
                        && !Rc::ptr_eq(&yes.node, &no.node)
                        && super::heap::values_reach([yes]) != super::heap::values_reach([no])
                    {
                        reach.undecide(decision);
                    }
                    pending.extend([yes.clone(), no.clone()]);
                }
            }
            continue;
        }
        if let ValueNode::Leaf(super::Leaf {
            datum: super::Datum::Unknown(super::UnknownValue { types, aliases }),
            origin: _,
        }) = value.node.as_ref()
            && !matches!(types, super::TypeCoverage::Scalar(_))
            && matches!(aliases, super::Reach::Bounded(_))
        {
            pending.enqueue_aliases(aliases, context.mode);
            continue;
        }
        let bounded = super::heap::value_references(&value, pending, &mut targets, &mut inputs);
        if reach.bounded && !bounded {
            // The first unbounded producer of each reach, for attributing genuine Top.
            tracing::debug!(target: "helm_schema_ir::top_reach", node = ?value.node, "unbounded value");
        }
        reach.bounded &= bounded;
        if context.mode.requires_bounded() && !reach.bounded {
            return false;
        }
        pending.inputs.append(&mut inputs);
        for target in targets.drain(..) {
            expand_reached_object(&target, context, reach, pending);
            if context.mode.requires_bounded() && !reach.bounded {
                return false;
            }
        }
    }
    true
}

fn collect_input_prefix_objects(
    prefix: &helm_schema_core::ValuesPath,
    state: &mut State,
    mode: ReachMode,
) -> Vec<super::ObjectId> {
    let mut found = Vec::new();
    let input_objects = state.heap.arena.input_objects.borrow();
    let mut collect = |object_id: &super::ObjectId| {
        if !state.heap.version.has_allocated_object(object_id) {
            return;
        }
        if mode != ReachMode::ForWrite
            && state
                .heap
                .version
                .borrowed_object(object_id)
                .is_some_and(|object| {
                    matches!(
                        &object.data,
                        ObjectData::Map {
                            fields,
                            remainder: Remainder::Input,
                        } if fields.is_empty()
                    )
                })
        {
            return;
        }
        found.push(object_id.clone());
    };
    if let Some(backing) = input_objects.get(prefix) {
        collect(&backing.object);
    }
    let mut first_child = prefix.clone();
    first_child.push("\0");
    for (_, backing) in input_objects
        .range(first_child..)
        .take_while(|(candidate, _)| candidate.is_descendant_of(prefix))
    {
        collect(&backing.object);
    }
    drop(input_objects);
    if mode == ReachMode::ForWrite {
        found.push(state.input_object(prefix));
    }
    found
}

fn next_input_prefix_objects(
    prefix: &helm_schema_core::ValuesPath,
    state: &mut State,
    mode: ReachMode,
    expanded_inputs: &mut BTreeSet<helm_schema_core::ValuesPath>,
    reach: &mut Reached,
) -> Option<Vec<super::ObjectId>> {
    if prefix.segments().next().is_none() {
        reach.bounded = false;
        return (!mode.requires_bounded()).then(Vec::new);
    }
    if super::heap::prefix_covered(expanded_inputs, prefix) {
        return Some(Vec::new());
    }
    expanded_inputs.insert(prefix.clone());
    reach.inputs.insert(prefix.clone());
    if mode.requires_bounded() && reach.inputs.len() > 16 {
        let Some(minimized) = super::heap::minimal_prefixes(std::mem::take(&mut reach.inputs))
        else {
            reach.bounded = false;
            return None;
        };
        reach.inputs = minimized;
    }
    Some(collect_input_prefix_objects(prefix, state, mode))
}

fn expand_reached_object(
    target: &super::ObjectId,
    context: &ReachContext<'_>,
    reach: &mut Reached,
    pending: &mut ReachPending,
) {
    if !reach.objects.insert(target.clone()) {
        return;
    }
    let Some(object) = context.state.heap.version.borrowed_object(target) else {
        return;
    };
    let bounded = reach_object(target, &object.data, context, reach, pending);
    if reach.bounded && !bounded {
        tracing::debug!(target: "helm_schema_ir::top_reach", ?target, data = ?object.data, "unbounded object");
    }
    reach.bounded &= bounded;
}

/// The objects a field's values may reference.
pub(super) fn field_reach(field: &Field) -> super::Reach {
    match field {
        Field::Absent | Field::Unknown => return super::Reach::empty(),
        Field::Present(value) => return super::heap::values_reach([value]),
        Field::Select { .. } => {}
    }
    let mut values = Vec::new();
    let mut pending = vec![field];
    let mut seen = ahash::AHashSet::new();
    while let Some(field) = pending.pop() {
        if !seen.insert(std::ptr::from_ref(field)) {
            continue;
        }
        match field {
            Field::Absent | Field::Unknown => {}
            Field::Present(value) => values.push(value),
            Field::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes.as_ref(), no.as_ref()]),
        }
    }
    super::heap::values_reach(values)
}

impl Reached {
    fn undecide(&mut self, decision: &Rc<super::FrozenTest>) {
        if !self.undecided.iter().any(|known| known.id == decision.id) {
            self.undecided.push(Rc::clone(decision));
        }
    }
}

/// Queues what one object reaches; false when an unknown part may reference unnamed objects.
fn reach_object(
    target: &super::ObjectId,
    data: &ObjectData,
    context: &ReachContext<'_>,
    reach: &mut Reached,
    pending: &mut ReachPending,
) -> bool {
    let ReachContext { state, guard, mode } = *context;
    let children = || {
        state
            .allocated_children(target)
            .into_iter()
            .filter_map(|(_, child)| {
                (!reach.objects.contains(&child)).then_some(ReachItem::Object(child))
            })
    };
    match data {
        ObjectData::Map { fields, remainder } => {
            let mut bounded = true;
            match remainder {
                // The input maps already allocated beneath an input map are its members.
                Remainder::Input => {
                    if mode != ReachMode::ForWrite
                        && let Some(path) = state.heap.version.input_paths.get(target)
                        && path.segments().next().is_some()
                    {
                        pending.inputs.push(path.clone());
                    } else {
                        pending.items.extend(children());
                    }
                }
                // Unwritten keys of a layered map may alias what its layers reach.
                Remainder::Layered(layers) => {
                    bounded = pending.enqueue_aliases(layers.aliases(), mode);
                    pending.items.extend(children());
                }
                Remainder::Unknown { inputs: _ } => {
                    bounded = false;
                    pending.items.extend(children());
                }
                Remainder::Closed
                | Remainder::Open
                | Remainder::Decoded {
                    decoder: _,
                    source: _,
                } => {}
            }
            let mut select_fields: Vec<&Field> = Vec::new();
            let mut has_select = false;
            for field in fields.values().rev() {
                match field {
                    Field::Absent | Field::Unknown => {}
                    Field::Present(value) if !has_select || mode != ReachMode::ProbeWrite => {
                        pending.items.push(ReachItem::Value(value.clone()));
                    }
                    Field::Present(_) | Field::Select { .. } => {
                        has_select = true;
                        select_fields.push(field);
                    }
                }
            }
            if !select_fields.is_empty() {
                reach_select_fields(select_fields, guard, mode, reach, pending);
            }
            bounded
        }
        ObjectData::Strings(slots) => {
            pending.extend(slots.iter().cloned());
            true
        }
        ObjectData::Opaque { reachable } => pending.enqueue_aliases(reachable, mode),
        // Unknown contents keep the references they may hold.
        ObjectData::Widened {
            inputs: _,
            reachable,
        } => {
            pending.items.extend(children());
            pending.enqueue_aliases(reachable, mode)
        }
    }
}

fn reach_select_fields(
    mut select_fields: Vec<&Field>,
    guard: &super::guard::RuntimeGuard,
    mode: ReachMode,
    reach: &mut Reached,
    pending: &mut ReachPending,
) {
    select_fields.reverse();
    let mut seen = ahash::AHashSet::new();
    while let Some(field) = select_fields.pop() {
        if !seen.insert(std::ptr::from_ref(field)) {
            continue;
        }
        match field {
            Field::Absent | Field::Unknown => {}
            Field::Present(value) => pending.extend([value.clone()]),
            // A member the path selects holds only its own arm.
            Field::Select { decision, yes, no } => match guard.implies_test(decision) {
                Some(true) => select_fields.push(yes.as_ref()),
                Some(false) => select_fields.push(no.as_ref()),
                None => {
                    if mode == ReachMode::ProbeWrite
                        && !Rc::ptr_eq(yes, no)
                        && field_reach(yes) != field_reach(no)
                    {
                        reach.undecide(decision);
                    }
                    select_fields.extend([yes.as_ref(), no.as_ref()]);
                }
            },
        }
    }
}

fn known_non_sequence(value: &Value, state: &State) -> bool {
    use super::kinds::GoType;
    match state.heap.freeze(value).go_type() {
        GoType::Nil
        | GoType::Bool
        | GoType::String
        | GoType::Int
        | GoType::Int64
        | GoType::Uint64
        | GoType::Float64
        | GoType::Map => true,
        GoType::Slice | GoType::Unknown => false,
    }
}

fn unknown_decoded_from(
    decoder: Decoder,
    function: &str,
    source: &super::FrozenValue,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Value {
    let remainder = || Remainder::Decoded {
        decoder,
        source: Rc::new(source.clone()),
    };
    if function == "fromYaml" {
        let map = state.heap.map(remainder());
        return Value::with_influences(map, influences, lost!(flat Decode));
    }
    if function == "fromJson" {
        let nil = Value::with_influences(
            Value::leaf(Datum::Map {
                view: MapType::Interface,
                target: None,
            }),
            influences.clone(),
            lost!(flat Decode),
        );
        let map =
            Value::with_influences(state.heap.map(remainder()), influences, lost!(flat Decode));
        let decision = state.heap.arena.decision(
            helm_schema_core::Predicate::False,
            helm_schema_core::Predicate::False,
            super::Coverage::Partial,
        );
        return Value::select(decision, nil, map);
    }
    unknown_decoded(function, influences, state)
}

pub(super) fn unknown_decoded(
    function: &str,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Value {
    if function == "fromYaml" {
        return Value::with_influences(
            state.heap.map(Remainder::Open),
            influences,
            lost!(flat Decode),
        );
    }
    if function == "fromJson" {
        let nil = Value::with_influences(
            Value::leaf(Datum::Map {
                view: MapType::Interface,
                target: None,
            }),
            influences.clone(),
            lost!(flat Decode),
        );
        let map = Value::with_influences(
            state.heap.map(Remainder::Open),
            influences,
            lost!(flat Decode),
        );
        let decision = state.heap.arena.decision(
            helm_schema_core::Predicate::False,
            helm_schema_core::Predicate::False,
            super::Coverage::Partial,
        );
        return Value::select(decision, nil, map);
    }
    let region = state.heap.allocate(
        ObjectData::Opaque {
            reachable: super::Reach::empty(),
        },
        super::Multiplicity::Singleton,
    );
    Value {
        node: Rc::new(ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(super::UnknownValue {
                types: if matches!(function, "fromJsonArray" | "fromYamlArray") {
                    super::TypeCoverage::Sequence
                } else {
                    super::TypeCoverage::Unresolved
                },
                aliases: super::Reach::objects(BTreeSet::from([region])),
            }),
            origin: super::Origin {
                lost: Some(lost!(flat Decode)),
                read: None,
                derivation: None,
                identity: None,
                influences,
            },
        })),
    }
}

fn split_map(function: &str, arguments: &[Value], state: &mut State) -> Value {
    let influences = inputs(arguments, state);
    let unknown =
        |state: &mut State| string_map(BTreeMap::new(), Remainder::Open, influences.clone(), state);
    let count = if function == "splitn" {
        let Some(GuardValue::Int(count)) = arguments.get(1).and_then(Value::constant) else {
            return unknown(state);
        };
        if *count == 0 {
            return string_map(BTreeMap::new(), Remainder::Closed, influences, state);
        }
        if *count < 0 {
            None
        } else {
            let Ok(count) = usize::try_from(*count) else {
                return unknown(state);
            };
            Some(count)
        }
    } else {
        None
    };
    let separator = arguments
        .first()
        .and_then(Value::constant)
        .and_then(|value| match value {
            GuardValue::String(text) => Some(text.as_str()),
            GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_) => {
                None
            }
        });
    let text_value = arguments.last();
    let text = text_value
        .and_then(Value::constant)
        .and_then(|value| match value {
            GuardValue::String(text) => Some(text.as_str()),
            GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_) => {
                None
            }
        });
    if count == Some(1)
        && (text.is_some_and(|text| !text.is_empty())
            || separator.is_some_and(|separator| !separator.is_empty()))
        && let Some(text) = text_value
    {
        return string_map(
            BTreeMap::from([("_0".to_owned(), Field::Present(text.clone()))]),
            Remainder::Closed,
            influences,
            state,
        );
    }
    if let (Some(separator), None, Some(subject)) = (
        separator.filter(|separator| !separator.is_empty()),
        text,
        text_value,
    ) {
        // Every split of a string by a nonempty separator has a first part: the text before it.
        let first = Value::scalar(super::ScalarType::String, None)
            .with_influences(influences.clone(), lost!(flat Split))
            .derived(
                state.heap.freeze(subject),
                super::relationship::ValueOperation::Text(super::relationship::TextTransform::Cut(
                    separator.to_owned(),
                )),
            );
        // The other pieces are strings: they reference no object.
        return string_map(
            BTreeMap::from([("_0".to_owned(), Field::Present(first))]),
            super::layers::unknown_members(&Rc::new(influences.clone()), &super::Reach::empty()),
            influences,
            state,
        );
    }
    let (Some(separator), Some(text)) = (separator, text) else {
        return unknown(state);
    };
    let fields = split_parts(text, separator, count)
        .into_iter()
        .enumerate()
        .map(|(index, text)| (format!("_{index}"), Field::Present(Value::string(&text))))
        .collect();
    string_map(fields, Remainder::Closed, influences, state)
}

fn string_map(
    fields: BTreeMap<String, Field>,
    remainder: Remainder,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
    state: &mut State,
) -> Value {
    let target = state.heap.allocate(
        ObjectData::Map {
            fields: Rc::new(fields.into()),
            remainder,
        },
        super::Multiplicity::Singleton,
    );
    Value::with_influences(
        Value::leaf(Datum::Map {
            view: MapType::String,
            target: Some(target),
        }),
        influences,
        lost!(flat StringSlice),
    )
}

fn split_parts(text: &str, separator: &str, limit: Option<usize>) -> Vec<String> {
    if let Some(0) = limit {
        return Vec::new();
    }
    if separator.is_empty() {
        let mut parts = Vec::new();
        for (offset, character) in text.char_indices() {
            if limit.is_some_and(|limit| parts.len() + 1 == limit) {
                parts.push(text.get(offset..).unwrap_or_default().to_owned());
                break;
            }
            parts.push(character.to_string());
        }
        parts
    } else if let Some(limit) = limit {
        text.splitn(limit, separator).map(str::to_owned).collect()
    } else {
        text.split(separator).map(str::to_owned).collect()
    }
}

fn keys_with_length(length: &Value, state: &mut State, remaining: &mut usize) -> Value {
    if *remaining == 0 {
        return Value::unknown();
    }
    *remaining -= 1;
    match length.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            keys_with_length(yes, state, remaining),
            keys_with_length(no, state, remaining),
        ),
        ValueNode::Leaf(_) => {
            let Some(GuardValue::Int(length)) = length.constant() else {
                return Value::unknown();
            };
            let Ok(length) = usize::try_from(*length) else {
                return Value::unknown();
            };
            if length > 128 {
                return Value::unknown();
            }
            // Go map iteration does not establish an order for the returned keys.
            let slots = vec![Value::scalar(super::ScalarType::String, None); length];
            let backing = state
                .heap
                .allocate(ObjectData::Strings(slots), super::Multiplicity::Singleton);
            Value::strings(backing, length)
        }
    }
}

fn truncated_float(value: &str) -> Option<i64> {
    let number = value.parse::<f64>().ok()?;
    if !number.is_finite() || number.abs() > 9_007_199_254_740_991.0 {
        return None;
    }
    format!("{:.0}", number.trunc()).parse().ok()
}

fn copy_string_slice(
    slice: &super::StringSlice,
    state: &mut State,
    influences: BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    let storage = state.heap.version.object(&slice.backing);
    let Some(ObjectVersion {
        data: ObjectData::Strings(slots),
        revision: _,
        multiplicity: _,
        strings: _,
    }) = storage.as_deref()
    else {
        let lost = lost!(flat DeepCopy);
        let inputs = Rc::new(influences.clone());
        crate::losses::record_region(&inputs, lost);
        let backing = state.heap.allocate(
            ObjectData::Widened {
                inputs,
                // String slots reference no object.
                reachable: super::Reach::empty(),
            },
            super::Multiplicity::Singleton,
        );
        return Value::with_influences(
            Value::leaf(Datum::Strings(super::StringSlice {
                backing,
                start: 0,
                length: slice.length,
                capacity: slice.capacity,
            })),
            influences,
            lost,
        );
    };
    let Some(visible) = slots.get(slice.start..slice.start.saturating_add(slice.length)) else {
        return isolated_copy(super::TypeCoverage::Sequence, influences, state);
    };
    let mut slots = visible.to_vec();
    if let Some(capacity) = slice.capacity {
        slots.resize_with(capacity, || Value::string(""));
    }
    let backing = state
        .heap
        .allocate(ObjectData::Strings(slots), super::Multiplicity::Singleton);
    Value::leaf(Datum::Strings(super::StringSlice {
        backing,
        start: 0,
        length: slice.length,
        capacity: slice.capacity,
    }))
}

struct SequenceBounds {
    length: usize,
    capacity: Option<usize>,
    known_capacity: usize,
}

fn sequence_bounds(value: &Value, state: &State) -> Option<SequenceBounds> {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => Some(SequenceBounds {
            length: sequence.length,
            capacity: sequence.capacity,
            known_capacity: sequence
                .storage
                .as_ref()
                .map_or(0, |storage| storage.len().saturating_sub(sequence.start)),
        }),
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => Some(SequenceBounds {
            length: slice.length,
            capacity: slice.capacity,
            known_capacity: state
                .heap
                .version
                .object(&slice.backing)
                .and_then(|object| match &object.data {
                    ObjectData::Strings(slots) => Some(slots.len().saturating_sub(slice.start)),
                    ObjectData::Map {
                        fields: _,
                        remainder: _,
                    }
                    | ObjectData::Opaque { reachable: _ }
                    | ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    } => None,
                })
                .unwrap_or(0),
        }),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}

fn interface_map_view(first: &Value, state: &mut State) -> Value {
    let view = match first.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Map { view: _, target },
            origin: _,
        }) => Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: target.clone(),
        }),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => state.map_target(first).map_or_else(
            || first.clone(),
            |target| {
                Value::leaf(Datum::Map {
                    view: MapType::Interface,
                    target: Some(target),
                })
            },
        ),
    };
    Value::with_influences(view, state.heap.freeze(first).inputs(), lost!(flat Merge))
}

#[cfg(test)]
#[path = "../tests/runtime_alias_queue.rs"]
mod tests;
