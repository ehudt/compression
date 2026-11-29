//! Decoding of the sequences section within a compressed block.
//!
//! Sequences describe copy commands: (literal_length, match_length, offset).
//! Applying them reconstructs the original data.

use crate::error::{Result, ZstdError};
use crate::fse::{BitReader, FseDecodeTable, build_decode_table, read_distribution_table};
use crate::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, LITERALS_LENGTH_EXTRA,
    MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_EXTRA,
    OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use std::sync::OnceLock;

/// Saved FSE decode table for cross-block Repeat mode (mode 3).
#[derive(Clone)]
pub enum SavedFseTable {
    Static(&'static FseDecodeTable),
    Owned(FseDecodeTable),
}

impl SavedFseTable {
    #[inline(always)]
    fn as_ref(&self) -> &FseDecodeTable {
        match self {
            SavedFseTable::Static(t) => t,
            SavedFseTable::Owned(t) => t,
        }
    }
}

/// Frame-scoped previous sequence FSE decode tables (for Repeat mode = 3).
#[derive(Default)]
pub struct DecoderFseTables {
    pub ll: Option<SavedFseTable>,
    pub of: Option<SavedFseTable>,
    pub ml: Option<SavedFseTable>,
}

fn predefined_ll_table() -> &'static FseDecodeTable {
    static TABLE: OnceLock<FseDecodeTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        build_decode_table(
            &LITERALS_LENGTH_DEFAULT_NORM,
            LITERALS_LENGTH_DEFAULT_ACCURACY,
        )
        .expect("valid predefined LL decode table")
    })
}

fn predefined_of_table() -> &'static FseDecodeTable {
    static TABLE: OnceLock<FseDecodeTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        build_decode_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY)
            .expect("valid predefined OF decode table")
    })
}

fn predefined_ml_table() -> &'static FseDecodeTable {
    static TABLE: OnceLock<FseDecodeTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        build_decode_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY)
            .expect("valid predefined ML decode table")
    })
}

/// A single decoded sequence command.
#[derive(Debug, Clone, Copy)]
pub struct Sequence {
    /// Number of literal bytes to copy before the match.
    pub literal_length: usize,
    /// Number of bytes to copy from the match.
    pub match_length: usize,
    /// Offset (back-reference distance from current output position).
    pub offset: usize,
}

/// Decode the sequences section of a compressed block.
///
/// `data` is the raw sequences section bytes.
/// Returns the list of sequences and the number of bytes consumed.
pub fn decode_sequences(data: &[u8]) -> Result<(Vec<Sequence>, usize)> {
    let mut repeat_offsets = [1usize, 4, 8];
    decode_sequences_with_offsets(data, &mut repeat_offsets)
}

/// Decode sequences, threading repeat-offset state across calls (for multi-block frames).
pub fn decode_sequences_with_offsets(
    data: &[u8],
    repeat_offsets: &mut [usize; 3],
) -> Result<(Vec<Sequence>, usize)> {
    let mut fse_tables = DecoderFseTables::default();
    decode_sequences_with_state(data, repeat_offsets, &mut fse_tables)
}

/// Decode sequences with both repeat-offset state and cross-block FSE table state.
pub fn decode_sequences_with_state(
    data: &[u8],
    repeat_offsets: &mut [usize; 3],
    prev_tables: &mut DecoderFseTables,
) -> Result<(Vec<Sequence>, usize)> {
    if data.is_empty() {
        return Ok((vec![], 0));
    }

    // Byte 0: number of sequences (special encoding)
    let (num_sequences, mut offset) = read_sequence_count(data)?;
    if num_sequences == 0 {
        return Ok((vec![], offset));
    }

    // Byte at `offset`: symbol compression modes
    if data.len() <= offset {
        return Err(ZstdError::UnexpectedEof);
    }
    let mode_byte = data[offset];
    offset += 1;

    let ll_mode = (mode_byte >> 6) & 0x3;
    let of_mode = (mode_byte >> 4) & 0x3;
    let ml_mode = (mode_byte >> 2) & 0x3;

    // Build/update decode tables for each symbol type (supporting Repeat mode 3)
    let tables_size =
        resolve_sequence_tables(&data[offset..], ll_mode, of_mode, ml_mode, prev_tables)?;
    offset += tables_size;

    let ll_tbl = prev_tables.ll.as_ref().unwrap().as_ref();
    let of_tbl = prev_tables.of.as_ref().unwrap().as_ref();
    let ml_tbl = prev_tables.ml.as_ref().unwrap().as_ref();

    // Remaining bytes form the FSE bitstream (read backwards)
    let bitstream = &data[offset..];
    let sequences = decode_sequence_bitstream(
        bitstream,
        num_sequences,
        ll_tbl,
        of_tbl,
        ml_tbl,
        repeat_offsets,
    )?;

    Ok((sequences, data.len()))
}

