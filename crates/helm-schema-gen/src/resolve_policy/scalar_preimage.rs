use super::{
    HELM_TRUTHY_DEFINITION_NAME, PLAIN_SCALAR_BOOL_TOKEN_PATTERN,
    PLAIN_SCALAR_DECIMAL_NUMBER_TOKEN_PATTERN, PLAIN_SCALAR_INTEGER_SLOT_TOKEN_PATTERN,
    PLAIN_SCALAR_NULL_TOKEN_PATTERN, PLAIN_SCALAR_SPECIAL_FLOAT_TOKEN_PATTERN, SchemaNode, Value,
    is_annotation_keyword, merge_schema_list, schema_type, type_schema, union_schema_list,
};
use crate::schema_model::type_union_schema;
use crate::schema_node::JsonSchemaType;

/// Projects an integer slot's proved YAML failures through a selected segment.
pub(super) fn split_segment_provider_preimage(
    schema: &Value,
    segment: &helm_schema_core::SplitSegmentUse,
) -> Option<Value> {
    let pattern = split_segment_rejection_pattern(schema, segment)?;
    Some(serde_json::json!({ "type": "string", "not": { "pattern": pattern } }))
}

/// Recognizes selected spellings that YAML cannot resolve to an integer.
pub(crate) fn split_segment_rejection_pattern(
    schema: &Value,
    segment: &helm_schema_core::SplitSegmentUse,
) -> Option<String> {
    if schema_type(schema) != Some("integer") || schema.get("nullable") == Some(&Value::Bool(true))
    {
        return None;
    }
    let mut characters = segment.separator.chars();
    let delimiter = characters.next()?;
    // Keep delimiter matches outside the rejected token and avoid overlapping occurrences.
    if characters.next().is_some()
        || delimiter.is_ascii_alphanumeric()
        || "_./+- \t".contains(delimiter)
    {
        return None;
    }
    // Blank segments resolve to null, and these bare words cannot enter YAML's numeric resolver.
    // All other spellings stay open, including YAML indicators and numeric tokens with comments.
    let rejects_integer = r"[ \t]*([A-Za-z_][A-Za-z0-9_./+-]*[ \t]*)?";
    let separator = helm_schema_core::escape_regex_literal(&segment.separator);
    Some(if segment.last {
        format!("(^|{separator}){rejects_integer}$")
    } else {
        format!("^{rejects_integer}($|{separator})")
    })
}

/// Text that is only a block scalar header: the scalar it opens is the empty string.
const BLOCK_SCALAR_HEADER_PATTERN: &str = r"^[ \t]*[|>]([-+]?[1-9]?|[1-9][-+])[ \t]*(#.*)?$";

/// Text that ends the document where it is printed in the first column.
const DOCUMENT_MARKER_PATTERN: &str = r"^(---|\.\.\.)([ \t]|$)";

// Go strips underscores after an initial digit or sign and can read a leading dot directly.
// Length bounds prove conversion for string exclusions, but cannot rule it out for numeric fields.
// An exponent can shift the decimal point arbitrarily, including rounding the result to zero.
macro_rules! possible_number {
    ($fraction:expr) => {
        plain_scalar_token!(concat!(
            r"([+-]_*)?(0_*([xX]_*[0-9a-fA-F][0-9a-fA-F_]*|[bB]_*[+-]?_*[01][01_]*|[oO]_*[0-7][0-7_]*)|",
            r"[0-9][0-9_]*|([0-9][0-9_]*(\.[0-9_]*)?|\._*[0-9][0-9_]*)[eE]_*[+-]?_*[0-9][0-9_]*|",
            $fraction,
            ")"
        ))
    };
}

const POSSIBLE_NUMBER: &str = possible_number!(r"[0-9][0-9_]*\.[0-9_]*|\._*[0-9][0-9_]*");

