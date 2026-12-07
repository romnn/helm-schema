//! The `helm lint` gate: a constraint a lint document fails is conditioned
//! on the presence of the paths that document lacks, or withdrawn.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{ConditionalGuard, GuardValue, ValuePattern, ValuesPath};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use tracing_subscriber::prelude::*;

use super::condition_encoding::build_condition_clauses;
use crate::condition_encoding::{
    AbsenceDefaults, ConditionPolarity, HELM_TRUTHY_DEFINITION_NAME, helm_truthy_definition_schema,
};
use crate::emission_report::{LintDocument, LintOutcome, LintWithdrawal};
use crate::schema_node::SchemaNode;
use crate::uncoalesced_root::{GuardEncoding, UncoalescedRootGate};

/// The values roots dependency charts own and their composed defaults.
struct Dependencies<'a> {
    roots: &'a BTreeSet<Vec<String>>,
    refill: &'a Value,
}

const NO_DEPENDENCIES: Dependencies<'static> = Dependencies {
    roots: &BTreeSet::new(),
    refill: &Value::Null,
};

struct ValidatorBuilds {
    count: Arc<AtomicUsize>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ValidatorBuilds {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attributes.metadata().name() == "constraint_validator" {
            self.count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Empty and absent anchors provide no instances to judge, even when the floor
/// projection differs from the original condition.
#[test]
fn anchors_without_instances_do_not_build_validators() -> eyre::Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(ValidatorBuilds {
        count: Arc::clone(&count),
    });
    tracing::subscriber::with_default(subscriber, || -> eyre::Result<()> {
        // A positive control ensures the subscriber sees actual compilation attempts.
        judge(
            &json!({}),
            &json!({}),
            &[],
            &[],
            json!(true),
            ConditionPolarity::Widen,
            &NO_DEPENDENCIES,
        )?;
        sim_assert_eq!(have: count.swap(0, Ordering::Relaxed), want: 1);
        for (values, anchor) in [
            (json!({"members": {}}), vec!["members", "*"]),
            (json!({"members": []}), vec!["members", "*"]),
            (json!({}), vec!["members", "*"]),
            (json!({}), vec!["members"]),
        ] {
            for guards in [
                vec![],
                vec![ConditionalGuard::Truthy {
                    path: ValuesPath::parse("members.*.enabled"),
                }],
            ] {
                let (document, relaxed) = judge(
                    &values,
                    &values,
                    &anchor,
                    &guards,
                    json!(true),
                    ConditionPolarity::Widen,
                    &NO_DEPENDENCIES,
                )?;
                eyre::ensure!(document.is_some(), "an unjudged constraint was withdrawn");
                sim_assert_eq!(have: relaxed, want: vec![]);
                sim_assert_eq!(have: count.load(Ordering::Relaxed), want: 0);
            }
        }
        Ok(())
    })
}

/// Runs the gate on `if guards then then_schema`, anchored at `anchor`, and
/// returns the kept constraint, placed at its anchor, as a validatable
/// document with the records.
fn judge(
    root: &Value,
    coalesced: &Value,
    anchor: &[&str],
    guards: &[ConditionalGuard],
    then_schema: Value,
    polarity: ConditionPolarity,
    dependencies: &Dependencies<'_>,
) -> eyre::Result<(Option<Value>, Vec<LintWithdrawal>)> {
    let known = BTreeSet::new();
    let constraint = Constraint {
        anchor,
        guards,
        then_schema,
        polarity,
    };
    judge_beside(root, coalesced, constraint, dependencies, &known)
}

struct Constraint<'a> {
    anchor: &'a [&'a str],
    guards: &'a [ConditionalGuard],
    then_schema: Value,
    polarity: ConditionPolarity,
}

