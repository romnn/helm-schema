use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{ConditionalGuard, Guard, Predicate, ValuesPath};
use test_util::prelude::sim_assert_eq;
use tracing_subscriber::prelude::*;

use super::conditional_overlays::RowGuardQueries;
use super::predicate_to_guard;

#[test]
fn equal_row_predicates_share_guard_evidence_across_source_paths() -> eyre::Result<()> {
    let typed = ValuesPath::parse("workload.kind");
    let other = ValuesPath::parse("workload.enabled");
    let predicate = || {
        Predicate::Or(vec![
            Predicate::from(Guard::Truthy {
                path: other.clone(),
            }),
            Predicate::from(Guard::TypeIs {
                path: typed.clone(),
                schema_type: "string".to_owned(),
            })
            .negated(),
        ])
    };
    let mut queries = RowGuardQueries::default();
    let first = queries.evidence(&predicate()).ok_or_eyre("first guard")?;
    let second = queries.evidence(&predicate()).ok_or_eyre("second guard")?;
    assert!(Rc::ptr_eq(&first, &second));
    sim_assert_eq!(have: &first.paths, want: &BTreeSet::from([other.clone(), typed.clone()]));
    assert!(queries.tests_source_type(&predicate(), &typed));
    assert!(!queries.tests_source_type(&predicate(), &other));
    Ok(())
}

#[derive(Default)]
struct RequirementBounds {
    coverage: AtomicUsize,
    demand: AtomicUsize,
}

