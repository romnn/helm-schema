use crate::{
    ContractIr, ContractProvenance, ContractUse, Guard, GuardValue, ResourceRef, SourceSpan,
    SymbolicIrContext, ValueKind, YamlPath,
};
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{ConditionalGuard, Predicate};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

fn conditional_path(value: &str) -> helm_schema_core::ValuesPath {
    helm_schema_core::ValuesPath::parse(value)
}

fn absorb_captures(
    contract: &mut ContractIr,
    captures: impl IntoIterator<Item = crate::observed_facts::FailCapture>,
) {
    let mut observed_facts = crate::observed_facts::ObservedFacts::default();
    observed_facts.captures.extend(captures);
    contract.absorb_observed_facts(&observed_facts);
}

#[test]
fn contract_ir_finalization_keeps_default_guarded_render_site_over_bare_duplicate() {
    let mut contract = ContractIr::default();
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        Vec::new(),
        None,
    ));
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        vec![Guard::Default {
            path: helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        }],
        None,
    ));

    let value_uses = contract.finalize();
    let value_uses = value_uses.uses();

    sim_assert_eq!(have: value_uses.len(), want: 1);
    sim_assert_eq!(
        have: value_uses.first().map(ContractUse::single_guard_conjunction),
        want: Some(vec![Guard::Default {
            path: helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        }])
    );
}

#[test]
fn contract_ir_finalization_prefers_resource_claim_for_pathless_duplicate() {
    let mut contract = ContractIr::default();
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("nameOverride"),
        YamlPath(Vec::new()),
        ValueKind::Scalar,
        Vec::new(),
        None,
    ));
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("nameOverride"),
        YamlPath(Vec::new()),
        ValueKind::Scalar,
        Vec::new(),
        Some(ResourceRef::concrete(
            "v1".to_string(),
            "Service".to_string(),
        )),
    ));

    let value_uses = contract.finalize();
    let value_uses = value_uses.uses();

    sim_assert_eq!(have: value_uses.len(), want: 1);
    sim_assert_eq!(
        have: value_uses
            .first()
            .and_then(|value_use| value_use.resource.as_ref())
            .map(|resource| (resource.api_version.as_str(), resource.kind.as_str())),
        want: Some(("v1", "Service"))
    );
}

