//! Integration tests for zstd_rs.
//!
//! These tests verify round-trip correctness across a variety of data patterns
//! and compression levels.

use std::io::{self, Read, Write};
use zstd_rs::encoder::{MatchConfig, lz77::MatchFinder};
use zstd_rs::error::ZstdError;
use zstd_rs::frame::{MAGIC, SKIPPABLE_MAGIC_END, SKIPPABLE_MAGIC_START, write_skippable_frame};
use zstd_rs::fse::write_distribution_table;
use zstd_rs::huffman::{HuffmanTable, write_huffman_header};
use zstd_rs::profiling::ProfileSession;
use zstd_rs::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY,
    MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use zstd_rs::{
    CompressOptions, Compressor, DICT_MAGIC, Decoder, DecompressOptions, Decompressor, Dictionary,
    Encoder, StreamDecoder, StreamEncoder, compress, compress_bound, compress_with_dict,
    decompress, decompress_with_dict, decompress_with_dict_and_limit, decompress_with_limit,
};

// ── Helpers ──────────────────────────────────────────────────────────────────

fn roundtrip(data: &[u8], level: i32) {
    let compressed =
        compress(data, level).unwrap_or_else(|e| panic!("compress failed at level {level}: {e}"));
    let decompressed = decompress(&compressed)
        .unwrap_or_else(|e| panic!("decompress failed at level {level}: {e}"));
    assert_eq!(
        decompressed,
        data,
        "round-trip mismatch at level {level} for {} bytes",
        data.len()
    );
}

fn benchmark_repetitive_corpus(size: usize) -> Vec<u8> {
    b"the quick brown fox jumps over the lazy dog. ".repeat(size / 45 + 1)[..size].to_vec()
}

fn profile_test(test_name: &str) -> ProfileSession {
    ProfileSession::from_test_env(test_name).unwrap_or_else(|message| panic!("{message}"))
}

fn load_silesia_dickens() -> Option<Vec<u8>> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let path = std::path::PathBuf::from(home)
        .join("silesia")
        .join("dickens");
    std::fs::read(path).ok()
}

// ── Empty / trivial ──────────────────────────────────────────────────────────

#[test]
fn roundtrip_empty() {
    let _profile = profile_test("roundtrip_empty");
    roundtrip(b"", 3);
}

#[test]
fn roundtrip_single_byte() {
    let _profile = profile_test("roundtrip_single_byte");
    roundtrip(b"X", 3);
}

#[test]
fn roundtrip_two_bytes() {
    let _profile = profile_test("roundtrip_two_bytes");
    roundtrip(b"AB", 3);
}

// ── Text-like data ───────────────────────────────────────────────────────────

#[test]
fn roundtrip_ascii_sentence() {
    let _profile = profile_test("roundtrip_ascii_sentence");
    roundtrip(b"The quick brown fox jumps over the lazy dog.", 3);
}

#[test]
fn roundtrip_lorem_ipsum() {
    let _profile = profile_test("roundtrip_lorem_ipsum");
    let text = b"Lorem ipsum dolor sit amet, consectetur adipiscing elit. \
                 Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. \
                 Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris.";
    roundtrip(text, 3);
}

#[test]
fn roundtrip_repeated_text() {
    let _profile = profile_test("roundtrip_repeated_text");
    let text = b"hello world! ".repeat(500);
    roundtrip(&text, 3);
}

#[test]
fn roundtrip_benchmark_repetitive_16k() {
    let _profile = profile_test("roundtrip_benchmark_repetitive_16k");
    let data = benchmark_repetitive_corpus(16 * 1024);
    roundtrip(&data, 3);
}

// ── Binary patterns ──────────────────────────────────────────────────────────

#[test]
fn roundtrip_all_zeros() {
    let _profile = profile_test("roundtrip_all_zeros");
    let data = vec![0u8; 10_000];
    roundtrip(&data, 3);
}

#[test]
fn roundtrip_all_same_byte() {
    let _profile = profile_test("roundtrip_all_same_byte");
    let data = vec![0xABu8; 8_192];
    roundtrip(&data, 3);
}

#[test]
fn roundtrip_sequential_bytes() {
    let _profile = profile_test("roundtrip_sequential_bytes");
    let data: Vec<u8> = (0u8..=255).cycle().take(5_000).collect();
    roundtrip(&data, 3);
}

#[test]
fn roundtrip_pseudo_random() {
    let _profile = profile_test("roundtrip_pseudo_random");
    // Simple LCG pseudo-random to get repeatable "random" bytes
    let mut state: u64 = 0xDEAD_BEEF_1234_5678;
    let data: Vec<u8> = (0..50_000)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect();
    roundtrip(&data, 1);
}

// ── Large blocks ─────────────────────────────────────────────────────────────

#[test]
fn roundtrip_exactly_one_block() {
    let _profile = profile_test("roundtrip_exactly_one_block");
    // 128 KiB = MAX_BLOCK_SIZE
    let data: Vec<u8> = (0..131_072).map(|i| (i * 3) as u8).collect();
    roundtrip(&data, 1);
}

#[test]
fn roundtrip_multi_block() {
    let _profile = profile_test("roundtrip_multi_block");
    let data: Vec<u8> = (0..400_000).map(|i| (i as u8).wrapping_mul(7)).collect();
    roundtrip(&data, 1);
}

// ── Compression levels ───────────────────────────────────────────────────────

#[test]
fn roundtrip_all_fast_levels() {
    let _profile = profile_test("roundtrip_all_fast_levels");
    let data = b"zstd level testing data. ".repeat(200);
    for level in 1..=3 {
        roundtrip(&data, level);
    }
}

#[test]
fn roundtrip_mid_levels() {
    let _profile = profile_test("roundtrip_mid_levels");
    let data = b"zstd level testing data. ".repeat(200);
    for level in [4, 6, 9, 12] {
        roundtrip(&data, level);
    }
}

#[test]
fn roundtrip_high_levels() {
    let _profile = profile_test("roundtrip_high_levels");
    let data = b"high compression ratio test. ".repeat(100);
    for level in [15, 19, 22] {
        roundtrip(&data, level);
    }
}

#[test]
fn roundtrip_silesia_dickens_regression_levels() {
    let _profile = profile_test("roundtrip_silesia_dickens_regression_levels");
    let Some(data) = load_silesia_dickens() else {
        eprintln!("SKIP: ~/silesia/dickens not found — skipping optional Silesia regression test");
        return;
    };
    for level in [1, 3, 9, 19] {
        roundtrip(&data, level);
    }
}

// ── Error handling ───────────────────────────────────────────────────────────

#[test]
fn invalid_level_too_low() {
    let _profile = profile_test("invalid_level_too_low");
    assert!(matches!(compress(b"x", 0), Err(ZstdError::InvalidLevel(0))));
}

#[test]
fn invalid_level_too_high() {
    let _profile = profile_test("invalid_level_too_high");
    assert!(matches!(
        compress(b"x", 23),
        Err(ZstdError::InvalidLevel(23))
    ));
}

/// A `Compressor` that returned an error, or last used other settings, produces the same bytes
/// as a fresh one.
#[test]
fn compressor_reuse_after_errors_matches_a_fresh_compressor() {
    let _profile = profile_test("compressor_reuse_after_errors_matches_a_fresh_compressor");
    let data: Vec<u8> = (0..60_000u32)
        .map(|i| (i % 97) as u8 ^ (i / 3000) as u8)
        .collect();
    let dict = Dictionary::from_raw(&data[..4096]);
    let mut reused = Compressor::new();
    for level in [-5, 1, 3, 5, 8, 12, 15, 19, 22] {
        let options = CompressOptions::new().level(level);
        // Leave state behind: a dictionary frame, then failed calls.
        reused
            .compress_with_dict(&data[1000..], level, &dict)
            .unwrap();
        assert!(reused.compress(&data, 0).is_err());
        let bad_pledge = options.clone().pledged_src_size(1);
        assert!(reused.compress_with_options(&data, &bad_pledge).is_err());

        let expected = Compressor::new()
            .compress_with_options(&data, &options)
            .unwrap();
        let got = reused.compress_with_options(&data, &options).unwrap();
        assert!(got == expected, "level {level}");
        assert!(decompress(&got).unwrap() == data);
    }
}