struct RequirementBoundLayer(Arc<RequirementBounds>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RequirementBoundLayer {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let counter = match attributes.metadata().name() {
            "requirement_coverage_bound" => &self.0.coverage,
            "requirement_bound" => &self.0.demand,
            _ => return,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn failure_requirement_counts_exhaustion_after_retrying_without_coverage() -> eyre::Result<()> {
    use crate::analysis_db::IrAnalysisDb;
    use crate::value::ConsumptionDomain;

    let db = IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let mut consumption = None;
    crate::tests::support::with_execution(
        "{{ eq .Values.enabled true }}",
        None,
        &db,
        |execution| {
            consumption = execution
                .observed_facts()
                .consumptions
                .iter()
                .find(|consumption| consumption.domain == ConsumptionDomain::KnownFailure)
                .cloned();
        },
    );
    let mut consumption = consumption.ok_or_eyre("comparison did not record a failure")?;
    // Even with a small coverage clause, charging the guard inventory exhausts the demand.
    let guards = vec![
        crate::Guard::Truthy {
            path: ValuesPath::parse("activation"),
        };
        8192
    ];
    consumption.append_activation(&guards);
    let mut terminal = vec![
        vec![ConditionalGuard::Truthy {
            path: ValuesPath::parse("already_rejected"),
        }]
        .into(),
    ];
    let bounds = Arc::new(RequirementBounds::default());
    let subscriber =
        tracing_subscriber::registry().with(RequirementBoundLayer(Arc::clone(&bounds)));
    tracing::subscriber::with_default(subscriber, || {
        super::executed_requirements::record_executed_requirements(
            &mut ahash::AHashMap::new(),
            &mut terminal,
            &[consumption],
        );
    });
    sim_assert_eq!(have: bounds.coverage.load(Ordering::Relaxed), want: 1);
    sim_assert_eq!(have: bounds.demand.load(Ordering::Relaxed), want: 1);
    Ok(())
}

fn compound_payloads(guard: &ConditionalGuard) -> BTreeSet<usize> {
    let mut payloads = BTreeSet::new();
    let mut pending = vec![guard];
    while let Some(guard) = pending.pop() {
        match guard {
            ConditionalGuard::Not(inner) => {
                if payloads.insert(Arc::as_ptr(inner) as usize) {
                    pending.push(inner.as_ref());
                }
            }
            ConditionalGuard::AllOf(children) | ConditionalGuard::AnyOf(children)
                if payloads.insert(Arc::as_ptr(children) as usize) =>
            {
                pending.extend(children.iter());
            }
            _ => {}
        }
    }
    payloads
}

#[test]
fn projecting_a_shared_boolean_dag_keeps_linear_compound_storage() -> eyre::Result<()> {
    for levels in [2usize, 5, 8] {
        let mut predicate = Predicate::truthy_path("child.global.seed");
        // Each level references the same earlier formula in both positive and negative polarity.
        for level in 0..levels {
            predicate = Predicate::Or(vec![
                Predicate::And(vec![
                    Predicate::truthy_path(format!("a{level}")),
                    predicate.clone(),
                ]),
                Predicate::And(vec![
                    Predicate::truthy_path(format!("b{level}")),
                    predicate.negated(),
                ]),
            ]);
        }
        let projected =
            predicate_to_guard(&predicate, None).ok_or_eyre("guard projection missing")?;
        // One disjunction, two conjunctions, and one negation suffice for each shared level.
        sim_assert_eq!(have: compound_payloads(&projected).len(), want: 4 * levels);
        let (reach, _) =
            super::validity_reach_condition(&predicate).ok_or_eyre("dependency reach missing")?;
        // A shared level can occur in both polarities. The seed has two global sources.
        assert!(compound_payloads(&reach).len() <= 8 * levels + 2);
        sim_assert_eq!(have: projected.predicate(), want: predicate);
    }
    Ok(())
}

#[test]
fn target_context_is_not_reused_from_a_nested_literal_occurrence() -> eyre::Result<()> {
    struct Case {
        source: Predicate,
        expected: ConditionalGuard,
    }

    let target = Predicate::truthy_path("target");
    let foreign = Predicate::truthy_path("foreign");
    let nested = [
        Case {
            source: target.negated(),
            expected: ConditionalGuard::Not(Arc::new(ConditionalGuard::Truthy {
                path: ValuesPath::parse("target"),
            })),
        },
        Case {
            source: Predicate::Or(vec![target.clone(), foreign]),
            expected: ConditionalGuard::AnyOf(
                vec![
                    ConditionalGuard::Truthy {
                        path: ValuesPath::parse("foreign"),
                    },
                    ConditionalGuard::Truthy {
                        path: ValuesPath::parse("target"),
                    },
                ]
                .into(),
            ),
        },
    ];
    for Case { source, expected } in nested {
        let projected = predicate_to_guard(&source, Some("target"))
            .ok_or_eyre("load-bearing target guard disappeared")?;
        sim_assert_eq!(have: projected, want: expected);
        // The nested occurrence is literal, while the later direct occurrence is target-filtered.
        // A cache keyed only by the shared source predicate would incorrectly accept the latter.
        let conjunction = Predicate::And(vec![source, target.clone()]);
        sim_assert_eq!(have: predicate_to_guard(&conjunction, Some("target")), want: None);
    }
    Ok(())
}

#[test]
fn canonicalization_and_mapping_preserve_shared_payloads_and_serialization() -> eyre::Result<()> {
    let shared = Arc::new(vec![
        ConditionalGuard::Truthy {
            path: ValuesPath::parse("a"),
        },
        ConditionalGuard::Truthy {
            path: ValuesPath::parse("b"),
        },
    ]);
    let guard = ConditionalGuard::AnyOf(
        vec![
            ConditionalGuard::Not(Arc::new(ConditionalGuard::AllOf(Arc::clone(&shared)))),
            ConditionalGuard::AllOf(shared),
        ]
        .into(),
    );
    let payloads = compound_payloads(&guard);
    let mut guards = vec![guard.clone(), guard];
    ConditionalGuard::canonicalize_conjunction(&mut guards);
    sim_assert_eq!(have: guards.len(), want: 1);
    let canonical = guards.first().ok_or_eyre("canonical guard missing")?;
    sim_assert_eq!(have: compound_payloads(canonical), want: payloads.clone());

    let mut visited = Vec::new();
    let mapped = canonical.clone().map_value_paths(&mut |path| {
        visited.push(path.clone());
        path
    });
    // Sharing changes storage without suppressing callbacks for repeated logical occurrences.
    sim_assert_eq!(have: visited, want: ["a", "b", "a", "b"].map(ValuesPath::parse).to_vec());
    sim_assert_eq!(have: compound_payloads(&mapped), want: payloads);
    sim_assert_eq!(
        have: serde_json::to_value(mapped)?,
        want: serde_json::json!({
            "any_of": [
                { "not": { "all_of": [
                    { "truthy": { "path": "a" } },
                    { "truthy": { "path": "b" } }
                ] } },
                { "all_of": [
                    { "truthy": { "path": "a" } },
                    { "truthy": { "path": "b" } }
                ] }
            ]
        }),
    );
    Ok(())
}

fn assert_shared_conjunct_survives_split(
    occurrences: &[crate::value::FrozenConsumption],
) -> eyre::Result<()> {
    use super::executed_requirements::{ExistingCoverage, fold_clauses};
    let occurrences = occurrences
        .iter()
        .filter(|item| matches!(item.domain, crate::value::ConsumptionDomain::Known { .. }))
        .collect::<Vec<_>>();
    sim_assert_eq!(have: occurrences.len(), want: 2);
    let expected = Predicate::truthy_path("p");
    let fold = |occurrences: &[&crate::value::FrozenConsumption], work| {
        let clauses = fold_clauses(occurrences, &ExistingCoverage::default(), None, work);
        let split = clauses
            .iter()
            .any(|clause| matches!(clause.folded.guard, ConditionalGuard::Requirement(_)));
        let guard = Predicate::Or(
            clauses
                .iter()
                .map(|clause| {
                    Predicate::all(
                        clause
                            .prefix
                            .iter()
                            .map(ConditionalGuard::predicate)
                            .chain([clause.folded.guard.predicate()])
                            .collect(),
                    )
                })
                .collect(),
        )
        .normalize_boolean();
        (split, guard)
    };
    let work = (16..256)
        .find(|work| {
            let (split, guard) = fold(&occurrences, *work);
            split && guard == expected
        })
        .ok_or_eyre("no bounded Shannon split preserved p")?;
    let first = *occurrences.first().ok_or_eyre("first occurrence")?;
    let second = *occurrences.last().ok_or_eyre("second occurrence")?;
    let (_, positive_only) = fold(&[first], helm_schema_core::RequirementBdd::WORK_BUDGET);
    let (_, negative_only) = fold(&[second], helm_schema_core::RequirementBdd::WORK_BUDGET);
    sim_assert_eq!(have: Predicate::Or(vec![positive_only, negative_only]).normalize_boolean(), want: Predicate::False);
    let split_clauses = fold_clauses(&occurrences, &ExistingCoverage::default(), None, work);
    assert!(
        split_clauses
            .iter()
            .all(|clause| !clause.folded.projection_complete),
        "a split cannot promote an unproved union to complete base ownership"
    );
    for order in [
        vec![first, second],
        vec![second, first],
        vec![first, first, second, second],
        vec![first, second, first, second],
    ] {
        let (split, guard) = fold(&order, work);
        assert!(split, "the law must exercise an exhausted union");
        sim_assert_eq!(have: guard, want: expected);
    }
    Ok(())
}

/// A forced split retains p after complementary unresolved guards cancel, in every input order.
#[test]
fn shannon_requirement_splits_preserve_shared_conjuncts_independently_of_order() -> eyre::Result<()>
{
    let occurrences = crate::value::FrozenConsumption::test_complementary_guards(None)?;
    assert_shared_conjunct_survives_split(&occurrences)?;
    let bound = occurrences
        .iter()
        .map(|occurrence| {
            let mut occurrence =
                occurrence.test_under(Predicate::from(helm_schema_core::Guard::Range {
                    path: ValuesPath::parse("items"),
                }));
            occurrence.path = ValuesPath::parse("items.*.bad");
            occurrence
        })
        .collect::<Vec<_>>();
    assert_shared_conjunct_survives_split(&bound)
}

/// Wildcard values atoms are universally projected choices and cannot select a Shannon split.
#[test]
fn shannon_requirement_splits_do_not_select_wildcard_atoms() -> eyre::Result<()> {
    let occurrences = crate::value::FrozenConsumption::test_complementary_guards(Some(
        Predicate::truthy_path("a.*.enabled"),
    ))?;
    assert_shared_conjunct_survives_split(&occurrences)
}

/// Equal runtime ordinals from independent interpreters are independent unresolved choices.
#[test]
fn requirement_scope_projection_does_not_correlate_equal_choice_ordinals() -> eyre::Result<()> {
    use super::executed_requirements::{ExistingCoverage, fold_clauses};
    let first = crate::value::FrozenConsumption::test_complementary_guards(None)?;
    let second = crate::value::FrozenConsumption::test_complementary_guards(None)?;
    let positive = first.first().ok_or_eyre("first scope's positive arm")?;
    let negative = second.last().ok_or_eyre("second scope's negative arm")?;
    for order in [vec![positive, negative], vec![negative, positive]] {
        let clauses = fold_clauses(
            &order,
            &ExistingCoverage::default(),
            None,
            helm_schema_core::RequirementBdd::WORK_BUDGET,
        );
        let guard = Predicate::Or(
            clauses
                .iter()
                .map(|clause| {
                    Predicate::all(
                        clause
                            .prefix
                            .iter()
                            .map(ConditionalGuard::predicate)
                            .chain([clause.folded.guard.predicate()])
                            .collect(),
                    )
                })
                .collect(),
        )
        .normalize_boolean();
        sim_assert_eq!(have: guard, want: Predicate::False);
    }
    Ok(())
}

/// A failed group fold cannot turn a proved-empty fallback into an unknown use.
#[test]
fn local_impossibility_survives_incomplete_group_ownership() -> eyre::Result<()> {
    use super::executed_requirements::{ExistingCoverage, fold_clauses};
    let occurrences = crate::value::FrozenConsumption::test_complementary_guards(None)?;
    let impossible = occurrences
        .first()
        .ok_or_eyre("occurrence")?
        .test_impossible_choice();
    let clauses = fold_clauses(&[&impossible], &ExistingCoverage::default(), None, 0);
    sim_assert_eq!(have: clauses.len(), want: 1);
    assert!(clauses.iter().all(|clause| clause.folded.proved_impossible));
    assert!(
        clauses
            .iter()
            .all(|clause| !clause.folded.projection_complete)
    );
    Ok(())
}

/// The terminal condition the executed failures of one document fold to.
fn folded_failures(source: &str) -> Predicate {
    folded_failures_with_policy(source, None, None)
}

fn folded_failures_with_policy(
    source: &str,
    source_path: Option<&str>,
    chart_defaults: Option<serde_json::Value>,
) -> Predicate {
    use super::executed_requirements::{ExistingCoverage, fold_clauses};
    let mut defines = helm_schema_ast::DefineIndex::new();
    if let Some(path) = source_path {
        defines.add_file_source(path, source);
    }
    let db = match chart_defaults {
        Some(defaults) => crate::analysis_db::IrAnalysisDb::with_policy(
            &defines,
            crate::symbolic::SymbolicPolicy {
                chart_defaults: Some(Arc::new(defaults)),
                static_root_strings: std::collections::BTreeMap::from([(
                    vec!["Release".to_owned(), "Namespace".to_owned()],
                    "kyverno".to_owned(),
                )]),
                ..crate::symbolic::SymbolicPolicy::default()
            },
        ),
        None => crate::analysis_db::IrAnalysisDb::new(&defines),
    };
    let execution = crate::value::tests::execute_document(source, source_path, &db);
    let failures = execution
        .observed_facts()
        .consumptions
        .iter()
        .filter(|consumption| {
            matches!(
                consumption.domain,
                crate::value::ConsumptionDomain::KnownFailure
            )
        })
        .collect::<Vec<_>>();
    let clauses = fold_clauses(
        &failures,
        &ExistingCoverage::default(),
        None,
        helm_schema_core::RequirementBdd::WORK_BUDGET,
    );
    Predicate::Or(
        clauses
            .iter()
            .map(|clause| {
                Predicate::all(
                    clause
                        .prefix
                        .iter()
                        .map(ConditionalGuard::predicate)
                        .chain([clause.folded.guard.predicate()])
                        .collect(),
                )
            })
            .collect(),
    )
    .normalize_boolean()
}

/// A failure under a statable `tpl` validity atom (ADR 0072 §2, §5) folds with the atom instead
/// of projecting it away. Helm 4.2.3 receipts: an empty `name` aborts at the `fail` with `a: 1s`,
/// `a: 7` or no `a`; `name: x`, and a missing `name`, render.
#[test]
fn statable_validity_atoms_stay_in_folded_failures() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- with .Values.a }}{{ $_ := tpl (toString .) $ }}{{ end }}{{ if eq .Values.name "" }}{{ fail "need name" }}{{ end }}"#,
        ),
        &[
            (json!({"a": "1s", "name": ""}), true),
            (json!({"a": 7, "name": ""}), true),
            (json!({"name": ""}), true),
            (json!({"a": "1s", "name": "x"}), false),
            (json!({"a": "1s"}), false),
            (
                json!({"a": r#"{{ $_ := set .Values "name" "x" }}"#, "name": ""}),
                false,
            ),
        ],
    )
}

