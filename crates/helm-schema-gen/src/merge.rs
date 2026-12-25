use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::schema_model::{empty_schema, is_annotation_keyword, is_empty_schema, schema_type};

pub(crate) fn merge_schema_list(schemas: Vec<Value>) -> Value {
    let mut it = dedup_schemas(schemas).into_iter();
    let Some(first) = it.next() else {
        return empty_schema();
    };
    it.fold(first, merge_two_schemas)
}

/// Intersects constraints from sinks that all observe the same value.
///
/// This is deliberately separate from [`merge_schema_list`]: evidence merge
/// preserves alternatives, while simultaneous sinks must not admit a value
/// rejected by any one sink.
pub(crate) fn intersect_schema_list(schemas: Vec<Value>) -> Value {
    let schemas = dedup_validation_equivalent_schemas(
        schemas
            .into_iter()
            .filter(|schema| !is_empty_schema(schema))
            .collect(),
    );
    let mut schemas = drop_redundant_type_schemas(schemas);
    match schemas.len() {
        0 => empty_schema(),
        1 => schemas.pop().unwrap_or_else(empty_schema),
        _ => {
            sort_schemas_by_canonical_json(&mut schemas);
            serde_json::json!({ "allOf": schemas })
        }
    }
}

fn dedup_validation_equivalent_schemas(mut schemas: Vec<Value>) -> Vec<Value> {
    if schemas.len() < 2 {
        return schemas;
    }

    sort_schemas_by_canonical_json(&mut schemas);
    let mut fingerprints = BTreeSet::new();
    schemas.retain(|schema| {
        let mut validation_schema = schema.clone();
        strip_validation_annotations(&mut validation_schema);
        fingerprints.insert(helm_schema_json_schema_walk::canonical_json_string(
            &validation_schema,
        ))
    });
    schemas
}

fn drop_redundant_type_schemas(schemas: Vec<Value>) -> Vec<Value> {
    if schemas.len() < 2 {
        return schemas;
    }
    let keep = schemas
        .iter()
        .enumerate()
        .map(|(index, schema)| {
            let Some(schema_type) = validation_only_type(schema) else {
                return true;
            };
            !schemas.iter().enumerate().any(|(other_index, other)| {
                index != other_index && schema_only_allows_type(other, schema_type)
            })
        })
        .collect::<Vec<_>>();
    schemas
        .into_iter()
        .zip(keep)
        .filter_map(|(schema, keep)| keep.then_some(schema))
        .collect()
}

fn validation_only_type(schema: &Value) -> Option<&str> {
    let object = schema.as_object()?;
    let mut type_value = None;
    for (key, value) in object {
        if is_annotation_keyword(key) {
            continue;
        }
        if key == "type" && type_value.is_none() {
            type_value = Some(value.as_str()?);
        } else {
            return None;
        }
    }
    type_value
}

fn strip_validation_annotations(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut() {
        object.retain(|key, _| !is_annotation_keyword(key));
    }
    helm_schema_json_schema_walk::visit_subschemas_mut(
        schema,
        helm_schema_json_schema_walk::ReferenceSiblings::Skip,
        &mut |subschema| {
            strip_validation_annotations(subschema);
        },
    );
}

pub(crate) fn union_schema_list(mut schemas: Vec<Value>) -> Value {
    match schemas.len() {
        0 => return empty_schema(),
        1 => return schemas.pop().unwrap_or_else(empty_schema),
        _ => {}
    }

    let mut out: Vec<Value> = Vec::new();
    for schema in schemas {
        out.extend(flatten_union_variants(schema));
    }
    if out.iter().any(|schema| !is_empty_schema(schema)) {
        out.retain(|schema| !is_empty_schema(schema));
    }
    deduped_sorted_any_of(out)
}

pub(crate) fn merge_two_schemas(a: Value, b: Value) -> Value {
    if a == b {
        return a;
    }

    if is_empty_schema(&a) {
        return b;
    }
    if is_empty_schema(&b) {
        return a;
    }
    // Documented members are no alternative to a demand: a document must not escape the demand by
    // having the members `values.yaml` lists.
    if is_property_slots(&a) {
        return document_members(b, &a);
    }
    if is_property_slots(&b) {
        return document_members(a, &b);
    }

    if declared_type_is_redundant(&a, &b) {
        return a;
    }
    if declared_type_is_redundant(&b, &a) {
        return b;
    }

    if union_contains_schema(&a, &b) {
        return a;
    }
    if union_contains_schema(&b, &a) {
        return b;
    }

    if let Some(merged) = try_merge_nullable_scalar_schema(&a, &b) {
        return merged;
    }

    if let Some(merged) = try_merge_compatible(&a, &b) {
        return merged;
    }

    let mut out: Vec<Value> = Vec::new();
    out.extend(flatten_union_variants(a));
    out.extend(flatten_union_variants(b));
    deduped_sorted_any_of(collapse_compatible_variants(out))
}