/// Mistakes in the caller's own arguments are not reported as corrupt data.
#[test]
fn invalid_parameters_are_reported_as_invalid_input() {
    let _profile = profile_test("invalid_parameters_are_reported_as_invalid_input");
    fn is_invalid_parameter<T>(r: Result<T, ZstdError>) -> bool {
        matches!(r, Err(ZstdError::InvalidParameter(_)))
    }

    assert!(is_invalid_parameter(write_skippable_frame(
        b"x",
        16,
        &mut Vec::new()
    )));
    assert!(is_invalid_parameter(StreamEncoder::with_options(
        CompressOptions::new().window_log(9)
    )));
    let pledged = CompressOptions::new().pledged_src_size(5);
    assert!(is_invalid_parameter(
        Compressor::new().compress_with_options(b"1234", &pledged)
    ));

    let mut enc = StreamEncoder::with_options(pledged).unwrap();
    let mut out = vec![0u8; 256];
    assert!(is_invalid_parameter(
        enc.compress_chunk(b"123456", &mut out)
    ));

    let mut enc = StreamEncoder::with_options(CompressOptions::new().pledged_src_size(5)).unwrap();
    enc.compress_chunk(b"1234", &mut out).unwrap();
    assert!(is_invalid_parameter(enc.finish(&mut out)));

    let mut enc = StreamEncoder::new(3).unwrap();
    while !enc.is_finished() {
        enc.finish(&mut out).unwrap();
    }
    assert!(is_invalid_parameter(enc.compress_chunk(b"more", &mut out)));

    let err = Encoder::with_options(Vec::new(), CompressOptions::new().window_log(9))
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn decompress_wrong_magic() {
    let _profile = profile_test("decompress_wrong_magic");
    let result = decompress(b"\x00\x00\x00\x00hello world");
    assert!(matches!(result, Err(ZstdError::InvalidMagic(_))));
}

#[test]
fn decompress_truncated_frame() {
    let _profile = profile_test("decompress_truncated_frame");
    let compressed = compress(b"hello world", 3).unwrap();
    // Truncate halfway through
    let truncated = &compressed[..compressed.len() / 2];
    assert!(decompress(truncated).is_err());
}

#[test]
fn decompress_corrupt_checksum() {
    let _profile = profile_test("decompress_corrupt_checksum");
    let mut compressed = compress(b"hello world", 3).unwrap();
    let len = compressed.len();
    compressed[len - 1] ^= 0xFF;
    assert!(matches!(
        decompress(&compressed),
        Err(ZstdError::ChecksumMismatch { .. })
    ));
}

// ── compress_bound ───────────────────────────────────────────────────────────

#[test]
fn compress_bound_always_sufficient() {
    let _profile = profile_test("compress_bound_always_sufficient");
    for size in [0, 1, 100, 10_000, 100_000] {
        let data: Vec<u8> = (0..size).map(|i| i as u8).collect();
        let compressed = compress(&data, 1).unwrap();
        let bound = compress_bound(size);
        assert!(
            compressed.len() <= bound,
            "compress_bound({size}) = {bound} < actual {}",
            compressed.len()
        );
    }
}

// ── Optimal parsing ───────────────────────────────────────────────────────────

#[test]
fn roundtrip_optimal_levels() {
    let _profile = profile_test("roundtrip_optimal_levels");
    let data = benchmark_repetitive_corpus(256 * 1024);
    for level in 16..=19 {
        roundtrip(&data, level);
    }
}

#[test]
fn optimal_ratio_at_least_as_good_as_btlazy2() {
    let _profile = profile_test("optimal_ratio_at_least_as_good_as_btlazy2");
    // BtOpt (level 16) should compress at least as well as BtLazy2 (level 15).
    // Allow 5% tolerance: levels use different parameters (chain_log, search_log differ).
    let data = benchmark_repetitive_corpus(256 * 1024);
    let btlazy2_size = compress(&data, 15).unwrap().len();
    let btopt_size = compress(&data, 16).unwrap().len();
    let threshold = btlazy2_size + btlazy2_size / 20 + 100;
    assert!(
        btopt_size <= threshold,
        "level 16 (btopt) size {btopt_size} should be within 5% of level 15 (btlazy2) size {btlazy2_size}"
    );
}

// ── Binary tree match finder ─────────────────────────────────────────────────

#[test]
fn roundtrip_bt_levels() {
    let _profile = profile_test("roundtrip_bt_levels");
    let data = benchmark_repetitive_corpus(256 * 1024);
    for level in 13..=15 {
        roundtrip(&data, level);
    }
}

#[test]
fn bt_ratio_similar_to_lazy2() {
    let _profile = profile_test("bt_ratio_similar_to_lazy2");
    // BT and lazy2 achieve similar ratios (BT changes search structure, not strategy).
    // Allow up to 5% variation — they use different parameter sets (e.g. level 12
    // has hash_log=23 vs level 13's hash_log=22 and only search_log=4).
    let data = benchmark_repetitive_corpus(256 * 1024);
    let lazy2_size = compress(&data, 12).unwrap().len();
    let bt_size = compress(&data, 13).unwrap().len();
    let threshold = lazy2_size + lazy2_size / 20 + 100; // +5% + 100 bytes slack
    assert!(
        bt_size <= threshold,
        "level 13 (btlazy2) size {bt_size} should be within 5% of level 12 (lazy2) size {lazy2_size}"
    );
}

// ── Fast and double-fast strategies ──────────────────────────────────────────

#[test]
fn roundtrip_fast_dfast_levels() {
    let _profile = profile_test("roundtrip_fast_dfast_levels");
    let data = benchmark_repetitive_corpus(64 * 1024);
    for level in 1..=4 {
        roundtrip(&data, level);
    }
}

#[test]
fn fast_strategy_compresses_repetitive_data() {
    let _profile = profile_test("fast_strategy_compresses_repetitive_data");
    let data = benchmark_repetitive_corpus(64 * 1024);
    let compressed = compress(&data, 1).unwrap();
    // Fast strategy (level 1) should still compress repetitive data meaningfully.
    assert!(
        compressed.len() < data.len() / 2,
        "level 1 should compress repetitive data to <50%, got {} / {}",
        compressed.len(),
        data.len()
    );
}

// ── Lazy matching ─────────────────────────────────────────────────────────────

#[test]
fn roundtrip_lazy_levels() {
    let _profile = profile_test("roundtrip_lazy_levels");
    let data = benchmark_repetitive_corpus(64 * 1024);
    // All lazy and lazy2 levels: 6-12
    for level in 6..=12 {
        roundtrip(&data, level);
    }
}

#[test]
fn lazy2_ratio_better_than_greedy() {
    let _profile = profile_test("lazy2_ratio_better_than_greedy");
    // On compressible text, lazy2 (level 8) should compress better than greedy (level 5).
    let data = benchmark_repetitive_corpus(256 * 1024);
    let greedy_size = compress(&data, 5).unwrap().len();
    let lazy2_size = compress(&data, 8).unwrap().len();
    assert!(
        lazy2_size < greedy_size,
        "level 8 (lazy2) size {lazy2_size} should be < level 5 (greedy) size {greedy_size}"
    );
}

// ── Compression ratio sanity ─────────────────────────────────────────────────

#[test]
fn highly_compressible_data_shrinks() {
    let _profile = profile_test("highly_compressible_data_shrinks");
    let data = vec![b'A'; 100_000];
    let compressed = compress(&data, 3).unwrap();
    // Should compress to well under 1% of original
    assert!(
        compressed.len() < 1_000,
        "expected <1000 bytes for 100K zeros, got {}",
        compressed.len()
    );
}

#[test]
fn already_random_data_does_not_expand_much() {
    let _profile = profile_test("already_random_data_does_not_expand_much");
    let data: Vec<u8> = (0..10_000u32)
        .map(|i| ((i.wrapping_mul(2654435769)) >> 24) as u8)
        .collect();
    let compressed = compress(&data, 1).unwrap();
    let bound = compress_bound(data.len());
    assert!(
        compressed.len() <= bound,
        "compressed size {} exceeds bound {}",
        compressed.len(),
        bound
    );
}

// ── Security: OOM, zip-bomb & malformed-header hardening ─────────────────────

fn frame_header_prefix(fhd: u8, wd: Option<u8>, fcs: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    frame.extend_from_slice(&MAGIC.to_le_bytes());
    frame.push(fhd);
    if let Some(w) = wd {
        frame.push(w);
    }
    frame.extend_from_slice(fcs);
    frame
}

fn push_block_header(buf: &mut Vec<u8>, last: bool, block_type: u8, block_size: usize) {
    let header_val: u32 = (last as u32) | ((block_type as u32) << 1) | ((block_size as u32) << 3);
    buf.extend_from_slice(&header_val.to_le_bytes()[..3]);
}

#[test]
fn crafted_multi_gb_content_size_does_not_oom() {
    // 1. 4-byte Frame_Content_Size = 1 GiB (non-single-segment, valid 128 KiB window, truncated body)
    let mut f_1gb = frame_header_prefix(2 << 6, Some(7 << 3), &(1u32 << 30).to_le_bytes());
    push_block_header(&mut f_1gb, true, 0, 4);
    f_1gb.extend_from_slice(b"ab"); // truncated
    assert!(matches!(decompress(&f_1gb), Err(ZstdError::UnexpectedEof)));

    // 2. 8-byte Frame_Content_Size = u64::MAX (non-single-segment)
    let f_max = frame_header_prefix(3 << 6, Some(7 << 3), &u64::MAX.to_le_bytes());
    assert!(matches!(decompress(&f_max), Err(ZstdError::UnexpectedEof)));

    // 3. 8-byte Frame_Content_Size = 4 GiB rejected immediately by explicit max_output_size
    let f_4gb = frame_header_prefix(3 << 6, Some(7 << 3), &(4u64 << 30).to_le_bytes());
    assert!(matches!(
        decompress_with_limit(&f_4gb, 1024 * 1024),
        Err(ZstdError::SizeLimit(sz)) if sz == (4u64 << 30)
    ));

    // 4. Single-segment frame declaring 256 MiB (> default 128 MiB window limit)
    let f_ss = frame_header_prefix((2 << 6) | (1 << 5), None, &(256u32 << 20).to_le_bytes());
    assert!(matches!(
        decompress(&f_ss),
        Err(ZstdError::WindowTooLarge(ws)) if ws == (256u64 << 20)
    ));
}

#[test]
fn window_size_limits_enforced_and_configurable() {
    // Window descriptor: exponent=18 (window_log=28 => 256 MiB), empty raw last block.
    let mut frame_256m = frame_header_prefix(0, Some(18 << 3), &[]);
    push_block_header(&mut frame_256m, true, 0, 0);

    // Default max_window_log is 27 (128 MiB) -> must reject with WindowTooLarge.
    assert!(matches!(
        decompress(&frame_256m),
        Err(ZstdError::WindowTooLarge(ws)) if ws == (1u64 << 28)
    ));

    // Non-zero mantissa pushing slightly above 128 MiB: exp=17 (128 MiB), mant=1 (+16 MiB = 144 MiB).
    let mut frame_144m = frame_header_prefix(0, Some((17 << 3) | 1), &[]);
    push_block_header(&mut frame_144m, true, 0, 0);
    assert!(matches!(
        decompress(&frame_144m),
        Err(ZstdError::WindowTooLarge(ws)) if ws == (1u64 << 27) + (1u64 << 24)
    ));

    // Raising max_window_log to 28 permits both frames cleanly.
    let mut decomp = Decompressor::new().with_max_window_log(28);
    assert_eq!(decomp.decompress(&frame_256m).unwrap(), b"");
    assert_eq!(decomp.decompress(&frame_144m).unwrap(), b"");

    // Lowering max_window_log rejects a normal frame compressed with a larger window.
    let compressed = compress(b"hello window limit test", 1).unwrap();
    let mut strict = Decompressor::new().with_max_window_log(12);
    assert!(matches!(
        strict.decompress(&compressed),
        Err(ZstdError::WindowTooLarge(_))
    ));
}

#[test]
fn rle_zip_bomb_rejected_by_output_limit() {
    // 64 RLE blocks of 128 KiB each = 8 MiB decompressed from ~262 compressed bytes,
    // with no Frame_Content_Size header (FCS_flag=0, single_segment=0).
    let mut bomb = frame_header_prefix(0, Some(7 << 3), &[]);
    for i in 0..64 {
        push_block_header(&mut bomb, i == 63, 1, 128 * 1024);
        bomb.push(b'A');
    }
    assert!(bomb.len() < 300);

    assert!(matches!(
        decompress_with_limit(&bomb, 512 * 1024),
        Err(ZstdError::SizeLimit(_))
    ));

    let mut decomp = Decompressor::new().with_max_output_size(256 * 1024);
    assert!(matches!(
        decomp.decompress(&bomb),
        Err(ZstdError::SizeLimit(_))
    ));
}

#[test]
fn intra_block_sequence_zip_bomb_rejected() {
    // Compressed block that tries to emit 4 * 131_074 > 128 KiB from a single block via RLE FSE tables:
    // - Literals section: 1 raw literal byte 'A' (header=0x08 -> type=0, sf=0, size=1)
    // - Sequences section: num_sequences=4, mode_byte = (1<<6)|(1<<4)|(1<<2) = 0x54 (all RLE)
    //   LL RLE sym=0 (ll=0, 0 extra bits), OF RLE sym=0 (raw_off=1 -> rep0=1, 0 extra bits),
    //   ML RLE sym=52 (base=65539, 16 extra bits -> 131_074 when all-1s).
    let mut block = vec![
        0x08, // raw literals, len=1
        b'A', 4,    // num_sequences = 4
        0x54, // LL=RLE, OF=RLE, ML=RLE, reserved=0
        0,    // LL sym 0
        0,    // OF sym 0 (rep0 = 1)
        52,   // ML sym 52 (base 65539 + 16 extra bits)
    ];
    // 4 sequences * 16 bits of 1s = 64 bits + sentinel bit '1' -> 8 bytes of 0xFF + 0x01
    block.extend_from_slice(&[0xFF; 8]);
    block.push(0x01);

    let mut frame = frame_header_prefix(0, Some(7 << 3), &[]);
    push_block_header(&mut frame, true, 2, block.len());
    frame.extend_from_slice(&block);

    assert!(matches!(decompress(&frame), Err(ZstdError::CorruptData(_))));
}

#[test]
fn malformed_headers_and_bitstreams_rejected_cleanly() {
    // Reserved bit set in FHD (bit 3)
    let mut bad_fhd = frame_header_prefix(1 << 3, Some(7 << 3), &[]);
    push_block_header(&mut bad_fhd, true, 0, 0);
    assert!(matches!(
        decompress(&bad_fhd),
        Err(ZstdError::CorruptData(_))
    ));

    // Reserved block type 3
    let mut bad_bt = frame_header_prefix(0, Some(7 << 3), &[]);
    push_block_header(&mut bad_bt, true, 3, 0);
    assert!(matches!(
        decompress(&bad_bt),
        Err(ZstdError::InvalidBlockType(3))
    ));

    // Block size > 128 KiB (e.g. 200_000 bytes)
    let mut huge_blk = frame_header_prefix(0, Some(7 << 3), &[]);
    push_block_header(&mut huge_blk, true, 1, 200_000);
    huge_blk.push(0);
    assert!(matches!(
        decompress(&huge_blk),
        Err(ZstdError::CorruptData(_))
    ));

    // Content size mismatch (declares 100 bytes, body only produces 5)
    let mut mismatch = frame_header_prefix(2 << 6, Some(7 << 3), &100u32.to_le_bytes());
    push_block_header(&mut mismatch, true, 0, 5);
    mismatch.extend_from_slice(b"hello");
    assert!(matches!(
        decompress(&mismatch),
        Err(ZstdError::CorruptData(_))
    ));

    // Truncated dict_id field (dict_id_flag = 3 => 4 bytes, none present)
    let trunc_dict = frame_header_prefix(0x03, Some(7 << 3), &[]);
    assert!(matches!(
        decompress(&trunc_dict),
        Err(ZstdError::UnexpectedEof)
    ));

    // Compressed block with zero sentinel byte in sequence bitstream
    let mut zero_sentinel = frame_header_prefix(0, Some(7 << 3), &[]);
    let bad_seq_block = [0x08u8, b'X', 1, 0x00, 0x00, 0x00, 0x00, 0x00];
    push_block_header(&mut zero_sentinel, true, 2, bad_seq_block.len());
    zero_sentinel.extend_from_slice(&bad_seq_block);
    assert!(decompress(&zero_sentinel).is_err());

    // Reserved bits set in sequence compression mode byte
    let mut bad_seq_mode = frame_header_prefix(0, Some(7 << 3), &[]);
    let bad_mode_block = [0x08u8, b'X', 1, 0x03, 0x01];
    push_block_header(&mut bad_seq_mode, true, 2, bad_mode_block.len());
    bad_seq_mode.extend_from_slice(&bad_mode_block);
    assert!(matches!(
        decompress(&bad_seq_mode),
        Err(ZstdError::SequenceError(_))
    ));

    // RLE literals declaring > 128 KiB regenerated size (20-bit size_format = 3)
    let mut huge_lit = frame_header_prefix(0, Some(7 << 3), &[]);
    let sz: usize = 200_000;
    let b0 = 0x0D | (((sz & 0xF) << 4) as u8);
    let b1 = ((sz >> 4) & 0xFF) as u8;
    let b2 = ((sz >> 12) & 0xFF) as u8;
    let lit_block = [b0, b1, b2, b'Z', 0x00];
    push_block_header(&mut huge_lit, true, 2, lit_block.len());
    huge_lit.extend_from_slice(&lit_block);
    assert!(matches!(
        decompress(&huge_lit),
        Err(ZstdError::CorruptData(_))
    ));
}

#[test]
fn match_finder_public_methods_safe_across_all_strategies() {
    let data = b"abcdefg_abcdefg_abcdefg_12345678";
    for level in [1, 3, 5, 9, 12, 13, 16, 19] {
        let cfg = MatchConfig::for_level(level);
        let mut finder = MatchFinder::new(&cfg);
        finder.reset_for_size(&cfg, data.len());
        for pos in 0..=data.len() {
            let _ = finder.find_match(data, pos);
        }
        finder.skip(data, 0, data.len());
    }
}

// ── RFC 8878 Completeness: Multi-frame, Skippable Frames, Dictionaries & Edge Cases ──

fn make_test_formatted_dict(dict_id: u32, rep: [u32; 3], content: &[u8]) -> Vec<u8> {
    let mut freqs = [0u32; 256];
    for &b in content {
        freqs[b as usize] += 1;
    }
    // Ensure at least 2 symbols exist in frequency table for Huffman tree.
    freqs[b' ' as usize] += 1;
    freqs[b'e' as usize] += 1;
    let huff = HuffmanTable::from_frequencies(&freqs).unwrap();
    let huff_hdr = write_huffman_header(&huff).unwrap();
    let of_hdr = write_distribution_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY).unwrap();
    let ml_hdr =
        write_distribution_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY)
            .unwrap();
    let ll_hdr = write_distribution_table(
        &LITERALS_LENGTH_DEFAULT_NORM,
        LITERALS_LENGTH_DEFAULT_ACCURACY,
    )
    .unwrap();

    let mut out = Vec::new();
    out.extend_from_slice(&DICT_MAGIC.to_le_bytes());
    out.extend_from_slice(&dict_id.to_le_bytes());
    out.extend_from_slice(&huff_hdr);
    out.extend_from_slice(&of_hdr);
    out.extend_from_slice(&ml_hdr);
    out.extend_from_slice(&ll_hdr);
    for r in rep {
        out.extend_from_slice(&r.to_le_bytes());
    }
    out.extend_from_slice(content);
    out
}

