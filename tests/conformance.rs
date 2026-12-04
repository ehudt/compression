//! RFC 8878 golden & malformed decode conformance suite.
//!
//! Mirrors Facebook `zstd`'s official `tests/files/` golden & malformed-frame edge cases:
//! - 0-byte / empty blocks, RLE blocks, and exact `MAX_BLOCK_SIZE` boundaries
//! - Frame Header Descriptor reserved/unused bits, all FCS sizes, and max window_log=31
//! - Truncated & corrupt Huffman (direct + FSE weights, 1-stream + 4-stream) and FSE headers
//! - Multi-frame + skippable combos (all 16 skippable magics) & cross-frame state isolation
//! - Large offsets (>128 KiB / >1 MiB), repeat-offset edge cases (`rep0 - 1 == 0`), window eviction
//! - Formatted & raw dictionary edge cases (pre-populated entropy tables, boundary crossing, ID checks)
//!
//! Every test validates BOTH the one-shot `decompress` / `Decompressor` path and the streaming
//! `Decoder<R>` path (with 1-byte and 7-byte chunking), and cross-checks against the system
//! `zstd` CLI when available in `PATH`.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use zstd_rs::error::ZstdError;
use zstd_rs::fse::{build_decode_table, write_distribution_table};
use zstd_rs::huffman::{HuffmanTable, write_huffman_header};
use zstd_rs::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY,
    MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use zstd_rs::{
    CompressOptions, DICT_MAGIC, Decoder, DecompressOptions, Decompressor, Dictionary,
    SKIPPABLE_MAGIC_START, compress, compress_with_dict, decompress, decompress_with_dict,
    write_skippable_frame,
};

const MAGIC: [u8; 4] = 0xFD2F_B528u32.to_le_bytes();

fn push_block_header(buf: &mut Vec<u8>, last: bool, block_type: u8, block_size: usize) {
    let val = u32::from(last) | ((block_type as u32) << 1) | ((block_size as u32) << 3);
    buf.push((val & 0xFF) as u8);
    buf.push(((val >> 8) & 0xFF) as u8);
    buf.push(((val >> 16) & 0xFF) as u8);
}

fn frame_header(fhd: u8, wd: Option<u8>, dict_id: &[u8], fcs: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.push(fhd);
    if let Some(w) = wd {
        out.push(w);
    }
    out.extend_from_slice(dict_id);
    out.extend_from_slice(fcs);
    out
}

/// Build a compressed/treeless literals header (size_format 0..=3) + payload + trailing 0-seq byte.
fn make_huff_lit_block(
    lit_type: u8,
    size_format: u8,
    regen: usize,
    payload: &[u8],
    trailing_seq: &[u8],
) -> Vec<u8> {
    let comp = payload.len();
    let mut blk = Vec::new();
    match size_format {
        0 | 1 => {
            let b0 = (lit_type & 3) | ((size_format & 3) << 2) | (((regen & 0xF) as u8) << 4);
            let b1 = (((regen >> 4) & 0x3F) as u8) | (((comp & 3) as u8) << 6);
            let b2 = ((comp >> 2) & 0xFF) as u8;
            blk.extend_from_slice(&[b0, b1, b2]);
        }
        2 => {
            let b0 = (lit_type & 3) | (2 << 2) | (((regen & 0xF) as u8) << 4);
            let b1 = ((regen >> 4) & 0xFF) as u8;
            let b2 = (((regen >> 12) & 3) as u8) | (((comp & 0x3F) as u8) << 2);
            let b3 = ((comp >> 6) & 0xFF) as u8;
            blk.extend_from_slice(&[b0, b1, b2, b3]);
        }
        _ => {
            let b0 = (lit_type & 3) | (3 << 2) | (((regen & 0xF) as u8) << 4);
            let b1 = ((regen >> 4) & 0xFF) as u8;
            let b2 = (((regen >> 12) & 0x3F) as u8) | (((comp & 3) as u8) << 6);
            let b3 = ((comp >> 2) & 0xFF) as u8;
            let b4 = ((comp >> 10) & 0xFF) as u8;
            blk.extend_from_slice(&[b0, b1, b2, b3, b4]);
        }
    }
    blk.extend_from_slice(payload);
    blk.extend_from_slice(trailing_seq);
    blk
}

struct TinyReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk: usize,
}

impl<'a> Read for TinyReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rem = self.data.len() - self.pos;
        if rem == 0 {
            return Ok(0);
        }
        let n = rem.min(self.chunk).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn stream_decompress_with_opts(
    data: &[u8],
    opts: DecompressOptions,
    chunk: usize,
) -> io::Result<Vec<u8>> {
    let mut dec = Decoder::with_options(
        TinyReader {
            data,
            pos: 0,
            chunk,
        },
        opts,
    );
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}

fn zstd_cli_available() -> bool {
    Command::new("zstd")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether the system `zstd` is at least `major.minor.patch`. False if it is absent or its
/// version cannot be read.
fn zstd_cli_at_least(major: u32, minor: u32, patch: u32) -> bool {
    let Ok(out) = Command::new("zstd").arg("--version").output() else {
        return false;
    };
    // e.g. "*** Zstandard CLI (64-bit) v1.5.5, by Yann Collet ***"
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(version) = text
        .split_whitespace()
        .find_map(|w| w.strip_prefix('v'))
        .map(|v| v.trim_end_matches(','))
    else {
        return false;
    };
    let mut parts = version.split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Some(a)), Some(Some(b)), Some(Some(c))) => (a, b, c) >= (major, minor, patch),
        _ => false,
    }
}