// Below 10^8 the rounding error of a float64 is at most 2^-27, less than 10^-8.
// A nonzero fraction can reach a whole number only if its first eight digits are zeros or nines.
// Above that range leave every fraction open.
const POSSIBLE_INTEGER: &str = possible_number!(concat!(
    r"[0-9][0-9_]*\.[0_]*|\._*0[0_]*|(0[0_]*)?[1-9](_*[0-9]){8,}_*\.[0-9_]*|",
    r"([0-9][0-9_]*)?\._*((0_*){8}|(9_*){8})[0-9_]*"
));

// A spelling of uncertain type must be admitted outside oneOf. Matching both a string
// and a numeric arm would otherwise reject it.
enum NumericText {
    Readings(Vec<Value>),
    Unrestricted,
}

pub(super) fn plain_scalar_provider_preimage(schema: Value) -> Value {
    plain_scalar_readings(schema, "[\\r\\n\u{85}\u{2028}\u{2029}]")
}

/// `TextPreimage` leaves every non-ASCII input open. Its pattern reader can
/// prove constraints on ASCII only, including the two ASCII line breaks.
pub(super) fn transformed_scalar_preimage(
    schema: Value,
    relation: &helm_schema_core::TextPreimage,
) -> Value {
    match collection_text_readings(&schema) {
        // The readings of an unchanged text need no spelling of their own.
        Some(readings) if *relation == helm_schema_core::TextPreimage::default() => readings,
        Some(readings) => relation.schema_preimage(&readings),
        None => relation.schema_preimage(&plain_scalar_readings(schema, r"[\r\n]")),
    }
}

/// The demand of a place whose value the template serializes, or prints raw where it is a text.
///
/// `serialized` accepts of the texts only those that would not stay in their place either way.
pub(super) fn text_or_serialized_preimage(schema: Value, serialized: Value) -> Value {
    let text = stringified_plain_scalar_provider_preimage(schema);
    if super::is_empty_schema(&text) {
        return union_schema_list(vec![serialized, type_schema("string")]);
    }
    union_schema_list(vec![
        serialized,
        serde_json::json!({ "type": "string", "allOf": [text] }),
    ])
}

/// What a raw text may be at a place that takes a map or a list, or `None` where the place takes
/// neither.
///
/// The text can hold YAML of its own, so the members the place demands say nothing about it.
/// Only a text that stays one scalar at every indentation is judged, by the scalars the place takes.
/// Texts outside printable ASCII stay open: YAML breaks lines at some of them, and Helm trims others
/// from the end of a file.
fn collection_text_readings(schema: &Value) -> Option<Value> {
    let takes = |kind| super::go_format::may_allow_type(schema, kind);
    if !takes("array") && !takes("object") {
        return None;
    }
    if takes("string") {
        return Some(super::empty_schema());
    }
    // A text that spells null leaves the place empty.
    let mut scalars = vec!["null"];
    if takes("boolean") {
        scalars.push("boolean");
    }
    if takes("integer") || takes("number") {
        scalars.push("number");
    }
    let mut one_scalar = plain_scalar_structural_exclusions();
    one_scalar.push(serde_json::json!({ "not": { "pattern": DOCUMENT_MARKER_PATTERN } }));
    Some(union_schema_list(vec![
        plain_scalar_readings(type_union_schema(scalars), r"[^\t -~]"),
        serde_json::json!({ "type": "string", "not": { "allOf": one_scalar } }),
        // Go prints a map or a list as text of its own, which `go_format` judges.
        type_union_schema(["array", "object"]),
    ]))
}

fn plain_scalar_readings(schema: Value, line_breaks: &str) -> Value {
    let mut numeric_text = NumericText::Readings(Vec::new());
    let projected = plain_scalar_provider_preimage_with(schema, None, &mut numeric_text);
    let NumericText::Readings(mut readings) = numeric_text else {
        return serde_json::json!({"anyOf": [projected, {"type": "string"}]});
    };
    readings.push(projected);
    // Texts the decoder reads as another scalar than the token they spell. A newline can rewrite later
    // keys or fold into the scalar. Helm removes its nil marker from every rendered template. A tag or
    // an anchor belongs to the node behind it; an anchor with nothing behind it spells null, which the
    // projection reads.
    readings.extend(
        [
            line_breaks,
            "<no value>",
            r"^[ \t]*(!|&[A-Za-z0-9_-]+([ \t]+[^ \t#]|[?:]))",
        ]
        .map(|pattern| serde_json::json!({ "type": "string", "pattern": pattern })),
    );
    union_schema_list(readings)
}