/// Decode and immediately execute sequences into `output` in a single fused pass.
///
/// Avoids allocating an intermediate `Vec<Sequence>` and avoids the pre-sum pass.
pub fn decode_and_execute_sequences(
    data: &[u8],
    literals: &[u8],
    repeat_offsets: &mut [usize; 3],
    prev_tables: &mut DecoderFseTables,
    output: &mut Vec<u8>,
) -> Result<()> {
    if data.is_empty() {
        output.extend_from_slice(literals);
        return Ok(());
    }

    let (num_sequences, mut offset) = read_sequence_count(data)?;
    if num_sequences == 0 {
        output.extend_from_slice(literals);
        return Ok(());
    }

    if data.len() <= offset {
        return Err(ZstdError::UnexpectedEof);
    }
    let mode_byte = data[offset];
    offset += 1;

    let ll_mode = (mode_byte >> 6) & 0x3;
    let of_mode = (mode_byte >> 4) & 0x3;
    let ml_mode = (mode_byte >> 2) & 0x3;

    let tables_size =
        resolve_sequence_tables(&data[offset..], ll_mode, of_mode, ml_mode, prev_tables)?;
    offset += tables_size;

    let bitstream = &data[offset..];
    let ll_tbl = prev_tables.ll.as_ref().unwrap().as_ref();
    let of_tbl = prev_tables.of.as_ref().unwrap().as_ref();
    let ml_tbl = prev_tables.ml.as_ref().unwrap().as_ref();

    // Reserve at least one full zstd block (128 KiB) if spare capacity is smaller.
    // When frame content_size was known up front, output already has full capacity so this is a no-op.
    const MAX_BLOCK_BYTES: usize = 128 * 1024;
    if output.capacity() - output.len() < MAX_BLOCK_BYTES {
        output.reserve(MAX_BLOCK_BYTES);
    }

    let mut reader = BitReader::new(bitstream);
    let ll_log = ll_tbl.accuracy_log as u32;
    let of_log = of_tbl.accuracy_log as u32;
    let ml_log = ml_tbl.accuracy_log as u32;

    let mut ll_state = reader.read_bits_fast(ll_log) as usize;
    let mut of_state = reader.read_bits_fast(of_log) as usize;
    let mut ml_state = reader.read_bits_fast(ml_log) as usize;
    reader.reload();

    let ll_entries = ll_tbl.table.as_slice();
    let of_entries = of_tbl.table.as_slice();
    let ml_entries = ml_tbl.table.as_slice();

    let mut lit_pos = 0usize;
    let lit_len_total = literals.len();
    let lit_ptr = literals.as_ptr();

    for seq_idx in 0..num_sequences {
        if of_state >= of_entries.len()
            || ml_state >= ml_entries.len()
            || ll_state >= ll_entries.len()
        {
            return Err(ZstdError::SequenceError("FSE state out of bounds"));
        }
        let of_entry = unsafe { *of_entries.get_unchecked(of_state) };
        let ml_entry = unsafe { *ml_entries.get_unchecked(ml_state) };
        let ll_entry = unsafe { *ll_entries.get_unchecked(ll_state) };

        let of_code = of_entry.symbol as usize;
        let ml_code = ml_entry.symbol as usize;
        let ll_code = ll_entry.symbol as usize;

        if of_code > 31 {
            return Err(ZstdError::SequenceError("offset code too large"));
        }
        if ml_code >= MATCH_LENGTH_EXTRA.len() {
            return Err(ZstdError::SequenceError("ml_code out of range"));
        }
        if ll_code >= LITERALS_LENGTH_EXTRA.len() {
            return Err(ZstdError::SequenceError("ll_code out of range"));
        }

        // Read extra bits: OF, ML, LL. Reload mid-way only if OF > 24 bits.
        let of_extra = reader.read_bits_fast(of_code as u32) as usize;
        if of_code > 24 {
            reader.reload();
        }
        let raw_offset = (1usize << of_code) + of_extra;

        let (ml_base, ml_extra_bits) = unsafe { *MATCH_LENGTH_EXTRA.get_unchecked(ml_code) };
        let ml_extra = reader.read_bits_fast(ml_extra_bits as u32) as u32;
        let match_length = (ml_base + ml_extra) as usize;

        let (ll_base, ll_extra_bits) = unsafe { *LITERALS_LENGTH_EXTRA.get_unchecked(ll_code) };
        let ll_extra = reader.read_bits_fast(ll_extra_bits as u32) as u32;
        let literal_length = (ll_base + ll_extra) as usize;

        // Single reload before the 3 FSE state transitions (total <= 26 bits).
        if seq_idx + 1 < num_sequences {
            reader.reload();
            let ll_extra_state = reader.read_bits_fast(ll_entry.num_bits as u32) as usize;
            ll_state = ll_entry.base_line as usize + ll_extra_state;

            let ml_extra_state = reader.read_bits_fast(ml_entry.num_bits as u32) as usize;
            ml_state = ml_entry.base_line as usize + ml_extra_state;

            let of_extra_state = reader.read_bits_fast(of_entry.num_bits as u32) as usize;
            of_state = of_entry.base_line as usize + of_extra_state;
            reader.reload();
        }

        // Resolve repeat offsets
        let seq_offset = if raw_offset <= 3 {
            let rep_idx = raw_offset - 1;
            if ll_code == 0 {
                if rep_idx == 2 {
                    let o = repeat_offsets[0].wrapping_sub(1);
                    repeat_offsets[2] = repeat_offsets[1];
                    repeat_offsets[1] = repeat_offsets[0];
                    repeat_offsets[0] = o;
                    o
                } else {
                    let o = repeat_offsets[rep_idx + 1];
                    if rep_idx == 1 {
                        repeat_offsets[2] = repeat_offsets[1];
                    }
                    repeat_offsets[1] = repeat_offsets[0];
                    repeat_offsets[0] = o;
                    o
                }
            } else {
                let o = repeat_offsets[rep_idx];
                if rep_idx == 2 {
                    repeat_offsets[2] = repeat_offsets[1];
                    repeat_offsets[1] = repeat_offsets[0];
                    repeat_offsets[0] = o;
                } else if rep_idx == 1 {
                    repeat_offsets[1] = repeat_offsets[0];
                    repeat_offsets[0] = o;
                }
                o
            }
        } else {
            let o = raw_offset - 3;
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = o;
            o
        };

        // Ensure spare capacity for this sequence (cold path if > reserved).
        let needed = literal_length
            .checked_add(match_length)
            .ok_or(ZstdError::CorruptData("decoded block size overflow"))?;
        if output.capacity() - output.len() < needed {
            output.reserve(needed);
        }

        // Copy literals directly into spare capacity
        let lit_end = lit_pos
            .checked_add(literal_length)
            .ok_or(ZstdError::CorruptData("literal position overflow"))?;
        if lit_end > lit_len_total {
            return Err(ZstdError::CorruptData("literal position out of bounds"));
        }
        if literal_length > 0 {
            let cur_len = output.len();
            unsafe {
                std::ptr::copy_nonoverlapping(
                    lit_ptr.add(lit_pos),
                    output.as_mut_ptr().add(cur_len),
                    literal_length,
                );
                output.set_len(cur_len + literal_length);
            }
            lit_pos = lit_end;
        }

        // Copy match bytes
        if seq_offset == 0 {
            return Err(ZstdError::CorruptData("zero offset"));
        }
        let cur_len = output.len();
        if seq_offset > cur_len {
            return Err(ZstdError::CorruptData("offset exceeds available history"));
        }
        copy_match_unchecked(output, cur_len, seq_offset, match_length);
    }

    // Copy any trailing literals
    if lit_pos < lit_len_total {
        output.extend_from_slice(&literals[lit_pos..]);
    }

    Ok(())
}

