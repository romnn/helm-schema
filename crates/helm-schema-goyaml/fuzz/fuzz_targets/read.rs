#![no_main]

//! Any bytes: no panic, no hang, bounded memory, and every whole-input path agrees.

use helm_schema_goyaml_fuzz::checks::check_read;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| check_read(data));