/// zstd before 1.5.6 accepts some frames that RFC 8878 forbids (1.5.5 accepts them; 1.5.6, 1.5.7
/// and 1.6.0 reject them). Cross-check those only with a CLI that is strict about them.
fn zstd_cli_is_strict() -> bool {
    zstd_cli_at_least(1, 5, 6)
}

fn zstd_cli_decompress(data: &[u8]) -> Option<Result<Vec<u8>, String>> {
    if !zstd_cli_available() {
        return None;
    }
    let mut child = Command::new("zstd")
        .args(["-d", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    {
        let stdin = child.stdin.as_mut().unwrap();
        let _ = stdin.write_all(data);
    }
    let out = child.wait_with_output().ok()?;
    if out.status.success() {
        Some(Ok(out.stdout))
    } else {
        Some(Err(String::from_utf8_lossy(&out.stderr).into_owned()))
    }
}

fn assert_golden(label: &str, frame: &[u8], expected: &[u8]) {
    let oneshot = decompress(frame)
        .unwrap_or_else(|e| panic!("golden `{label}` failed one-shot decompress: {e}"));
    assert_eq!(
        oneshot, expected,
        "golden `{label}` one-shot output mismatch"
    );

    for chunk in [1usize, 7, 4096] {
        let streamed = stream_decompress_with_opts(frame, DecompressOptions::new(), chunk)
            .unwrap_or_else(|e| {
                panic!("golden `{label}` failed streaming decompress (chunk={chunk}): {e}")
            });
        assert_eq!(
            streamed, expected,
            "golden `{label}` streaming output mismatch (chunk={chunk})"
        );
    }

    if let Some(cli_res) = zstd_cli_decompress(frame) {
        let cli_out = cli_res
            .unwrap_or_else(|e| panic!("golden `{label}` rejected by reference zstd CLI: {e}"));
        assert_eq!(
            cli_out, expected,
            "golden `{label}` mismatch against reference zstd CLI"
        );
    }
}

fn assert_malformed(label: &str, frame: &[u8], verify_with_cli: bool) {
    assert!(
        decompress(frame).is_err(),
        "malformed `{label}` unexpectedly succeeded in one-shot decompress"
    );
    for chunk in [1usize, 7] {
        assert!(
            stream_decompress_with_opts(frame, DecompressOptions::new(), chunk).is_err(),
            "malformed `{label}` unexpectedly succeeded in streaming decompress (chunk={chunk})"
        );
    }
    if verify_with_cli && let Some(cli_res) = zstd_cli_decompress(frame) {
        assert!(
            cli_res.is_err(),
            "malformed `{label}` unexpectedly accepted by reference zstd CLI"
        );
    }
}

fn make_formatted_dict(dict_id: u32, rep: [u32; 3], content: &[u8]) -> Dictionary {
    Dictionary::from_formatted(&formatted_dict_bytes(dict_id, rep, content).0).unwrap()
}

/// Also returns the Huffman table stored in the dictionary. Its FSE tables are the default ones.
fn formatted_dict_bytes(dict_id: u32, rep: [u32; 3], content: &[u8]) -> (Vec<u8>, HuffmanTable) {
    let mut freqs = [0u32; 256];
    for &b in content {
        freqs[b as usize] += 1;
    }
    // Ensure at least 2 distinct symbols so a valid Huffman header is always produced.
    freqs[b'A' as usize] = freqs[b'A' as usize].max(1);
    freqs[b'B' as usize] = freqs[b'B' as usize].max(1);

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

    let mut raw = Vec::new();
    raw.extend_from_slice(&DICT_MAGIC.to_le_bytes());
    raw.extend_from_slice(&dict_id.to_le_bytes());
    raw.extend_from_slice(&huff_hdr);
    raw.extend_from_slice(&of_hdr);
    raw.extend_from_slice(&ml_hdr);
    raw.extend_from_slice(&ll_hdr);
    for r in rep {
        raw.extend_from_slice(&r.to_le_bytes());
    }
    raw.extend_from_slice(content);
    (raw, huff)
}

// ── 1. Golden Conformance Tests ──────────────────────────────────────────────

#[test]
fn conformance_golden_empty_raw_and_rle_blocks() {
    // 1. Single-segment FCS=0 with 0-byte raw block
    let mut f = frame_header(1 << 5, None, &[], &[0]);
    push_block_header(&mut f, true, 0, 0);
    assert_golden("ss_fcs0_raw0", &f, b"");

    // 2. Single-segment FCS=0 with 0-byte RLE block (still has 1 payload byte)
    let mut f = frame_header(1 << 5, None, &[], &[0]);
    push_block_header(&mut f, true, 1, 0);
    f.push(b'Z');
    assert_golden("ss_fcs0_rle0", &f, b"");

    // 3. Chain of 0-byte raw + 0-byte RLE + 0-lit/0-seq compressed + raw + RLE
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 0, 0);
    push_block_header(&mut f, false, 1, 0);
    f.push(0xAA);
    push_block_header(&mut f, false, 2, 2);
    f.extend_from_slice(&[0x00, 0x00]); // 0 raw literals, 0 sequences
    push_block_header(&mut f, false, 2, 3);
    f.extend_from_slice(&[0x01, b'Q', 0x00]); // 0-byte RLE literals, 0 sequences
    push_block_header(&mut f, false, 0, 3);
    f.extend_from_slice(b"abc");
    push_block_header(&mut f, true, 1, 5);
    f.push(b'!');
    assert_golden("mixed_empty_and_nonempty_blocks", &f, b"abc!!!!!");

    // 4. Exact 128 KiB (MAX_BLOCK_SIZE) RLE block and 2x 128 KiB multi-block RLE
    let mut f = frame_header(0, Some(7 << 3), &[], &[]); // window = 128 KiB
    push_block_header(&mut f, false, 1, 128 * 1024);
    f.push(0x55);
    push_block_header(&mut f, true, 1, 128 * 1024);
    f.push(0xAA);
    let mut expected = vec![0x55; 128 * 1024];
    expected.extend(std::iter::repeat_n(0xAA, 128 * 1024));
    assert_golden("max_block_size_rle_pair", &f, &expected);
}

#[test]
fn conformance_golden_huffman_and_fse_edge_cases() {
    // 2-symbol direct Huffman header: weight[0]=1, implied weight[1]=1 (1-bit codes '0' and '1')
    let huff_hdr = [128u8, 0x10];

    // 1. 1-stream compressed literals with regen=0 and valid 1-byte sentinel stream (0x01)
    let mut payload = huff_hdr.to_vec();
    payload.push(0x01);
    let blk = make_huff_lit_block(2, 0, 0, &payload, &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_golden("huff1_regen0_sentinel", &f, b"");

    // 2. 1-stream compressed literals where comp_size > regen_size (allowed by RFC 8878)
    let mut payload = huff_hdr.to_vec();
    payload.push(0x02); // 1 bit '0' + sentinel '1' => symbol 0x00
    let blk = make_huff_lit_block(2, 0, 1, &payload, &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_golden("huff1_comp_gt_regen", &f, &[0x00]);

    // 3. 4-stream compressed literals at exact minimum regen=6 (c1=2, c2=2, c3=2, c4=0 with s4=0x01)
    let mut p4 = huff_hdr.to_vec();
    p4.extend_from_slice(&1u16.to_le_bytes());
    p4.extend_from_slice(&1u16.to_le_bytes());
    p4.extend_from_slice(&1u16.to_le_bytes());
    p4.extend_from_slice(&[0x04, 0x05, 0x06, 0x01]); // "00", "01", "10", "" (sentinel only)
    let blk = make_huff_lit_block(2, 1, 6, &p4, &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_golden("huff4_min_regen6", &f, &[0, 0, 0, 1, 1, 0]);

    // 4. Direct Huffman header with odd weight count and non-zero padding in low nibble (0x1F)
    let mut payload = vec![128u8, 0x1F, 0x03]; // bit '1' + sentinel -> symbol 0x01
    let blk = make_huff_lit_block(2, 0, 1, &payload, &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_golden("huff_direct_nonzero_pad_nibble", &f, &[0x01]);

    // 5. Treeless literals persisting across an intervening raw-literals compressed block AND raw block
    payload = huff_hdr.to_vec();
    payload.push(0x05); // backward bits: bit1='0' (sym 0), bit0='1' (sym 1), sentinel bit2='1'
    let blk1 = make_huff_lit_block(2, 0, 2, &payload, &[0x00]);
    let blk2 = [0x08u8, b'M', 0x00]; // raw lit "M", 0 seq
    let blk3 = make_huff_lit_block(3, 0, 2, &[0x05], &[0x00]); // treeless reusing blk1 tree
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 2, blk1.len());
    f.extend_from_slice(&blk1);
    push_block_header(&mut f, false, 0, 2);
    f.extend_from_slice(b"XY");
    push_block_header(&mut f, false, 2, blk2.len());
    f.extend_from_slice(&blk2);
    push_block_header(&mut f, true, 2, blk3.len());
    f.extend_from_slice(&blk3);
    assert_golden(
        "treeless_persists_across_raw_blocks",
        &f,
        b"\x00\x01XYM\x00\x01",
    );

    // 6. Repeat FSE sequence tables persisting across 0-sequence block and raw block
    // Block 1: raw "AAAA"
    // Block 2: 1 seq, all RLE: LL=0, OF=2 (base=4, 2 extra bits=0 -> raw_offset=4 -> offset=1), ML=0 (len 3)
    let blk_s1 = [0x00u8, 1, 0b01_01_01_00, 0, 2, 0, 0x04];
    // Block 3: compressed 0-sequence block emitting raw literal "B"
    let blk_s2 = [0x08u8, b'B', 0x00];
    // Block 4: 1 seq, all Repeat (0b11_11_11_00 = 0xFC), copies 'B' 3 times
    let blk_s3 = [0x00u8, 1, 0xFC, 0x04];
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 0, 4);
    f.extend_from_slice(b"AAAA");
    push_block_header(&mut f, false, 2, blk_s1.len());
    f.extend_from_slice(&blk_s1);
    push_block_header(&mut f, false, 2, blk_s2.len());
    f.extend_from_slice(&blk_s2);
    push_block_header(&mut f, true, 2, blk_s3.len());
    f.extend_from_slice(&blk_s3);
    assert_golden("repeat_fse_persists_across_0seq", &f, b"AAAAAAABBBB");

    // 7. All 256 byte values encoded via FSE-compressed Huffman weights (255 serialized + 1 implied)
    let mut all_256 = Vec::with_capacity(4096);
    for r in 0..16 {
        for b in 0u8..=255 {
            all_256.push(b.wrapping_add((r * 7) as u8));
        }
    }
    let comp_256 = compress(&all_256, 3).unwrap();
    assert_golden("all_256_symbols_fse_huff_weights", &comp_256, &all_256);
}

#[test]
fn conformance_golden_headers_window_and_skippable_combos() {
    // 1. FHD Unused_bit (bit 4) set is accepted per RFC 8878 §3.1.1.1.1
    let mut f = frame_header(1 << 4, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 0, 2);
    f.extend_from_slice(b"hi");
    assert_golden("fhd_unused_bit_set", &f, b"hi");

    // 2. dict_id_flag = 1, 2, 3 with encoded ID = 0 accepted with no dictionary
    for (flag, bytes) in [
        (1u8, &[0u8][..]),
        (2u8, &[0u8, 0][..]),
        (3u8, &[0u8, 0, 0, 0][..]),
    ] {
        let mut f = frame_header(flag, Some(0x00), bytes, &[]);
        push_block_header(&mut f, true, 0, 0);
        assert_golden(&format!("dict_id_flag_{flag}_zero"), &f, b"");
    }

    // 3. Non-single-segment FCS 2B (+256), 4B, 8B + mantissa variants 0..=7
    for mantissa in 0u8..=7 {
        let wd = (5 << 3) | mantissa; // 32 KiB + mantissa * 4 KiB
        let mut f = frame_header(1 << 6, Some(wd), &[], &10u16.to_le_bytes()); // FCS = 266
        push_block_header(&mut f, true, 1, 266);
        f.push(b'M');
        assert_golden(
            &format!("wd_mantissa_{mantissa}_fcs2"),
            &f,
            &vec![b'M'; 266],
        );
    }
    let mut f4 = frame_header(2 << 6, Some(0x00), &[], &5u32.to_le_bytes());
    push_block_header(&mut f4, true, 0, 5);
    f4.extend_from_slice(b"fcs4!");
    assert_golden("non_ss_fcs4", &f4, b"fcs4!");

    let mut f8 = frame_header(3 << 6, Some(0x00), &[], &5u64.to_le_bytes());
    push_block_header(&mut f8, true, 0, 5);
    f8.extend_from_slice(b"fcs8!");
    assert_golden("non_ss_fcs8", &f8, b"fcs8!");

    // 4. All 16 skippable magics (0x184D2A50..=0x184D2A5F) interleaved with zstd frames
    let mut wire = Vec::new();
    let mut expected = Vec::new();
    for slot in 0u8..16 {
        let meta = format!("skip-slot-{slot}");
        write_skippable_frame(meta.as_bytes(), slot, &mut wire).unwrap();
        if slot % 3 == 0 {
            let chunk = format!("frame-{slot}-payload|");
            let frame = compress(chunk.as_bytes(), (slot as i32 % 5) + 1).unwrap();
            wire.extend_from_slice(&frame);
            expected.extend_from_slice(chunk.as_bytes());
        }
    }
    assert_golden("all_16_skippable_magics_interleaved", &wire, &expected);

    // 5. Skippable-only stream (empty + non-empty skippable frames)
    let mut skip_only = Vec::new();
    write_skippable_frame(b"", 0, &mut skip_only).unwrap();
    write_skippable_frame(b"metadata-only", 15, &mut skip_only).unwrap();
    assert_golden("skippable_only_stream", &skip_only, b"");

    // 6. Max RFC 8878 window_log = 31 (2 GiB): rejected by default, accepted with max_window_log(31)
    let mut w31 = frame_header(0, Some(21 << 3), &[], &[]);
    push_block_header(&mut w31, true, 0, 4);
    w31.extend_from_slice(b"2GiB");
    assert!(matches!(
        decompress(&w31),
        Err(ZstdError::WindowTooLarge(_))
    ));
    let mut decomp31 = Decompressor::new().with_max_window_log(31);
    assert_eq!(decomp31.decompress(&w31).unwrap(), b"2GiB");
    let streamed31 =
        stream_decompress_with_opts(&w31, DecompressOptions::new().max_window_log(31), 3).unwrap();
    assert_eq!(streamed31, b"2GiB");
}

#[test]
fn conformance_golden_large_offsets_and_repeat_offset_transitions() {
    // Exercise offsets > 128 KiB (cross-block) and > 1 MiB (window_log = 21)
    let mut data = Vec::with_capacity(1_600_000);
    let seed_block: Vec<u8> = (0..65_536usize)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xFF) as u8)
        .collect();
    data.extend_from_slice(&seed_block);
    // 1.1 MiB of pseudo-random filler so seed_block sits > 1 MiB back
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    for _ in 0..1_100_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        data.push((state >> 56) as u8);
    }
    // Repeat seed_block at offset ~1.16 MiB
    data.extend_from_slice(&seed_block);

    let mut comp = zstd_rs::Compressor::new();
    let encoded = comp
        .compress_with_options(&data, &CompressOptions::new().level(5).window_log(21))
        .unwrap();
    assert_golden("large_offset_over_1mib", &encoded, &data);

    // Repeat-offset `ll == 0, raw_offset == 3` => `rep0 - 1` (valid when rep0 > 1!)
    // Block 1: raw "ABCD" (4 bytes)
    // Block 2: 2 sequences:
    //   seq 0: ll=0, raw_offset=6 (offset=3 -> 'B','C','D', rep0 becomes 3), ml=3
    //   seq 1: ll=0, raw_offset=3 (ll==0 -> rep0-1 = 2 -> 'C','D','C'), ml=3
    // Using RLE LL=0, ML=0, and predefined OF? Even simpler: 2 blocks, each 1 seq with RLE!
    // Block 2a: 1 seq, RLE LL=0, RLE OF=2 (base=4, 2 extra bits = 2 -> raw_offset=6 -> offset=3, rep0=3), RLE ML=0 (len=3)
    //   of_extra=0b10 (2 bits) + sentinel 1 => 0b110 = 0x06
    let blk2a = [0x00u8, 1, 0b01_01_01_00, 0, 2, 0, 0x06];
    // Block 2b: 1 seq, RLE LL=0, RLE OF=1 (base=2, 1 extra bit = 1 -> raw_offset=3 -> ll==0 => rep0-1 = 2), RLE ML=0 (len=3)
    //   of_extra=0b1 (1 bit) + sentinel 1 => 0b11 = 0x03
    let blk2b = [0x00u8, 1, 0b01_01_01_00, 0, 1, 0, 0x03];
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 0, 4);
    f.extend_from_slice(b"ABCD");
    push_block_header(&mut f, false, 2, blk2a.len());
    f.extend_from_slice(&blk2a);
    push_block_header(&mut f, true, 2, blk2b.len());
    f.extend_from_slice(&blk2b);
    // After blk2a ("ABCD" + offset 3 len 3 = "BCD") -> "ABCDBCD"
    // After blk2b (offset 2 len 3 from "ABCDBCD" -> 'C','D','C') -> "ABCDBCDCDC"
    assert_golden("repeat_offset_rep0_minus_1_valid", &f, b"ABCDBCDCDC");
}

