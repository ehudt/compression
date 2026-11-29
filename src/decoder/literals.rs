//! Decoding of the literals section within a compressed block (RFC 8878 §3.1.1.3.1).

use crate::error::{Result, ZstdError};
use crate::huffman::{HuffmanDecodeTable, read_huffman_header};
use std::borrow::Cow;

/// The result of decoding a literals section.
pub struct LiteralsSection<'a> {
    pub literals: Cow<'a, [u8]>,
    /// Bytes consumed from the input.
    pub bytes_used: usize,
}

/// Decode the literals section of a compressed block without cross-block Huffman state.
pub fn decode_literals(data: &[u8]) -> Result<LiteralsSection<'_>> {
    let mut prev_huff = None;
    decode_literals_with_state(data, &mut prev_huff)
}

/// Decode the literals section of a compressed block, updating `prev_huff` for Treeless blocks.
pub fn decode_literals_with_state<'a>(
    data: &'a [u8],
    prev_huff: &mut Option<HuffmanDecodeTable>,
) -> Result<LiteralsSection<'a>> {
    if data.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }

    let first_byte = data[0];
    let literals_type = first_byte & 0x3;
    let size_format = (first_byte >> 2) & 0x3;

    match literals_type {
        // Raw literals — zero-copy borrow directly from the block slice
        0 => {
            let (regen_size, header_size) = decode_size_raw(data, size_format)?;
            let end = header_size + regen_size;
            if data.len() < end {
                return Err(ZstdError::UnexpectedEof);
            }
            Ok(LiteralsSection {
                literals: Cow::Borrowed(&data[header_size..end]),
                bytes_used: end,
            })
        }
        // RLE literals
        1 => {
            let (regen_size, header_size) = decode_size_raw(data, size_format)?;
            if data.len() < header_size + 1 {
                return Err(ZstdError::UnexpectedEof);
            }
            let byte = data[header_size];
            Ok(LiteralsSection {
                literals: Cow::Owned(vec![byte; regen_size]),
                bytes_used: header_size + 1,
            })
        }
        // Compressed (type=2, includes Huffman tree) or Treeless (type=3, reuses previous tree)
        2 | 3 => {
            // Per RFC 8878 §3.1.1.3.1.1: size_format 0 = 1 stream; size_format 1/2/3 = 4 streams.
            let four_streams = size_format != 0;
            let (regen_size, comp_size, header_size) = decode_size_compressed(data, size_format)?;

            let payload = &data[header_size..];
            if payload.len() < comp_size {
                return Err(ZstdError::UnexpectedEof);
            }
            let compressed = &payload[..comp_size];

            let bitstream_data = if literals_type == 2 {
                let (huff_table, huff_header_size) = read_huffman_header(compressed)?;
                *prev_huff = Some(HuffmanDecodeTable::from_huffman_table(&huff_table));
                &compressed[huff_header_size..]
            } else {
                if prev_huff.is_none() {
                    return Err(ZstdError::HuffmanError(
                        "treeless literals block without previous Huffman table",
                    ));
                }
                compressed
            };

            let decode_table = prev_huff.as_ref().unwrap();
            let mut literals = Vec::with_capacity(regen_size);
            if four_streams {
                decode_four_streams_into(bitstream_data, decode_table, regen_size, &mut literals)?;
            } else {
                decode_table.decode_stream_into(bitstream_data, regen_size, &mut literals)?;
            }

            Ok(LiteralsSection {
                literals: Cow::Owned(literals),
                bytes_used: header_size + comp_size,
            })
        }
        _ => Err(ZstdError::CorruptData("unknown literals type")),
    }
}

/// Decode sizes for raw/RLE literals. Returns `(regen_size, header_size)`.
fn decode_size_raw(data: &[u8], size_format: u8) -> Result<(usize, usize)> {
    match size_format {
        0 | 2 => {
            // size_format bit 0 == 0 → 5-bit size in bits [7:3]
            let size = (data[0] >> 3) as usize;
            Ok((size, 1))
        }
        1 => {
            // 12-bit size: bits[7:4] of byte0, then byte1
            if data.len() < 2 {
                return Err(ZstdError::UnexpectedEof);
            }
            let size = ((data[0] as usize >> 4) | ((data[1] as usize) << 4)) & 0xFFF;
            Ok((size, 2))
        }
        3 => {
            // 20-bit size: bits[7:4] of byte0, then byte1, then byte2
            if data.len() < 3 {
                return Err(ZstdError::UnexpectedEof);
            }
            let size =
                ((data[0] as usize >> 4) | ((data[1] as usize) << 4) | ((data[2] as usize) << 12))
                    & 0xFFFFF;
            Ok((size, 3))
        }
        _ => unreachable!(),
    }
}

/// Decode sizes for compressed/treeless literals. Returns `(regen_size, comp_size, header_size)`.
fn decode_size_compressed(data: &[u8], size_format: u8) -> Result<(usize, usize, usize)> {
    match size_format {
        0 | 1 => {
            if data.len() < 3 {
                return Err(ZstdError::UnexpectedEof);
            }
            let b0 = data[0] as usize;
            let b1 = data[1] as usize;
            let b2 = data[2] as usize;
            let regen = (b0 >> 4) | ((b1 & 0x3F) << 4);
            let comp = (b1 >> 6) | (b2 << 2);
            Ok((regen, comp, 3))
        }
        2 => {
            if data.len() < 4 {
                return Err(ZstdError::UnexpectedEof);
            }
            let b0 = data[0] as usize;
            let b1 = data[1] as usize;
            let b2 = data[2] as usize;
            let b3 = data[3] as usize;
            let regen = (b0 >> 4) | (b1 << 4) | ((b2 & 0x3) << 12);
            let comp = (b2 >> 2) | (b3 << 6);
            Ok((regen, comp, 4))
        }
        3 => {
            if data.len() < 5 {
                return Err(ZstdError::UnexpectedEof);
            }
            let b0 = data[0] as usize;
            let b1 = data[1] as usize;
            let b2 = data[2] as usize;
            let b3 = data[3] as usize;
            let b4 = data[4] as usize;
            let regen = (b0 >> 4) | (b1 << 4) | ((b2 & 0x3F) << 12);
            let comp = (b2 >> 6) | (b3 << 2) | (b4 << 10);
            Ok((regen, comp, 5))
        }
        _ => unreachable!(),
    }
}

/// Decode 4 Huffman sub-streams directly into `out` (RFC 8878 §3.1.1.3.1.5).
fn decode_four_streams_into(
    data: &[u8],
    table: &HuffmanDecodeTable,
    total_regen: usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    if data.len() < 6 {
        return Err(ZstdError::UnexpectedEof);
    }
    let s1_size = u16::from_le_bytes([data[0], data[1]]) as usize;
    let s2_size = u16::from_le_bytes([data[2], data[3]]) as usize;
    let s3_size = u16::from_le_bytes([data[4], data[5]]) as usize;
    let total_prefix = 6usize
        .checked_add(s1_size)
        .and_then(|v| v.checked_add(s2_size))
        .and_then(|v| v.checked_add(s3_size))
        .ok_or(ZstdError::CorruptData("4-stream jump table overflow"))?;
    if total_prefix > data.len() {
        return Err(ZstdError::CorruptData("4-stream jump table exceeds block"));
    }

    let s1 = &data[6..6 + s1_size];
    let s2 = &data[6 + s1_size..6 + s1_size + s2_size];
    let s3 = &data[6 + s1_size + s2_size..total_prefix];
    let s4 = &data[total_prefix..];

    table.decode_four_streams_into(s1, s2, s3, s4, total_regen, out)
}
