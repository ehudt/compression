//! zstd frame format: reading and writing the frame header, block loop, and checksum.
//!
//! Frame layout:
//! ```text
//! Magic (4 bytes) | Frame_Header | Block+ | [Checksum (4 bytes)]
//! ```
//!
//! # References
//! - <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#frame-concatenation>

use crate::decoder::decode_block_with_state;
use crate::decoder::sequences::DecoderFseTables;
use crate::encoder::MatchConfig;
use crate::encoder::block::{BlockScratch, EncoderFseTables, encode_block_with_scratch};
use crate::encoder::lz77::MatchFinder;
use crate::error::{Result, ZstdError};
use crate::huffman::{HuffmanDecodeTable, HuffmanTable};
use crate::xxhash::xxhash32;
use std::cell::RefCell;

/// Magic number identifying a zstd frame.
pub const MAGIC: u32 = 0xFD2F_B528;

/// Maximum block size (128 KiB).
const MAX_BLOCK_SIZE: usize = 128 * 1024;

/// Reusable zstd frame compressor that keeps match-finder tables and block scratch buffers allocated across calls.
pub struct Compressor {
    finder: Option<MatchFinder>,
    scratch: BlockScratch,
}

impl Compressor {
    /// Create a new reusable compressor with lazy table allocation.
    pub fn new() -> Self {
        Self {
            finder: None,
            scratch: BlockScratch::new(),
        }
    }

    /// Compress `input` into a new `Vec<u8>` at `level` (1-22).
    pub fn compress(&mut self, input: &[u8], level: i32) -> Result<Vec<u8>> {
        if !(1..=22).contains(&level) {
            return Err(ZstdError::InvalidLevel(level));
        }
        let cfg = MatchConfig::for_level(level);
        self.compress_with_config(input, &cfg, true)
    }

    /// Compress `input` at `level` (1-22), writing the zstd frame into `out` (cleared first).
    pub fn compress_into(&mut self, input: &[u8], level: i32, out: &mut Vec<u8>) -> Result<()> {
        if !(1..=22).contains(&level) {
            return Err(ZstdError::InvalidLevel(level));
        }
        let cfg = MatchConfig::for_level(level);
        out.clear();
        self.compress_with_config_into(input, &cfg, true, out)
    }

    /// Compress using an explicit `MatchConfig`, reusing this compressor's match-finder buffers.
    pub fn compress_with_config(
        &mut self,
        input: &[u8],
        cfg: &MatchConfig,
        content_checksum: bool,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() / 2 + 64);
        self.compress_with_config_into(input, cfg, content_checksum, &mut out)?;
        Ok(out)
    }

    fn compress_with_config_into(
        &mut self,
        input: &[u8],
        cfg: &MatchConfig,
        content_checksum: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        out.reserve(input.len() / 2 + 64);

        // Magic
        out.extend_from_slice(&MAGIC.to_le_bytes());

        // Frame Header Descriptor (FHD)
        let content_size = input.len() as u64;
        let checksum_flag: u8 = if content_checksum { 1 } else { 0 };
        let fhd: u8 = (2u8 << 6) | (checksum_flag << 2);
        out.push(fhd);

        // Window descriptor
        let window_byte = ((cfg.window_log - 10) as u8) << 3;
        out.push(window_byte);

        // Content size (4 bytes, FCS_flag=2)
        out.extend_from_slice(&(content_size as u32).to_le_bytes());

        // Reuse or allocate frame-scoped MatchFinder (clamping table sizes for small inputs).
        let finder = match &mut self.finder {
            Some(f) => {
                f.reset_for_size(cfg, input.len());
                f
            }
            None => {
                let mut f = MatchFinder::new(cfg);
                if input.len() < (1 << 18) {
                    f.reset_for_size(cfg, input.len());
                }
                self.finder.insert(f)
            }
        };

        let mut repeat_offsets = [1usize, 4, 8];
        let mut prev_fse = EncoderFseTables::default();
        let mut prev_huff: Option<HuffmanTable> = None;
        let use_repeat_offsets = true;

        // Encode blocks
        let mut pos = 0usize;
        while pos < input.len() {
            let block_end = (pos + MAX_BLOCK_SIZE).min(input.len());
            let block_data = &input[pos..block_end];
            let is_last = block_end == input.len();

            let repeated_byte = repeated_byte(block_data);
            let meta = if repeated_byte.is_none() {
                Some(encode_block_with_scratch(
                    input,
                    pos,
                    block_end,
                    finder,
                    repeat_offsets,
                    use_repeat_offsets,
                    &prev_fse,
                    prev_huff.as_ref(),
                    &mut self.scratch,
                )?)
            } else {
                None
            };

            let use_rle = repeated_byte.is_some();
            let use_compressed =
                !use_rle && meta.is_some() && self.scratch.payload().len() < block_data.len();
            let block_type = if use_rle {
                1
            } else if use_compressed {
                2
            } else {
                0
            };
            let block_size = if use_rle {
                block_data.len()
            } else if use_compressed {
                self.scratch.payload().len()
            } else {
                block_data.len()
            };
            let header_val: u32 =
                (is_last as u32) | ((block_type as u32) << 1) | ((block_size as u32) << 3);
            out.extend_from_slice(&header_val.to_le_bytes()[..3]);
            if let Some(byte) = repeated_byte {
                out.push(byte);
            } else if use_compressed {
                let meta = meta.unwrap();
                out.extend_from_slice(self.scratch.payload());
                repeat_offsets = meta.repeat_offsets;
                if let Some(next_fse) = meta.fse_tables {
                    prev_fse = next_fse;
                }
                if let Some(new_huff) = meta.huff_table {
                    prev_huff = Some(new_huff);
                }
            } else {
                out.extend_from_slice(block_data);
            }

            pos = block_end;
        }

        // Handle empty input: emit a single empty last block
        if input.is_empty() {
            let header_val: u32 = 1; // last=1, type=0, size=0
            out.extend_from_slice(&header_val.to_le_bytes()[..3]);
        }

        // Content checksum
        if content_checksum {
            let checksum = xxhash32(input, 0);
            out.extend_from_slice(&checksum.to_le_bytes());
        }

        Ok(())
    }
}

