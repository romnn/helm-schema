use color_eyre::eyre::{self, OptionExt as _};
use indoc::indoc;
use std::collections::BTreeSet;

use crate::contract::{ContractIr, ContractUse};
use crate::{Guard, GuardValue, ResourceRef, SymbolicIrContext, ValueKind, YamlPath};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{ConditionalGuard, ContractSchemaSignals, MetadataFieldKind, Predicate};
use test_util::prelude::sim_assert_eq;

fn conditional_path(value: &str) -> helm_schema_core::ValuesPath {
    helm_schema_core::ValuesPath::parse(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlattenedConditionalOverlay {
    target_value_path: helm_schema_core::ValuesPath,
    guards: Vec<ConditionalGuard>,
    evidence: helm_schema_core::ConditionalOverlayEvidence,
    preserve_base_schema: bool,
}

fn signals_for(uses: Vec<ContractUse>) -> ContractSchemaSignals {
    ContractIr::from_contract_uses(uses)
        .finalize()
        .into_schema_signals()
}

fn signals_for_template(source: &str) -> ContractSchemaSignals {
    let defines = DefineIndex::new();
    SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals()
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): ranged kind dispatch keeps both input kinds; tracked in plan/value-algebra-r3b.md follow-ups"]
fn ranged_kind_dispatch_keeps_both_input_kinds() -> eyre::Result<()> {
    use helm_schema_core::{
        ContractRequirementImplication, ContractRequirementTarget, FailValueRequirement,
    };

    let source = indoc! {r#"
        {{- range $key, $value := .Values.env }}
        {{- if kindIs "string" $value }}
        - name: {{ $key | quote }}
          value: {{ $value | quote }}
        {{- else if kindIs "map" $value }}
        - {{ merge (dict "name" $key) $value | toYaml | nindent 2 }}
        {{- else }}
        {{- fail "expected string or map" }}
        {{- end }}
        {{- end }}
    "#};
    let defines = DefineIndex::new();
    let signals = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals();
    let evidence = signals
        .evidence_for(&conditional_path("env"))
        .ok_or_eyre("env evidence")?;
    let member_requirements = evidence
        .requirement_implications
        .iter()
        .filter(|implication| {
            matches!(
                implication.target,
                ContractRequirementTarget::Members { .. }
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    sim_assert_eq!(have: &member_requirements, want: &vec![
        ContractRequirementImplication::new(
            Vec::new(),
            ContractRequirementTarget::Members {
                allow_integer: false,
            },
            vec![FailValueRequirement::AnyOf(vec![
                vec![FailValueRequirement::SchemaType("object".to_string())],
                vec![FailValueRequirement::SchemaType("string".to_string())],
            ])],
        ),
    ]);
    Ok(())
}

fn assert_strict_cfg_hole_is_guarded(source: &str) -> eyre::Result<()> {
    use helm_schema_core::{
        ContractRequirementImplication, ContractRequirementTarget, FailValueRequirement,
    };

    let signals = signals_for_template(source);
    let evidence = signals
        .evidence_for(&conditional_path("cfg"))
        .ok_or_eyre("cfg evidence")?;
    sim_assert_eq!(
        have: &evidence.requirement_implications,
        want: &vec![ContractRequirementImplication::new(
            vec![ConditionalGuard::Truthy {
                path: conditional_path("enabled"),
            }],
            ContractRequirementTarget::Value,
            vec![FailValueRequirement::SchemaTypeEvenNull(
                "object".to_string(),
            )],
        )],
    );
    Ok(())
}

/// A strict hole on a container opened inside an `if` runs only in that arm.
#[test]
fn escaped_container_scopes_its_strict_hole() -> eyre::Result<()> {
    assert_strict_cfg_hole_is_guarded(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- if .Values.enabled }}
          outer: {{ merge (dict "fixed" "x") .Values.cfg | toJson }}
          {{- else }}
          {{- end }}
            leaf: fixed
    "#})
}

/// A strict hole remains guarded when the owning control is two container levels below it.
#[test]
fn escaped_container_chain_scopes_its_strict_hole() -> eyre::Result<()> {
    assert_strict_cfg_hole_is_guarded(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- if .Values.enabled }}
          outer: {{ $_ := merge (dict "fixed" "x") .Values.cfg }}
            inner:
          {{- else }}
          {{- end }}
              leaf: fixed
    "#})
}

/// Reattaching post-region content does not reevaluate an adopted dynamic key.
#[test]
fn deferred_dynamic_key_keeps_its_strict_hole_guarded() -> eyre::Result<()> {
    assert_strict_cfg_hole_is_guarded(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
        {{ if .Values.enabled }}
          {{ merge (dict "fixed" "x") .Values.cfg | toJson | quote }}:
            inside: fixed
        {{ else }}
        {{ end }}
            after: fixed
    "#})
}

/// Nested branch rotations jointly scope a strict hole on their shared escaped item.
#[test]
fn double_rotation_scopes_escaped_strict_hole() -> eyre::Result<()> {
    use helm_schema_core::{
        ContractRequirementImplication, ContractRequirementTarget, FailValueRequirement,
    };

    let signals = signals_for_template(indoc! {r#"
        env:
        {{- if .Values.env }}
        {{- if kindIs "map" .Values.env }}
        - {{ merge (dict "name" "MERGED") .Values.env | toYaml | nindent 2 }}
        {{- else }}
        {{- toYaml .Values.env | nindent 0 }}
        {{- end }}
        {{- else }}
        {{- toYaml (list) | nindent 0 }}
        {{- end }}
    "#});
    let evidence = signals
        .evidence_for(&conditional_path("env"))
        .ok_or_eyre("env evidence")?;
    sim_assert_eq!(
        have: &evidence.requirement_implications,
        want: &vec![ContractRequirementImplication::new(
            vec![
                ConditionalGuard::Truthy {
                    path: conditional_path("env"),
                },
                ConditionalGuard::TypeIs {
                    path: conditional_path("env"),
                    schema_type: "object".to_string(),
                },
            ],
            ContractRequirementTarget::Value,
            vec![FailValueRequirement::SchemaTypeEvenNull(
                "object".to_string(),
            )],
        )],
    );
    Ok(())
}

/// A sibling adopted from the first arm defers strict descendants into their own arm.
#[test]
fn sibling_adoption_uses_the_target_branch_window() -> eyre::Result<()> {
    let signals = signals_for_template(indoc! {r#"
        data:
        {{- if .Values.a }}
          key:
            leaf: fixed
        {{- else if .Values.b }}
            extra:
              inner: {{ required "inner" .Values.inner }}
        {{- else }}
          next: fixed
        {{- end }}
    "#});
    let evidence = signals
        .evidence_for(&conditional_path("inner"))
        .ok_or_eyre("inner evidence")?;
    // Every overlay sits in the `else if .Values.b` window; beyond that window it may only test
    // `inner` itself (its `required` abort and the slot's kind arms), never another branch.
    let window = [
        ConditionalGuard::Truthy {
            path: conditional_path("b"),
        },
        ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::Truthy {
            path: conditional_path("a"),
        })),
    ];
    eyre::ensure!(
        !evidence.conditional_overlays.is_empty(),
        "inner keeps its overlay"
    );
    // Together the overlays cover exactly the window: `required` is survived there, so it is not
    // part of an overlay's guard (ADR 0072 §2); the kind arms of the slot partition the window.
    crate::tests::guard_oracle::assert_equivalent(
        &Predicate::Or(
            evidence
                .conditional_overlays
                .iter()
                .map(|overlay| {
                    Predicate::all(
                        overlay
                            .guards
                            .iter()
                            .map(ConditionalGuard::predicate)
                            .collect(),
                    )
                })
                .collect(),
        ),
        &Predicate::all(vec![
            Predicate::truthy_path("b"),
            Predicate::truthy_path("a").negated(),
        ]),
        &crate::tests::guard_oracle::representatives(&[]),
    )?;
    for overlay in &evidence.conditional_overlays {
        for guard in &window {
            eyre::ensure!(
                overlay.guards.contains(guard),
                "overlay outside the target window: {:?}",
                overlay.guards
            );
        }
        for guard in overlay
            .guards
            .iter()
            .filter(|guard| !window.contains(guard))
        {
            eyre::ensure!(
                guard.value_paths()
                    == std::collections::BTreeSet::from([conditional_path("inner")]),
                "overlay borrows another branch's guard {guard:?}: {:?}",
                overlay.guards
            );
        }
    }
    Ok(())
}

fn signals_for_template_at_kubernetes_version(
    source: &str,
    kubernetes_version: &str,
) -> ContractSchemaSignals {
    let defines = DefineIndex::new();
    SymbolicIrContext::with_policy(
        &defines,
        crate::SymbolicPolicy {
            kubernetes_version: Some(kubernetes_version.to_string()),
            ..crate::SymbolicPolicy::default()
        },
    )
    .generate_contract_ir(source)
    .finalize()
    .into_schema_signals()
}

#[test]
fn checksum_influence_does_not_own_a_dormant_provider_base() -> eyre::Result<()> {
    let mut checksum = ContractUse::new(
        helm_schema_core::ValuesPath::parse("secretName"),
        YamlPath(vec![
            "metadata".to_string(),
            "annotations".to_string(),
            "checksum/tls".to_string(),
        ]),
        ValueKind::Serialized,
        Vec::new(),
        None,
    );
    checksum.digest = true;
    let sink = ContractUse::new(
        helm_schema_core::ValuesPath::parse("secretName"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        vec![Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("enabled"),
        }],
        Some(ResourceRef::concrete(
            "v1".to_string(),
            "Service".to_string(),
        )),
    );
    let signals = signals_for(vec![checksum, sink]);
    let evidence = signals
        .evidence_for(&conditional_path("secretName"))
        .ok_or_eyre("secretName evidence")?;
    let overlays = evidence
        .conditional_overlays
        .iter()
        .map(|overlay| (overlay.guards.clone(), overlay.preserve_base_schema))
        .collect::<Vec<_>>();

    sim_assert_eq!(
        have: (
            evidence.facts.has_unconditional_render_use,
            evidence.facts.used_as_serialized,
            overlays,
        ),
        want: (
            false,
            false,
            vec![(
                vec![ConditionalGuard::Truthy {
                    path: conditional_path("enabled"),
                }],
                false,
            )],
        ),
    );
    Ok(())
}

fn nullable_paths_for(signals: &ContractSchemaSignals) -> BTreeSet<helm_schema_core::ValuesPath> {
    signals
        .schema_evidence_by_value_path()
        .iter()
        .filter(|(_, evidence)| evidence.facts.is_nullable)
        .map(|(path, _)| path.clone())
        .collect()
}

fn provider_schema_uses_for(signals: &ContractSchemaSignals) -> Vec<&crate::ProviderSchemaUse> {
    signals
        .schema_evidence_by_value_path()
        .values()
        .flat_map(|evidence| evidence.provider_schema_uses.iter())
        .collect()
}

fn conditional_overlays_for(signals: &ContractSchemaSignals) -> Vec<FlattenedConditionalOverlay> {
    signals
        .schema_evidence_by_value_path()
        .iter()
        .flat_map(|(target_value_path, evidence)| {
            evidence
                .conditional_overlays
                .iter()
                .cloned()
                .map(|overlay| FlattenedConditionalOverlay {
                    target_value_path: target_value_path.clone(),
                    guards: overlay.guards,
                    evidence: overlay.evidence,
                    preserve_base_schema: overlay.preserve_base_schema,
                })
        })
        .collect()
}

#[test]
fn contract_ir_nullable_paths_include_range_only_collection() {
    let signals = signals_for(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("snapshot"),
        YamlPath(vec!["data".to_string(), "command".to_string()]),
        ValueKind::Scalar,
        vec![Guard::Range {
            path: helm_schema_core::ValuesPath::parse("snapshots"),
        }],
        None,
    )]);
    let nullable_paths = nullable_paths_for(&signals);

    assert!(
        nullable_paths.contains(&conditional_path("snapshots")),
        "range sources are null-tolerant because Helm treats nil range inputs as empty: {nullable_paths:?}",
    );
    assert!(
        !nullable_paths.contains(&conditional_path("snapshot")),
        "range item values should not inherit collection nullability: {nullable_paths:?}",
    );
}

#[test]
fn contract_ir_nullable_paths_require_every_render_use_to_be_tolerant() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("serviceAccount.name"),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Default {
                path: helm_schema_core::ValuesPath::parse("serviceAccount.name"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("serviceAccount.name"),
            YamlPath(vec!["metadata".to_string(), "namespace".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
    ]);
    let nullable_paths = nullable_paths_for(&signals);

    assert!(
        !nullable_paths.contains(&conditional_path("serviceAccount.name")),
        "one guarded render use must not make a bare render site nullable: {nullable_paths:?}",
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete evidence scenario is clearest as one contiguous test"
)]
fn contract_ir_path_evidence_collects_references_and_typed_guard_predicates() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("podLabels"),
            YamlPath(vec!["metadata".to_string(), "labels".to_string()]),
            ValueKind::Fragment,
            vec![
                Guard::Eq {
                    path: helm_schema_core::ValuesPath::parse("mode"),
                    value: GuardValue::string("prod"),
                },
                Guard::TypeIs {
                    path: helm_schema_core::ValuesPath::parse("extraConfig"),
                    schema_type: "string".to_string(),
                },
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("extraEnv"),
                },
            ],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("image.tag"),
            YamlPath(vec!["spec".to_string(), "image".to_string()]),
            ValueKind::PartialScalar,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("podName"),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("podNamespace"),
            YamlPath(vec!["metadata".to_string(), "namespace".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse(""),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Eq {
                path: helm_schema_core::ValuesPath::parse("ignored.guard"),
                value: GuardValue::string("ignored"),
            }],
            None,
        ),
    ]);
    let evidence = signals.schema_evidence_by_value_path();

    sim_assert_eq!(
        have: evidence
            .iter()
            .filter(|(_, evidence)| evidence.is_referenced_value_path)
            .map(|(path, _)| path.clone())
            .collect::<BTreeSet<_>>(),
        want: BTreeSet::from([
            conditional_path("extraConfig"),
            conditional_path("extraEnv"),
            conditional_path("image.tag"),
            conditional_path("mode"),
            conditional_path("podLabels"),
            conditional_path("podName"),
            conditional_path("podNamespace"),
        ]),
    );
    sim_assert_eq!(
        have: evidence
            .iter()
            .filter(|(_, evidence)| evidence.facts.is_ranged_source)
            .map(|(path, _)| path.clone())
            .collect::<BTreeSet<_>>(),
        want: BTreeSet::new(),
        "a control guard does not prove the path itself was the iterable",
    );
    sim_assert_eq!(
        have: evidence
            .iter()
            .filter(|(_, evidence)| evidence.facts.used_as_fragment)
            .map(|(path, _)| path.clone())
            .collect::<BTreeSet<_>>(),
        want: BTreeSet::from([conditional_path("podLabels")]),
    );
    sim_assert_eq!(
        have: evidence
            .iter()
            .filter(|(_, evidence)| evidence.facts.is_partial_scalar_value_path)
            .map(|(path, _)| path.clone())
            .collect::<BTreeSet<_>>(),
        want: BTreeSet::from([conditional_path("image.tag")]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("podLabels"))
            .map(|evidence| &evidence.metadata_field_kinds),
        want: Some(&BTreeSet::new()),
        "guarded metadata typing must not bind the unconditional path",
    );
    assert!(
        evidence
            .get(&conditional_path("podLabels"))
            .is_some_and(|evidence| {
                evidence.conditional_overlays.iter().any(|overlay| {
                    overlay
                        .evidence
                        .metadata_field_kinds
                        .contains(&MetadataFieldKind::StringMap)
                })
            }),
        "guarded metadata typing should stay on its conditional overlay",
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("podName"))
            .map(|evidence| &evidence.metadata_field_kinds),
        want: Some(&BTreeSet::from([MetadataFieldKind::Name])),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("podNamespace"))
            .map(|evidence| &evidence.metadata_field_kinds),
        want: Some(&BTreeSet::from([MetadataFieldKind::Namespace])),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("mode"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::Eq {
            path: conditional_path("mode"),
            value: GuardValue::string("prod"),
        }]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("extraConfig"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::TypeIs {
            path: conditional_path("extraConfig"),
            schema_type: "string".to_string(),
        }]),
    );
    assert!(
        !evidence
            .get(&conditional_path("ignored.guard"))
            .is_some_and(|evidence| evidence.is_referenced_value_path),
        "empty-source inspection rows should not seed schema paths",
    );
    assert!(
        !evidence.contains_key(&conditional_path("")),
        "empty-source inspection rows should not seed metadata facts",
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete evidence scenario is clearest as one contiguous test"
)]
fn contract_ir_path_evidence_preserves_values_decidable_guard_predicate_shapes() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("feature.enabled"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::With {
                path: helm_schema_core::ValuesPath::parse("feature.config"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Not {
                path: helm_schema_core::ValuesPath::parse("feature.disabled"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::NotEq {
                path: helm_schema_core::ValuesPath::parse("feature.mode"),
                value: GuardValue::string("off"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Absent {
                path: helm_schema_core::ValuesPath::parse("feature.name"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Or {
                paths: vec![
                    helm_schema_core::ValuesPath::parse("feature.primary"),
                    helm_schema_core::ValuesPath::parse("feature.secondary"),
                ],
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::AnyOf {
                alternatives: vec![
                    vec![
                        Guard::Truthy {
                            path: helm_schema_core::ValuesPath::parse("feature.managed"),
                        },
                        Guard::Eq {
                            path: helm_schema_core::ValuesPath::parse("feature.tier"),
                            value: GuardValue::string("prod"),
                        },
                    ],
                    vec![Guard::Not {
                        path: helm_schema_core::ValuesPath::parse("feature.skip"),
                    }],
                ],
            }],
            None,
        ),
    ]);
    let evidence = signals.schema_evidence_by_value_path();

    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.enabled"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::Truthy {
            path: conditional_path("feature.enabled"),
        }]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.config"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::With {
            path: conditional_path("feature.config"),
        }]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.disabled"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::Not(std::sync::Arc::new(
            ConditionalGuard::Truthy {
                path: conditional_path("feature.disabled"),
            },
        ))]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.mode"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::NotEq {
            path: conditional_path("feature.mode"),
            value: GuardValue::string("off"),
        }]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.name"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![ConditionalGuard::Absent {
            path: conditional_path("feature.name"),
        }]),
    );
    let disjunction = ConditionalGuard::AnyOf(
        vec![
            ConditionalGuard::Truthy {
                path: conditional_path("feature.primary"),
            },
            ConditionalGuard::Truthy {
                path: conditional_path("feature.secondary"),
            },
        ]
        .into(),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.primary"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![disjunction.clone()]),
    );
    sim_assert_eq!(
        have: evidence
            .get(&conditional_path("feature.secondary"))
            .map(|evidence| &evidence.guard_predicates),
        want: Some(&vec![disjunction]),
    );
    let nested_disjunction = ConditionalGuard::AnyOf(
        vec![
            ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::Truthy {
                path: conditional_path("feature.skip"),
            })),
            ConditionalGuard::AllOf(
                vec![
                    ConditionalGuard::Truthy {
                        path: conditional_path("feature.managed"),
                    },
                    ConditionalGuard::Eq {
                        path: conditional_path("feature.tier"),
                        value: GuardValue::string("prod"),
                    },
                ]
                .into(),
            ),
        ]
        .into(),
    );
    for path in ["feature.managed", "feature.tier", "feature.skip"] {
        sim_assert_eq!(
            have: evidence
                .get(&conditional_path(path))
                .map(|evidence| &evidence.guard_predicates),
            want: Some(&vec![nested_disjunction.clone()]),
            "expected the full nested predicate to be preserved for {path}",
        );
    }
}