#[test]
fn contract_ir_keeps_dependency_use_separate_from_resource_claim() {
    let resource = ResourceRef::concrete("v1".to_string(), "Secret".to_string());
    let guards = vec![Guard::NotEq {
        path: helm_schema_core::ValuesPath::parse("auth.username"),
        value: GuardValue::string("postgres"),
    }];
    let mut contract = ContractIr::default();
    contract.push_dependency_use(ContractUse::with_provenances(
        helm_schema_core::ValuesPath::parse("auth.password"),
        YamlPath(Vec::new()),
        ValueKind::Scalar,
        guards.clone(),
        None,
        vec![ContractProvenance::new(
            "<inline:utils>",
            SourceSpan::new(1844, 2122),
            vec!["common.utils.getKeyFromList".to_string()],
        )],
    ));
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("auth.password"),
        YamlPath(Vec::new()),
        ValueKind::Scalar,
        guards,
        Some(resource),
    ));

    let value_uses = contract.finalize();
    let value_uses = value_uses.uses();

    sim_assert_eq!(have: value_uses.len(), want: 2);
    assert!(value_uses.iter().any(|value_use| {
        value_use.resource.is_none()
            && value_use
                .provenance
                .iter()
                .any(|site| site.helper_chain == vec!["common.utils.getKeyFromList".to_string()])
    }));
    assert!(
        value_uses
            .iter()
            .any(|value_use| value_use.resource.is_some())
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the single scenario compares path rewriting across every correlated contract field"
)]
fn contract_ir_maps_value_paths_without_touching_rendered_yaml_path() -> eyre::Result<()> {
    let mut contract = ContractIr::default();
    let mut contract_use = ContractUse::new(
        helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        vec![
            Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("serviceAccount.enabled"),
            },
            Guard::Or {
                paths: vec![
                    helm_schema_core::ValuesPath::parse("pod.enabled"),
                    helm_schema_core::ValuesPath::parse("global.enabled"),
                ],
            },
            Guard::AnyOf {
                alternatives: vec![
                    vec![Guard::Truthy {
                        path: helm_schema_core::ValuesPath::parse("serviceAccount.create"),
                    }],
                    vec![Guard::Eq {
                        path: helm_schema_core::ValuesPath::parse("serviceAccount.mode"),
                        value: crate::GuardValue::string("managed"),
                    }],
                ],
            },
        ],
        None,
    );
    contract_use.merge_layers = Some(helm_schema_core::MergeProjection::Selected {
        member: ConditionalGuard::AllOf(
            vec![
                ConditionalGuard::Truthy {
                    path: conditional_path("serviceAccount.name"),
                },
                ConditionalGuard::Truthy {
                    path: conditional_path("global.serviceAccount.name"),
                },
            ]
            .into(),
        ),
    });
    contract_use.omitted_members.insert(
        "automountServiceAccountToken".to_string(),
        vec![Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("serviceAccount.keepAutomount"),
        }],
    );
    contract.push(contract_use);

    contract.map_value_paths(|path| {
        if path
            .segments()
            .next()
            .and_then(helm_schema_core::Segment::literal)
            == Some("global")
        {
            path
        } else {
            helm_schema_core::ValuesPath::from_segments(
                std::iter::once(helm_schema_core::Segment::from("subchart"))
                    .chain(path.segments().cloned()),
            )
        }
    });

    let value_uses = contract.finalize();
    let value_uses = value_uses.uses();
    let value_use = value_uses.first().ok_or_eyre("mapped value use")?;

    sim_assert_eq!(
        have: value_use.source_expr,
        want: conditional_path("subchart.serviceAccount.name")
    );
    sim_assert_eq!(
        have: value_use.path,
        want: YamlPath(vec!["metadata".to_string(), "name".to_string()])
    );
    sim_assert_eq!(
        have: value_use.single_guard_conjunction(),
        want: vec![
            Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("subchart.serviceAccount.enabled"),
            },
            Guard::Or {
                paths: vec![
                    helm_schema_core::ValuesPath::parse("global.enabled"),
                    helm_schema_core::ValuesPath::parse("subchart.pod.enabled"),
                ],
            },
            Guard::AnyOf {
                alternatives: vec![
                    vec![Guard::Truthy {
                        path: helm_schema_core::ValuesPath::parse("subchart.serviceAccount.create"),
                    }],
                    vec![Guard::Eq {
                        path: helm_schema_core::ValuesPath::parse("subchart.serviceAccount.mode"),
                        value: crate::GuardValue::string("managed"),
                    }],
                ],
            },
        ]
    );
    sim_assert_eq!(
        have: value_use.merge_layers.clone(),
        want: Some(helm_schema_core::MergeProjection::Selected {
            member: ConditionalGuard::AllOf(
                vec![
                    ConditionalGuard::Truthy {
                        path: conditional_path("subchart.serviceAccount.name"),
                    },
                    ConditionalGuard::Truthy {
                        path: conditional_path("global.serviceAccount.name"),
                    },
                ]
                .into(),
            ),
        })
    );
    sim_assert_eq!(
        have: value_use
            .omitted_members
            .get("automountServiceAccountToken")
            .map(Vec::as_slice),
        want: Some(
            [Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("subchart.serviceAccount.keepAutomount"),
            }]
            .as_slice()
        )
    );
    Ok(())
}

#[test]
fn dependency_global_projection_keeps_parent_override_and_child_fallback_arms() {
    let mut contract = ContractIr::from_contract_uses(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("metrics.global.imageRegistry"),
        YamlPath(vec!["data".to_string(), "registry".to_string()]),
        ValueKind::Scalar,
        Vec::new(),
        None,
    )]);

    contract.project_dependency_global_contracts(&["metrics".to_string()]);

    let finalized = contract.finalize();
    sim_assert_eq!(have: finalized.uses().len(), want: 2);
    sim_assert_eq!(
        have: finalized
            .uses()
            .iter()
            .map(|contract_use| (
                contract_use.source_expr.clone(),
                contract_use.single_guard_conjunction()
            ))
            .collect::<Vec<_>>(),
        want: vec![
            (
                conditional_path("global.imageRegistry"),
                vec![
                    Guard::NotEq {
                        path: helm_schema_core::ValuesPath::parse("global.imageRegistry"),
                        value: helm_schema_core::GuardValue::Null,
                    },
                    Guard::HasKey {
                        path: helm_schema_core::ValuesPath::parse("global"),
                        key: "imageRegistry".to_string(),
                    },
                ]
            ),
            (
                conditional_path("metrics.global.imageRegistry"),
                vec![Guard::AnyOf {
                    alternatives: vec![
                        vec![Guard::Eq {
                            path: helm_schema_core::ValuesPath::parse("global.imageRegistry"),
                            value: helm_schema_core::GuardValue::Null,
                        }],
                        vec![Guard::NotHasKey {
                            path: helm_schema_core::ValuesPath::parse("global"),
                            key: "imageRegistry".to_string(),
                        }],
                    ],
                }]
            ),
        ]
    );
}

