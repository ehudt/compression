//! Block-level and frame-level decoder.

pub mod literals;
pub mod sequences;

use self::literals::decode_literals;
use self::sequences::{DecoderFseTables, decode_and_execute_sequences};
use crate::error::{Result, ZstdError};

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
    decode_block_with_state(data, block_type, block_size, repeat_offsets, &mut fse_tables, output)
}

/// Decode a single zstd block with frame-persistent FSE table state.
pub fn decode_block_with_state(
    data: &[u8],
    block_type: u8,
    block_size: usize,
    repeat_offsets: &mut [usize; 3],
    fse_tables: &mut DecoderFseTables,
    output: &mut Vec<u8>,
) -> Result<()> {
    match block_type {
        0 => {
            // Raw block: data is already uncompressed
            output.extend_from_slice(data);
            Ok(())
        }
        1 => {
            // RLE block: one byte repeated `block_size` times
            if data.is_empty() {
                return Err(ZstdError::UnexpectedEof);
            }
            output.extend(std::iter::repeat_n(data[0], block_size));
            Ok(())
        }
        2 => {
            // Compressed block
            decode_compressed_block(data, repeat_offsets, fse_tables, output)
        }
        3 => Err(ZstdError::InvalidBlockType(3)),
        _ => Err(ZstdError::InvalidBlockType(block_type)),
    }
}

fn decode_compressed_block(
    data: &[u8],
    repeat_offsets: &mut [usize; 3],
    fse_tables: &mut DecoderFseTables,
    output: &mut Vec<u8>,
) -> Result<()> {
    // Decode literals section
    let lit_section = decode_literals(data)?;
    let literals = lit_section.literals;
    let seq_start = lit_section.bytes_used;

    // Decode and execute sequences in a single fused pass
    let seq_data = &data[seq_start..];
    decode_and_execute_sequences(seq_data, &literals, repeat_offsets, fse_tables, output)
}
