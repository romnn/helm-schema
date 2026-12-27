//! Executed demand domains are checked against Helm-derived alternatives.

use std::collections::BTreeMap;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{
    ConditionalGuard, ContractPathSchemaEvidence, ContractRequirementImplication,
    ContractRequirementTarget, ContractSchemaSignals, FailValueRequirement, ProviderSchemaFragment,
    ProviderSchemaUse, ResourceSchemaOracle, ValuesPath,
};
use helm_schema_gen::{AuthoringPolicy, DeclaredTypes, ValuesSchemaInput, generate_values_schema};
use helm_schema_ir::SymbolicIrContext;
use indoc::indoc;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

#[derive(Debug)]
struct ReplicaDestination;

impl ResourceSchemaOracle for ReplicaDestination {
    fn schema_fragment_for_use(&self, use_: &ProviderSchemaUse) -> Option<ProviderSchemaFragment> {
        (use_.resource.kind == "Deployment" && use_.path.0 == ["spec", "replicas"])
            .then(|| ProviderSchemaFragment::new(json!({"type": "integer"})))
    }
}

fn schema(source: &str) -> Value {
    let context = SymbolicIrContext::new(&DefineIndex::new());
    let signals = context
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals();
    generate_values_schema(ValuesSchemaInput::new(&signals, &ReplicaDestination))
}

fn required_host_schema() -> Value {
    let path = ValuesPath::parse("config");
    let evidence = BTreeMap::from([
        (
            path.clone(),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                requirement_implications: vec![ContractRequirementImplication::new(
                    Vec::new(),
                    ContractRequirementTarget::Value,
                    vec![FailValueRequirement::MemberHost {
                        handled_kinds: Vec::new(),
                        complete_domain: true,
                    }],
                )],
                ..ContractPathSchemaEvidence::default()
            },
        ),
        (
            ValuesPath::parse("config.value"),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                ..ContractPathSchemaEvidence::default()
            },
        ),
    ]);
    let signals =
        ContractSchemaSignals::new(evidence, vec![vec![ConditionalGuard::Absent { path }]]);
    generate_values_schema(ValuesSchemaInput::new(&signals, &ReplicaDestination))
}