#[test]
fn nested_dependency_global_projection_partitions_every_ancestor_source() {
    let mut contract = ContractIr::from_contract_uses(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("metrics.agent.global.imageRegistry"),
        YamlPath(vec!["data".to_string(), "registry".to_string()]),
        ValueKind::Scalar,
        Vec::new(),
        None,
    )]);

    contract.project_dependency_global_contracts(&["metrics".to_string(), "agent".to_string()]);

    let finalized = contract.finalize();
    sim_assert_eq!(
        have: finalized
            .uses()
            .iter()
            .map(|contract_use| (
                contract_use.source_expr.clone(),
                contract_use.single_guard_conjunction()
            ))
            .collect::<Vec<_>>(),
        want: vec![
            (
                conditional_path("global.imageRegistry"),
                vec![
                    Guard::NotEq {
                        path: helm_schema_core::ValuesPath::parse("global.imageRegistry"),
                        value: helm_schema_core::GuardValue::Null,
                    },
                    Guard::HasKey {
                        path: helm_schema_core::ValuesPath::parse("global"),
                        key: "imageRegistry".to_string(),
                    },
                ]
            ),
            (
                conditional_path("metrics.agent.global.imageRegistry"),
                vec![
                    Guard::AnyOf {
                        alternatives: vec![
                            vec![Guard::Eq {
                                path: helm_schema_core::ValuesPath::parse("global.imageRegistry"),
                                value: helm_schema_core::GuardValue::Null,
                            }],
                            vec![Guard::NotHasKey {
                                path: helm_schema_core::ValuesPath::parse("global"),
                                key: "imageRegistry".to_string(),
                            }],
                        ],
                    },
                    Guard::AnyOf {
                        alternatives: vec![
                            vec![Guard::Eq {
                                path: helm_schema_core::ValuesPath::parse("metrics.global.imageRegistry"),
                                value: helm_schema_core::GuardValue::Null,
                            }],
                            vec![Guard::NotHasKey {
                                path: helm_schema_core::ValuesPath::parse("metrics.global"),
                                key: "imageRegistry".to_string(),
                            }],
                        ],
                    },
                ]
            ),
            (
                conditional_path("metrics.global.imageRegistry"),
                vec![
                    Guard::NotEq {
                        path: helm_schema_core::ValuesPath::parse("metrics.global.imageRegistry"),
                        value: helm_schema_core::GuardValue::Null,
                    },
                    Guard::AnyOf {
                        alternatives: vec![
                            vec![Guard::Eq {
                                path: helm_schema_core::ValuesPath::parse("global.imageRegistry"),
                                value: helm_schema_core::GuardValue::Null,
                            }],
                            vec![Guard::NotHasKey {
                                path: helm_schema_core::ValuesPath::parse("global"),
                                key: "imageRegistry".to_string(),
                            }],
                        ],
                    },
                    Guard::HasKey {
                        path: helm_schema_core::ValuesPath::parse("metrics.global"),
                        key: "imageRegistry".to_string(),
                    },
                ]
            ),
        ]
    );
}

#[test]
fn contract_ir_pathless_scalar_seed_projects_without_rendered_path() {
    let mut contract = ContractIr::default();

    contract.push_pathless_scalar(helm_schema_core::ValuesPath::parse("extraConfig"));

    let finalized = contract.finalize();
    let value_uses = finalized.uses();
    sim_assert_eq!(have: value_uses.len(), want: 1);
    sim_assert_eq!(have: value_uses[0].source_expr, want: conditional_path("extraConfig"));
    sim_assert_eq!(have: value_uses[0].path, want: YamlPath(Vec::new()));
    sim_assert_eq!(have: value_uses[0].kind, want: ValueKind::Scalar);
    sim_assert_eq!(have: value_uses[0].single_guard_conjunction(), want: [] as [Guard; 0]);
    assert!(value_uses[0].resource.is_none());
}

