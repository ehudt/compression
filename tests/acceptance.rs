//! Acceptance tests: interoperability with the standard `zstd` tool.
//!
//! Two directions are tested:
//!
//! 1. **Our compress → `zstd -d`**: we produce a byte stream that the reference
//!    implementation can decompress back to the original data.
//! 2. **`zstd -c` → our decompress**: we can correctly decode data that the
//!    reference implementation compressed.
//!
//! Both directions must agree byte-for-byte with the original input.
//!
//! The tests require `zstd` (≥ 1.4) to be present in PATH.  If the binary
//! cannot be found the entire module is skipped with an explanatory message
//! rather than failing, so the test suite remains usable in environments
//! without the tool.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use zstd_rs::error::ZstdError;
use zstd_rs::{
    CompressOptions, Decoder, DecompressOptions, Dictionary, Encoder, compress, compress_with_dict,
    decompress, decompress_with_dict, write_skippable_frame,
};

// ── Utilities ────────────────────────────────────────────────────────────────

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns a unique path in the system temp directory with the given suffix.
fn tmp_path(suffix: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "zstd_rs_accept_{}_{}{}",
        std::process::id(),
        id,
        suffix
    ))
}

/// RAII guard that deletes a file when dropped, even on panic.
struct TempFile(PathBuf);

impl TempFile {
    fn new(suffix: &str) -> Self {
        TempFile(tmp_path(suffix))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Check whether the `zstd` CLI is available.
///
/// Returns `None` when available, or `Some(skip_message)` when not found. When
/// `ZSTD_RS_REQUIRE_ZSTD` is set (as in CI), a missing binary is a failure, not a skip.
fn require_zstd() -> Option<&'static str> {
    let ok = Command::new("zstd")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        ok || std::env::var_os("ZSTD_RS_REQUIRE_ZSTD").is_none(),
        "ZSTD_RS_REQUIRE_ZSTD is set but no working `zstd` binary was found in PATH"
    );
    if ok {
        None
    } else {
        Some("zstd binary not found in PATH — skipping acceptance tests")
    }
}