/// [`judge`] with members whose collision winners differ in the lint documents.
fn judge_beside(
    root: &Value,
    coalesced: &Value,
    Constraint {
        anchor,
        guards,
        then_schema,
        polarity,
    }: Constraint<'_>,
    dependencies: &Dependencies<'_>,
    unknown: &BTreeSet<Vec<String>>,
) -> eyre::Result<(Option<Value>, Vec<LintWithdrawal>)> {
    let definitions = BTreeMap::new();
    let anchor = anchor
        .iter()
        .map(|segment| (*segment).to_string())
        .collect::<Vec<_>>();
    let values_yaml_doc = serde_yaml::to_value(coalesced)?;
    let dependency_refill = serde_yaml::to_value(dependencies.refill)?;
    let absent = serde_yaml::Value::Null;
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &dependency_refill,
        dependency_roots: dependencies.roots,
    };
    let condition = SchemaNode::all_of(build_condition_clauses(
        guards,
        &anchor,
        &values_yaml_doc,
        absence,
        polarity,
    ));
    let mut gate =
        UncoalescedRootGate::new(Some(root), coalesced, &definitions).with_unknown(unknown);
    let kept = gate.lint_safe_then(
        &anchor,
        &helm_schema_core::GuardConjunction::from(guards.to_vec()),
        &condition,
        then_schema,
        GuardEncoding {
            values_yaml_doc: &values_yaml_doc,
            absence,
            polarity,
        },
    );
    let document = kept.map(|then_schema| {
        let mut constraint = json!({
            "if": condition.into_value(),
            "then": then_schema,
        });
        for segment in anchor.iter().rev() {
            constraint = if segment == "*" {
                json!({ "additionalProperties": constraint })
            } else {
                json!({ "properties": { segment.as_str(): constraint } })
            };
        }
        json!({
            "definitions": { HELM_TRUTHY_DEFINITION_NAME: helm_truthy_definition_schema() },
            "allOf": [constraint],
        })
    });
    Ok((document, gate.into_relaxed()))
}

/// `paths.true` holds differing collision winners, so the known part of the physical lint
/// document omits it. A constraint that types it and requires a sibling that document lacks
/// fails lint under every winner. Lint acceptance is undecidable there, so the gate withdraws it.
#[test]
fn a_constraint_overlapping_an_unknown_member_is_withdrawn() -> eyre::Result<()> {
    let unknown = BTreeSet::from([vec!["paths".to_owned(), "true".to_owned()]]);
    let (document, _) = judge_beside(
        &json!({ "paths": {} }),
        &json!({ "paths": { "sibling": "x" } }),
        Constraint {
            anchor: &["paths"],
            guards: &[],
            then_schema: json!({
                "properties": { "true": { "type": "string" } },
                "required": ["sibling"],
            }),
            polarity: ConditionPolarity::Narrow,
        },
        &NO_DEPENDENCIES,
        &unknown,
    )?;
    let validator = document
        .as_ref()
        .map(jsonschema::validator_for)
        .transpose()?;
    for winner in [json!("a"), json!(7)] {
        let lint = json!({ "paths": { "true": winner } });
        let accepts = validator
            .as_ref()
            .is_none_or(|validator| validator.is_valid(&lint));
        sim_assert_eq!(have: accepts, want: true, "{winner}");
    }
    Ok(())
}

/// Root `kid: {}`, dependency default `kid.p: true`: every override that
/// switches `kid.p` on also supplies it, so the clause's type check must
/// survive; only its presence requirement is lost.
#[test]
fn a_floor_failure_keeps_the_checks_behind_presence() -> eyre::Result<()> {
    let (document, relaxed) = judge(
        &json!({ "kid": {} }),
        &json!({ "kid": { "p": true } }),
        &[],
        &[ConditionalGuard::Truthy {
            path: ValuesPath::parse("kid.p"),
        }],
        json!({ "properties": { "kid": {
            "required": ["p"],
            "properties": { "p": { "enum": [true, "on"] } },
        } } }),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("the constraint was withdrawn")?;
    let validator = jsonschema::validator_for(&document)?;
    assert!(
        validator.is_valid(&json!({ "kid": {} })),
        "the lint floor passes"
    );
    assert!(validator.is_valid(&json!({ "kid": { "p": true } })));
    assert!(
        !validator.is_valid(&json!({ "kid": { "p": "yes" } })),
        "a supplied value is still checked"
    );
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid.p")],
        outcome: LintOutcome::Conditioned,
    }]);
    Ok(())
}