#[test]
fn contract_ir_carries_declared_type_hints_through_mapping_and_signal_derivation() {
    let mut contract = ContractIr::default();
    contract.add_type_hint("image.tag", "string");
    contract.add_type_hint("image.tag", "string");
    contract.add_type_hint("image.pullPolicy", "string");

    contract.map_value_paths(|path| {
        helm_schema_core::ValuesPath::from_segments(
            std::iter::once(helm_schema_core::Segment::from("subchart"))
                .chain(path.segments().cloned()),
        )
    });

    let signals = contract.finalize().into_schema_signals();
    sim_assert_eq!(
        have: signals
            .evidence_for(&helm_schema_core::ValuesPath::parse("subchart.image.tag"))
            .map(|evidence| &evidence.type_hints),
        want: Some(&["string".to_string()].into_iter().collect())
    );
    sim_assert_eq!(
        have: signals
            .evidence_for(&helm_schema_core::ValuesPath::parse(
                "subchart.image.pullPolicy",
            ))
            .map(|evidence| &evidence.type_hints),
        want: Some(&["string".to_string()].into_iter().collect())
    );
    assert!(
        signals
            .evidence_for(&helm_schema_core::ValuesPath::parse("subchart.image"))
            .is_some_and(|evidence| evidence.facts.has_referenced_descendants),
        "declared type hints should still mark ancestor object paths as having referenced descendants"
    );
}

#[test]
fn contract_ir_declared_type_hints_do_not_project_as_contract_rows() {
    let mut contract = ContractIr::default();
    contract.add_type_hint("image.tag", "string");

    let finalized = contract.finalize();

    assert!(
        finalized.uses().is_empty(),
        "declared type hints should stay internal to the contract artifact: {finalized:#?}"
    );
}

#[test]
fn contract_ir_finalize_derives_projection_and_signals_from_one_normalized_contract() {
    let mut contract = ContractIr::default();
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("feature"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        vec![Guard::Default {
            path: helm_schema_core::ValuesPath::parse("feature"),
        }],
        None,
    ));
    contract.add_type_hint("feature", "string");

    let finalized = contract.clone().finalize();

    sim_assert_eq!(have: finalized.uses(), want: contract.clone().finalize().uses());
    sim_assert_eq!(have: finalized.schema_signals(), want: &contract.finalize().into_schema_signals());
}