/// Craft a minimal single-sequence compressed block using RLE FSE tables (ll=0, ml, offset).
fn make_single_match_block(seq_offset: usize, ml_code: u8) -> Vec<u8> {
    let raw_off = seq_offset + 3;
    let of_code = (usize::BITS - 1 - raw_off.leading_zeros()) as u8;
    let of_extra = raw_off - (1usize << of_code);
    let val = (of_extra as u64) | (1u64 << of_code);
    let nbytes = ((of_code as usize) + 1).div_ceil(8);
    let mut block = vec![
        0x00,    // raw literals len = 0
        0x01,    // num_sequences = 1
        0x54,    // LL=RLE, OF=RLE, ML=RLE
        0,       // LL code 0 (ll=0)
        of_code, // OF code
        ml_code, // ML code (0 => ml=3, 13 => ml=16, etc.)
    ];
    block.extend_from_slice(&val.to_le_bytes()[..nbytes]);
    block
}

#[test]
fn concatenated_multi_frame_roundtrip_and_limits() {
    let parts: &[&[u8]] = &[
        b"frame zero payload: ",
        b"",
        &b"repetitive middle frame! ".repeat(200),
        &vec![0x5Au8; 10_000],
        b"final frame suffix.",
    ];
    let mut stream = Vec::new();
    let mut expected = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let level = [1, 3, 5, 9, 16][i % 5];
        stream.extend_from_slice(&compress(part, level).unwrap());
        expected.extend_from_slice(part);
    }

    assert_eq!(decompress(&stream).unwrap(), expected);

    // Exact cumulative limit succeeds, limit - 1 fails with SizeLimit.
    assert_eq!(
        decompress_with_limit(&stream, expected.len()).unwrap(),
        expected
    );
    assert!(matches!(
        decompress_with_limit(&stream, expected.len() - 1),
        Err(ZstdError::SizeLimit(_))
    ));

    // Cumulative limit enforced across frames that omit Frame_Content_Size too.
    let mut no_fcs_stream = Vec::new();
    for _ in 0..3 {
        let mut f = frame_header_prefix(0, Some(7 << 3), &[]);
        push_block_header(&mut f, true, 1, 1000);
        f.push(b'Q');
        no_fcs_stream.extend_from_slice(&f);
    }
    assert_eq!(decompress(&no_fcs_stream).unwrap().len(), 3000);
    assert!(matches!(
        decompress_with_limit(&no_fcs_stream, 2500),
        Err(ZstdError::SizeLimit(_))
    ));
}