fn read_sequence_count(data: &[u8]) -> Result<(usize, usize)> {
    let b0 = data[0] as usize;
    if b0 == 0 {
        Ok((0, 1))
    } else if b0 < 128 {
        Ok((b0, 1))
    } else if b0 < 255 {
        if data.len() < 2 {
            return Err(ZstdError::UnexpectedEof);
        }
        let count = ((b0 - 128) << 8) + data[1] as usize;
        Ok((count, 2))
    } else {
        if data.len() < 3 {
            return Err(ZstdError::UnexpectedEof);
        }
        let count = data[1] as usize + (data[2] as usize * 256) + 0x7F00;
        Ok((count, 3))
    }
}

fn resolve_sequence_tables(
    data: &[u8],
    ll_mode: u8,
    of_mode: u8,
    ml_mode: u8,
    prev_tables: &mut DecoderFseTables,
) -> Result<usize> {
    let mut offset = 0;

    let consumed = resolve_mode_table(data, ll_mode, TableType::LiteralLength, &mut prev_tables.ll)?;
    offset += consumed;
    let consumed = resolve_mode_table(
        &data[offset..],
        of_mode,
        TableType::Offset,
        &mut prev_tables.of,
    )?;
    offset += consumed;
    let consumed = resolve_mode_table(
        &data[offset..],
        ml_mode,
        TableType::MatchLength,
        &mut prev_tables.ml,
    )?;
    offset += consumed;

    Ok(offset)
}

