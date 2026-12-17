#![no_main]

//! Two readers that differ only in a leading comment line, and therefore in the 512-byte
//! validation phase, must give identical results whenever the guarded merge rule holds:
//! `ReaderControl::phase_free` agrees and the continuation is permitted and BOM-free.
//!
//! The 8-byte header selects both lead lengths and fills, the merge point and the second
//! reader's continuation partition; the rest is the shared text.

use helm_schema_goyaml_fuzz::cases::MergeCase;
use helm_schema_goyaml_fuzz::checks::check_merge;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _verdict = check_merge(&MergeCase::decode(data));
});