#[test]
fn concatenated_frames_isolate_history_and_entropy_state() {
    // Frame 1 emits 64 bytes of 'A' (RLE block).
    let mut f1 = frame_header_prefix(0, Some(7 << 3), &[]);
    push_block_header(&mut f1, true, 1, 64);
    f1.push(b'A');

    // Frame 2 attempts to copy 16 bytes from offset 10 before emitting any bytes of its own.
    // Even though `output` already holds 64 bytes from Frame 1, Frame 2 MUST NOT read Frame 1!
    let mut f2 = frame_header_prefix(0, Some(7 << 3), &[]);
    let bad_match_blk = make_single_match_block(10, 13);
    push_block_header(&mut f2, true, 2, bad_match_blk.len());
    f2.extend_from_slice(&bad_match_blk);

    let mut combined = f1.clone();
    combined.extend_from_slice(&f2);
    assert!(
        matches!(decompress(&combined), Err(ZstdError::CorruptData(_))),
        "frame 2 must not back-reference frame 1 history"
    );

    // Frame 1 defines Huffman + FSE tables via real compression; Frame 2 attempts Treeless literals (type=3).
    let f1_comp = compress(&benchmark_repetitive_corpus(8192), 3).unwrap();
    let mut f2_treeless = frame_header_prefix(0, Some(7 << 3), &[]);
    // Literals type=3 (treeless), size_format=0, regen=4, comp=2, followed by dummy bytes
    let treeless_blk = [0x43u8, 0x80, 0x00, 0x01, 0x01, 0x00];
    push_block_header(&mut f2_treeless, true, 2, treeless_blk.len());
    f2_treeless.extend_from_slice(&treeless_blk);

    let mut combined2 = f1_comp.clone();
    combined2.extend_from_slice(&f2_treeless);
    assert!(
        matches!(decompress(&combined2), Err(ZstdError::HuffmanError(_))),
        "frame 2 must not reuse frame 1 Huffman table"
    );

    // Frame 2 attempts Repeat FSE mode (mode=3 -> 0xFC) without defining tables in Frame 2.
    let mut f2_repeat_fse = frame_header_prefix(0, Some(7 << 3), &[]);
    let repeat_blk = [0x08u8, b'X', 1, 0xFC, 0x01];
    push_block_header(&mut f2_repeat_fse, true, 2, repeat_blk.len());
    f2_repeat_fse.extend_from_slice(&repeat_blk);

    let mut combined3 = f1_comp;
    combined3.extend_from_slice(&f2_repeat_fse);
    assert!(
        matches!(decompress(&combined3), Err(ZstdError::SequenceError(_))),
        "frame 2 must not reuse frame 1 FSE tables"
    );
}

#[test]
fn trailing_garbage_rejected() {
    let valid = compress(b"clean frame payload", 3).unwrap();

    for trailing in [
        &[0x00u8][..],
        &[0x00, 0x01],
        &[0x00, 0x01, 0x02],
        &[0x00, 0x00, 0x00, 0x00],
        b"trailing garbage bytes",
    ] {
        let mut bad = valid.clone();
        bad.extend_from_slice(trailing);
        let res = decompress(&bad);
        assert!(
            res.is_err(),
            "expected error for trailing bytes {trailing:?}, got {res:?}"
        );
    }
}

#[test]
fn skippable_frames_all_positions_and_errors() {
    let f1 = compress(b"alpha ", 3).unwrap();
    let f2 = compress(b"beta", 3).unwrap();

    // Leading, interleaved, and trailing skippable frames across all 16 magic variants.
    let mut stream = Vec::new();
    for v in 0u8..=7 {
        write_skippable_frame(format!("lead-{v}").as_bytes(), v, &mut stream).unwrap();
    }
    stream.extend_from_slice(&f1);
    write_skippable_frame(b"between frames", 8, &mut stream).unwrap();
    write_skippable_frame(b"", 9, &mut stream).unwrap();
    stream.extend_from_slice(&f2);
    for v in 10u8..=15 {
        write_skippable_frame(format!("tail-{v}").as_bytes(), v, &mut stream).unwrap();
    }
    assert_eq!(decompress(&stream).unwrap(), b"alpha beta");

    // Skippable-only stream (empty and non-empty payloads).
    let mut skip_only = Vec::new();
    write_skippable_frame(b"", 0, &mut skip_only).unwrap();
    write_skippable_frame(b"metadata only", 15, &mut skip_only).unwrap();
    assert_eq!(decompress(&skip_only).unwrap(), b"");

    // Skippable magic boundaries: magic - 1 and magic + 1 are rejected as InvalidMagic.
    let mut below = (SKIPPABLE_MAGIC_START - 1).to_le_bytes().to_vec();
    below.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        decompress(&below),
        Err(ZstdError::InvalidMagic(_))
    ));

    let mut above = (SKIPPABLE_MAGIC_END + 1).to_le_bytes().to_vec();
    above.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        decompress(&above),
        Err(ZstdError::InvalidMagic(_))
    ));

    // Truncated skippable header (only 4..7 bytes).
    for len in 4..8 {
        let mut trunc = SKIPPABLE_MAGIC_START.to_le_bytes().to_vec();
        trunc.resize(len, 0);
        assert!(matches!(decompress(&trunc), Err(ZstdError::UnexpectedEof)));
    }

    // Truncated skippable payload.
    let mut trunc_payload = SKIPPABLE_MAGIC_START.to_le_bytes().to_vec();
    trunc_payload.extend_from_slice(&100u32.to_le_bytes());
    trunc_payload.extend_from_slice(b"only 10...");
    assert!(matches!(
        decompress(&trunc_payload),
        Err(ZstdError::UnexpectedEof)
    ));

    // Overflowing Frame_Size = u32::MAX must not OOM or wrap.
    let mut huge_skip = SKIPPABLE_MAGIC_END.to_le_bytes().to_vec();
    huge_skip.extend_from_slice(&u32::MAX.to_le_bytes());
    huge_skip.extend_from_slice(b"tiny");
    assert!(matches!(
        decompress(&huge_skip),
        Err(ZstdError::UnexpectedEof)
    ));
}

#[test]
fn raw_dictionary_roundtrip_all_levels_and_ratio() {
    let dict_content = br#"{"service":"payments-api","region":"us-east-1","currency":"USD","status":"completed","merchant_id":"merch_998877","metadata":{"version":2,"retries":0}}"#.repeat(8);
    let dict = Dictionary::from_raw(&dict_content);
    assert_eq!(dict.id(), 0);
    assert!(!dict.is_formatted());

    let small_payload = br#"{"service":"payments-api","region":"us-east-1","currency":"USD","status":"completed","merchant_id":"merch_998877","amount":4299,"metadata":{"version":2,"retries":0}}"#;
    let multi_block_payload: Vec<u8> = small_payload
        .iter()
        .copied()
        .cycle()
        .take(280_000)
        .collect();

    let mut comp = Compressor::new();
    let mut decomp = Decompressor::new();

    for &level in &[1, 3, 5, 9, 13, 16] {
        for payload in [
            &b""[..],
            &b"x"[..],
            &small_payload[..],
            &multi_block_payload[..],
        ] {
            let compressed = comp.compress_with_dict(payload, level, &dict).unwrap();
            let decoded = decomp.decompress_with_dict(&compressed, &dict).unwrap();
            assert_eq!(
                decoded,
                payload,
                "raw dict round-trip mismatch at level {level}, len={}",
                payload.len()
            );
        }
    }

    // Dictionary must shrink small shared-prefix payload significantly vs no-dict compression.
    let no_dict_size = compress(small_payload, 3).unwrap().len();
    let with_dict_size = compress_with_dict(small_payload, 3, &dict).unwrap().len();
    assert!(
        with_dict_size < no_dict_size,
        "expected raw dict ({with_dict_size}B) < no dict ({no_dict_size}B)"
    );

    // Reusable Compressor & Decompressor switch cleanly between dict and non-dict calls.
    let plain = comp.compress(small_payload, 3).unwrap();
    assert_eq!(decomp.decompress(&plain).unwrap(), small_payload);
}