#[derive(Clone, Copy)]
enum TableType {
    LiteralLength,
    Offset,
    MatchLength,
}

fn resolve_mode_table(
    data: &[u8],
    mode: u8,
    ty: TableType,
    slot: &mut Option<SavedFseTable>,
) -> Result<usize> {
    match mode {
        0 => {
            // Predefined table (cached statically — zero allocation per block)
            let table = match ty {
                TableType::LiteralLength => predefined_ll_table(),
                TableType::Offset => predefined_of_table(),
                TableType::MatchLength => predefined_ml_table(),
            };
            *slot = Some(SavedFseTable::Static(table));
            Ok(0)
        }
        1 => {
            // RLE: single symbol
            if data.is_empty() {
                return Err(ZstdError::UnexpectedEof);
            }
            let sym = data[0];
            *slot = Some(SavedFseTable::Owned(build_rle_table(sym)));
            Ok(1)
        }
        2 => {
            // FSE-compressed table
            let (norm, accuracy, consumed) = read_distribution_table(data)?;
            let max_log = match ty {
                TableType::LiteralLength => 9,
                TableType::Offset => 8,
                TableType::MatchLength => 9,
            };
            if accuracy > max_log {
                return Err(ZstdError::SequenceError("FSE table accuracy_log exceeds max"));
            }
            *slot = Some(SavedFseTable::Owned(build_decode_table(&norm, accuracy)?));
            Ok(consumed)
        }
        3 => {
            // Repeat: reuse previous compressed block's table
            if slot.is_none() {
                return Err(ZstdError::SequenceError(
                    "repeat mode used without a previous FSE table",
                ));
            }
            Ok(0)
        }
        _ => Err(ZstdError::SequenceError("unknown mode")),
    }
}

fn build_rle_table(sym: u8) -> FseDecodeTable {
    use crate::fse::FseDecodeEntry;
    FseDecodeTable {
        accuracy_log: 0,
        table: vec![FseDecodeEntry {
            symbol: sym,
            num_bits: 0,
            base_line: 0,
            next_state: 0,
        }],
    }
}

