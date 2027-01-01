//! The merged member table and its projection onto the layers (`value/merged.rs`).

use std::cell::OnceCell;
use std::collections::BTreeSet;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{Guard, Predicate, PredicateKind, ValuesPath};
use serde_json::{Value as Json, json};
use test_util::prelude::sim_assert_eq;

use super::{
    CLASSES, Classes, KeyOutcome, MemberClass, MemberTable, MergeContext, MergeInput, MergedMember,
};
use crate::analysis_db::IrAnalysisDb;
use crate::value::tests::execute_document;

/// The merged member of the first serialized merge in `source`.
fn merged_member(source: &str) -> eyre::Result<std::rc::Rc<MergedMember>> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(source, Some("templates/test.yaml"), &db);
    execution
        .sites()
        .filter(|site| site.rendered())
        .find_map(|site| {
            execution
                .relationships(site.value(), &[], 1024)
                .known
                .into_iter()
                .filter_map(|arm| arm.destination().ok())
                .find_map(|arm| arm.merged)
        })
        .ok_or_eyre("no merged payload")
}

/// What the merged map holds at a key whose layers hold `classes`, as a readable outcome.
fn outcome(member: &MergedMember, classes: &[(&str, MemberClass)]) -> eyre::Result<String> {
    let table = member.table().ok_or_eyre("no table")?;
    let wanted = member
        .layers
        .iter()
        .map(|layer| {
            classes
                .iter()
                .find(|(path, _)| layer.path == ValuesPath::parse(path))
                .map_or(MemberClass::Absent, |(_, class)| *class)
        })
        .collect::<Vec<_>>();
    let index = table
        .tuples
        .iter()
        .position(|tuple| *tuple == wanted)
        .ok_or_eyre("no tuple")?;
    let [outcomes] = table.outcomes.as_slice() else {
        eyre::bail!("one context expected");
    };
    Ok(match outcomes.get(index).ok_or_eyre("no outcome")? {
        KeyOutcome::Input(layer) => member
            .layers
            .get(*layer)
            .map(|layer| layer.path.encode())
            .ok_or_eyre("no layer")?,
        KeyOutcome::Absent => "absent".to_owned(),
        KeyOutcome::Deep => "deep".to_owned(),
        KeyOutcome::Unknown => "unknown".to_owned(),
    })
}

/// Law 1: the table read from the interpreter's member tree. Each row is a Helm 4.2.3 document
/// (cells in `transfer/merge-facts-receipts/`).
#[test]
fn the_member_table_follows_mergo() -> eyre::Result<()> {
    use MemberClass::{EmptyList, EmptyMap, EmptyString, List, Map, Null, Scalar, String, Zero};
    let sink = indoc::indoc! {"

        metadata:
          annotations: {{ toYaml $m | nindent 4 }}
    "};
    let overwrite = merged_member(&format!(
        "{{{{- $m := mergeOverwrite (dict) .Values.g .Values.r }}}}{sink}"
    ))?;
    for (cell, classes, want) in [
        ("a5", vec![("g", List)], "g"),
        ("a11", vec![("g", List), ("r", Null)], "r"),
        ("a7", vec![("g", Map), ("r", Map)], "deep"),
        ("a10", vec![("g", Map), ("r", String)], "r"),
        ("a8", vec![("g", List), ("r", String)], "r"),
    ] {
        sim_assert_eq!(have: outcome(&overwrite, &classes)?, want: want, "{cell}");
    }
    let merge = merged_member(&format!(
        "{{{{- $m := merge (dict) .Values.top .Values.low }}}}{sink}"
    ))?;
    for (cell, classes, want) in [
        ("b6", vec![("top", Null), ("low", List)], "low"),
        ("b2", vec![("low", List)], "low"),
        ("d1", vec![("top", Null)], "absent"),
        ("b19", vec![("top", Null), ("low", Null)], "absent"),
        ("b7", vec![("top", EmptyString), ("low", String)], "low"),
        ("b9", vec![("top", Zero), ("low", String)], "low"),
        ("b10", vec![("top", Zero), ("low", String)], "low"),
        ("b8", vec![("top", EmptyList), ("low", String)], "low"),
        ("b11", vec![("top", EmptyMap), ("low", String)], "low"),
        ("b12", vec![("top", EmptyList)], "top"),
        ("b14", vec![("top", EmptyMap), ("low", Map)], "deep"),
        ("b4", vec![("top", String), ("low", List)], "top"),
        ("b15", vec![("top", Map), ("low", String)], "top"),
        ("b3", vec![("top", Scalar), ("low", Null)], "top"),
    ] {
        sim_assert_eq!(have: outcome(&merge, &classes)?, want: want, "{cell}");
    }
    Ok(())
}

#[test]
fn merged_range_distinguishes_a_missing_entry_from_a_quoted_null() -> eyre::Result<()> {
    let source = indoc::indoc! {r"
        {{- $m := merge (dict) .Values.a .Values.b }}
        metadata:
          annotations: {{ toYaml $m | nindent 4 }}
    "};
    let merge = merged_member(source)?;
    let overwrite = merged_member(&source.replace("merge ", "mergeOverwrite "))?;
    let inputs = json!({"a": {"os": "old"}, "b": {"os": null}});
    sim_assert_eq!(have: evaluate(&merge.nil_at_entry().may, &inputs)?, want: false);
    sim_assert_eq!(have: evaluate(&overwrite.nil_at_entry().may, &inputs)?, want: true);
    let only_null = json!({"a": {}, "b": {"os": null}});
    sim_assert_eq!(have: evaluate(&overwrite.nil_at_entry().must, &only_null)?, want: true);
    sim_assert_eq!(have: evaluate(&merge.nil_at_entry().may, &only_null)?, want: false);
    Ok(())
}

/// A deterministic xorshift generator, so the property law replays exactly.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(bound).unwrap_or(1)).unwrap_or(0)
    }
}