/// Compress `data` with our library at `level`, then decompress with `zstd -d`
/// and assert the result equals `data`.
fn check_our_compress_system_decompress(data: &[u8], level: i32) {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let compressed = compress(data, level)
        .unwrap_or_else(|e| panic!("our compress failed at level {level}: {e}"));

    let zst = TempFile::new(".zst");
    std::fs::write(zst.path(), &compressed).expect("failed to write temp compressed file");

    let out = Command::new("zstd")
        .args(["-d", "--stdout", "--no-progress"])
        .arg(zst.path())
        .output()
        .expect("failed to spawn zstd");

    assert!(
        out.status.success(),
        "zstd -d failed (exit {:?}) for level {level}, {} input bytes.\nstderr:\n{}",
        out.status.code(),
        data.len(),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(
        out.stdout,
        data,
        "our_compress → zstd_decompress: data mismatch at level {level} ({} bytes)",
        data.len(),
    );
}

/// Compress `data` with `zstd` at `level`, then decompress with our library
/// and assert the result equals `data`.
fn check_system_compress_our_decompress(data: &[u8], level: i32) {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let raw = TempFile::new(".bin");
    let zst = TempFile::new(".bin.zst");
    std::fs::write(raw.path(), data).expect("failed to write temp input file");

    // zstd levels 20-22 need --ultra
    let mut cmd = Command::new("zstd");
    cmd.args(["--no-progress", "-f", "-q"]);
    if level >= 20 {
        cmd.arg("--ultra");
    }
    cmd.arg(format!("-{level}"))
        .arg("-o")
        .arg(zst.path())
        .arg(raw.path());

    let status = cmd.status().expect("failed to spawn zstd");
    assert!(
        status.success(),
        "zstd compression failed at level {level} for {} bytes",
        data.len(),
    );

    let compressed =
        std::fs::read(zst.path()).expect("failed to read zst file after zstd compression");

    let decompressed = decompress(&compressed)
        .unwrap_or_else(|e| panic!("our decompress failed for zstd-level-{level} output: {e}"));

    assert_eq!(
        decompressed,
        data,
        "system_compress → our_decompress: data mismatch at level {level} ({} bytes)",
        data.len(),
    );
}

// ── Corpus helpers ────────────────────────────────────────────────────────────

fn repetitive_text(n: usize) -> Vec<u8> {
    b"the quick brown fox jumps over the lazy dog. ".repeat(n / 45 + 1)[..n].to_vec()
}

fn sequential_bytes(n: usize) -> Vec<u8> {
    (0u8..=255).cycle().take(n).collect()
}

fn pseudo_random_bytes(n: usize) -> Vec<u8> {
    let mut state: u64 = 0xDEAD_BEEF_1234_5678;
    (0..n)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════════
// Direction 1: our compress → system zstd decompress
// ═══════════════════════════════════════════════════════════════════════════════

/// Empty input compresses to a valid zstd frame that `zstd -d` accepts.
#[test]
fn ours_to_zstd_empty() {
    check_our_compress_system_decompress(b"", 3);
}

/// Single-byte frames are handled correctly.
#[test]
fn ours_to_zstd_single_byte() {
    check_our_compress_system_decompress(b"Z", 3);
}

/// All-zeros run → RLE / short compressed block.
#[test]
fn ours_to_zstd_all_zeros() {
    check_our_compress_system_decompress(&vec![0u8; 10_000], 3);
}

/// Highly repetitive text — exercises Huffman + sequence paths.
#[test]
fn ours_to_zstd_repetitive_text() {
    check_our_compress_system_decompress(&repetitive_text(32_768), 3);
}

/// Sequential byte pattern — moderate compressibility.
#[test]
fn ours_to_zstd_sequential_bytes() {
    check_our_compress_system_decompress(&sequential_bytes(8_192), 1);
}

/// Pseudo-random data — should fall back to a raw block without expanding much.
#[test]
fn ours_to_zstd_pseudo_random() {
    check_our_compress_system_decompress(&pseudo_random_bytes(16_384), 1);
}

/// Data that crosses the 128 KiB block boundary → multi-block frame.
#[test]
fn ours_to_zstd_multi_block() {
    let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(7)) as u8).collect();
    check_our_compress_system_decompress(&data, 1);
}

/// Sweep levels 1–9: every level must produce valid output.
#[test]
fn ours_to_zstd_level_sweep() {
    let data = repetitive_text(4_096);
    for level in 1..=9 {
        check_our_compress_system_decompress(&data, level);
    }
}

/// High levels (10–19) — same correctness requirement.
#[test]
fn ours_to_zstd_high_levels() {
    let data = repetitive_text(4_096);
    for level in [10, 13, 16, 19] {
        check_our_compress_system_decompress(&data, level);
    }
}

/// Binary blob with all 256 byte values present.
#[test]
fn ours_to_zstd_all_byte_values() {
    let data: Vec<u8> = (0u8..=255).collect::<Vec<_>>().repeat(64);
    check_our_compress_system_decompress(&data, 3);
}

// ═══════════════════════════════════════════════════════════════════════════════
// Direction 2: system zstd compress → our decompress
// ═══════════════════════════════════════════════════════════════════════════════

/// Empty input compressed by the reference tool.
#[test]
fn zstd_to_ours_empty() {
    check_system_compress_our_decompress(b"", 3);
}

/// Single byte compressed by the reference tool.
#[test]
fn zstd_to_ours_single_byte() {
    check_system_compress_our_decompress(b"Z", 3);
}

/// All-zeros compressed by the reference tool (typically RLE block).
#[test]
fn zstd_to_ours_all_zeros() {
    check_system_compress_our_decompress(&vec![0u8; 10_000], 3);
}

/// Repetitive text compressed by reference at level 3.
#[test]
fn zstd_to_ours_repetitive_level3() {
    check_system_compress_our_decompress(&repetitive_text(32_768), 3);
}

/// Reference compressor at level 1 — fast mode.
#[test]
fn zstd_to_ours_repetitive_level1() {
    check_system_compress_our_decompress(&repetitive_text(32_768), 1);
}

/// Reference compressor at level 9 — higher ratio tables.
#[test]
fn zstd_to_ours_repetitive_level9() {
    check_system_compress_our_decompress(&repetitive_text(32_768), 9);
}