#[test]
fn dependency_global_projection_moves_range_members_to_live_sources() {
    let defines = DefineIndex::new();
    let mut contract = SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {"
        {{- range .Values.global.imagePullSecrets }}
        {{ .name }}
        {{- end }}
    "});
    contract.map_value_paths(|path| {
        helm_schema_core::ValuesPath::from_segments(
            ["metrics", "agent"]
                .into_iter()
                .map(helm_schema_core::Segment::from)
                .chain(path.segments().cloned()),
        )
    });
    contract.project_dependency_global_contracts(&["metrics".to_string(), "agent".to_string()]);

    let finalized = contract.finalize();
    sim_assert_eq!(
        have: finalized
            .uses()
            .iter()
            .map(|contract_use| contract_use.source_expr.encode())
            .filter(|path| path.contains("imagePullSecrets"))
            .collect::<std::collections::BTreeSet<_>>(),
        want: std::collections::BTreeSet::from([
            "global.imagePullSecrets".to_string(),
            "global.imagePullSecrets.*.name".to_string(),
            "metrics.global.imagePullSecrets".to_string(),
            "metrics.global.imagePullSecrets.*.name".to_string(),
            "metrics.agent.global.imagePullSecrets".to_string(),
            "metrics.agent.global.imagePullSecrets.*.name".to_string(),
        ])
    );
}

/// Helm 4.2.3 skips injecting non-map ancestor `global` values (`global: "a"`,
/// `metrics.global: "a"` both render cleanly on `-f` and `--set`); only the leaf dependency's own
/// `metrics.agent.global` aborts the range (`transfer/helm-receipts/tests-honest/synthetics.tsv`).
/// Red (dependency-global): R3b drops the whole-global range signal on `metrics.agent.global`.
#[test]
fn dependency_global_projection_keeps_whole_global_range_modes() {
    let defines = DefineIndex::new();
    let mut contract = SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {"
        {{- range .Values.global }}
        {{ . }}
        {{- end }}
    "});
    contract.map_value_paths(|path| {
        helm_schema_core::ValuesPath::from_segments(
            ["metrics", "agent"]
                .into_iter()
                .map(helm_schema_core::Segment::from)
                .chain(path.segments().cloned()),
        )
    });
    contract.project_dependency_global_contracts(&["metrics".to_string(), "agent".to_string()]);

    let signals = contract.finalize().into_schema_signals();
    sim_assert_eq!(
        have: signals.direct_ranged_value_paths().clone(),
        want: std::collections::BTreeSet::from([helm_schema_core::ValuesPath::parse(
            "metrics.agent.global"
        ),])
    );
}

#[test]
fn with_header_candidates_do_not_inherit_the_body_sink() -> eyre::Result<()> {
    let defines = DefineIndex::new();
    let finalized = SymbolicIrContext::new(&defines)
        .generate_contract_ir(indoc! {"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: probe
            spec:
              template:
                spec:
                  {{- with .Values.primary | default .Values.fallback }}
                  priorityClassName: {{ . }}
                  {{- end }}
        "})
        .finalize();

    // The header read stays pathless; every row at the body sink carries the body's selection
    // (fallback chosen: truthy fallback, falsy primary). Rows are compared by what their guards
    // imply, not by one normal form: the body rows also carry the slot's spelling arms.
    let fallback_uses = finalized
        .uses()
        .iter()
        .filter(|contract_use| contract_use.source_expr == conditional_path("fallback"))
        .collect::<Vec<_>>();
    let body = YamlPath(vec![
        "spec".to_string(),
        "template".to_string(),
        "spec".to_string(),
        "priorityClassName".to_string(),
    ]);
    let selected = Predicate::all(vec![
        Predicate::truthy_path("fallback"),
        Predicate::truthy_path("primary").negated(),
    ]);
    assert!(
        fallback_uses.iter().any(|use_| use_.path.0.is_empty()
            && use_.resource.is_none()
            && use_.single_guard_conjunction()
                == vec![Guard::Or {
                    paths: vec![
                        helm_schema_core::ValuesPath::parse("fallback"),
                        helm_schema_core::ValuesPath::parse("primary"),
                    ],
                }]),
        "the header read stays pathless under its own disjunction: {fallback_uses:#?}"
    );
    let rendered = fallback_uses
        .iter()
        .filter(|use_| !use_.path.0.is_empty())
        .collect::<Vec<_>>();
    assert!(
        !rendered.is_empty(),
        "the body renders fallback: {fallback_uses:#?}"
    );
    // Together the body rows cover exactly the fallback selection.
    crate::tests::guard_oracle::assert_equivalent(
        &Predicate::Or(
            rendered
                .iter()
                .map(|use_| crate::tests::guard_oracle::dnf_predicate(&use_.condition))
                .collect(),
        ),
        &selected,
        &crate::tests::guard_oracle::representatives(&[]),
    )?;
    for use_ in rendered {
        sim_assert_eq!(have: &use_.path, want: &body);
        assert!(
            use_.resource.is_some(),
            "body rows keep the Deployment: {use_:#?}"
        );
        assert!(
            crate::tests::guard_oracle::dnf_predicate(&use_.condition).exactly_implies(&selected),
            "body rows carry the fallback selection: {use_:#?}"
        );
    }
    Ok(())
}

#[test]
fn contract_ir_activation_guards_gate_fail_captures() {
    // A cross-path `fail` conjunction from a dependency chart becomes a
    // document-level terminal clause; the dependency's `condition:`
    // activation guard must survive into that clause, or the validator
    // would reject values documents that keep the dependency disabled.
    let mut contract = ContractIr::default();
    absorb_captures(
        &mut contract,
        [crate::observed_facts::FailCapture {
            conjunction: vec![
                helm_schema_core::Predicate::truthy_path("auth.enabled"),
                helm_schema_core::Predicate::truthy_path("auth.usePassword"),
            ]
            .into(),
            ranged: crate::range_modes::RangeModes::default(),
            kind: crate::observed_facts::CaptureKind::Fail,
        }],
    );

    contract.append_guards_to_all_uses(&[Guard::Truthy {
        path: helm_schema_core::ValuesPath::parse("redis.enabled"),
    }]);

    let signals = contract.finalize().into_schema_signals();
    sim_assert_eq!(
        have: signals.terminal_clauses(),
        want: &[vec![
            helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("auth.enabled"),
            },
            helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("auth.usePassword"),
            },
            helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("redis.enabled"),
            },
        ]]
    );
}

#[test]
fn contract_ir_activation_guards_scope_runtime_string_contracts() -> eyre::Result<()> {
    let mut contract = ContractIr::default();
    absorb_captures(
        &mut contract,
        [crate::observed_facts::FailCapture {
            conjunction: Vec::new().into(),
            ranged: crate::range_modes::RangeModes::default(),
            kind: crate::observed_facts::CaptureKind::ValueType {
                path: conditional_path("image.repository"),
                schema_type: "string".to_string(),
                null_aborts: false,
            },
        }],
    );
    contract.append_guards_to_all_uses(&[Guard::Truthy {
        path: helm_schema_core::ValuesPath::parse("postgresql.enabled"),
    }]);

    let finalized = contract.finalize();
    sim_assert_eq!(have: finalized.uses().len(), want: 0);

    let evidence = finalized
        .schema_signals()
        .evidence_for(&helm_schema_core::ValuesPath::parse("image.repository"))
        .ok_or_eyre("expected scoped string-contract evidence")?;
    sim_assert_eq!(have: evidence.has_unconditional_string_requirement(), want: false);
    sim_assert_eq!(have: evidence.type_hints.contains("string"), want: false);
    sim_assert_eq!(
        have: evidence.requirement_implications.clone(),
        want: vec![helm_schema_core::ContractRequirementImplication {
            outer_guards: vec![helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("postgresql.enabled"),
            }].into(),
            target: helm_schema_core::ContractRequirementTarget::Value,
            requirements: vec![helm_schema_core::FailValueRequirement::SchemaType(
                "string".to_string(),
            )],
        }]
    );
    Ok(())
}