/// One value of `class`; `None` for absence.
fn representative(class: MemberClass, rng: &mut Rng) -> Option<Json> {
    let pick = rng.below(2) == 0;
    Some(match class {
        MemberClass::Absent => return None,
        MemberClass::Null => Json::Null,
        MemberClass::EmptyString => json!(""),
        MemberClass::String => json!("s"),
        MemberClass::Zero => {
            if pick {
                json!(0)
            } else {
                json!(false)
            }
        }
        MemberClass::Scalar => {
            if pick {
                json!(7)
            } else {
                json!(true)
            }
        }
        MemberClass::EmptyList => json!([]),
        MemberClass::List => json!([1]),
        MemberClass::EmptyMap => json!({}),
        MemberClass::Map => json!({"m": 1}),
    })
}

fn class_of(value: Option<&Json>) -> MemberClass {
    match value {
        None => MemberClass::Absent,
        Some(Json::Null) => MemberClass::Null,
        Some(Json::String(text)) if text.is_empty() => MemberClass::EmptyString,
        Some(Json::String(_)) => MemberClass::String,
        Some(Json::Bool(false)) => MemberClass::Zero,
        Some(Json::Number(number)) if number.as_f64() == Some(0.0) => MemberClass::Zero,
        Some(Json::Bool(true) | Json::Number(_)) => MemberClass::Scalar,
        Some(Json::Array(items)) if items.is_empty() => MemberClass::EmptyList,
        Some(Json::Array(_)) => MemberClass::List,
        Some(Json::Object(fields)) if fields.is_empty() => MemberClass::EmptyMap,
        Some(Json::Object(_)) => MemberClass::Map,
    }
}

/// The truth of a projected predicate on a values document.
fn evaluate(predicate: &Predicate, document: &Json) -> eyre::Result<bool> {
    let at = |path: &ValuesPath| document.get(path.encode());
    Ok(match predicate.kind() {
        PredicateKind::True => true,
        PredicateKind::False => false,
        PredicateKind::Not(inner) => !evaluate(inner, document)?,
        PredicateKind::And(terms) => {
            let mut all = true;
            for term in terms {
                all &= evaluate(term, document)?;
            }
            all
        }
        PredicateKind::Or(terms) => {
            let mut any = false;
            for term in terms {
                any |= evaluate(term, document)?;
            }
            any
        }
        PredicateKind::Guard(Guard::TypeIs { path, schema_type }) if schema_type == "object" => {
            at(path).is_some_and(Json::is_object)
        }
        PredicateKind::Guard(Guard::MatchesValue { path, pattern }) => match at(path) {
            Some(value) => pattern.matches(value).ok_or_eyre("undecided pattern")?,
            None => false,
        },
        PredicateKind::Guard(_) | PredicateKind::Approximate { .. } => {
            eyre::bail!("unexpected atom in a projection: {predicate:?}")
        }
    })
}