fn declared_type_is_redundant(schema: &Value, declared: &Value) -> bool {
    let Some(declared) = declared.as_object() else {
        return false;
    };
    if declared.len() != 1 {
        return false;
    }
    let Some(declared_type) = declared.get("type").and_then(Value::as_str) else {
        return false;
    };
    union_variants(schema).is_some() && schema_only_allows_type(schema, declared_type)
}

fn schema_only_allows_type(schema: &Value, expected_type: &str) -> bool {
    if let Some(schema_type) = schema_type(schema) {
        return schema_type == expected_type;
    }
    if let Some(types) = schema.get("type").and_then(Value::as_array) {
        return !types.is_empty()
            && types
                .iter()
                .all(|schema_type| schema_type.as_str() == Some(expected_type));
    }
    union_variants(schema).is_some_and(|variants| {
        !variants.is_empty()
            && variants
                .iter()
                .all(|variant| schema_only_allows_type(variant, expected_type))
    })
}

fn deduped_sorted_any_of(variants: Vec<Value>) -> Value {
    let mut variants = dedup_schemas(variants);
    match variants.len() {
        0 => empty_schema(),
        1 => variants.pop().unwrap_or_else(empty_schema),
        _ => {
            sort_schemas_by_canonical_json(&mut variants);
            let mut object = Map::new();
            object.insert("anyOf".to_string(), Value::Array(variants));
            Value::Object(object)
        }
    }
}

fn sort_schemas_by_canonical_json(schemas: &mut Vec<Value>) {
    if schemas.len() < 2 {
        return;
    }
    let mut keyed = std::mem::take(schemas)
        .into_iter()
        .map(|schema| {
            let key = helm_schema_json_schema_walk::canonical_json_string(&schema);
            (key, schema)
        })
        .collect::<Vec<_>>();
    keyed.sort_by(|(left, _), (right, _)| left.cmp(right));
    schemas.extend(keyed.into_iter().map(|(_, schema)| schema));
}

fn flatten_union_variants(v: Value) -> Vec<Value> {
    let Value::Object(mut obj) = v else {
        return vec![v];
    };
    if matches!(obj.get("anyOf"), Some(Value::Array(_)))
        && let Some(Value::Array(arr)) = obj.remove("anyOf")
    {
        return arr;
    }
    if let Some(types) = obj.get("type").and_then(Value::as_array)
        && types.iter().any(Value::is_string)
        && let Some(Value::Array(types)) = obj.remove("type")
    {
        let mut variants = Vec::with_capacity(types.len());
        for ty in types {
            let Some(ty) = ty.as_str() else {
                continue;
            };
            let mut variant = if ty == "null" {
                Map::new()
            } else {
                obj.clone()
            };
            variant.insert("type".to_string(), Value::String(ty.to_string()));
            variants.push(Value::Object(variant));
        }
        return variants;
    }
    vec![Value::Object(obj)]
}

fn union_contains_schema(union: &Value, candidate: &Value) -> bool {
    union_variants(union).is_some_and(|variants| {
        variants
            .iter()
            .any(|variant| variant == candidate || union_contains_schema(variant, candidate))
    })
}

fn union_variants(schema: &Value) -> Option<&Vec<Value>> {
    let object = schema.as_object()?;
    object
        .get("anyOf")
        .and_then(Value::as_array)
        .or_else(|| object.get("oneOf").and_then(Value::as_array))
}

fn try_merge_nullable_scalar_schema(a: &Value, b: &Value) -> Option<Value> {
    match (schema_type(a), schema_type(b)) {
        (Some("null"), Some(scalar_type)) => nullable_scalar_schema(b, scalar_type),
        (Some(scalar_type), Some("null")) => nullable_scalar_schema(a, scalar_type),
        _ => None,
    }
}

fn nullable_scalar_schema(schema: &Value, scalar_type: &str) -> Option<Value> {
    if !matches!(scalar_type, "boolean" | "integer" | "number" | "string") {
        return None;
    }

    let mut object = schema.as_object()?.clone();
    if object.contains_key("enum") || object.contains_key("const") {
        return None;
    }
    object.insert(
        "type".to_string(),
        Value::Array(vec![
            Value::String(scalar_type.to_string()),
            Value::String("null".to_string()),
        ]),
    );
    Some(Value::Object(object))
}

