//! Provider-presence projections over structurally transformed sources.

use std::collections::{BTreeMap, BTreeSet};

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{
    ConditionalGuard, ConditionalOverlayEvidence, ConditionalOverlayFlavor, ConditionalPathOverlay,
    ContractPathSchemaEvidence, ContractRequirementImplication, ContractRequirementTarget,
    ContractSchemaSignals, ContractValuePathFacts, FailValueRequirement, MergeLayer,
    MergeLayerTransform, MergeLayersUse, ProviderSchemaUse, ResourceRef, ValueKind, ValuesPath,
    YamlPath,
};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use super::provider;

fn hpa_merge_layer_use(
    value_path: &str,
    layers: Vec<String>,
    outer_guards: Vec<ConditionalGuard>,
) -> eyre::Result<ProviderSchemaUse> {
    let merge_layers = layers
        .into_iter()
        .map(|path| MergeLayer {
            path: ValuesPath::parse(&path),
            transform: MergeLayerTransform::Identity,
        })
        .collect();
    Ok(ProviderSchemaUse {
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
        source_null_tolerant: false,
        template_supplied_member_keys: BTreeSet::new(),
        split_segment: None,
        merge_layers: Some(helm_schema_core::MergeProjection::Ordered(
            MergeLayersUse::new(merge_layers, 0, false).ok_or_eyre("valid merge-layer position")?,
        )),
        range_key: false,
        nil_omitting: false,
        omitted_members: BTreeMap::new(),
        outer_guards,
    })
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
                    vec![
                        direct_path.to_string(),
                        "fallback.maxReplicaCount".to_string(),
                    ],
                    Vec::new(),
                )?],
                ..ContractPathSchemaEvidence::default()
            },
        ),
        (
            ValuesPath::parse(member_path),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                provider_schema_uses: vec![hpa_merge_layer_use(
                    member_path,
                    vec![
                        member_path.to_string(),
                        "fallback.maxReplicaCount".to_string(),
                    ],
                    vec![ConditionalGuard::Truthy {
                        path: helm_schema_core::ValuesPath::parse("sets.*.enabled"),
                    }],
                )?],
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
    let mut use_ = hpa_merge_layer_use(value_path, vec![value_path.to_string()], Vec::new())?;
    use_.merge_layers = None;
    use_.source_null_tolerant = true;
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
    let mut use_ = hpa_merge_layer_use(value_path, vec![value_path.to_string()], Vec::new())?;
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
    let mut provider_use =
        hpa_merge_layer_use(value_path, vec![value_path.to_owned()], guards.clone())?;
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