fn decode_sequence_bitstream(
    data: &[u8],
    num_sequences: usize,
    ll_table: &FseDecodeTable,
    of_table: &FseDecodeTable,
    ml_table: &FseDecodeTable,
    repeat_offsets: &mut [usize; 3],
) -> Result<Vec<Sequence>> {
    let mut reader = BitReader::new(data);
    let ll_log = ll_table.accuracy_log as u32;
    let of_log = of_table.accuracy_log as u32;
    let ml_log = ml_table.accuracy_log as u32;

    // Initialize states
    let mut ll_state = reader.read_bits(ll_log) as usize;
    let mut of_state = reader.read_bits(of_log) as usize;
    let mut ml_state = reader.read_bits(ml_log) as usize;

    let mut sequences = Vec::with_capacity(num_sequences);

    for seq_idx in 0..num_sequences {
        // Read offset code
        let of_entry = &of_table.table[of_state];
        let of_code = of_entry.symbol as usize;
        // Read match length code
        let ml_entry = &ml_table.table[ml_state];
        let ml_code = ml_entry.symbol as usize;
        // Read literal length code
        let ll_entry = &ll_table.table[ll_state];
        let ll_code = ll_entry.symbol as usize;

        // zstd bitstream order (per spec §3.1.1.3.2, confirmed by reference decoder):
        // For each sequence: extra bits first (OF, ML, LL), then state transitions (LL, ML, OF).
        // State transitions are skipped for the last sequence.

        // Decode offset extra bits first
        let raw_offset = if of_code <= 31 {
            let extra_bits = of_code as u32;
            let extra = reader.read_bits(extra_bits) as usize;
            (1usize << of_code) + extra
        } else {
            return Err(ZstdError::SequenceError("offset code too large"));
        };

        // Handle repeat offsets
        let offset = if raw_offset <= 3 {
            let rep_idx = raw_offset - 1;
            if ll_code == 0 {
                // Special: if ll_code == 0, repeat offsets are shifted
                if rep_idx == 2 {
                    let o = repeat_offsets[0] - 1;
                    repeat_offsets[2] = repeat_offsets[1];
                    repeat_offsets[1] = repeat_offsets[0];
                    repeat_offsets[0] = o;
                    o
                } else {
                    let o = repeat_offsets[rep_idx + 1];
                    if rep_idx == 1 {
                        repeat_offsets[2] = repeat_offsets[1];
                    }
                    repeat_offsets[1] = repeat_offsets[0];
                    repeat_offsets[0] = o;
                    o
                }
            } else {
                let o = repeat_offsets[rep_idx];
                // Rotate
                for i in (1..=rep_idx).rev() {
                    repeat_offsets[i] = repeat_offsets[i - 1];
                }
                repeat_offsets[0] = o;
                o
            }
        } else {
            let o = raw_offset - 3;
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = o;
            o
        };

        // Decode match length extra bits (second, after OF extra)
        if ml_code >= MATCH_LENGTH_EXTRA.len() {
            return Err(ZstdError::SequenceError("ml_code out of range"));
        }
        let (ml_base, ml_extra_bits) = MATCH_LENGTH_EXTRA[ml_code];
        let ml_extra = reader.read_bits(ml_extra_bits as u32) as u32;
        let match_length = (ml_base + ml_extra) as usize;

        // Decode literal length extra bits (third, after ML extra)
        if ll_code >= LITERALS_LENGTH_EXTRA.len() {
            return Err(ZstdError::SequenceError("ll_code out of range"));
        }
        let (ll_base, ll_extra_bits) = LITERALS_LENGTH_EXTRA[ll_code];
        let ll_extra = reader.read_bits(ll_extra_bits as u32) as u32;
        let literal_length = (ll_base + ll_extra) as usize;

        // Advance FSE states AFTER reading extra bits (for non-last sequences).
        // Read order: LL transition, ML transition, OF transition.
        if seq_idx + 1 < num_sequences {
            let ll_nb = ll_entry.num_bits as u32;
            let ll_extra_state = reader.read_bits(ll_nb) as usize;
            ll_state = ll_entry.base_line as usize + ll_extra_state;

            let ml_nb = ml_entry.num_bits as u32;
            let ml_extra_state = reader.read_bits(ml_nb) as usize;
            ml_state = ml_entry.base_line as usize + ml_extra_state;

            let of_nb = of_entry.num_bits as u32;
            let of_extra_state = reader.read_bits(of_nb) as usize;
            of_state = of_entry.base_line as usize + of_extra_state;
        }

        sequences.push(Sequence {
            literal_length,
            match_length,
            offset,
        });
    }

    Ok(sequences)
}