/// Root `kid: {enabled: false, p: null}`, dependency default `p: 80`, and a
/// clause "if enabled, `p` has no key". `helm lint -f {kid: {enabled: true}}`
/// keeps the root's present null, which coalescing deletes, so the clause
/// must be relaxed although neither the root as written (not enabled) nor
/// a null-free floor fails it.
#[test]
fn a_root_null_the_lint_document_keeps_decides() -> eyre::Result<()> {
    let (document, relaxed) = judge(
        &json!({ "kid": { "enabled": false, "p": null } }),
        &json!({ "kid": { "enabled": false } }),
        &[],
        &[
            ConditionalGuard::Truthy {
                path: ValuesPath::parse("kid.enabled"),
            },
            ConditionalGuard::HasKey {
                path: ValuesPath::parse("kid"),
                key: "p".to_string(),
            },
        ],
        json!(false),
        ConditionPolarity::Narrow,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("the constraint was withdrawn")?;
    let validator = jsonschema::validator_for(&document)?;
    assert!(
        validator.is_valid(&json!({ "kid": { "enabled": true, "p": null } })),
        "`helm lint -f {{kid: {{enabled: true}}}}` passes"
    );
    assert!(
        !validator.is_valid(&json!({ "kid": { "enabled": true, "p": 1 } })),
        "a supplied `p` still aborts the render"
    );
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid.p")],
        outcome: LintOutcome::Conditioned,
    }]);
    Ok(())
}

/// Root `kid: {enabled: false}`; the dependency supplies `tls: {deploy:
/// false, paths: /ping, port: 8080}`, and a clause "if `kid.enabled` and
/// `tls.paths` is not empty, `tls.port` is a present integer" (a Service
/// port). `helm lint -f {kid: {enabled: true, tls: {deploy: true}}}` validates
/// an override-created `tls` table without `port`, which `helm template`
/// renders because the dependency default supplies it (Helm v4.2.3). The
/// floor itself lacks `tls`, so only the table an override creates exposes
/// the failure.
#[test]
fn an_override_created_table_decides_a_nested_requirement() -> eyre::Result<()> {
    let (document, relaxed) = judge(
        &json!({ "kid": { "enabled": false } }),
        &json!({ "kid": {
            "enabled": false,
            "tls": { "deploy": false, "paths": "/ping", "port": 8080 },
        } }),
        &[],
        &[
            ConditionalGuard::Truthy {
                path: ValuesPath::parse("kid.enabled"),
            },
            ConditionalGuard::NotEq {
                path: ValuesPath::parse("kid.tls.paths"),
                value: GuardValue::String(String::new()),
            },
        ],
        json!({ "properties": { "kid": { "properties": { "tls": {
            "required": ["port"],
            "properties": { "port": { "type": "integer" } },
        } } } } }),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("the constraint was withdrawn")?;
    let validator = jsonschema::validator_for(&document)?;
    assert!(
        validator.is_valid(&json!({ "kid": { "enabled": true, "tls": { "deploy": true } } })),
        "`helm lint -f {{kid: {{enabled: true, tls: {{deploy: true}}}}}}` passes"
    );
    assert!(validator.is_valid(&json!({ "kid": {
        "enabled": true,
        "tls": { "deploy": true, "paths": "/ping", "port": 8080 },
    } })));
    assert!(
        !validator.is_valid(&json!({ "kid": {
            "enabled": true,
            "tls": { "deploy": false, "paths": "/ping", "port": "x" },
        } })),
        "`helm template --set kid.enabled=true,kid.tls.port=x` still fails"
    );
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Floor,
        deciding_paths: vec![
            ValuesPath::parse("kid.tls.paths"),
            ValuesPath::parse("kid.tls.port"),
        ],
        outcome: LintOutcome::Conditioned,
    }]);
    Ok(())
}

