#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use zstd_rs::{compress, decompress};

#[derive(Debug, Arbitrary)]
struct RoundtripInput {
    raw_level: u8,
    data: Vec<u8>,
}

fuzz_target!(|input: RoundtripInput| {
    // Clamp level to valid 1..=19 range (20..=22 mirror 19) and bound length for throughput.
    let level = (input.raw_level % 19) as i32 + 1;
    let slice = if input.data.len() > 262_144 {
        &input.data[..262_144]
    } else {
        &input.data
    };

    let compressed = compress(slice, level).expect("valid level must compress");
    let decompressed = decompress(&compressed).expect("our frame must decompress cleanly");
    assert_eq!(
        decompressed, slice,
        "round-trip mismatch at level {level} for {} bytes",
        slice.len()
    );
});