pub(super) fn stringified_plain_scalar_provider_preimage(schema: Value) -> Value {
    if let Some(readings) = collection_text_readings(&schema) {
        return readings;
    }
    let preserves_plain_string = schema_covers_strict_plain_scalar_string(&schema);
    let scalar_preimage = plain_scalar_provider_preimage(schema);
    if preserves_plain_string {
        union_schema_list(vec![scalar_preimage, type_schema("object")])
    } else {
        scalar_preimage
    }
}

fn plain_scalar_provider_preimage_with(
    schema: Value,
    parent_type: Option<JsonSchemaType>,
    numeric_text: &mut NumericText,
) -> Value {
    let Some(object) = schema.as_object() else {
        return schema;
    };
    let effective_type = schema_type(&schema)
        .and_then(JsonSchemaType::from_name)
        .or(parent_type);
    if let Some(types) = object.get("type").and_then(Value::as_array) {
        let mut variants = Vec::new();
        for schema_type in types.iter().filter_map(Value::as_str) {
            let mut variant = object.clone();
            variant.insert("type".to_string(), Value::String(schema_type.to_string()));
            variants.push(plain_scalar_provider_preimage_with(
                Value::Object(variant),
                effective_type,
                numeric_text,
            ));
        }
        return union_schema_list(variants);
    }
    if matches!(
        effective_type,
        Some(JsonSchemaType::Integer | JsonSchemaType::Number)
    ) && [
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
    ]
    .iter()
    .any(|keyword| object.contains_key(*keyword))
    {
        // A numeric bound applies after parsing, never to the spelling of the number.
        *numeric_text = NumericText::Unrestricted;
        return schema;
    }
    for keyword in ["anyOf", "oneOf"] {
        if let Some(variants) = object.get(keyword).and_then(Value::as_array) {
            let projected = variants
                .iter()
                .map(|variant| {
                    plain_scalar_provider_preimage_with(
                        variant.clone(),
                        effective_type,
                        numeric_text,
                    )
                })
                .collect();
            let mut transformed = object.clone();
            transformed.insert(keyword.to_string(), Value::Array(projected));
            return Value::Object(transformed);
        }
    }

    if let NumericText::Readings(readings) = numeric_text {
        match effective_type {
            Some(JsonSchemaType::Integer) => {
                readings.push(numeric_reading(&schema, POSSIBLE_INTEGER));
            }
            Some(JsonSchemaType::Number) => {
                readings.push(numeric_reading(&schema, POSSIBLE_NUMBER));
            }
            _ => {}
        }
    }
    match schema_type(&schema) {
        Some("boolean") => scalar_boolean_preimage(schema),
        Some("string") => scalar_plain_string_preimage(schema),
        Some("null") => scalar_null_preimage(schema),
        _ => schema,
    }
}

/// Text that is one complete quoted scalar, alone or before a comment: the quotes keep every
/// indicator inside them from being read. go-yaml ends the scalar at the closing quote, so the
/// comment needs no blank before it.
const QUOTED_SCALAR_PATTERN: &str = concat!(
    r#"^[ \t]*("([^"\\]|\\([0abtnvfre "'\\N_LP\t]|x[0-9a-fA-F]{2}|"#,
    r"u([0-9abcefA-CEF][0-9a-fA-F]|[dD][0-7])[0-9a-fA-F]{2}|U00(0[0-9a-fA-F]|10)[0-9a-fA-F]{4}))*",
    r#""|'([^']|'')*')[ \t]*(#.*)?$"#
);

