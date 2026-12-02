//! Integration tests for zstd_rs.
//!
//! These tests verify round-trip correctness across a variety of data patterns
//! and compression levels.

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
    Compressor, DICT_MAGIC, Decompressor, Dictionary, compress, compress_bound, compress_with_dict,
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
    assert!(matches!(decompress(&below), Err(ZstdError::InvalidMagic(_))));

    let mut above = (SKIPPABLE_MAGIC_END + 1).to_le_bytes().to_vec();
    above.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(decompress(&above), Err(ZstdError::InvalidMagic(_))));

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
        for payload in [&b""[..], &b"x"[..], &small_payload[..], &multi_block_payload[..]] {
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
        assert_eq!(decoded, expected, "boundary-crossing match failed for offset={offset}");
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
        let expected: Vec<u8> = b"IJKLMNOPQRSTUVWXYZ".iter().copied().cycle().take(34).collect();
        assert_eq!(decoded, expected);
    }

    // 3. Dictionary window eviction: wlog=10 (window_size = 1024).
    //    After 1024 bytes of frame output (two 512B RLE blocks), frame_pos == 1024 == window_size,
    //    so a match referencing offset=1025 (into dict) must be rejected cleanly!
    {
        let mut frame = frame_header_prefix(0, Some(0x00), &[]); // wlog=10 (1024)
        push_block_header(&mut frame, false, 1, 512);
        frame.push(b'A');
        push_block_header(&mut frame, false, 1, 512);
        frame.push(b'B');
        let blk = make_single_match_block(1025, 13);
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
