//! Decoding of the literals section within a compressed block (RFC 8878 §3.1.1.3.1).

use crate::error::{Result, ZstdError};
use crate::huffman::{HuffmanDecodeTable, read_huffman_header};
use alloc::borrow::Cow;
use alloc::vec::Vec;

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

/// Decode the literals section of a compressed block, reusing `prev_huff` and `scratch`
/// to avoid per-block heap allocations.
pub fn decode_literals_into<'a>(
    data: &'a [u8],
    prev_huff: &mut Option<HuffmanDecodeTable>,
    scratch: &'a mut Vec<u8>,
) -> Result<(&'a [u8], usize)> {
    decode_literals_into_with_limit(data, prev_huff, scratch, super::MAX_BLOCK_SIZE)
}

/// Decode the literals section of a compressed block, enforcing `regen_size <= max_literals`.
pub fn decode_literals_into_with_limit<'a>(
    data: &'a [u8],
    prev_huff: &mut Option<HuffmanDecodeTable>,
    scratch: &'a mut Vec<u8>,
    max_literals: usize,
) -> Result<(&'a [u8], usize)> {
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
            if regen_size > max_literals {
                return Err(ZstdError::CorruptData(
                    "raw literals size exceeds block maximum",
                ));
            }
            let end = header_size
                .checked_add(regen_size)
                .ok_or(ZstdError::UnexpectedEof)?;
            if data.len() < end {
                return Err(ZstdError::UnexpectedEof);
            }
            Ok((&data[header_size..end], end))
        }
        // RLE literals — fill scratch buffer in-place
        1 => {
            let (regen_size, header_size) = decode_size_raw(data, size_format)?;
            if regen_size > max_literals {
                return Err(ZstdError::CorruptData(
                    "RLE literals size exceeds block maximum",
                ));
            }
            if data.len() < header_size + 1 {
                return Err(ZstdError::UnexpectedEof);
            }
            let byte = data[header_size];
            scratch.clear();
            scratch
                .try_reserve(regen_size)
                .map_err(|_| ZstdError::SizeLimit(regen_size as u64))?;
            scratch.resize(regen_size, byte);
            Ok((scratch.as_slice(), header_size + 1))
        }
        // Compressed (type=2, includes Huffman tree) or Treeless (type=3, reuses previous tree)
        2 | 3 => {
            let four_streams = size_format != 0;
            let (regen_size, comp_size, header_size) = decode_size_compressed(data, size_format)?;
            if regen_size > max_literals {
                return Err(ZstdError::CorruptData(
                    "compressed literals size exceeds block maximum",
                ));
            }

            let payload = &data[header_size..];
            if payload.len() < comp_size {
                return Err(ZstdError::UnexpectedEof);
            }
            let compressed = &payload[..comp_size];

            let bitstream_data = if literals_type == 2 {
                let (huff_table, huff_header_size) = read_huffman_header(compressed)?;
                match prev_huff {
                    Some(dt) => dt.rebuild_from(&huff_table),
                    None => *prev_huff = Some(HuffmanDecodeTable::from_huffman_table(&huff_table)),
                }
                &compressed[huff_header_size..]
            } else {
                if prev_huff.is_none() {
                    return Err(ZstdError::HuffmanError(
                        "treeless literals block without previous Huffman table",
                    ));
                }
                compressed
            };

            let decode_table = prev_huff.as_mut().unwrap();
            scratch.clear();
            if four_streams {
                // Mirror ZSTD_selectDecoder: use 2-symbol 4X2 when average code length is
                // < 6.0 bits/symbol and the block has enough literals to amortize table build
                // (or entries2 is already cached from a previous block for treeless reuse).
                let min_regen = if decode_table.has_x2() { 512 } else { 2048 };
                let use_x2 = regen_size >= min_regen && bitstream_data.len() * 4 < regen_size * 3;
                if use_x2 {
                    decode_table.ensure_x2();
                }
                decode_four_streams_into(
                    bitstream_data,
                    decode_table,
                    regen_size,
                    use_x2,
                    scratch,
                )?;
            } else {
                decode_table.decode_stream_into(bitstream_data, regen_size, scratch)?;
            }

            Ok((scratch.as_slice(), header_size + comp_size))
        }
        _ => Err(ZstdError::CorruptData("unknown literals type")),
    }
}