#[test]
fn contract_ir_provider_schema_uses_are_rendered_resource_claims_only() {
    let resource = ResourceRef::concrete("apps/v1".to_string(), "Deployment".to_string());
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("containers"),
            YamlPath(vec![
                "spec".to_string(),
                "template".to_string(),
                "spec".to_string(),
                "containers".to_string(),
            ]),
            ValueKind::Fragment,
            Vec::new(),
            Some(resource.clone()),
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("ports"),
            YamlPath(vec!["spec".to_string(), "ports".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Range {
                path: helm_schema_core::ValuesPath::parse("ports"),
            }],
            Some(resource.clone()),
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("image.tag"),
            YamlPath(vec!["spec".to_string(), "image".to_string()]),
            ValueKind::PartialScalar,
            Vec::new(),
            Some(resource.clone()),
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("pathless"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            Vec::new(),
            Some(resource.clone()),
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("noResource"),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse(""),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            Some(resource),
        ),
    ]);
    let requests = provider_schema_uses_for(&signals);

    sim_assert_eq!(have: requests.len(), want: 2, "{requests:#?}");
    sim_assert_eq!(have: requests[0].value_path, want: conditional_path("containers"));
    sim_assert_eq!(have: requests[0].kind, want: ValueKind::Fragment);
    assert!(!requests[0].is_self_range_collection);
    sim_assert_eq!(have: requests[1].value_path, want: conditional_path("ports"));
    sim_assert_eq!(have: requests[1].kind, want: ValueKind::Scalar);
    assert!(requests[1].is_self_range_collection);
}