#[test]
fn activation_guards_scope_values_default_sources() {
    let mut contract = ContractIr::default();
    let mut facts = crate::observed_facts::ObservedFacts::default();
    facts
        .values_default_sources
        .insert(crate::ValuesDefaultSource {
            target_path: conditional_path("child"),
            source_path: conditional_path("child.defaults"),
        });
    contract.absorb_observed_facts(&facts);
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("child.token.value"),
        YamlPath(vec!["data".to_string(), "token".to_string()]),
        ValueKind::Scalar,
        Vec::new(),
        None,
    ));
    contract.append_guards_to_all_uses(&[Guard::Truthy {
        path: helm_schema_core::ValuesPath::parse("child.enabled"),
    }]);

    let signals = contract.finalize().into_schema_signals();
    sim_assert_eq!(have: signals.values_default_sources().len(), want: 0);
    sim_assert_eq!(
        have: signals.guarded_values_default_sources(),
        want: &std::collections::BTreeSet::from([
            helm_schema_core::GuardedValuesDefaultSource {
                outer_guards: vec![helm_schema_core::ConditionalGuard::Truthy {
                    path: conditional_path("child.enabled"),
                }],
                source: crate::ValuesDefaultSource {
                    target_path: conditional_path("child"),
                    source_path: conditional_path("child.defaults"),
                },
            },
        ])
    );
}

#[test]
fn activation_drops_a_default_source_without_same_template_consumers() {
    let mut contract = ContractIr::default();
    let mut facts = crate::observed_facts::ObservedFacts::default();
    facts
        .values_default_sources
        .insert(crate::ValuesDefaultSource {
            target_path: conditional_path("child"),
            source_path: conditional_path("child.defaults"),
        });
    contract.absorb_observed_facts(&facts);
    contract.append_guards_to_all_uses(&[Guard::Truthy {
        path: helm_schema_core::ValuesPath::parse("child.enabled"),
    }]);

    let signals = contract.finalize().into_schema_signals();
    sim_assert_eq!(have: signals.values_default_sources().len(), want: 0);
    sim_assert_eq!(
        have: signals.guarded_values_default_sources().len(),
        want: 0
    );
}

#[test]
fn nested_activation_conjoins_every_default_source_guard() {
    let mut contract = ContractIr::default();
    let mut facts = crate::observed_facts::ObservedFacts::default();
    facts
        .values_default_sources
        .insert(crate::ValuesDefaultSource {
            target_path: conditional_path("mid.leaf"),
            source_path: conditional_path("mid.leaf.defaults"),
        });
    contract.absorb_observed_facts(&facts);
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("mid.leaf.token.value"),
        YamlPath(vec!["data".to_string(), "token".to_string()]),
        ValueKind::Scalar,
        Vec::new(),
        None,
    ));
    contract.append_guards_to_all_uses(&[
        Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("mid.enabled"),
        },
        Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("mid.leaf.enabled"),
        },
    ]);

    let signals = contract.finalize().into_schema_signals();
    let activation_paths = signals
        .guarded_values_default_sources()
        .iter()
        .flat_map(|fact| fact.outer_guards.iter())
        .flat_map(helm_schema_core::ConditionalGuard::value_paths)
        .collect::<std::collections::BTreeSet<_>>();
    sim_assert_eq!(
        have: activation_paths,
        want: std::collections::BTreeSet::from([
            helm_schema_core::ValuesPath::parse("mid.enabled"),
            helm_schema_core::ValuesPath::parse("mid.leaf.enabled"),
        ])
    );
}

