use helm_schema_core::{
    ConditionalGuard, ContractPathSchemaEvidence, ContractRequirementImplication,
    ContractRequirementTarget, ContractSchemaSignals, FailValueRequirement, ProviderSchemaFragment,
    ProviderSchemaUse, ResourceSchemaOracle, ValuesPath,
};
use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::super::{ConditionalBaseEffect, append_type_permission_fallback};
use crate::DeclaredTypes;
use crate::path_resolver::{PathSchemaResolver, declared_types_at};
use crate::provider_resolution::ProviderSchemaResolutions;

#[derive(Debug)]
struct NoProvider;

impl ResourceSchemaOracle for NoProvider {
    fn schema_fragment_for_use(&self, _use_: &ProviderSchemaUse) -> Option<ProviderSchemaFragment> {
        None
    }
}

#[test]
fn permission_fallback_uses_declaration_instead_of_a_runtime_type_hint() {
    let target = ValuesPath::parse("subject");
    let mut evidence = ContractPathSchemaEvidence {
        type_hints: ["boolean".to_owned()].into(),
        ..ContractPathSchemaEvidence::default()
    };
    let provider =
        ProviderSchemaResolutions::resolve(&ContractSchemaSignals::default(), &NoProvider);
    let (mut resolved, _) =
        PathSchemaResolver::resolve_single_path_evidence(&target, &evidence, &provider);
    resolved.schema = json!({"type": "boolean"});
    let permission = vec![vec![ConditionalGuard::TypeIs {
        path: target.clone(),
        schema_type: "boolean".to_owned(),
    }]];
    for (declaration, policy, serialized, want) in [
        (json!({}), DeclaredTypes::Assert, false, json!({})),
        (
            json!({"type": "number"}),
            DeclaredTypes::Assert,
            false,
            json!({"type": "number"}),
        ),
        (
            json!({"type": "number"}),
            DeclaredTypes::Annotate,
            false,
            json!({}),
        ),
        (
            json!({"type": "string"}),
            DeclaredTypes::Assert,
            true,
            json!({}),
        ),
    ] {
        evidence.facts.used_as_serialized = serialized;
        resolved.values_yaml_schema = declaration;
        let mut conditionals = Vec::new();
        append_type_permission_fallback(
            &mut conditionals,
            &resolved,
            permission.clone(),
            declared_types_at(
                &target,
                &evidence,
                Some(&resolved.values_yaml_schema),
                policy,
            ),
        );
        sim_assert_eq!(have: conditionals.len(), want: 1);
        for conditional in conditionals {
            sim_assert_eq!(have: conditional.schema.into_value(), want: want);
            assert!(matches!(
                conditional.carrier.base_effect,
                ConditionalBaseEffect::Own
            ));
        }
    }
}

#[test]
fn permission_fallback_leaves_executed_requirements_to_their_own_emission() {
    let target = ValuesPath::parse("subject");
    let evidence = ContractPathSchemaEvidence {
        has_unlowerable_serialized_use: true,
        requirement_implications: vec![ContractRequirementImplication::new(
            Vec::new(),
            ContractRequirementTarget::Value,
            vec![FailValueRequirement::SchemaTypeEvenNull(
                "string".to_owned(),
            )],
        )],
        ..ContractPathSchemaEvidence::default()
    };
    let provider =
        ProviderSchemaResolutions::resolve(&ContractSchemaSignals::default(), &NoProvider);
    let (mut resolved, _) =
        PathSchemaResolver::resolve_single_path_evidence(&target, &evidence, &provider);
    resolved.values_yaml_schema = json!({"type": "integer"});
    assert!(resolved.independent_base_contract.is_none());
    let permission = vec![vec![ConditionalGuard::TypeIs {
        path: target.clone(),
        schema_type: "boolean".to_owned(),
    }]];
    let mut conditionals = Vec::new();
    append_type_permission_fallback(
        &mut conditionals,
        &resolved,
        permission,
        declared_types_at(
            &target,
            &evidence,
            Some(&resolved.values_yaml_schema),
            DeclaredTypes::Assert,
        ),
    );
    assert!(conditionals.is_empty());
}
