//! Provider-presence projections over structurally transformed sources.

use std::collections::BTreeMap;

use color_eyre::eyre;
use helm_schema_core::{
    ConditionalGuard, ConditionalOverlayEvidence, ConditionalOverlayFlavor, ConditionalPathOverlay,
    ContractPathSchemaEvidence, ContractRequirementImplication, ContractRequirementTarget,
    ContractSchemaSignals, ContractValuePathFacts, FailValueRequirement, ProviderSchemaUse,
    ResourceRef, ValueKind, ValuesPath, YamlPath,
};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use super::provider;

/// A provider use of one layer of a merged map: the layer supplies the key
/// where `selection` holds, so the rendered value is the merged result.
fn hpa_merge_layer_use(
    value_path: &str,
    selection: ConditionalGuard,
    outer_guards: Vec<ConditionalGuard>,
) -> ProviderSchemaUse {
    ProviderSchemaUse {
        value_path: ValuesPath::parse(value_path),
        path: YamlPath(vec!["spec".to_string(), "maxReplicas".to_string()]),
        kind: ValueKind::Scalar,
        stringified: false,
        plain_scalar_placement: helm_schema_core::PlainScalarPlacement::Unknown,
        text_preimage: None,
        strip_marker: false,
        resource: ResourceRef::concrete(
            "autoscaling/v2".to_string(),
            "HorizontalPodAutoscaler".to_string(),
        ),
        is_self_range_collection: false,
        source_reach: helm_schema_core::SourceReach::Any,
        template_supplied_member_keys: std::collections::BTreeMap::new(),
        split_segment: None,
        merge_layers: Some(helm_schema_core::MergeProjection::Selected { member: selection }),
        range_key: false,
        nil_omitting: false,
        omitted_members: BTreeMap::new(),
        outer_guards,
    }
}

