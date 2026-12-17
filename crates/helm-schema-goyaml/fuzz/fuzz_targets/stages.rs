#![no_main]

//! Helm's manifest splitter, Sprig's indent/nindent/trim/quote and `<no value>` removal against
//! their Go definitions.
//!
//! The first byte selects the indent width; the rest is the text.

use helm_schema_goyaml_fuzz::cases::StageCase;
use helm_schema_goyaml_fuzz::checks::check_stages;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| check_stages(&StageCase::decode(data)));