#[test]
fn activation_guards_scope_dependency_root_overlay_twins() -> eyre::Result<()> {
    let mut contract = ContractIr::default();
    absorb_captures(
        &mut contract,
        [crate::observed_facts::FailCapture {
            conjunction: Vec::new().into(),
            ranged: crate::range_modes::RangeModes::default(),
            kind: crate::observed_facts::CaptureKind::ValueType {
                path: conditional_path("child.name"),
                schema_type: "string".to_string(),
                null_aborts: false,
            },
        }],
    );
    let mut facts = crate::observed_facts::ObservedFacts::default();
    facts
        .values_root_overlays
        .insert(crate::observed_facts::ValuesRootOverlay {
            target_path: helm_schema_core::ValuesPath::parse("child"),
            source_path: helm_schema_core::ValuesPath::parse("child.profile"),
        });
    contract.absorb_observed_facts(&facts);
    contract.append_guards_to_all_uses(&[Guard::Truthy {
        path: helm_schema_core::ValuesPath::parse("child.enabled"),
    }]);

    let signals = contract.finalize().into_schema_signals();
    let evidence = signals
        .evidence_for(&helm_schema_core::ValuesPath::parse("child.profile.name"))
        .ok_or_eyre("expected activated root-overlay twin")?;
    sim_assert_eq!(
        have: evidence.requirement_implications.clone(),
        want: vec![helm_schema_core::ContractRequirementImplication {
            outer_guards: vec![helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("child.enabled"),
            }].into(),
            target: helm_schema_core::ContractRequirementTarget::Value,
            requirements: vec![helm_schema_core::FailValueRequirement::SchemaType(
                "string".to_string(),
            )],
        }]
    );
    Ok(())
}