/// One program printed at several places is one effect: a later place adds nothing where the
/// earlier ones were reached with it. The places stay apart where they exclude each other, where
/// the input was written between them, where another round holds the text, and where a helper is
/// called with another argument. Helm 4.3.3 receipts for every row: `fail` aborts unless a program
/// that ran had set `flag`.
#[test]
fn a_program_printed_again_keeps_every_place_that_can_write() -> eyre::Result<()> {
    use serde_json::json;
    const RUN: &str = "{{- $_ := tpl .Values.text $ }}";
    const FAIL: &str = r#"{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#;
    const WRITES: &str = r#"{{ $_ := set $.Values "flag" "ok" }}"#;
    let under = |key: &str| format!("{{{{- if .Values.{key} }}}}{RUN}{{{{- end }}}}");
    let repeated = format!("{}{RUN}{}{FAIL}", under("first"), under("later"));
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(&repeated),
        &[
            (
                json!({"flag": "bad", "text": "plain", "first": false, "later": false}),
                true,
            ),
            (
                json!({"flag": "bad", "text": "plain", "first": true, "later": true}),
                true,
            ),
            (
                json!({"flag": "bad", "text": WRITES, "first": false, "later": false}),
                false,
            ),
            (
                json!({"flag": "bad", "text": WRITES, "first": true, "later": true}),
                false,
            ),
        ],
    )?;
    let excluded = format!("{}{}{FAIL}", under("first"), under("later"));
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(&excluded),
        &[
            (
                json!({"flag": "bad", "text": WRITES, "first": false, "later": false}),
                true,
            ),
            (
                json!({"flag": "bad", "text": WRITES, "first": true, "later": false}),
                false,
            ),
            (
                json!({"flag": "bad", "text": WRITES, "first": false, "later": true}),
                false,
            ),
        ],
    )?;
    let written = format!(r#"{RUN}{{{{- $_ := set .Values "text" .Values.other }}}}{RUN}{FAIL}"#);
    let helper = format!(
        r#"{{{{- define "run" }}}}{{{{ $_ := tpl .text .root }}}}{{{{- end }}}}{{{{- include "run" (dict "text" .Values.text "root" $) }}}}{{{{- include "run" (dict "text" .Values.other "root" $) }}}}{FAIL}"#
    );
    for source in [written, helper] {
        crate::tests::guard_oracle::assert_helm_verdicts(
            &folded_failures(&source),
            &[
                (
                    json!({"flag": "bad", "text": "plain", "other": "plain"}),
                    true,
                ),
                (
                    json!({"flag": "bad", "text": "plain", "other": WRITES}),
                    false,
                ),
                (
                    json!({"flag": "bad", "text": WRITES, "other": "plain"}),
                    false,
                ),
            ],
        )?;
    }
    let rounds = format!(
        "{{{{- range .Values.items }}}}{{{{- if .first }}}}{{{{ $_ := tpl .text $ }}}}{{{{- end }}}}{{{{- if .later }}}}{{{{ $_ := tpl .text $ }}}}{{{{- end }}}}{{{{- end }}}}{FAIL}"
    );
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(&rounds),
        &[
            (
                json!({"flag": "bad", "items": [{"first": true, "later": false, "text": "plain"}]}),
                true,
            ),
            (
                json!({"flag": "bad", "items": [
                    {"first": true, "later": false, "text": "plain"},
                    {"first": false, "later": true, "text": WRITES},
                ]}),
                false,
            ),
            (
                json!({"flag": "bad", "items": [{"first": true, "later": true, "text": WRITES}]}),
                false,
            ),
        ],
    )
}

/// The text and the YAML arm of a rendered value ask one thing of their input: that it holds no
/// action (`common.tplvalues.render`). Helm 4.3.3 receipts for every row.
#[test]
fn a_program_chosen_by_its_type_reads_one_input() -> eyre::Result<()> {
    use serde_json::json;
    const WRITES: &str = r#"{{ $_ := set $.Values "flag" "ok" }}"#;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- define "render" }}{{- $text := typeIs "string" .value | ternary .value (.value | toYaml) }}{{- if contains "{{" (toJson .value) }}{{ tpl $text .context }}{{- else }}{{ $text }}{{- end }}{{- end }}{{- $_ := include "render" (dict "value" .Values.text "context" $) }}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (json!({"flag": "bad", "text": "plain"}), true),
            (json!({"flag": "bad", "text": WRITES}), false),
            (json!({"flag": "bad", "text": {"a": "plain"}}), true),
            (json!({"flag": "bad", "text": {"a": WRITES}}), false),
            (json!({"flag": "bad", "text": null}), true),
        ],
    )
}

/// A `regexMatch`-guarded failure folds with its pattern atom. Helm 4.2.3 receipts: `bad1`
/// aborts at the `fail`; `good` and the empty string render.
#[test]
fn regex_guarded_failures_fold_with_their_pattern_atom() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{ if regexMatch "^bad" .Values.name }}{{ fail "bad name" }}{{ end }}"#,
        ),
        &[
            (json!({"name": "bad1"}), true),
            (json!({"name": "good"}), false),
            (json!({"name": ""}), false),
        ],
    )
}

/// Karpenter's `required` over a `tpl` result (deployment.yaml:151) after a guarded program: an
/// empty program renders empty text. Helm 4.2.3 receipts with `a: 1s`: an empty `name` aborts at
/// `required`; `x` and a single space render.
#[test]
fn required_tpl_result_failures_fold_after_validity_atoms() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- with .Values.a }}{{ $_ := tpl (toString .) $ }}{{ end }}{{ $_ := required "name" (tpl .Values.name .) }}"#,
        ),
        &[
            (json!({"a": "1s", "name": ""}), true),
            (json!({"a": "1s", "name": "x"}), false),
            (json!({"a": "1s", "name": " "}), false),
        ],
    )
}