/// Root `on: false`; only the dependency declares `kid`, with default
/// `kid.grp`, and a clause "if `on` and `kid` is a table without `grp`,
/// abort" (a nil dereference). `helm lint -f {on: true, kid: {other: true}}`
/// validates an override-created `kid` without `grp`, which `helm template`
/// renders from the dependency default (Helm v4.2.3). The absence guard
/// already holds on the floor, which lacks `kid`; only the table an
/// override creates for a sibling member exposes the failure.
#[test]
fn an_override_created_table_decides_an_absence_guard() -> eyre::Result<()> {
    let (document, relaxed) = judge(
        &json!({ "on": false }),
        &json!({ "on": false, "kid": { "grp": { "x": 1 } } }),
        &[],
        &[
            ConditionalGuard::Truthy {
                path: ValuesPath::parse("on"),
            },
            ConditionalGuard::Absent {
                path: ValuesPath::parse("kid.grp"),
            },
        ],
        json!(false),
        ConditionPolarity::Widen,
        &Dependencies {
            roots: &BTreeSet::from([vec!["kid".to_string()]]),
            refill: &json!({ "kid": { "grp": { "x": 1 } } }),
        },
    )?;
    sim_assert_eq!(have: document, want: None);
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid.grp")],
        outcome: LintOutcome::Withdrawn,
    }]);
    Ok(())
}

/// Root `kid: {webhook: {flag: true}}` declares the host and the dependency supplies
/// `webhook.enableServiceLinks`; the clause "abort when `kid.webhook` is absent" (a nil
/// dereference) anchors at the dependency root `kid`. An anchored clause is judged only on a
/// supplied `kid` table, and lint coalescing deletes an override's null `kid`, so no lint
/// document fails it: `helm lint --with-subcharts` passes the defaults, while `--set
/// kid.webhook=null` aborts `helm template` (Helm 4.2.3, `transfer/abortfa-receipts/d2-minimal`).
#[test]
fn a_clause_anchored_at_its_dependency_root_needs_no_root_presence() -> eyre::Result<()> {
    let coalesced = json!({ "kid": { "webhook": { "enableServiceLinks": false, "flag": true } } });
    let (document, relaxed) = judge(
        &json!({ "kid": { "webhook": { "flag": true } } }),
        &coalesced,
        &["kid"],
        &[ConditionalGuard::Absent {
            path: ValuesPath::parse("kid.webhook"),
        }],
        json!(false),
        ConditionPolarity::Narrow,
        &Dependencies {
            roots: &BTreeSet::from([vec!["kid".to_string()]]),
            refill: &coalesced,
        },
    )?;
    let document = document.ok_or_eyre("the clause was withdrawn")?;
    let validator = jsonschema::validator_for(&document)?;
    assert!(
        validator.is_valid(&json!({ "kid": { "webhook": { "flag": true } } })),
        "`helm lint` passes the root values"
    );
    assert!(
        validator.is_valid(&json!({})),
        "an override's null `kid` is deleted"
    );
    assert!(
        validator.is_valid(&coalesced),
        "`helm template` renders the defaults"
    );
    assert!(
        !validator.is_valid(&json!({ "kid": { "global": {} } })),
        "`--set kid.webhook=null` aborts"
    );
    sim_assert_eq!(have: relaxed, want: vec![]);
    Ok(())
}

/// An absence test on the deciding path contradicts its presence, so the
/// clause is withdrawn rather than conditioned into one that never fires.
#[test]
fn an_absence_guard_on_the_deciding_path_withdraws() -> eyre::Result<()> {
    let (document, relaxed) = judge(
        &json!({ "kid": {} }),
        &json!({ "kid": { "grp": { "enabled": true } } }),
        &[],
        &[ConditionalGuard::Absent {
            path: ValuesPath::parse("kid.grp"),
        }],
        json!(false),
        ConditionPolarity::Narrow,
        &NO_DEPENDENCIES,
    )?;
    sim_assert_eq!(have: document, want: None);
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Root,
        deciding_paths: vec![ValuesPath::parse("kid.grp")],
        outcome: LintOutcome::Withdrawn,
    }]);
    Ok(())
}