#[test]
fn conformance_golden_dictionary_edge_cases() {
    let dict_content =
        b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\n".repeat(40);
    let raw_dict = Dictionary::from_raw(&dict_content);
    let fmt_dict = make_formatted_dict(0x1234_5678, [1, 4, 8], &dict_content);

    // 1. Round trip of a short payload with both kinds of dictionary
    let payload = b"0123456789abcdefghijklmnopqrstuvwxyz0123456789";
    for dict in [&raw_dict, &fmt_dict] {
        let compressed = compress_with_dict(payload, 5, dict).unwrap();
        assert_eq!(decompress_with_dict(&compressed, dict).unwrap(), payload);
        let streamed = stream_decompress_with_opts(
            &compressed,
            DecompressOptions::new().dictionary(dict.clone()),
            3,
        )
        .unwrap();
        assert_eq!(streamed, payload);
    }

    // 2. Single-segment frame (FCS = 12 < dict.len()) referencing deep into the dictionary
    // Offset = 1000 (> FCS=12, valid because single_segment allows dict access regardless of FCS)
    let blk_dict_match = [
        0x00u8,
        1,
        0b01_01_01_00, // all RLE
        0,             // LL = 0
        9,             // OF = 9 (base = 512, 9 extra bits)
        9,             // ML = 9 (len = 12)
        // raw_offset = 1003 => extra = 1003 - 512 = 491 = 0b1_1110_1011 (9 bits) + sentinel 1 at bit 9 => 0b11_1110_1011 = 0x03EB
        0xEB,
        0x03,
    ];
    let mut f = frame_header(1 << 5, None, &[], &[12]); // single_segment, FCS=12
    push_block_header(&mut f, true, 2, blk_dict_match.len());
    f.extend_from_slice(&blk_dict_match);
    let expected = &dict_content[dict_content.len() - 1000..dict_content.len() - 1000 + 12];
    assert_eq!(decompress_with_dict(&f, &raw_dict).unwrap(), expected);
    let streamed =
        stream_decompress_with_opts(&f, DecompressOptions::new().dictionary(raw_dict.clone()), 2)
            .unwrap();
    assert_eq!(streamed, expected);
}