#[test]
fn formatted_dictionary_roundtrip_dict_ids_and_mismatch_errors() {
    let content = br#"{"user":"alice","role":"admin","org":"acme-corp","permissions":["read","write","deploy"],"region":"eu-west-1"} "#.repeat(16);
    let payload = br#"{"user":"bob","role":"admin","org":"acme-corp","permissions":["read","write","deploy"],"region":"eu-west-1"} "#;

    // Exercise 0, 1-byte, 2-byte, and 4-byte Dictionary_ID encodings.
    for dict_id in [0u32, 0x42, 0x1234, 0xCAFE_BABE] {
        let dict_bytes = make_test_formatted_dict(dict_id, [1, 8, 32], &content);
        let dict = Dictionary::parse(&dict_bytes).unwrap();
        assert!(dict.is_formatted());
        assert_eq!(dict.id(), dict_id);

        for &level in &[1, 3, 5, 9, 13, 16] {
            let compressed = compress_with_dict(payload, level, &dict).unwrap();
            let decoded = decompress_with_dict(&compressed, &dict).unwrap();
            assert_eq!(
                decoded, payload,
                "formatted dict mismatch id={dict_id:#x} level={level}"
            );

            // Empty input with formatted dict also round-trips and enforces dict_id.
            let comp_empty = compress_with_dict(b"", level, &dict).unwrap();
            assert_eq!(decompress_with_dict(&comp_empty, &dict).unwrap(), b"");

            if dict_id != 0 {
                // Missing dictionary -> DictionaryMismatch { expected: dict_id, actual: 0 }
                assert!(matches!(
                    decompress(&compressed),
                    Err(ZstdError::DictionaryMismatch { expected, actual: 0 }) if expected == dict_id
                ));

                // Raw dictionary (id == 0) -> DictionaryMismatch
                let raw_dict = Dictionary::from_raw(&content);
                assert!(matches!(
                    decompress_with_dict(&compressed, &raw_dict),
                    Err(ZstdError::DictionaryMismatch { expected, actual: 0 }) if expected == dict_id
                ));

                // Wrong formatted dictionary -> DictionaryMismatch
                let wrong_id = dict_id ^ 0x11;
                let wrong_bytes = make_test_formatted_dict(wrong_id, [1, 8, 32], &content);
                let wrong_dict = Dictionary::parse(&wrong_bytes).unwrap();
                assert!(matches!(
                    decompress_with_dict(&compressed, &wrong_dict),
                    Err(ZstdError::DictionaryMismatch { expected, actual })
                        if expected == dict_id && actual == wrong_id
                ));
            }
        }
    }
}

#[test]
fn dictionary_boundary_crossing_and_window_eviction_safety() {
    // Test matches starting inside dictionary and crossing into frame output (both small
    // overlapping offsets < 16 and wide offsets >= 16, verifying wildcopy bounds!).
    let dict_bytes = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let dict = Dictionary::from_raw(dict_bytes);

    // 1. Overlapping small offset (offset=3, ml=16 -> starts 3 bytes from end of dict: "XYZ",
    //    crosses into frame and repeats "XYZXYZXYZXYZXYZX").
    for (offset, expected) in [
        (1usize, b"ZZZZZZZZZZZZZZZZ".to_vec()),
        (3usize, b"XYZXYZXYZXYZXYZX".to_vec()),
        (8usize, b"STUVWXYZSTUVWXYZ".to_vec()),
        (15usize, b"LMNOPQRSTUVWXYZL".to_vec()),
        (20usize, b"GHIJKLMNOPQRSTUV".to_vec()),
    ] {
        let mut frame = frame_header_prefix(0, Some(0x00), &[]); // wlog=10 (1024B)
        let blk = make_single_match_block(offset, 13); // ml=16
        push_block_header(&mut frame, true, 2, blk.len());
        frame.extend_from_slice(&blk);
        let decoded = decompress_with_dict(&frame, &dict).unwrap();
        assert_eq!(
            decoded, expected,
            "boundary-crossing match failed for offset={offset}"
        );
    }

    // 2. Offset crossing dict boundary with ml > offset for offset >= 16 (offset=18, ml=34).
    //    Last 18 bytes of dict: "IJKLMNOPQRSTUVWXYZ" (18B), repeated to 34B.
    {
        let mut frame = frame_header_prefix(0, Some(0x00), &[]);
        // ml_code=31 -> base 34, 0 extra bits -> ml=34
        let blk = make_single_match_block(18, 31);
        push_block_header(&mut frame, true, 2, blk.len());
        frame.extend_from_slice(&blk);
        let decoded = decompress_with_dict(&frame, &dict).unwrap();
        let expected: Vec<u8> = b"IJKLMNOPQRSTUVWXYZ"
            .iter()
            .copied()
            .cycle()
            .take(34)
            .collect();
        assert_eq!(decoded, expected);
    }

    // 3. Dictionary window eviction: wlog=10 (window_size = 1024).
    //    The dictionary stays reachable while the frame's output is <= window_size, so after
    //    1025 bytes a match referencing offset=1026 (into dict) must be rejected cleanly!
    {
        let mut frame = frame_header_prefix(0, Some(0x00), &[]); // wlog=10 (1024)
        push_block_header(&mut frame, false, 1, 512);
        frame.push(b'A');
        push_block_header(&mut frame, false, 1, 512);
        frame.push(b'B');
        push_block_header(&mut frame, false, 1, 1);
        frame.push(b'C');
        let blk = make_single_match_block(1026, 13);
        push_block_header(&mut frame, true, 2, blk.len());
        frame.extend_from_slice(&blk);
        assert!(matches!(
            decompress_with_dict(&frame, &dict),
            Err(ZstdError::CorruptData(_))
        ));
    }

    // 4. Cumulative max_output_size enforced on concatenated dictionary frames.
    let f = compress_with_dict(b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ", 3, &dict).unwrap();
    let mut concat = f.clone();
    concat.extend_from_slice(&f);
    assert_eq!(decompress_with_dict(&concat, &dict).unwrap().len(), 72);
    assert!(matches!(
        decompress_with_dict_and_limit(&concat, &dict, 71),
        Err(ZstdError::SizeLimit(_))
    ));
}

#[test]
fn golden_and_edge_case_frames() {
    // 1. 0-byte raw block + 0-byte RLE block + valid raw block in one frame.
    let mut f = frame_header_prefix(0, Some(7 << 3), &[]);
    push_block_header(&mut f, false, 0, 0); // 0-byte raw
    push_block_header(&mut f, false, 1, 0); // 0-byte RLE
    f.push(b'X'); // RLE always has 1 payload byte
    push_block_header(&mut f, true, 0, 2);
    f.extend_from_slice(b"ok");
    assert_eq!(decompress(&f).unwrap(), b"ok");

    // 2. 0-byte compressed block is invalid (missing literals header).
    let mut bad_zero_comp = frame_header_prefix(0, Some(7 << 3), &[]);
    push_block_header(&mut bad_zero_comp, true, 2, 0);
    assert!(decompress(&bad_zero_comp).is_err());

    // 3. Compressed block missing num_sequences byte is invalid.
    let mut missing_seq = frame_header_prefix(0, Some(7 << 3), &[]);
    let blk_no_seq = [0x08u8, b'A']; // raw lit "A", no seq count byte
    push_block_header(&mut missing_seq, true, 2, blk_no_seq.len());
    missing_seq.extend_from_slice(&blk_no_seq);
    assert!(matches!(
        decompress(&missing_seq),
        Err(ZstdError::UnexpectedEof)
    ));

    // 4. Compressed block with num_sequences=0 and extra trailing byte is invalid.
    let mut trail_seq = frame_header_prefix(0, Some(7 << 3), &[]);
    let blk_trail = [0x08u8, b'A', 0x00, 0xFF];
    push_block_header(&mut trail_seq, true, 2, blk_trail.len());
    trail_seq.extend_from_slice(&blk_trail);
    assert!(matches!(
        decompress(&trail_seq),
        Err(ZstdError::SequenceError(_))
    ));

    // 5. FHD Unused_bit (bit 4) set is accepted per RFC 8878 §3.1.1.1.1 / zstd 1.5.7.
    let mut f_unused = frame_header_prefix(1 << 4, Some(0x00), &[]);
    push_block_header(&mut f_unused, true, 0, 0);
    assert_eq!(decompress(&f_unused).unwrap(), b"");

    // 6. Single-segment frames with 1-byte, 2-byte (+256), 4-byte, and 8-byte FCS.
    let mut ss1 = frame_header_prefix(1 << 5, None, &[3]);
    push_block_header(&mut ss1, true, 0, 3);
    ss1.extend_from_slice(b"abc");
    assert_eq!(decompress(&ss1).unwrap(), b"abc");

    let mut ss2 = frame_header_prefix((1 << 6) | (1 << 5), None, &4u16.to_le_bytes()); // 256+4 = 260
    push_block_header(&mut ss2, true, 1, 260);
    ss2.push(b'K');
    assert_eq!(decompress(&ss2).unwrap(), vec![b'K'; 260]);

    let mut ss8 = frame_header_prefix((3 << 6) | (1 << 5), None, &5u64.to_le_bytes());
    push_block_header(&mut ss8, true, 0, 5);
    ss8.extend_from_slice(b"hello");
    assert_eq!(decompress(&ss8).unwrap(), b"hello");

    // 7. Max RFC 8878 window_log = 31 (2 GiB) accepted when explicitly configured.
    let mut max_win = frame_header_prefix(0, Some(21 << 3), &[]); // 1 << (10+21) = 1 << 31
    push_block_header(&mut max_win, true, 0, 0);
    assert!(matches!(
        decompress(&max_win),
        Err(ZstdError::WindowTooLarge(_))
    ));
    let mut decomp31 = Decompressor::new().with_max_window_log(31);
    assert_eq!(decomp31.decompress(&max_win).unwrap(), b"");

    // 8. Truncating a valid frame at EVERY byte offset returns an error cleanly (never panics).
    let valid = compress(&benchmark_repetitive_corpus(4096), 5).unwrap();
    for cut in 0..valid.len() {
        assert!(
            decompress(&valid[..cut]).is_err(),
            "expected error for truncation at {cut}/{}",
            valid.len()
        );
    }
}

// ── Phase 3D: Streaming & Ergonomic Public API Tests ─────────────────────────

/// Reader wrapper that delivers at most `max_chunk` bytes per `read` call and injects
/// periodic `ErrorKind::Interrupted` errors to exercise retry loops.
struct ChunkedReader<'a> {
    data: &'a [u8],
    pos: usize,
    max_chunk: usize,
    calls: usize,
    inject_eintr: bool,
}

