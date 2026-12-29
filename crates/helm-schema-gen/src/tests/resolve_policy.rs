use super::*;
use crate::condition_encoding::HELM_TRUTHY_DEFINITION_NAME;
use crate::resolve_policy::{
    ConditionalSchemaAcceptanceMemo, PLAIN_SCALAR_BOOL_TOKEN_PATTERN,
    PLAIN_SCALAR_NULL_TOKEN_PATTERN, schema_covers_strict_plain_scalar_string,
};
use color_eyre::eyre::{self, OptionExt as _};
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

#[test]
fn guard_types_do_not_constrain_an_untyped_conditional_branch() {
    use crate::resolve_policy::{ConditionalTargetContext, conditional_target_schema};
    use helm_schema_core::{
        ConditionalGuard, ConditionalOverlayEvidence, ConditionalOverlayFlavor,
        ConditionalPathOverlay, GuardValue, ValuesPath,
    };

    let path = ValuesPath::parse("component");
    let overlay = ConditionalPathOverlay::new(
        vec![ConditionalGuard::AnyOf(
            vec![
                ConditionalGuard::TypeIs {
                    path: path.clone(),
                    schema_type: "number".to_owned(),
                },
                ConditionalGuard::Eq {
                    path: path.clone(),
                    value: GuardValue::string("controller".to_owned()),
                },
            ]
            .into(),
        )],
        ConditionalOverlayEvidence::default(),
        false,
        ConditionalOverlayFlavor::Ordinary,
    );
    let mut context = ConditionalTargetContext {
        values_yaml_doc: &serde_yaml::Value::Null,
        acceptance_memo: &mut ConditionalSchemaAcceptanceMemo::default(),
        declared_types: crate::DeclaredTypes::Assert,
        provider_resolutions: &crate::provider_resolution::ProviderSchemaResolutions::resolve(
            &ContractSchemaSignals::default(),
            &NoopProvider,
        ),
    };
    let empty = serde_json::json!({});
    let schema = conditional_target_schema(
        &path,
        &overlay,
        &mut context,
        empty.clone(),
        &empty,
        empty.clone(),
        None,
    );
    sim_assert_eq!(have: schema, want: empty);
}

#[test]
fn printing_yaml_into_a_free_field_requires_nothing() {
    for schema in [serde_json::json!({}), Value::Bool(true)] {
        let projected =
            crate::resolve_policy::scalar_preimage::serialized_yaml_provider_preimage(schema);
        sim_assert_eq!(have: projected, want: Value::Bool(true));
    }
}

#[test]
fn conditional_schema_acceptance_memo_uses_complete_document_keys() {
    let mut memo = ConditionalSchemaAcceptanceMemo::default();
    let string_schema = serde_json::json!({ "type": "string" });

    // Every instance checked against one document shares its single compilation.
    sim_assert_eq!(have: memo.accepts(&string_schema, &serde_json::json!("ok")), want: true);
    sim_assert_eq!(have: memo.validators.len(), want: 1);
    sim_assert_eq!(have: memo.accepts(&string_schema, &serde_json::json!("ok")), want: true);
    sim_assert_eq!(have: memo.accepts(&string_schema, &serde_json::json!(1)), want: false);
    sim_assert_eq!(have: memo.validators.len(), want: 1);

    // A Helm-truthy reference stores the complete injected definition document as its key.
    let truthy_schema = serde_json::json!({
        "$ref": format!("#/definitions/{HELM_TRUTHY_DEFINITION_NAME}")
    });
    sim_assert_eq!(have: memo.accepts(&truthy_schema, &serde_json::json!(true)), want: true);
    sim_assert_eq!(have: memo.validators.len(), want: 2);
    let wrapped_key_exists = memo.validators.keys().any(|document| {
        document
            .get("definitions")
            .and_then(Value::as_object)
            .is_some_and(|definitions| definitions.contains_key(HELM_TRUTHY_DEFINITION_NAME))
    });
    sim_assert_eq!(have: wrapped_key_exists, want: true);
}

#[test]
fn conditional_schema_acceptance_memo_reuses_one_entry_per_document() {
    let mut memo = ConditionalSchemaAcceptanceMemo::default();
    let schema = serde_json::json!({ "type": "integer", "minimum": 2 });
    let instances = [
        serde_json::json!(1),
        serde_json::json!(2),
        serde_json::json!(3),
        serde_json::json!("3"),
        serde_json::json!(null),
    ];

    let have: Vec<bool> = instances
        .iter()
        .map(|instance| memo.accepts(&schema, instance))
        .collect();

    sim_assert_eq!(have: have, want: vec![false, true, true, false, false]);
    // Every instance reuses the one entry retained for the document.
    sim_assert_eq!(have: memo.validators.len(), want: 1);
}

#[test]
fn conditional_schema_acceptance_memo_bypasses_external_resources() -> eyre::Result<()> {
    let directory = ScratchDir::new("resolve_policy")?;
    let referenced = directory.path().join("member.json");
    std::fs::write(&referenced, r#"{ "type": "string" }"#)?;
    let reference = url::Url::from_file_path(&referenced)
        .map_err(|()| eyre::eyre!("cannot form a file URL for {}", referenced.display()))?;
    let external = serde_json::json!({ "$ref": reference.as_str() });
    let mut memo = ConditionalSchemaAcceptanceMemo::default();

    sim_assert_eq!(have: memo.accepts(&external, &serde_json::json!("ok")), want: true);
    // The referenced file changes mid-generation: the equal document must be
    // compiled again against the new contents rather than served from the memo.
    std::fs::write(&referenced, r#"{ "type": "integer" }"#)?;
    sim_assert_eq!(have: memo.accepts(&external, &serde_json::json!("ok")), want: false);
    sim_assert_eq!(have: memo.accepts(&external, &serde_json::json!(1)), want: true);

    // A named `$schema` resource is external too.
    let named_dialect = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "string"
    });
    sim_assert_eq!(have: memo.accepts(&named_dialect, &serde_json::json!("ok")), want: true);
    sim_assert_eq!(have: memo.accepts(&named_dialect, &serde_json::json!(1)), want: false);
    sim_assert_eq!(have: memo.validators.len(), want: 0);
    Ok(())
}

