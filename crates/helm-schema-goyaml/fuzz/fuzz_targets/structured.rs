#![no_main]

//! A structured YAML stream, printed and fed to the read, chunk and stage checks.

use helm_schema_goyaml_fuzz::cases::{ChunkCase, SplitMix, StageCase};
use helm_schema_goyaml_fuzz::checks::{check_chunks, check_read, check_stages};
use helm_schema_goyaml_fuzz::structured::Stream;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|stream: Stream| {
    let input = stream.print();
    check_read(&input);
    check_chunks(ChunkCase {
        input: &input,
        rng: SplitMix::new(stream.cuts),
    });
    check_stages(&StageCase {
        width: 2,
        text: String::from_utf8_lossy(&input).into_owned(),
    });
});