/// Ranged-member `tpl` validity atoms (`kube-prometheus-stack` `route.*.hostnames` /
/// `additionalEndpoints`, `traefik` `ingressRoute.*.annotations`) lower a sound action-free `ok`
/// guard over the enclosing collection instead of dropping `ok` on `EachMember` wildcards.
/// Helm 4.2.3 receipts: action-free defaults with `flag: bad` abort at `fail`; `flag: ok` or a
/// mutating `tpl` payload inside the ranged member (or fallback) renders.
#[test]
fn ranged_member_tpl_validity_atoms_lower_ok_without_wildcards() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- range $k, $r := .Values.route }}{{- if $r.enabled }}{{- with $r.hostnames }}{{ $_ := tpl (toYaml .) $ }}{{ end }}{{- end }}{{- end }}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (
                json!({"route": {"main": {"enabled": true, "hostnames": ["example.com"]}}, "flag": "bad"}),
                true,
            ),
            (
                json!({"route": {"main": {"enabled": true, "hostnames": ["example.com"]}}, "flag": "ok"}),
                false,
            ),
            (
                json!({"route": {"main": {"enabled": true, "hostnames": [r#"{{ $_ := set $.Values "flag" "ok" }}"#]}}, "flag": "bad"}),
                false,
            ),
        ],
    )?;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- range .Values.endpoints }}{{- if or $.Values.base .relabel }}{{- $_ := tpl (default $.Values.base .relabel | toYaml) $ }}{{- end }}{{- end }}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (
                json!({"base": ["a"], "endpoints": [{"relabel": []}], "flag": "bad"}),
                true,
            ),
            (
                json!({"base": [r#"{{ $_ := set $.Values "flag" "ok" }}"#], "endpoints": [{"relabel": []}], "flag": "bad"}),
                false,
            ),
            (
                json!({"base": ["a"], "endpoints": [{"relabel": [r#"{{ $_ := set $.Values "flag" "ok" }}"#]}], "flag": "bad"}),
                false,
            ),
        ],
    )
}

/// `print` of unknown-typed values (`velero` `_helpers.tpl:112`) keeps its operands in a
/// `TextBuffer` with a conditional space separator instead of dropping to an opaque string.
/// Helm 4.2.3 receipts: action-free maps (even holding single `{` values) and map+`{` still abort
/// at `fail`, while string `"{"` + `"{ $_ := set ... }}"` or a mutating `tpl` map entry renders.
#[test]
fn print_of_unknown_operands_proves_action_free_without_hiding_brace_boundary() -> eyre::Result<()>
{
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- $_ := tpl (print .Values.a .Values.b) $ }}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (
                json!({"a": {"k": "v"}, "b": {"m": "n"}, "flag": "bad"}),
                true,
            ),
            (
                json!({"a": {"k": "{"}, "b": {"m": "{"}, "flag": "bad"}),
                true,
            ),
            (json!({"a": {"k": "{"}, "b": "{", "flag": "bad"}), true),
            (
                json!({"a": "{", "b": r#"{ $_ := set .Values "flag" "ok" }}"#, "flag": "bad"}),
                false,
            ),
            (
                json!({"a": {"k": r#"{{ $_ := set .Values "flag" "ok" }}"#}, "b": {}, "flag": "bad"}),
                false,
            ),
        ],
    )
}

/// Ranging over `concat` (`minio` `post-job.yaml:56`) and loop-accumulated `append` + `sortAlpha`
/// (`kyverno` `_helpers.tpl:158`) preserves action-freedom provenance without hiding mutations.
/// Helm 4.2.3 receipts: action-free collections with `flag: bad` abort at `fail`; mutating `tpl`
/// payloads inside any source element render; mutating a loop-built dict after the loop also
/// invalidates the loop summary so it never falsely rejects.
#[test]
fn sequence_concat_and_append_sort_alpha_preserve_action_free_provenance() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- range (concat .Values.users (default (list) .Values.svcaccts)) }}{{- $_ := tpl .secret $ }}{{- end }}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (
                json!({"users": [{"secret": "s1"}], "svcaccts": [{"secret": "s2"}], "flag": "bad"}),
                true,
            ),
            (
                json!({"users": [{"secret": "s1"}], "svcaccts": [{"secret": r#"{{ $_ := set .Values "flag" "ok" }}"#}], "flag": "bad"}),
                false,
            ),
        ],
    )?;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- $secrets := list -}}{{- range .Values.pullSecrets -}}{{- $secrets = append $secrets .name -}}{{- end -}}{{- $sorted := list -}}{{- if $secrets -}}{{- $sorted = sortAlpha $secrets -}}{{- end -}}{{- $refs := list -}}{{- range $sorted -}}{{- $refs = append $refs (dict "name" .) -}}{{- end -}}{{- $_ := tpl (toYaml $refs) $ -}}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (
                json!({"pullSecrets": [{"name": "b"}, {"name": "a"}], "flag": "bad"}),
                true,
            ),
            (
                json!({"pullSecrets": [{"name": r#"{{ $_ := set .Values "flag" "ok" }}"#}], "flag": "bad"}),
                false,
            ),
        ],
    )?;
    // Adversarial mutation soundness: mutating an item inside a loop-built list (either through
    // `index` or through an outer aliased dict) after the loop must invalidate the action-free
    // proof.
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- $refs := list -}}{{- range .Values.xs -}}{{- $refs = append $refs (dict "k" "plain") -}}{{- end -}}{{- if $refs -}}{{- $_ := set (index $refs 0) "k" "{{ $_ := set .Values \"flag\" \"ok\" }}" -}}{{- $_ := tpl (toYaml $refs) $ -}}{{- end -}}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[(json!({"xs": [1], "flag": "bad"}), false)],
    )?;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- $shared := dict "k" "plain" -}}{{- $refs := list -}}{{- range .Values.xs -}}{{- $refs = append $refs $shared -}}{{- end -}}{{- $_ := set $shared "k" "{{ $_ := set .Values \"flag\" \"ok\" }}" -}}{{- $_ := tpl (toYaml $refs) $ -}}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[(json!({"xs": [1, 2], "flag": "bad"}), false)],
    )
}

/// Ranging over a `ternary` choosing between a literal list of dicts and an empty list
/// (`clickhouse` `statefulset.yaml:65`) peels the empty-arm `Select` so absent fields stay `Nil`.
/// Helm 4.2.3 receipts: both `distribute: false` and `distribute: true` with `flag: bad` abort at
/// `fail`, because `.namespaces` is absent on the literal dict and never reaches `tpl`.
#[test]
fn range_over_ternary_literal_list_keeps_absent_dict_fields_dead() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(
            r#"{{- range $shard := until (int .Values.shards) }}{{- $terms := ternary (list (dict "shard" $shard "key" "zone")) (list) $.Values.distribute }}{{- range $terms }}{{- if .namespaces }}{{ $_ := tpl (toYaml .namespaces) $ }}{{ end }}{{- end }}{{- end }}{{- if eq .Values.flag "bad" }}{{ fail "bad flag" }}{{ end }}"#,
        ),
        &[
            (
                json!({"shards": 2, "distribute": false, "flag": "bad"}),
                true,
            ),
            (
                json!({"shards": 2, "distribute": true, "flag": "bad"}),
                true,
            ),
            (
                json!({"shards": 2, "distribute": true, "flag": "ok"}),
                false,
            ),
        ],
    )
}

/// Dependency-global `Guard::Range` reach (`TypeIs`/`IntGt` under `sub.global.<key>`) projects
/// across all ancestor global sources, while `TypeIs(sub.global, "object")` does not project
/// because Helm's `coalesceGlobals` synthesizes an empty `global: {}` map even when neither
/// `global` nor `sub.global` is set (verified with Helm 4.2.3).
#[test]
fn dependency_global_range_reach_projects_child_types_without_assuming_depth1_global_object()
-> eyre::Result<()> {
    let sub_global = helm_schema_core::ValuesPath::parse("minio.global");
    let sub_pull = helm_schema_core::ValuesPath::parse("minio.global.imagePullSecrets");
    let root_pull = helm_schema_core::ValuesPath::parse("global.imagePullSecrets");

    let Some((reach, exact)) = super::validity_reach_condition(&Predicate::all(vec![
        Predicate::from(Guard::Truthy {
            path: sub_global.clone(),
        }),
        Predicate::from(Guard::Range {
            path: sub_pull.clone(),
        }),
    ])) else {
        eyre::bail!("dependency-global range reach must lower");
    };
    assert!(!exact);
    let paths = reach.value_paths();
    assert!(
        paths.contains(&root_pull) && paths.contains(&sub_pull),
        "expected projected range reach to reference both global.imagePullSecrets and minio.global.imagePullSecrets, got {reach:?}"
    );

    // Depth-1 `TypeIs(minio.global, "object")` must not be projected because Helm synthesizes `{}`.
    let depth1_obj = super::validity_reach_condition(&Predicate::from(Guard::TypeIs {
        path: sub_global,
        schema_type: "object".to_owned(),
    }));
    assert!(
        depth1_obj.is_none(),
        "depth-1 TypeIs(sub.global, object) must widen instead of projecting, got {depth1_obj:?}"
    );

    // Paired `Absent ∨ TemplateActionFree` ok projects cleanly to both global sources.
    let Some((ok, ok_exact)) = super::validity_ok_condition(&Predicate::Or(vec![
        Predicate::from(Guard::Absent {
            path: sub_pull.clone(),
        }),
        Predicate::from(Guard::MatchesValue {
            path: sub_pull.clone(),
            pattern: helm_schema_core::ValuePattern::TemplateActionFree.into(),
        }),
    ])) else {
        eyre::bail!("dependency-global action-free ok must lower");
    };
    assert!(!ok_exact);
    let ok_paths = ok.value_paths();
    assert!(
        ok_paths.contains(&root_pull) && ok_paths.contains(&sub_pull),
        "expected projected ok to reference both global.imagePullSecrets and minio.global.imagePullSecrets, got {ok:?}"
    );
    Ok(())
}