#[test]
fn conditional_schema_acceptance_memo_matches_fresh_compilation() {
    let truthy_reference = serde_json::json!({
        "$ref": format!("#/definitions/{HELM_TRUTHY_DEFINITION_NAME}")
    });
    let truthy_document = serde_json::json!({
        "definitions": {
            HELM_TRUTHY_DEFINITION_NAME: crate::condition_encoding::helm_truthy_definition_schema()
        },
        "allOf": [truthy_reference]
    });
    let invalid_schema = serde_json::json!({ "type": 12 });
    sim_assert_eq!(have: jsonschema::validator_for(&invalid_schema).is_err(), want: true);
    // Each case pairs the schema handed to the memo with the document a fresh
    // compilation must validate against.
    let cases = [
        (
            serde_json::json!({ "type": "string" }),
            serde_json::json!({ "type": "string" }),
        ),
        (
            serde_json::json!({ "type": "object", "additionalProperties": false }),
            serde_json::json!({ "type": "object", "additionalProperties": false }),
        ),
        (truthy_reference, truthy_document),
        (invalid_schema.clone(), invalid_schema),
    ];
    let instances = [
        serde_json::json!("ok"),
        serde_json::json!(""),
        serde_json::json!(0),
        serde_json::json!(true),
        serde_json::json!(null),
        serde_json::json!({}),
        serde_json::json!({ "key": 1 }),
    ];

    let mut memo = ConditionalSchemaAcceptanceMemo::default();
    // The second pass is served entirely from memo hits.
    for _pass in 0..2 {
        for (schema, document) in &cases {
            for instance in &instances {
                let fresh = jsonschema::validator_for(document)
                    .map(|validator| validator.is_valid(instance))
                    .unwrap_or(false);
                sim_assert_eq!(have: memo.accepts(schema, instance), want: fresh);
            }
        }
    }
    sim_assert_eq!(have: memo.validators.len(), want: cases.len());
}

#[test]
fn bounded_numeric_preimage_preserves_native_bounds_and_unknown_strings() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    for bound in [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
    ] {
        let original = serde_json::json!({"type": "integer", bound: 1});
        let actual = ResolvePolicy::provider_schema_for_value_use(&original, &policy)
            .ok_or_eyre("bounded numeric preimage")?;
        sim_assert_eq!(have: actual, want: serde_json::json!({
            "anyOf": [original, {"type": "string"}]
        }));
        let native = jsonschema::validator_for(&original)?;
        let projected = jsonschema::validator_for(&actual)?;
        for number in [0, 1, 4] {
            sim_assert_eq!(have: projected.is_valid(&serde_json::json!(number)), want: native.is_valid(&serde_json::json!(number)));
        }
        for spelling in ["4", "+4", "04", "0x4", "4.0", "0"] {
            assert!(projected.is_valid(&serde_json::json!(spelling)));
        }
    }
    Ok(())
}

#[test]
fn bounded_numeric_preimage_preserves_native_one_of_exclusivity() -> eyre::Result<()> {
    for (original, stringified, projected) in [
        (
            serde_json::json!({"oneOf": [
                {"type": "integer", "minimum": 1}, {"type": "boolean"}
            ]}),
            false,
            serde_json::json!({"oneOf": [
                {"type": "integer", "minimum": 1},
                {"anyOf": [
                    {"type": "string", "pattern": PLAIN_SCALAR_BOOL_TOKEN_PATTERN},
                    {"type": "boolean"}
                ]}
            ]}),
        ),
        (
            serde_json::json!({"oneOf": [
                {"type": "integer", "minimum": 1}, {"type": "integer", "maximum": 5}
            ]}),
            false,
            serde_json::json!({"oneOf": [
                {"type": "integer", "minimum": 1}, {"type": "integer", "maximum": 5}
            ]}),
        ),
        // The stringified entry reaches the preimage without the separate
        // scalar restriction that discards validation siblings of anyOf.
        (
            serde_json::json!({"type": "integer", "minimum": 1, "anyOf": [{"const": 4}, {"const": 7}]}),
            true,
            serde_json::json!({"type": "integer", "minimum": 1, "anyOf": [{"const": 4}, {"const": 7}]}),
        ),
        (
            serde_json::json!({"type": ["integer", "null"], "minimum": 1}),
            false,
            serde_json::json!({"anyOf": [
                {"type": "integer", "minimum": 1}, {"type": "null", "minimum": 1},
                {"type": "string", "pattern": r"^[ \t]*&[A-Za-z0-9_-]+([ \t]+(#.*)?)?$"},
                {"type": "string", "pattern": PLAIN_SCALAR_NULL_TOKEN_PATTERN}
            ]}),
        ),
    ] {
        let policy = ProviderValueUsePolicy::new(
            ValueKind::Scalar,
            stringified,
            false,
            BTreeSet::new(),
            None,
            BTreeMap::new(),
        );
        let actual = ResolvePolicy::provider_schema_for_value_use(&original, &policy)
            .ok_or_eyre("bounded numeric composite preimage")?;
        sim_assert_eq!(have: actual, want: serde_json::json!({
            "anyOf": [projected, {"type": "string"}]
        }));
        let validator = jsonschema::validator_for(&actual)?;
        assert!(validator.is_valid(&serde_json::json!("true")));
        assert!(validator.is_valid(&serde_json::json!("4")));
        let native = jsonschema::validator_for(&original)?;
        for value in [
            serde_json::json!(0),
            serde_json::json!(4),
            serde_json::json!(7),
            serde_json::json!(true),
        ] {
            sim_assert_eq!(have: validator.is_valid(&value), want: native.is_valid(&value));
        }
    }
    Ok(())
}

#[test]
fn common_plain_string_proof_respects_one_of_exclusivity() {
    assert!(schema_covers_strict_plain_scalar_string(
        &serde_json::json!({
            "anyOf": [{ "type": "string" }, { "type": "null" }]
        })
    ));
    assert!(schema_covers_strict_plain_scalar_string(
        &serde_json::json!({
            "oneOf": [{ "type": "string" }, { "type": "integer" }]
        })
    ));
    assert!(!schema_covers_strict_plain_scalar_string(
        &serde_json::json!({
            "oneOf": [
                { "type": "string" },
                { "type": ["string", "null"] }
            ]
        })
    ));
    assert!(!schema_covers_strict_plain_scalar_string(
        &serde_json::json!({
            "type": "string",
            "pattern": "^fixed$"
        })
    ));
}