#[test]
fn contract_ir_schema_signals_bundle_core_generation_facts() {
    let resource = ResourceRef::concrete("apps/v1".to_string(), "Deployment".to_string());
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("podLabels"),
            YamlPath(vec!["metadata".to_string(), "labels".to_string()]),
            ValueKind::Fragment,
            Vec::new(),
            Some(resource.clone()),
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("serviceAccount.name"),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Default {
                path: helm_schema_core::ValuesPath::parse("serviceAccount.name"),
            }],
            Some(resource),
        ),
    ]);

    sim_assert_eq!(
        have: signals
            .evidence_for(&conditional_path("podLabels"))
            .map(|evidence| &evidence.metadata_field_kinds),
        want: Some(&BTreeSet::from([MetadataFieldKind::StringMap])),
    );
    assert!(
        signals
            .evidence_for(&conditional_path("serviceAccount.name"))
            .is_some_and(|evidence| evidence.facts.is_nullable),
        "default-guarded render use should surface as nullable contract evidence",
    );
    assert!(
        signals
            .evidence_for(&conditional_path("serviceAccount"))
            .is_some_and(|evidence| evidence.facts.has_referenced_descendants),
        "contract schema signals should own descendant path topology",
    );
    assert!(
        signals
            .evidence_for(&conditional_path("serviceAccount.name"))
            .is_some_and(|evidence| evidence.facts.has_render_use
                && evidence.facts.all_render_uses_self_guarded.holds()),
        "contract value-path facts should own render-use evidence",
    );
    assert!(
        signals
            .evidence_for(&conditional_path("serviceAccount"))
            .is_some_and(|evidence| evidence.facts.has_referenced_descendants),
        "contract value-path facts should own descendant path topology",
    );
    assert!(
        signals
            .evidence_for(&conditional_path("serviceAccount.name"))
            .is_some_and(|evidence| evidence.facts.has_render_use
                && evidence.facts.all_render_uses_self_guarded.holds()
                && evidence.facts.is_nullable),
        "contract value-path facts should bundle nullable render-use evidence",
    );
    let pod_labels_evidence = signals
        .evidence_for(&conditional_path("podLabels"))
        .expect("podLabels evidence");
    sim_assert_eq!(
        have: pod_labels_evidence.metadata_field_kinds,
        want: BTreeSet::from([MetadataFieldKind::StringMap]),
        "path evidence should carry metadata lowering facts",
    );
    sim_assert_eq!(
        have: pod_labels_evidence.provider_schema_uses.len(),
        want: 1,
        "path evidence should carry provider-schema requests for that path only",
    );
    let service_account_evidence = signals
        .evidence_for(&conditional_path("serviceAccount.name"))
        .expect("serviceAccount.name evidence");
    assert!(service_account_evidence.is_referenced_value_path);
    assert!(
        service_account_evidence.facts.has_render_use
            && service_account_evidence
                .facts
                .all_render_uses_self_guarded
                .holds()
            && service_account_evidence.facts.is_nullable,
        "path evidence should carry render/nullability facts",
    );
    let service_account_parent_evidence = signals
        .evidence_for(&conditional_path("serviceAccount"))
        .expect("serviceAccount parent evidence");
    assert!(
        !service_account_parent_evidence.is_referenced_value_path,
        "ancestor-only fact rows must not become schema subjects",
    );
    sim_assert_eq!(have: provider_schema_uses_for(&signals).len(), want: 2);
}

#[test]
fn contract_ir_conditional_path_overlays_capture_single_supported_guard_set() {
    let signals = signals_for(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("feature.host"),
        YamlPath(vec!["spec".to_string(), "host".to_string()]),
        ValueKind::Scalar,
        vec![
            Guard::With {
                path: helm_schema_core::ValuesPath::parse("feature"),
            },
            Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("feature.enabled"),
            },
        ],
        None,
    )]);

    let overlays = conditional_overlays_for(&signals);
    let overlay = overlays.first().expect("expected conditional overlay");
    sim_assert_eq!(
        have: overlay.target_value_path,
        want: conditional_path("feature.host"),
        "overlay should stay keyed by the values path being lowered"
    );
    sim_assert_eq!(
        have: overlay.guards,
        want: vec![
            ConditionalGuard::Truthy {
                path: conditional_path("feature.enabled"),
            },
            ConditionalGuard::With {
                path: conditional_path("feature"),
            },
        ],
    );
    assert!(
        overlay.evidence.provider_schema_uses.is_empty(),
        "non-resource scalar overlays should not invent provider lookups"
    );
    assert!(
        overlay.evidence.metadata_field_kinds.is_empty(),
        "non-metadata target should not carry metadata-field lowering hints"
    );
    sim_assert_eq!(
        have: overlay.evidence.facts.has_render_use,
        want: true,
        "branch-local facts should preserve the target's render-use status"
    );
}

