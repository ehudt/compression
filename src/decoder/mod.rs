//! Block-level and frame-level decoder.

pub mod literals;
pub mod sequences;

use self::literals::decode_literals_into_with_limit;
use self::sequences::{DecoderFseTables, decode_and_execute_sequences_with_dict};
use crate::error::{Result, ZstdError};
use crate::huffman::HuffmanDecodeTable;
use alloc::vec::Vec;

/// Maximum zstd block size per RFC 8878 §3.1.1.2.1 (128 KiB).
pub const MAX_BLOCK_SIZE: usize = 128 * 1024;

/// Resource bounds enforced while decoding a block.
#[derive(Debug, Clone, Copy)]
pub struct DecodeLimits {
    /// Maximum back-reference offset allowed by the frame window.
    pub window_size: usize,
    /// Maximum regenerated size allowed for a single block (`min(window_size, 128 KiB)`).
    pub block_max_size: usize,
    /// Optional total decompressed output size cap across the entire frame.
    pub max_output_size: Option<u64>,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            window_size: usize::MAX,
            block_max_size: MAX_BLOCK_SIZE,
            max_output_size: None,
        }
    }
}

/// Decode a single zstd block.
///
/// `data`    — raw block bytes (after the 3-byte block header).
/// `block_type` — 0=raw, 1=RLE, 2=compressed.
/// `block_size` — declared regenerated size for RLE blocks.
/// `repeat_offsets` — FSE repeat-offset state, maintained across blocks in a frame.
/// `output`   — destination buffer.
pub fn decode_block(
    data: &[u8],
    block_type: u8,
    block_size: usize,
    repeat_offsets: &mut [usize; 3],
    output: &mut Vec<u8>,
) -> Result<()> {
    let mut fse_tables = DecoderFseTables::default();
    let mut prev_huff = None;
    let mut lit_scratch = Vec::new();
    decode_block_with_limits(
        data,
        block_type,
        block_size,
        repeat_offsets,
        &mut fse_tables,
        &mut prev_huff,
        &mut lit_scratch,
        DecodeLimits::default(),
        output,
    )
}

/// Decode a single zstd block with frame-persistent FSE, Huffman, and scratch buffer state.
#[allow(clippy::too_many_arguments)]
pub fn decode_block_with_state(
    data: &[u8],
    block_type: u8,
    block_size: usize,
    repeat_offsets: &mut [usize; 3],
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    output: &mut Vec<u8>,
) -> Result<()> {
    decode_block_with_limits(
        data,
        block_type,
        block_size,
        repeat_offsets,
        fse_tables,
        prev_huff,
        lit_scratch,
        DecodeLimits::default(),
        output,
    )
}

/// Decode a single zstd block with frame-persistent state and explicit RFC 8878 resource limits.
#[allow(clippy::too_many_arguments)]
pub fn decode_block_with_limits(
    data: &[u8],
    block_type: u8,
    block_size: usize,
    repeat_offsets: &mut [usize; 3],
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    limits: DecodeLimits,
    output: &mut Vec<u8>,
) -> Result<()> {
    decode_block_with_dict_and_limits(
        data,
        block_type,
        block_size,
        repeat_offsets,
        fse_tables,
        prev_huff,
        lit_scratch,
        limits,
        &[],
        0,
        false,
        output,
    )
}