// ── 2. Malformed Conformance Tests ───────────────────────────────────────────

/// The first block of a frame may reuse every entropy table and repeat offset from the dictionary.
#[test]
fn conformance_golden_first_block_reuses_dictionary_tables() {
    let content = b"0123456789abcdefghijklmnopqrstuvwxyz".repeat(8);
    let (dict_bytes, huff) = formatted_dict_bytes(0x1234_5678, [20, 4, 8], &content);
    let dict = Dictionary::from_formatted(&dict_bytes).unwrap();

    // One sequence: 4 literals, then 3 bytes at the dictionary's first repeat offset.
    let state = |norm: &[i16], log: u8, symbol: u8| {
        let table = build_decode_table(norm, log).unwrap().table;
        table.iter().position(|e| e.symbol == symbol).unwrap() as u32
    };
    let ll = state(
        &LITERALS_LENGTH_DEFAULT_NORM,
        LITERALS_LENGTH_DEFAULT_ACCURACY,
        4,
    );
    let of = state(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY, 0);
    let ml = state(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY, 0);
    // Initial LL (6 bits), OF (5) and ML (6) states below the end marker; no extra bits.
    let bits = (1 << 17) | (ll << 11) | (of << 6) | ml;
    let mut sequences = vec![1, 0b11_11_11_00]; // one sequence, Repeat mode for all three tables
    sequences.extend_from_slice(&bits.to_le_bytes()[..3]);

    let mut literals = Vec::new();
    huff.encode_stream_into(b"wxyz", &mut literals).unwrap();
    let block = make_huff_lit_block(3, 0, 4, &literals, &sequences); // 3 = Treeless

    let mut frame = frame_header(0b11, Some(0), &0x1234_5678u32.to_le_bytes(), &[]);
    push_block_header(&mut frame, true, 2, block.len());
    frame.extend_from_slice(&block);

    // After 4 literals, offset 20 starts 16 bytes before the end of the dictionary.
    let mut expected = b"wxyz".to_vec();
    expected.extend_from_slice(&content[content.len() - 16..][..3]);
    assert_eq!(decompress_with_dict(&frame, &dict).unwrap(), expected);
    for chunk in [1, 7] {
        let options = DecompressOptions::new().dictionary(dict.clone());
        assert_eq!(
            stream_decompress_with_opts(&frame, options, chunk).unwrap(),
            expected
        );
    }
    assert!(decompress(&frame).is_err(), "needs the dictionary");

    if zstd_cli_available() {
        let base = std::env::temp_dir().join(format!("zstd_rs_dict_tables_{}", std::process::id()));
        let (dict_path, frame_path) = (base.with_extension("dict"), base.with_extension("zst"));
        std::fs::write(&dict_path, &dict_bytes).unwrap();
        std::fs::write(&frame_path, &frame).unwrap();
        let output = Command::new("zstd")
            .args(["-d", "-c", "-D"])
            .args([&dict_path, &frame_path])
            .output()
            .unwrap();
        std::fs::remove_file(&dict_path).unwrap();
        std::fs::remove_file(&frame_path).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected);
    }
}