/// Root `kid.entries: {}`; the dependency supplies `entries.alpha: {enabled:
/// false, p: 80}`, and a member contract "a member with `enabled` requires an
/// integer `p`", its member condition inside `then` (a `required` inside a
/// `range`). `helm lint -f {kid: {entries: {alpha: {enabled: true}}}}`
/// validates an override-created `alpha` without `p`, which `helm template`
/// renders with the dependency's `p: 80` (Helm v4.2.3,
/// witness/r4f/ranged). The member condition cannot be switched on from
/// outside the member, so the member's presence requirements decide.
#[test]
fn a_dependency_supplied_member_decides_a_member_requirement() -> eyre::Result<()> {
    let truthy = json!({ "$ref": format!("#/definitions/{HELM_TRUTHY_DEFINITION_NAME}") });
    let (document, relaxed) = judge(
        &json!({ "kid": { "entries": {} } }),
        &json!({ "kid": { "entries": { "alpha": { "enabled": false, "p": 80 } } } }),
        &[],
        &[],
        json!({ "properties": { "kid": { "properties": { "entries": {
            "additionalProperties": { "anyOf": [
                { "properties": { "enabled": { "not": truthy } } },
                { "required": ["p"], "properties": { "p": { "type": "integer" } } },
            ] },
        } } } } }),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("the constraint was withdrawn")?;
    let validator = jsonschema::validator_for(&document)?;
    assert!(
        validator.is_valid(&json!({ "kid": { "entries": { "alpha": { "enabled": true } } } })),
        "`helm lint -f {{kid: {{entries: {{alpha: {{enabled: true}}}}}}}}` passes"
    );
    assert!(validator.is_valid(&json!({ "kid": { "entries": {
        "alpha": { "enabled": true, "p": 80 },
    } } })));
    assert!(
        !validator.is_valid(&json!({ "kid": { "entries": {
            "alpha": { "enabled": true, "p": "x" },
        } } })),
        "a supplied `p` is still checked"
    );
    assert!(
        !validator.is_valid(&json!({ "kid": { "entries": {
            "alpha": { "enabled": false, "p": 80 },
            "beta": { "enabled": true },
        } } })),
        "`helm template --set kid.entries.beta.enabled=true` still aborts"
    );
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid.entries.alpha.p")],
        outcome: LintOutcome::Conditioned,
    }]);
    Ok(())
}

/// The same member requirement anchored at the ranged member, its member
/// condition an outer guard (`if kid.entries.*.enabled then p is a present
/// integer`). An override setting `kid.entries.alpha.enabled` creates the
/// member `alpha` as Helm coalesces it; the floor lacks every member, so
/// only the created member exposes the failure.
#[test]
fn an_override_created_member_decides_a_ranged_requirement() -> eyre::Result<()> {
    let (document, relaxed) = judge(
        &json!({ "kid": { "entries": {} } }),
        &json!({ "kid": { "entries": { "alpha": { "enabled": false, "p": 80 } } } }),
        &["kid", "entries", "*"],
        &[ConditionalGuard::Truthy {
            path: ValuesPath::parse("kid.entries.*.enabled"),
        }],
        json!({ "required": ["p"], "properties": { "p": { "type": "integer" } } }),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("the constraint was withdrawn")?;
    let validator = jsonschema::validator_for(&document)?;
    assert!(
        validator.is_valid(&json!({ "kid": { "entries": { "alpha": { "enabled": true } } } })),
        "`helm lint -f {{kid: {{entries: {{alpha: {{enabled: true}}}}}}}}` passes"
    );
    assert!(
        !validator.is_valid(&json!({ "kid": { "entries": {
            "alpha": { "enabled": true, "p": "x" },
        } } })),
        "a supplied `p` is still checked"
    );
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse("kid.entries.*"),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid.entries.*.p")],
        outcome: LintOutcome::Conditioned,
    }]);
    Ok(())
}