fn collapse_compatible_variants(variants: Vec<Value>) -> Vec<Value> {
    if variants.len() < 2 {
        return variants;
    }

    let mut out: Vec<Value> = Vec::new();
    'variants: for variant in variants {
        for existing in &mut out {
            if let Some(merged) = try_merge_compatible(existing, &variant) {
                *existing = merged;
                continue 'variants;
            }
        }
        out.push(variant);
    }
    out
}

fn dedup_schemas(schemas: Vec<Value>) -> Vec<Value> {
    if schemas.len() < 2 {
        return schemas;
    }

    let mut out = Vec::new();
    for schema in schemas {
        if out.iter().any(|existing| existing == &schema) {
            continue;
        }
        out.push(schema);
    }
    out
}

fn is_exact_empty_object_schema(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    schema_type(v) == Some("object") && obj.get("maxProperties").and_then(Value::as_u64) == Some(0)
}

/// The demand of `schema`, with the names of `slots` where it describes members at all.
fn document_members(schema: Value, slots: &Value) -> Value {
    let Some(Value::Object(mut documented)) = merge_untyped_member_carrier(&schema, slots) else {
        return schema;
    };
    if let Some(schema_type) = schema.get("type") {
        documented.insert("type".to_owned(), schema_type.clone());
    }
    Value::Object(documented)
}

/// Whether the schema only names members, at every depth, and demands nothing of the value
/// ([`crate::values_yaml::property_slots`]).
fn is_property_slots(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|members| {
                    members
                        .values()
                        .all(|member| is_empty_schema(member) || is_property_slots(member))
                })
    })
}

fn try_merge_compatible(a: &Value, b: &Value) -> Option<Value> {
    match (schema_type(a), schema_type(b)) {
        (None, Some("object")) | (Some("object"), None) => {
            return merge_untyped_member_carrier(a, b);
        }
        _ => {}
    }
    let ta = schema_type(a)?;
    let tb = schema_type(b)?;
    if ta != tb {
        return None;
    }

    match ta {
        "object" if is_exact_empty_object_schema(a) || is_exact_empty_object_schema(b) => None,
        "object" => merge_object_schemas(a, b),
        "array" => merge_array_schemas(a, b),
        _ => merge_scalar_like_schemas(a, b),
    }
}

/// Merge two member carriers for the same path when one of them declines to
/// type the host itself (`{properties: …}` with no `type`, which is what a
/// host whose object-ness is only claimed under a guard leaves behind).
///
/// They describe the SAME value, so their members conjoin; unioning them
/// instead lets a document satisfy one carrier and ignore every member the
/// other one types — one guarded leaf under a declared mapping would then
/// drop the declared typing of all its siblings. The merged carrier keeps
/// the WEAKER domain by staying untyped: re-stamping `type: object` would
/// reinstate exactly the unconditional claim the untyped side dropped.
fn merge_untyped_member_carrier(a: &Value, b: &Value) -> Option<Value> {
    fn as_object_carrier(value: &Value) -> Option<Value> {
        let object = value.as_object()?;
        if !object.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "properties" | "additionalProperties" | "patternProperties" | "required"
            )
        }) {
            return None;
        }
        if !object.contains_key("properties") && !object.contains_key("additionalProperties") {
            return None;
        }
        let mut object = object.clone();
        object.insert("type".to_string(), Value::String("object".to_string()));
        Some(Value::Object(object))
    }

    let merged = merge_object_schemas(&as_object_carrier(a)?, &as_object_carrier(b)?)?;
    let mut merged = merged.as_object()?.clone();
    merged.remove("type");
    Some(Value::Object(merged))
}

fn merge_array_schemas(a: &Value, b: &Value) -> Option<Value> {
    let mut out = a.as_object()?.clone();
    let bobj = b.as_object()?;

    match (out.get("items").cloned(), bobj.get("items").cloned()) {
        (Some(items_a), Some(items_b)) => {
            if !items_a.is_null() && !items_b.is_null() {
                out.insert("items".to_string(), merge_two_schemas(items_a, items_b));
            } else if items_a.is_null() {
                out.insert("items".to_string(), items_b);
            }
        }
        (None, Some(items_b)) => {
            out.insert("items".to_string(), items_b);
        }
        _ => {}
    }

    for (k, bv) in bobj {
        if k == "type" || k == "items" {
            continue;
        }
        match out.get(k) {
            None => {
                out.insert(k.clone(), bv.clone());
            }
            Some(av) if av == bv => {}
            _ => {
                return None;
            }
        }
    }

    out.insert("type".to_string(), Value::String("array".to_string()));
    // No `items` stamp when neither side had an opinion: `items: null` is
    // not a schema, and the null-tolerant arms above already treat an
    // absent `items` as no opinion.
    Some(Value::Object(out))
}