/// Reference compressor at level 19 — near-maximum ratio.
#[test]
fn zstd_to_ours_repetitive_level19() {
    check_system_compress_our_decompress(&repetitive_text(32_768), 19);
}

/// Multi-block data from the reference tool.
#[test]
fn zstd_to_ours_multi_block() {
    let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(7)) as u8).collect();
    check_system_compress_our_decompress(&data, 1);
}

/// Pseudo-random data (nearly incompressible) from the reference tool.
#[test]
fn zstd_to_ours_pseudo_random() {
    check_system_compress_our_decompress(&pseudo_random_bytes(16_384), 1);
}

/// Binary blob with all 256 byte values.
#[test]
fn zstd_to_ours_all_byte_values() {
    let data: Vec<u8> = (0u8..=255).collect::<Vec<_>>().repeat(64);
    check_system_compress_our_decompress(&data, 3);
}

/// Multi-block skewed 256-symbol data: forces 4-stream Huffman, two-state FSE Huffman
/// weights, treeless repeat Huffman blocks, and custom/repeat FSE sequence tables.
fn skewed_multiblock_256(n: usize) -> Vec<u8> {
    let mut state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        if i % 97 == 0 {
            out.push((i / 97) as u8);
        } else {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = (state >> 48) as u16;
            let b = if r < 30000 {
                b'a' + (r % 8) as u8
            } else if r < 55000 {
                b'a' + (r % 26) as u8
            } else {
                (r & 0xFF) as u8
            };
            out.push(b);
        }
    }
    out
}

#[test]
fn ours_to_zstd_skewed_multiblock_256_huffman_and_fse() {
    let data = skewed_multiblock_256(280_000);
    for level in [1, 3, 6, 9] {
        check_our_compress_system_decompress(&data, level);
    }
}