fn expected_plain_string_preimage() -> Value {
    serde_json::json!({"anyOf": [
        {"type": "string", "allOf": [
            {"not": {"pattern": r"^[ \t]*[!&*#{}\[\],|>@`%]"}},
            {"not": {"pattern": r"^[ \t]*[-?:]([ \t]|$)"}},
            {"anyOf": [
                {"not": {"pattern": r#"^[ \t]*("([^"\\]|\\.)*"|'[^']*')|:[ \t]|:$"#}},
                {"pattern": r#"^[ \t]*([^:"' \t]|:[^ \t])([^:]|:[^ \t])*[ \t]#"#},
                {"pattern": r#"^[ \t]*("([^"\\]|\\([0abtnvfre "'\\N_LP\t]|x[0-9a-fA-F]{2}|u([0-9abcefA-CEF][0-9a-fA-F]|[dD][0-7])[0-9a-fA-F]{2}|U00(0[0-9a-fA-F]|10)[0-9a-fA-F]{4}))*"|'([^']|'')*')[ \t]*(#.*)?$"#}
            ]},
            {"not": {"pattern": r"[\x00-\x08\x0a-\x1f\x7f]"}},
            {"not": {"pattern": r"^[ \t]*(|~|null|Null|NULL|#.*)([ \t]+(#.*)?)?$"}},
            {"not": {"pattern": r"^[ \t]*(true|True|TRUE|false|False|FALSE|yes|Yes|YES|no|No|NO|on|On|ON|off|Off|OFF|y|Y|n|N)([ \t]+(#.*)?)?$"}},
            {"not": {"pattern": r"^[ \t]*(([+-]_*)?[0-9][0-9_]{0,50}(\.[0-9_]{0,50})?([eE]_*[+-]?[0_]*([0-9]_*){1,2})?|[+-]_*\._*[0-9][0-9_]{0,50}([eE]_*[+-]?[0_]*([0-9]_*){1,2})?|\.[0-9]{1,50}([eE][+-]?[0-9]{1,2})?)([ \t]+(#.*)?)?$"}},
            {"not": {"pattern": r"^[ \t]*(([+-]_*)?0_*([xX][0_]*[0-9a-fA-F][0-9a-fA-F_]{0,14}|[bB][0_]*[01][01_]{0,61}|[oO][0_]*[0-7][0-7_]{0,19})|[+-]_*\._*0[0_]*|\.0+|([+-]_*)?[0-9][0-9_]{0,50}(\.[0_]{0,50}|(\.[0-9_]{0,50})?[eE]_*[+-]?[0_]*([0-9]_*){1,2})?|[+-]_*\._*[0-9][0-9_]{0,50}[eE]_*[+-]?[0_]*([0-9]_*){1,2}|\.[0-9]{1,50}[eE][+-]?[0-9]{1,2})([ \t]+(#.*)?)?$"}},
            {"not": {"pattern": r"^[ \t]*([+-]?\.(inf|Inf|INF)|\.(nan|NaN|NAN))([ \t]+(#.*)?)?$"}}
        ]},
        // A block scalar header without a body is the empty string.
        {"type": "string", "pattern": r"^[ \t]*[|>]([-+]?[1-9]?|[1-9][-+])[ \t]*(#.*)?$"},
        {"type": "object"}
    ]})
}

#[test]
fn bounded_numeric_preimage_counts_typeless_siblings_for_mapping_inputs() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    for (other, accepts_map) in [
        (serde_json::json!({}), false),
        (serde_json::json!(true), false),
        (serde_json::json!(false), true),
    ] {
        let original = serde_json::json!({"oneOf": [
            {"type": "integer", "minimum": 1}, {"type": "string"}, other
        ]});
        let actual = ResolvePolicy::provider_schema_for_value_use(&original, &policy)
            .ok_or_eyre("complete non-string preimage")?;
        let validator = jsonschema::validator_for(&actual)?;
        sim_assert_eq!(have: validator.is_valid(&serde_json::json!({"a": "b"})), want: accepts_map);
        sim_assert_eq!(have: actual, want: serde_json::json!({"anyOf": [
            {"oneOf": [{"type": "integer", "minimum": 1}, expected_plain_string_preimage(), other]},
            {"type": "string"}
        ]}));
    }
    Ok(())
}

#[test]
fn bounded_numeric_preimage_preserves_mapping_inputs_of_string_siblings() -> eyre::Result<()> {
    let mut bounded_string = expected_plain_string_preimage();
    bounded_string["anyOf"][0]["minimum"] = serde_json::json!(1);
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    for (original, projected) in [
        (
            serde_json::json!({"anyOf": [{"type": "integer", "minimum": 1}, {"type": "string"}]}),
            serde_json::json!({"anyOf": [{"type": "integer", "minimum": 1}, expected_plain_string_preimage()]}),
        ),
        (
            serde_json::json!({"oneOf": [{"type": "integer", "minimum": 1}, {"type": "string"}]}),
            serde_json::json!({"oneOf": [{"type": "integer", "minimum": 1}, expected_plain_string_preimage()]}),
        ),
        (
            serde_json::json!({"type": ["integer", "string"], "minimum": 1}),
            serde_json::json!({"anyOf": [
                bounded_string["anyOf"][0], {"type": "integer", "minimum": 1},
                bounded_string["anyOf"][1], bounded_string["anyOf"][2]
            ]}),
        ),
    ] {
        let actual = ResolvePolicy::provider_schema_for_value_use(&original, &policy)
            .ok_or_eyre("numeric/string preimage")?;
        let validator = jsonschema::validator_for(&actual)?;
        assert!(validator.is_valid(&serde_json::json!({"a": "b"})));
        sim_assert_eq!(have: actual, want: serde_json::json!({
            "anyOf": [projected, {"type": "string"}]
        }));
        let strict = crate::merge::intersect_schema_list(vec![
            actual,
            serde_json::json!({"type": "string"}),
        ]);
        let strict_validator = jsonschema::validator_for(&strict)?;
        assert!(!strict_validator.is_valid(&serde_json::json!({"a": "b"})));
        assert!(strict_validator.is_valid(&serde_json::json!("4")));
    }
    Ok(())
}

#[test]
fn bounded_numeric_preimage_keeps_non_string_composition_exclusive() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let string = expected_plain_string_preimage();
    for (original, projected, accepts_mapping) in [
        (
            serde_json::json!({"oneOf": [{"type": "integer", "minimum": 1}, {"type": "string"}, {"type": "string"}]}),
            serde_json::json!({"oneOf": [{"type": "integer", "minimum": 1}, string, string]}),
            false,
        ),
        (
            serde_json::json!({"oneOf": [{"type": "integer", "minimum": 1}, {"anyOf": [{"type": "string"}, {"type": "string"}]}]}),
            serde_json::json!({"oneOf": [{"type": "integer", "minimum": 1}, {"anyOf": [string, string]}]}),
            true,
        ),
        (
            serde_json::json!({"anyOf": [{"type": "integer", "minimum": 1}, {"oneOf": [{"type": "string"}, {"type": "string"}]}]}),
            serde_json::json!({"anyOf": [{"type": "integer", "minimum": 1}, {"oneOf": [string, string]}]}),
            false,
        ),
    ] {
        let actual = ResolvePolicy::provider_schema_for_value_use(&original, &policy)
            .ok_or_eyre("composed non-string preimage")?;
        let validator = jsonschema::validator_for(&actual)?;
        sim_assert_eq!(have: validator.is_valid(&serde_json::json!({"a": "b"})), want: accepts_mapping);
        sim_assert_eq!(have: actual, want: serde_json::json!({
            "anyOf": [projected, {"type": "string"}]
        }));
    }
    Ok(())
}

#[test]
fn overlapping_nullable_one_of_rejects_plain_null_spellings() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let schema = ResolvePolicy::provider_schema_for_value_use(
        &serde_json::json!({
            "oneOf": [
                { "type": ["string", "null"] },
                { "type": ["integer", "null"] },
            ]
        }),
        &policy,
    )
    .ok_or_eyre("scalar provider preimage")?;

    assert!(
        !schema_accepts_instance(&schema, &serde_json::json!("&anchor")),
        "an anchor-only token reparses to null, which matches both oneOf arms: {schema}"
    );
    assert!(
        !schema_accepts_instance(&schema, &serde_json::json!("null")),
        "an implicit null token matches both oneOf arms after rendering: {schema}"
    );
    assert!(
        schema_accepts_instance(&schema, &serde_json::json!("audit")),
        "an ordinary named port remains valid: {schema}"
    );
    assert!(
        schema_accepts_instance(&schema, &serde_json::json!(9878)),
        "an integer port remains valid: {schema}"
    );
    assert!(
        schema_accepts_instance(&schema, &serde_json::json!({})),
        "a mapping still formats to an ordinary named-port string: {schema}"
    );

    Ok(())
}

#[test]
fn bounded_numeric_preimage_inherits_only_proven_numeric_parent_type() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let original = serde_json::json!({"type": "integer", "oneOf": [
        {"minimum": 1, "maximum": 10}, {"minimum": 100}
    ]});
    let actual = ResolvePolicy::provider_schema_for_value_use(&original, &policy)
        .ok_or_eyre("inherited numeric preimage")?;
    let validator = jsonschema::validator_for(&actual)?;
    assert!(validator.is_valid(&serde_json::json!("4")));
    sim_assert_eq!(have: actual, want: serde_json::json!({
        "anyOf": [original, {"type": "string"}]
    }));
    let native = jsonschema::validator_for(&original)?;
    for value in [0, 4, 50, 101] {
        sim_assert_eq!(have: validator.is_valid(&serde_json::json!(value)), want: native.is_valid(&serde_json::json!(value)));
    }
    let string_parent = serde_json::json!({"type": "string", "oneOf": [
        {"minimum": 1, "maximum": 10}, {"minimum": 100}
    ]});
    let actual_string = ResolvePolicy::provider_schema_for_value_use(&string_parent, &policy)
        .ok_or_eyre("string parent preimage")?;
    let validator = jsonschema::validator_for(&actual_string)?;
    assert!(!validator.is_valid(&serde_json::json!("4")));
    // A line break may replace the parent mapping and omit the impossible string leaf.
    for separator in ["\r", "\n", "\r\n", "\u{85}", "\u{2028}", "\u{2029}"] {
        let text = format!("ignored{separator}data:{separator}  safe: \"ok\"");
        assert!(
            validator.is_valid(&serde_json::json!(text)),
            "{separator:?}"
        );
    }
    Ok(())
}

