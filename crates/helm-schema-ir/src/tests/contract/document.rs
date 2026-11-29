use color_eyre::eyre;
use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::ContractDocument;
use crate::{ContractUse, Guard, ResourceRef, ValueKind, YamlPath};

#[test]
fn contract_document_serializes_stable_guard_shape() -> eyre::Result<()> {
    let value_use = ContractUse::new(
        helm_schema_core::ValuesPath::parse("kid.enabled"),
        YamlPath(vec!["data".to_string(), "enabled".to_string()]),
        ValueKind::Scalar,
        vec![
            Guard::AnyOf {
                alternatives: vec![
                    vec![Guard::Truthy {
                        path: helm_schema_core::ValuesPath::parse("kid.enabled"),
                    }],
                    vec![Guard::Eq {
                        path: helm_schema_core::ValuesPath::parse("kid.mode"),
                        value: crate::GuardValue::string("prod"),
                    }],
                ],
            },
            Guard::Or {
                paths: vec![
                    helm_schema_core::ValuesPath::parse("global.kidEnabled"),
                    helm_schema_core::ValuesPath::parse("kid.enabled"),
                    helm_schema_core::ValuesPath::parse("tags.observability"),
                ],
            },
        ],
        Some(ResourceRef::concrete(
            "v1".to_string(),
            "ConfigMap".to_string(),
        )),
    );
    let earlier_use = ContractUse::new(
        helm_schema_core::ValuesPath::parse("alpha.enabled"),
        YamlPath(Vec::new()),
        ValueKind::Scalar,
        Vec::new(),
        None,
    );
    let document = ContractDocument::from_contract_uses(vec![value_use, earlier_use]);

    let actual = serde_json::to_value(document.clone())?;

    sim_assert_eq!(
        have: actual,
        want: json!({
            "version": 3,
            "uses": [{
                "source_expr": "alpha.enabled",
                "path": [],
                "kind": "Scalar",
                "condition": [[]],
                "resource": null
            }, {
                "source_expr": "kid.enabled",
                "path": ["data", "enabled"],
                "kind": "Scalar",
                "condition": [[{
                    "type": "or",
                    "paths": ["global.kidEnabled", "kid.enabled", "tags.observability"]
                }, {
                    "type": "any_of",
                    "alternatives": [[{
                        "type": "truthy",
                        "path": "kid.enabled"
                    }], [{
                        "type": "eq",
                        "path": "kid.mode",
                        "value": "prod"
                    }]]
                }]],
                "resource": {
                    "api_version": "v1",
                    "kind": "ConfigMap"
                }
            }]
        })
    );

    let decoded: ContractDocument = serde_json::from_value(actual)?;
    sim_assert_eq!(have: decoded, want: document);
    Ok(())
}

#[test]
fn contract_document_round_trips_shared_predicates() -> eyre::Result<()> {
    use helm_schema_core::{GuardDnf, Predicate, ValuesPath};

    let mut predicate = Predicate::truthy_path("seed");
    for index in 0..15 {
        predicate = Predicate::Or(vec![
            Predicate::And(vec![
                predicate.clone(),
                Predicate::truthy_path(format!("left{index}")),
            ]),
            Predicate::And(vec![
                predicate,
                Predicate::truthy_path(format!("right{index}")),
            ]),
        ]);
    }
    let mut claim = ContractUse::new(
        ValuesPath::parse("input"),
        YamlPath(Vec::new()),
        ValueKind::WidenedDependency,
        Vec::new(),
        None,
    );
    claim.condition = GuardDnf::from_conjunction([predicate]);
    let document = ContractDocument::from_contract_uses(vec![claim]);
    let serialized = serde_json::to_vec_pretty(&document)?;

    sim_assert_eq!(have: document.version, want: ContractDocument::VERSION);
    assert!(serialized.len() < 16_384);

    let decoded: ContractDocument = serde_json::from_slice(&serialized)?;
    sim_assert_eq!(have: decoded, want: document);
    Ok(())
}

#[test]
fn contract_document_rejects_forward_predicate_references() {
    let malformed = json!({
        "version": 4,
        "predicates": [{"not": 0}],
        "conditions": [],
        "uses": []
    });
    assert!(serde_json::from_value::<ContractDocument>(malformed).is_err());
}