impl<'a> ChunkedReader<'a> {
    fn new(data: &'a [u8], max_chunk: usize, inject_eintr: bool) -> Self {
        Self {
            data,
            pos: 0,
            max_chunk: max_chunk.max(1),
            calls: 0,
            inject_eintr,
        }
    }
}

impl Read for ChunkedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.inject_eintr && self.calls.is_multiple_of(19) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "simulated eintr",
            ));
        }
        let rem = self.data.len() - self.pos;
        if rem == 0 {
            return Ok(0);
        }
        let n = rem.min(self.max_chunk).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Writer wrapper that accepts at most `max_chunk` bytes per `write` call.
struct ChunkedWriter {
    out: Vec<u8>,
    max_chunk: usize,
}

impl ChunkedWriter {
    fn new(max_chunk: usize) -> Self {
        Self {
            out: Vec::new(),
            max_chunk: max_chunk.max(1),
        }
    }
}

impl Write for ChunkedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(self.max_chunk);
        self.out.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn make_streaming_corpus(size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let phrase = b"streaming-zstd-block-history-pattern-0123456789 ";
    while out.len() < size {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mode = (state >> 60) as u8;
        let rem = size - out.len();
        if mode < 10 {
            let take = phrase.len().min(rem);
            out.extend_from_slice(&phrase[..take]);
        } else if mode < 13 {
            let run = (((state >> 48) as usize % 64) + 1).min(rem);
            let b = ((state >> 32) as u8) & 0x7F;
            out.extend(std::iter::repeat_n(b, run));
        } else {
            let take = 16.min(rem);
            for i in 0..take {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                out.push(((state >> 56) as u8).wrapping_add(i as u8));
            }
        }
    }
    out
}

#[test]
fn streaming_partial_read_write_stress() {
    let inputs: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("tiny_1", vec![b'Q']),
        ("tiny_13", b"hello stream!".to_vec()),
        ("single_block", make_streaming_corpus(10_000)),
        ("multi_block", make_streaming_corpus(300_000)),
        ("multi_window_gt_1mib", make_streaming_corpus(1_200_000)),
    ];

    let chunk_sizes = [1usize, 3, 7, 64, 4096, 131_072, 200_000];

    for (name, data) in &inputs {
        // Test all required chunk sizes on small/medium inputs, and a full set on large inputs
        // (skipping 1-byte inner-writer/reader on 1.2 MiB only if slow; actually 1-byte slice
        // reads on compressed 1.2 MiB is only ~300K calls = ~5ms, so test EVERY size!).
        for &chunk in &chunk_sizes {
            let opts = if data.len() > 500_000 {
                // Force multiple sliding-window compactions (> 1 MiB over 128 KiB window).
                CompressOptions::new().level(3).window_log(17)
            } else {
                CompressOptions::new().level(3)
            };

            let mut enc = Encoder::with_options(ChunkedWriter::new(chunk), opts).unwrap();
            for part in data.chunks(chunk) {
                enc.write_all(part).unwrap();
            }
            let compressed = enc.finish().unwrap().out;

            // Decode with ChunkedReader + chunk-sized caller output buffer.
            let mut dec = Decoder::new(ChunkedReader::new(&compressed, chunk, chunk <= 64));
            let mut decoded = Vec::with_capacity(data.len());
            let mut read_buf = vec![0u8; chunk];
            loop {
                let n = dec.read(&mut read_buf).unwrap();
                if n == 0 {
                    break;
                }
                decoded.extend_from_slice(&read_buf[..n]);
            }
            assert_eq!(
                &decoded,
                data,
                "streaming mismatch for input={name} (len={}), chunk={chunk}",
                data.len()
            );

            // Verify whole-slice decoder also agrees identically.
            assert_eq!(
                &decompress(&compressed).unwrap(),
                data,
                "whole-slice decode mismatch for input={name}, chunk={chunk}"
            );
        }
    }
}

#[test]
fn streaming_explicit_flush_mid_stream_is_decodable_immediately() {
    let part1 = b"first flushed message with some repetition repetition repetition!\n";
    let part2 = b"second flushed message referencing first flushed message!\n";
    let part3 = b"final message before finish.\n";

    let mut enc = StreamEncoder::new(3).unwrap();
    let mut dec = StreamDecoder::new();

    let mut wire = Vec::new();
    let mut out_buf = [0u8; 64];
    let mut decoded = Vec::new();

    let feed_and_decode = |wire: &mut Vec<u8>, dec: &mut StreamDecoder, decoded: &mut Vec<u8>| {
        let mut pos = 0;
        let mut buf = [0u8; 32];
        while pos < wire.len() || dec.pending_output_len() > 0 {
            let p = dec.decompress_chunk(&wire[pos..], &mut buf).unwrap();
            pos += p.bytes_read;
            decoded.extend_from_slice(&buf[..p.bytes_written]);
            if p.bytes_read == 0 && p.bytes_written == 0 {
                break;
            }
        }
        assert_eq!(pos, wire.len());
        wire.clear();
    };

    // Write part1 and flush -> MUST decode immediately to part1 without finish!
    let mut p = 0;
    while p < part1.len() {
        let prog = enc.compress_chunk(&part1[p..], &mut out_buf).unwrap();
        p += prog.bytes_read;
        wire.extend_from_slice(&out_buf[..prog.bytes_written]);
    }
    loop {
        let n = enc.flush(&mut out_buf).unwrap();
        wire.extend_from_slice(&out_buf[..n]);
        if enc.pending_output_len() == 0 {
            break;
        }
    }
    assert!(!wire.is_empty(), "flush must emit frame header + block");
    feed_and_decode(&mut wire, &mut dec, &mut decoded);
    assert_eq!(decoded, part1);

    // Write part2 and flush -> MUST decode immediately to part1 + part2!
    p = 0;
    while p < part2.len() {
        let prog = enc.compress_chunk(&part2[p..], &mut out_buf).unwrap();
        p += prog.bytes_read;
        wire.extend_from_slice(&out_buf[..prog.bytes_written]);
    }
    loop {
        let n = enc.flush(&mut out_buf).unwrap();
        wire.extend_from_slice(&out_buf[..n]);
        if enc.pending_output_len() == 0 {
            break;
        }
    }
    feed_and_decode(&mut wire, &mut dec, &mut decoded);
    let mut expected = part1.to_vec();
    expected.extend_from_slice(part2);
    assert_eq!(decoded, expected);

    // Write part3 and finish -> completes stream cleanly with valid checksum.
    p = 0;
    while p < part3.len() {
        let prog = enc.compress_chunk(&part3[p..], &mut out_buf).unwrap();
        p += prog.bytes_read;
        wire.extend_from_slice(&out_buf[..prog.bytes_written]);
    }
    while !enc.is_finished() {
        let n = enc.finish(&mut out_buf).unwrap();
        wire.extend_from_slice(&out_buf[..n]);
    }
    feed_and_decode(&mut wire, &mut dec, &mut decoded);
    dec.finish().unwrap();
    expected.extend_from_slice(part3);
    assert_eq!(decoded, expected);

    // Also test flush() immediately followed by finish() with no trailing bytes (empty last block).
    let mut enc2 = Encoder::new(Vec::new(), 3).unwrap();
    enc2.write_all(part1).unwrap();
    enc2.flush().unwrap();
    let compressed2 = enc2.finish().unwrap();
    let mut dec2 = Decoder::new(&compressed2[..]);
    let mut out2 = Vec::new();
    dec2.read_to_end(&mut out2).unwrap();
    assert_eq!(out2, part1);
}

