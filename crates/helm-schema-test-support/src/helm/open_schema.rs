//! Kubernetes schemas written by hand for tests of the judge.

use std::fs;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_json_schema_walk::{ReferenceSiblings, visit_subschemas_mut};
use helm_schema_k8s::cache::{CACHE_LAYOUT_VERSION, LAYOUT_MARKER_FILENAME, k8s_cache_path};
use serde_json::Value;

use super::adjudication::KUBERNETES_RELEASE;

/// Writes `schema` into the bundle at `cache` as the document `filename` of [`KUBERNETES_RELEASE`].
///
/// A published document declares every field of its type, so its objects are read as closed. One
/// written for a test declares only the fields the test is about. It is written with every such
/// object open, except where the schema itself decides about further fields.
///
/// # Errors
///
/// Returns an error when the bundle cannot be written.
pub fn write_open_schema(cache: &Path, filename: &str, schema: &Value) -> eyre::Result<()> {
    let mut schema = schema.clone();
    open_objects(&mut schema);
    fs::write(
        cache.join(LAYOUT_MARKER_FILENAME),
        CACHE_LAYOUT_VERSION.to_string(),
    )?;
    let path = k8s_cache_path(
        cache,
        helm_schema_k8s::default_source_id(),
        KUBERNETES_RELEASE,
        filename,
    );
    fs::create_dir_all(path.parent().ok_or_eyre("schema has no parent")?)?;
    fs::write(path, serde_json::to_vec(&schema)?)?;
    Ok(())
}

fn open_objects(schema: &mut Value) {
    if let Some(schema) = schema.as_object_mut()
        && schema.contains_key("properties")
    {
        schema
            .entry("additionalProperties")
            .or_insert(Value::Bool(true));
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut open_objects);
}