/// The exclusions that keep a text one scalar where it is the whole value of a block mapping entry
/// or sequence item. A text that opens its own quotes has to close them and end there; one that
/// never closes them is refused only for a colon, because a later text can close it.
pub(crate) fn plain_scalar_structural_exclusions() -> Vec<Value> {
    vec![
        serde_json::json!({ "not": { "pattern": r"^[ \t]*[!&*#{}\[\],|>@`%]" } }),
        serde_json::json!({ "not": { "pattern": r"^[ \t]*[-?:]([ \t]|$)" } }),
        // A colon opens a mapping, unless a comment has begun before it.
        serde_json::json!({ "anyOf": [
            { "not": { "pattern": r#"^[ \t]*("([^"\\]|\\.)*"|'[^']*')|:[ \t]|:$"# } },
            { "pattern": r#"^[ \t]*([^:"' \t]|:[^ \t])([^:]|:[^ \t])*[ \t]#"# },
            { "pattern": QUOTED_SCALAR_PATTERN },
        ] }),
        serde_json::json!({ "not": { "pattern": r"[\x00-\x08\x0a-\x1f\x7f]" } }),
    ]
}

pub(crate) fn strict_plain_scalar_string_schema() -> Value {
    let mut exclusions = plain_scalar_structural_exclusions();
    exclusions.push(serde_json::json!({
        "not": { "pattern": PLAIN_SCALAR_NULL_TOKEN_PATTERN }
    }));
    exclusions.push(serde_json::json!({
        "not": { "pattern": PLAIN_SCALAR_BOOL_TOKEN_PATTERN }
    }));
    exclusions.push(serde_json::json!({
        "not": { "pattern": PLAIN_SCALAR_DECIMAL_NUMBER_TOKEN_PATTERN }
    }));
    exclusions.push(serde_json::json!({
        "not": { "pattern": PLAIN_SCALAR_INTEGER_SLOT_TOKEN_PATTERN }
    }));
    exclusions.push(serde_json::json!({
        "not": { "pattern": PLAIN_SCALAR_SPECIAL_FLOAT_TOKEN_PATTERN }
    }));
    serde_json::json!({
        "type": "string",
        "allOf": exclusions,
    })
}

pub(crate) fn schema_covers_strict_plain_scalar_string(schema: &Value) -> bool {
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        return variants
            .iter()
            .any(schema_covers_strict_plain_scalar_string);
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        let covering = variants
            .iter()
            .enumerate()
            .filter_map(|(index, variant)| {
                schema_covers_strict_plain_scalar_string(variant).then_some(index)
            })
            .collect::<Vec<_>>();
        let [covering_index] = covering.as_slice() else {
            return false;
        };
        return variants.iter().enumerate().all(|(index, variant)| {
            index == *covering_index || schema_rejects_strict_plain_scalar_string(variant)
        });
    }

    let Some(object) = schema.as_object() else {
        return false;
    };
    if schema_type(schema) != Some("string")
        || !object
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "allOf") || is_annotation_keyword(key))
    {
        return false;
    }
    let Some(candidate_exclusions) = object.get("allOf").and_then(Value::as_array) else {
        return true;
    };
    let strict = strict_plain_scalar_string_schema();
    let Some(strict_exclusions) = strict.get("allOf").and_then(Value::as_array) else {
        return false;
    };
    candidate_exclusions
        .iter()
        .all(|exclusion| strict_exclusions.contains(exclusion))
}

pub(super) fn schema_rejects_strict_plain_scalar_string(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    let Some(schema_type) = object.get("type") else {
        return false;
    };
    match schema_type {
        Value::String(schema_type) => schema_type != "string",
        Value::Array(schema_types) => !schema_types
            .iter()
            .any(|schema_type| schema_type.as_str() == Some("string")),
        _ => false,
    }
}

fn listed_values(schema: &Value) -> Option<&[Value]> {
    schema
        .get("enum")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .or_else(|| schema.get("const").map(std::slice::from_ref))
}

