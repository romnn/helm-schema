//! Reference parsing integration tests.

use helm_schema_json_schema_walk::{
    DefinitionReference, DefinitionsKeyword, SchemaTraversalContext, escape_json_pointer_segment,
    local_reference_fragment, parse_definition_reference, parse_definition_reference_parts,
    schema_child_context_for_keyword,
};
use test_util::prelude::sim_assert_eq;

/// The fragment of a same-document reference as the URI parser decodes it.
fn parsed_fragment(reference: &str) -> Option<String> {
    let parsed = fluent_uri::UriRef::parse(reference).ok()?;
    if parsed.has_scheme()
        || parsed.has_authority()
        || !parsed.path().is_empty()
        || parsed.has_query()
    {
        return None;
    }
    Some(parsed.fragment()?.decode().to_string().ok()?.into_owned())
}

#[test]
fn every_fragment_of_one_or_two_ascii_characters_decodes_as_the_uri_parser_does() {
    let characters = (0u8..=127).map(char::from).collect::<Vec<_>>();
    let mut references = vec!["#".to_string()];
    for first in &characters {
        references.push(format!("#{first}"));
        references.push(format!("{first}#"));
        for second in &characters {
            references.push(format!("#{first}{second}"));
        }
    }
    for reference in references {
        sim_assert_eq!(
            have: local_reference_fragment(&reference),
            want: parsed_fragment(&reference)
        );
    }
}

#[test]
fn definition_references_decode_as_the_uri_parser_does() {
    for reference in [
        "#/$defs/helm-condition-12",
        "#/$defs/when~1a.b=1/then/a?",
        "#/$defs/a%20b",
        "#/$defs/caf%C3%A9",
        "#/$defs/café",
        "#/$defs/a b",
        "#/$defs/a#b",
        "#/$defs/%",
        "#/$defs/%zz",
        "other.json#/$defs/a",
        "#/$defs/values.items@items/properties/x",
    ] {
        sim_assert_eq!(
            have: local_reference_fragment(reference),
            want: parsed_fragment(reference)
        );
    }
}

#[test]
fn definition_reference_fast_encoding_matches_uri_encoder_for_all_ascii_and_utf8() {
    use fluent_uri::pct_enc::encoder::Fragment;

    let slow_encode = |keyword: DefinitionsKeyword, name: &str, suffix: &str| {
        let pointer = format!(
            "/{}/{}{}",
            keyword.as_str(),
            escape_json_pointer_segment(name),
            suffix
        );
        let mut fragment = fluent_uri::pct_enc::EString::<Fragment>::new();
        fragment.encode_str::<Fragment>(&pointer);
        format!("#{}", fragment.as_str())
    };

    for keyword in DefinitionsKeyword::ALL {
        sim_assert_eq!(have: keyword.reference(""), want: slow_encode(keyword, "", ""));
        for byte in 0u8..=127 {
            let name = String::from(char::from(byte));
            sim_assert_eq!(
                have: keyword.reference(&name),
                want: slow_encode(keyword, &name, "")
            );
            let with_suffix = DefinitionReference {
                keyword,
                name: format!("prefix{name}suffix"),
                suffix: format!("/properties/{name}"),
            };
            sim_assert_eq!(
                have: with_suffix.to_reference(),
                want: slow_encode(keyword, &with_suffix.name, &with_suffix.suffix)
            );
        }
        for sample in ["café", "a~b/c", "a%20b", "helm-condition-42", "values.a.b"] {
            sim_assert_eq!(
                have: keyword.reference(sample),
                want: slow_encode(keyword, sample, "")
            );
        }
    }
}

#[test]
fn keyword_context_table_matches_every_schema_and_data_keyword() {
    use SchemaTraversalContext::{Data, Ref, Schema, SchemaArray, SchemaMapValues};

    let expected = [
        ("allOf", SchemaArray),
        ("anyOf", SchemaArray),
        ("oneOf", SchemaArray),
        ("prefixItems", SchemaArray),
        ("additionalProperties", Schema),
        ("additionalItems", Schema),
        ("propertyNames", Schema),
        ("if", Schema),
        ("items", Schema),
        ("then", Schema),
        ("else", Schema),
        ("not", Schema),
        ("contains", Schema),
        ("contentSchema", Schema),
        ("unevaluatedItems", Schema),
        ("unevaluatedProperties", Schema),
        ("properties", SchemaMapValues),
        ("patternProperties", SchemaMapValues),
        ("$defs", SchemaMapValues),
        ("definitions", SchemaMapValues),
        ("dependencies", SchemaMapValues),
        ("dependentSchemas", SchemaMapValues),
        ("$ref", Ref),
        ("", Data),
        ("a", Data),
        ("type", Data),
        ("description", Data),
        ("required", Data),
        ("const", Data),
        ("enum", Data),
        ("default", Data),
        ("title", Data),
        ("format", Data),
        ("minItems", Data),
        ("uniqueItems", Data),
        ("id", Data),
        ("$id", Data),
        ("$schema", Data),
        ("unevaluatedPropertiesExtra", Data),
    ];
    for (keyword, want) in expected {
        sim_assert_eq!(have: schema_child_context_for_keyword(keyword), want: want);
    }
}

#[test]
fn parse_definition_reference_fast_paths_match_uri_parser() {
    let slow_parse = |reference: &str| -> Option<DefinitionReference> {
        let fragment = parsed_fragment(reference)?;
        let (container, rest) = fragment.strip_prefix('/')?.split_once('/')?;
        let keyword = DefinitionsKeyword::ALL
            .into_iter()
            .find(|keyword| keyword.as_str() == container)?;
        let (token, suffix) = match rest.split_once('/') {
            Some((token, suffix)) => (token, format!("/{suffix}")),
            None => (rest, String::new()),
        };
        let name = referencing::unescape_segment(token).into_owned();
        Some(DefinitionReference {
            keyword,
            name,
            suffix,
        })
    };

    let samples = [
        "#/definitions/foo",
        "#/definitions/foo/properties/bar",
        "#/definitions/foo/properties/a~1b/items",
        "#/definitions/foo/",
        "#/definitions//bar",
        "#/definitions/",
        "#/definitions/a~1b/properties/c",
        "#/definitions/a%20b/properties/c",
        "#/definitions/foo/properties/a%20b",
        "#/definitions/foo/properties/a b",
        "#/definitions/foo/properties/a#b",
        "#/$defs/helm-condition-12",
        "#/$defs/values.items@items/properties/x",
        "#/$defs/when~1a.b=1/then/a?",
        "#/$defs/caf%C3%A9/items",
        "#/$defs/café/items",
        "#/other/foo",
        "other.json#/definitions/foo",
        "#",
        "",
    ];
    for reference in samples {
        let want = slow_parse(reference);
        sim_assert_eq!(have: parse_definition_reference(reference), want: want);
    }
    // Verify plain suffixed refs borrow both name and suffix without allocating.
    let parts = parse_definition_reference_parts("#/definitions/foo/properties/a~1b");
    assert!(matches!(
        parts,
        Some(ref parsed)
            if matches!(parsed.name, std::borrow::Cow::Borrowed("foo"))
                && matches!(parsed.suffix, std::borrow::Cow::Borrowed("/properties/a~1b"))
    ));
}
