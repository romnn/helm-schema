#![no_main]

//! Differential: the whole input, byte partitions, character steps and string partitions must
//! report identical tokens, events, errors, ends and final merge keys.
//!
//! The first 8 bytes seed the partitions; the rest is the YAML input.

use helm_schema_goyaml_fuzz::cases::ChunkCase;
use helm_schema_goyaml_fuzz::checks::check_chunks;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| check_chunks(ChunkCase::decode(data)));
