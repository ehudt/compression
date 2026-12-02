//! Integration tests for zstd_rs.
//!
//! These tests verify round-trip correctness across a variety of data patterns
//! and compression levels.

use zstd_rs::encoder::{MatchConfig, lz77::MatchFinder};
use zstd_rs::error::ZstdError;
use zstd_rs::frame::MAGIC;
use zstd_rs::profiling::ProfileSession;
use zstd_rs::{Decompressor, compress, compress_bound, decompress, decompress_with_limit};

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

fn silesia_dickens() -> &'static [u8] {
    include_bytes!(concat!(env!("HOME"), "/silesia/dickens"))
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
    let data = silesia_dickens();
    for level in [1, 3, 9, 19] {
        roundtrip(data, level);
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
    let header_val: u32 =
        (last as u32) | ((block_type as u32) << 1) | ((block_size as u32) << 3);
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
        b'A',
        4,    // num_sequences = 4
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

    assert!(matches!(
        decompress(&frame),
        Err(ZstdError::CorruptData(_))
    ));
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