#[test]
fn zstd_to_ours_skewed_multiblock_256_huffman_and_fse() {
    let data = skewed_multiblock_256(280_000);
    for level in [1, 3, 9, 15] {
        check_system_compress_our_decompress(&data, level);
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Phase 3C RFC 8878 Interop: Multi-Frame, Skippable Frames & Dictionaries
// ═══════════════════════════════════════════════════════════════════════════════

fn zstd_compress_bytes(
    data: &[u8],
    level: i32,
    dict_path: Option<&Path>,
    extra_args: &[&str],
) -> Vec<u8> {
    let raw = TempFile::new(".in");
    let zst = TempFile::new(".zst");
    std::fs::write(raw.path(), data).expect("write input");
    let mut cmd = Command::new("zstd");
    cmd.args(["--no-progress", "-f", "-q"]);
    if level >= 20 {
        cmd.arg("--ultra");
    }
    cmd.arg(format!("-{level}"));
    if let Some(dp) = dict_path {
        cmd.arg("-D").arg(dp);
    }
    cmd.args(extra_args)
        .arg("-o")
        .arg(zst.path())
        .arg(raw.path());
    let out = cmd.output().expect("spawn zstd compress");
    assert!(
        out.status.success(),
        "zstd compress failed at level {level}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(zst.path()).expect("read compressed")
}

fn zstd_decompress_bytes(compressed: &[u8], dict_path: Option<&Path>) -> Vec<u8> {
    let zst = TempFile::new(".zst");
    std::fs::write(zst.path(), compressed).expect("write zst");
    let mut cmd = Command::new("zstd");
    cmd.args(["-d", "--stdout", "--no-progress", "-q"]);
    if let Some(dp) = dict_path {
        cmd.arg("-D").arg(dp);
    }
    cmd.arg(zst.path());
    let out = cmd.output().expect("spawn zstd -d");
    assert!(
        out.status.success(),
        "zstd -d failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Train a real RFC 8878 formatted dictionary using `zstd --train` on structured JSON/log records.
fn train_zstd_dict(seed_tag: &str, max_dict_bytes: usize) -> (TempFile, Dictionary) {
    let dir = tmp_path("_train_dir");
    std::fs::create_dir_all(&dir).expect("create train dir");
    let mut sample_paths = Vec::new();
    for i in 0..80usize {
        let p = dir.join(format!("sample_{i}.json"));
        let record = format!(
            "{{\"tag\":\"{seed_tag}\",\"event_id\":{},\"service\":\"checkout-service\",\"region\":\"us-west-2\",\"currency\":\"USD\",\"status\":\"completed\",\"sku\":\"item_{}\",\"latency_ms\":{},\"flags\":[\"v2\",\"audited\"]}}\n",
            10_000 + i,
            i % 9,
            (i * 13) % 250
        );
        std::fs::write(&p, record.repeat(4)).expect("write sample");
        sample_paths.push(p);
    }

    let dict_file = TempFile::new(".dict");
    let mut cmd = Command::new("zstd");
    cmd.args([
        "--train",
        &format!("--maxdict={max_dict_bytes}"),
        "-q",
        "-o",
    ])
    .arg(dict_file.path());
    for p in &sample_paths {
        cmd.arg(p);
    }
    let out = cmd.output().expect("spawn zstd --train");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "zstd --train failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dict_bytes = std::fs::read(dict_file.path()).expect("read trained dict");
    let dict = Dictionary::from_formatted(&dict_bytes)
        .unwrap_or_else(|e| panic!("failed to parse zstd --train dictionary: {e}"));
    assert!(dict.is_formatted());
    assert_ne!(dict.id(), 0);
    (dict_file, dict)
}

#[test]
fn interop_concatenated_multi_frame_two_way() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let parts: &[&[u8]] = &[
        b"First concatenated frame payload! ",
        b"",
        &repetitive_text(4096),
        &pseudo_random_bytes(2048),
        b"Final frame tail.",
    ];
    let expected: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();

    // Direction 1: zstd concatenated frames -> our decompress
    let mut zstd_concat = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let lvl = [1, 3, 9, 3, 16][i];
        zstd_concat.extend_from_slice(&zstd_compress_bytes(part, lvl, None, &[]));
    }
    assert_eq!(decompress(&zstd_concat).unwrap(), expected);

    // Direction 2: our concatenated frames -> zstd -d
    let mut our_concat = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let lvl = [1, 3, 5, 9, 16][i];
        our_concat.extend_from_slice(&compress(part, lvl).unwrap());
    }
    assert_eq!(zstd_decompress_bytes(&our_concat, None), expected);
}

#[test]
fn interop_skippable_frames_two_way() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let p1 = b"before skippable / ";
    let p2 = repetitive_text(2048);
    let mut expected = Vec::new();
    expected.extend_from_slice(p1);
    expected.extend_from_slice(&p2);

    // Mix skippable frames with both zstd-produced and our-produced frames.
    let mut stream = Vec::new();
    write_skippable_frame(b"leading-header-metadata", 0, &mut stream).unwrap();
    stream.extend_from_slice(&zstd_compress_bytes(p1, 3, None, &[]));
    write_skippable_frame(b"interleaved-index", 7, &mut stream).unwrap();
    stream.extend_from_slice(&compress(&p2, 9).unwrap());
    write_skippable_frame(b"trailing-signature", 15, &mut stream).unwrap();

    assert_eq!(decompress(&stream).unwrap(), expected);
    assert_eq!(zstd_decompress_bytes(&stream, None), expected);

    // Skippable-only stream -> empty output in both our decoder and zstd -d.
    let mut skip_only = Vec::new();
    write_skippable_frame(b"skippable only", 3, &mut skip_only).unwrap();
    write_skippable_frame(b"", 12, &mut skip_only).unwrap();
    assert_eq!(decompress(&skip_only).unwrap(), b"");
    assert_eq!(zstd_decompress_bytes(&skip_only, None), b"");
}

#[test]
fn interop_raw_dictionary_two_way_levels() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let raw_dict_bytes = br#"{"service":"inventory","warehouse":"eu-central-1","currency":"EUR","status":"reserved","sku":"SKU-987654","details":{"bin":"A12","priority":"standard"}} "#.repeat(32);
    let dict_file = TempFile::new(".rawdict");
    std::fs::write(dict_file.path(), &raw_dict_bytes).expect("write raw dict");
    let dict = Dictionary::parse(&raw_dict_bytes).unwrap();
    assert!(!dict.is_formatted());
    assert_eq!(dict.id(), 0);

    let small = br#"{"service":"inventory","warehouse":"eu-central-1","currency":"EUR","status":"reserved","sku":"SKU-987654","qty":7,"details":{"bin":"A12","priority":"standard"}} "#;
    let multi_block: Vec<u8> = small.iter().copied().cycle().take(280_000).collect();

    for &level in &[1, 3, 5, 9, 13, 16] {
        for payload in [&b""[..], &b"A"[..], &small[..], &multi_block[..]] {
            // zstd -D -> ours
            let from_zstd = zstd_compress_bytes(payload, level, Some(dict_file.path()), &[]);
            let dec_ours = decompress_with_dict(&from_zstd, &dict).unwrap_or_else(|e| {
                panic!(
                    "raw dict zstd->ours failed at level {level}, len={}: {e}",
                    payload.len()
                )
            });
            assert_eq!(dec_ours, payload);

            // ours -> zstd -d -D
            let from_ours = compress_with_dict(payload, level, &dict).unwrap_or_else(|e| {
                panic!(
                    "raw dict our compress failed at level {level}, len={}: {e}",
                    payload.len()
                )
            });
            let dec_zstd = zstd_decompress_bytes(&from_ours, Some(dict_file.path()));
            assert_eq!(
                dec_zstd,
                payload,
                "raw dict ours->zstd mismatch at level {level}, len={}",
                payload.len()
            );
        }
    }
}

