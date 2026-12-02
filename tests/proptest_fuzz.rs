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
use zstd_rs::frame::{MAGIC, SKIPPABLE_MAGIC_START, write_skippable_frame};
use zstd_rs::fse::{BitReader, read_distribution_table, write_distribution_table};
use zstd_rs::huffman::{HuffmanTable, read_huffman_header, write_huffman_header};
use zstd_rs::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY,
    MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use zstd_rs::{
    CompressOptions, DICT_MAGIC, Decoder, DecompressOptions, Decompressor, Dictionary, Encoder,
    StreamDecoder, compress, compress_with_dict, decompress, decompress_with_dict,
    decompress_with_dict_and_limit, decompress_with_limit,
};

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

    /// Arbitrary bytes (and DICT_MAGIC-prefixed garbage) passed to Dictionary parsing must never panic.
    #[test]
    fn prop_dictionary_parse_arbitrary_bytes_never_panics(
        body in prop::collection::vec(any::<u8>(), 0..=2048),
    ) {
        let _ = Dictionary::parse(&body);
        let _ = Dictionary::from_formatted(&body);

        let mut magic_prefixed = Vec::with_capacity(4 + body.len());
        magic_prefixed.extend_from_slice(&DICT_MAGIC.to_le_bytes());
        magic_prefixed.extend_from_slice(&body);
        let _ = Dictionary::parse(&magic_prefixed);
        let _ = Dictionary::from_formatted(&magic_prefixed);
    }

    /// Concatenated multi-frame + skippable streams round-trip cleanly and survive random corruption/truncation.
    #[test]
    fn prop_multiframe_and_skippable_roundtrip_and_mutation(
        parts in prop::collection::vec(structured_or_random_bytes(1024), 1..=4),
        skip_payload in prop::collection::vec(any::<u8>(), 0..=64),
        skip_variant in 0u8..=15,
        level in prop::sample::select(vec![1i32, 3, 5, 9]),
        mutations in prop::collection::vec((0usize..8192, any::<u8>()), 1..=8),
        trunc_ratio in 0u8..=100,
    ) {
        let mut stream = Vec::new();
        let mut expected = Vec::new();
        write_skippable_frame(&skip_payload, skip_variant, &mut stream).unwrap();
        for (idx, part) in parts.iter().enumerate() {
            stream.extend_from_slice(&compress(part, level).unwrap());
            expected.extend_from_slice(part);
            if idx % 2 == 0 {
                write_skippable_frame(&skip_payload, (skip_variant + 1) & 15, &mut stream).unwrap();
            }
        }
        let decoded = decompress_with_limit(&stream, FUZZ_MAX_OUTPUT).unwrap();
        prop_assert_eq!(decoded, expected);

        // Mutated & truncated multi-frame + skippable streams must never panic or OOM.
        let mut corrupted = stream.clone();
        let len = corrupted.len();
        for (pos, mask) in mutations {
            corrupted[pos % len] ^= mask;
        }
        let trunc_len = (len * trunc_ratio as usize) / 100;
        let _ = decompress_with_limit(&corrupted[..trunc_len], FUZZ_MAX_OUTPUT);
        let _ = decompress_with_limit(&corrupted, FUZZ_MAX_OUTPUT);

        // Skippable-magic prefixed arbitrary payload must never panic or OOM.
        let mut sk = Vec::with_capacity(4 + skip_payload.len());
        sk.extend_from_slice(&(SKIPPABLE_MAGIC_START + skip_variant as u32).to_le_bytes());
        sk.extend_from_slice(&skip_payload);
        let _ = decompress_with_limit(&sk, FUZZ_MAX_OUTPUT);
    }

    /// Raw and formatted dictionary compression/decompression round-trips across all strategies,
    /// and mutating/fuzzing dictionary-compressed frames never panics or triggers UB.
    #[test]
    fn prop_dictionary_roundtrip_and_corrupt_fuzz(
        dict_content in structured_or_random_bytes(2048),
        data in structured_or_random_bytes(4096),
        level in prop::sample::select(vec![1i32, 3, 5, 9, 13, 16]),
        dict_id in any::<u32>(),
        mutations in prop::collection::vec((0usize..8192, any::<u8>()), 1..=8),
        trunc_ratio in 0u8..=100,
    ) {
        // 1. Raw dictionary round-trip + mutation fuzz
        let raw_dict = Dictionary::from_raw(&dict_content);
        let comp_raw = compress_with_dict(&data, level, &raw_dict).unwrap();
        let dec_raw = decompress_with_dict(&comp_raw, &raw_dict).unwrap();
        prop_assert_eq!(dec_raw, data.clone());

        let mut bad_raw = comp_raw.clone();
        let len = bad_raw.len();
        for &(pos, mask) in &mutations {
            bad_raw[pos % len] ^= mask;
        }
        let trunc_len = (len * trunc_ratio as usize) / 100;
        let _ = decompress_with_dict_and_limit(&bad_raw[..trunc_len], &raw_dict, FUZZ_MAX_OUTPUT);
        let _ = decompress_with_dict_and_limit(&bad_raw, &raw_dict, FUZZ_MAX_OUTPUT);

        // 2. Formatted dictionary round-trip + mutation fuzz (when content >= 8 bytes)
        if dict_content.len() >= 8 {
            let mut freqs = [0u32; 256];
            for &b in &dict_content {
                freqs[b as usize] += 1;
            }
            freqs[0] += 1;
            freqs[1] += 1;
            let huff = HuffmanTable::from_frequencies(&freqs).unwrap();
            let huff_hdr = write_huffman_header(&huff).unwrap();
            let of_hdr = write_distribution_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY).unwrap();
            let ml_hdr = write_distribution_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY).unwrap();
            let ll_hdr = write_distribution_table(&LITERALS_LENGTH_DEFAULT_NORM, LITERALS_LENGTH_DEFAULT_ACCURACY).unwrap();

            let mut fbytes = Vec::new();
            fbytes.extend_from_slice(&DICT_MAGIC.to_le_bytes());
            fbytes.extend_from_slice(&dict_id.to_le_bytes());
            fbytes.extend_from_slice(&huff_hdr);
            fbytes.extend_from_slice(&of_hdr);
            fbytes.extend_from_slice(&ml_hdr);
            fbytes.extend_from_slice(&ll_hdr);
            for r in [1u32, 4, 8] {
                fbytes.extend_from_slice(&r.to_le_bytes());
            }
            fbytes.extend_from_slice(&dict_content);

            let fmt_dict = Dictionary::from_formatted(&fbytes).unwrap();
            let comp_fmt = compress_with_dict(&data, level, &fmt_dict).unwrap();
            let dec_fmt = decompress_with_dict(&comp_fmt, &fmt_dict).unwrap();
            prop_assert_eq!(dec_fmt, data);

            let mut bad_fmt = comp_fmt.clone();
            let flen = bad_fmt.len();
            for (pos, mask) in mutations {
                bad_fmt[pos % flen] ^= mask;
            }
            let ftrunc = (flen * trunc_ratio as usize) / 100;
            let _ = decompress_with_dict_and_limit(&bad_fmt[..ftrunc], &fmt_dict, FUZZ_MAX_OUTPUT);
            let _ = decompress_with_dict_and_limit(&bad_fmt, &fmt_dict, FUZZ_MAX_OUTPUT);
        }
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