#[test]
fn int_or_string_preimage_partitions_numeric_string_spellings() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let schema = ResolvePolicy::provider_schema_for_value_use(
        &serde_json::json!({
            "oneOf": [
                { "type": "string" },
                { "type": "integer" },
            ]
        }),
        &policy,
    )
    .ok_or_eyre("scalar provider preimage")?;

    for (value, label) in [
        (serde_json::json!("4317"), "an integer-token string"),
        (serde_json::json!(".0"), "a leading dot zero"),
        (
            serde_json::json!("0x00000000000000000000000050"),
            "a padded radix integer",
        ),
        (
            serde_json::json!("+_0x1f"),
            "a sign-and-underscore radix integer",
        ),
        (
            serde_json::json!("+_08"),
            "a sign-and-underscore integral float fallback",
        ),
        (serde_json::json!("http"), "an ordinary string"),
        (serde_json::json!(4317), "an integer"),
        (
            serde_json::json!({ "named": 1 }),
            "a safely formatted mapping",
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &value),
            "IntOrString preimage must admit {label}: value={value}; schema={schema}"
        );
    }

    Ok(())
}

// The pinned Go YAML reader converts these spellings before Kubernetes sees the number.
#[test]
fn plain_numbers_allow_rounding_and_unbounded_spellings() -> eyre::Result<()> {
    use serde_json::json;

    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let projected = |schema: Value| -> eyre::Result<_> {
        let input = ResolvePolicy::provider_schema_for_value_use(&schema, &policy)
            .ok_or_eyre("numeric scalar preimage")?;
        Ok(jsonschema::validator_for(&input)?)
    };
    let integers = projected(json!({"type": "integer"}))?;
    let numbers = projected(json!({"type": "number"}))?;
    let strings = projected(json!({"type": "string"}))?;
    let either = projected(json!({"oneOf": [{"type": "integer"}, {"type": "string"}]}))?;
    let listed = projected(json!({"type": "integer", "enum": [1, 2.0]}))?;
    let fixed = projected(json!({"type": "number", "const": 1.0}))?;
    for token in ["1", "01", "1.00000000000000001"] {
        sim_assert_eq!(have: listed.is_valid(&json!(token)), want: true, "{token}");
        sim_assert_eq!(have: fixed.is_valid(&json!(token)), want: true, "{token}");
    }
    sim_assert_eq!(have: listed.is_valid(&json!("2")), want: true);
    for input in [json!("3"), json!(3), json!("8s"), json!("0.1"), json!([])] {
        sim_assert_eq!(have: listed.is_valid(&input), want: false, "{input}");
        sim_assert_eq!(have: fixed.is_valid(&input), want: false, "{input}");
    }
    let padded = "0".repeat(80);
    for token in [
        "1.00000000000000001",
        "0.99999999999999999",
        "10000000000000000.5",
        "2e-999",
        ".0_0",
        " +.0 # seconds",
        &format!("{padded}10"),
        &format!("0x{padded}50"),
        &format!("0o{padded}10"),
        &format!("0b{padded}10"),
    ] {
        let input = json!(token);
        for validator in [&integers, &numbers, &either] {
            sim_assert_eq!(have: validator.is_valid(&input), want: true, "{token}");
        }
    }
    for token in [
        "0.1",
        "3.141592653589793",
        "0.9999999",
        "000000000.1",
        "99999999.00000001",
    ] {
        let input = json!(token);
        sim_assert_eq!(have: integers.is_valid(&input), want: false, "{token}");
        sim_assert_eq!(have: numbers.is_valid(&input), want: true, "{token}");
    }
    for token in ["1e999", "0x10000000000000000"] {
        let input = json!(token);
        sim_assert_eq!(have: strings.is_valid(&input), want: true, "{token}");
        sim_assert_eq!(have: either.is_valid(&input), want: true, "{token}");
    }
    for input in [json!("8s"), json!("_4"), json!([]), json!({})] {
        sim_assert_eq!(have: integers.is_valid(&input), want: false, "{input}");
        sim_assert_eq!(have: numbers.is_valid(&input), want: false, "{input}");
    }
    Ok(())
}

#[test]
fn plain_string_comment_preimage_tracks_the_parsed_prefix() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let schema = ResolvePolicy::provider_schema_for_value_use(
        &serde_json::json!({ "type": "string" }),
        &policy,
    )
    .ok_or_eyre("scalar provider preimage")?;

    assert!(
        schema_accepts_instance(&schema, &serde_json::json!("a #b")),
        "the parsed scalar is the ordinary string prefix: {schema}"
    );
    for value in ["true #b", "null #b"] {
        assert!(
            !schema_accepts_instance(&schema, &serde_json::json!(value)),
            "an implicit non-string prefix must stay outside the string preimage: \
             value={value}; schema={schema}"
        );
    }

    Ok(())
}

/// The parser drops white space, a comment and quotes around a scalar before a demand on its
/// spelling reads it.
#[test]
fn a_spelling_demand_reads_the_scalar_inside_its_text() -> eyre::Result<()> {
    let policy = ProviderValueUsePolicy::new(
        ValueKind::Scalar,
        false,
        false,
        BTreeSet::new(),
        None,
        BTreeMap::new(),
    );
    let schema = ResolvePolicy::provider_schema_for_value_use(
        &serde_json::json!({"type": "string", "enum": ["HTTP"]}),
        &policy,
    )
    .ok_or_eyre("scalar provider preimage")?;
    for (text, accepted) in [
        ("HTTP", true),
        (" HTTP ", true),
        ("HTTP # default", true),
        ("\"HTTP\"", true),
        ("!!str HTTP", true),
        ("HT<no value>TP", true),
        ("TCP", false),
        ("TCP # default", false),
        ("true # default", false),
        ("HTTP: # default", false),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &serde_json::json!(text)),
            want: accepted,
            "{text:?}: {schema}"
        );
    }
    Ok(())
}