#[test]
fn complementary_environment_arms_fold_before_projection() -> eyre::Result<()> {
    // Either Helm mode consumes the same raw host. Neither environment arm alone is values-decidable.
    let source = indoc! {"
        {{ if .Release.IsUpgrade }}
        {{ $_ := .Values.config.value }}
        {{ else }}
        {{ $_ := .Values.config.value }}
        {{ end }}
    "};
    let observed = schema(source);
    sim_assert_eq!(have: &observed, want: &required_host_schema());
    let validator = jsonschema::validator_for(&observed)?;
    for document in [
        json!({}),
        json!({"config": null}),
        json!({"config": true}),
        json!({"config": 7}),
    ] {
        assert!(
            !validator.is_valid(&document),
            "host must be a present object: {document}"
        );
    }
    assert!(validator.is_valid(&json!({"config": {"value": 7}})));
    sim_assert_eq!(have: serde_json::to_vec(&observed)?, want: serde_json::to_vec(&schema(source))?);
    let defines = DefineIndex::new();
    let context = SymbolicIrContext::new(&defines);
    for _ in 0..3 {
        let signals = context
            .generate_contract_ir(source)
            .finalize()
            .into_schema_signals();
        let warm = generate_values_schema(ValuesSchemaInput::new(&signals, &ReplicaDestination));
        sim_assert_eq!(have: serde_json::to_vec(&warm)?, want: serde_json::to_vec(&observed)?);
    }
    Ok(())
}

#[test]
fn structured_one_variable_range_retains_nonpositive_integer_counts() -> eyre::Result<()> {
    // Helm 4.2.3 renders surveyor's accounts=0/-1; a positive count reaches `.tls` and aborts.
    let signals = ContractSchemaSignals::new(
        BTreeMap::from([(
            ValuesPath::parse("accounts"),
            ContractPathSchemaEvidence {
                is_referenced_value_path: true,
                requirement_implications: vec![ContractRequirementImplication::new(
                    Vec::new(),
                    ContractRequirementTarget::Members {
                        allow_integer: true,
                    },
                    vec![FailValueRequirement::SchemaTypeEvenNull(
                        "object".to_owned(),
                    )],
                )],
                ..ContractPathSchemaEvidence::default()
            },
        )]),
        Vec::new(),
    );
    let observed = generate_values_schema(ValuesSchemaInput::new(&signals, &ReplicaDestination));
    let mut expected = schema("{{ $_ := .Values.accounts }}");
    expected["allOf"] = json!([{"additionalProperties": {}, "properties": {"accounts": {
        "anyOf": [
            {"type": "array", "items": {"type": "object"}},
            {"type": "object", "additionalProperties": {"type": "object"}},
            {"type": "integer", "maximum": 0},
            {"type": "null"}
        ]
    }}}]);
    sim_assert_eq!(have: &observed, want: &expected);
    let validator = jsonschema::validator_for(&observed)?;
    for value in [json!(0), json!(-1), json!([]), json!({}), Value::Null] {
        assert!(
            validator.is_valid(&json!({"accounts": value})),
            "empty iteration: {value}"
        );
    }
    for value in [json!(2), json!([7]), json!({"a": 7})] {
        assert!(
            !validator.is_valid(&json!({"accounts": value})),
            "member access aborts: {value}"
        );
    }
    Ok(())
}

#[test]
fn yaml_serialization_keeps_decoded_numeric_placement() -> eyre::Result<()> {
    // Helm decodes the emitted YAML, so serialized integer 3 is still a valid replica count.
    let observed = schema(indoc! {"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
        spec:
          replicas: {{ toYaml .Values.replicas }}
    "});
    // The existing bounded preimage retains a marker escape and abstains on empty containers.
    // These admissions remain until their placement producers have a parity-proven replacement.
    let expected = serialized_integer_preimage()?;
    let validator = jsonschema::validator_for(&observed)?;
    assert!(validator.is_valid(&json!({"replicas": 3})));
    for invalid in [
        json!(3.5),
        json!("3"),
        json!(false),
        json!({"x": 1}),
        json!([1]),
    ] {
        assert!(
            !validator.is_valid(&json!({"replicas": invalid})),
            "decoded YAML cannot fill an integer destination: {invalid}"
        );
    }
    sim_assert_eq!(have: &observed, want: &expected);
    Ok(())
}

fn serialized_integer_preimage() -> eyre::Result<Value> {
    let required = |leaf| json!({"type": "object", "properties": {"replicas": leaf}, "required": ["replicas"]});
    let truthy = json!({"anyOf": [
        {"const": true}, {"type": "number", "not": {"const": 0}},
        {"type": "string", "minLength": 1}, {"type": "array", "minItems": 1}, {"type": "object", "minProperties": 1}
    ]});
    let contained = json!({"anyOf": [
        {"type": ["null", "boolean", "number"]},
        {"type": "string", "not": {"pattern": "<no value>|[\u{7f}-\u{9f}\u{2028}\u{2029}\u{fffe}\u{ffff}]|^\\n|^ [^\\n]*\\n"}},
        {"type": "array", "items": {"$ref": "#/definitions/helm-yaml-contained"}},
        {
            "type": "object",
            "propertyNames": {
                "maxLength": 170,
                "not": {"pattern": "^<<$|<no value>|[\u{7f}-\u{9f}\u{2028}\u{2029}\u{fffe}\u{ffff}]|^\\n|^ [^\\n]*\\n"}
            },
            "additionalProperties": {"$ref": "#/definitions/helm-yaml-contained"}
        }
    ]});
    let mut expected = schema("{{ $_ := .Values.replicas }}");
    let expected_object = expected
        .as_object_mut()
        .ok_or_eyre("expected schema object")?;
    expected_object.insert("definitions".to_owned(), json!({
        "t": truthy, "helm-yaml-contained": contained,
        "helm-condition-0": {"anyOf": [{"type": "array"}, {"type": "object"}]},
        "helm-condition-1": {"not": {"$ref": "#/definitions/helm-condition-0"}},
        "helm-condition-2": {"anyOf": [
            {"anyOf": [{"not": required(json!({}))}, required(json!({"enum": [null]}))]},
            required(json!({"$ref": "#/definitions/helm-yaml-contained"}))
        ]},
        "helm-condition-3": {"allOf": [required(json!({"$ref": "#/definitions/t"})), required(json!({"type": "array"}))]},
        "helm-condition-4": {"allOf": [required(json!({"type": "object"})), required(json!({"type": "object", "minProperties": 1}))]},
        "helm-condition-5": {"anyOf": [{"$ref": "#/definitions/helm-condition-3"}, {"$ref": "#/definitions/helm-condition-4"}]}
    }));
    expected_object.insert("allOf".to_owned(), json!([{"if": {"allOf": [{"$ref": "#/definitions/helm-condition-2"}, {"$ref": "#/definitions/helm-condition-5"}]}, "then": false}]));
    let properties = expected_object
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .ok_or_eyre("expected properties object")?;
    properties.insert(
        "replicas".to_owned(),
        json!({"allOf": [{"if": {"$ref": "#/definitions/helm-condition-1"}, "then": {"anyOf": [
            {"not": {"$ref": "#/definitions/helm-yaml-contained"}}, {"type": "integer"}
        ]}}]}),
    );
    Ok(expected)
}

#[test]
fn a_total_transform_does_not_acquire_the_raw_string_requirement() -> eyre::Result<()> {
    let observed = schema(indoc! {"
        {{ if .Release.IsUpgrade }}
          {{ upper .Values.x }}
        {{ else }}
          {{ upper (toString .Values.x) }}
        {{ end }}
    "});
    let validator = jsonschema::validator_for(&observed)?;
    assert!(
        validator.is_valid(&json!({"x": 7})),
        "install formats the integer before upper consumes it"
    );
    sim_assert_eq!(have: serde_json::to_vec(&observed)?, want: serde_json::to_vec(&schema(indoc! {"
        {{ if .Release.IsUpgrade }}
          {{ upper .Values.x }}
        {{ else }}
          {{ upper (toString .Values.x) }}
        {{ end }}
    "}))?);
    Ok(())
}

#[test]
fn an_unlowerable_serialized_read_keeps_an_independent_wildcard_sink() -> eyre::Result<()> {
    use helm_schema_core::{ContractUse, Guard, ResourceRef, ValueKind, YamlPath};
    use helm_schema_ir::ContractIr;

    let signals = ContractIr::from_contract_uses(vec![
        ContractUse::new(
            ValuesPath::parse("config"),
            YamlPath(Vec::new()),
            ValueKind::Serialized,
            vec![Guard::Range {
                path: ValuesPath::parse("listeners"),
            }],
            None,
        ),
        ContractUse::new(
            ValuesPath::parse("config.*"),
            YamlPath(vec!["spec".to_owned(), "replicas".to_owned()]),
            ValueKind::Scalar,
            Vec::new(),
            Some(ResourceRef::concrete(
                "apps/v1".to_owned(),
                "Deployment".to_owned(),
            )),
        ),
    ])
    .finalize()
    .into_schema_signals();
    let observed = generate_values_schema(ValuesSchemaInput::new(&signals, &ReplicaDestination));
    let validator = jsonschema::validator_for(&observed)?;
    assert!(validator.is_valid(&json!({"config": {"one": 1}})));
    assert!(!validator.is_valid(&json!({"config": {"one": "not an integer"}})));
    Ok(())
}

#[test]
fn opaque_policy_uses_only_its_own_executed_guard() -> eyre::Result<()> {
    let context = SymbolicIrContext::new(&DefineIndex::new());
    let signals = context
        .generate_contract_ir(indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          config: |
            {{ if .Values.enabled }}value={{ .Values.value }}{{ end }}
    "})
        .finalize()
        .into_schema_signals();
    let values = helm_schema_gen::PreparedValuesDocuments::new(
        serde_yaml::from_str(indoc! {"
            enabled: true
            value: text
        "})?,
        serde_yaml::Value::Null,
    );
    let assert_types = AuthoringPolicy {
        declared_types: DeclaredTypes::Assert,
        ..AuthoringPolicy::default()
    };
    let observed = generate_values_schema(
        ValuesSchemaInput::new(&signals, &ReplicaDestination)
            .with_values_documents(&values)
            .with_authoring_policy(assert_types),
    );
    let validator = jsonschema::validator_for(&observed)?;
    assert!(validator.is_valid(&json!({"enabled": false, "value": 7})));
    assert!(!validator.is_valid(&json!({"enabled": true, "value": 7})));
    assert!(validator.is_valid(&json!({"enabled": true, "value": "text"})));
    sim_assert_eq!(have: observed, want: json!({
        "$schema": "http://json-schema.org/draft-07/schema#", "type": "object", "additionalProperties": false,
        "definitions": {
            "t": {"anyOf": [{"const": true}, {"type": "number", "not": {"const": 0}}, {"type": "string", "minLength": 1}, {"type": "array", "minItems": 1}, {"type": "object", "minProperties": 1}]},
            "helm-condition-0": {"if": {"type": "object", "properties": {"enabled": {"$ref": "#/definitions/t"}}, "required": ["enabled"]}, "then": true, "else": false}
        },
        "allOf": [{"if": {"$ref": "#/definitions/helm-condition-0"}, "then": {"additionalProperties": {}, "properties": {"value": {"type": "string"}}}}],
        "properties": {"enabled": {}, "value": {}, "global": {}}
    }));
    Ok(())
}

#[test]
fn opaque_policy_preserves_unreplaced_object_and_list_item_lanes() -> eyre::Result<()> {
    for default in [json!({"name": "text"}), json!(["text"])] {
        let path = ValuesPath::parse("config");
        let mut entry = ContractPathSchemaEvidence {
            is_referenced_value_path: true,
            ..ContractPathSchemaEvidence::default()
        };
        entry.facts.has_non_control_use = true;
        let mut expected_entry = entry.clone();
        if default.is_array() {
            expected_entry
                .requirement_implications
                .push(ContractRequirementImplication::new(
                    Vec::new(),
                    ContractRequirementTarget::Value,
                    vec![FailValueRequirement::SchemaTypeEvenNull("array".to_owned())],
                ));
        }
        let expected_signals = ContractSchemaSignals::new(
            BTreeMap::from([(path.clone(), expected_entry)]),
            Vec::new(),
        );
        let mut opaque = entry;
        opaque.opaque_consumption_guards = Some(vec![Vec::new().into()]);
        let observed_signals =
            ContractSchemaSignals::new(BTreeMap::from([(path, opaque)]), Vec::new());
        let values = helm_schema_gen::PreparedValuesDocuments::new(
            serde_yaml::to_value(json!({"config": default}))?,
            serde_yaml::Value::Null,
        );
        let assert_types = AuthoringPolicy {
            declared_types: DeclaredTypes::Assert,
            ..AuthoringPolicy::default()
        };
        let observed = generate_values_schema(
            ValuesSchemaInput::new(&observed_signals, &ReplicaDestination)
                .with_values_documents(&values)
                .with_authoring_policy(assert_types),
        );
        let expected = generate_values_schema(
            ValuesSchemaInput::new(&expected_signals, &ReplicaDestination)
                .with_values_documents(&values)
                .with_authoring_policy(assert_types),
        );
        sim_assert_eq!(have: &observed, want: &expected);
        let validator = jsonschema::validator_for(&observed)?;
        assert!(!validator.is_valid(&json!({"config": 7})));
        if default.is_array() {
            assert!(!validator.is_valid(&json!({"config": [7]})));
            assert!(validator.is_valid(&json!({"config": ["text"]})));
        }
    }
    Ok(())
}

#[test]
fn an_unexported_opaque_guard_keeps_the_declared_scalar_lane() -> eyre::Result<()> {
    let path = ValuesPath::parse("config");
    let mut entry = ContractPathSchemaEvidence {
        is_referenced_value_path: true,
        ..ContractPathSchemaEvidence::default()
    };
    entry.facts.has_non_control_use = true;
    let expected_signals =
        ContractSchemaSignals::new(BTreeMap::from([(path.clone(), entry.clone())]), Vec::new());
    let mut opaque = entry;
    opaque.opaque_consumption_guards = Some(Vec::new());
    let observed_signals = ContractSchemaSignals::new(BTreeMap::from([(path, opaque)]), Vec::new());
    let values = helm_schema_gen::PreparedValuesDocuments::new(
        serde_yaml::to_value(json!({"config": "text"}))?,
        serde_yaml::Value::Null,
    );
    let assert_types = AuthoringPolicy {
        declared_types: DeclaredTypes::Assert,
        ..AuthoringPolicy::default()
    };
    let observed = generate_values_schema(
        ValuesSchemaInput::new(&observed_signals, &ReplicaDestination)
            .with_values_documents(&values)
            .with_authoring_policy(assert_types),
    );
    let expected = generate_values_schema(
        ValuesSchemaInput::new(&expected_signals, &ReplicaDestination)
            .with_values_documents(&values)
            .with_authoring_policy(assert_types),
    );
    sim_assert_eq!(have: &observed, want: &expected);
    assert!(!jsonschema::validator_for(&observed)?.is_valid(&json!({"config": 7})));
    Ok(())
}

#[test]
fn complementary_opaque_map_arguments_emit_their_raw_object_requirement() -> eyre::Result<()> {
    let observed = schema(indoc! {"
        {{ if .Release.IsUpgrade }}
          {{ $_ := hasKey .Values.config \"enabled\" }}
        {{ else }}
          {{ $_ := hasKey .Values.config \"enabled\" }}
        {{ end }}
    "});
    let path = ValuesPath::parse("config");
    let signals = ContractSchemaSignals::new(
        BTreeMap::from([
            (
                path.clone(),
                ContractPathSchemaEvidence {
                    is_referenced_value_path: true,
                    requirement_implications: vec![ContractRequirementImplication::new(
                        Vec::new(),
                        ContractRequirementTarget::Value,
                        vec![FailValueRequirement::MemberHost {
                            handled_kinds: Vec::new(),
                            complete_domain: true,
                        }],
                    )],
                    ..ContractPathSchemaEvidence::default()
                },
            ),
            (
                ValuesPath::parse("config.enabled"),
                ContractPathSchemaEvidence {
                    is_referenced_value_path: true,
                    ..ContractPathSchemaEvidence::default()
                },
            ),
        ]),
        vec![vec![ConditionalGuard::Absent { path }]],
    );
    let expected = generate_values_schema(ValuesSchemaInput::new(&signals, &ReplicaDestination));
    sim_assert_eq!(have: &observed, want: &expected);
    let validator = jsonschema::validator_for(&observed)?;
    assert!(validator.is_valid(&json!({"config": {}})));
    for document in [json!({}), json!({"config": null}), json!({"config": 7})] {
        assert!(!validator.is_valid(&document));
    }
    Ok(())
}

#[test]
fn sol1_to_yaml_merge_key_in_string_map_is_accepted() -> eyre::Result<()> {
    // Helm 4.2.3 receipt `sol1-metabase-merge-key.json`:
    // `toYaml` emits unquoted `<<:` and go-yaml expands the YAML 1.1 merge key into the parent
    // mapping (`{"<<": {"a": "b"}}` decodes to `{"a": "b"}`, a valid string map).
    let observed = schema(indoc! {"
        apiVersion: v1
        kind: Service
        metadata:
          name: demo
          labels:
        {{- with .Values.labels }}
        {{ toYaml . | indent 4 }}
        {{- end }}
    "});
    let validator = jsonschema::validator_for(&observed)?;
    for valid in [
        json!({"labels": {}}),
        json!({"labels": {"a": "b"}}),
        json!({"labels": {"<<": {"a": "b"}}}),
        json!({"labels": {"<<": [{"a": "b"}, {"c": "d"}]}}),
        json!({"labels": {"a": "<<"}}),
        json!({"labels": {"<< ": "b"}}),
    ] {
        assert!(
            validator.is_valid(&valid),
            "Helm 4.2.3 renders valid string map labels for {valid}"
        );
    }
    for invalid in [
        json!({"labels": {"a": 123}}),
        json!({"labels": {"<< ": 123}}),
    ] {
        assert!(
            !validator.is_valid(&invalid),
            "non-merge non-string label value must still be rejected: {invalid}"
        );
    }
    Ok(())
}
