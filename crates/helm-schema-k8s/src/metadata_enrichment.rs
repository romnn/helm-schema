use serde_json::{Map, Value, json};

pub(crate) fn enrich_root_metadata_schema(mut root: Value) -> Value {
    if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
        enrich_metadata_object(
            properties
                .entry("metadata")
                .or_insert_with(|| Value::Object(Map::new())),
        );
    }
    root
}

pub(crate) fn enriched_metadata_schema(root: &Value) -> Value {
    let mut metadata = root
        .get("properties")
        .and_then(|properties| properties.get("metadata"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    enrich_metadata_object(&mut metadata);
    metadata
}

fn enrich_metadata_object(metadata: &mut Value) {
    if !metadata.is_object() {
        *metadata = Value::Object(Map::new());
    }
    let Some(metadata) = metadata.as_object_mut() else {
        return;
    };
    metadata
        .entry("type")
        .or_insert_with(|| Value::String("object".to_string()));
    let properties = metadata.entry("properties").or_insert(Value::Null);
    if !properties.is_object() {
        *properties = Value::Object(Map::new());
    }
    let Some(properties) = properties.as_object_mut() else {
        return;
    };
    for (name, schema) in object_meta() {
        match properties.get_mut(name) {
            Some(existing) if !is_weak_metadata_leaf(existing) => {}
            Some(existing) => *existing = schema,
            None => {
                properties.insert(name.to_string(), schema);
            }
        }
    }
}

/// The members of `ObjectMeta`. The server reads null there as a field nobody set, and only the
/// name has to be set.
fn object_meta() -> [(&'static str, Value); 4] {
    let text = json!({ "type": ["string", "null"] });
    let texts = json!({ "type": ["object", "null"], "additionalProperties": text });
    [
        ("name", json!({ "type": "string" })),
        ("namespace", text),
        ("labels", texts.clone()),
        ("annotations", texts),
    ]
}

fn is_weak_metadata_leaf(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if obj.is_empty() {
        return true;
    }

    let has_properties = obj
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|map| !map.is_empty());
    if has_properties {
        return false;
    }

    obj.get("additionalProperties")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
}