#[test]
fn plain_probe_port_preserves_provider_one_of_semantics() -> eyre::Result<()> {
    let src = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata:
          name: probe
        spec:
          containers:
            - name: probe
              image: probe
              readinessProbe:
                httpGet:
                  port: {{ .Values.port }}
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("port: 9878\n"));
    let reference = plain_probe_port_expected_schema()?;

    for (port, accepted) in [
        (serde_json::json!(9878), true),
        (serde_json::json!("http"), true),
        (serde_json::json!("http\n          host: localhost"), true),
        // Known acceptance: Helm 4.2.3 rejects `a\n1` (exit 1, the continuation line is not a
        // mapping entry), but the newline spelling class stays unresolved and widens open
        // rather than guessing a rejection (ADR 0013). Receipt: plain_probe_port_*/original-invalid.
        (serde_json::json!("a\n1"), true),
        (serde_json::json!(true), false),
        // A dash-led or `=`-bearing word followed by `: ` opens a mapping inside the probe value;
        // Helm 4.2.3 aborts (transfer/helm-receipts/dash-plain-start/receipts.txt).
        (serde_json::json!("-a: b"), false),
        (serde_json::json!("--a: b"), false),
        (serde_json::json!("a=b: c"), false),
    ] {
        let instance = serde_json::json!({"port": port});
        sim_assert_eq!(have: schema_accepts_instance(&reference, &instance), want: accepted);
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: accepted,
            "the provider union survives safe values and a Helm-proven placement escape: {port}"
        );
    }

    // Helm 4.2.3 requires the open flow sequence to close before document end.
    let unclosed = serde_json::json!({"port": "[\n"});
    assert!(!schema_accepts_instance(&schema, &unclosed));
    Ok(())
}

fn plain_probe_port_expected_schema() -> eyre::Result<Value> {
    // A newline can rewrite the placement, so its unresolved spelling class stays open.
    Ok(serde_json::from_str(include_str!(
        "fixtures/plain_probe_port_preserves_provider_one_of_semantics.schema.json"
    ))?)
}

#[test]
fn branch_only_type_hint_keeps_declared_shape_until_base_classification() {
    let resolved = ResolvePolicy::resolve_schema_for_value_path(ValuePathSchemaInputs::Complete {
        facts: ValuePathSchemaFacts::new(
            ContractValuePathFacts::default(),
            ValuesYamlPathFacts {
                declared_types: crate::DeclaredTypes::Assert,
                ..ValuesYamlPathFacts::default()
            },
        ),
        provider_schema: SchemaNode::empty(),
        values_yaml_schema: SchemaNode::from_value(serde_json::json!({ "type": "boolean" })),
        guard_predicate_schema: SchemaNode::empty(),
        type_hint_schema: SchemaNode::empty(),
        guarded_type_hint_schema: SchemaNode::from_value(serde_json::json!({ "type": "string" })),
        fallback_type_hint_schema: SchemaNode::empty(),
    })
    .schema;

    sim_assert_eq!(
        have: resolved,
        want: serde_json::json!({
            "anyOf": [
                { "type": "boolean" },
                { "type": "string" },
            ]
        })
    );
}

#[test]
fn branch_only_string_hint_widens_restricted_string_provider_domain() {
    let resolved = ResolvePolicy::resolve_schema_for_value_path(ValuePathSchemaInputs::Complete {
        facts: ValuePathSchemaFacts::new(
            ContractValuePathFacts::default(),
            ValuesYamlPathFacts::default(),
        ),
        provider_schema: SchemaNode::from_value(serde_json::json!({
            "type": "string",
            "pattern": "^restricted$"
        })),
        values_yaml_schema: SchemaNode::empty(),
        guard_predicate_schema: SchemaNode::empty(),
        type_hint_schema: SchemaNode::empty(),
        guarded_type_hint_schema: SchemaNode::from_value(serde_json::json!({ "type": "string" })),
        fallback_type_hint_schema: SchemaNode::empty(),
    })
    .schema;

    sim_assert_eq!(
        have: resolved,
        want: serde_json::json!({
            "anyOf": [
                {
                    "pattern": "^restricted$",
                    "type": "string"
                },
                { "type": "string" },
            ]
        })
    );
}

#[test]
fn common_plain_string_survives_all_provider_evidence_merges() {
    let resolved = ResolvePolicy::resolve_schema_for_value_path(ValuePathSchemaInputs::Complete {
        facts: ValuePathSchemaFacts::new(
            ContractValuePathFacts::default(),
            ValuesYamlPathFacts::default(),
        ),
        provider_schema: SchemaNode::from_value(serde_json::json!({
            "anyOf": [
                {
                    "type": "string",
                    "allOf": [{ "not": { "pattern": r"^[ \t]*[!&*#{}\[\],|>@`%]" } }]
                },
                {
                    "type": "string",
                    "allOf": [{
                        "not": {
                            "pattern": PLAIN_SCALAR_BOOL_TOKEN_PATTERN
                        }
                    }]
                },
                { "type": "null" },
            ]
        })),
        values_yaml_schema: SchemaNode::from_value(serde_json::json!({
            "type": "array",
            "items": {},
        })),
        guard_predicate_schema: SchemaNode::empty(),
        type_hint_schema: SchemaNode::from_value(serde_json::json!({ "type": "string" })),
        guarded_type_hint_schema: SchemaNode::empty(),
        fallback_type_hint_schema: SchemaNode::empty(),
    })
    .schema;

    sim_assert_eq!(
        have: schema_covers_strict_plain_scalar_string(&resolved),
        want: true,
    );
}