#[test]
fn contract_ir_conditional_path_overlays_ignore_self_default_guards_beside_boolean_guards() {
    let signals = signals_for(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        vec![
            Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("serviceAccount.create"),
            },
            Guard::Default {
                path: helm_schema_core::ValuesPath::parse("serviceAccount.name"),
            },
        ],
        None,
    )]);

    let overlays = conditional_overlays_for(&signals);
    let overlay = overlays.first().expect("expected conditional overlay");
    sim_assert_eq!(
        have: overlay.guards,
        want: vec![ConditionalGuard::Truthy {
            path: conditional_path("serviceAccount.create"),
        }],
        "self-default guards should not suppress an otherwise lowerable boolean branch",
    );
    assert!(
        overlay.evidence.facts.is_nullable,
        "branch-local nullability should still reflect the self-defaulted render use",
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete overlay scenario is clearest as one contiguous test"
)]
fn contract_ir_conditional_path_overlays_preserve_values_decidable_not_and_or() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Not {
                path: helm_schema_core::ValuesPath::parse("feature.enabled"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("other.host"),
            YamlPath(vec!["spec".to_string(), "other".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Or {
                paths: vec![
                    helm_schema_core::ValuesPath::parse("first.enabled"),
                    helm_schema_core::ValuesPath::parse("second.enabled"),
                ],
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("preset.resources"),
            YamlPath(vec!["spec".to_string(), "resources".to_string()]),
            ValueKind::Fragment,
            vec![Guard::NotEq {
                path: helm_schema_core::ValuesPath::parse("resourcesPreset"),
                value: GuardValue::string("none"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("image.tag"),
            YamlPath(vec!["spec".to_string(), "image".to_string()]),
            ValueKind::Scalar,
            vec![Guard::AnyOf {
                alternatives: vec![
                    vec![
                        Guard::Truthy {
                            path: helm_schema_core::ValuesPath::parse("image.enabled"),
                        },
                        Guard::Eq {
                            path: helm_schema_core::ValuesPath::parse("image.mode"),
                            value: GuardValue::string("managed"),
                        },
                    ],
                    vec![Guard::Not {
                        path: helm_schema_core::ValuesPath::parse("global.imageDisabled"),
                    }],
                ],
            }],
            None,
        ),
    ]);

    let overlays = conditional_overlays_for(&signals);
    sim_assert_eq!(have: overlays.len(), want: 4);
    let feature_overlay = overlays
        .iter()
        .find(|overlay| overlay.target_value_path == conditional_path("feature.host"))
        .expect("feature.host overlay");
    let other_overlay = overlays
        .iter()
        .find(|overlay| overlay.target_value_path == conditional_path("other.host"))
        .expect("other.host overlay");
    let preset_overlay = overlays
        .iter()
        .find(|overlay| overlay.target_value_path == conditional_path("preset.resources"))
        .expect("preset.resources overlay");
    let image_overlay = overlays
        .iter()
        .find(|overlay| overlay.target_value_path == conditional_path("image.tag"))
        .expect("image.tag overlay");
    sim_assert_eq!(
        have: feature_overlay.guards,
        want: vec![ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::Truthy {
            path: conditional_path("feature.enabled"),
        }))],
    );
    sim_assert_eq!(
        have: other_overlay.guards,
        want: vec![ConditionalGuard::AnyOf(vec![
            ConditionalGuard::Truthy {
                path: conditional_path("first.enabled"),
            },
            ConditionalGuard::Truthy {
                path: conditional_path("second.enabled"),
            },
        ].into())],
    );
    sim_assert_eq!(
        have: preset_overlay.guards,
        want: vec![ConditionalGuard::NotEq {
            path: conditional_path("resourcesPreset"),
            value: GuardValue::string("none"),
        }],
    );
    sim_assert_eq!(
        have: image_overlay.guards,
        want: vec![ConditionalGuard::AnyOf(vec![
            ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::Truthy {
                path: conditional_path("global.imageDisabled"),
            })),
            ConditionalGuard::AllOf(vec![
                ConditionalGuard::Truthy {
                    path: conditional_path("image.enabled"),
                },
                ConditionalGuard::Eq {
                    path: conditional_path("image.mode"),
                    value: GuardValue::string("managed"),
                },
            ].into()),
        ].into())],
    );
    assert!(
        overlays.iter().all(|overlay| !overlay.preserve_base_schema),
        "guarded-only branches must not preserve branch-specific evidence on the global base path: {overlays:?}"
    );
}

#[test]
fn contract_ir_conditional_path_overlays_preserve_multiple_guarded_variants_per_path() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.value"),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Eq {
                path: helm_schema_core::ValuesPath::parse("mode"),
                value: GuardValue::string("name"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.value"),
            YamlPath(vec!["metadata".to_string(), "labels".to_string()]),
            ValueKind::Fragment,
            vec![Guard::Eq {
                path: helm_schema_core::ValuesPath::parse("mode"),
                value: GuardValue::string("labels"),
            }],
            None,
        ),
    ]);

    let overlays = conditional_overlays_for(&signals);
    sim_assert_eq!(
        have: overlays.len(),
        want: 2,
        "multiple supported guard sets for the same values path should survive as separate overlays"
    );
    assert!(
        overlays.iter().any(|overlay| {
            overlay.guards
                == vec![ConditionalGuard::Eq {
                    path: conditional_path("mode"),
                    value: GuardValue::string("name"),
                }]
                && overlay.evidence.metadata_field_kinds
                    == BTreeSet::from([MetadataFieldKind::Name])
        }),
        "expected a metadata.name-targeted branch overlay"
    );
    assert!(
        overlays.iter().any(|overlay| {
            overlay.guards
                == vec![ConditionalGuard::Eq {
                    path: conditional_path("mode"),
                    value: GuardValue::string("labels"),
                }]
                && overlay.evidence.metadata_field_kinds
                    == BTreeSet::from([MetadataFieldKind::StringMap])
                && overlay.evidence.facts.used_as_fragment
        }),
        "expected a metadata.labels fragment branch overlay"
    );
}

#[test]
fn contract_ir_unconditional_use_subsumes_matching_guarded_overlay() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("feature.enabled"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("other.path"),
            YamlPath(vec!["spec".to_string(), "other".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Range {
                path: helm_schema_core::ValuesPath::parse("other.items"),
            }],
            None,
        ),
    ]);

    let overlays = conditional_overlays_for(&signals);
    sim_assert_eq!(
        have: overlays.len(),
        want: 0,
        "the guarded use adds no evidence beyond the identical unconditional use: {:?}",
        overlays
    );
    assert!(
        signals
            .schema_evidence_by_value_path()
            .get(&conditional_path("feature.host"))
            .is_some_and(|evidence| evidence.facts.has_unconditional_render_use),
        "the surviving use should remain unconditional",
    );
    assert!(
        !overlays
            .iter()
            .any(|overlay| overlay.target_value_path == conditional_path("other.path")),
        "unsupported range-guarded paths must still stay on the wide/base path: {overlays:?}"
    );
}

#[test]
fn contract_ir_conditional_path_overlays_drop_base_only_for_complete_boolean_partition() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("feature.enabled"),
                },
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("app.enabled"),
                },
            ],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("feature.enabled"),
                },
                Guard::Not {
                    path: helm_schema_core::ValuesPath::parse("app.enabled"),
                },
            ],
            None,
        ),
    ]);

    let overlays = conditional_overlays_for(&signals);
    // Equal-evidence complementary branches resolve into their shared key:
    // T under (A && B) or (A && !B) is T under A.
    sim_assert_eq!(
        have: overlays.len(),
        want: 1,
        "complementary equal-evidence branches should resolve into one: {:?}",
        overlays
    );
    sim_assert_eq!(
        have: overlays[0].guards,
        want: vec![ConditionalGuard::Truthy {
            path: conditional_path("feature.enabled"),
        }],
    );
    assert!(
        overlays.iter().all(|overlay| !overlay.preserve_base_schema),
        "a complete truthy/not partition should be allowed to replace the base schema entirely: {overlays:?}"
    );
}

#[test]
fn contract_ir_conditional_path_overlays_drop_base_for_partition_with_common_prefix_branch() {
    let signals = signals_for(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("feature.enabled"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("feature.enabled"),
                },
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("app.enabled"),
                },
            ],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.host"),
            YamlPath(vec!["spec".to_string(), "host".to_string()]),
            ValueKind::Scalar,
            vec![
                Guard::Truthy {
                    path: helm_schema_core::ValuesPath::parse("feature.enabled"),
                },
                Guard::Not {
                    path: helm_schema_core::ValuesPath::parse("app.enabled"),
                },
            ],
            None,
        ),
    ]);

    let overlays = conditional_overlays_for(&signals);
    // The complementary sub-branches resolve into the broad branch they
    // partition, leaving one branch keyed on the shared condition.
    sim_assert_eq!(
        have: overlays.len(),
        want: 1,
        "the partition should collapse into the broad shared branch: {:?}",
        overlays
    );
    sim_assert_eq!(
        have: overlays[0].guards,
        want: vec![ConditionalGuard::Truthy {
            path: conditional_path("feature.enabled"),
        }],
    );
    assert!(
        overlays.iter().all(|overlay| !overlay.preserve_base_schema),
        "a shared broad branch plus a truthy/not partition should still replace the base schema: {overlays:?}"
    );
}