fn numeric_reading(schema: &Value, pattern: &str) -> Value {
    let Some(listed) = listed_values(schema) else {
        return serde_json::json!({"type": "string", "pattern": pattern});
    };
    // A canonical decimal with at most 15 significant digits round-trips through float64.
    // Other spellings may name a listed value after base conversion or rounding.
    let allowed: std::collections::BTreeSet<_> = listed
        .iter()
        .filter_map(Value::as_f64)
        .map(|n| {
            if n == 0.0 {
                "0".to_owned()
            } else {
                n.to_string()
            }
        })
        .collect();
    if allowed.is_empty() {
        return Value::Bool(false);
    }
    serde_json::json!({
        "type": "string", "pattern": pattern,
        "not": {
            "maxLength": 15,
            "pattern": r"^(0|-?[1-9][0-9]*|-?(0|[1-9][0-9]*)\.[0-9]*[1-9])$",
            "not": {"enum": allowed}
        }
    })
}

/// Texts with quotes, white space or a comment around a scalar that may meet a string demand: the
/// demand reads the scalar, and only listed spellings can be found inside the text. A numeric
/// escape in double quotes can spell any character.
fn surrounded_scalar_pattern(demand: &Value) -> String {
    match listed_values(demand) {
        Some(values) => format!(
            r#"^[ \t]*(["']?({})(["' \t][ \t]*(#.*)?)?$|"[^"]*\\[xuU])"#,
            values
                .iter()
                .filter_map(Value::as_str)
                .map(helm_schema_core::escape_regex_literal)
                .collect::<Vec<_>>()
                .join("|")
        ),
        None => r#"^[ \t"']|[ \t]$|[ \t]#"#.to_string(),
    }
}

fn scalar_plain_string_preimage(schema: Value) -> Value {
    let unconstrained_string = schema.as_object().is_some_and(|object| {
        [
            "const",
            "enum",
            "format",
            "maxLength",
            "minLength",
            "pattern",
        ]
        .iter()
        .all(|keyword| !object.contains_key(*keyword))
    });
    let lexical_domain = strict_plain_scalar_string_schema();
    let empty_block_scalar =
        serde_json::json!({ "type": "string", "pattern": BLOCK_SCALAR_HEADER_PATTERN });
    if !unconstrained_string {
        let surrounded = serde_json::json!({
            "allOf": [lexical_domain, { "pattern": surrounded_scalar_pattern(&schema) }]
        });
        return union_schema_list(vec![
            merge_schema_list(vec![schema, lexical_domain]),
            surrounded,
            empty_block_scalar,
        ]);
    }

    // Go prints a mapping as `map[k:v]`, a plain token unless a text inside breaks it. Which texts
    // do depends on the order of the keys and on every text before, so no mapping is refused.
    union_schema_list(vec![
        merge_schema_list(vec![schema, lexical_domain]),
        empty_block_scalar,
        type_schema("object"),
    ])
}

pub(super) fn scalar_null_preimage(schema: Value) -> Value {
    let rendered_null_string = serde_json::json!({
        "anyOf": [
            {
                "type": "string",
                "pattern": PLAIN_SCALAR_NULL_TOKEN_PATTERN
            },
            {
                "type": "string",
                "pattern": "^[ \\t]*&[A-Za-z0-9_-]+([ \\t]+(#.*)?)?$"
            },
        ]
    });
    union_schema_list(vec![schema, rendered_null_string])
}

pub(super) fn scalar_boolean_preimage(schema: Value) -> Value {
    let Some(object) = schema.as_object() else {
        return schema;
    };
    let string_schema = scalar_string_preimage(object, PLAIN_SCALAR_BOOL_TOKEN_PATTERN);
    union_schema_list(vec![schema, string_schema])
}

pub(super) fn scalar_string_preimage(
    object: &serde_json::Map<String, Value>,
    pattern: &str,
) -> Value {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("string".to_string()));
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        schema.insert(
            "enum".to_string(),
            Value::Array(
                values
                    .iter()
                    .map(Value::to_string)
                    .map(Value::String)
                    .collect(),
            ),
        );
    } else if let Some(value) = object.get("const") {
        schema.insert("const".to_string(), Value::String(value.to_string()));
    } else {
        schema.insert("pattern".to_string(), Value::String(pattern.to_string()));
    }
    Value::Object(schema)
}

