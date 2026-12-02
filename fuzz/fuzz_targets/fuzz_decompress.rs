#![no_main]

use libfuzzer_sys::fuzz_target;
use zstd_rs::{Decompressor, decompress_with_limit};

const MAX_OUTPUT_SIZE: usize = 16 * 1024 * 1024;

fuzz_target!(|data: &[u8]| {
    // Arbitrary bytes must never panic, OOM, or trigger UB.
    let _ = decompress_with_limit(data, MAX_OUTPUT_SIZE);

    // Also exercise reusable Decompressor state with stricter window/output bounds.
    let mut decomp = Decompressor::new()
        .with_max_window_log(22)
        .with_max_output_size(MAX_OUTPUT_SIZE);
    let _ = decomp.decompress(data);
});