/// A constraint no lint document fails stays exactly as it was.
#[test]
fn a_constraint_no_lint_document_fails_is_kept() -> eyre::Result<()> {
    let then_schema = json!({ "properties": { "kid": { "type": "object" } } });
    let (document, relaxed) = judge(
        &json!({ "kid": { "p": 1 } }),
        &json!({ "kid": { "p": 1 } }),
        &[],
        &[ConditionalGuard::Truthy {
            path: ValuesPath::parse("kid.p"),
        }],
        then_schema.clone(),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("the constraint was withdrawn")?;
    sim_assert_eq!(have: document.pointer("/allOf/0/then"), want: Some(&then_schema));
    sim_assert_eq!(have: relaxed, want: vec![]);
    Ok(())
}

#[test]
fn an_uncompilable_constraint_is_kept_without_relaxation() -> eyre::Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(ValidatorBuilds {
        count: Arc::clone(&count),
    });
    let _subscriber = tracing::subscriber::set_default(subscriber);
    // An unresolved local reference makes both validator builds fail even
    // though the dependency supplies the key missing from the lint floor.
    let then_schema = json!({ "properties": { "kid": {
        "required": ["p"],
        "properties": { "p": { "$ref": "#/definitions/missing" } },
    } } });
    let (document, relaxed) = judge(
        &json!({ "kid": {} }),
        &json!({ "kid": { "p": true } }),
        &[],
        &[ConditionalGuard::Truthy {
            path: ValuesPath::parse("kid.p"),
        }],
        then_schema.clone(),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("an uncompilable constraint was withdrawn")?;
    sim_assert_eq!(have: document.pointer("/allOf/0/then"), want: Some(&then_schema));
    sim_assert_eq!(have: relaxed, want: vec![]);
    sim_assert_eq!(have: count.load(Ordering::Relaxed), want: 2);
    Ok(())
}

#[test]
fn a_projection_the_coalesced_defaults_fail_is_kept() -> eyre::Result<()> {
    // The original condition is false on the defaults. Switching it on for
    // lint must use the projected validator for the coalesced check too.
    let then_schema = json!({ "properties": { "kid": {
        "required": ["p"],
        "properties": { "p": { "type": "integer" } },
    } } });
    let (document, relaxed) = judge(
        &json!({ "kid": { "enabled": false } }),
        &json!({ "kid": { "enabled": false, "p": "invalid" } }),
        &[],
        &[ConditionalGuard::Truthy {
            path: ValuesPath::parse("kid.enabled"),
        }],
        then_schema.clone(),
        ConditionPolarity::Widen,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("a constraint failing the defaults was withdrawn")?;
    sim_assert_eq!(have: document.pointer("/allOf/0/then"), want: Some(&then_schema));
    sim_assert_eq!(have: relaxed, want: vec![]);
    Ok(())
}

#[test]
fn tuple_guard_lint_projection_uses_the_emitted_draft07_dialect() -> eyre::Result<()> {
    let pattern = ValuePattern::Array {
        prefix: vec![
            ValuePattern::String {
                pattern: "^safe$".to_owned(),
            },
            ValuePattern::String {
                pattern: "^bad$".to_owned(),
            },
        ],
        items: None,
    };
    let guard = ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::MatchesValue {
        path: ValuesPath::parse("subject"),
        pattern: pattern.into(),
    }));
    // The lint document lacks a collection that dependency defaults supply.
    // Only supplied collections should be checked by the terminating tuple condition.
    let (document, relaxed) = judge(
        &json!({}),
        &json!({"subject": ["safe", "bad"]}),
        &[],
        &[guard],
        json!(false),
        ConditionPolarity::Narrow,
        &NO_DEPENDENCIES,
    )?;
    let document = document.ok_or_eyre("tuple condition was withdrawn")?;
    sim_assert_eq!(have: &document, want: &json!({
        "definitions": { HELM_TRUTHY_DEFINITION_NAME: helm_truthy_definition_schema() },
        "allOf": [{
            "if": {"not": {
                "type": "object", "required": ["subject"],
                "properties": {"subject": {
                    "type": "array", "minItems": 2, "additionalItems": false,
                    "items": [
                        {"type": "string", "pattern": "^safe$"},
                        {"type": "string", "pattern": "^bad$"},
                    ],
                }},
            }},
            "then": {
                "if": {"type": "object", "required": ["subject"], "properties": {"subject": {"not": {"enum": [null]}}}},
                "then": false,
            },
        }],
    }));
    sim_assert_eq!(have: relaxed, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""), document: LintDocument::Root,
        deciding_paths: vec![ValuesPath::parse("subject")], outcome: LintOutcome::Conditioned,
    }]);
    let validator = jsonschema::options()
        .with_draft(jsonschema::Draft::Draft7)
        .build(&document)?;
    sim_assert_eq!(have: validator.is_valid(&json!({})), want: true);
    sim_assert_eq!(have: validator.is_valid(&json!({"subject": ["safe", "bad"]})), want: true);
    sim_assert_eq!(have: validator.is_valid(&json!({"subject": ["bad", "safe"]})), want: false);
    sim_assert_eq!(have: validator.is_valid(&json!({"subject": ["safe", "bad", "extra"]})), want: false);
    Ok(())
}