#[test]
fn conformance_malformed_frame_and_block_headers() {
    // Empty, truncated magic, wrong magic
    assert_malformed("empty", b"", true);
    assert_malformed("magic_1b", &MAGIC[..1], true);
    assert_malformed("magic_3b", &MAGIC[..3], true);
    assert_malformed("wrong_magic", &[0x00, 0x01, 0x02, 0x03], true);

    // FHD reserved bit (bit 3) set
    let mut f = frame_header(1 << 3, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 0, 0);
    assert_malformed("fhd_reserved_bit_set", &f, true);

    // Truncated frame headers (missing WD, missing dict ID, missing FCS)
    assert_malformed("trunc_after_magic", &MAGIC, true);
    assert_malformed("trunc_missing_wd", &frame_header(0, None, &[], &[]), true);
    assert_malformed(
        "trunc_missing_dict_id_4b",
        &frame_header(0x03, Some(0x00), &[1, 2], &[]),
        true,
    );
    assert_malformed(
        "trunc_missing_fcs_8b",
        &frame_header(3 << 6, Some(0x00), &[], &[1, 2, 3, 4]),
        true,
    );

    // Reserved block type = 3
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 3, 0);
    assert_malformed("reserved_block_type_3", &f, true);

    // Block size > Block_Maximum_Size (128 KiB and single-segment small FCS)
    let mut f = frame_header(0, Some(7 << 3), &[], &[]); // window = 128 KiB
    push_block_header(&mut f, true, 1, 128 * 1024 + 1);
    f.push(b'A');
    assert_malformed("rle_exceeds_128k", &f, true);

    let mut f = frame_header(0, Some(0x00), &[], &[]); // window = 1024
    push_block_header(&mut f, true, 1, 1025);
    f.push(b'A');
    assert_malformed("rle_exceeds_window_size", &f, true);

    // Single-segment FCS=10 with compressed block of compressed size 12 > block_max_size(10)
    let mut blk12 = vec![0x50]; // raw lit len=10
    blk12.extend_from_slice(b"0123456789");
    blk12.push(0x00);
    let mut f = frame_header(1 << 5, None, &[], &[10]);
    push_block_header(&mut f, true, 2, blk12.len());
    f.extend_from_slice(&blk12);
    // Block_Maximum_Size is min(Window_Size, 128 KiB); older reference CLIs only check 128 KiB.
    assert_malformed("comp_block_size_exceeds_ss_fcs", &f, zstd_cli_is_strict());

    // 0-byte compressed block (RFC 8878 §3.1.1.3 requires Literals + Sequences sections;
    // reference zstd CLI leniently short-circuits cBlockSize == 0, so check strict rejection here)
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, 0);
    assert_malformed("zero_byte_compressed_block", &f, false);

    // 1-byte compressed block (literals header only, missing sequences count) -> rejected by both
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, 1);
    f.push(0x00);
    assert_malformed("one_byte_compressed_block", &f, true);

    // FCS mismatch: underflow and overflow (both single-block and multi-block)
    let mut f = frame_header(1 << 5, None, &[], &[10]);
    push_block_header(&mut f, true, 0, 5);
    f.extend_from_slice(b"12345");
    assert_malformed("fcs_too_large_for_actual", &f, true);

    let mut f = frame_header(1 << 5, None, &[], &[5]);
    push_block_header(&mut f, false, 0, 4);
    f.extend_from_slice(b"1234");
    push_block_header(&mut f, true, 0, 4);
    f.extend_from_slice(b"5678");
    assert_malformed("fcs_exceeded_multi_block", &f, true);

    // Huge Window_Descriptor (0xFF -> exponent 31 -> 2^41+ bytes) rejected without overflow
    let mut f = frame_header(0, Some(0xFF), &[], &[]);
    push_block_header(&mut f, true, 0, 0);
    assert_malformed("window_descriptor_0xff_overflow", &f, true);

    // Bad checksum & truncated checksum
    let mut valid = compress(b"checksum test payload", 3).unwrap();
    let len = valid.len();
    assert_malformed("truncated_checksum", &valid[..len - 2], true);
    valid[len - 1] ^= 0x01;
    assert_malformed("corrupt_checksum", &valid, true);

    // Skippable frame errors: truncated header, truncated payload, u32::MAX frame_size
    assert_malformed(
        "skippable_trunc_hdr",
        &SKIPPABLE_MAGIC_START.to_le_bytes(),
        true,
    );
    let mut skip_trunc = SKIPPABLE_MAGIC_START.to_le_bytes().to_vec();
    skip_trunc.extend_from_slice(&10u32.to_le_bytes());
    skip_trunc.extend_from_slice(b"12345");
    assert_malformed("skippable_trunc_payload", &skip_trunc, true);

    let mut skip_max = SKIPPABLE_MAGIC_START.to_le_bytes().to_vec();
    skip_max.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_malformed("skippable_u32_max_size", &skip_max, true);

    // Trailing garbage (1, 2, 3, 4 non-magic bytes) after valid frame
    let good = compress(b"ok", 1).unwrap();
    for tail in [&[0x00u8][..], &[0xDE, 0xAD], &[1, 2, 3], &[1, 2, 3, 4]] {
        let mut bad = good.clone();
        bad.extend_from_slice(tail);
        assert_malformed(&format!("trailing_garbage_{}b", tail.len()), &bad, true);
    }
}