#[test]
fn contract_ir_derives_schema_signals_without_projection_detour() {
    let resource = ResourceRef::concrete("v1".to_string(), "ServiceAccount".to_string());
    let mut contract = ContractIr::default();
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        Vec::new(),
        Some(resource.clone()),
    ));
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        ValueKind::Scalar,
        vec![Guard::Default {
            path: helm_schema_core::ValuesPath::parse("serviceAccount.name"),
        }],
        Some(resource),
    ));
    contract.push(ContractUse::new(
        helm_schema_core::ValuesPath::parse("podLabels"),
        YamlPath(vec!["metadata".to_string(), "labels".to_string()]),
        ValueKind::Fragment,
        Vec::new(),
        None,
    ));

    let direct_signals = contract.finalize().into_schema_signals();

    assert!(
        direct_signals
            .evidence_for(&conditional_path("serviceAccount.name"))
            .is_some_and(|evidence| evidence.facts.is_nullable),
        "semantic finalization should keep the default-guarded render claim",
    );
    sim_assert_eq!(have: provider_schema_uses_for(&direct_signals).len(), want: 1);
    assert!(
        direct_signals
            .evidence_for(&conditional_path("podLabels"))
            .is_some_and(|evidence| evidence
                .metadata_field_kinds
                .contains(&MetadataFieldKind::StringMap)),
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete requiredness scenario is clearest as one contiguous test"
)]
fn contract_ir_requiredness_evidence_is_path_local() {
    let signals = ContractIr::from_contract_uses(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("feature.enabled"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            vec![Guard::Truthy {
                path: helm_schema_core::ValuesPath::parse("feature.enabled"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("mode"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            vec![Guard::Eq {
                path: helm_schema_core::ValuesPath::parse("mode"),
                value: GuardValue::string("strict"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("optional"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            vec![Guard::Not {
                path: helm_schema_core::ValuesPath::parse("optional"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("resourcesPreset"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            vec![Guard::NotEq {
                path: helm_schema_core::ValuesPath::parse("resourcesPreset"),
                value: GuardValue::string("none"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("either.primary"),
            YamlPath(vec!["metadata".to_string(), "name".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Or {
                paths: vec![
                    helm_schema_core::ValuesPath::parse("either.primary"),
                    helm_schema_core::ValuesPath::parse("either.fallback"),
                ],
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("ranged"),
            YamlPath(vec!["spec".to_string(), "ports".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Range {
                path: helm_schema_core::ValuesPath::parse("ranged"),
            }],
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("defaulted"),
            YamlPath(vec!["metadata".to_string(), "labels".to_string()]),
            ValueKind::Scalar,
            vec![Guard::Default {
                path: helm_schema_core::ValuesPath::parse("defaulted"),
            }],
            None,
        ),
    ])
    .finalize()
    .into_schema_signals();

    let evidence = signals.schema_evidence_by_value_path();

    assert!(
        evidence
            .get(&conditional_path("feature.enabled"))
            .is_some_and(|evidence| evidence.requiredness.is_positive_header)
    );
    assert!(
        evidence
            .get(&conditional_path("mode"))
            .is_some_and(|evidence| evidence.requiredness.is_positive_header)
    );
    assert!(
        evidence
            .get(&conditional_path("optional"))
            .is_some_and(|evidence| evidence.requiredness.is_conditionally_optional)
    );
    assert!(
        evidence
            .get(&conditional_path("resourcesPreset"))
            .is_some_and(|evidence| evidence.requiredness.is_conditionally_optional)
    );
    assert!(
        evidence
            .get(&conditional_path("either.primary"))
            .is_some_and(|evidence| evidence.requiredness.is_conditionally_optional)
    );
    assert!(
        evidence
            .get(&conditional_path("either.fallback"))
            .is_some_and(|evidence| evidence.requiredness.is_conditionally_optional)
    );
    assert!(
        evidence
            .get(&conditional_path("defaulted"))
            .is_some_and(|evidence| evidence.requiredness.has_default_fallback)
    );
    assert!(
        evidence
            .get(&conditional_path("ranged"))
            .is_some_and(|evidence| !evidence.requiredness.is_positive_header)
    );
}

#[test]
fn contract_ir_requiredness_evidence_ignores_pathless_scalar_non_headers() {
    let signals = ContractIr::from_contract_uses(vec![
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("rendered.value"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ),
        ContractUse::new(
            helm_schema_core::ValuesPath::parse("helper.dependency"),
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            vec![Guard::With {
                path: helm_schema_core::ValuesPath::parse("helper.scope"),
            }],
            None,
        ),
    ])
    .finalize()
    .into_schema_signals();

    assert!(
        signals
            .schema_evidence_by_value_path()
            .values()
            .all(|evidence| !evidence.requiredness.is_positive_header),
        "plain pathless scalar uses must not be treated as positive header facts: {:#?}",
        signals.schema_evidence_by_value_path()
    );
    sim_assert_eq!(
        have: signals
            .schema_evidence_by_value_path()
            .iter()
            .filter(|(path, _)| {
                matches!(path.encode().as_str(), "helper.dependency" | "rendered.value")
            })
            .map(|(path, evidence)| (path.clone(), evidence.facts.has_non_control_use))
            .collect::<Vec<_>>(),
        want: vec![
            (conditional_path("helper.dependency"), false),
            (conditional_path("rendered.value"), false),
        ]
    );
}

#[test]
fn widened_dependencies_only_admit_paths_beneath_closed_roots() -> eyre::Result<()> {
    let signals = signals_for(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("guard.deep.flag"),
        YamlPath(Vec::new()),
        ValueKind::WidenedDependency,
        Vec::new(),
        None,
    )]);
    let evidence = signals
        .evidence_for(&conditional_path("guard.deep.flag"))
        .ok_or_eyre("widened dependency evidence")?;

    assert!(
        signals
            .referenced_value_paths()
            .contains(&conditional_path("guard.deep.flag")),
        "the dependency must keep its path admitted beneath a closed root"
    );
    assert!(
        !evidence.facts.has_non_control_use
            && !evidence.facts.used_as_yaml_serialized
            && !evidence.facts.used_as_fragment
            && evidence.provider_schema_uses.is_empty(),
        "the widened dependency must not masquerade as a render fact: {evidence:#?}"
    );
    Ok(())
}

#[test]
fn unsupported_conditional_row_does_not_promote_sink_evidence() {
    let signals = signals_for_template(indoc! {r"
        {{- if mystery .Values.version }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ .Values.name }}
        {{- end }}
    "});
    assert!(
        signals
            .evidence_for(&conditional_path("name"))
            .is_none_or(|evidence| evidence.provider_schema_uses.is_empty()),
        "a sink hidden behind an unlowerable condition cannot constrain the global path: {:#?}",
        signals.schema_evidence_by_value_path(),
    );
    assert!(
        signals
            .evidence_for(&conditional_path("name"))
            .is_none_or(|evidence| evidence.metadata_field_kinds.is_empty()),
        "branch-local metadata typing cannot escape an unlowerable condition: {:#?}",
        signals.schema_evidence_by_value_path(),
    );
    assert!(
        signals
            .evidence_for(&conditional_path("name"))
            .is_none_or(|evidence| evidence.conditional_overlays.is_empty()),
        "an unlowerable condition cannot be represented as a conditional overlay: {:#?}",
        signals.schema_evidence_by_value_path(),
    );
}

#[test]
fn foreign_range_retains_serialized_tolerance() -> eyre::Result<()> {
    let signals = signals_for(vec![ContractUse::new(
        conditional_path("port"),
        YamlPath(Vec::new()),
        ValueKind::Serialized,
        vec![Guard::Range {
            path: conditional_path("listeners"),
        }],
        None,
    )]);
    let evidence = signals
        .evidence_for(&conditional_path("port"))
        .ok_or_eyre("port evidence")?;
    assert!(evidence.has_unlowerable_serialized_use);
    assert!(!evidence.facts.used_as_serialized);
    sim_assert_eq!(
        have: evidence.provider_schema_uses.as_slice(),
        want: &[] as &[helm_schema_core::ProviderSchemaUse]
    );
    sim_assert_eq!(
        have: evidence.conditional_overlays.as_slice(),
        want: &[] as &[helm_schema_core::ConditionalPathOverlay]
    );
    Ok(())
}

#[test]
fn unlowerable_output_selection_does_not_claim_a_path_wide_string_consumer() -> eyre::Result<()> {
    let signals = signals_for_template(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          token: {{ printf "%q" .Values.alpha | default .Values.omega | b64enc }}
    "#});
    let evidence = signals
        .evidence_for(&conditional_path("omega"))
        .ok_or_eyre("omega evidence")?;

    assert!(
        !evidence.facts.has_non_self_guarded_string_contract,
        "an unlowerable output selector must not become a path-wide raw consumer: {evidence:#?}"
    );
    Ok(())
}

#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): foreign range does not globalize strict consumer; tracked in plan/value-algebra-r3b.md follow-ups"]
fn foreign_range_does_not_globalize_strict_consumer() {
    let signals = signals_for_template(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          keys: |
            {{- range .Values.items }}
            {{ keys $.Values.config | join "," }}
            {{- end }}
    "#});
    let evidence = signals
        .evidence_for(&conditional_path("config"))
        .expect("strict consumer evidence");

    assert!(
        !evidence.requirement_implications.is_empty()
            && evidence.requirement_implications.iter().all(|implication| {
                implication.outer_guards.iter().any(|guard| {
                    matches!(
                        guard,
                        helm_schema_core::ConditionalGuard::Truthy { path }
                            if path == &conditional_path("items")
                    )
                })
            }),
        "a strict call that only executes inside a foreign range binds only behind \
         the iteration's liveness (the body executed, so the direct collection is \
         truthy), never globally: {evidence:#?}",
    );
}

#[test]
fn nested_member_range_abstains_under_unlowerable_outer_guard() {
    let signals = signals_for_template(indoc! {r"
        {{- if mystery .Values.version }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          values: |
            {{- range $group := .Values.groups }}
            {{- range $item := $group }}
            {{ $item }}
            {{- end }}
            {{- end }}
        {{- end }}
    "});
    assert!(
        signals
            .evidence_for(&conditional_path("groups"))
            .is_none_or(|evidence| {
                !evidence.requirement_implications.iter().any(|implication| {
                    matches!(
                        implication.target,
                        helm_schema_core::ContractRequirementTarget::Members { .. }
                    )
                })
            }),
        "a nested range cannot impose a member contract after its outer guard was lost: {:#?}",
        signals.schema_evidence_by_value_path(),
    );
}

#[test]
fn unlowerable_mixed_guard_retains_its_values_path_reference() {
    let signals = signals_for_template(indoc! {r#"
        {{- if .Values.alertmanager.enabled }}
        {{- if .Values.alertmanager.ingress.enabled }}
        {{- if and .Values.alertmanager.ingress.className (semverCompare ">=1.18-0" .Capabilities.KubeVersion.GitVersion) }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          class: {{ .Values.alertmanager.ingress.className }}
        {{- end }}
        {{- end }}
        {{- end }}
    "#});

    let evidence = signals
        .evidence_for(&conditional_path("alertmanager.ingress.className"))
        .unwrap_or_else(|| panic!("mixed guard path reference disappeared: {signals:#?}"));
    assert!(
        evidence.provider_schema_uses.is_empty(),
        "the opaque semver arm must still block provider typing: {evidence:#?}"
    );
}

#[test]
fn statically_false_capability_branch_contributes_no_body_evidence() {
    let signals = signals_for_template_at_kubernetes_version(
        indoc! {r#"
            {{- if semverCompare "<1.6-0" .Capabilities.KubeVersion.GitVersion }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: test
            data:
              dead: {{ toJson .Values.dead }}
            {{- end }}
        "#},
        "1.35.0",
    );

    assert!(
        signals.evidence_for(&conditional_path("dead")).is_none(),
        "a branch excluded by the configured Kubernetes version must not contribute render evidence: {signals:#?}"
    );
}

#[test]
fn statically_true_short_circuit_arm_keeps_its_values_execution_guard() -> eyre::Result<()> {
    let source = indoc! {r#"
            {{- if and .Values.tolerations (semverCompare "^1.6-0" .Capabilities.KubeVersion.GitVersion) }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: test
            data:
              live: {{ toYaml .Values.tolerations | quote }}
            {{- end }}
        "#};
    let defines = DefineIndex::new();
    let finalized = SymbolicIrContext::with_policy(
        &defines,
        crate::SymbolicPolicy {
            kubernetes_version: Some("1.35.0".to_string()),
            ..crate::SymbolicPolicy::default()
        },
    )
    .generate_contract_ir(source)
    .finalize();
    let uses = finalized.uses().to_vec();
    let signals = finalized.into_schema_signals();

    let evidence = signals
        .evidence_for(&conditional_path("tolerations"))
        .ok_or_eyre("live branch lost its values evidence")?;
    assert!(
        evidence.facts.has_self_guarded_render_use
            && evidence.facts.all_render_uses_self_guarded.holds()
            && !evidence.facts.has_unconditional_render_use,
        "the constant capability operand must not erase the preceding values execution guard: \
         evidence={evidence:#?}; uses={uses:#?}"
    );

    Ok(())
}

#[test]
fn member_row_without_direct_range_identity_does_not_seed_schema_paths() {
    let signals = signals_for(vec![ContractUse::new(
        helm_schema_core::ValuesPath::parse("$sentinel.*"),
        YamlPath(Vec::new()),
        ValueKind::Scalar,
        vec![Guard::Range {
            path: helm_schema_core::ValuesPath::parse("$sentinel"),
        }],
        None,
    )]);

    assert!(
        signals
            .evidence_for(&conditional_path("$sentinel"))
            .is_none()
    );
    assert!(
        signals
            .evidence_for(&conditional_path("$sentinel.*"))
            .is_none()
    );
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): direct ranged nested sentinel retains its member contract; tracked in plan/value-algebra-r3b.md follow-ups"]
fn direct_ranged_nested_sentinel_retains_its_member_contract() {
    let signals = signals_for_template(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          rendered: |
            {{- range $entry := .Values.entries }}
            {{ tpl (get $entry "$tplYaml") $ }}
            {{- end }}
    "#});

    let evidence = signals
        .evidence_for(&conditional_path("entries"))
        .unwrap_or_else(|| {
            panic!(
                "direct ranged sentinel member must survive: {:#?}",
                signals.schema_evidence_by_value_path()
            )
        });
    assert!(
        evidence.requirement_implications.iter().any(|implication| {
            implication.target
                == helm_schema_core::ContractRequirementTarget::MembersAt {
                    target_path: vec!["$tplYaml".to_string()],
                    allow_integer: true,
                }
                && implication.requirements
                    == vec![helm_schema_core::FailValueRequirement::SchemaType(
                        "string".to_string(),
                    )]
        }),
        "tpl must retain its scoped string contract on the nested sentinel: {evidence:#?}"
    );
    assert!(
        signals
            .evidence_for(&conditional_path("$tplYaml"))
            .is_none()
    );
    assert!(
        signals
            .evidence_for(&conditional_path("$tplYaml.*"))
            .is_none()
    );
}

#[test]
fn get_on_destructured_range_value_requires_object_members() {
    let signals = signals_for_template(indoc! {r#"
        {{- range $name, $context := .Values.contexts }}
        {{- $_ := get $context "creds" }}
        {{- end }}
    "#});
    let evidence = signals
        .evidence_for(&conditional_path("contexts"))
        .expect("direct range evidence");

    assert!(evidence.requirement_implications.iter().any(|implication| {
        matches!(
            implication.target,
            helm_schema_core::ContractRequirementTarget::Members {
                allow_integer: false
            }
        ) && implication.requirements
            == vec![helm_schema_core::FailValueRequirement::SchemaType(
                "object".to_string(),
            )]
    }));
}

#[test]
fn unknown_member_access_site_makes_the_exact_domain_incomplete() -> eyre::Result<()> {
    let signals = signals_for_template(indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- if .Values.exact }}
          exact: {{ .Values.host.first | quote }}
          {{- end }}
          {{- if (lookup "v1" "ConfigMap" "" "dynamic") }}
          dynamic: {{ .Values.host.second | quote }}
          {{- end }}
    "#});
    let evidence = signals
        .evidence_for(&conditional_path("host"))
        .ok_or_eyre("expected member-host evidence")?;
    let completeness = evidence
        .requirement_implications
        .iter()
        .flat_map(|implication| &implication.requirements)
        .filter_map(|requirement| match requirement {
            helm_schema_core::FailValueRequirement::MemberHost {
                complete_domain, ..
            } => Some(*complete_domain),
            _ => None,
        })
        .collect::<Vec<_>>();

    sim_assert_eq!(have: completeness, want: vec![false]);
    Ok(())
}

/// A range-scoped dot handed to a strict Go parameter keeps the member's
/// truthy-scoped kind requirement.
///
/// `hasKey` type-asserts its map parameter before any nil handling, so a
/// range member reaches it strictly and the capture claims the kind even for
/// null. The member's own truthiness selection already excuses that null, so
/// the strict and nil-tolerant requirements state the same constraint here
/// and the lowering must not abstain (airflow's `containerSecurityContext`
/// over `workers.celery.sets[*].persistence`).
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): strict parameter over ranged member keeps truthy scoped kind; tracked in plan/value-algebra-r3b.md follow-ups"]
fn strict_parameter_over_ranged_member_keeps_truthy_scoped_kind() -> eyre::Result<()> {
    use helm_schema_core::{
        ContractRequirementImplication, ContractRequirementTarget, FailValueRequirement,
    };

    let helpers = indoc! {r#"
        {{- define "repro.containerSecurityContext" -}}
        {{- range . }}
        {{- if hasKey . "securityContexts" }}found{{ end }}
        {{- end }}
        {{- end }}
    "#};
    let source = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- range .Values.sets }}
          {{- if .persistence }}
          entry: {{ include "repro.containerSecurityContext" (list .persistence $.Values) | quote }}
          {{- end }}
          {{- end }}
    "#};
    let mut defines = DefineIndex::new();
    defines.add_file_source("_helpers.tpl", helpers);
    let signals = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals();
    let evidence = signals
        .evidence_for(&conditional_path("sets"))
        .ok_or_eyre("sets evidence")?;
    let member_requirements = evidence
        .requirement_implications
        .iter()
        .filter(|implication| {
            matches!(
                implication.target,
                ContractRequirementTarget::MembersAt { .. }
            )
        })
        .cloned()
        .collect::<Vec<_>>();

    sim_assert_eq!(have: &member_requirements, want: &vec![
        ContractRequirementImplication::new(
            Vec::new(),
            ContractRequirementTarget::MembersAt {
                target_path: vec!["persistence".to_string()],
                allow_integer: true,
            },
            vec![FailValueRequirement::TruthyImpliesSchemaType(
                "object".to_string(),
            )],
        ),
    ]);
    Ok(())
}

fn value_requirements_for(
    signals: &ContractSchemaSignals,
    path: &str,
) -> eyre::Result<Vec<helm_schema_core::ContractRequirementImplication>> {
    let evidence = signals
        .evidence_for(&conditional_path(path))
        .ok_or_eyre("ranged path evidence")?;
    Ok(evidence
        .requirement_implications
        .iter()
        .filter(|implication| {
            implication.target == helm_schema_core::ContractRequirementTarget::Value
        })
        .cloned()
        .collect())
}

fn unconditional_iterable_requirement() -> Vec<helm_schema_core::ContractRequirementImplication> {
    vec![helm_schema_core::ContractRequirementImplication::new(
        Vec::new(),
        helm_schema_core::ContractRequirementTarget::Value,
        vec![helm_schema_core::FailValueRequirement::Iterable {
            allow_integer: true,
        }],
    )]
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): range under root rebinding with keeps the plain range contract; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_under_root_rebinding_with_keeps_the_plain_range_contract() -> eyre::Result<()> {
    // Helm's root context always carries its built-in objects, so
    // `with $dot := .` never gates its body (falco `services.yaml`).
    let rebound = signals_for_template(indoc! {r"
        {{- with $dot := . }}
        {{- range $service := $dot.Values.services }}
        ---
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ $service.name }}
        {{- end }}
        {{- end }}
    "});
    let plain = signals_for_template(indoc! {r"
        {{- range $service := .Values.services }}
        ---
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ $service.name }}
        {{- end }}
    "});
    let rebound_evidence = rebound
        .evidence_for(&conditional_path("services"))
        .ok_or_eyre("rebound services evidence")?;
    let plain_evidence = plain
        .evidence_for(&conditional_path("services"))
        .ok_or_eyre("plain services evidence")?;
    sim_assert_eq!(have: rebound_evidence, want: plain_evidence);
    sim_assert_eq!(
        have: value_requirements_for(&rebound, "services")?,
        want: unconditional_iterable_requirement()
    );
    Ok(())
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): range under dollar rebinding with keeps the plain range contract; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_under_dollar_rebinding_with_keeps_the_plain_range_contract() -> eyre::Result<()> {
    let signals = signals_for_template(indoc! {r"
        {{- with $root := $ }}
        {{- range $root.Values.items }}
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: item
        {{- end }}
        {{- end }}
    "});
    sim_assert_eq!(
        have: value_requirements_for(&signals, "items")?,
        want: unconditional_iterable_requirement()
    );
    Ok(())
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): guarded range under root rebinding keeps its overlay; tracked in plan/value-algebra-r3b.md follow-ups"]
fn guarded_range_under_root_rebinding_keeps_its_overlay() -> eyre::Result<()> {
    let rebound = signals_for_template(indoc! {r"
        {{- with $dot := . }}
        {{- if $dot.Values.enabled }}
        {{- range $service := $dot.Values.services }}
        ---
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ $service.name }}
        {{- end }}
        {{- end }}
        {{- end }}
    "});
    let plain = signals_for_template(indoc! {r"
        {{- if .Values.enabled }}
        {{- range $service := .Values.services }}
        ---
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ $service.name }}
        {{- end }}
        {{- end }}
    "});
    let rebound_evidence = rebound
        .evidence_for(&conditional_path("services"))
        .ok_or_eyre("rebound services evidence")?;
    let plain_evidence = plain
        .evidence_for(&conditional_path("services"))
        .ok_or_eyre("plain services evidence")?;
    sim_assert_eq!(have: rebound_evidence, want: plain_evidence);
    sim_assert_eq!(
        have: value_requirements_for(&rebound, "services")?,
        want: vec![helm_schema_core::ContractRequirementImplication::new(
            vec![ConditionalGuard::Truthy {
                path: conditional_path("enabled"),
            }],
            helm_schema_core::ContractRequirementTarget::Value,
            vec![helm_schema_core::FailValueRequirement::Iterable {
                allow_integer: true,
            }],
        )]
    );
    sim_assert_eq!(
        have: conditional_overlays_for(&rebound)
            .into_iter()
            .map(|overlay| (overlay.target_value_path, overlay.guards))
            .filter(|(path, _)| path == &conditional_path("services"))
            .collect::<Vec<_>>(),
        want: vec![(
            conditional_path("services"),
            vec![ConditionalGuard::Truthy {
                path: conditional_path("enabled"),
            }],
        )]
    );
    Ok(())
}

fn signals_with_helpers(helpers: &str, source: &str) -> ContractSchemaSignals {
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", helpers);
    SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals()
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): range under list packed root with keeps the plain range contract; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_under_list_packed_root_with_keeps_the_plain_range_contract() -> eyre::Result<()> {
    // zabbix `zabbix.postgresAccess.variables`: the helper rebinds the
    // packed root with `with index . 1`, which never gates its body.
    let signals = signals_with_helpers(
        indoc! {r#"
            {{- define "services" -}}
            {{- with index . 1 }}
            {{- range $service := .Values.services }}
            ---
            apiVersion: v1
            kind: Service
            metadata:
              name: {{ $service.name }}
            {{- end }}
            {{- end }}
            {{- end -}}
        "#},
        indoc! {r#"
            {{- include "services" (list $ . "server") }}
        "#},
    );
    sim_assert_eq!(
        have: value_requirements_for(&signals, "services")?,
        want: unconditional_iterable_requirement()
    );
    Ok(())
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): range inside included define keeps iterable domain; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_inside_included_define_keeps_iterable_domain() -> eyre::Result<()> {
    let signals = signals_with_helpers(
        indoc! {r#"
            {{- define "services" -}}
            {{- range $service := .Values.services }}
            ---
            apiVersion: v1
            kind: Service
            metadata:
              name: {{ $service.name }}
            {{- end }}
            {{- end -}}
        "#},
        indoc! {r#"
            {{- include "services" . }}
        "#},
    );
    sim_assert_eq!(
        have: value_requirements_for(&signals, "services")?,
        want: unconditional_iterable_requirement()
    );
    Ok(())
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): range over member of dict packed argument keeps iterable domain; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_over_member_of_dict_packed_argument_keeps_iterable_domain() -> eyre::Result<()> {
    // bitnami `common.images.renderPullSecrets`, reached through
    // `dict "images" (list .Values.image)`: the one-element list literal
    // iterates exactly, so the inner range operand is `image.pullSecrets`.
    let signals = signals_with_helpers(
        indoc! {r#"
            {{- define "pullSecrets" -}}
            {{- range .images -}}
            {{- range .pullSecrets }}
            - name: {{ if kindIs "map" . }}{{ .name }}{{ else }}{{ . }}{{ end }}
            {{- end -}}
            {{- end -}}
            {{- end -}}
        "#},
        indoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: test
            spec:
              imagePullSecrets:
              {{- include "pullSecrets" (dict "images" (list .Values.image) "context" $) | nindent 2 }}
        "#},
    );
    sim_assert_eq!(
        have: value_requirements_for(&signals, "image.pullSecrets")?,
        want: unconditional_iterable_requirement()
    );
    Ok(())
}

#[test]
fn executed_dependency_read_retains_scoped_self_type_permission_without_consumer_facts()
-> eyre::Result<()> {
    let mut guards = vec![
        ConditionalGuard::Truthy {
            path: conditional_path("enabled"),
        },
        ConditionalGuard::TypeIs {
            path: conditional_path("autoscaling"),
            schema_type: "string".to_string(),
        },
    ];
    ConditionalGuard::canonicalize_conjunction(&mut guards);
    let row = ContractUse::with_condition_and_provenances(
        conditional_path("autoscaling"),
        YamlPath(Vec::new()),
        ValueKind::WidenedDependency,
        helm_schema_core::GuardDnf::from_conjunction(
            guards.iter().map(ConditionalGuard::predicate),
        ),
        None,
        Vec::new(),
    );
    // The kindIs operand is read before dispatch, then read again inside the selected arm.
    let unconditional = ContractUse::new(
        conditional_path("autoscaling"),
        YamlPath(Vec::new()),
        ValueKind::WidenedDependency,
        Vec::new(),
        None,
    );
    let signals = signals_for(vec![unconditional, row]);
    let evidence = signals
        .evidence_for(&conditional_path("autoscaling"))
        .ok_or_eyre("missing read evidence")?;
    sim_assert_eq!(have: evidence.conditional_overlays.len(), want: 1);
    let overlay = evidence
        .conditional_overlays
        .first()
        .ok_or_eyre("missing scoped dispatch permission")?;
    sim_assert_eq!(have: &overlay.guards, want: &guards);
    sim_assert_eq!(have: evidence.guard_predicates.as_slice(), want: &[] as &[ConditionalGuard]);
    sim_assert_eq!(have: evidence.facts.has_render_use, want: false);
    sim_assert_eq!(have: overlay.evidence.facts.has_render_use, want: false);
    sim_assert_eq!(have: overlay.evidence.provider_schema_uses.len(), want: 0);
    sim_assert_eq!(have: evidence.requirement_implications.len(), want: 0);
    Ok(())
}

#[test]
fn dependency_read_dispatch_permission_needs_positive_exact_self_type() {
    let positive = helm_schema_core::Predicate::from(Guard::TypeIs {
        path: conditional_path("tested"),
        schema_type: "string".to_string(),
    });
    for (source, kind, condition) in [
        (
            "tested",
            ValueKind::WidenedDependency,
            positive.clone().negated(),
        ),
        ("other", ValueKind::WidenedDependency, positive.clone()),
        ("", ValueKind::WidenedDependency, positive.clone()),
        ("tested", ValueKind::WidenedRegion, positive.clone()),
        (
            "tested",
            ValueKind::WidenedDependency,
            helm_schema_core::Predicate::all(vec![
                positive,
                helm_schema_core::Predicate::approximate(
                    "partial review branch",
                    std::collections::BTreeSet::new(),
                ),
            ]),
        ),
    ] {
        let row = ContractUse::with_condition_and_provenances(
            conditional_path(source),
            YamlPath(Vec::new()),
            kind,
            helm_schema_core::GuardDnf::from_conjunction([condition]),
            None,
            Vec::new(),
        );
        let signals = signals_for(vec![row]);
        let overlays = signals
            .evidence_for(&conditional_path(source))
            .map(|evidence| evidence.conditional_overlays.as_slice())
            .unwrap_or_default();
        sim_assert_eq!(have: overlays.len(), want: 0);
    }
}

#[test]
fn conditional_guard_conversion_preserves_negative_pattern_string_domain() {
    let signals = signals_for(vec![ContractUse::new(
        conditional_path("target"),
        YamlPath(vec!["spec".to_string(), "value".to_string()]),
        ValueKind::Scalar,
        vec![Guard::NotMatchesPattern {
            path: conditional_path("mode"),
            pattern: "^external$".to_string(),
        }],
        None,
    )]);
    // The complement still excludes non-string inputs to the regex consumer.
    let mut expected = vec![
        ConditionalGuard::TypeIs {
            path: conditional_path("mode"),
            schema_type: "string".to_string(),
        },
        ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::MatchesPattern {
            path: conditional_path("mode"),
            pattern: "^external$".to_string(),
        })),
    ];
    ConditionalGuard::canonicalize_conjunction(&mut expected);
    sim_assert_eq!(
        have: conditional_overlays_for(&signals).into_iter().map(|overlay| overlay.guards).collect::<Vec<_>>(),
        want: vec![vec![ConditionalGuard::AllOf(expected.into())]],
    );
}

#[test]
fn conditional_guard_conversion_preserves_self_dispatch_and_member_bound() -> eyre::Result<()> {
    // Each self condition partitions the target's input domain instead of
    // describing the row's ordinary truthiness firing condition.
    for guard in [
        Guard::TypeIs {
            path: conditional_path("target"),
            schema_type: "string".to_string(),
        },
        Guard::NotTypeIs {
            path: conditional_path("target"),
            schema_type: "string".to_string(),
        },
        Guard::MinMembers {
            path: conditional_path("target"),
            bound: 2,
        },
    ] {
        let expected = ConditionalGuard::try_from(&guard)
            .map_err(|()| eyre::eyre!("self dispatch guard must support conditional conversion"))?;
        let signals = signals_for(vec![ContractUse::new(
            conditional_path("target"),
            YamlPath(vec!["spec".to_string(), "value".to_string()]),
            ValueKind::Scalar,
            vec![guard],
            None,
        )]);
        sim_assert_eq!(
            have: conditional_overlays_for(&signals).into_iter().map(|overlay| overlay.guards).collect::<Vec<_>>(),
            want: vec![vec![expected]],
        );
    }
    Ok(())
}

/// Law (`review-fix-1` #5): chart-authored `kindIs "map"` guards must survive in
/// `evidence.guard_predicates` on a `GoFormattedMap` row, while plain `note: {{ .Values.x }}`
/// must not invent synthetic `TypeIs(x, "object"|"array")` entries in `guard_predicates`.
#[test]
fn chart_authored_kind_is_map_guard_survives_on_go_formatted_row() -> eyre::Result<()> {
    let expected_type_is = ConditionalGuard::TypeIs {
        path: conditional_path("x"),
        schema_type: "object".to_owned(),
    };
    // A `GoFormattedMap` row carrying a chart-authored `TypeIs(x, "object")` guard must retain
    // that guard in `evidence.guard_predicates` (no post-hoc filter dropping self-`TypeIs`).
    let row_only_signals = signals_for(vec![ContractUse::new(
        conditional_path("x"),
        YamlPath(vec!["data".to_owned(), "note".to_owned()]),
        ValueKind::GoFormattedMap,
        vec![Guard::TypeIs {
            path: conditional_path("x"),
            schema_type: "object".to_owned(),
        }],
        None,
    )]);
    let row_only_evidence = row_only_signals
        .evidence_for(&conditional_path("x"))
        .ok_or_eyre("missing evidence for GoFormattedMap row")?;
    assert!(
        row_only_evidence
            .guard_predicates
            .contains(&expected_type_is),
        "chart-authored TypeIs(x, \"object\") on GoFormattedMap was dropped post-hoc: {:?}",
        row_only_evidence.guard_predicates
    );

    let guarded_signals = signals_for_template(indoc::indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
        data:
          {{- if kindIs "map" .Values.x }}
          note: {{ .Values.x }}
          {{- end }}
    "#});
    let guarded_evidence = guarded_signals
        .evidence_for(&conditional_path("x"))
        .ok_or_eyre("missing evidence for guarded x")?;
    assert!(
        guarded_evidence
            .guard_predicates
            .contains(&expected_type_is),
        "chart-authored kindIs \"map\" guard was dropped: {:?}",
        guarded_evidence.guard_predicates
    );

    let plain_signals = signals_for_template(indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
        data:
          note: {{ .Values.x }}
    "});
    let plain_evidence = plain_signals
        .evidence_for(&conditional_path("x"))
        .ok_or_eyre("missing evidence for plain x")?;
    assert!(
        !plain_evidence.guard_predicates.iter().any(|guard| matches!(
            guard,
            ConditionalGuard::TypeIs { path, schema_type }
                if path == &conditional_path("x") && matches!(schema_type.as_str(), "object" | "array")
        )),
        "plain scalar formatting leaked synthetic TypeIs into guard_predicates: {:?}",
        plain_evidence.guard_predicates
    );
    Ok(())
}
