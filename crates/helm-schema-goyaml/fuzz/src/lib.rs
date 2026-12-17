//! Fuzz properties for helm-schema-goyaml, the port of Helm's pinned go-yaml reader.
//!
//! The fuzz targets in `fuzz_targets/` and the corpus export share these checks, so a corpus
//! input means the same thing in the inner loop and in the Go replay.

pub mod cases;
pub mod checks;
pub mod run;
pub mod structured;