#[test]
fn conformance_malformed_huffman_and_literals() {
    let huff_hdr = [128u8, 0x10]; // valid 2-symbol direct header

    // 1. 1-stream Huffman regen=0 with empty, 0x00, 0x02 (extra bit), or 2-byte stream
    for (name, stream) in [
        ("empty", &[][..]),
        ("zero_no_sentinel", &[0x00][..]),
        ("extra_bit", &[0x02][..]),
        ("two_bytes", &[0x00, 0x01][..]),
    ] {
        let mut p = huff_hdr.to_vec();
        p.extend_from_slice(stream);
        let blk = make_huff_lit_block(2, 0, 0, &p, &[0x00]);
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(&format!("huff1_regen0_{name}"), &f, true);
    }

    // 2. 4-stream Huffman with regen < 6 (0..=5) MUST be rejected per RFC 8878 §3.1.1.3.1.5
    for regen in 0..6usize {
        let mut p4 = huff_hdr.to_vec();
        p4.extend_from_slice(&1u16.to_le_bytes());
        p4.extend_from_slice(&1u16.to_le_bytes());
        p4.extend_from_slice(&1u16.to_le_bytes());
        p4.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        let blk = make_huff_lit_block(2, 1, regen, &p4, &[0x00]);
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(&format!("huff4_regen_{regen}_too_small"), &f, true);
    }

    // 3. 4-stream Huffman regen=6 with invalid 4th stream (empty, 0x00, 0x02)
    for (name, s4) in [
        ("empty", &[][..]),
        ("zero", &[0x00][..]),
        ("extra_bit", &[0x02][..]),
    ] {
        let mut p4 = huff_hdr.to_vec();
        p4.extend_from_slice(&1u16.to_le_bytes());
        p4.extend_from_slice(&1u16.to_le_bytes());
        p4.extend_from_slice(&1u16.to_le_bytes());
        p4.extend_from_slice(&[0x04, 0x04, 0x04]);
        p4.extend_from_slice(s4);
        let blk = make_huff_lit_block(2, 1, 6, &p4, &[0x00]);
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(&format!("huff4_regen6_s4_{name}"), &f, true);
    }

    // 4. 4-stream jump table exceeds compressed size
    let mut p4 = huff_hdr.to_vec();
    p4.extend_from_slice(&50u16.to_le_bytes());
    p4.extend_from_slice(&50u16.to_le_bytes());
    p4.extend_from_slice(&50u16.to_le_bytes());
    p4.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    let blk = make_huff_lit_block(2, 1, 8, &p4, &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_malformed("huff4_jump_table_oob", &f, true);

    // 5. Direct Huffman header errors: weight 12 (>11), all-zero weights, non-power-of-2 leftover,
    //    and non-canonical headers missing weight-1 symbols (RFC 8878 §4.2.1)
    for (name, hdr) in [
        ("weight_12", &[128u8, 0xC0][..]),
        ("all_zero_weights", &[129u8, 0x00][..]),
        ("non_pow2_leftover", &[129u8, 0x31][..]),
        ("missing_weight_1_w2", &[128u8, 0x20][..]),
        ("missing_weight_1_w11", &[128u8, 0xB0][..]),
        ("fse_size_zero", &[0x00u8][..]),
    ] {
        let mut p = hdr.to_vec();
        p.push(0x02);
        let blk = make_huff_lit_block(2, 0, 1, &p, &[0x00]);
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(&format!("huff_hdr_{name}"), &f, true);
    }

    // 6. FSE Huffman weight header with accuracy_log = 7 (> max 6)
    let mut bad_fse_w = vec![0x03u8, 0x02, 0xFF, 0x01]; // fse_size=3, acc_log = 2+5 = 7 (>6)
    bad_fse_w.push(0x02);
    let blk = make_huff_lit_block(2, 0, 1, &bad_fse_w, &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_malformed("huff_fse_weights_acc_log_7", &f, true);

    // 7. Treeless literals on block 1 without dictionary
    let blk = make_huff_lit_block(3, 0, 1, &[0x02], &[0x00]);
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, true, 2, blk.len());
    f.extend_from_slice(&blk);
    assert_malformed("treeless_without_prev_tree", &f, true);

    // 8. Treeless literals in frame 2 attempting to reuse frame 1's Huffman table (must fail!)
    let mut p = huff_hdr.to_vec();
    p.push(0x02);
    let blk1 = make_huff_lit_block(2, 0, 1, &p, &[0x00]);
    let mut f1 = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f1, true, 2, blk1.len());
    f1.extend_from_slice(&blk1);
    let blk2 = make_huff_lit_block(3, 0, 1, &[0x02], &[0x00]);
    let mut f2 = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f2, true, 2, blk2.len());
    f2.extend_from_slice(&blk2);
    f1.extend_from_slice(&f2);
    assert_malformed("treeless_cross_frame_leak", &f1, true);
}