/// Decode a single zstd block with frame-persistent state, optional dictionary prefix history,
/// concatenated-frame output isolation (`frame_start_out`), and RFC 8878 resource limits.
#[allow(clippy::too_many_arguments)]
pub fn decode_block_with_dict_and_limits(
    data: &[u8],
    block_type: u8,
    block_size: usize,
    repeat_offsets: &mut [usize; 3],
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    limits: DecodeLimits,
    dict_content: &[u8],
    frame_start_out: usize,
    single_segment: bool,
    output: &mut Vec<u8>,
) -> Result<()> {
    match block_type {
        0 => {
            // Raw block: data is already uncompressed
            if data.len() > limits.block_max_size {
                return Err(ZstdError::CorruptData(
                    "raw block exceeds block maximum size",
                ));
            }
            let new_len = (output.len() as u64).saturating_add(data.len() as u64);
            if let Some(max_out) = limits.max_output_size
                && new_len > max_out
            {
                return Err(ZstdError::SizeLimit(new_len));
            }
            output
                .try_reserve(data.len())
                .map_err(|_| ZstdError::SizeLimit(new_len))?;
            output.extend_from_slice(data);
            Ok(())
        }
        1 => {
            // RLE block: one byte repeated `block_size` times
            if data.is_empty() {
                return Err(ZstdError::UnexpectedEof);
            }
            if block_size > limits.block_max_size {
                return Err(ZstdError::CorruptData(
                    "RLE block exceeds block maximum size",
                ));
            }
            let new_len = (output.len() as u64).saturating_add(block_size as u64);
            if let Some(max_out) = limits.max_output_size
                && new_len > max_out
            {
                return Err(ZstdError::SizeLimit(new_len));
            }
            output
                .try_reserve(block_size)
                .map_err(|_| ZstdError::SizeLimit(new_len))?;
            output.extend(core::iter::repeat_n(data[0], block_size));
            Ok(())
        }
        2 => {
            // Compressed block
            decode_compressed_block(
                data,
                repeat_offsets,
                fse_tables,
                prev_huff,
                lit_scratch,
                limits,
                dict_content,
                frame_start_out,
                single_segment,
                output,
            )
        }
        3 => Err(ZstdError::InvalidBlockType(3)),
        _ => Err(ZstdError::InvalidBlockType(block_type)),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_compressed_block(
    data: &[u8],
    repeat_offsets: &mut [usize; 3],
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    limits: DecodeLimits,
    dict_content: &[u8],
    frame_start_out: usize,
    single_segment: bool,
    output: &mut Vec<u8>,
) -> Result<()> {
    // Decode literals section into reusable scratch (or zero-copy borrow for raw literals)
    let (literals, seq_start) =
        decode_literals_into_with_limit(data, prev_huff, lit_scratch, limits.block_max_size)?;

    // Decode and execute sequences in a single fused pass
    let seq_data = &data[seq_start..];
    decode_and_execute_sequences_with_dict(
        seq_data,
        literals,
        repeat_offsets,
        fse_tables,
        limits,
        dict_content,
        frame_start_out,
        single_segment,
        output,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(block_max_size: usize, max_output_size: Option<u64>) -> DecodeLimits {
        DecodeLimits {
            window_size: usize::MAX,
            block_max_size,
            max_output_size,
        }
    }

    fn run(
        data: &[u8],
        block_type: u8,
        block_size: usize,
        limits: DecodeLimits,
    ) -> Result<Vec<u8>> {
        let mut output = b"prefix".to_vec();
        decode_block_with_limits(
            data,
            block_type,
            block_size,
            &mut [1, 4, 8],
            &mut DecoderFseTables::default(),
            &mut None,
            &mut Vec::new(),
            limits,
            &mut output,
        )?;
        Ok(output)
    }

    #[test]
    fn raw_and_rle_blocks_append_to_the_output() {
        let mut output = b"prefix".to_vec();
        decode_block(b"raw", 0, 3, &mut [1, 4, 8], &mut output).unwrap();
        decode_block(b"z", 1, 4, &mut [1, 4, 8], &mut output).unwrap();
        decode_block(b"", 0, 0, &mut [1, 4, 8], &mut output).unwrap();
        assert_eq!(output, b"prefixrawzzzz");
    }

    #[test]
    fn compressed_block_with_raw_literals_and_no_sequences() {
        // Raw literals header (5-bit size 4), the literals, then a sequence count of 0.
        let block = [4 << 3, b'w', b'x', b'y', b'z', 0];
        assert_eq!(
            run(&block, 2, 0, DecodeLimits::default()).unwrap(),
            b"prefixwxyz"
        );
    }

    #[test]
    fn reserved_block_type_is_rejected() {
        for block_type in [3, 4, 255] {
            assert_eq!(
                run(b"x", block_type, 1, DecodeLimits::default()),
                Err(ZstdError::InvalidBlockType(block_type))
            );
        }
    }

    #[test]
    fn blocks_over_the_size_limits_are_rejected() {
        assert!(matches!(
            run(&[0; 11], 0, 11, limits(10, None)),
            Err(ZstdError::CorruptData(_))
        ));
        assert!(matches!(
            run(b"r", 1, 11, limits(10, None)),
            Err(ZstdError::CorruptData(_))
        ));
        assert_eq!(run(&[0; 10], 0, 10, limits(10, None)).unwrap().len(), 16);
        assert_eq!(run(b"r", 1, 10, limits(10, None)).unwrap().len(), 16);
        // The output limit counts what is already in the buffer (6 bytes of prefix).
        assert_eq!(
            run(&[0; 5], 0, 5, limits(10, Some(10))),
            Err(ZstdError::SizeLimit(11))
        );
        assert_eq!(
            run(b"r", 1, 5, limits(10, Some(10))),
            Err(ZstdError::SizeLimit(11))
        );
        assert!(run(b"r", 1, 4, limits(10, Some(10))).is_ok());
    }

    #[test]
    fn truncated_blocks_are_rejected() {
        assert_eq!(
            run(b"", 1, 4, DecodeLimits::default()),
            Err(ZstdError::UnexpectedEof)
        );
        assert_eq!(
            run(b"", 2, 0, DecodeLimits::default()),
            Err(ZstdError::UnexpectedEof)
        );
    }
}