#[test]
fn runtime_default_refill_accepts_null_without_parent_consumer() {
    let provider_schema = serde_json::json!({
        "additionalProperties": { "type": "string" },
        "type": "object",
    });
    let resolved = ResolvePolicy::resolve_schema_for_value_path(ValuePathSchemaInputs::Complete {
        facts: ValuePathSchemaFacts::new(
            ContractValuePathFacts {
                has_render_use: true,
                all_render_uses_self_guarded: helm_schema_core::AllUses::new(false),
                all_render_uses_falsy_tolerant: helm_schema_core::AllUses::new(false),
                ..ContractValuePathFacts::default()
            },
            ValuesYamlPathFacts {
                has_runtime_default: true,
                ..ValuesYamlPathFacts::default()
            },
        ),
        provider_schema: SchemaNode::from_value(provider_schema.clone()),
        values_yaml_schema: SchemaNode::empty(),
        guard_predicate_schema: SchemaNode::empty(),
        type_hint_schema: SchemaNode::empty(),
        guarded_type_hint_schema: SchemaNode::empty(),
        fallback_type_hint_schema: SchemaNode::empty(),
    })
    .schema;

    sim_assert_eq!(
        have: resolved,
        want: serde_json::json!({
            "anyOf": [
                provider_schema,
                { "type": "null" },
            ],
        })
    );

    let parent_consumed =
        ResolvePolicy::resolve_schema_for_value_path(ValuePathSchemaInputs::Complete {
            facts: ValuePathSchemaFacts::new(
                ContractValuePathFacts {
                    has_render_use: true,
                    has_unconditional_render_use: true,
                    all_render_uses_self_guarded: helm_schema_core::AllUses::new(false),
                    all_render_uses_falsy_tolerant: helm_schema_core::AllUses::new(false),
                    ..ContractValuePathFacts::default()
                },
                ValuesYamlPathFacts {
                    has_runtime_default: true,
                    ..ValuesYamlPathFacts::default()
                },
            ),
            provider_schema: SchemaNode::from_value(provider_schema.clone()),
            values_yaml_schema: SchemaNode::empty(),
            guard_predicate_schema: SchemaNode::empty(),
            type_hint_schema: SchemaNode::empty(),
            guarded_type_hint_schema: SchemaNode::empty(),
            fallback_type_hint_schema: SchemaNode::empty(),
        })
        .schema;
    sim_assert_eq!(have: parent_consumed, want: provider_schema);

    let dependency_root =
        ResolvePolicy::resolve_schema_for_value_path(ValuePathSchemaInputs::Complete {
            facts: ValuePathSchemaFacts::new(
                ContractValuePathFacts {
                    has_render_use: true,
                    accepted_dependency_values_root_fragment: true,
                    all_render_uses_self_guarded: helm_schema_core::AllUses::new(false),
                    all_render_uses_falsy_tolerant: helm_schema_core::AllUses::new(false),
                    ..ContractValuePathFacts::default()
                },
                ValuesYamlPathFacts {
                    has_runtime_default: true,
                    ..ValuesYamlPathFacts::default()
                },
            ),
            provider_schema: SchemaNode::from_value(provider_schema.clone()),
            values_yaml_schema: SchemaNode::empty(),
            guard_predicate_schema: SchemaNode::empty(),
            type_hint_schema: SchemaNode::empty(),
            guarded_type_hint_schema: SchemaNode::empty(),
            fallback_type_hint_schema: SchemaNode::empty(),
        })
        .schema;
    sim_assert_eq!(have: dependency_root, want: provider_schema);
}

#[test]
fn pathless_conditional_target_does_not_own_descendant_defaults() {
    let mut contract = ContractIr::from_contract_uses(vec![ContractUse {
        validity: None,
        strip_marker: false,
        source_expr: helm_schema_core::ValuesPath::parse(""),
        path: YamlPath(vec!["metadata".to_string(), "name".to_string()]),
        kind: ValueKind::Scalar,
        condition: helm_schema_core::GuardDnf::from_guards(vec![Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("enabled"),
        }]),
        resource: Some(ResourceRef::concrete(
            "v1".to_string(),
            "ConfigMap".to_string(),
        )),
        provenance: Vec::new(),
        stringified: false,
        plain_scalar_placement: helm_schema_core::PlainScalarPlacement::Unknown,
        text_preimage: None,
        template_supplied_member_keys: BTreeSet::new(),
        split_segment: None,
        merge_layers: None,
        range_key: false,
        nil_omitting: false,
        omitted_members: BTreeMap::new(),
        digest: false,
        merge_operand: false,
    }]);
    contract.push_dependency_values_root(undeclared_dependency_root("dependency"));
    let values_yaml = indoc! {"
        enabled: false
        dependency:
          nested: 7
    "};
    let schema = schema_for_values_yaml(contract, Some(values_yaml));

    assert!(
        schema_accepts_instance(
            &schema,
            &serde_json::json!({
                "enabled": false,
                "dependency": { "nested": 7 }
            })
        ),
        "dependency descendants remain valid in the conditional target's off state: {schema}"
    );
    assert!(
        schema
            .pointer("/properties/dependency/properties/nested")
            .is_some(),
        "an empty root target must not suppress the dependency's descendants: {schema}"
    );
    assert!(
        schema_accepts_instance(
            &schema,
            &serde_json::json!({
                "enabled": false,
                "dependency": { "nested": "not the declared integer" }
            })
        ),
        "Helm renders any value of a key that no template reads: {schema}"
    );
}

#[test]
fn declared_scalar_default_survives_active_conjunctive_branch() {
    let unsafe_plain_scalar = serde_json::json!({
        "allOf": [
            {
                "not": {
                    "pattern": PLAIN_SCALAR_NULL_TOKEN_PATTERN
                }
            },
            {
                "not": {
                    "pattern": PLAIN_SCALAR_BOOL_TOKEN_PATTERN
                }
            }
        ],
        "type": "string"
    });
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "mode": { "type": "string" },
            "locations": { "type": "array" }
        },
        "allOf": [{
            "if": {
                "properties": { "mode": { "const": "enabled" } },
                "required": ["mode"]
            },
            "then": {
                "properties": {
                    "locations": {
                        "items": {
                            "properties": {
                                "provider": unsafe_plain_scalar
                            },
                            "type": "object"
                        },
                        "type": "array"
                    }
                }
            }
        }]
    });
    let declared = serde_json::json!({
        "mode": "enabled",
        "locations": [{ "provider": "" }]
    });
    let schema = preserve_declared_default_in_schema(schema, &declared);

    assert!(
        schema_accepts_instance(&schema, &declared),
        "the exact chart-authored empty default should survive: {schema}"
    );
    assert!(
        !schema_accepts_instance(
            &schema,
            &serde_json::json!({
                "mode": "enabled",
                "locations": [{ "provider": "true" }]
            })
        ),
        "preserving the exact default must not widen the lexical domain: {schema}"
    );
}

/// A `range`d map whose members are validated by a shared member schema
/// (`additionalProperties`/`items`) still preserves each member's declared
/// empty scalar default, including through the `anyOf` array | object | null
/// member projection and a nullable-sink `anyOf` wrapper on the leaf.
#[test]
fn declared_empty_default_survives_ranged_map_member_projection() {
    let nullable_unsafe_plain_scalar = serde_json::json!({
        "anyOf": [
            {
                "allOf": [
                    {
                        "not": {
                            "pattern": PLAIN_SCALAR_NULL_TOKEN_PATTERN
                        }
                    },
                    {
                        "not": {
                            "pattern": PLAIN_SCALAR_BOOL_TOKEN_PATTERN
                        }
                    }
                ],
                "type": "string"
            },
            { "type": "null" }
        ]
    });
    let member = serde_json::json!({
        "type": "object",
        "properties": { "secretName": nullable_unsafe_plain_scalar }
    });
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "databases": {
                "anyOf": [
                    { "type": "object", "additionalProperties": member },
                    { "type": "array", "items": member },
                    { "type": "null" }
                ]
            }
        }
    });
    let declared = serde_json::json!({
        "databases": { "airtype": { "secretName": "" } }
    });
    let schema = preserve_declared_default_in_schema(schema, &declared);

    assert!(
        schema_accepts_instance(&schema, &declared),
        "the declared empty member default must survive the member projection: {schema}"
    );
    assert!(
        !schema_accepts_instance(
            &schema,
            &serde_json::json!({ "databases": { "airtype": { "secretName": "true" } } })
        ),
        "preserving the exact empty default must not widen the lexical domain: {schema}"
    );
}