/// A merged member over layers `l0..` whose table is `outcomes`, in one context.
fn synthetic(width: usize, outcomes: Vec<KeyOutcome>) -> MergedMember {
    let tuples = (0..outcomes.len())
        .map(|tuple| {
            let mut rest = tuple;
            (0..width)
                .map(|_| {
                    let class = CLASSES.get(rest % CLASSES.len()).copied();
                    rest /= CLASSES.len();
                    class.unwrap_or(MemberClass::Absent)
                })
                .collect()
        })
        .collect();
    let member = MergedMember {
        member: crate::value::Value::invalid(),
        layers: (0..width)
            .map(|index| MergeInput {
                path: ValuesPath::parse(&format!("l{index}")),
                selection: Predicate::False,
                leaf: true,
            })
            .collect(),
        pristine: true,
        contexts: Some(vec![MergeContext {
            taken: Vec::new(),
            must: Predicate::True,
            may: Predicate::True,
        }]),
        table: OnceCell::new(),
    };
    let _set = member.table.set(Some(MemberTable {
        tuples,
        outcomes: vec![outcomes],
    }));
    member
}

/// Random layer maps over `keys`: absent, a non-map, or a map of random members.
fn random_layers(width: usize, keys: &[&str], rng: &mut Rng) -> Vec<Option<Json>> {
    (0..width)
        .map(|_| match rng.below(5) {
            0 => None,
            1 => Some(json!("s")),
            _ => Some(Json::Object(
                keys.iter()
                    .filter_map(|key| {
                        let class = *CLASSES.get(rng.below(CLASSES.len()))?;
                        Some(((*key).to_owned(), representative(class, rng)?))
                    })
                    .collect(),
            )),
        })
        .collect()
}

fn member_at<'v>(layer: Option<&'v Json>, key: &str) -> Option<&'v Json> {
    layer.and_then(|layer| layer.get(key))
}

/// Whether the merged member at each key some layer holds has its class in `classes`, with the
/// table's deep merges and unknown members realized at random.
fn key_facts(
    outcomes: &[KeyOutcome],
    layers: &[Option<Json>],
    keys: &[&str],
    classes: Classes,
    rng: &mut Rng,
) -> eyre::Result<BTreeSet<bool>> {
    let mut held = BTreeSet::new();
    for key in keys {
        if layers
            .iter()
            .all(|layer| member_at(layer.as_ref(), key).is_none())
        {
            continue;
        }
        let tuple = layers.iter().rev().fold(0, |index, layer| {
            let class = class_of(member_at(layer.as_ref(), key));
            index * CLASSES.len()
                + CLASSES
                    .iter()
                    .position(|known| *known == class)
                    .unwrap_or(0)
        });
        let merged = match outcomes.get(tuple).ok_or_eyre("tuple")? {
            KeyOutcome::Input(layer) => layers
                .get(*layer)
                .and_then(|layer| member_at(layer.as_ref(), key))
                .cloned(),
            KeyOutcome::Absent => None,
            KeyOutcome::Deep if rng.below(2) == 0 => Some(json!({})),
            KeyOutcome::Deep => Some(json!({"d": 1})),
            KeyOutcome::Unknown => {
                let class = *CLASSES.get(rng.below(CLASSES.len())).ok_or_eyre("class")?;
                representative(class, rng)
            }
        };
        held.insert(classes.contains(class_of(merged.as_ref())));
    }
    Ok(held)
}