#[test]
fn interop_formatted_trained_dictionary_two_way_levels_and_errors() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let (dict_file, dict) = train_zstd_dict("orders-v1", 8192);
    let (_other_file, other_dict) = train_zstd_dict("billing-v2", 8192);
    assert_ne!(dict.id(), other_dict.id());

    let small = br#"{"tag":"orders-v1","event_id":99999,"service":"checkout-service","region":"us-west-2","currency":"USD","status":"completed","sku":"item_4","latency_ms":42,"flags":["v2","audited"]}\n"#;
    let medium = small.repeat(12);
    let multi_block: Vec<u8> = small.iter().copied().cycle().take(280_000).collect();

    for &level in &[1, 3, 5, 9, 13, 16] {
        for payload in [
            &b""[..],
            &b"Z"[..],
            &small[..],
            &medium[..],
            &multi_block[..],
        ] {
            // zstd -D trained.dict -> ours
            let from_zstd = zstd_compress_bytes(payload, level, Some(dict_file.path()), &[]);
            let dec_ours = decompress_with_dict(&from_zstd, &dict).unwrap_or_else(|e| {
                panic!(
                    "trained dict zstd->ours failed at level {level}, len={}: {e}",
                    payload.len()
                )
            });
            assert_eq!(dec_ours, payload);

            // ours -> zstd -d -D trained.dict
            let from_ours = compress_with_dict(payload, level, &dict).unwrap_or_else(|e| {
                panic!(
                    "trained dict our compress failed at level {level}, len={}: {e}",
                    payload.len()
                )
            });
            let dec_zstd = zstd_decompress_bytes(&from_ours, Some(dict_file.path()));
            assert_eq!(
                dec_zstd,
                payload,
                "trained dict ours->zstd mismatch at level {level}, len={}",
                payload.len()
            );
        }
    }

    // --no-dictID frame from zstd still decodes with our formatted dictionary.
    let no_did = zstd_compress_bytes(&medium, 3, Some(dict_file.path()), &["--no-dictID"]);
    assert_eq!(decompress_with_dict(&no_did, &dict).unwrap(), medium);

    // Concatenated frames + skippable frame using trained dictionary (two-way).
    let mut concat = Vec::new();
    concat.extend_from_slice(&compress_with_dict(small, 3, &dict).unwrap());
    write_skippable_frame(b"dict-stream-sep", 4, &mut concat).unwrap();
    concat.extend_from_slice(&zstd_compress_bytes(
        &medium,
        9,
        Some(dict_file.path()),
        &[],
    ));
    let mut expected_concat = small.to_vec();
    expected_concat.extend_from_slice(&medium);
    assert_eq!(
        decompress_with_dict(&concat, &dict).unwrap(),
        expected_concat
    );
    assert_eq!(
        zstd_decompress_bytes(&concat, Some(dict_file.path())),
        expected_concat
    );

    // Dictionary ID mismatch error cases on a zstd -D trained.dict frame.
    let zstd_with_id = zstd_compress_bytes(&medium, 3, Some(dict_file.path()), &[]);
    assert!(matches!(
        decompress(&zstd_with_id),
        Err(ZstdError::DictionaryMismatch { expected, actual: 0 }) if expected == dict.id()
    ));
    let raw_dict = Dictionary::from_raw(dict.content());
    assert!(matches!(
        decompress_with_dict(&zstd_with_id, &raw_dict),
        Err(ZstdError::DictionaryMismatch { expected, actual: 0 }) if expected == dict.id()
    ));
    assert!(matches!(
        decompress_with_dict(&zstd_with_id, &other_dict),
        Err(ZstdError::DictionaryMismatch { expected, actual })
            if expected == dict.id() && actual == other_dict.id()
    ));
}

