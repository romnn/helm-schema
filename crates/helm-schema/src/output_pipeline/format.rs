use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use serde_json::Value;

use crate::error::EngineResult;
use crate::output_pipeline::JsonOutputFormat;

pub use helm_schema_json_schema_minify::HELM_MAX_CHART_FILE_BYTES;

/// A complete default CLI document, choosing its layout by Helm before 4.3.0's chart-file limit.
#[derive(Debug)]
pub struct DefaultSchemaOutput {
    /// Serialized JSON, including the trailing newline.
    pub bytes: Vec<u8>,
    /// Whether oversized pretty output required compact JSON.
    pub compacted: bool,
    /// Whether the shortener changed any definition names.
    pub shortened: bool,
    /// Each short definition key's readable name; empty when shortening abstains.
    pub readable_names: BTreeMap<String, String>,
    /// Whether descriptions had to be removed to fit.
    pub omitted_descriptions: bool,
    /// Whether shared expressions replaced root definitions.
    pub shared: bool,
}

/// Serializes pretty JSON when it fits Helm before 4.3.0, otherwise compact JSON with short names when safe.
///
/// The limit includes the final newline and depends only on `schema`.
/// The complete document is prepared before callers open their output destination.
/// Oversized compact output is returned so callers can warn and still write it.
///
/// # Errors
///
/// Returns an error if JSON serialization fails.
pub fn serialize_default_schema_json(schema: &Value) -> EngineResult<DefaultSchemaOutput> {
    serialize(schema, helm_schema_json_schema_minify::compact_for_helm)
}

/// Chooses whitespace and short names while honoring explicit reference and minimization options.
///
/// # Errors
///
/// Returns an error if serialization fails.
pub fn serialize_reversible_schema_json(schema: &Value) -> EngineResult<DefaultSchemaOutput> {
    serialize(
        schema,
        helm_schema_json_schema_minify::shorten_definition_names,
    )
}

fn serialize(
    schema: &Value,
    compact: fn(&Value) -> helm_schema_json_schema_minify::ShortenedSchema,
) -> EngineResult<DefaultSchemaOutput> {
    let mut writer = BoundedVecWriter {
        bytes: Vec::new(),
        max_len: HELM_MAX_CHART_FILE_BYTES.saturating_sub(1),
        exceeded: false,
    };
    let pretty_result = serde_json::to_writer_pretty(&mut writer, schema);
    let compacted = if writer.exceeded {
        true
    } else {
        pretty_result?;
        false
    };
    if !compacted {
        writer.bytes.push(b'\n');
        return Ok(DefaultSchemaOutput {
            bytes: writer.bytes,
            compacted,
            shortened: false,
            readable_names: BTreeMap::new(),
            omitted_descriptions: false,
            shared: false,
        });
    }
    drop(writer);
    let output = compact(schema);
    let mut bytes = serde_json::to_vec(&output.schema)?;
    bytes.push(b'\n');
    Ok(DefaultSchemaOutput {
        bytes,
        compacted,
        shortened: output.shortened,
        readable_names: output.readable_names,
        omitted_descriptions: output.omitted_descriptions,
        shared: output.shared,
    })
}

struct BoundedVecWriter {
    bytes: Vec<u8>,
    max_len: usize,
    exceeded: bool,
}

impl Write for BoundedVecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(buf.len()) > self.max_len {
            self.exceeded = true;
            return Err(std::io::Error::other("pretty schema exceeds limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Measurements of the exact final document written for Helm to compile.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FinalOutputMetrics {
    /// Bytes written, including the trailing newline.
    pub serialized_bytes: usize,
    /// JSON object nodes in the final document.
    pub objects: usize,
    /// JSON Schema `if` nodes in the final document.
    pub condition_nodes: usize,
    /// Distinct serialized `if` payloads.
    pub unique_conditions: usize,
    /// Distinct serialized `then` payloads.
    pub unique_then_payloads: usize,
}

/// Serializes a schema in the requested JSON format and appends a newline.
///
/// # Errors
///
/// Returns an error when JSON serialization or writing to `out` fails.
#[tracing::instrument(skip_all, fields(format = ?format))]
pub fn write_schema_json(
    out: &mut impl Write,
    schema: &Value,
    format: JsonOutputFormat,
) -> EngineResult<FinalOutputMetrics> {
    let serialized_bytes = write_schema_json_without_metrics(out, schema, format)?;
    Ok(final_output_metrics(schema, serialized_bytes))
}

/// Serializes a schema without computing the other [`FinalOutputMetrics`];
/// returns the bytes written, including the trailing newline.
///
/// # Errors
///
/// Returns an error when JSON serialization or writing to `out` fails.
pub fn write_schema_json_without_metrics(
    out: &mut impl Write,
    schema: &Value,
    format: JsonOutputFormat,
) -> EngineResult<usize> {
    let mut bytes = match format {
        JsonOutputFormat::Pretty => serde_json::to_vec_pretty(schema)?,
        JsonOutputFormat::Compact => serde_json::to_vec(schema)?,
    };
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    Ok(bytes.len())
}

fn final_output_metrics(schema: &Value, serialized_bytes: usize) -> FinalOutputMetrics {
    fn visit(
        value: &Value,
        metrics: &mut FinalOutputMetrics,
        conditions: &mut BTreeSet<String>,
        then_payloads: &mut BTreeSet<String>,
    ) {
        match value {
            Value::Object(object) => {
                metrics.objects += 1;
                if let Some(condition) = object.get("if") {
                    metrics.condition_nodes += 1;
                    conditions.insert(helm_schema_json_schema_walk::canonical_json_string(
                        condition,
                    ));
                }
                if let Some(then_payload) = object.get("then") {
                    then_payloads.insert(helm_schema_json_schema_walk::canonical_json_string(
                        then_payload,
                    ));
                }
                for child in object.values() {
                    visit(child, metrics, conditions, then_payloads);
                }
            }
            Value::Array(items) => {
                for item in items {
                    visit(item, metrics, conditions, then_payloads);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }

    let mut metrics = FinalOutputMetrics {
        serialized_bytes,
        ..FinalOutputMetrics::default()
    };
    let mut conditions = BTreeSet::new();
    let mut then_payloads = BTreeSet::new();
    visit(schema, &mut metrics, &mut conditions, &mut then_payloads);
    metrics.unique_conditions = conditions.len();
    metrics.unique_then_payloads = then_payloads.len();
    metrics
}

#[cfg(test)]
#[path = "tests/format.rs"]
mod tests;
