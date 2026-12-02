//! Property-based fuzzing tests using `proptest`.
//!
//! Runs automatically under `cargo test` / `cargo test --release` to exercise
//! untrusted-input decompression, frame mutation fuzzing, Huffman/FSE header
//! parsing, and multi-level round-trip correctness.

use proptest::prelude::*;
use std::process::Command;
use std::sync::OnceLock;
use zstd_rs::decoder::literals::decode_literals;
use zstd_rs::decoder::sequences::decode_sequences;
use zstd_rs::frame::MAGIC;
use zstd_rs::fse::{BitReader, read_distribution_table};
use zstd_rs::huffman::read_huffman_header;
use zstd_rs::{Decompressor, compress, decompress, decompress_with_limit};

const FUZZ_MAX_OUTPUT: usize = 2 * 1024 * 1024;

/// Strategy generating a mix of random bytes, repetitive runs, and structured patterns
/// so the encoder exercises raw, RLE, 1-stream/4-stream Huffman, and all LZ77 matchers.
fn structured_or_random_bytes(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        // Arbitrary random bytes (including empty and tiny buffers)
        prop::collection::vec(any::<u8>(), 0..=max_len),
        // Repetitive motif with slight variations (triggers LZ77 + Huffman + custom FSE)
        (
            prop::collection::vec(any::<u8>(), 1..=32),
            1usize..=64,
            prop::collection::vec((0usize..max_len.max(1), any::<u8>()), 0..=16),
        )
            .prop_map(move |(motif, repeats, edits)| {
                let mut out = Vec::with_capacity((motif.len() * repeats).min(max_len));
                for _ in 0..repeats {
                    let rem = max_len.saturating_sub(out.len());
                    if rem == 0 {
                        break;
                    }
                    out.extend_from_slice(&motif[..motif.len().min(rem)]);
                }
                if !out.is_empty() {
                    for (idx, byte) in edits {
                        let pos = idx % out.len();
                        out[pos] = byte;
                    }
                }
                out
            }),
        // Skewed small-alphabet data (triggers 4X2 Huffman & RLE FSE tables)
        (any::<u8>(), 0usize..=max_len).prop_map(|(base, len)| {
            (0..len)
                .map(|i| base.wrapping_add(((i * 17) % 7) as u8))
                .collect()
        }),
    ]
}

fn has_zstd_cli() -> bool {
    static HAS_ZSTD: OnceLock<bool> = OnceLock::new();
    *HAS_ZSTD.get_or_init(|| {
        Command::new("zstd")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

proptest! {
    /// Arbitrary untrusted bytes must never panic or OOM during decompression.
    #[test]
    fn prop_decompress_arbitrary_bytes_never_panics(input in prop::collection::vec(any::<u8>(), 0..=2048)) {
        let _ = decompress_with_limit(&input, FUZZ_MAX_OUTPUT);
    }

    /// Arbitrary bytes prefixed with the valid zstd magic number must never panic or OOM.
    #[test]
    fn prop_decompress_magic_prefixed_garbage_never_panics(body in prop::collection::vec(any::<u8>(), 0..=2048)) {
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&MAGIC.to_le_bytes());
        frame.extend_from_slice(&body);
        let _ = decompress_with_limit(&frame, FUZZ_MAX_OUTPUT);
    }

    /// Randomly mutating or truncating real compressed frames across all strategies must never panic.
    #[test]
    fn prop_decompress_mutated_valid_frame_never_panics(
        data in structured_or_random_bytes(8192),
        level in prop::sample::select(vec![1i32, 3, 5, 9, 13, 16]),
        mutations in prop::collection::vec((0usize..16384, any::<u8>()), 1..=12),
        trunc_ratio in 0u8..=100,
    ) {
        let mut frame = compress(&data, level).expect("compress must succeed");
        let len = frame.len();
        for (pos, mask) in mutations {
            frame[pos % len] ^= mask;
        }
        let trunc_len = (len * trunc_ratio as usize) / 100;
        let _ = decompress_with_limit(&frame[..trunc_len], FUZZ_MAX_OUTPUT);
        let _ = decompress_with_limit(&frame, FUZZ_MAX_OUTPUT);
    }

    /// Direct low-level decoder fuzzing: Huffman headers, literals, sequences, FSE NCount, and BitReader.
    #[test]
    fn prop_low_level_decoders_never_panic(data in prop::collection::vec(any::<u8>(), 0..=1024)) {
        let _ = read_huffman_header(&data);
        let _ = decode_literals(&data);
        let _ = decode_sequences(&data);
        let _ = read_distribution_table(&data);

        let mut reader = BitReader::new(&data);
        for _ in 0..32 {
            let _ = reader.read_bits_fast(7);
            reader.reload_fast();
        }
        let _ = BitReader::try_new(&data);
    }

    /// Every `(level, data)` pair across all compressor strategies must round-trip byte-for-byte.
    #[test]
    fn prop_roundtrip_all_strategies(
        data in structured_or_random_bytes(8192),
        level in prop::sample::select(vec![1i32, 2, 3, 5, 6, 9, 12, 13, 16, 19]),
    ) {
        let compressed = compress(&data, level).expect("compress must succeed");
        let decompressed = decompress(&compressed).expect("decompress must succeed");
        prop_assert_eq!(decompressed, data);
    }

    /// Reusable Decompressor state must not leak corrupted tables across failed and valid frames.
    #[test]
    fn prop_reusable_decompressor_recovers_after_corrupt_input(
        garbage in prop::collection::vec(any::<u8>(), 0..=512),
        valid_data in structured_or_random_bytes(2048),
        level in prop::sample::select(vec![1i32, 3, 9]),
    ) {
        let mut decomp = Decompressor::new().with_max_output_size(FUZZ_MAX_OUTPUT);
        let mut crafted = Vec::with_capacity(4 + garbage.len());
        crafted.extend_from_slice(&MAGIC.to_le_bytes());
        crafted.extend_from_slice(&garbage);
        let _ = decomp.decompress(&crafted);

        let compressed = compress(&valid_data, level).expect("compress must succeed");
        let recovered = decomp.decompress(&compressed).expect("valid frame after corrupt must decode");
        prop_assert_eq!(recovered, valid_data);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        .. ProptestConfig::default()
    })]

    /// Randomized differential check against reference `zstd` CLI when available in PATH.
    #[test]
    fn prop_diff_zstd_cli_roundtrip(
        data in structured_or_random_bytes(4096),
        level in prop::sample::select(vec![1i32, 3, 5, 9, 13, 16]),
    ) {
        if !has_zstd_cli() {
            return Ok(());
        }
        use std::io::Write;
        use std::process::Stdio;

        // Direction 1: ours -> zstd -d
        let ours = compress(&data, level).expect("our compress must succeed");
        let mut child = Command::new("zstd")
            .args(["-d", "--stdout", "-q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn zstd -d");
        child.stdin.as_mut().unwrap().write_all(&ours).unwrap();
        let out = child.wait_with_output().unwrap();
        prop_assert!(
            out.status.success(),
            "zstd -d failed at level {}: {}",
            level,
            String::from_utf8_lossy(&out.stderr)
        );
        prop_assert_eq!(out.stdout, data.clone());

        // Direction 2: zstd -> ours
        let mut child = Command::new("zstd")
            .args([&format!("-{level}"), "--stdout", "-q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn zstd compress");
        child.stdin.as_mut().unwrap().write_all(&data).unwrap();
        let out = child.wait_with_output().unwrap();
        prop_assert!(out.status.success());
        let decoded = decompress(&out.stdout).expect("our decompress must decode zstd output");
        prop_assert_eq!(decoded, data);
    }
}