fn merge_scalar_like_schemas(a: &Value, b: &Value) -> Option<Value> {
    let mut out = a.as_object()?.clone();
    let bobj = b.as_object()?;
    let is_string_type = out.get("type").and_then(Value::as_str) == Some("string");

    match (
        out.get("enum").and_then(|v| v.as_array()).cloned(),
        bobj.get("enum").and_then(|v| v.as_array()).cloned(),
    ) {
        (Some(ae), Some(be)) => {
            let mut inter: Vec<Value> = ae.into_iter().filter(|v| be.contains(v)).collect();
            inter.sort_by_key(std::string::ToString::to_string);
            inter.dedup();
            if inter.is_empty() {
                return None;
            }
            out.insert("enum".to_string(), Value::Array(inter));
        }
        (None, Some(be)) => {
            out.insert("enum".to_string(), Value::Array(be));
        }
        _ => {}
    }

    for (k, bv) in bobj {
        if k == "type" || k == "enum" {
            continue;
        }
        match out.get(k) {
            None => {
                out.insert(k.clone(), bv.clone());
            }
            Some(av) if av == bv => {}
            Some(_) if is_string_type => {
                out.remove(k);
            }
            Some(_) if is_annotation_keyword(k) => {
                out.remove(k);
            }
            _ => {
                return None;
            }
        }
    }

    if let Some(values) = out.get("enum").and_then(Value::as_array)
        && !values
            .iter()
            .all(|value| enum_value_satisfies_scalar_schema(value, &out))
    {
        return None;
    }

    Some(Value::Object(out))
}