#[test]
fn streaming_concatenated_and_skippable_frames_via_decoder() {
    let mut wire = Vec::new();
    write_skippable_frame(b"leading-meta", 0, &mut wire).unwrap();

    // Frame 1: streaming no-FCS, checksum enabled
    let mut e1 = Encoder::with_options(
        Vec::new(),
        CompressOptions::new().level(1).content_checksum(true),
    )
    .unwrap();
    e1.write_all(b"frame-one-").unwrap();
    wire.extend_from_slice(&e1.finish().unwrap());

    write_skippable_frame(b"", 7, &mut wire).unwrap();

    // Frame 2: empty frame
    let e2 = Encoder::with_options(
        Vec::new(),
        CompressOptions::new()
            .level(3)
            .content_checksum(false)
            .pledged_src_size(0),
    )
    .unwrap();
    wire.extend_from_slice(&e2.finish().unwrap());

    // Frame 3: multi-block streaming frame with pledged size and checksum
    let payload3 = make_streaming_corpus(200_000);
    let mut e3 = Encoder::with_options(
        Vec::new(),
        CompressOptions::new()
            .level(5)
            .content_checksum(true)
            .pledged_src_size(payload3.len() as u64),
    )
    .unwrap();
    e3.write_all(&payload3).unwrap();
    wire.extend_from_slice(&e3.finish().unwrap());

    write_skippable_frame(b"trailing-metadata-1234567890", 15, &mut wire).unwrap();

    let mut expected = b"frame-one-".to_vec();
    expected.extend_from_slice(&payload3);

    // Decode with 1-byte and 7-byte chunked readers.
    for chunk in [1usize, 7, 4096] {
        let mut dec = Decoder::new(ChunkedReader::new(&wire, chunk, true));
        let mut out = Vec::new();
        let mut buf = vec![0u8; chunk];
        loop {
            let n = dec.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(
            out, expected,
            "concatenated streaming decode failed at chunk={chunk}"
        );
    }

    // Skippable-only stream decodes to empty cleanly.
    let mut skip_only = Vec::new();
    write_skippable_frame(b"only-skippable", 3, &mut skip_only).unwrap();
    let mut dec_skip = Decoder::new(ChunkedReader::new(&skip_only, 3, false));
    let mut out_skip = Vec::new();
    dec_skip.read_to_end(&mut out_skip).unwrap();
    assert!(out_skip.is_empty());
}

#[test]
fn streaming_dictionary_raw_and_formatted_and_options() {
    let dict_content = b"{\"service\":\"billing\",\"region\":\"us-east-1\",\"status\":\"ok\",\"currency\":\"USD\",\"tier\":\"enterprise\"}\n"
        .repeat(64);
    let raw_dict = Dictionary::from_raw(&dict_content);

    // Build a valid formatted dictionary.
    let mut freqs = [0u32; 256];
    for &b in &dict_content {
        freqs[b as usize] += 1;
    }
    let huff = HuffmanTable::from_frequencies(&freqs).unwrap();
    let huff_hdr = write_huffman_header(&huff).unwrap();
    let of_hdr = write_distribution_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY).unwrap();
    let ml_hdr =
        write_distribution_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY)
            .unwrap();
    let ll_hdr = write_distribution_table(
        &LITERALS_LENGTH_DEFAULT_NORM,
        LITERALS_LENGTH_DEFAULT_ACCURACY,
    )
    .unwrap();
    let mut fmt_bytes = Vec::new();
    fmt_bytes.extend_from_slice(&DICT_MAGIC.to_le_bytes());
    fmt_bytes.extend_from_slice(&0xCAFE_BABEu32.to_le_bytes());
    fmt_bytes.extend_from_slice(&huff_hdr);
    fmt_bytes.extend_from_slice(&of_hdr);
    fmt_bytes.extend_from_slice(&ml_hdr);
    fmt_bytes.extend_from_slice(&ll_hdr);
    for r in [1u32, 4, 8] {
        fmt_bytes.extend_from_slice(&r.to_le_bytes());
    }
    fmt_bytes.extend_from_slice(&dict_content);
    let formatted_dict = Dictionary::from_formatted(&fmt_bytes).unwrap();

    let small = br#"{"service":"billing","region":"us-east-1","status":"ok","id":1}"#;
    let large: Vec<u8> = small.iter().copied().cycle().take(400_000).collect();

    for dict in [&raw_dict, &formatted_dict] {
        for payload in [&b""[..], &small[..], &large[..]] {
            // Stream with small window_log = 15 (32 KiB) so large payload compacts past window!
            let enc_opts = CompressOptions::new()
                .level(5)
                .window_log(15)
                .dictionary(dict.clone());
            let mut enc = Encoder::with_options(Vec::new(), enc_opts).unwrap();
            for chunk in payload.chunks(777) {
                enc.write_all(chunk).unwrap();
            }
            let compressed = enc.finish().unwrap();

            // Decode via streaming Decoder<R> with 13-byte chunking
            let dec_opts = DecompressOptions::new().dictionary(dict.clone());
            let mut dec =
                Decoder::with_options(ChunkedReader::new(&compressed, 13, false), dec_opts);
            let mut decoded = Vec::new();
            dec.read_to_end(&mut decoded).unwrap();
            assert_eq!(decoded, payload);

            // Also verify one-shot Compressor::compress_with_options & Decompressor::decompress_with_options
            let mut comp = Compressor::new();
            let mut decomp = Decompressor::new();
            let one_shot_enc = comp
                .compress_with_options(
                    payload,
                    &CompressOptions::new()
                        .level(3)
                        .window_log(15)
                        .dictionary(dict.clone()),
                )
                .unwrap();
            let one_shot_dec = decomp
                .decompress_with_options(
                    &one_shot_enc,
                    &DecompressOptions::new().dictionary(dict.clone()),
                )
                .unwrap();
            assert_eq!(one_shot_dec, payload);
        }
    }

    // Wrong / missing dictionary rejected by streaming Decoder<R>
    let mut enc = Encoder::with_options(
        Vec::new(),
        CompressOptions::new().dictionary(formatted_dict.clone()),
    )
    .unwrap();
    enc.write_all(small).unwrap();
    let compressed = enc.finish().unwrap();

    let mut dec_no_dict = Decoder::new(&compressed[..]);
    let mut out = Vec::new();
    let err = dec_no_dict.read_to_end(&mut out).unwrap_err();
    let zerr = err.get_ref().unwrap().downcast_ref::<ZstdError>().unwrap();
    assert!(matches!(
        zerr,
        ZstdError::DictionaryMismatch {
            expected: 0xCAFE_BABE,
            actual: 0
        }
    ));
}

#[test]
fn streaming_error_handling_and_limits() {
    let payload = make_streaming_corpus(200_000);
    let mut enc = Encoder::with_options(
        Vec::new(),
        CompressOptions::new()
            .level(3)
            .window_log(18)
            .content_checksum(true),
    )
    .unwrap();
    enc.write_all(&payload).unwrap();
    let compressed = enc.finish().unwrap();

    // 1. Empty 0-byte stream -> UnexpectedEof
    let mut dec_empty = Decoder::new(&b""[..]);
    let mut buf = Vec::new();
    let err = dec_empty.read_to_end(&mut buf).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    // 2. Truncated stream at every byte boundary on a multi-block frame
    let short_payload = make_streaming_corpus(8192);
    let mut enc_short = Encoder::new(Vec::new(), 3).unwrap();
    enc_short.write_all(&short_payload).unwrap();
    let short_compressed = enc_short.finish().unwrap();
    for cut in 0..short_compressed.len() {
        let mut dec = Decoder::new(ChunkedReader::new(&short_compressed[..cut], 7, false));
        let mut out = Vec::new();
        assert!(
            dec.read_to_end(&mut out).is_err(),
            "expected truncation error at cut={cut}/{}",
            short_compressed.len()
        );
    }

    // 3. Corrupt checksum
    let mut bad_cksum = compressed.clone();
    let last = bad_cksum.len() - 1;
    bad_cksum[last] ^= 0xAA;
    let mut dec_cksum = Decoder::new(ChunkedReader::new(&bad_cksum, 64, false));
    let mut out = Vec::new();
    let err = dec_cksum.read_to_end(&mut out).unwrap_err();
    let zerr = err.get_ref().unwrap().downcast_ref::<ZstdError>().unwrap();
    assert!(matches!(zerr, ZstdError::ChecksumMismatch { .. }));

    // 4. max_window_log enforced mid-stream (frame uses window_log = 18 -> 256 KiB)
    let mut dec_win =
        Decoder::with_options(&compressed[..], DecompressOptions::new().max_window_log(17));
    let mut out = Vec::new();
    let err = dec_win.read_to_end(&mut out).unwrap_err();
    let zerr = err.get_ref().unwrap().downcast_ref::<ZstdError>().unwrap();
    assert!(matches!(zerr, ZstdError::WindowTooLarge(262_144)));

    // 5. max_output_size enforced mid-stream on a no-FCS streaming frame!
    let mut dec_lim = Decoder::with_options(
        ChunkedReader::new(&compressed, 1024, false),
        DecompressOptions::new().max_output_size(150_000),
    );
    let mut out = Vec::new();
    let err = dec_lim.read_to_end(&mut out).unwrap_err();
    let zerr = err.get_ref().unwrap().downcast_ref::<ZstdError>().unwrap();
    assert!(matches!(zerr, ZstdError::SizeLimit(n) if *n > 150_000));

    // Exact max_output_size succeeds!
    let mut dec_exact = Decoder::with_options(
        &compressed[..],
        DecompressOptions::new().max_output_size(payload.len()),
    );
    let mut out = Vec::new();
    dec_exact.read_to_end(&mut out).unwrap();
    assert_eq!(out, payload);

    // 6. Trailing garbage bytes rejected
    for trailing in [&[0x01u8][..], &[1, 2, 3], &[0xDE, 0xAD, 0xBE, 0xEF]] {
        let mut with_garbage = short_compressed.clone();
        with_garbage.extend_from_slice(trailing);
        let mut dec = Decoder::new(ChunkedReader::new(&with_garbage, 5, false));
        let mut out = Vec::new();
        assert!(dec.read_to_end(&mut out).is_err());
    }

    // 7. Invalid CompressOptions rejected cleanly
    assert!(Encoder::new(Vec::new(), 0).is_err());
    assert!(Encoder::new(Vec::new(), 23).is_err());
    assert!(Encoder::with_options(Vec::new(), CompressOptions::new().window_log(9)).is_err());
    assert!(Encoder::with_options(Vec::new(), CompressOptions::new().window_log(32)).is_err());

    // 8. into_inner returns underlying reader
    let dec = Decoder::new(&short_compressed[..]);
    assert_eq!(dec.into_inner(), &short_compressed[..]);
}

// ── Milestone 3: Negative Fast Levels, LDM, and Multi-Threading Tests ───────

#[test]
fn negative_fast_levels_roundtrip_and_bounds() {
    assert!(matches!(
        compress(b"x", -6),
        Err(ZstdError::InvalidLevel(-6))
    ));
    assert!(matches!(compress(b"x", 0), Err(ZstdError::InvalidLevel(0))));
    assert!(matches!(
        compress(b"x", 23),
        Err(ZstdError::InvalidLevel(23))
    ));

    let rep = make_streaming_corpus(300_000);
    let mut prng = Vec::with_capacity(150_000);
    let mut s = 0xDEAD_BEEF_CAFE_BABEu64;
    for _ in 0..150_000 {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        prng.push((s >> 56) as u8);
    }

    for level in -5..=-1 {
        for payload in [
            &b""[..],
            &b"a"[..],
            &b"hello negative fast!"[..],
            &rep[..],
            &prng[..],
        ] {
            let compressed = compress(payload, level).unwrap();
            let decoded = decompress(&compressed).unwrap();
            assert_eq!(decoded, payload, "negative level {level} roundtrip failed");

            let mut enc = Encoder::new(Vec::new(), level).unwrap();
            enc.write_all(payload).unwrap();
            let streamed = enc.finish().unwrap();
            assert_eq!(
                decompress(&streamed).unwrap(),
                payload,
                "streaming negative level {level} roundtrip failed"
            );
        }
        // Negative levels should still compress repetitive data substantially.
        let comp_rep = compress(&rep, level).unwrap();
        assert!(
            comp_rep.len() < rep.len() / 2,
            "negative level {level} failed to compress repetitive corpus: {} vs {}",
            comp_rep.len(),
            rep.len()
        );
    }
}

