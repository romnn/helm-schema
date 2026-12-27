//! Final JSON Schema output pipeline.
//!
//! Everything in this module runs after chart analysis and schema inference.
//! These transforms are output policy only; they must not feed information
//! back into template interpretation.

mod annotation;
mod descriptions;
mod format;
mod options;
mod overrides;
mod reachability;
mod transforms;

pub(crate) use annotation::FinalOutputPolicy;
pub use format::{
    DefaultSchemaOutput, FinalOutputMetrics, HELM_MAX_CHART_FILE_BYTES,
    serialize_default_schema_json, serialize_reversible_schema_json, write_schema_json,
    write_schema_json_without_metrics,
};
pub use options::{
    EmitRequest, JsonOutputFormat, OutputPipelineOptions, PolicyInputOptions, ReferencePolicy,
};
pub(crate) use overrides::{PreparedEmitRequest, load_emit_request, prepare_emit_request};
pub(crate) use transforms::apply_schema_output_pipeline;