fn enum_value_satisfies_scalar_schema(value: &Value, schema: &Map<String, Value>) -> bool {
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            let Some(value) = value.as_str() else {
                return false;
            };
            let len = value.chars().count() as u64;
            if schema
                .get("minLength")
                .and_then(Value::as_u64)
                .is_some_and(|min_length| len < min_length)
            {
                return false;
            }
            if schema
                .get("maxLength")
                .and_then(Value::as_u64)
                .is_some_and(|max_length| len > max_length)
            {
                return false;
            }
            !schema.contains_key("pattern")
        }
        Some("integer") => value.as_i64().is_some() || value.as_u64().is_some(),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => true,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "merging object keywords is clearer as one exhaustive, stateful operation"
)]
fn merge_object_schemas(a: &Value, b: &Value) -> Option<Value> {
    fn is_meaningful_schema(schema: &Value) -> bool {
        schema.as_object().is_some_and(|map| !map.is_empty())
    }

    fn has_meaningful_additional_properties(obj: &Map<String, Value>) -> bool {
        obj.get("additionalProperties")
            .is_some_and(is_meaningful_schema)
            || preserves_unknown_fields(obj)
    }

    fn preserves_unknown_fields(obj: &Map<String, Value>) -> bool {
        obj.get("x-kubernetes-preserve-unknown-fields")
            .and_then(Value::as_bool)
            == Some(true)
    }

    fn is_structured_object(obj: &Map<String, Value>) -> bool {
        obj.get("properties")
            .and_then(|v| v.as_object())
            .is_some_and(|m| !m.is_empty())
            || obj
                .get("patternProperties")
                .and_then(|v| v.as_object())
                .is_some_and(|m| !m.is_empty())
            || has_meaningful_additional_properties(obj)
            || obj
                .get("required")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            || obj
                .get("allOf")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
            // A sibling `anyOf` (a member-requirement alternation) is
            // structure: replacing the object with the other side would
            // silently drop the alternation.
            || obj
                .get("anyOf")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
    }

    let mut out = a.as_object()?.clone();
    let bobj = b.as_object()?;

    let a_structured = is_structured_object(&out);
    let b_structured = is_structured_object(bobj);
    if !a_structured && b_structured {
        return Some(Value::Object(bobj.clone()));
    }
    if !b_structured && a_structured {
        return Some(Value::Object(out));
    }

    let a_map_like = has_meaningful_additional_properties(&out);
    let b_map_like = has_meaningful_additional_properties(bobj);
    let a_preserves_unknown = preserves_unknown_fields(&out);
    let b_preserves_unknown = preserves_unknown_fields(bobj);

    match (
        out.get("additionalProperties").cloned(),
        bobj.get("additionalProperties").cloned(),
    ) {
        _ if a_preserves_unknown || b_preserves_unknown => {
            out.remove("additionalProperties");
        }
        (Some(ap_a), Some(ap_b)) if a_map_like && b_map_like => {
            out.insert(
                "additionalProperties".to_string(),
                merge_two_schemas(ap_a, ap_b),
            );
        }
        // A typed `additionalProperties` is a real openness claim — unknown
        // keys exist and have that shape — so it outranks the closed side.
        // The EMPTY schema is not: `additionalProperties: {}` is the
        // documented no-opinion stamp
        // ([`crate::path_schema::stamp_explicit_map_openness`]), and a
        // no-opinion side must never re-open a closed contract (a chart's
        // declared `resources: {limits: …}` default must not erase the
        // provider's strict ResourceRequirements closure).
        (Some(Value::Bool(false)), Some(ap_b)) if is_meaningful_schema(&ap_b) => {
            out.insert("additionalProperties".to_string(), ap_b);
        }
        (Some(ap_a), Some(Value::Bool(false))) if is_meaningful_schema(&ap_a) => {
            out.insert("additionalProperties".to_string(), ap_a);
        }
        (Some(Value::Bool(false)), _) | (_, Some(Value::Bool(false))) => {
            out.insert("additionalProperties".to_string(), Value::Bool(false));
        }
        (Some(Value::Bool(true)) | None, Some(ap_b)) => {
            out.insert("additionalProperties".to_string(), ap_b);
        }
        (Some(ap_a), Some(Value::Bool(true))) => {
            out.insert("additionalProperties".to_string(), ap_a);
        }
        (Some(ap_a), Some(ap_b)) => {
            out.insert(
                "additionalProperties".to_string(),
                merge_two_schemas(ap_a, ap_b),
            );
        }
        _ => {}
    }

    // Merge required lists by union.
    let mut required: Vec<String> = out
        .get("required")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(std::string::ToString::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Some(breq) = bobj.get("required").and_then(|v| v.as_array()) {
        for v in breq {
            if let Some(s) = v.as_str() {
                required.push(s.to_string());
            }
        }
    }
    required.sort();
    required.dedup();
    if !required.is_empty() {
        out.insert(
            "required".to_string(),
            Value::Array(required.into_iter().map(Value::String).collect()),
        );
    }

    out.insert(
        "properties".to_string(),
        Value::Object(merge_schema_maps(&out, bobj, "properties")),
    );

    let pattern_properties = merge_schema_maps(&out, bobj, "patternProperties");
    if !pattern_properties.is_empty() {
        out.insert(
            "patternProperties".to_string(),
            Value::Object(pattern_properties),
        );
    }

    let mut all_of = out
        .get("allOf")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(b_all_of) = bobj.get("allOf").and_then(Value::as_array) {
        all_of.extend(b_all_of.iter().cloned());
    }
    // A sibling `anyOf` is conjunctive with the object keywords (a
    // member-requirement alternation such as traefik's hostPath-or-type
    // local plugins): carry the other side's alternation instead of
    // silently dropping it, nesting under `allOf` when both sides
    // alternate.
    if let Some(b_any_of) = bobj.get("anyOf")
        && out.get("anyOf") != Some(b_any_of)
    {
        if out.contains_key("anyOf") {
            all_of.push(serde_json::json!({ "anyOf": b_any_of }));
        } else {
            out.insert("anyOf".to_string(), b_any_of.clone());
        }
    }
    all_of = dedup_schemas(all_of);
    if !all_of.is_empty() {
        out.insert("allOf".to_string(), Value::Array(all_of));
    }

    out.insert("type".to_string(), Value::String("object".to_string()));

    Some(Value::Object(out))
}

fn merge_schema_maps(
    left: &Map<String, Value>,
    right: &Map<String, Value>,
    key: &str,
) -> Map<String, Value> {
    let mut merged = left
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);
    let right_entries = right
        .get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);
    for (entry_key, right_value) in right_entries {
        match merged.remove(&entry_key) {
            None => {
                merged.insert(entry_key, right_value);
            }
            Some(left_value) => {
                merged.insert(entry_key, merge_two_schemas(left_value, right_value));
            }
        }
    }
    merged
}

#[cfg(test)]
#[path = "tests/merge.rs"]
mod tests;