/// Decode the literals section of a compressed block, updating `prev_huff` for Treeless blocks.
pub fn decode_literals_with_state<'a>(
    data: &'a [u8],
    prev_huff: &mut Option<HuffmanDecodeTable>,
) -> Result<LiteralsSection<'a>> {
    let mut scratch = Vec::new();
    let (slice_addr, slice_len, bytes_used) = {
        let (slice, used) = decode_literals_into(data, prev_huff, &mut scratch)?;
        (slice.as_ptr().addr(), slice.len(), used)
    };
    let literals = if scratch.is_empty() && slice_len > 0 {
        let start = slice_addr - data.as_ptr().addr();
        Cow::Borrowed(&data[start..start + slice_len])
    } else if scratch.is_empty() {
        Cow::Borrowed(&data[0..0])
    } else {
        Cow::Owned(scratch)
    };
    Ok(LiteralsSection {
        literals,
        bytes_used,
    })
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
    use_x2: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    if total_regen < 6 {
        return Err(ZstdError::HuffmanError(
            "4-stream Huffman literals require regenerated size >= 6",
        ));
    }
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

    table.decode_four_streams_with_mode(s1, s2, s3, s4, total_regen, use_x2, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::MAX_BLOCK_SIZE;
    use crate::huffman::{HuffmanTable, write_huffman_header};
    use alloc::vec;

    /// Raw (type 0) or RLE (type 1) header in the smallest size format that fits `size`.
    fn raw_header(literals_type: u8, size: usize) -> Vec<u8> {
        match size {
            0..=31 => vec![literals_type | ((size as u8) << 3)],
            32..=4095 => vec![
                literals_type | (1 << 2) | (((size & 0xF) as u8) << 4),
                (size >> 4) as u8,
            ],
            _ => vec![
                literals_type | (3 << 2) | (((size & 0xF) as u8) << 4),
                (size >> 4) as u8,
                (size >> 12) as u8,
            ],
        }
    }

    /// Compressed (type 2) or treeless (type 3) header with an explicit size format.
    fn compressed_header(literals_type: u8, size_format: u8, regen: usize, comp: usize) -> Vec<u8> {
        let base = (literals_type | (size_format << 2)) as u64 | ((regen as u64) << 4);
        let (value, len) = match size_format {
            0 | 1 => (base | ((comp as u64) << 14), 3),
            2 => (base | ((comp as u64) << 18), 4),
            _ => (base | ((comp as u64) << 22), 5),
        };
        value.to_le_bytes()[..len].to_vec()
    }

    fn decode(data: &[u8], prev: &mut Option<HuffmanDecodeTable>) -> Result<(Vec<u8>, usize)> {
        let mut scratch = Vec::new();
        decode_literals_into(data, prev, &mut scratch).map(|(lits, used)| (lits.to_vec(), used))
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| b"aaaabbbcccdde"[i % 13]).collect()
    }

    #[test]
    fn raw_literals_in_every_size_format() {
        for (size, header_len) in [(0, 1), (31, 1), (32, 2), (4095, 2), (4096, 3), (100_000, 3)] {
            let lits = sample(size);
            let mut data = raw_header(0, size);
            assert_eq!(data.len(), header_len);
            data.extend_from_slice(&lits);
            data.push(0xEE); // the sequences section follows
            assert_eq!(
                decode(&data, &mut None).unwrap(),
                (lits, header_len + size),
                "size {size}"
            );
        }
        // Size format 2 is the 1-byte form too (bit 2 is part of the size format, bit 3 of size).
        let data = [vec![0b1000_1000], sample(17)].concat();
        assert_eq!(decode(&data, &mut None).unwrap(), (sample(17), 18));
    }

    #[test]
    fn raw_literals_borrow_from_the_block() {
        let data = [raw_header(0, 3), b"xyz".to_vec()].concat();
        let section = decode_literals(&data).unwrap();
        assert!(matches!(section.literals, Cow::Borrowed(b"xyz")));
        assert_eq!(section.bytes_used, 4);
    }

    #[test]
    fn rle_literals_in_every_size_format() {
        for size in [1, 31, 32, 4095, 4096, MAX_BLOCK_SIZE] {
            let mut data = raw_header(1, size);
            let header_len = data.len();
            data.push(b'q');
            let (lits, used) = decode(&data, &mut None).unwrap();
            assert_eq!(lits, vec![b'q'; size]);
            assert_eq!(used, header_len + 1);
        }
    }

    #[test]
    fn compressed_then_treeless_literals_in_every_size_format() {
        for (size_format, regen) in [(0, 200), (1, 1000), (2, 16_000), (3, MAX_BLOCK_SIZE)] {
            let lits = sample(regen);
            let mut freqs = [0u32; 256];
            for &b in &lits {
                freqs[b as usize] += 1;
            }
            let table = HuffmanTable::from_frequencies(&freqs).unwrap();
            let stream = if size_format == 0 {
                table.encode(&lits).unwrap()
            } else {
                table.encode_four_streams(&lits).unwrap()
            };
            let tree = write_huffman_header(&table).unwrap();

            let mut prev = None;
            let mut data = compressed_header(2, size_format, regen, tree.len() + stream.len());
            let header_len = data.len();
            data.extend_from_slice(&tree);
            data.extend_from_slice(&stream);
            assert_eq!(
                decode(&data, &mut prev).unwrap(),
                (lits.clone(), data.len()),
                "compressed, size format {size_format}"
            );

            // A treeless section reuses the table from the previous one.
            let mut data = compressed_header(3, size_format, regen, stream.len());
            data.extend_from_slice(&stream);
            assert_eq!(
                decode(&data, &mut prev).unwrap(),
                (lits, header_len + stream.len()),
                "treeless, size format {size_format}"
            );
        }
    }

    #[test]
    fn malformed_sections_are_rejected() {
        let mut none = None;
        assert_eq!(decode(&[], &mut none).err(), Some(ZstdError::UnexpectedEof));
        // Truncated headers in each multi-byte size format.
        assert_eq!(
            decode(&[0b0100], &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        assert_eq!(
            decode(&[0b1100, 0], &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        assert_eq!(
            decode(&[0b0010, 0], &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        assert_eq!(
            decode(&[0b1010, 0, 0], &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        assert_eq!(
            decode(&[0b1110, 0, 0, 0], &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        // Raw literals longer than the block, and RLE without its byte.
        assert_eq!(
            decode(&[raw_header(0, 5), b"abc".to_vec()].concat(), &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        assert_eq!(
            decode(&raw_header(1, 5), &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        // Compressed payload shorter than its declared size.
        assert_eq!(
            decode(&compressed_header(2, 0, 10, 20), &mut none).err(),
            Some(ZstdError::UnexpectedEof)
        );
        // Treeless literals with no earlier table.
        let data = [compressed_header(3, 0, 10, 1), vec![0x80]].concat();
        assert!(matches!(
            decode(&data, &mut none),
            Err(ZstdError::HuffmanError(_))
        ));
        assert!(none.is_none());
    }

    #[test]
    fn literal_sizes_above_the_limit_are_rejected() {
        let mut scratch = Vec::new();
        let mut prev = None;
        let limit = 1000;
        let raw = [raw_header(0, limit + 1), sample(limit + 1)].concat();
        let rle = [raw_header(1, limit + 1), vec![b'r']].concat();
        let comp = [compressed_header(2, 1, limit + 1, 4), vec![0; 4]].concat();
        for data in [raw, rle, comp] {
            let result = decode_literals_into_with_limit(&data, &mut prev, &mut scratch, limit);
            assert!(matches!(result, Err(ZstdError::CorruptData(_))));
        }
        let ok = [raw_header(0, limit), sample(limit)].concat();
        assert!(decode_literals_into_with_limit(&ok, &mut prev, &mut scratch, limit).is_ok());
    }

    #[test]
    fn four_streams_need_six_literals_and_a_valid_jump_table() {
        let lits = sample(100);
        let mut freqs = [0u32; 256];
        for &b in &lits {
            freqs[b as usize] += 1;
        }
        let table = HuffmanTable::from_frequencies(&freqs).unwrap();
        let mut prev = Some(HuffmanDecodeTable::from_huffman_table(&table));

        let data = [compressed_header(3, 1, 5, 8), vec![0; 8]].concat();
        assert!(matches!(
            decode(&data, &mut prev),
            Err(ZstdError::HuffmanError(_))
        ));

        let data = [compressed_header(3, 1, 100, 4), vec![0; 4]].concat();
        assert_eq!(
            decode(&data, &mut prev).err(),
            Some(ZstdError::UnexpectedEof)
        );

        // Stream sizes in the jump table add up to more than the payload.
        let jump = [0xFF, 0x00, 0x01, 0x00, 0x01, 0x00, 0, 0];
        let data = [compressed_header(3, 1, 100, jump.len()), jump.to_vec()].concat();
        assert!(matches!(
            decode(&data, &mut prev),
            Err(ZstdError::CorruptData(_))
        ));
    }
}