#[test]
fn textual_notes_projection_preserves_read_coverage_without_render_facts() -> eyre::Result<()> {
    let mut contract = ContractIr::from_contract_uses(vec![
        ContractUse::new(
            conditional_path(""),
            YamlPath(Vec::new()),
            ValueKind::WidenedRegion,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            conditional_path("guard"),
            YamlPath(Vec::new()),
            ValueKind::WidenedDependency,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            conditional_path("rendered"),
            YamlPath(vec!["value".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
    ]);
    contract.mark_rendered_output_textual();
    let finalized = contract.finalize();
    sim_assert_eq!(
        have: finalized.uses().iter().map(|row| (row.source_expr.clone(), row.kind)).collect::<std::collections::BTreeMap<_, _>>(),
        want: std::collections::BTreeMap::from([
            (conditional_path(""), ValueKind::WidenedRegion),
            (conditional_path("guard"), ValueKind::WidenedDependency),
            (conditional_path("rendered"), ValueKind::Serialized),
        ])
    );
    let evidence = finalized
        .schema_signals()
        .evidence_for(&conditional_path(""))
        .ok_or_eyre("missing unknown root region after NOTES projection")?;
    assert!(evidence.facts.has_unknown_read_region);
    assert!(!evidence.facts.has_non_control_use);
    assert!(!evidence.facts.used_as_fragment);
    assert!(!evidence.facts.used_as_serialized);
    sim_assert_eq!(have: evidence.provider_schema_uses, want: Vec::<helm_schema_core::ProviderSchemaUse>::new());
    Ok(())
}

#[test]
fn pathless_global_failure_projection_is_invariant_under_predicate_pointer_sharing() {
    fn build_chain(shared: bool) -> Predicate {
        let mut current = Predicate::all(vec![
            Predicate::truthy_path("sub.global.image.registry"),
            Predicate::truthy_path("sub.global.image.repository"),
        ]);
        // 13 levels of binary conjunction gives 2^13 > 4096 tree nodes with only 14 distinct
        // structural nodes, so pointer-identity memoization exhausts the 4096 budget when
        // structurally equal subtrees are not pointer-shared.
        for level in 0..13 {
            let other = if shared {
                current.clone()
            } else {
                rebuild_unshared(&current)
            };
            let distinct = Predicate::truthy_path(format!("sub.local.flag{level}"));
            current = Predicate::And(vec![current, other, distinct]);
        }
        current
    }

    fn rebuild_unshared(predicate: &Predicate) -> Predicate {
        match predicate.kind() {
            helm_schema_core::PredicateKind::True => Predicate::True,
            helm_schema_core::PredicateKind::False => Predicate::False,
            helm_schema_core::PredicateKind::Guard(guard) => Predicate::from(guard.clone()),
            helm_schema_core::PredicateKind::Not(inner) => {
                Predicate::Not(Box::new(rebuild_unshared(inner)))
            }
            helm_schema_core::PredicateKind::And(parts) => {
                Predicate::And(parts.iter().map(rebuild_unshared).collect())
            }
            helm_schema_core::PredicateKind::Or(parts) => {
                Predicate::Or(parts.iter().map(rebuild_unshared).collect())
            }
            helm_schema_core::PredicateKind::Approximate {
                marker,
                paths,
                role,
                sound_subset,
            } => Predicate::Approximate(
                marker.to_owned(),
                paths.clone(),
                role,
                sound_subset.map(|subset| Box::new(rebuild_unshared(subset))),
            ),
        }
    }

    let shared_pred = Predicate::Or(vec![
        Predicate::And(vec![build_chain(true), Predicate::truthy_path("sub.a")]),
        Predicate::And(vec![build_chain(true), Predicate::truthy_path("sub.b")]),
    ]);
    let unshared_pred = rebuild_unshared(&shared_pred);

    let project = |predicate: Predicate| {
        let mut contract = ContractIr::default();
        contract.add_terminal_fail_condition(predicate);
        contract.project_dependency_global_contracts(&["sub".to_string()]);
        contract
            .finalize()
            .into_schema_signals()
            .terminal_clauses()
            .to_vec()
    };

    let shared_clauses = project(shared_pred);
    let unshared_clauses = project(unshared_pred);
    assert!(
        !shared_clauses.is_empty(),
        "shared structural DAG should project within budget"
    );
    sim_assert_eq!(have: unshared_clauses, want: shared_clauses);
}

#[test]
fn separate_arenas_namespace_output_branch_decision_markers() {
    use helm_schema_core::{ApproximationRole, PredicateKind};

    fn collect_output_branch_markers(ir: ContractIr) -> std::collections::BTreeSet<String> {
        fn visit(pred: &Predicate, out: &mut std::collections::BTreeSet<String>) {
            match pred.kind() {
                PredicateKind::Approximate {
                    marker,
                    paths: _,
                    role: ApproximationRole::OutputBranch,
                    sound_subset: None,
                } => {
                    out.insert(marker.to_owned());
                }
                PredicateKind::Not(inner) => visit(inner, out),
                PredicateKind::And(items) | PredicateKind::Or(items) => {
                    for item in items {
                        visit(item, out);
                    }
                }
                PredicateKind::True
                | PredicateKind::False
                | PredicateKind::Guard(_)
                | PredicateKind::Approximate { .. } => {}
            }
        }
        let mut out = std::collections::BTreeSet::new();
        let finalized = ir.finalize();
        for contract_use in finalized.uses() {
            for conj in contract_use.condition.disjuncts() {
                for lit in conj {
                    visit(lit, &mut out);
                }
            }
        }
        out
    }

    let defines = DefineIndex::new();
    let first = SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: first
          {{- if eq (sha256sum .Values.alpha) "1" }}
          labels:
          {{- else }}
          annotations:
          {{- end }}
            k: {{ .Values.p }}
    "#});
    let second = SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: second
          {{- if eq (sha256sum .Values.beta) "2" }}
          labels:
          {{- else }}
          annotations:
          {{- end }}
            k: {{ .Values.q }}
    "#});
    let first_markers = collect_output_branch_markers(first);
    let second_markers = collect_output_branch_markers(second);
    assert!(
        !first_markers.is_empty() && !second_markers.is_empty(),
        "both arenas must produce OutputBranch markers: first={first_markers:?}, second={second_markers:?}"
    );
    let overlap: Vec<_> = first_markers.intersection(&second_markers).collect();
    sim_assert_eq!(have: overlap, want: Vec::<&String>::new());
}