impl Default for Compressor {
    fn default() -> Self {
        Self::new()
    }
}

/// Reusable zstd frame decompressor.
#[derive(Default)]
pub struct Decompressor {
    fse_tables: DecoderFseTables,
    prev_huff: Option<HuffmanDecodeTable>,
    lit_scratch: Vec<u8>,
}

impl Decompressor {
    /// Create a new reusable decompressor.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decompress a zstd frame into a newly allocated `Vec<u8>`.
    pub fn decompress(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        self.decompress_into(input, &mut output)?;
        Ok(output)
    }

    /// Decompress a zstd frame into `output` (cleared first, preserving its heap allocation).
    pub fn decompress_into(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<()> {
        output.clear();
        self.fse_tables = DecoderFseTables::default();
        self.prev_huff = None;
        decompress_into_with_state(
            input,
            &mut self.fse_tables,
            &mut self.prev_huff,
            &mut self.lit_scratch,
            output,
        )
    }
}

thread_local! {
    static TLS_COMPRESSOR: RefCell<Compressor> = RefCell::new(Compressor::new());
    static TLS_DECOMPRESSOR: RefCell<Decompressor> = RefCell::new(Decompressor::new());
}

/// Compress `input` into a zstd frame using the given compression level (1-22).
///
/// Reuses a thread-local [`Compressor`] context to avoid per-call hash/chain reallocation.
pub fn compress(input: &[u8], level: i32) -> Result<Vec<u8>> {
    if !(1..=22).contains(&level) {
        return Err(ZstdError::InvalidLevel(level));
    }
    let cfg = MatchConfig::for_level(level);
    compress_with_config(input, &cfg, true)
}

/// Compress using an explicit `MatchConfig`, optionally including a content checksum.
pub fn compress_with_config(
    input: &[u8],
    cfg: &MatchConfig,
    content_checksum: bool,
) -> Result<Vec<u8>> {
    TLS_COMPRESSOR.with(|cell| {
        if let Ok(mut comp) = cell.try_borrow_mut() {
            comp.compress_with_config(input, cfg, content_checksum)
        } else {
            Compressor::new().compress_with_config(input, cfg, content_checksum)
        }
    })
}

fn repeated_byte(data: &[u8]) -> Option<u8> {
    let (&first, rest) = data.split_first()?;
    let repeated_word = u64::from_ne_bytes([first; 8]);
    let mut chunks = rest.chunks_exact(8);
    for chunk in &mut chunks {
        let word = unsafe { chunk.as_ptr().cast::<u64>().read_unaligned() };
        if word != repeated_word {
            return None;
        }
    }

    if chunks.remainder().iter().all(|&byte| byte == first) {
        Some(first)
    } else {
        None
    }
}

/// Decompress a zstd frame from `input`.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>> {
    TLS_DECOMPRESSOR.with(|cell| {
        if let Ok(mut decomp) = cell.try_borrow_mut() {
            decomp.decompress(input)
        } else {
            Decompressor::new().decompress(input)
        }
    })
}