#[test]
fn a_decision_has_key_keeps_the_dependency_only_member_deciding() -> eyre::Result<()> {
    use helm_schema_core::{Guard, Predicate, RequirementAtom, RequirementBdd};

    let guard = Guard::HasKey {
        path: ValuesPath::parse("kid"),
        key: "enabled".to_owned(),
    };
    let predicate = Predicate::from(guard.clone());
    let atoms = [RequirementAtom::Value(guard)];
    let mut work = RequirementBdd::WORK_BUDGET;
    let mut bdd = RequirementBdd::new(&atoms, &mut work).ok_or_eyre("decision inventory")?;
    let root = bdd.predicate(&predicate).ok_or_eyre("decision atom")?;
    let decision = bdd.finish(root).ok_or_eyre("decision guard")?;
    assert!(matches!(decision, ConditionalGuard::Decision(_)));

    let raw = json!({"kid": {}});
    let defaults = json!({"kid": {"enabled": true}});
    let (schema, relaxed) = judge(
        &raw,
        &defaults,
        &["kid"],
        &[decision],
        json!(false),
        ConditionPolarity::Narrow,
        &Dependencies {
            roots: &BTreeSet::from([vec!["kid".to_owned()]]),
            refill: &defaults,
        },
    )?;
    sim_assert_eq!(
        have: relaxed.iter().flat_map(|row| row.deciding_paths.clone()).collect::<Vec<_>>(),
        want: vec![ValuesPath::parse("kid.enabled")],
    );
    let schema = schema.ok_or_eyre("explicit key must retain its abort")?;
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&raw));
    assert!(!validator.is_valid(&defaults));
    Ok(())
}

/// An unrelated caller flag still gates the abort after the dependency's
/// architecture is filled or deleted. Helm 4.2.3 renders the disabled
/// caller and the replication override.
#[test]
fn dependency_default_preserves_the_rest_of_a_terminal_decision() -> eyre::Result<()> {
    use helm_schema_core::{Guard, Predicate, RequirementAtom, RequirementBdd};

    let architecture = ValuesPath::parse("kid.architecture");
    let caller = Guard::Truthy {
        path: ValuesPath::parse("kid.probe"),
    };
    let standalone = Guard::NotEq {
        path: architecture.clone(),
        value: GuardValue::String("replication".to_owned()),
    };
    let reaches_abort = Predicate::all(vec![
        Predicate::from(caller.clone()),
        Predicate::from(standalone.clone()),
    ]);
    let atoms = [
        RequirementAtom::Value(caller),
        RequirementAtom::Value(standalone),
    ];
    let mut work = RequirementBdd::WORK_BUDGET;
    let mut bdd = RequirementBdd::new(&atoms, &mut work).ok_or_eyre("decision inventory")?;
    let root = bdd
        .predicate(&reaches_abort)
        .ok_or_eyre("decision conjunction")?;
    let decision = bdd.finish(root).ok_or_eyre("terminal decision")?;
    let defaults =
        serde_yaml::to_value(json!({"kid": {"probe": true, "architecture": "standalone"}}))?;
    let different_default =
        serde_yaml::to_value(json!({"kid": {"probe": true, "architecture": "replication"}}))?;
    let mut presence = crate::condition_encoding::DependencyPresence::new(&decision);
    sim_assert_eq!(
        have: presence.ignores(&architecture, &defaults, &defaults),
        want: true
    );
    sim_assert_eq!(
        have: presence.ignores(&architecture, &defaults, &different_default),
        want: false
    );
    Ok(())
}