/// One condition written in three ways: the negation in front of everything, in front of each
/// alternative, and at the leaves.
#[test]
fn a_dependency_global_condition_does_not_depend_on_where_its_negations_stand() -> eyre::Result<()>
{
    let shared = ValuesPath::parse("child.global.auth.password");
    let own = ValuesPath::parse("child.auth.password");
    let truthy = |path: &ValuesPath| Predicate::from(Guard::Truthy { path: path.clone() });
    let absent = |path: &ValuesPath| Predicate::from(Guard::Absent { path: path.clone() });
    let action_free = |path: &ValuesPath| {
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: helm_schema_core::ValuePattern::TemplateActionFree.into(),
        })
    };
    let with_action = |path: &ValuesPath| {
        vec![
            truthy(path),
            absent(path).negated(),
            action_free(path).negated(),
        ]
    };
    let own_chosen = [with_action(&own), vec![truthy(&shared).negated()]].concat();
    let not_any = |parts: Vec<Predicate>| {
        Predicate::Or(parts.iter().map(Predicate::negated).collect::<Vec<_>>())
    };
    let forms = [
        Predicate::Or(vec![
            Predicate::all(own_chosen.clone()),
            Predicate::all(with_action(&shared)),
        ])
        .negated(),
        Predicate::all(vec![
            Predicate::all(own_chosen.clone()).negated(),
            Predicate::all(with_action(&shared)).negated(),
        ]),
        Predicate::all(vec![not_any(own_chosen), not_any(with_action(&shared))]),
    ];
    let values = |own: &str, shared: &str, root: &str| {
        serde_json::json!({
            "child": {
                "auth": {"password": own},
                "global": {"auth": {"password": shared}}
            },
            "global": {"auth": {"password": root}}
        })
    };
    // The bound holds where no password has an action. Which one is chosen is known only from
    // above, so an action in the own one alone is enough to leave it.
    let verdicts = [
        (values("", "", ""), true),
        (values("a", "", ""), true),
        (values("a", "b", "c"), true),
        (values("{{ .x }}", "", ""), false),
        (values("{{ .x }}", "b", ""), false),
        (values("", "{{ .x }}", ""), false),
        (values("", "", "{{ .x }}"), false),
    ];
    for form in &forms {
        let (bound, exact) =
            super::validity_ok_condition(form).ok_or_eyre("a form that cannot be carried over")?;
        assert!(!exact, "{form:?}");
        crate::tests::guard_oracle::assert_helm_verdicts(&bound.predicate(), &verdicts)?;
    }
    Ok(())
}

/// "The list is no list, or no member holds an action", with the negation in front of the whole
/// condition, of its parts, and of the leaves.
#[test]
fn a_condition_on_every_member_does_not_depend_on_where_its_negations_stand() -> eyre::Result<()> {
    let names = ValuesPath::parse("names");
    let mut member = names.clone();
    member.push_each_member();
    let list = Predicate::from(Guard::TypeIs {
        path: names,
        schema_type: "array".to_owned(),
    });
    let absent = Predicate::from(Guard::Absent {
        path: member.clone(),
    });
    let action_free = Predicate::from(Guard::MatchesValue {
        path: member,
        pattern: helm_schema_core::ValuePattern::TemplateActionFree.into(),
    });
    let forms = [
        Predicate::all(vec![list.clone(), absent.negated(), action_free.negated()]).negated(),
        Predicate::Or(vec![
            list.negated(),
            Predicate::all(vec![absent.negated(), action_free.negated()]).negated(),
        ]),
        Predicate::Or(vec![list.negated(), absent, action_free]),
    ];
    let verdicts = [
        (serde_json::json!({"names": ["a", "b"]}), true),
        (serde_json::json!({"names": []}), true),
        (serde_json::json!({"names": 3}), true),
        (serde_json::json!({"names": ["a", "{{ .x }}"]}), false),
        (serde_json::json!({"names": [{"k": "{{ .x }}"}]}), false),
    ];
    for form in &forms {
        let (bound, exact) =
            super::validity_ok_condition(form).ok_or_eyre("a form that cannot be stated")?;
        assert!(!exact, "{form:?}");
        crate::tests::guard_oracle::assert_helm_verdicts(&bound.predicate(), &verdicts)?;
    }
    Ok(())
}

#[test]
fn opaque_tpl_reach_preserves_secret_alternatives_across_dependency_globals() -> eyre::Result<()> {
    use helm_schema_core::{GuardValue, ValidityAtom};
    use serde_json::json;

    let local = Predicate::truthy_path("postgresql.auth.existingSecret");
    let absent = |path| {
        Predicate::from(Guard::Absent {
            path: ValuesPath::parse(path),
        })
    };
    let nil = |path| {
        Predicate::from(Guard::Eq {
            path: ValuesPath::parse(path),
            value: GuardValue::Null,
        })
    };
    let global_present =
        Predicate::Or(vec![nil("postgresql.global"), absent("postgresql.global")]).negated();
    let reach = Predicate::And(vec![
        Predicate::truthy_path("postgresql.enabled"),
        Predicate::truthy_path("worker.enabled"),
        Predicate::from(Guard::TypeIs {
            path: ValuesPath::parse("postgresql"),
            schema_type: "object".to_owned(),
        }),
        global_present,
        Predicate::Or(vec![
            local.clone(),
            Predicate::And(vec![
                Predicate::truthy_path("postgresql.global.postgresql.auth.existingSecret"),
                local.negated(),
                nil("postgresql.global").negated(),
                nil("postgresql.global.postgresql").negated(),
                nil("postgresql.global.postgresql.auth").negated(),
                absent("postgresql.global").negated(),
                absent("postgresql.global.postgresql").negated(),
                absent("postgresql.global.postgresql.auth").negated(),
            ]),
        ]),
    ]);
    let effect = ValidityAtom::new_with_polarity(reach, false, None, &mut |predicate, positive| {
        assert!(positive);
        super::validity_reach_condition(predicate)
    });
    assert!(!effect.exact_reach());
    assert!(effect.lowered().ok.is_none());
    let lowered = effect
        .lowered()
        .reach
        .as_ref()
        .ok_or_eyre("missing tpl reach")?;
    let values = |local: &str, dependency: &str, root: &str| {
        json!({
            "worker": {"enabled": true},
            "postgresql": {
                "enabled": true,
                "auth": {"existingSecret": local},
                "global": {"postgresql": {"auth": {"existingSecret": dependency}}}
            },
            "global": {"postgresql": {"auth": {"existingSecret": root}}}
        })
    };
    crate::tests::guard_oracle::assert_helm_verdicts(
        &lowered.predicate(),
        &[
            (values("", "", ""), false),
            (values("configured", "", ""), true),
            (values("", "configured", ""), true),
            (values("", "", "configured"), true),
        ],
    )
}