#[test]
fn declared_default_does_not_weaken_terminal_false_branch() {
    let schema = serde_json::json!({
        "type": "object",
        "allOf": [false]
    });
    let declared = serde_json::json!({ "enabled": true });
    let schema = preserve_declared_default_in_schema(schema, &declared);

    assert!(
        !schema_accepts_instance(&schema, &declared),
        "a terminal validator must not be bypassed by default preservation: {schema}"
    );
}

#[test]
fn go_formatted_container_preimages_retain_only_proven_top_type_incompatibility() -> eyre::Result<()>
{
    for (schema, map_possible, sequence_possible) in [
        (serde_json::json!({ "type": "string" }), true, false),
        (serde_json::json!({ "type": "integer" }), false, false),
        (
            serde_json::json!({ "type": "array", "items": { "type": "integer" }, "minItems": 2 }),
            false,
            true,
        ),
        (
            serde_json::json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
            false,
            false,
        ),
        (serde_json::json!({}), true, true),
        (serde_json::json!({ "$ref": "#/unknown" }), true, true),
        (
            serde_json::json!({ "properties": { "x": { "type": "integer" } } }),
            true,
            true,
        ),
        (
            serde_json::json!({ "not": { "type": "array" } }),
            true,
            false,
        ),
        (
            serde_json::json!({ "not": { "type": "array", "minItems": 1 } }),
            true,
            true,
        ),
        (
            serde_json::json!({ "not": { "anyOf": [{ "type": "array" }, { "type": "object" }] } }),
            true,
            false,
        ),
        (
            serde_json::json!({ "allOf": [{ "not": { "type": "array" } }, { "$ref": "#/unknown" }] }),
            true,
            false,
        ),
        (
            serde_json::json!({ "anyOf": [{ "type": "integer" }, { "$ref": "#/unknown" }] }),
            true,
            true,
        ),
        (
            serde_json::json!({ "oneOf": [{ "type": "string" }, { "type": "array" }] }),
            true,
            true,
        ),
        (
            serde_json::json!({ "type": ["integer", "string"] }),
            true,
            false,
        ),
        (serde_json::json!({ "const": 1 }), false, false),
        (serde_json::json!({ "enum": ["x", []] }), true, true),
        (serde_json::json!(false), false, false),
        (serde_json::json!(true), true, true),
    ] {
        for (kind, possible) in [
            (ValueKind::GoFormattedMap, map_possible),
            (ValueKind::GoFormattedSequence, sequence_possible),
        ] {
            let policy = ProviderValueUsePolicy::new(
                kind,
                false,
                false,
                BTreeSet::new(),
                None,
                BTreeMap::new(),
            );
            let have = ResolvePolicy::provider_schema_for_value_use(&schema, &policy)
                .ok_or_eyre("missing formatted-class preimage")?;
            if possible {
                sim_assert_eq!(have: have, want: serde_json::json!({}), "kind={kind:?}; provider={schema}");
            } else {
                let validator = jsonschema::validator_for(&have)?;
                let (safe, unsafe_text, over_depth) = match kind {
                    ValueKind::GoFormattedMap => (
                        serde_json::json!({ "a": "b" }),
                        serde_json::json!({ "a": "line\nbreak" }),
                        serde_json::json!({ "a": { "b": { "c": { "d": 1 } } } }),
                    ),
                    ValueKind::GoFormattedSequence => (
                        serde_json::json!(["/var/data"]),
                        serde_json::json!(["]\nfield: 1 #"]),
                        serde_json::json!([[[[1]]]]),
                    ),
                    _ => eyre::bail!("unexpected formatting class"),
                };
                sim_assert_eq!(have: validator.is_valid(&safe), want: false, "provider={schema}; preimage={have}");
                sim_assert_eq!(have: validator.is_valid(&unsafe_text), want: true, "provider={schema}; preimage={have}");
                sim_assert_eq!(have: validator.is_valid(&over_depth), want: true, "provider={schema}; preimage={have}");
            }
        }
    }
    Ok(())
}

/// A raw text at the place of a map or a list can hold YAML of its own, so the members the place
/// demands say nothing about it. A text that stays one scalar is judged by the scalars of the place.
#[test]
fn raw_stringified_structured_provider_preimages_judge_only_scalars() -> eyre::Result<()> {
    use serde_json::json;

    let open = [
        "",
        "null",
        "# none",
        "a: 1",
        "a:",
        "- x",
        "-",
        "? a",
        "[x]",
        "{a: 1}",
        "{{ .x }}",
        "a\nb",
        "&x",
        "!!null",
        "*x",
        "---",
        "...",
        "<no value>",
        // Helm trims wide blanks from the end of a file.
        "\u{a0}",
        "a:\u{a0}",
    ];
    for (schema, words) in [
        (
            json!({ "type": "array", "items": { "type": "integer" } }),
            [false, false, false, false],
        ),
        (
            json!({
                "type": ["object", "null"],
                "required": ["x"],
                "properties": { "x": { "type": "integer" } },
            }),
            [false, false, false, false],
        ),
        (
            json!({ "oneOf": [{ "type": "integer" }, { "type": "array", "minItems": 2 }] }),
            [false, false, true, false],
        ),
        (
            json!({ "anyOf": [{ "type": "boolean" }, { "type": "object" }] }),
            [false, false, false, true],
        ),
        (
            json!({ "oneOf": [{ "type": "string" }, { "type": "array", "minItems": 2 }] }),
            [true, true, true, true],
        ),
        (json!({ "$ref": "#/unknown" }), [true, true, true, true]),
        (
            json!({ "description": "any value" }),
            [true, true, true, true],
        ),
    ] {
        for relation in [None, Some(helm_schema_core::TextPreimage::default())] {
            let policy = ProviderValueUsePolicy::new(
                ValueKind::Scalar,
                true,
                false,
                BTreeSet::new(),
                None,
                BTreeMap::new(),
            )
            .with_text_preimage(relation);
            let have = ResolvePolicy::provider_schema_for_value_use(&schema, &policy)
                .ok_or_eyre("missing structured-string preimage")?;
            let validator = jsonschema::validator_for(&have)?;
            let accepts = |text: &str| validator.is_valid(&json!(text));
            sim_assert_eq!(
                have: ["word", "'quoted'", "3", "true"].map(accepts),
                want: words,
                "provider={schema}"
            );
            sim_assert_eq!(
                have: open.into_iter().filter(|text| !accepts(text)).collect::<Vec<_>>(),
                want: Vec::<&str>::new(),
                "provider={schema}"
            );
            for collection in [json!({ "a": "b" }), json!(["a"])] {
                sim_assert_eq!(have: validator.is_valid(&collection), want: true, "provider={schema}");
            }
        }
    }
    Ok(())
}