/// Helm v4.2.3 `helm lint`'s template rule (`LintCoalescedTwice`) preserves
/// nested `null` defaults inside dependency tables (`childChartMergeTrue`
/// skips `cleanNilValues` on the second coalesce pass). A conditional
/// constraint that passes the null-deleted coalesced defaults but fails on the
/// preserved dependency `null` is conditioned on that path being non-null so
/// both `helm lint` and non-null validation hold, while a constraint that
/// already fails the coalesced defaults stays unrelaxed.
#[test]
fn nested_dependency_null_in_coalesced_lint_defaults_is_conditioned() -> eyre::Result<()> {
    let raw = json!({ "kid": { "enabled": true } });
    let coalesced = json!({
        "kid": { "enabled": true, "controller": { "enabled": true, "image": {} } }
    });
    let coalesced_lint = json!({
        "kid": {
            "enabled": true,
            "controller": { "enabled": true, "image": { "pullPolicy": null } }
        }
    });
    let then_schema = json!({
        "properties": { "controller": { "properties": { "image": {
            "properties": { "pullPolicy": { "type": "string" } }
        } } } }
    });
    let (kept, condition, relaxed) =
        judge_coalesced_lint(&raw, &coalesced, &coalesced_lint, then_schema)?;
    let kept = kept.ok_or_eyre("nested dependency null constraint must stay conditioned")?;
    let schema = json!({
        "definitions": { HELM_TRUTHY_DEFINITION_NAME: helm_truthy_definition_schema() },
        "properties": { "kid": { "allOf": [{ "if": condition, "then": kept }] } }
    });
    let validator = jsonschema::validator_for(&schema)?;
    sim_assert_eq!(have: validator.is_valid(&coalesced), want: true);
    sim_assert_eq!(have: validator.is_valid(&coalesced_lint), want: true);
    sim_assert_eq!(
        have: validator.is_valid(&json!({
            "kid": { "enabled": true, "controller": { "enabled": true, "image": { "pullPolicy": "Always" } } }
        })),
        want: true
    );
    sim_assert_eq!(
        have: validator.is_valid(&json!({
            "kid": { "enabled": true, "controller": { "enabled": true, "image": { "pullPolicy": 123 } } }
        })),
        want: false
    );
    sim_assert_eq!(
        have: relaxed,
        want: vec![LintWithdrawal {
            anchor: ValuesPath::parse("kid"),
            document: LintDocument::Root,
            deciding_paths: vec![ValuesPath::parse("kid.controller.image.pullPolicy")],
            outcome: LintOutcome::Conditioned,
        }]
    );

    // When the coalesced defaults themselves violate the constraint (e.g. a
    // `required` member absent after null-deletion), the gate keeps it raw.
    let failing_both = json!({
        "properties": { "controller": { "properties": { "image": {
            "required": ["pullPolicy"],
            "properties": { "pullPolicy": { "type": "string" } }
        } } } }
    });
    let (kept_strict, _, relaxed_strict) =
        judge_coalesced_lint(&raw, &coalesced, &coalesced_lint, failing_both.clone())?;
    sim_assert_eq!(have: kept_strict, want: Some(failing_both));
    sim_assert_eq!(have: relaxed_strict, want: vec![]);
    Ok(())
}

fn judge_coalesced_lint(
    raw: &Value,
    coalesced: &Value,
    coalesced_lint: &Value,
    then_schema: Value,
) -> eyre::Result<(Option<Value>, Value, Vec<LintWithdrawal>)> {
    let definitions = BTreeMap::new();
    let dependency_roots = BTreeSet::from([vec!["kid".to_owned()]]);
    let values_yaml_doc = serde_yaml::to_value(coalesced)?;
    let dependency_refill = serde_yaml::to_value(coalesced)?;
    let absent = serde_yaml::Value::Null;
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &dependency_refill,
        dependency_roots: &dependency_roots,
    };
    let guards = [ConditionalGuard::Truthy {
        path: ValuesPath::parse("kid.controller.enabled"),
    }];
    let anchor = vec!["kid".to_owned()];
    let condition = SchemaNode::all_of(build_condition_clauses(
        &guards,
        &anchor,
        &values_yaml_doc,
        absence,
        ConditionPolarity::Widen,
    ));
    let mut gate = UncoalescedRootGate::new(Some(raw), coalesced, &definitions)
        .with_coalesced_lint_defaults(Some(coalesced_lint));
    let kept = gate.lint_safe_then(
        &anchor,
        &helm_schema_core::GuardConjunction::from(guards.to_vec()),
        &condition,
        then_schema,
        GuardEncoding {
            values_yaml_doc: &values_yaml_doc,
            absence,
            polarity: ConditionPolarity::Widen,
        },
    );
    Ok((kept, condition.into_value(), gate.into_relaxed()))
}