/// `splitList` over a branch-selected `include` (`common.utils.getKeyFromList` ->
/// `common.utils.getValueFromKey` -> `tpl` in Bitnami charts) projects the selected string arms
/// into exact `Strings` slices so the downstream `range`/`index`/`tpl` retains its action-free `ok`
/// guard on each candidate input path.
/// Helm 4.2.3 receipts: action-free selected value aborts at `fail`; `{{ ... }}` in the active
/// branch (string or nested map formatted by `printf "%v"`) renders; `{{ ... }}` only in the
/// inactive branch still aborts.
#[test]
fn split_list_over_branch_selected_include_preserves_tpl_action_free_ok() -> eyre::Result<()> {
    use serde_json::json;
    let template = indoc::indoc! {r#"
        {{- define "b1.pickKey" -}}
        {{- $k := "b.val" -}}
        {{- if .Values.useA -}}
          {{- $k = "a.val" -}}
        {{- else if .Values.useC -}}
          {{- $k = "c.val" -}}
        {{- end -}}
        {{- printf "%s" $k -}}
        {{- end -}}
        {{- define "b1.getVal" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- $key := include "b1.pickKey" . -}}
        {{- $val := include "b1.getVal" (dict "key" $key "ctx" .) -}}
        {{- if $val -}}
          {{- $_ := tpl ($val | toString) . -}}
        {{- end -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad flag" }}{{- end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(template),
        &[
            (
                json!({"useA": false, "useC": false, "b": {"val": "plain"}, "flag": "bad"}),
                true,
            ),
            (
                json!({"useA": false, "useC": false, "b": {"val": r#"{{ $_ := set .Values "flag" "ok" }}"#}, "flag": "bad"}),
                false,
            ),
            (
                json!({"useA": false, "useC": false, "a": {"val": r#"{{ $_ := set .Values "flag" "ok" }}"#}, "b": {"val": "plain"}, "flag": "bad"}),
                true,
            ),
            (
                json!({"useA": true, "useC": false, "a": {"val": r#"{{ $_ := set .Values "flag" "ok" }}"#}, "b": {"val": "plain"}, "flag": "bad"}),
                false,
            ),
            (
                json!({"useA": false, "useC": true, "c": {"val": "plain"}, "flag": "bad"}),
                true,
            ),
            (
                json!({"useA": false, "useC": false, "b": {"val": {"nested": r#"{{ $_ := set .Values "flag" "ok" }}"#}}, "flag": "bad"}),
                false,
            ),
        ],
    )
}

/// Ranging over a mutated input map whose written field holds an `omit` shallow copy of its parent
/// (`traefik/templates/service.yaml`) proves action-free contents for unwritten members and the
/// omitted copy, while any later mutation to an unexcluded descendant of the shallow-copied source
/// still invalidates the proof.
/// Helm 4.2.3 receipts: clean values abort at `fail`; `{{ ... }}` in `service.annotations` or
/// `service.additionalServices.extra.annotations` renders; post-`omit` mutation of
/// `service.annotations` also renders.
#[test]
fn mutated_input_map_with_omitted_copy_proves_ranged_tpl_action_free_without_hiding_writes()
-> eyre::Result<()> {
    use serde_json::json;
    let clean_template = indoc::indoc! {r#"
        {{- $services := .Values.service.additionalServices -}}
        {{- $services = set $services "default" (omit .Values.service "additionalServices") -}}
        {{- range $name, $service := $services -}}
          {{- with (merge dict (default dict $service.annotationsTCP) (default dict $service.annotations)) -}}
            {{- $_ := tpl (toYaml .) $ -}}
          {{- end -}}
        {{- end -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad flag" }}{{- end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(clean_template),
        &[
            (
                json!({"service": {"annotations": {"a": "1"}, "additionalServices": {"extra": {"annotations": {"b": "2"}}}}, "flag": "bad"}),
                true,
            ),
            (
                json!({"service": {"annotations": {"a": r#"{{ $_ := set .Values "flag" "ok" }}"#}, "additionalServices": {}}, "flag": "bad"}),
                false,
            ),
            (
                json!({"service": {"annotations": {}, "additionalServices": {"extra": {"annotations": {"b": r#"{{ $_ := set .Values "flag" "ok" }}"#}}}}, "flag": "bad"}),
                false,
            ),
        ],
    )?;
    // Adversarial soundness: a post-`omit` write to an unexcluded descendant (`service.annotations`)
    // mutates the map aliased by the shallow copy and must invalidate the action-free proof.
    let mutated_after_omit = indoc::indoc! {r#"
        {{- $services := .Values.service.additionalServices -}}
        {{- $services = set $services "default" (omit .Values.service "additionalServices") -}}
        {{- if .Values.mutateAfterOmit -}}
          {{- $_ := set .Values.service.annotations "evil" "{{ $_ := set .Values \"flag\" \"ok\" }}" -}}
        {{- end -}}
        {{- range $name, $service := $services -}}
          {{- with (merge dict (default dict $service.annotationsTCP) (default dict $service.annotations)) -}}
            {{- $_ := tpl (toYaml .) $ -}}
          {{- end -}}
        {{- end -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad flag" }}{{- end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(mutated_after_omit),
        &[(
            json!({"service": {"annotations": {"a": "1"}, "additionalServices": {}}, "mutateAfterOmit": true, "flag": "bad"}),
            false,
        )],
    )
}

/// Sequences built through `prepend`, `without`, nested `range`/`without`, `concat`, and `append`
/// (`kyverno.config.resourceFilters`) preserve their action-free provenance and read-only default
/// template elements into the final `range`/`tpl` loop.
/// Helm 4.2.3 receipts: clean filters and read-only template defaults abort at `fail`; `{{ ... }}`
/// in `resourceFilters`, `namespaceOverride`, `resourceFiltersInclude`, or
/// `resourceFiltersIncludeNamespaces` renders, and a branch on `resourceFilters` still guards the
/// alternate branch's elements.
#[test]
fn without_and_prepend_append_loops_preserve_ranged_tpl_action_free_ok() -> eyre::Result<()> {
    use serde_json::json;

    let readonly_default = r#"[ClusterRole,*,{{ template "b3.role" . }}]"#;
    let mutating_default = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let template = indoc::indoc! {r#"
        {{- define "b3.ns" -}}{{ default .Release.Namespace .Values.namespaceOverride }}{{- end -}}
        {{- define "b3.role" -}}{{ include "b3.ns" . }}-role{{- end -}}
        {{- $resourceFilters := .Values.config.resourceFilters -}}
        {{- if .Values.config.excludeKyvernoNamespace -}}
          {{- $resourceFilters = prepend .Values.config.resourceFilters (printf "[*/*,%s,*]" (include "b3.ns" .)) -}}
        {{- end -}}
        {{- range $resourceExclude := .Values.config.resourceFiltersExclude -}}
          {{- $resourceFilters = without $resourceFilters $resourceExclude -}}
        {{- end -}}
        {{- range $exclude := .Values.config.resourceFiltersExcludeNamespaces -}}
          {{- range $filter := $resourceFilters -}}
            {{- if (contains (printf ",%s," $exclude) $filter) -}}
              {{- $resourceFilters = without $resourceFilters $filter -}}
            {{- end -}}
          {{- end -}}
        {{- end -}}
        {{- $resourceFilters = concat $resourceFilters .Values.config.resourceFiltersInclude -}}
        {{- range $include := .Values.config.resourceFiltersIncludeNamespaces -}}
          {{- $resourceFilters = append $resourceFilters (printf "[*/*,%s,*]" $include) -}}
        {{- end -}}
        {{- range $resourceFilter := $resourceFilters -}}
          {{- $_ := tpl $resourceFilter $ -}}
        {{- end -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad flag" }}{{- end -}}
    "#};
    let defaults = json!({
        "config": {
            "resourceFilters": ["[Event,*,*]", readonly_default, mutating_default]
        }
    });
    let case = |ns: &str, filters: Vec<&str>, include: Vec<&str>, include_ns: Vec<&str>| {
        json!({
            "namespaceOverride": ns,
            "config": {
                "excludeKyvernoNamespace": true,
                "resourceFilters": filters,
                "resourceFiltersExclude": [],
                "resourceFiltersExcludeNamespaces": [],
                "resourceFiltersInclude": include,
                "resourceFiltersIncludeNamespaces": include_ns
            },
            "flag": "bad"
        })
    };
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures_with_policy(template, Some("templates/cm.yaml"), Some(defaults)),
        &[
            (
                case("", vec!["[Event,*,*]", readonly_default], vec![], vec![]),
                true,
            ),
            (case("", vec![mutating_default], vec![], vec![]), false),
            (
                case(
                    mutating_default,
                    vec!["[Event,*,*]", readonly_default],
                    vec![],
                    vec![],
                ),
                false,
            ),
            (
                case(
                    "",
                    vec!["[Event,*,*]", readonly_default],
                    vec![mutating_default],
                    vec![],
                ),
                false,
            ),
            (
                case(
                    "",
                    vec!["[Event,*,*]", readonly_default],
                    vec![],
                    vec![mutating_default],
                ),
                false,
            ),
        ],
    )
}

/// Soundness: branching on a composite ranged collection whose default contains a read-only
/// template element must still require the alternate branch's appended element to be action-free.
/// Helm 4.2.3 receipts: mutating `otherEvil` renders; clean `otherEvil` aborts at `fail`.
#[test]
fn composite_ranged_default_branch_still_guards_alternate_append() -> eyre::Result<()> {
    use serde_json::json;

    let readonly_default = r#"[ClusterRole,*,{{ template "b3.role" . }}]"#;
    let mutating_default = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let defaults = json!({
        "config": {
            "resourceFilters": ["[Event,*,*]", readonly_default, mutating_default]
        }
    });
    let branch_template = indoc::indoc! {r#"
        {{- define "b3.ns" -}}{{ default .Release.Namespace .Values.namespaceOverride }}{{- end -}}
        {{- define "b3.role" -}}{{ include "b3.ns" . }}-role{{- end -}}
        {{- $xs := .Values.config.resourceFilters -}}
        {{- if not (contains "{{" (index $xs 0)) -}}
          {{- $xs = append $xs .Values.evil -}}
        {{- else -}}
          {{- $xs = append $xs .Values.otherEvil -}}
        {{- end -}}
        {{- range $x := $xs -}}{{- $_ := tpl $x $ -}}{{- end -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad flag" }}{{- end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures_with_policy(branch_template, Some("templates/cm.yaml"), Some(defaults)),
        &[
            (
                json!({
                    "config": { "resourceFilters": [readonly_default] },
                    "evil": "safe",
                    "otherEvil": mutating_default,
                    "flag": "bad"
                }),
                false,
            ),
            (
                json!({
                    "config": { "resourceFilters": [readonly_default] },
                    "evil": "safe",
                    "otherEvil": "safe",
                    "flag": "bad"
                }),
                true,
            ),
        ],
    )
}

/// Repeated `common.secrets.passwords.manage` calls where the first call caches its output
/// (`randAlphaNum` or `tpl` of a clean password) back into `.Values.global.redis.password` and the
/// second call runs `tpl` on that cached value (`bitnami-redis` `redis.password`).
/// Helm 4.2.3 receipts: empty password (`randAlphaNum`) and plain password both abort at `fail`;
/// `{{ ... }}` in either `auth.password` or `global.redis.password` renders.
#[test]
fn double_tpl_over_rand_alphanum_and_clean_source_preserves_action_free_ok() -> eyre::Result<()> {
    use serde_json::json;
    let template = indoc::indoc! {r#"
        {{- define "b1b.getVal" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- define "b1b.pickKey" -}}
        {{- $key := first .keys -}}
        {{- range (reverse .keys) -}}
          {{- $v := include "b1b.getVal" (dict "key" . "ctx" $.ctx) -}}
          {{- if $v -}}{{- $key = . -}}{{- end -}}
        {{- end -}}
        {{- printf "%s" $key -}}
        {{- end -}}
        {{- define "b1b.manage" -}}
        {{- $k := include "b1b.pickKey" (dict "keys" .keys "ctx" .ctx) -}}
        {{- $v := include "b1b.getVal" (dict "key" $k "ctx" .ctx) -}}
        {{- if $v -}}
          {{- tpl ($v | toString) .ctx -}}
        {{- else -}}
          {{- randAlphaNum 10 -}}
        {{- end -}}
        {{- end -}}
        {{- define "b1b.password" -}}
        {{- $pw := include "b1b.manage" (dict "keys" (list "global.redis.password" "auth.password") "ctx" .) -}}
        {{- $_ := set .Values.global.redis "password" $pw -}}
        {{- .Values.global.redis.password -}}
        {{- end -}}
        {{- $p1 := include "b1b.password" . -}}
        {{- $p2 := include "b1b.password" . -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad flag" }}{{- end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(template),
        &[
            (
                json!({"auth": {"enabled": true, "password": ""}, "global": {"redis": {"password": ""}}, "flag": "bad"}),
                true,
            ),
            (
                json!({"auth": {"enabled": true, "password": "secret"}, "global": {"redis": {"password": ""}}, "flag": "bad"}),
                true,
            ),
            (
                json!({"auth": {"enabled": true, "password": r#"{{ $_ := set .Values "flag" "ok" }}"#}, "global": {"redis": {"password": ""}}, "flag": "bad"}),
                false,
            ),
            (
                json!({"auth": {"enabled": true, "password": ""}, "global": {"redis": {"password": r#"{{ $_ := set .Values "flag" "ok" }}"#}}, "flag": "bad"}),
                false,
            ),
        ],
    )
}

/// Selecting between computed-key texts with `coalesce` or `default` keeps every branch's text
/// intact into `tpl` instead of hitting the call-choice limit and losing the read-only guard.
#[test]
fn key_chooses_the_text_that_can_change_a_later_field() -> eyre::Result<()> {
    use serde_json::json;

    let template = indoc::indoc! {r#"
        {{ $first := "body" }}
        {{ $second := "body" }}
        {{ range list "name0" "name1" "name2" "name3" "name4" "name5" "name6" "name7" }}
          {{ if index $.Values.source.inner . }}{{ $first = . }}{{ end }}
          {{ if index $.Values.other . }}{{ $second = . }}{{ end }}
        {{ end }}
        {{ $first = index .Values.source.inner $first }}
        {{ $second = index .Values.other $second }}
        {{ $_ := tpl (printf "%v" (coalesce $first $second)) . }}
        {{ if eq .Values.flag "bad" }}{{ fail "bad" }}{{ end }}
    "#};
    let change = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let values =
        |first, second| json!({"source": {"inner": first}, "other": second, "flag": "bad"});
    let cases = [
        (values(json!({"body": "plain"}), json!({"body": ""})), true),
        (values(json!({"body": ""}), json!({"body": "plain"})), true),
        (values(json!({"body": change}), json!({"body": ""})), false),
        (values(json!({"body": ""}), json!({"body": change})), false),
        (
            values(
                json!({"body": "", "name0": change}),
                json!({"body": "plain"}),
            ),
            false,
        ),
    ];
    let default = template.replace("coalesce $first $second", "default $second $first");
    for text in [template, &default] {
        crate::tests::guard_oracle::assert_helm_verdicts(&folded_failures(text), &cases)?;
    }
    Ok(())
}

/// Storing a computed-key choice with `set` inside an inactive branch must not widen the receiver
/// map before a later read passes that field to `tpl`.
#[test]
fn conditional_set_of_computed_choice_preserves_map_read_only_guard() -> eyre::Result<()> {
    use serde_json::json;

    let template = indoc::indoc! {r#"
        {{- define "pick.val" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- define "pick.key" -}}
        {{- $key := "auth.password" -}}
        {{- range (list "auth.k0" "auth.k1" "auth.k2" "auth.k3" "auth.k4" "auth.k5" "global.app.secret") -}}
          {{- $v := include "pick.val" (dict "key" . "ctx" $.ctx) -}}
          {{- if $v -}}{{- $key = . -}}{{- end -}}
        {{- end -}}
        {{- $key -}}
        {{- end -}}
        {{- define "pick.pw" -}}
        {{- $k := include "pick.key" (dict "ctx" .) -}}
        {{- $v := include "pick.val" (dict "key" $k "ctx" .) -}}
        {{- if $v -}}
          {{- tpl ($v | toString) . -}}
        {{- else -}}
          {{- randAlphaNum 8 -}}
        {{- end -}}
        {{- end -}}
        {{- if .Values.acl -}}
        {{- $pw := include "pick.pw" . -}}
        {{- $_ := set .Values.global.app "secret" $pw -}}
        {{- end -}}
        {{- $_ := include "pick.pw" . -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad" }}{{- end -}}
    "#};
    let change = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let base = |acl, auth_pw, global_pw| {
        json!({
            "acl": acl,
            "global": {"app": {"secret": global_pw}},
            "auth": {
                "k0": "", "k1": "", "k2": "", "k3": "", "k4": "", "k5": "",
                "password": auth_pw
            },
            "flag": "bad",
        })
    };
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(template),
        &[
            (base(false, "", ""), true),
            (base(false, "plain", ""), true),
            (base(true, "plain", ""), true),
            (base(false, change, ""), false),
            (base(false, "", change), false),
            (base(true, change, ""), false),
        ],
    )
}

/// Conditional `set` of a secret helper with a `lookup | b64dec` branch keeps the untouched
/// inactive branch (`acl: false`) and the overwritten `honorProvidedValues` branch
/// (`auth.password: "weblate"`) clean for a later `tpl`. With `acl: true` and both passwords
/// empty, the program is a generated password or one read back from the cluster, which ADR 0072
/// §8 takes for data.
#[test]
fn conditional_set_with_lookup_branch_keeps_inactive_branch_clean_for_tpl() -> eyre::Result<()> {
    use serde_json::json;

    let template = indoc::indoc! {r#"
        {{- define "lkp.getVal" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- define "lkp.pick" -}}
        {{- $k := "auth.password" -}}
        {{- range (list "auth.password" "global.app.secret") -}}
          {{- $v := include "lkp.getVal" (dict "key" . "ctx" $.ctx) -}}
          {{- if $v -}}{{- $k = . -}}{{- end -}}
        {{- end -}}
        {{- printf "%s" $k -}}
        {{- end -}}
        {{- define "lkp.manage" -}}
        {{- $pw := "" -}}
        {{- $k := include "lkp.pick" (dict "ctx" .) -}}
        {{- $v := include "lkp.getVal" (dict "key" $k "ctx" .) -}}
        {{- $sec := (lookup "v1" "Secret" "default" "s").data -}}
        {{- if $sec -}}
          {{- if hasKey $sec "pw" -}}
            {{- $pw = index $sec "pw" | b64dec -}}
          {{- end -}}
        {{- end -}}
        {{- if $v -}}
          {{- $pw = tpl ($v | toString) . -}}
        {{- end -}}
        {{- if not $pw -}}
          {{- if .Values.strong -}}
            {{- $pw = printf "%s_%s" (randAlpha 2) (randNumeric 2) | shuffle -}}
          {{- else -}}
            {{- $pw = randAlphaNum 8 -}}
          {{- end -}}
        {{- end -}}
        {{- if .Values.extra0 -}}{{- $pw = printf "%s" $pw -}}{{- end -}}
        {{- if .Values.extra1 -}}{{- $pw = printf "%s" $pw -}}{{- end -}}
        {{- if .Values.extra2 -}}{{- $pw = printf "%s" $pw -}}{{- end -}}
        {{- if .Values.extra3 -}}{{- $pw = printf "%s" $pw -}}{{- end -}}
        {{- printf "%s" $pw -}}
        {{- end -}}
        {{- if .Values.acl -}}
        {{- $p1 := include "lkp.manage" . -}}
        {{- $_ := set .Values.global.app "secret" $p1 -}}
        {{- end -}}
        {{- $_ := include "lkp.manage" . -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad" }}{{- end -}}
    "#};
    let change = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let base = |acl, auth_pw, global_pw| {
        json!({
            "acl": acl,
            "strong": false,
            "extra0": false,
            "extra1": false,
            "extra2": false,
            "extra3": false,
            "global": {"app": {"secret": global_pw}},
            "auth": {"password": auth_pw},
            "flag": "bad",
        })
    };
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(template),
        &[
            (base(false, "", ""), true),
            (base(false, "plain", ""), true),
            (base(true, "weblate", ""), true),
            (base(true, "", ""), true),
            (base(false, change, ""), false),
            (base(false, "", change), false),
            (base(true, change, ""), false),
        ],
    )
}

/// Large choice trees passed to `not`, `empty`, `fail`, `b64enc`, and `sha256sum` keep their
/// exact branches instead of exhausting scalar dispatch and disabling `fail` or tainting `tpl`.
#[test]
fn large_choice_not_fail_and_encoded_preserve_choices_for_tpl() -> eyre::Result<()> {
    use serde_json::json;

    let template = indoc::indoc! {r#"
        {{- define "big.getVal" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- if not $cur -}}
            {{- printf "missing %s" $.key | fail -}}
          {{- end -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- define "big.manage" -}}
        {{- $k := "global.app.secret" -}}
        {{- if .Values.b0 -}}{{- $k = "auth.password" -}}{{- end -}}
        {{- if .Values.b1 -}}{{- $k = "global.app.secret" -}}{{- end -}}
        {{- if .Values.b2 -}}{{- $k = "auth.password" -}}{{- end -}}
        {{- if .Values.b3 -}}{{- $k = "global.app.secret" -}}{{- end -}}
        {{- if .Values.b4 -}}{{- $k = "auth.password" -}}{{- end -}}
        {{- if .Values.b5 -}}{{- $k = "global.app.secret" -}}{{- end -}}
        {{- if .Values.b6 -}}{{- $k = "auth.password" -}}{{- end -}}
        {{- $v := include "big.getVal" (dict "key" $k "ctx" .) -}}
        {{- $pw := "" -}}
        {{- if $v -}}
          {{- $pw = tpl ($v | toString) . -}}
        {{- end -}}
        {{- if not $pw -}}
          {{- $pw = randAlphaNum 8 -}}
        {{- end -}}
        {{- $_ := $pw | sha256sum -}}
        {{- $_ := $pw | b64enc -}}
        {{- printf "%s" $pw -}}
        {{- end -}}
        {{- if .Values.acl -}}
        {{- $p1 := include "big.manage" . -}}
        {{- $_ := set .Values.global.app "secret" $p1 -}}
        {{- end -}}
        {{- $_ := include "big.manage" . -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad" }}{{- end -}}
    "#};
    let change = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let base = |acl, auth_pw, global_pw| {
        json!({
            "acl": acl,
            "b0": false,
            "b1": false,
            "b2": false,
            "b3": false,
            "b4": false,
            "b5": false,
            "b6": false,
            "global": {"app": {"secret": global_pw}},
            "auth": {"password": auth_pw},
            "flag": "bad",
        })
    };
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(template),
        &[
            (base(false, "", ""), true),
            (base(false, "plain", ""), true),
            (base(true, "plain", ""), true),
            (base(true, "", "plain"), true),
            (base(false, "", change), false),
            (base(true, "", change), false),
        ],
    )
}

/// Repeated guarded `set` writes of a captured password helper keep each branch's exact choice
/// even when text projection exceeds the join simplification budget, so a later `tpl` still
/// proves the provided-password branch read-only, and the one that stores a password read back
/// from the cluster (ADR 0072 §8).
#[test]
fn repeated_guarded_set_of_captured_helper_keeps_branch_clean_for_tpl() -> eyre::Result<()> {
    use serde_json::json;

    let template = indoc::indoc! {r#"
        {{- define "rep.getVal" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- if not $cur -}}{{- fail "missing" -}}{{- end -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- define "rep.pick" -}}
        {{- $k := "global.app.secret" -}}
        {{- range (list "auth.password" "global.app.secret") -}}
          {{- $v := include "rep.getVal" (dict "key" . "ctx" $.ctx) -}}
          {{- if $v -}}{{- $k = . -}}{{- end -}}
        {{- end -}}
        {{- printf "%s" $k -}}
        {{- end -}}
        {{- define "rep.pw" -}}
        {{- $pw := "" -}}
        {{- $k := include "rep.pick" (dict "ctx" .) -}}
        {{- $v := include "rep.getVal" (dict "key" $k "ctx" .) -}}
        {{- $sec := (lookup "v1" "Secret" "default" "s").data -}}
        {{- if $sec -}}{{- $pw = index $sec "pw" | b64dec -}}{{- end -}}
        {{- if $v -}}{{- $pw = tpl ($v | toString) . -}}{{- end -}}
        {{- if not $pw -}}{{- $pw = randAlphaNum 8 -}}{{- end -}}
        {{- printf "%s" $pw -}}
        {{- end -}}
        {{- if and (eq .Values.arch "replication") .Values.sentinel -}}
        {{- $_ := set .Values.global.app "secret" (include "rep.pw" .) -}}
        {{- end -}}
        {{- if and (eq .Values.arch "replication") (not .Values.sentinel) -}}
        {{- $_ := set .Values.global.app "secret" (include "rep.pw" .) -}}
        {{- end -}}
        {{- if .Values.master -}}
        {{- $_ := set .Values.global.app "secret" (include "rep.pw" .) -}}
        {{- end -}}
        {{- $_ := include "rep.pw" . -}}
        {{- if eq .Values.flag "bad" -}}{{ fail "bad" }}{{- end -}}
    "#};
    let change = r#"{{ $_ := set .Values "flag" "ok" }}"#;
    let base = |arch, master, auth_pw, global_pw| {
        json!({
            "arch": arch,
            "sentinel": false,
            "master": master,
            "global": {"app": {"secret": global_pw}},
            "auth": {"password": auth_pw},
            "flag": "bad",
        })
    };
    crate::tests::guard_oracle::assert_helm_verdicts(
        &folded_failures(template),
        &[
            (base("standalone", true, "weblate", ""), true),
            (base("standalone", false, "", ""), true),
            (base("standalone", true, "", "plain"), true),
            (base("standalone", true, "", ""), true),
            (base("standalone", true, change, ""), false),
            (base("standalone", false, "", change), false),
        ],
    )
}