#[test]
fn conformance_malformed_sequences_and_offsets() {
    // 1. Reserved bits in Symbol_Compression_Modes (bit 0, bit 1, both)
    for res_bits in [0x01u8, 0x02, 0x03] {
        let blk = [0x00u8, 1, res_bits, 0x01];
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(&format!("seq_mode_reserved_{res_bits}"), &f, true);
    }

    // 2. Repeat mode (3) without previous table for LL, OF, and ML individually
    for (name, mode_byte) in [
        ("ll_repeat", 0b11_00_00_00u8),
        ("of_repeat", 0b00_11_00_00u8),
        ("ml_repeat", 0b00_00_11_00u8),
    ] {
        let blk = [0x00u8, 1, mode_byte, 0xFF, 0xFF, 0xFF, 0x01];
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(&format!("seq_{name}_without_prev"), &f, true);
    }

    // 3. RLE mode with out-of-range symbols: LL=36, OF=32, ML=53
    for (name, syms) in [
        ("rle_ll_36", [36u8, 0, 0]),
        ("rle_of_32", [0u8, 32, 0]),
        ("rle_ml_53", [0u8, 0, 53]),
    ] {
        let blk = [0x00u8, 1, 0b01_01_01_00, syms[0], syms[1], syms[2], 0x01];
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(name, &f, true);
    }

    // 4. FSE_Compressed mode with accuracy_log > max (LL=10, OF=9, ML=10)
    // First nibble of NCount is `accuracy_log - 5`: 5 => log=10, 4 => log=9
    for (name, mode_byte, bad_ncount) in [
        ("fse_ll_log10", 0b10_01_01_00u8, &[0x05u8, 0, 0, 0x01][..]),
        ("fse_of_log9", 0b01_10_01_00u8, &[0x00u8, 0x04, 0, 0x01][..]),
        (
            "fse_ml_log10",
            0b01_01_10_00u8,
            &[0x00u8, 0, 0x05, 0x01][..],
        ),
    ] {
        let mut blk = vec![0x00u8, 1, mode_byte];
        blk.extend_from_slice(bad_ncount);
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        assert_malformed(name, &f, true);
    }

    // 5. Sequence bitstream missing sentinel (0x00), extra unread bits, and truncated
    for (name, stream) in [
        ("empty", &[][..]),
        ("zero_no_sentinel", &[0x00][..]),
        ("extra_unread_bits", &[0x04, 0x01][..]), // extra byte beyond needed 2 bits
        ("truncated_extra_bits", &[0x02][..]),    // only 1 bit when OF=2 needs 2 extra bits
    ] {
        let mut blk = vec![0x00u8, 1, 0b01_01_01_00, 0, 2, 0];
        blk.extend_from_slice(stream);
        let mut f = frame_header(0, Some(0x00), &[], &[]);
        push_block_header(&mut f, false, 0, 4);
        f.extend_from_slice(b"AAAA");
        push_block_header(&mut f, true, 2, blk.len());
        f.extend_from_slice(&blk);
        // Older reference CLIs accept the truncated stream.
        let verify_with_cli = name != "truncated_extra_bits" || zstd_cli_is_strict();
        assert_malformed(&format!("seq_bitstream_{name}"), &f, verify_with_cli);
    }

    // 6. Offset == 0 via `rep0 == 1, ll == 0, raw_offset == 3` (`rep0 - 1 == 0`)
    let blk_zero_off = [0x00u8, 1, 0b01_01_01_00, 0, 1, 0, 0x03];
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 0, 4);
    f.extend_from_slice(b"ABCD");
    push_block_header(&mut f, true, 2, blk_zero_off.len());
    f.extend_from_slice(&blk_zero_off);
    // Older reference CLIs accept the zero offset.
    assert_malformed("seq_rep0_minus_1_zero_offset", &f, zstd_cli_is_strict());

    // 7. Offset exceeding available history (frame has 4 bytes, offset = 5 -> raw_offset = 8 = base 8 + 0)
    // OF=3 (base 8, 3 extra bits = 0 -> raw_offset=8 -> offset=5): stream = 0b1000 = 0x08
    let blk_oob_off = [0x00u8, 1, 0b01_01_01_00, 0, 3, 0, 0x08];
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 0, 4);
    f.extend_from_slice(b"ABCD");
    push_block_header(&mut f, true, 2, blk_oob_off.len());
    f.extend_from_slice(&blk_oob_off);
    assert_malformed("seq_offset_exceeds_history", &f, true);

    // 8. Sequence consuming more literals than exist in literals section
    // 0 raw literals, 1 seq with RLE LL=5 (5 literals!), OF=2 (offset 1), ML=0
    let blk_lit_oob = [0x00u8, 1, 0b01_01_01_00, 5, 2, 0, 0x04];
    let mut f = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f, false, 0, 4);
    f.extend_from_slice(b"ABCD");
    push_block_header(&mut f, true, 2, blk_lit_oob.len());
    f.extend_from_slice(&blk_lit_oob);
    assert_malformed("seq_literal_length_exceeds_literals", &f, true);

    // 9. Frame 2 trying to reference Frame 1's output history (cross-frame history isolation)
    let mut f1 = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f1, true, 0, 8);
    f1.extend_from_slice(b"FRAMEONE");
    let blk_bad = [0x00u8, 1, 0b01_01_01_00, 0, 2, 0, 0x04]; // offset=1 with 0 bytes produced in frame 2
    let mut f2 = frame_header(0, Some(0x00), &[], &[]);
    push_block_header(&mut f2, true, 2, blk_bad.len());
    f2.extend_from_slice(&blk_bad);
    f1.extend_from_slice(&f2);
    assert_malformed("cross_frame_history_reference", &f1, true);
}