/// A provider reads the merged value, so an absent preferred leaf selects
/// the fallback instead of rendering null. Neither the direct nor ranged
/// source-presence lane may require that preferred leaf independently.
#[test]
fn merge_layer_presence_belongs_to_the_combined_result() -> eyre::Result<()> {
    let direct_path = "preferred.maxReplicaCount";
    let member_path = "sets.*.maxReplicaCount";
    let evidence = BTreeMap::from([
        (
            ValuesPath::parse(direct_path),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                facts: ContractValuePathFacts {
                    has_unconditional_render_use: true,
                    ..ContractValuePathFacts::default()
                },
                provider_schema_uses: vec![hpa_merge_layer_use(
                    direct_path,
                    ConditionalGuard::Truthy {
                        path: ValuesPath::parse("fallback.maxReplicaCount"),
                    },
                    Vec::new(),
                )],
                ..ContractPathSchemaEvidence::default()
            },
        ),
        (
            ValuesPath::parse(member_path),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                provider_schema_uses: vec![hpa_merge_layer_use(
                    member_path,
                    ConditionalGuard::Truthy {
                        path: ValuesPath::parse("fallback.maxReplicaCount"),
                    },
                    vec![ConditionalGuard::Truthy {
                        path: helm_schema_core::ValuesPath::parse("sets.*.enabled"),
                    }],
                )],
                ..ContractPathSchemaEvidence::default()
            },
        ),
    ]);
    let signals = ContractSchemaSignals::new(evidence, Vec::new());
    let values = serde_yaml::from_str(indoc! {"
        preferred:
          maxReplicaCount: 5
    "})?;
    let no_dependency_defaults = serde_yaml::from_str("{}")?;
    let provider = provider();
    let provider_resolutions =
        crate::provider_resolution::ProviderSchemaResolutions::resolve(&signals, &provider);

    let direct = crate::provider_requirement_synthesis::synthesized_required_source_implications(
        &signals,
        &values,
        &no_dependency_defaults,
        &no_dependency_defaults,
        None,
        &provider_resolutions,
    );
    let ranged =
        crate::provider_requirement_synthesis::synthesized_ranged_member_required_implications(
            &signals,
            &no_dependency_defaults,
            &provider_resolutions,
        );

    sim_assert_eq!(
        have: direct,
        want: BTreeMap::<ValuesPath, Vec<ContractRequirementImplication>>::new()
    );
    sim_assert_eq!(
        have: ranged,
        want: BTreeMap::<ValuesPath, Vec<ContractRequirementImplication>>::new()
    );

    Ok(())
}

/// Null tolerance belongs to the provider use, not the whole values path.
/// Another partial-scalar use may make the path aggregate non-nullable while
/// this self-guarded provider slot still cannot require the source.
#[test]
fn null_tolerant_provider_use_does_not_require_source() -> eyre::Result<()> {
    let value_path = "webhook.securePort";
    let mut use_ = hpa_merge_layer_use(
        value_path,
        ConditionalGuard::AllOf(Vec::new().into()),
        Vec::new(),
    );
    use_.merge_layers = None;
    use_.source_reach = helm_schema_core::SourceReach::NonNull;
    let evidence = BTreeMap::from([(
        ValuesPath::parse(value_path),
        ContractPathSchemaEvidence {
            is_referenced_value_path: true,
            facts: ContractValuePathFacts {
                has_unconditional_render_use: true,
                is_nullable: false,
                ..ContractValuePathFacts::default()
            },
            provider_schema_uses: vec![use_],
            ..ContractPathSchemaEvidence::default()
        },
    )]);
    let signals = ContractSchemaSignals::new(evidence, Vec::new());
    let values = serde_yaml::from_str(indoc! {"
        webhook:
          securePort: 10250
    "})?;
    let no_dependency_defaults = serde_yaml::from_str("{}")?;
    let provider = provider();
    let provider_resolutions =
        crate::provider_resolution::ProviderSchemaResolutions::resolve(&signals, &provider);

    let implications =
        crate::provider_requirement_synthesis::synthesized_required_source_implications(
            &signals,
            &values,
            &no_dependency_defaults,
            &no_dependency_defaults,
            None,
            &provider_resolutions,
        );

    sim_assert_eq!(
        have: implications,
        want: BTreeMap::<ValuesPath, Vec<ContractRequirementImplication>>::new()
    );

    Ok(())
}

/// A range-key sink runs only once the collection has a member, so the
/// provider slot cannot require the collection itself.
#[test]
fn range_key_provider_presence_does_not_require_collection() -> eyre::Result<()> {
    let value_path = "extraContainers";
    let mut use_ = hpa_merge_layer_use(
        value_path,
        ConditionalGuard::AllOf(Vec::new().into()),
        Vec::new(),
    );
    use_.merge_layers = None;
    use_.range_key = true;
    let evidence = BTreeMap::from([(
        ValuesPath::parse(value_path),
        ContractPathSchemaEvidence {
            is_referenced_value_path: true,
            facts: ContractValuePathFacts {
                has_unconditional_render_use: true,
                ..ContractValuePathFacts::default()
            },
            provider_schema_uses: vec![use_],
            ..ContractPathSchemaEvidence::default()
        },
    )]);
    let signals = ContractSchemaSignals::new(evidence, Vec::new());
    let values = serde_yaml::from_str("extraContainers: []\n")?;
    let no_dependency_defaults = serde_yaml::from_str("{}")?;
    let provider = provider();
    let provider_resolutions =
        crate::provider_resolution::ProviderSchemaResolutions::resolve(&signals, &provider);

    let implications =
        crate::provider_requirement_synthesis::synthesized_required_source_implications(
            &signals,
            &values,
            &no_dependency_defaults,
            &no_dependency_defaults,
            None,
            &provider_resolutions,
        );

    sim_assert_eq!(
        have: implications,
        want: BTreeMap::<ValuesPath, Vec<ContractRequirementImplication>>::new()
    );

    Ok(())
}

#[test]
fn guarded_provider_presence_allows_omitted_dependency_default() -> eyre::Result<()> {
    #[derive(Debug)]
    struct IntegerProvider;

    impl helm_schema_core::ResourceSchemaOracle for IntegerProvider {
        fn schema_fragment_for_use(
            &self,
            _use: &ProviderSchemaUse,
        ) -> Option<helm_schema_core::ProviderSchemaFragment> {
            Some(helm_schema_core::ProviderSchemaFragment::new(
                serde_json::json!({
                    "type": "integer",
                }),
            ))
        }
    }

    let value_path = "dependency.maxReplicaCount";
    let guards = vec![ConditionalGuard::Truthy {
        path: ValuesPath::parse("dependency.enabled"),
    }];
    let mut provider_use = hpa_merge_layer_use(
        value_path,
        ConditionalGuard::AllOf(Vec::new().into()),
        guards.clone(),
    );
    provider_use.merge_layers = None;
    let evidence = BTreeMap::from([(
        ValuesPath::parse(value_path),
        ContractPathSchemaEvidence {
            is_referenced_value_path: true,
            conditional_overlays: vec![ConditionalPathOverlay::new(
                guards.clone(),
                ConditionalOverlayEvidence {
                    provider_schema_uses: vec![provider_use],
                    ..ConditionalOverlayEvidence::default()
                },
                false,
                ConditionalOverlayFlavor::Ordinary,
            )],
            ..ContractPathSchemaEvidence::default()
        },
    )]);
    let signals = ContractSchemaSignals::new(evidence, Vec::new());
    let defaults = serde_yaml::from_str(indoc! {"
        dependency:
          maxReplicaCount: 5
    "})?;
    let no_runtime_defaults = serde_yaml::Value::Null;
    let raw_root = serde_yaml::from_str("dependency: {}\n")?;
    let provider_resolutions =
        crate::provider_resolution::ProviderSchemaResolutions::resolve(&signals, &IntegerProvider);
    let omitted = BTreeMap::from([(
        ValuesPath::parse(value_path),
        vec![ContractRequirementImplication::new(
            guards.clone(),
            ContractRequirementTarget::Value,
            vec![FailValueRequirement::NotSchemaType("null".to_owned())],
        )],
    )]);
    let mut required = omitted.clone();
    required.insert(
        ValuesPath::parse("dependency"),
        vec![ContractRequirementImplication::new(
            guards,
            ContractRequirementTarget::Value,
            vec![FailValueRequirement::HasMemberEvenDefaulted(
                "maxReplicaCount".to_owned(),
            )],
        )],
    );
    for (raw, expected) in [
        (Some(&raw_root), omitted),
        (Some(&defaults), required.clone()),
        (None, required),
    ] {
        let implications =
            crate::provider_requirement_synthesis::synthesized_required_source_implications(
                &signals,
                &defaults,
                &no_runtime_defaults,
                &defaults,
                raw,
                &provider_resolutions,
            );
        sim_assert_eq!(have: implications, want: expected, "raw root: {raw:?}");
    }
    Ok(())
}

/// An outer prefix survival guard of the form `flag ∨ preserved(leaf)` still holds when `flag`
/// is true and `leaf` is absent or null, so it must NOT suppress requiring `leaf`. By contrast,
/// a guard that forces `leaf` to be present and non-null (`Truthy(leaf)`) still suppresses it.
#[test]
fn disjunctive_prefix_guard_referencing_leaf_still_requires_source() -> eyre::Result<()> {
    #[derive(Debug)]
    struct IntegerProvider;

    impl helm_schema_core::ResourceSchemaOracle for IntegerProvider {
        fn schema_fragment_for_use(
            &self,
            _use: &ProviderSchemaUse,
        ) -> Option<helm_schema_core::ProviderSchemaFragment> {
            Some(helm_schema_core::ProviderSchemaFragment::new(
                serde_json::json!({ "type": "integer" }),
            ))
        }
    }

    let overlay_entry = |path: &str, guards: Vec<ConditionalGuard>| {
        let mut provider_use = hpa_merge_layer_use(
            path,
            ConditionalGuard::AllOf(Vec::new().into()),
            guards.clone(),
        );
        provider_use.merge_layers = None;
        (
            ValuesPath::parse(path),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                conditional_overlays: vec![ConditionalPathOverlay::new(
                    guards,
                    ConditionalOverlayEvidence {
                        provider_schema_uses: vec![provider_use],
                        ..ConditionalOverlayEvidence::default()
                    },
                    false,
                    ConditionalOverlayFlavor::Ordinary,
                )],
                ..ContractPathSchemaEvidence::default()
            },
        )
    };

    let leaf = ValuesPath::parse("containerPorts.mysql");
    let flag = ValuesPath::parse("networkPolicy.allowExternalEgress");
    let disjunctive_guards = vec![ConditionalGuard::AnyOf(
        vec![
            ConditionalGuard::Truthy { path: flag },
            ConditionalGuard::Truthy { path: leaf.clone() },
        ]
        .into(),
    )];
    let self_guards = vec![ConditionalGuard::Truthy {
        path: ValuesPath::parse("containerPorts.metrics"),
    }];
    let signals = ContractSchemaSignals::new(
        BTreeMap::from([
            overlay_entry("containerPorts.mysql", disjunctive_guards.clone()),
            overlay_entry("containerPorts.metrics", self_guards),
        ]),
        Vec::new(),
    );
    let defaults = serde_yaml::from_str(indoc! {"
        networkPolicy:
          allowExternalEgress: true
        containerPorts:
          mysql: 3306
          metrics: 9104
    "})?;
    let no_runtime_defaults = serde_yaml::Value::Null;
    let provider_resolutions =
        crate::provider_resolution::ProviderSchemaResolutions::resolve(&signals, &IntegerProvider);
    let implications =
        crate::provider_requirement_synthesis::synthesized_required_source_implications(
            &signals,
            &defaults,
            &no_runtime_defaults,
            &defaults,
            None,
            &provider_resolutions,
        );
    let want = BTreeMap::from([
        (
            ValuesPath::parse("containerPorts"),
            vec![ContractRequirementImplication::new(
                disjunctive_guards.clone(),
                ContractRequirementTarget::Value,
                vec![FailValueRequirement::HasMemberEvenDefaulted(
                    "mysql".to_owned(),
                )],
            )],
        ),
        (
            leaf,
            vec![ContractRequirementImplication::new(
                disjunctive_guards,
                ContractRequirementTarget::Value,
                vec![FailValueRequirement::NotSchemaType("null".to_owned())],
            )],
        ),
    ]);
    sim_assert_eq!(have: implications, want: want);
    Ok(())
}

#[derive(Debug)]
struct IntegerProvider;

impl helm_schema_core::ResourceSchemaOracle for IntegerProvider {
    fn schema_fragment_for_use(
        &self,
        _use: &ProviderSchemaUse,
    ) -> Option<helm_schema_core::ProviderSchemaFragment> {
        Some(helm_schema_core::ProviderSchemaFragment::new(
            serde_json::json!({ "type": "integer" }),
        ))
    }
}

fn guarded_integer_overlay_entry(
    path: &str,
    guard: ConditionalGuard,
) -> (ValuesPath, ContractPathSchemaEvidence) {
    let guards = vec![guard];
    let mut provider_use = hpa_merge_layer_use(
        path,
        ConditionalGuard::AllOf(Vec::new().into()),
        guards.clone(),
    );
    provider_use.merge_layers = None;
    (
        ValuesPath::parse(path),
        ContractPathSchemaEvidence {
            is_referenced_value_path: true,
            conditional_overlays: vec![ConditionalPathOverlay::new(
                guards,
                ConditionalOverlayEvidence {
                    provider_schema_uses: vec![provider_use],
                    ..ConditionalOverlayEvidence::default()
                },
                false,
                ConditionalOverlayFlavor::Ordinary,
            )],
            ..ContractPathSchemaEvidence::default()
        },
    )
}

/// `IntLt` / `IntGt` coerce a missing key (nil) to 0, matching `int_region_holds` in the guard
/// encoder. When 0 satisfies the bound (`lt (int .Values.port) 5` or `gt (int .Values.neg) -5`),
/// an absent leaf still enters the branch and must keep its presence requirement; when 0 falls
/// outside (`lt (int .Values.zeroBound) 0`), the branch stays dormant on absence.
#[test]
fn int_region_guard_keeps_presence_requirement_when_absent_coerces_into_region() -> eyre::Result<()>
{
    let lt_five = ConditionalGuard::IntLt {
        path: ValuesPath::parse("service.port"),
        bound: 5,
    };
    let gt_neg_five = ConditionalGuard::IntGt {
        path: ValuesPath::parse("service.negPort"),
        bound: -5,
    };
    let lt_zero = ConditionalGuard::IntLt {
        path: ValuesPath::parse("service.zeroBound"),
        bound: 0,
    };
    let signals = ContractSchemaSignals::new(
        BTreeMap::from([
            (
                ValuesPath::parse("service"),
                ContractPathSchemaEvidence {
                    is_referenced_value_path: true,
                    facts: ContractValuePathFacts {
                        has_referenced_descendants: true,
                        ..ContractValuePathFacts::default()
                    },
                    ..ContractPathSchemaEvidence::default()
                },
            ),
            guarded_integer_overlay_entry("service.port", lt_five.clone()),
            guarded_integer_overlay_entry("service.negPort", gt_neg_five.clone()),
            guarded_integer_overlay_entry("service.zeroBound", lt_zero),
        ]),
        Vec::new(),
    );
    let defaults = serde_yaml::from_str(indoc! {"
        service:
          port: 80
          negPort: -10
          zeroBound: 1
    "})?;
    let no_runtime_defaults = serde_yaml::Value::Null;
    let provider_resolutions =
        crate::provider_resolution::ProviderSchemaResolutions::resolve(&signals, &IntegerProvider);
    let implications =
        crate::provider_requirement_synthesis::synthesized_required_source_implications(
            &signals,
            &defaults,
            &no_runtime_defaults,
            &defaults,
            None,
            &provider_resolutions,
        );
    let want = BTreeMap::from([(
        ValuesPath::parse("service"),
        vec![
            ContractRequirementImplication::new(
                vec![gt_neg_five],
                ContractRequirementTarget::Value,
                vec![FailValueRequirement::HasMemberEvenDefaulted(
                    "negPort".to_owned(),
                )],
            ),
            ContractRequirementImplication::new(
                vec![lt_five],
                ContractRequirementTarget::Value,
                vec![FailValueRequirement::HasMemberEvenDefaulted(
                    "port".to_owned(),
                )],
            ),
        ],
    )]);
    sim_assert_eq!(have: implications, want: want);
    assert_int_region_schema_verdicts(&signals, &IntegerProvider, defaults)?;
    Ok(())
}

/// End-to-end schema verification against the Helm 4.2.3 receipt
/// (`transfer/helm-receipts/layout/m1-int-lt-absent.txt`): deleting `port`
/// via `--set port=null` leaves `service.port` absent, which `int` coerces to 0 < 5,
/// entering the branch and rendering `containerPort: null` (rejected by Kubernetes).
fn assert_int_region_schema_verdicts(
    signals: &ContractSchemaSignals,
    provider: &dyn helm_schema_core::ResourceSchemaOracle,
    defaults: serde_yaml::Value,
) -> eyre::Result<()> {
    let docs = crate::PreparedValuesDocuments::new(defaults, serde_yaml::Value::Null);
    let schema = crate::generate_values_schema(
        crate::ValuesSchemaInput::new(signals, provider)
            .with_values_documents(&docs)
            .with_authoring_policy(crate::AuthoringPolicy {
                declared_types: crate::DeclaredTypes::Annotate,
                ..Default::default()
            }),
    );
    let validator = jsonschema::validator_for(&schema)?;
    let cases = [
        (
            "default",
            serde_json::json!({"service": {"port": 80, "negPort": -10, "zeroBound": 1}}),
            true,
        ),
        (
            "port-deleted-by-null",
            serde_json::json!({"service": {"negPort": -10, "zeroBound": 1}}),
            false,
        ),
        (
            "negPort-deleted-by-null",
            serde_json::json!({"service": {"port": 80, "zeroBound": 1}}),
            false,
        ),
        (
            "zeroBound-deleted-stays-dormant",
            serde_json::json!({"service": {"port": 80, "negPort": -10}}),
            true,
        ),
        (
            "port-3",
            serde_json::json!({"service": {"port": 3, "negPort": -10, "zeroBound": 1}}),
            true,
        ),
        (
            "port-10",
            serde_json::json!({"service": {"port": 10, "negPort": -10, "zeroBound": 1}}),
            true,
        ),
    ];
    let have: Vec<(String, bool)> = cases
        .iter()
        .map(|(name, doc, _)| ((*name).to_owned(), validator.is_valid(doc)))
        .collect();
    let want: Vec<(String, bool)> = cases
        .iter()
        .map(|(name, _, helm)| ((*name).to_owned(), *helm))
        .collect();
    sim_assert_eq!(have: have, want: want);
    Ok(())
}