// ── Phase 3D: Streaming Interop with System `zstd` ───────────────────────────

/// Run `zstd` over stdin -> stdout so it emits genuine streaming (no-FCS) frames.
fn zstd_stream_compress_stdin(data: &[u8], level: i32, dict_path: Option<&Path>) -> Vec<u8> {
    let mut cmd = Command::new("zstd");
    cmd.args([&format!("-{level}"), "--stdout", "-q", "-c"]);
    if let Some(dp) = dict_path {
        cmd.arg("-D").arg(dp);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn zstd");
    let mut stdin = child.stdin.take().unwrap();
    let payload = data.to_vec();
    let writer_thread = std::thread::spawn(move || {
        stdin
            .write_all(&payload)
            .expect("failed to write stdin to zstd");
    });
    let out = child.wait_with_output().expect("failed to wait on zstd");
    writer_thread.join().unwrap();
    assert!(
        out.status.success(),
        "zstd stdin compress failed (level {level}): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
fn interop_streaming_encoder_to_zstd_and_zstd_stdin_to_decoder() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let empty: Vec<u8> = Vec::new();
    let tiny = b"streaming interop tiny payload".to_vec();
    let multi_block: Vec<u8> = b"The quick brown fox jumps over the lazy dog. 0123456789\n"
        .iter()
        .copied()
        .cycle()
        .take(300_000)
        .collect();
    let multi_window: Vec<u8> = (0usize..1_100_000)
        .map(|i| {
            let block = i / 64;
            let off = i % 64;
            b"streaming-multi-window-interop-test-payload-abcdefghijklmnopqrst"[off]
                .wrapping_add((block % 17) as u8)
        })
        .collect();

    // 1. Our Encoder<W> (including mid-stream flush, custom small window_log, no-FCS & pledged-FCS) -> zstd -d
    for &level in &[1, 3, 5, 9, 13, 16, 19, 22] {
        for (label, data) in [
            ("empty", &empty),
            ("tiny", &tiny),
            ("multi_block", &multi_block),
        ] {
            // No-FCS streaming with mid-stream flush
            let mut enc = Encoder::new(Vec::new(), level).unwrap();
            let mid = data.len() / 2;
            enc.write_all(&data[..mid]).unwrap();
            enc.flush().unwrap();
            enc.write_all(&data[mid..]).unwrap();
            let compressed = enc.finish().unwrap();

            let decoded = zstd_decompress_bytes(&compressed, None);
            assert_eq!(
                &decoded, data,
                "Encoder->zstd -d mismatch at level {level}, case {label}"
            );
        }
    }

    // Multi-window (>1 MiB) with small window_log = 15 (32 KiB) forcing many compactions -> zstd -d
    let mut enc_mw = Encoder::with_options(
        Vec::new(),
        CompressOptions::new()
            .level(3)
            .window_log(15)
            .content_checksum(true),
    )
    .unwrap();
    for chunk in multi_window.chunks(4096) {
        enc_mw.write_all(chunk).unwrap();
    }
    let compressed_mw = enc_mw.finish().unwrap();
    assert_eq!(zstd_decompress_bytes(&compressed_mw, None), multi_window);

    // 2. zstd stdin -> stdout (no-FCS streaming frames!) -> our Decoder<R>
    for &level in &[1, 3, 9, 16] {
        for (label, data) in [
            ("empty", &empty),
            ("tiny", &tiny),
            ("multi_block", &multi_block),
            ("multi_window", &multi_window),
        ] {
            let from_zstd = zstd_stream_compress_stdin(data, level, None);

            // Decode via Decoder<R> using small 73-byte reads to stress partial-read boundaries.
            let mut dec = Decoder::new(&from_zstd[..]);
            let mut decoded = Vec::with_capacity(data.len());
            let mut buf = [0u8; 73];
            loop {
                let n = dec.read(&mut buf).unwrap_or_else(|e| {
                    panic!("Decoder failed on zstd stdin stream (level {level}, {label}): {e}")
                });
                if n == 0 {
                    break;
                }
                decoded.extend_from_slice(&buf[..n]);
            }
            assert_eq!(
                &decoded, data,
                "zstd stdin -> Decoder mismatch at level {level}, case {label}"
            );
        }
    }
}

#[test]
fn interop_streaming_dictionary_two_way() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let (dict_file, dict) = train_zstd_dict("stream-dict-v1", 8192);
    let sample = br#"{"tag":"stream-dict-v1","event_id":77777,"service":"checkout-service","region":"us-west-2","currency":"USD","status":"completed","sku":"item_4","latency_ms":42,"flags":["v2","audited"]}\n"#;
    let multi_block: Vec<u8> = sample.iter().copied().cycle().take(320_000).collect();

    for &level in &[1, 3, 9, 13] {
        for payload in [&b""[..], &sample[..], &multi_block[..]] {
            // Our streaming Encoder with trained dictionary -> zstd -d -D
            let mut enc = Encoder::with_options(
                Vec::new(),
                CompressOptions::new()
                    .level(level)
                    .window_log(16)
                    .dictionary(dict.clone()),
            )
            .unwrap();
            for chunk in payload.chunks(4096) {
                enc.write_all(chunk).unwrap();
            }
            let compressed = enc.finish().unwrap();
            assert_eq!(
                zstd_decompress_bytes(&compressed, Some(dict_file.path())),
                payload
            );

            // zstd stdin streaming with -D -> our Decoder with dictionary
            let from_zstd = zstd_stream_compress_stdin(payload, level, Some(dict_file.path()));
            let mut dec = Decoder::with_options(
                &from_zstd[..],
                DecompressOptions::new().dictionary(dict.clone()),
            );
            let mut out = Vec::new();
            dec.read_to_end(&mut out).unwrap();
            assert_eq!(out, payload);
        }
    }
}

#[test]
fn interop_negative_fast_levels_two_way() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    let rep = b"negative fast level zstd interop test payload 0123456789!\n".repeat(4096);
    let mut prng = Vec::with_capacity(140_000);
    let mut s = 0x5555_AAAA_1234_5678u64;
    for _ in 0..140_000 {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        prng.push((s >> 56) as u8);
    }

    for level in -5..=-1 {
        let fast_arg = format!("--fast={}", -level);
        for payload in [&b""[..], &b"z"[..], &rep[..], &prng[..]] {
            // Our negative level -> zstd -d
            let ours = compress(payload, level).unwrap();
            assert_eq!(
                zstd_decompress_bytes(&ours, None),
                payload,
                "ours level {level} -> zstd -d failed"
            );

            // zstd --fast=N -> our decompress
            let mut child = Command::new("zstd")
                .args([fast_arg.as_str(), "-c"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn zstd --fast");
            child.stdin.as_mut().unwrap().write_all(payload).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "zstd {fast_arg} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                decompress(&output.stdout).unwrap(),
                payload,
                "zstd {fast_arg} -> our decompress failed"
            );
        }
    }
}

#[test]
fn interop_ldm_and_multithreaded_to_zstd() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }

    // 1. LDM (>4 MiB distant copy) -> zstd -d
    let mut chunk = Vec::with_capacity(256 * 1024);
    let mut s = 0xFACE_B00C_1234_9876u64;
    for _ in 0..(256 * 1024) {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        chunk.push((s >> 56) as u8);
    }
    let mut ldm_data = Vec::with_capacity(5 * 1024 * 1024);
    ldm_data.extend_from_slice(&chunk);
    for _ in 0..(4 * 1024 * 1024 + 512 * 1024) {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        ldm_data.push((s >> 56) as u8);
    }
    ldm_data.extend_from_slice(&chunk);

    let mut comp = zstd_rs::Compressor::new();
    let ldm_comp = comp
        .compress_with_options(
            &ldm_data,
            &CompressOptions::new().level(1).long_distance_matching(true),
        )
        .unwrap();
    assert_eq!(zstd_decompress_bytes(&ldm_comp, None), ldm_data);

    // 2. Multi-threaded (one-shot and streaming) -> zstd -d
    let mt_data = b"multithreaded zstd_rs frame interop payload line 0123456789\n".repeat(60_000);
    let mt_oneshot = comp
        .compress_with_options(&mt_data, &CompressOptions::new().level(3).workers(4))
        .unwrap();
    assert_eq!(zstd_decompress_bytes(&mt_oneshot, None), mt_data);

    let mut enc =
        Encoder::with_options(Vec::new(), CompressOptions::new().level(3).workers(0)).unwrap();
    enc.write_all(&mt_data).unwrap();
    let mt_streamed = enc.finish().unwrap();
    assert_eq!(zstd_decompress_bytes(&mt_streamed, None), mt_data);
}