/// Apply decoded sequences to reconstruct the original data.
///
/// `literals` is the decoded literals buffer.
pub fn execute_sequences(
    sequences: &[Sequence],
    literals: &[u8],
    output: &mut Vec<u8>,
) -> Result<()> {
    let additional_output = literals
        .len()
        .checked_add(sequences.iter().map(|seq| seq.match_length).sum::<usize>())
        .ok_or(ZstdError::CorruptData("decoded block size overflow"))?;
    output.reserve(additional_output);

    let mut lit_pos = 0usize;

    for seq in sequences {
        // Copy literal bytes
        let lit_end = lit_pos + seq.literal_length;
        if lit_end > literals.len() {
            return Err(ZstdError::CorruptData("literal position out of bounds"));
        }
        output.extend_from_slice(&literals[lit_pos..lit_end]);
        lit_pos = lit_end;

        // Copy from match
        if seq.offset == 0 {
            return Err(ZstdError::CorruptData("zero offset"));
        }

        let current_len = output.len();
        if seq.offset > current_len {
            return Err(ZstdError::CorruptData("offset exceeds available history"));
        }

        copy_match(output, seq.offset, seq.match_length)?;
    }

    // Copy any trailing literals
    if lit_pos < literals.len() {
        output.extend_from_slice(&literals[lit_pos..]);
    }

    Ok(())
}

#[inline(always)]
fn copy_match_unchecked(
    output: &mut Vec<u8>,
    cur_len: usize,
    offset: usize,
    match_length: usize,
) {
    debug_assert!(offset > 0 && offset <= cur_len);
    debug_assert!(cur_len + match_length <= output.capacity());
    unsafe {
        let base = output.as_mut_ptr();
        let src_start = cur_len - offset;
        let dst = base.add(cur_len);
        if offset >= match_length {
            // Non-overlapping copy (vast majority of matches)
            std::ptr::copy_nonoverlapping(base.add(src_start), dst, match_length);
        } else if offset == 1 {
            // Single-byte RLE match
            let byte = *base.add(src_start);
            std::ptr::write_bytes(dst, byte, match_length);
        } else {
            // Overlapping match: copy initial `offset` bytes, then double-copy
            std::ptr::copy_nonoverlapping(base.add(src_start), dst, offset);
            let mut copied = offset;
            while copied < match_length {
                let chunk = copied.min(match_length - copied);
                std::ptr::copy_nonoverlapping(dst, dst.add(copied), chunk);
                copied += chunk;
            }
        }
        output.set_len(cur_len + match_length);
    }
}

fn copy_match(output: &mut Vec<u8>, offset: usize, match_length: usize) -> Result<()> {
    let current_len = output.len();
    if offset == 0 || offset > current_len {
        return Err(ZstdError::CorruptData("history reference out of bounds"));
    }
    copy_match_unchecked(output, current_len, offset, match_length);
    Ok(())
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn decode_reference_bitstream() {
        // Reference bitstream for "hello world " * 100 compressed at level 1
        // Expected: ll=12, ml=1188, offset=12
        let seq_section = &[0x01u8, 0x00, 0xa1, 0xfc, 0x2f, 0x49];

        let (seqs, _) = decode_sequences(seq_section).expect("decode failed");

        assert_eq!(seqs.len(), 1);
        assert_eq!(seqs[0].literal_length, 12, "literal_length mismatch");
        assert_eq!(seqs[0].match_length, 1188, "match_length mismatch");
        assert_eq!(seqs[0].offset, 12, "offset mismatch");
    }

    #[test]
    fn execute_sequences_handles_overlapping_matches() {
        let sequences = [Sequence {
            literal_length: 1,
            match_length: 5,
            offset: 1,
        }];
        let mut output = Vec::new();

        execute_sequences(&sequences, b"a", &mut output).unwrap();

        assert_eq!(output, b"aaaaaa");
    }
}