#[test]
fn long_distance_matching_large_repetitive_input() {
    // Construct a >5.5 MiB input with two identical 512 KiB chunks separated by 5 MiB of
    // incompressible pseudo-random bytes (exceeding default L1/L3 window_log = 19..21 = 0.5..2 MiB).
    let chunk_size = 512 * 1024;
    let gap_size = 5 * 1024 * 1024;
    let mut repeated = Vec::with_capacity(chunk_size);
    let mut s = 0x1357_9BDF_2468_ACE0u64;
    for _ in 0..chunk_size {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        repeated.push((s >> 56) as u8);
    }

    let mut data = Vec::with_capacity(chunk_size * 2 + gap_size);
    data.extend_from_slice(&repeated);
    for _ in 0..gap_size {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        data.push((s >> 56) as u8);
    }
    data.extend_from_slice(&repeated);

    let mut comp = Compressor::new();
    for level in [1, 3] {
        let without_ldm = comp
            .compress_with_options(&data, &CompressOptions::new().level(level))
            .unwrap();
        let with_ldm = comp
            .compress_with_options(
                &data,
                &CompressOptions::new()
                    .level(level)
                    .long_distance_matching(true),
            )
            .unwrap();

        assert_eq!(decompress(&with_ldm).unwrap(), data);
        // LDM should deduplicate almost the entire 512 KiB distant copy (> 450 KiB savings!).
        assert!(
            with_ldm.len() + 450_000 < without_ldm.len(),
            "LDM at level {level} did not deduplicate 5 MiB distant copy: ldm={} vs non-ldm={}",
            with_ldm.len(),
            without_ldm.len()
        );
    }

    // Also verify streaming Encoder with LDM enabled.
    let mut enc = Encoder::with_options(
        Vec::new(),
        CompressOptions::new().level(1).long_distance_matching(true),
    )
    .unwrap();
    for part in data.chunks(128 * 1024) {
        enc.write_all(part).unwrap();
    }
    let streamed_ldm = enc.finish().unwrap();
    assert_eq!(decompress(&streamed_ldm).unwrap(), data);
    assert!(
        streamed_ldm.len() < gap_size + chunk_size + 64 * 1024,
        "streaming LDM did not deduplicate 5 MiB distant copy: {}",
        streamed_ldm.len()
    );
}

#[test]
fn multithreaded_compression_roundtrip_and_streaming() {
    let payload = make_streaming_corpus(4 * 1024 * 1024);
    let dict =
        Dictionary::from_raw(&b"streaming-zstd-block-history-pattern-0123456789 ".repeat(64));

    let mut comp = Compressor::new();

    // 1. One-shot Compressor with workers(4) and workers(0) across empty, tiny, and multi-MB
    for workers in [0usize, 2, 4] {
        for data in [&b""[..], &b"tiny"[..], &payload[..]] {
            let opts = CompressOptions::new()
                .level(3)
                .workers(workers)
                .content_checksum(true)
                .pledged_src_size(data.len() as u64);
            let encoded = comp.compress_with_options(data, &opts).unwrap();
            assert_eq!(decompress(&encoded).unwrap(), data);

            // Also with dictionary
            let dict_opts = CompressOptions::new()
                .level(3)
                .workers(workers)
                .dictionary(dict.clone());
            let dict_enc = comp.compress_with_options(data, &dict_opts).unwrap();
            assert_eq!(decompress_with_dict(&dict_enc, &dict).unwrap(), data);
        }
    }

    // 2. Streaming Encoder with workers(4), partial writes, explicit flush, and pledged size
    let mut enc = Encoder::with_options(
        Vec::new(),
        CompressOptions::new()
            .level(3)
            .workers(4)
            .pledged_src_size(payload.len() as u64),
    )
    .unwrap();
    for (i, part) in payload.chunks(100_000).enumerate() {
        enc.write_all(part).unwrap();
        if i == 5 {
            enc.flush().unwrap();
        }
    }
    let streamed_mt = enc.finish().unwrap();
    assert_eq!(decompress(&streamed_mt).unwrap(), payload);
}

#[test]
fn test_review_regressions_api_and_safety() {
    use std::io::Write;
    use zstd_rs::decoder::DecodeLimits;
    use zstd_rs::decoder::sequences::{
        DecoderFseTables, SavedFseTable, decode_and_execute_sequences_with_dict,
    };
    use zstd_rs::fse::{FseDecodeEntry, FseDecodeTable};
    use zstd_rs::{
        CompressOptions, Compressor, Decoder, DecompressOptions, Decompressor, Encoder, MAGIC,
        StreamDecoder, StreamEncoder, ZstdError, compress_bound, decompress,
    };

    // 1. Root MAGIC re-export and saturating compress_bound
    assert_eq!(MAGIC, 0xFD2F_B528);
    assert_eq!(compress_bound(usize::MAX), usize::MAX);

    // 2. ZstdError derives Clone, PartialEq, Eq
    let e1 = ZstdError::InvalidLevel(99);
    let e2 = e1.clone();
    assert_eq!(e1, e2);
    assert_ne!(e1, ZstdError::UnexpectedEof);

    // 3. Debug impls on all public stateful codecs
    let comp = Compressor::new();
    let decomp = Decompressor::new();
    let s_enc = StreamEncoder::new(3).unwrap();
    let s_dec = StreamDecoder::new();
    let io_enc = Encoder::new(Vec::new(), 3).unwrap();
    let io_dec = Decoder::new(&[][..]);
    assert!(format!("{comp:?}").contains("Compressor"));
    assert!(format!("{decomp:?}").contains("Decompressor"));
    assert!(format!("{s_enc:?}").contains("StreamEncoder"));
    assert!(format!("{s_dec:?}").contains("StreamDecoder"));
    assert!(format!("{io_enc:?}").contains("Encoder"));
    assert!(format!("{io_dec:?}").contains("Decoder"));
    let auto_enc = io_enc.auto_finish();
    assert!(format!("{auto_enc:?}").contains("AutoFinishEncoder"));
    drop(auto_enc);

    // 4. Uncapped workers(usize::MAX) is safely clamped (no OS thread exhaustion)
    let payload = b"clamped parallel workers test payload! ".repeat(20_000);
    let mut comp = Compressor::new();
    let mt_max = comp
        .compress_with_options(
            &payload,
            &CompressOptions::new().level(1).workers(usize::MAX),
        )
        .unwrap();
    assert_eq!(decompress(&mt_max).unwrap(), payload);

    // 5. LDM on tiny inputs (< 64 bytes and < 4096 bytes) round-trips cleanly without huge allocs
    for len in [0usize, 1, 16, 63, 64, 512, 4095, 4096] {
        let tiny: Vec<u8> = (0..len).map(|i| (i * 31) as u8).collect();
        let c = comp
            .compress_with_options(
                &tiny,
                &CompressOptions::new().level(3).long_distance_matching(true),
            )
            .unwrap();
        assert_eq!(decompress(&c).unwrap(), tiny);

        let mut enc = Encoder::with_options(
            Vec::new(),
            CompressOptions::new().level(3).long_distance_matching(true),
        )
        .unwrap();
        enc.write_all(&tiny).unwrap();
        let cs = enc.finish().unwrap();
        assert_eq!(decompress(&cs).unwrap(), tiny);
    }

    // 6. decode_and_execute_sequences_with_dict rejects frame_start_out > output.len()
    let mut out = Vec::new();
    let mut rep = [1usize, 4, 8];
    let mut prev = DecoderFseTables::default();
    let err = decode_and_execute_sequences_with_dict(
        &[0x00],
        &[],
        &mut rep,
        &mut prev,
        DecodeLimits::default(),
        &[],
        10,
        false,
        &mut out,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ZstdError::CorruptData("frame_start_out exceeds output length")
    );

    // 7. SavedFseTable rejects crafted FseDecodeTable with invalid accuracy_log / len / num_bits
    let bad_acc = FseDecodeTable {
        accuracy_log: 9,
        table: vec![
            FseDecodeEntry {
                symbol: 0,
                num_bits: 0,
                base_line: 0,
                next_state: 0,
            };
            512
        ],
    };
    assert!(SavedFseTable::from_of_decode(&bad_acc).is_err());

    let bad_len = FseDecodeTable {
        accuracy_log: 5,
        table: vec![
            FseDecodeEntry {
                symbol: 0,
                num_bits: 0,
                base_line: 0,
                next_state: 0,
            };
            16
        ],
    };
    assert!(SavedFseTable::from_ll_decode(&bad_len).is_err());

    let bad_nbits = FseDecodeTable {
        accuracy_log: 5,
        table: vec![
            FseDecodeEntry {
                symbol: 0,
                num_bits: 6,
                base_line: 0,
                next_state: 0,
            };
            32
        ],
    };
    assert!(SavedFseTable::from_ml_decode(&bad_nbits).is_err());

    // 8. DecompressOptions::max_window_log and CompressOptions::window_log both use u8
    let c_opts = CompressOptions::new().window_log(16u8);
    let d_opts = DecompressOptions::new().max_window_log(16u8);
    assert_eq!(c_opts.get_window_log(), Some(16u8));
    assert_eq!(d_opts.get_max_window_log(), 16u8);
}