pub(crate) fn helm_falsy_schema() -> Value {
    SchemaNode::not(SchemaNode::reference(
        helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(HELM_TRUTHY_DEFINITION_NAME),
    ))
    .into_value()
}

/// The pullback of a destination demand through `toYaml`: the demand holds of the value only
/// where the serialization is contained, so a value outside the contained domain is accepted.
pub(crate) fn serialized_yaml_provider_preimage(schema: Value) -> Value {
    if super::is_empty_schema(&schema) || schema == Value::Bool(true) {
        return Value::Bool(true);
    }
    let uncontained = serde_json::json!({
        "not": {
            "$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS
                .reference(CONTAINED_DEFINITION_NAME),
        },
    });
    if schema == Value::Bool(false) {
        return uncontained;
    }
    Value::Object(serde_json::Map::from_iter([(
        "anyOf".to_owned(),
        Value::Array(vec![uncontained, schema]),
    )]))
}

pub(crate) const CONTAINED_DEFINITION_NAME: &str = "helm-yaml-contained";

pub(crate) const NO_TEMPLATE_ACTIONS_DEFINITION_NAME: &str = "helm-no-template-actions";
pub(crate) const JSON_STRINGS_ON_ONE_LINE_DEFINITION_NAME: &str = "helm-json-strings-on-one-line";
pub(crate) const YAML_FLOW_STABLE_DEFINITION_NAME: &str = "helm-yaml-flow-stable";

/// [`helm_schema_core::ValuePattern::Contained`] as a recursive definition.
fn contained_serialized_schema() -> Value {
    let forbidden = helm_schema_core::ValuePattern::CONTAINED_FORBIDDEN_CHARACTERS;
    let block_indent = helm_schema_core::ValuePattern::CONTAINED_EXPLICIT_BLOCK_INDENT_PATTERN;
    let value_pattern = format!("<no value>|{forbidden}|{block_indent}");
    let key_pattern = format!("^<<$|{value_pattern}");
    let reference =
        helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(CONTAINED_DEFINITION_NAME);
    serde_json::json!({"anyOf": [
        {"type": ["null", "boolean", "number"]},
        {"type": "string", "not": {"pattern": value_pattern}},
        {"type": "array", "items": {"$ref": reference}},
        {
            "type": "object",
            "propertyNames": {
                "maxLength": helm_schema_core::ValuePattern::CONTAINED_KEY_MAX_CHARACTERS,
                "not": {"pattern": key_pattern}
            },
            "additionalProperties": {"$ref": reference}
        }
    ]})
}

/// [`helm_schema_core::ValuePattern::YamlFlowStable`] as a recursive definition.
fn yaml_flow_stable_serialized_schema() -> Value {
    let pattern = helm_schema_core::ValuePattern::YAML_FLOW_UNSTABLE_STRING_PATTERN;
    let reference = helm_schema_json_schema_walk::GENERATED_DEFINITIONS
        .reference(YAML_FLOW_STABLE_DEFINITION_NAME);
    serde_json::json!({"anyOf": [
        {"type": ["null", "boolean", "number"]},
        {"type": "string", "not": {"pattern": pattern}},
        {"type": "array", "items": {"$ref": reference}},
        {
            "type": "object",
            "propertyNames": {
                "maxLength": helm_schema_core::ValuePattern::YAML_FLOW_STABLE_KEY_MAX_CHARACTERS,
                "not": {"pattern": pattern}
            },
            "additionalProperties": {"$ref": reference}
        }
    ]})
}

fn recursive_serialized_strings(
    name: &str,
    mut constraint: serde_json::Map<String, Value>,
) -> Value {
    let reference = helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(name);
    let property_names = Value::Object(constraint.clone());
    constraint.insert("type".to_owned(), serde_json::json!("string"));
    let string = Value::Object(constraint);
    serde_json::json!({"anyOf": [
        {"type": ["null", "boolean", "number"]},
        string,
        {"type": "array", "items": {"$ref": reference}},
        {"type": "object", "propertyNames": property_names, "additionalProperties": {"$ref": reference}}
    ]})
}