proptest! {
    /// Randomized chunked streaming round-trip across arbitrary write/read chunk sizes,
    /// window logs, checksum/pledged modes, and mid-stream flushes.
    #[test]
    fn prop_streaming_chunked_roundtrip(
        data in structured_or_random_bytes(48 * 1024),
        level in prop::sample::select(vec![1i32, 3, 5, 9, 13, 16]),
        window_log in 12usize..=18,
        checksum in any::<bool>(),
        use_pledged in any::<bool>(),
        write_chunk in prop::sample::select(vec![1usize, 3, 7, 64, 1024, 16384]),
        read_chunk in prop::sample::select(vec![1usize, 3, 7, 64, 1024, 16384]),
        flush_interval in 0usize..=4,
    ) {
        use std::io::{Read, Write};

        let mut opts = CompressOptions::new()
            .level(level)
            .window_log(window_log)
            .content_checksum(checksum);
        if use_pledged {
            opts = opts.pledged_src_size(data.len() as u64);
        }

        let mut enc = Encoder::with_options(Vec::new(), opts).expect("encoder init");
        for (i, chunk) in data.chunks(write_chunk).enumerate() {
            enc.write_all(chunk).expect("write_all");
            if flush_interval > 0 && (i + 1).is_multiple_of(flush_interval) {
                enc.flush().expect("flush");
            }
        }
        let compressed = enc.finish().expect("finish");

        // Decode via Decoder<R> using read_chunk-sized reads.
        let mut dec = Decoder::new(&compressed[..]);
        let mut out = Vec::with_capacity(data.len());
        let mut buf = vec![0u8; read_chunk];
        loop {
            let n = dec.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        prop_assert_eq!(&out, &data);

        // Whole-slice decode must also agree byte-for-byte.
        prop_assert_eq!(decompress(&compressed).expect("whole-slice decode"), data);
    }

    /// Arbitrary mutated/truncated/random bytes fed chunk-by-chunk into StreamDecoder must
    /// never panic or exceed `FUZZ_MAX_OUTPUT`.
    #[test]
    fn prop_streaming_decoder_untrusted_chunks_never_panic(
        input in prop::collection::vec(any::<u8>(), 0..=2048),
        in_chunk in 1usize..=64,
        out_chunk in 1usize..=64,
    ) {
        let mut dec = StreamDecoder::with_options(
            DecompressOptions::new().max_output_size(FUZZ_MAX_OUTPUT),
        );
        let mut out = vec![0u8; out_chunk];
        let mut ok = true;
        for chunk in input.chunks(in_chunk) {
            let mut pos = 0;
            while pos < chunk.len() || dec.pending_output_len() > 0 {
                match dec.decompress_chunk(&chunk[pos..], &mut out) {
                    Ok(p) => {
                        pos += p.bytes_read;
                        if p.bytes_read == 0 && p.bytes_written == 0 {
                            break;
                        }
                    }
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                break;
            }
        }
        if ok {
            let _ = dec.finish();
        }
    }
}