#[test]
fn whole_block_scalar_provider_keeps_newline_override_escape() {
    let source = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: newline
        data:
          value: {{ .Values.value }}
    "};
    let schema = schema_for_values_yaml(parse_ir(source), Some("value: safe\n"));
    let mut carriage_return_override = String::from("line\r");
    carriage_return_override.push('\n');
    carriage_return_override.push_str("  value: last");
    for (value, accepted) in [
        (
            indoc::indoc! {r"
            first
              value: last"},
            true,
        ),
        (carriage_return_override.as_str(), true),
    ] {
        let instance = serde_json::json!({ "value": value });
        sim_assert_eq!(have: schema_accepts_instance(&schema, &instance), want: accepted, "instance={instance}; schema={schema}");
    }
}

#[test]
fn flow_scalar_newlines_do_not_gain_block_only_provider_rejection() {
    for placement in [
        "data: { value: {{ .Values.value }} }",
        indoc::indoc! {r"
            data:
              values: [{{ .Values.value }}]"},
    ] {
        let source =
            format!("apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: newline\n{placement}\n");
        let ir = parse_ir(&source).finalize();
        sim_assert_eq!(have: ir.uses().iter().any(|row| row.source_expr == helm_schema_core::ValuesPath::parse("value") && row.kind == ValueKind::Scalar), want: false, "flow placement={placement}; ir={ir:?}");
        let schema = schema_for_values_yaml(parse_ir(&source), Some("value: safe\n"));
        sim_assert_eq!(have: schema_accepts_instance(&schema, &serde_json::json!({ "value": "line\nbreak" })), want: true, "flow placement={placement}; schema={schema}");
    }
    let multiline = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: newline
        data: {
          value: {{ .Values.value }}
        }
    "};
    let schema = schema_for_values_yaml(parse_ir(multiline), Some("value: safe\n"));
    sim_assert_eq!(have: schema_accepts_instance(&schema, &serde_json::json!({ "value": "line\nbreak" })), want: true, "multiline flow schema={schema}");
}

#[test]
fn composed_text_preimages_retain_provider_demands() -> eyre::Result<()> {
    let mut upper = helm_schema_core::TextPreimage::default();
    for byte in b'a'..=b'z' {
        upper
            .characters
            .insert(byte, char::from(byte).to_ascii_uppercase().to_string());
    }
    for (relation, provider_schema, cases) in [
        (
            upper,
            serde_json::json!({"type": "string", "enum": ["HTTP", "HTTPS"]}),
            vec![
                ("http", true),
                ("HTTPS", true),
                ("a #b", false),
                ("&anchor", false),
                ("8080", false),
            ],
        ),
        (
            helm_schema_core::TextPreimage {
                after: ":tag".to_owned(),
                ..helm_schema_core::TextPreimage::default()
            },
            serde_json::json!({"type": "string"}),
            vec![("repository", true), ("a #b", true), ("true #b", false)],
        ),
    ] {
        let policy = ProviderValueUsePolicy::new(
            ValueKind::Scalar,
            true,
            false,
            BTreeSet::new(),
            None,
            BTreeMap::new(),
        )
        .with_plain_scalar_placement(helm_schema_core::PlainScalarPlacement::BlockValue)
        .with_text_preimage(Some(relation));
        let schema = ResolvePolicy::provider_schema_for_value_use(&provider_schema, &policy)
            .ok_or_eyre("missing text preimage")?;
        let validator = jsonschema::validator_for(&schema)?;
        let actual = cases
            .iter()
            .map(|(value, _)| validator.is_valid(&serde_json::json!(value)))
            .collect::<Vec<_>>();
        let expected = cases.iter().map(|(_, want)| *want).collect::<Vec<_>>();
        sim_assert_eq!(have: actual, want: expected);
    }
    Ok(())
}

#[test]
fn inexact_text_bounds_do_not_become_rejections_under_negation() -> eyre::Result<()> {
    let relation = helm_schema_core::TextPreimage::default();
    let unknown = serde_json::json!({"allOf": [{"const": "x"}, {"pattern": "(?=x)"}]});
    for (target, want) in [
        (unknown.clone(), vec![true, false]),
        (serde_json::json!({"not": unknown}), vec![true, true]),
    ] {
        let preimage = relation.schema_preimage(&target);
        let validator = jsonschema::validator_for(&preimage)?;
        sim_assert_eq!(have: ["x", "y"].map(|text|validator.is_valid(&serde_json::json!(text))).to_vec(), want: want);
    }
    Ok(())
}

/// The sink of `toYaml` over a map that lacks some members, or that the template completes, in an
/// object of which at most one of `simple` and `hash` may be set.
#[test]
fn an_exclusive_choice_admits_what_the_template_omits_or_supplies() -> eyre::Result<()> {
    let provider = serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "simple": { "type": "string" },
            "hash": { "type": "object" },
            "warmup": { "type": "string" },
        },
        "oneOf": [
            { "not": { "anyOf": [{ "required": ["simple"] }, { "required": ["hash"] }] } },
            { "required": ["simple"] },
            { "required": ["hash"] },
        ],
    });
    let both = serde_json::json!({ "simple": "a", "hash": {} });
    for (omitted, supplied, cases) in [
        // The choice says nothing about the omitted member, so it still holds.
        (
            vec!["enabled"],
            vec![],
            vec![
                (serde_json::json!({ "enabled": true }), true),
                (serde_json::json!({ "enabled": true, "simple": "a" }), true),
                (both.clone(), false),
                (serde_json::json!({ "hash": "text" }), false),
            ],
        ),
        // The sink sees `hash` alone.
        (
            vec!["simple"],
            vec![],
            vec![
                (both.clone(), true),
                (serde_json::json!({ "simple": 1 }), true),
                (serde_json::json!({ "hash": "text" }), false),
            ],
        ),
        // The sink may hold `simple` beside each of these. A sibling can be conditional, so
        // `hash` alone stays accepted; both together never are.
        (
            vec![],
            vec!["simple"],
            vec![
                (serde_json::json!({ "warmup": "5s" }), true),
                (serde_json::json!({}), true),
                (serde_json::json!({ "hash": {} }), true),
                (both, false),
                (serde_json::json!({ "warmup": 5 }), false),
            ],
        ),
    ] {
        let policy = ProviderValueUsePolicy::new(
            ValueKind::YamlSerialized,
            false,
            false,
            supplied.into_iter().map(str::to_owned).collect(),
            None,
            omitted
                .into_iter()
                .map(|key| (key.to_owned(), Vec::new()))
                .collect(),
        );
        let mut schema = ResolvePolicy::provider_schema_for_value_use(&provider, &policy)
            .ok_or_eyre("missing provider preimage")?;
        schema
            .as_object_mut()
            .ok_or_eyre("the preimage is not a keyword schema")?
            .insert(
                "definitions".to_owned(),
                serde_json::json!({ "helm-yaml-contained": true }),
            );
        let validator = jsonschema::validator_for(&schema)?;
        let have: Vec<_> = cases
            .iter()
            .map(|(instance, _)| (instance.clone(), validator.is_valid(instance)))
            .collect();
        sim_assert_eq!(have: have, want: cases);
    }
    Ok(())
}