pub(crate) fn references_serialized_schema(schema: &Value, name: &str) -> bool {
    let is_plain_name = name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if is_plain_name {
        return references_plain_definition_name(schema, name);
    }
    let target = helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(name);
    references_definition_target(schema, &target)
}

fn references_plain_definition_name(schema: &Value, name: &str) -> bool {
    if let Some(object) = schema.as_object() {
        if object.len() == 1
            && let Some((key, val)) = object.iter().next()
            && key == "$ref"
        {
            return val
                .as_str()
                .and_then(|reference| reference.strip_prefix("#/definitions/"))
                == Some(name);
        }
        if object
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix("#/definitions/"))
            == Some(name)
        {
            return true;
        }
    }
    let mut found = false;
    helm_schema_json_schema_walk::visit_subschemas(
        schema,
        helm_schema_json_schema_walk::ReferenceSiblings::Visit,
        &mut |child| {
            if !found {
                found = references_plain_definition_name(child, name);
            }
        },
    );
    found
}

fn references_definition_target(schema: &Value, target: &str) -> bool {
    if schema.get("$ref").and_then(Value::as_str) == Some(target) {
        return true;
    }
    let mut found = false;
    helm_schema_json_schema_walk::visit_subschemas(
        schema,
        helm_schema_json_schema_walk::ReferenceSiblings::Visit,
        &mut |child| {
            if !found {
                found = references_definition_target(child, target);
            }
        },
    );
    found
}

pub(crate) fn serialized_definition_bodies() -> std::collections::BTreeMap<String, Value> {
    let forbidden_pattern = |name, pattern| {
        recursive_serialized_strings(
            name,
            serde_json::Map::from_iter([(
                "not".to_owned(),
                serde_json::json!({"pattern": pattern}),
            )]),
        )
    };
    [
        (CONTAINED_DEFINITION_NAME, contained_serialized_schema()),
        (
            JSON_STRINGS_ON_ONE_LINE_DEFINITION_NAME,
            forbidden_pattern(
                JSON_STRINGS_ON_ONE_LINE_DEFINITION_NAME,
                helm_schema_core::ValuePattern::JSON_UNESCAPED_LINE_BREAK,
            ),
        ),
        (
            YAML_FLOW_STABLE_DEFINITION_NAME,
            yaml_flow_stable_serialized_schema(),
        ),
        (
            NO_TEMPLATE_ACTIONS_DEFINITION_NAME,
            forbidden_pattern(NO_TEMPLATE_ACTIONS_DEFINITION_NAME, "\\{\\{"),
        ),
    ]
    .into_iter()
    .map(|(name, schema)| (name.to_owned(), schema))
    .collect()
}

pub(crate) fn serialized_definitions<'a>(
    schemas: impl IntoIterator<Item = &'a Value>,
) -> std::collections::BTreeMap<String, Value> {
    let mut available = serialized_definition_bodies();
    let mut definitions = std::collections::BTreeMap::new();
    let prefix = format!(
        "#/{}/",
        helm_schema_json_schema_walk::GENERATED_DEFINITIONS.as_str()
    );
    for schema in schemas {
        collect_serialized_definitions(schema, &prefix, &mut available, &mut definitions);
        if available.is_empty() {
            break;
        }
    }
    definitions
}

fn collect_serialized_definitions(
    schema: &Value,
    prefix: &str,
    available: &mut std::collections::BTreeMap<String, Value>,
    definitions: &mut std::collections::BTreeMap<String, Value>,
) {
    if available.is_empty() {
        return;
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
        && let Some(name) = reference.strip_prefix(prefix)
        && let Some((key, body)) = available.remove_entry(name)
    {
        definitions.insert(key, body);
        if available.is_empty() {
            return;
        }
    }
    helm_schema_json_schema_walk::visit_subschemas(
        schema,
        helm_schema_json_schema_walk::ReferenceSiblings::Visit,
        &mut |child| {
            if !available.is_empty() {
                collect_serialized_definitions(child, prefix, available, definitions);
            }
        },
    );
}