/// Law 9: on random tables and random layer maps, `must` implies the fact computed key by key,
/// and the fact implies `may`, for `some` and `every`.
#[test]
fn projected_bounds_enclose_the_fact_on_every_document() -> eyre::Result<()> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let keys = ["a", "b", "c"];
    for (width, tables) in [(1, 60), (2, 60), (3, 6)] {
        // Documents where a lower bound held and where an upper bound failed: neither is vacuous.
        let mut decided = [0_usize; 2];
        for index in 0..tables {
            let outcomes = (0..10_usize.pow(u32::try_from(width)?))
                .map(|_| match rng.below(6) {
                    0 => KeyOutcome::Absent,
                    1 => KeyOutcome::Deep,
                    2 => KeyOutcome::Unknown,
                    _ => KeyOutcome::Input(rng.below(width)),
                })
                .collect::<Vec<_>>();
            let member = synthetic(width, outcomes.clone());
            let classes = Classes(u16::try_from(rng.below(1 << 10))?);
            let (changed, retained) = keys.split_at(index % keys.len());
            let edited = changed.iter().map(|key| (*key).to_owned()).collect();
            let some = member.some(&edited, |member| member.is_in(classes));
            let every = member.every(&edited, |member| member.is_in(classes));
            for _ in 0..40 {
                let layers = random_layers(width, &keys, &mut rng);
                let document = Json::Object(
                    layers
                        .iter()
                        .enumerate()
                        .filter_map(|(index, layer)| Some((format!("l{index}"), layer.clone()?)))
                        .collect(),
                );
                let held = key_facts(&outcomes, &layers, retained, classes, &mut rng)?;
                let (any_holds, all_hold) = (held.contains(&true), !held.contains(&false));
                let context = format!(
                    "width={width} classes={classes:?} omitted={edited:?} document={document}"
                );
                if evaluate(&some.must, &document)? {
                    sim_assert_eq!(have: any_holds, want: true, "some.must: {context}");
                    decided[0] += 1;
                }
                if !evaluate(&some.may, &document)? {
                    decided[1] += 1;
                }
                if any_holds {
                    sim_assert_eq!(have: evaluate(&some.may, &document)?, want: true, "some.may: {context}");
                }
                if evaluate(&every.must, &document)? {
                    sim_assert_eq!(have: all_hold, want: true, "every.must: {context}");
                }
                if all_hold {
                    sim_assert_eq!(have: evaluate(&every.may, &document)?, want: true, "every.may: {context}");
                }
            }
        }
        sim_assert_eq!(have: decided.map(|count| count > 0), want: [true, true], "width={width}");
    }
    Ok(())
}

/// The lower bound is not vacuous: a member that decides the fact alone gives a term that needs
/// nothing of the other layer, and one that a later layer can shadow needs that layer's members
/// to keep the fact (design §4.1).
#[test]
fn a_deciding_member_needs_nothing_of_the_other_layer() -> eyre::Result<()> {
    let member = merged_member(indoc::indoc! {r"
        {{- $m := mergeOverwrite (dict) .Values.g .Values.r }}
        metadata:
          annotations: {{ toYaml $m | nindent 4 }}
    "})?;
    let bad = member.some(&BTreeSet::new(), |member| {
        member.is_in(Classes::STRING_OR_NULL.complement())
    });
    for (document, want) in [
        (json!({"g": {"foo": "x"}, "r": {"bar": [1]}}), true),
        (json!({"g": {"foo": [1]}}), true),
        (json!({"g": {"foo": [1]}, "r": {"foo": "x"}}), false),
        (json!({"g": {"foo": [1]}, "r": {"bar": "x"}}), false),
    ] {
        sim_assert_eq!(have: evaluate(&bad.must, &document)?, want: want, "{document}");
    }
    Ok(())
}

/// Past the full-table cap (`width = 4`), `some` still proves a single layer that decides the
/// merged member regardless of every other layer and leaves shadowed layers unknown.
#[test]
fn capped_member_tree_keeps_unconditional_layer_bounds() -> eyre::Result<()> {
    let overwrite = merged_member(indoc::indoc! {r"
        {{- $m := mergeOverwrite (dict) .Values.a .Values.b .Values.c .Values.d }}
        metadata:
          annotations: {{ toYaml $m | nindent 4 }}
    "})?;
    sim_assert_eq!(have: overwrite.table().is_none(), want: true, "width 4 exceeds table cap");
    let bad = overwrite.some(&BTreeSet::from(["removed".to_owned()]), |member| {
        member.is_in(Classes::STRING_OR_NULL.complement())
    });
    for (document, want) in [
        (json!({"d": {"removed": [1]}}), false),
        (json!({"d": {"k": [1]}}), true),
        (json!({"a": {"k": "ok"}, "d": {"k": [1]}}), true),
        (json!({"a": {"k": [1]}, "d": {"k": "ok"}}), false),
        (json!({}), false),
    ] {
        sim_assert_eq!(have: evaluate(&bad.must, &document)?, want: want, "{document}");
    }
    Ok(())
}