/// Worker output is one frame whose jobs reach into each other's data, with and without
/// long-distance matching and a dictionary; `zstd -d` decodes all of it.
#[test]
fn interop_workers_single_frame_across_jobs() {
    if let Some(msg) = require_zstd() {
        eprintln!("SKIP: {msg}");
        return;
    }
    // Text-like records with a random field, repeated in blocks so jobs find matches before them.
    let noise = pseudo_random_bytes(1 << 20);
    let mut data = Vec::new();
    let mut i = 0;
    while data.len() < 6_000_000 {
        let field = noise[i % noise.len()];
        data.extend_from_slice(format!("record {i:07} value {field:03} status ok\n").as_bytes());
        i = (i * 7 + 13) % 300_000;
    }
    let (dict_file, dict) = train_zstd_dict("workers-v1", 8192);

    for level in [-1, 1, 3, 7, 12, 16, 19] {
        let options = CompressOptions::new().level(level).workers(4);
        let one_shot = zstd_rs::Compressor::new()
            .compress_with_options(&data, &options)
            .unwrap();
        assert_eq!(
            zstd_decompress_bytes(&one_shot, None),
            data,
            "level {level}"
        );

        let with_dict = options.clone().dictionary(dict.clone());
        let one_shot = zstd_rs::Compressor::new()
            .compress_with_options(&data, &with_dict)
            .unwrap();
        assert_eq!(
            zstd_decompress_bytes(&one_shot, Some(dict_file.path())),
            data,
            "level {level} with dictionary"
        );
        let mut enc = Encoder::with_options(Vec::new(), with_dict).unwrap();
        for chunk in data.chunks(1_234_567) {
            enc.write_all(chunk).unwrap();
            enc.flush().unwrap();
        }
        assert_eq!(
            zstd_decompress_bytes(&enc.finish().unwrap(), Some(dict_file.path())),
            data,
            "level {level} streamed with dictionary"
        );
    }

    // A repeat whose source is in the job before, found only by long-distance matching.
    let half = pseudo_random_bytes(6 << 20);
    let mut ldm_data = half.clone();
    ldm_data.extend_from_slice(&half);
    let ldm = zstd_rs::Compressor::new()
        .compress_with_options(
            &ldm_data,
            &CompressOptions::new()
                .level(3)
                .window_log(23)
                .long_distance_matching(true)
                .workers(4),
        )
        .unwrap();
    assert!(ldm.len() < half.len() + half.len() / 16);
    assert_eq!(zstd_decompress_bytes(&ldm, None), ldm_data);
}