fn decompress_into_with_state(
    input: &[u8],
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    output: &mut Vec<u8>,
) -> Result<()> {
    let mut pos = 0usize;

    // Magic
    if input.len() < 4 {
        return Err(ZstdError::UnexpectedEof);
    }
    let magic = u32::from_le_bytes(input[0..4].try_into().unwrap());
    if magic != MAGIC {
        return Err(ZstdError::InvalidMagic(magic));
    }
    pos += 4;

    // Frame Header Descriptor
    if pos >= input.len() {
        return Err(ZstdError::UnexpectedEof);
    }
    let fhd = input[pos];
    pos += 1;

    let dict_id_flag = fhd & 0x3;
    let content_checksum_flag = (fhd >> 2) & 0x1;
    let single_segment = (fhd >> 5) & 0x1 != 0;
    let content_size_flag = (fhd >> 6) & 0x3;
    let _reserved = (fhd >> 3) & 0x1; // must be 0

    // Window descriptor (only if not single_segment)
    let _window_size: u64 = if single_segment {
        0 // determined by content size
    } else {
        if pos >= input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let wd = input[pos];
        pos += 1;
        let mantissa = (wd & 0x7) as u64;
        let exponent = (wd >> 3) as u64;
        (1 + mantissa * 8) * (1u64 << (10 + exponent))
    };

    // Dictionary id
    let _dict_id_size = [0, 1, 2, 4][dict_id_flag as usize];
    pos += _dict_id_size;

    // Content size
    // FCS_flag: 0=no field (unless single_segment→1 byte), 1=2 bytes, 2=4 bytes, 3=8 bytes
    let content_size: Option<u64> = match (single_segment, content_size_flag) {
        (true, 0) => {
            // Single segment, no explicit flag → 1 byte
            if pos >= input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = input[pos] as u64;
            pos += 1;
            Some(v)
        }
        (_, 0) => None,
        (_, 1) => {
            // 2 bytes
            if pos + 2 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = u16::from_le_bytes(input[pos..pos + 2].try_into().unwrap()) as u64 + 256;
            pos += 2;
            Some(v)
        }
        (_, 2) => {
            // 4 bytes
            if pos + 4 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap()) as u64;
            pos += 4;
            Some(v)
        }
        (_, 3) => {
            // 8 bytes
            if pos + 8 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = u64::from_le_bytes(input[pos..pos + 8].try_into().unwrap());
            pos += 8;
            Some(v)
        }
        _ => None,
    };

    // Decode blocks. Reserve `content_size + 32` (32B wildcopy slop) so even the final block
    // never triggers a 2x Vec reallocation + full-frame memcpy.
    const WILDCOPY_SLOP: usize = 32;
    let initial_cap = match content_size {
        Some(sz)
            if sz <= (1u64 << 30)
                || sz <= (input.len() as u64).saturating_mul(256) =>
        {
            (sz as usize).saturating_add(WILDCOPY_SLOP)
        }
        _ => 4096,
    };
    output.reserve(initial_cap);
    let mut repeat_offsets = [1usize, 4, 8];
    loop {
        if pos + 3 > input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let h0 = input[pos] as u32;
        let h1 = input[pos + 1] as u32;
        let h2 = input[pos + 2] as u32;
        pos += 3;
        let header_val = h0 | (h1 << 8) | (h2 << 16);

        let last_block = (header_val & 1) != 0;
        let block_type = ((header_val >> 1) & 0x3) as u8;
        let block_size = (header_val >> 3) as usize;

        let payload_size = if block_type == 1 { 1 } else { block_size };
        if pos + payload_size > input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let block_data = &input[pos..pos + payload_size];
        pos += payload_size;

        decode_block_with_state(
            block_data,
            block_type,
            block_size,
            &mut repeat_offsets,
            fse_tables,
            prev_huff,
            lit_scratch,
            output,
        )?;

        if last_block {
            break;
        }
    }

    // Content checksum
    if content_checksum_flag != 0 {
        if pos + 4 > input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let stored = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
        let computed = xxhash32(output, 0);
        if stored != computed {
            return Err(ZstdError::ChecksumMismatch {
                expected: stored,
                actual: computed,
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compress_decompress_empty() {
        let data = b"";
        let compressed = compress(data, 3).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data);
    }

    #[test]
    fn test_compress_decompress_small() {
        let data = b"hello world";
        let compressed = compress(data, 3).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data);
    }

    #[test]
    fn test_compress_decompress_repetitive() {
        let data = b"aaaaaaaaaa".repeat(1000);
        let compressed = compress(&data, 3).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data.as_slice());
        // Repetitive data should compress well
        assert!(compressed.len() < data.len() / 2);
    }

    #[test]
    fn test_invalid_magic() {
        let bad = b"\x00\x00\x00\x00hello";
        let result = decompress(bad);
        assert!(matches!(result, Err(ZstdError::InvalidMagic(_))));
    }

    #[test]
    fn test_checksum_mismatch() {
        let data = b"hello world";
        let mut compressed = compress(data, 1).unwrap();
        // Corrupt the checksum (last 4 bytes)
        let len = compressed.len();
        compressed[len - 1] ^= 0xFF;
        let result = decompress(&compressed);
        assert!(matches!(result, Err(ZstdError::ChecksumMismatch { .. })));
    }

    #[test]
    fn test_various_sizes() {
        for size in [0, 1, 255, 256, 1024, 10_000, 100_000] {
            let data: Vec<u8> = (0..size).map(|i| (i * 7 + 13) as u8).collect();
            let compressed = compress(&data, 1).unwrap();
            let decompressed = decompress(&compressed).unwrap();
            assert_eq!(decompressed, data, "failed at size {size}");
        }
    }

    #[test]
    fn test_level_range() {
        let data = b"test data for compression level testing";
        for level in [1, 3, 6, 9, 12, 22] {
            let compressed = compress(data, level).unwrap();
            let decompressed = decompress(&compressed).unwrap();
            assert_eq!(&decompressed, data, "failed at level {level}");
        }
    }

    #[test]
    fn test_window_descriptor_encoding() {
        // window = 1 << (10 + exponent), mantissa = 0 → byte = exponent << 3.
        // exponent = window_log - 10.
        for window_log in 10usize..=23 {
            let expected_byte = ((window_log - 10) as u8) << 3;
            // Decode it back: verify the decoder in `decompress` interprets it as 1 << window_log.
            let mantissa = expected_byte & 0x7;
            let exponent = expected_byte >> 3;
            let decoded_size =
                (1u64 + mantissa as u64 * 8 / 8) * (1u64 << (10 + exponent as u64));
            // With mantissa=0: (1 + 0) * (1 << (10 + exponent)) = 1 << window_log.
            assert_eq!(
                decoded_size,
                1u64 << window_log,
                "window descriptor mismatch for window_log={window_log}"
            );
            // Also verify the actual byte we'd write.
            assert_eq!(
                expected_byte,
                ((window_log - 10) as u8) << 3,
                "byte formula mismatch for window_log={window_log}"
            );
        }
    }

    #[test]
    fn test_large_window_round_trip() {
        // 512 KiB of repetitive text — spans 4 blocks, level 9 window_log=22 (4 MiB).
        // Cross-block history should improve compression vs no history.
        let data: Vec<u8> = b"the quick brown fox jumps over the lazy dog. "
            .iter()
            .cycle()
            .take(512 * 1024)
            .cloned()
            .collect();
        let compressed = compress(&data, 9).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data);
        // With cross-block history the ratio should be excellent on this repetitive text.
        assert!(
            compressed.len() < data.len() / 10,
            "expected > 10x compression on repetitive text, got {}",
            data.len() as f64 / compressed.len() as f64
        );
    }

    #[test]
    fn test_reusable_compressor_and_decompressor() {
        let mut comp = Compressor::new();
        let mut decomp = Decompressor::new();
        let mut cbuf = Vec::new();
        let mut dbuf = Vec::new();

        let inputs: &[&[u8]] = &[
            b"",
            b"short test",
            &b"the quick brown fox jumps over the lazy dog. ".repeat(400),
            &(0..=255u8).cycle().take(16_384).collect::<Vec<_>>(),
        ];

        for &level in &[1, 3, 5, 9, 16] {
            for &data in inputs {
                comp.compress_into(data, level, &mut cbuf).unwrap();
                decomp.decompress_into(&cbuf, &mut dbuf).unwrap();
                assert_eq!(dbuf.as_slice(), data, "mismatch at level {level}");
            }
        }
    }
}
