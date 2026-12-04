//! Decoding of the sequences section within a compressed block.
//!
//! Sequences describe copy commands: (literal_length, match_length, offset).
//! Applying them reconstructs the original data.

use super::DecodeLimits;
use crate::error::{Result, ZstdError};
use crate::fse::{BitReader, FseDecodeTable, build_decode_table, read_distribution_table_into};
use crate::once::OnceLock;
use crate::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, LITERALS_LENGTH_EXTRA,
    MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_EXTRA,
    OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

/// Pre-packed 8-byte sequence FSE decode entry (mirrors zstd's `ZSTD_seqSymbol`).
///
/// Pre-validates symbol bounds and folds extra-bits / base values into a single lookup.
#[derive(Debug, Clone, Copy)]
pub struct SeqFseEntry {
    pub base_value: u32,
    pub base_line: u16,
    pub num_bits: u8,
    pub extra_bits: u8,
}

/// Pre-packed sequence FSE decode table for zero-secondary-lookup decoding.
///
/// Invariant: every entry satisfies `base_line as usize + (1usize << num_bits) <= table.len()`,
/// `num_bits <= accuracy_log <= 9`, and `extra_bits <= 31`.
#[derive(Debug, Clone)]
pub struct SeqFseTable {
    accuracy_log: u8,
    table: Vec<SeqFseEntry>,
}

impl SeqFseTable {
    fn from_fse_table(src: &FseDecodeTable, ty: TableType) -> Result<Self> {
        let max_log = match ty {
            TableType::LiteralLength | TableType::MatchLength => 9,
            TableType::Offset => 8,
        };
        if src.accuracy_log > max_log {
            return Err(ZstdError::SequenceError("FSE accuracy_log exceeds maximum"));
        }
        let table_size = 1usize << src.accuracy_log;
        if src.table.len() != table_size {
            return Err(ZstdError::SequenceError(
                "FSE table length does not match accuracy_log",
            ));
        }
        let mut table = Vec::with_capacity(table_size);
        for entry in &src.table {
            if entry.num_bits > src.accuracy_log {
                return Err(ZstdError::SequenceError(
                    "FSE entry num_bits exceeds accuracy_log",
                ));
            }
            let max_next = (entry.base_line as usize)
                .checked_add(1usize << entry.num_bits)
                .ok_or(ZstdError::SequenceError("FSE table transition overflow"))?;
            if max_next > table_size {
                return Err(ZstdError::SequenceError(
                    "FSE table transition out of bounds",
                ));
            }
            let sym = entry.symbol as usize;
            let (base_value, extra_bits) = match ty {
                TableType::LiteralLength => {
                    if sym >= LITERALS_LENGTH_EXTRA.len() {
                        return Err(ZstdError::SequenceError("ll_code out of range"));
                    }
                    LITERALS_LENGTH_EXTRA[sym]
                }
                TableType::MatchLength => {
                    if sym >= MATCH_LENGTH_EXTRA.len() {
                        return Err(ZstdError::SequenceError("ml_code out of range"));
                    }
                    MATCH_LENGTH_EXTRA[sym]
                }
                TableType::Offset => {
                    if sym > 31 {
                        return Err(ZstdError::SequenceError("offset code too large"));
                    }
                    (1u32 << sym, sym as u8)
                }
            };
            table.push(SeqFseEntry {
                base_value,
                base_line: entry.base_line,
                num_bits: entry.num_bits,
                extra_bits,
            });
        }
        Ok(Self {
            accuracy_log: src.accuracy_log,
            table,
        })
    }

    fn rle(sym: u8, ty: TableType) -> Result<Self> {
        let mut t = Self {
            accuracy_log: 0,
            table: Vec::with_capacity(1),
        };
        t.rebuild_rle(sym, ty)?;
        Ok(t)
    }

    fn rebuild_rle(&mut self, sym: u8, ty: TableType) -> Result<()> {
        let (base_value, extra_bits) = seq_symbol_info(sym as usize, ty)?;
        self.accuracy_log = 0;
        self.table.clear();
        self.table.push(SeqFseEntry {
            base_value,
            base_line: 0,
            num_bits: 0,
            extra_bits,
        });
        Ok(())
    }

    /// Build a `SeqFseTable` directly from normalized counts into `self.table` using stack scratch
    /// (zero intermediate `FseDecodeTable` or heap allocations when `self.table` has capacity).
    fn rebuild_from_norm(&mut self, norm: &[i16], accuracy_log: u8, ty: TableType) -> Result<()> {
        if !(5..=9).contains(&accuracy_log) {
            return Err(ZstdError::FseError("accuracy_log out of range"));
        }
        if norm.len() > 256 {
            return Err(ZstdError::FseError("too many symbols in FSE table"));
        }
        let table_size = 1usize << accuracy_log;
        let high_threshold = table_size - 1;
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        let mask = table_size - 1;

        let mut symbol_next = [0u16; 256];
        let mut table_symbol = [0u8; 512];

        let mut pos = high_threshold;
        let mut high_count = 0usize;
        let mut total = 0usize;
        for (sym, &n) in norm.iter().enumerate() {
            if n == -1 {
                // Validate symbol bounds upfront
                seq_symbol_info(sym, ty)?;
                if high_count >= table_size {
                    return Err(ZstdError::FseError("too many low-prob symbols"));
                }
                table_symbol[pos] = sym as u8;
                pos = pos.wrapping_sub(1);
                high_count += 1;
                symbol_next[sym] = 1;
                total += 1;
            } else if n > 0 {
                seq_symbol_info(sym, ty)?;
                total += n as usize;
            } else if n < -1 {
                return Err(ZstdError::FseError("invalid normalized count"));
            }
        }
        if total != table_size {
            return Err(ZstdError::FseError(
                "normalized counts do not sum to table_size",
            ));
        }

        let limit = table_size - high_count;
        let mut spread_pos = 0usize;
        for (sym, &n) in norm.iter().enumerate() {
            if n <= 0 {
                continue;
            }
            symbol_next[sym] = n as u16;
            for _ in 0..n {
                table_symbol[spread_pos] = sym as u8;
                spread_pos = (spread_pos + step) & mask;
                while spread_pos >= limit {
                    spread_pos = (spread_pos + step) & mask;
                }
            }
        }

        self.accuracy_log = accuracy_log;
        self.table.clear();
        self.table.reserve(table_size);
        for &sym_u8 in &table_symbol[..table_size] {
            let sym = sym_u8 as usize;
            let x = symbol_next[sym];
            symbol_next[sym] = x + 1;
            let num_bits = (accuracy_log as u16 - x.ilog2() as u16) as u8;
            let base_line = ((x as u32) << num_bits) as u16 - table_size as u16;
            // SAFETY: Every `sym` placed into `table_symbol[..table_size]` had `n == -1` or `n > 0`
            // and was already validated by `seq_symbol_info(sym, ty)?` above.
            let (base_value, extra_bits) = unsafe { seq_symbol_info_unchecked(sym, ty) };
            self.table.push(SeqFseEntry {
                base_value,
                base_line,
                num_bits,
                extra_bits,
            });
        }
        Ok(())
    }
}

#[inline(always)]
fn seq_symbol_info(sym: usize, ty: TableType) -> Result<(u32, u8)> {
    match ty {
        TableType::LiteralLength => {
            if sym >= LITERALS_LENGTH_EXTRA.len() {
                return Err(ZstdError::SequenceError("ll_code out of range"));
            }
            Ok(LITERALS_LENGTH_EXTRA[sym])
        }
        TableType::MatchLength => {
            if sym >= MATCH_LENGTH_EXTRA.len() {
                return Err(ZstdError::SequenceError("ml_code out of range"));
            }
            Ok(MATCH_LENGTH_EXTRA[sym])
        }
        TableType::Offset => {
            if sym > 31 {
                return Err(ZstdError::SequenceError("offset code too large"));
            }
            Ok((1u32 << sym, sym as u8))
        }
    }
}

/// # Safety
/// Caller must ensure `sym` was validated by [`seq_symbol_info`] for `ty`:
/// - `LiteralLength`: `sym < LITERALS_LENGTH_EXTRA.len()`
/// - `MatchLength`: `sym < MATCH_LENGTH_EXTRA.len()`
/// - `Offset`: `sym <= 31`
#[inline(always)]
unsafe fn seq_symbol_info_unchecked(sym: usize, ty: TableType) -> (u32, u8) {
    match ty {
        TableType::LiteralLength => {
            // SAFETY: Caller guarantees `sym < LITERALS_LENGTH_EXTRA.len()`.
            unsafe { *LITERALS_LENGTH_EXTRA.get_unchecked(sym) }
        }
        TableType::MatchLength => {
            // SAFETY: Caller guarantees `sym < MATCH_LENGTH_EXTRA.len()`.
            unsafe { *MATCH_LENGTH_EXTRA.get_unchecked(sym) }
        }
        TableType::Offset => (1u32 << sym, sym as u8),
    }
}

/// Saved FSE decode table for cross-block Repeat mode (mode 3) and formatted dictionaries.
#[derive(Debug, Clone)]
pub enum SavedFseTable {
    Static(&'static SeqFseTable),
    Shared(Arc<SeqFseTable>),
    Owned(SeqFseTable),
}

impl SavedFseTable {
    #[inline(always)]
    fn as_ref(&self) -> &SeqFseTable {
        match self {
            SavedFseTable::Static(t) => t,
            SavedFseTable::Shared(t) => t,
            SavedFseTable::Owned(t) => t,
        }
    }

    /// Build a `SavedFseTable` for literal-length codes from a raw `FseDecodeTable`.
    pub fn from_ll_decode(src: &FseDecodeTable) -> Result<Self> {
        Ok(Self::Owned(SeqFseTable::from_fse_table(
            src,
            TableType::LiteralLength,
        )?))
    }

    /// Build a `SavedFseTable` for offset codes from a raw `FseDecodeTable`.
    pub fn from_of_decode(src: &FseDecodeTable) -> Result<Self> {
        Ok(Self::Owned(SeqFseTable::from_fse_table(
            src,
            TableType::Offset,
        )?))
    }

    /// Build a `SavedFseTable` for match-length codes from a raw `FseDecodeTable`.
    pub fn from_ml_decode(src: &FseDecodeTable) -> Result<Self> {
        Ok(Self::Owned(SeqFseTable::from_fse_table(
            src,
            TableType::MatchLength,
        )?))
    }

    /// Build a shared `SavedFseTable` for literal-length codes directly from normalized counts.
    pub(crate) fn from_ll_norm_shared(norm: &[i16], accuracy_log: u8) -> Result<Self> {
        if accuracy_log > 9 {
            return Err(ZstdError::SequenceError("LL accuracy_log exceeds 9"));
        }
        let mut t = SeqFseTable {
            accuracy_log: 0,
            table: Vec::with_capacity(1usize << accuracy_log),
        };
        t.rebuild_from_norm(norm, accuracy_log, TableType::LiteralLength)?;
        Ok(Self::Shared(Arc::new(t)))
    }

    /// Build a shared `SavedFseTable` for offset codes directly from normalized counts.
    pub(crate) fn from_of_norm_shared(norm: &[i16], accuracy_log: u8) -> Result<Self> {
        if accuracy_log > 8 {
            return Err(ZstdError::SequenceError("OF accuracy_log exceeds 8"));
        }
        let mut t = SeqFseTable {
            accuracy_log: 0,
            table: Vec::with_capacity(1usize << accuracy_log),
        };
        t.rebuild_from_norm(norm, accuracy_log, TableType::Offset)?;
        Ok(Self::Shared(Arc::new(t)))
    }

    /// Build a shared `SavedFseTable` for match-length codes directly from normalized counts.
    pub(crate) fn from_ml_norm_shared(norm: &[i16], accuracy_log: u8) -> Result<Self> {
        if accuracy_log > 9 {
            return Err(ZstdError::SequenceError("ML accuracy_log exceeds 9"));
        }
        let mut t = SeqFseTable {
            accuracy_log: 0,
            table: Vec::with_capacity(1usize << accuracy_log),
        };
        t.rebuild_from_norm(norm, accuracy_log, TableType::MatchLength)?;
        Ok(Self::Shared(Arc::new(t)))
    }
}

/// Frame-scoped previous sequence FSE decode tables (for Repeat mode = 3).
///
/// The slots are private because the decoder's `unsafe` code relies on each table having the right
/// role: an offset table in a length slot could make it read out of bounds.
///
/// ```compile_fail,E0616
/// let mut tables = zstd_rs::decoder::sequences::DecoderFseTables::default();
/// tables.ll = None;
/// ```
#[derive(Debug, Default, Clone)]
pub struct DecoderFseTables {
    pub(crate) ll: Option<SavedFseTable>,
    pub(crate) of: Option<SavedFseTable>,
    pub(crate) ml: Option<SavedFseTable>,
}

fn predefined_ll_table() -> &'static SeqFseTable {
    static TABLE: OnceLock<SeqFseTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let raw = build_decode_table(
            &LITERALS_LENGTH_DEFAULT_NORM,
            LITERALS_LENGTH_DEFAULT_ACCURACY,
        )
        .expect("valid predefined LL decode table");
        SeqFseTable::from_fse_table(&raw, TableType::LiteralLength).expect("valid LL seq table")
    })
}

fn predefined_of_table() -> &'static SeqFseTable {
    static TABLE: OnceLock<SeqFseTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let raw = build_decode_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY)
            .expect("valid predefined OF decode table");
        SeqFseTable::from_fse_table(&raw, TableType::Offset).expect("valid OF seq table")
    })
}

fn predefined_ml_table() -> &'static SeqFseTable {
    static TABLE: OnceLock<SeqFseTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let raw = build_decode_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY)
            .expect("valid predefined ML decode table");
        SeqFseTable::from_fse_table(&raw, TableType::MatchLength).expect("valid ML seq table")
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
    if mode_byte & 0x3 != 0 {
        return Err(ZstdError::SequenceError(
            "reserved bits set in sequence compression mode",
        ));
    }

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
    decode_and_execute_sequences_with_limits(
        data,
        literals,
        repeat_offsets,
        prev_tables,
        DecodeLimits::default(),
        output,
    )
}

/// Decode and immediately execute sequences into `output`, enforcing RFC 8878 block, window,
/// and total output size limits.
pub fn decode_and_execute_sequences_with_limits(
    data: &[u8],
    literals: &[u8],
    repeat_offsets: &mut [usize; 3],
    prev_tables: &mut DecoderFseTables,
    limits: DecodeLimits,
    output: &mut Vec<u8>,
) -> Result<()> {
    decode_and_execute_sequences_with_dict(
        data,
        literals,
        repeat_offsets,
        prev_tables,
        limits,
        &[],
        0,
        false,
        output,
    )
}

/// Decode and immediately execute sequences into `output`, supporting dictionary prefix history,
/// concatenated-frame output isolation (`frame_start_out`), and RFC 8878 resource limits.
#[allow(clippy::too_many_arguments)]
pub fn decode_and_execute_sequences_with_dict(
    data: &[u8],
    literals: &[u8],
    repeat_offsets: &mut [usize; 3],
    prev_tables: &mut DecoderFseTables,
    limits: DecodeLimits,
    dict_content: &[u8],
    frame_start_out: usize,
    single_segment: bool,
    output: &mut Vec<u8>,
) -> Result<()> {
    if dict_content.is_empty() && frame_start_out == 0 {
        decode_and_execute_sequences_inner::<false>(
            data,
            literals,
            repeat_offsets,
            prev_tables,
            limits,
            dict_content,
            0,
            false,
            output,
        )
    } else {
        decode_and_execute_sequences_inner::<true>(
            data,
            literals,
            repeat_offsets,
            prev_tables,
            limits,
            dict_content,
            frame_start_out,
            single_segment,
            output,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_and_execute_sequences_inner<const HAS_DICT_OR_OFFSET: bool>(
    data: &[u8],
    literals: &[u8],
    repeat_offsets: &mut [usize; 3],
    prev_tables: &mut DecoderFseTables,
    limits: DecodeLimits,
    dict_content: &[u8],
    frame_start_out: usize,
    single_segment: bool,
    output: &mut Vec<u8>,
) -> Result<()> {
    if output.len() < frame_start_out {
        return Err(ZstdError::CorruptData(
            "frame_start_out exceeds output length",
        ));
    }
    let block_start_len = output.len();
    let block_cap_len = block_start_len.saturating_add(limits.block_max_size);
    let max_out_len = match limits.max_output_size {
        Some(max_out) => block_cap_len.min(max_out.min(usize::MAX as u64) as usize),
        None => block_cap_len,
    };

    let check_limit = |target_len: usize| -> Result<()> {
        if target_len > max_out_len {
            if let Some(max_out) = limits.max_output_size
                && (target_len as u64) > max_out
            {
                return Err(ZstdError::SizeLimit(target_len as u64));
            }
            return Err(ZstdError::CorruptData(
                "decoded block exceeds block maximum size",
            ));
        }
        Ok(())
    };

    if data.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }

    let (num_sequences, mut offset) = read_sequence_count(data)?;
    if num_sequences == 0 {
        if offset != data.len() {
            return Err(ZstdError::SequenceError(
                "trailing bytes in zero-sequence section",
            ));
        }
        let target_len = block_start_len.saturating_add(literals.len());
        check_limit(target_len)?;
        output
            .try_reserve(literals.len())
            .map_err(|_| ZstdError::SizeLimit(target_len as u64))?;
        output.extend_from_slice(literals);
        return Ok(());
    }

    if data.len() <= offset {
        return Err(ZstdError::UnexpectedEof);
    }
    let mode_byte = data[offset];
    offset += 1;
    if mode_byte & 0x3 != 0 {
        return Err(ZstdError::SequenceError(
            "reserved bits set in sequence compression mode",
        ));
    }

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

    // Reserve at least literals.len() + 32B wildcopy slop if needed. When the frame header
    // already reserved `content_size + 32`, this is a no-op even on the final block (avoiding
    // a 2x reallocation + full-frame memcpy). Streaming frames without content_size grow in
    // >= 128 KiB chunks via this check and `grow_output_cold`.
    const MAX_BLOCK_BYTES: usize = 128 * 1024;
    const WILDCOPY_SLOP: usize = 32;
    let min_reserve = literals.len().saturating_add(WILDCOPY_SLOP);
    if output.capacity() - output.len() < min_reserve {
        let grow = min_reserve.max(limits.block_max_size.min(MAX_BLOCK_BYTES) + WILDCOPY_SLOP);
        output
            .try_reserve(grow)
            .map_err(|_| ZstdError::SizeLimit(grow as u64))?;
    }

    let mut reader = BitReader::try_new(bitstream)?;
    let ll_log = ll_tbl.accuracy_log as u32;
    let of_log = of_tbl.accuracy_log as u32;
    let ml_log = ml_tbl.accuracy_log as u32;

    if reader.bits_left() < ll_log + of_log + ml_log {
        return Err(ZstdError::SequenceError("truncated sequence bitstream"));
    }

    let mut ll_state = reader.read_bits_fast(ll_log) as usize;
    let mut of_state = reader.read_bits_fast(of_log) as usize;
    let mut ml_state = reader.read_bits_fast(ml_log) as usize;
    reader.reload();

    let ll_entries = ll_tbl.table.as_slice();
    let of_entries = of_tbl.table.as_slice();
    let ml_entries = ml_tbl.table.as_slice();

    if ll_state >= ll_entries.len() || of_state >= of_entries.len() || ml_state >= ml_entries.len()
    {
        return Err(ZstdError::SequenceError("initial FSE state out of bounds"));
    }

    let mut lit_pos = 0usize;
    let lit_len_total = literals.len();
    let lit_ptr = literals.as_ptr();
    let window_size = limits.window_size;

    let mut rep0 = repeat_offsets[0];
    let mut rep1 = repeat_offsets[1];
    let mut rep2 = repeat_offsets[2];

    let mut out_len = output.len();
    let mut out_cap = output.capacity();
    let mut out_ptr = output.as_mut_ptr();
    // Fused hot-loop bound: `next_out_len <= fast_limit` simultaneously guarantees
    // `next_out_len <= max_out_len` (block & total limits) and `next_out_len + 32 <= out_cap`.
    let mut fast_limit = out_cap.saturating_sub(WILDCOPY_SLOP).min(max_out_len);

    let mut bit_buf = reader.bit_container().wrapping_shl(reader.bits_consumed());

    macro_rules! read_fast {
        ($n:expr) => {{
            let n = $n;
            let val = ((bit_buf >> 1) >> (63 - n)) as usize;
            bit_buf = bit_buf.wrapping_shl(n);
            reader.skip_bits(n);
            val
        }};
    }

    macro_rules! reload_reader {
        () => {{
            if reader.ptr() >= 8 {
                // SAFETY: `reader.ptr() >= 8`, and every call site reloads before `bits_consumed`
                // exceeds 63 (initial `<= 7`, plus at most `24 + 16 + 16 = 56`, or `<= 37 + 26 = 63`).
                unsafe { reader.reload_fast_unchecked() };
            } else {
                reader.reload();
            }
            bit_buf = reader
                .bit_container()
                .wrapping_shl(reader.bits_consumed());
        }};
    }

    for seq_idx in 0..num_sequences {
        // SAFETY: `SeqFseTable` guarantees every initial state and every `base_line + extra`
        // transition stays strictly `< entries.len()`.
        let of_entry = unsafe { *of_entries.get_unchecked(of_state) };
        let ml_entry = unsafe { *ml_entries.get_unchecked(ml_state) };
        let ll_entry = unsafe { *ll_entries.get_unchecked(ll_state) };

        let of_bits = of_entry.extra_bits as u32;
        let of_extra = read_fast!(of_bits);
        if of_bits > 24 {
            reload_reader!();
        }
        let raw_offset = of_entry.base_value as usize + of_extra;

        let ml_extra = read_fast!(ml_entry.extra_bits as u32);
        let match_length = ml_entry.base_value as usize + ml_extra;

        let ll_extra = read_fast!(ll_entry.extra_bits as u32);
        let literal_length = ll_entry.base_value as usize + ll_extra;

        if seq_idx + 1 < num_sequences {
            // Max FSE state transition is 9 + 9 + 8 = 26 bits. Reload whenever `bits_consumed >= 38`
            // so `bits_consumed + 26 <= 63 < 64` is always guaranteed before `reload_reader!()`.
            if reader.bits_consumed() >= 38 {
                reload_reader!();
            }
            let ll_extra_state = read_fast!(ll_entry.num_bits as u32);
            ll_state = ll_entry.base_line as usize + ll_extra_state;

            let ml_extra_state = read_fast!(ml_entry.num_bits as u32);
            ml_state = ml_entry.base_line as usize + ml_extra_state;

            let of_nb = of_entry.num_bits as u32;
            let of_extra_state = ((bit_buf >> 1) >> (63 - of_nb)) as usize;
            reader.skip_bits(of_nb);
            of_state = of_entry.base_line as usize + of_extra_state;

            reload_reader!();
        }

        // Resolve repeat offsets (register-only, no array indexing)
        let seq_offset = if raw_offset > 3 {
            let o = raw_offset - 3;
            rep2 = rep1;
            rep1 = rep0;
            rep0 = o;
            o
        } else if literal_length == 0 {
            match raw_offset {
                1 => {
                    core::mem::swap(&mut rep1, &mut rep0);
                    rep0
                }
                2 => {
                    let o = rep2;
                    rep2 = rep1;
                    rep1 = rep0;
                    rep0 = o;
                    o
                }
                _ => {
                    let o = rep0.wrapping_sub(1);
                    rep2 = rep1;
                    rep1 = rep0;
                    rep0 = o;
                    o
                }
            }
        } else {
            match raw_offset {
                1 => rep0,
                2 => {
                    core::mem::swap(&mut rep1, &mut rep0);
                    rep0
                }
                _ => {
                    let o = rep2;
                    rep2 = rep1;
                    rep1 = rep0;
                    rep0 = o;
                    o
                }
            }
        };

        // Single fused check enforcing block/total output limits AND 32-byte wildcopy slop.
        // RFC 8878 tables bound LL <= 131_071 and ML <= 131_074, so `out_len + seq_out` cannot overflow.
        let seq_out = literal_length + match_length;
        let next_out_len = out_len.saturating_add(seq_out);
        if next_out_len > fast_limit {
            if next_out_len > max_out_len {
                // SAFETY: Bytes `0..out_len` in `output` are all initialized.
                unsafe {
                    output.set_len(out_len);
                }
                check_limit(next_out_len)?;
            }
            (out_cap, out_ptr) = grow_output_cold(output, out_len, seq_out + WILDCOPY_SLOP)?;
            fast_limit = out_cap.saturating_sub(WILDCOPY_SLOP).min(max_out_len);
        }

        // Copy literals (unconditional 16-byte wildcopy for 0..=16 eliminates ll==0 and ll<=8 branches)
        let lit_end = lit_pos + literal_length;
        if lit_end > lit_len_total {
            // SAFETY: Bytes `0..out_len` in `output` are all initialized.
            unsafe {
                output.set_len(out_len);
            }
            return Err(ZstdError::CorruptData("literal position out of bounds"));
        }
        // SAFETY: `lit_end <= lit_len_total` and `out_len + literal_length + 32 <= out_cap`.
        // In the 16-byte fast path, `lit_pos + 16 <= lit_len_total` guarantees 16 readable source
        // bytes and `out_len + 16 <= out_cap` guarantees 16 writable destination bytes.
        unsafe {
            let dst = out_ptr.add(out_len);
            let src = lit_ptr.add(lit_pos);
            if literal_length <= 16 && lit_pos + 16 <= lit_len_total {
                dst.cast::<u128>()
                    .write_unaligned(src.cast::<u128>().read_unaligned());
            } else {
                copy_literals_slow(src, dst, literal_length);
            }
        }
        out_len += literal_length;
        lit_pos = lit_end;

        // Copy match bytes (unconditional 16-byte wildcopy for offset >= 16 eliminates ml<=8 branch)
        if HAS_DICT_OR_OFFSET {
            let frame_pos = out_len - frame_start_out;
            let max_local_offset = frame_pos.min(window_size);
            if seq_offset.wrapping_sub(1) >= max_local_offset {
                // SAFETY: `frame_start_out <= out_len`, `[out_ptr, out_ptr + out_len)` is initialized,
                // and `fast_limit` guaranteed `out_len + match_length + 32 <= out_cap`.
                if let Err(err) = unsafe {
                    copy_match_from_dict_or_err(
                        dict_content,
                        frame_start_out,
                        frame_pos,
                        window_size,
                        single_segment,
                        out_ptr,
                        out_len,
                        seq_offset,
                        match_length,
                    )
                } {
                    // SAFETY: Bytes `0..out_len` in `output` are all initialized.
                    unsafe {
                        output.set_len(out_len);
                    }
                    return Err(err);
                }
                out_len += match_length;
                continue;
            }
        } else {
            let max_valid_offset = out_len.min(window_size);
            if seq_offset.wrapping_sub(1) >= max_valid_offset {
                // SAFETY: Bytes `0..out_len` in `output` are all initialized.
                unsafe {
                    output.set_len(out_len);
                }
                return Err(if seq_offset == 0 {
                    ZstdError::CorruptData("zero offset")
                } else if seq_offset <= out_len {
                    ZstdError::CorruptData("offset exceeds window size")
                } else {
                    ZstdError::CorruptData("offset exceeds available history")
                });
            }
        }
        // SAFETY: `1 <= seq_offset <= max_local_offset <= frame_pos == out_len - frame_start_out`,
        // so `src = out_ptr.add(out_len - seq_offset)` points into initialized history
        // `[frame_start_out..out_len)`. `out_cap - out_len >= match_length + 32`, so 16-byte
        // wildcopy steps write at most `match_length + 15 < match_length + 32` bytes past `dst`.
        // When `seq_offset >= 16`, every iteration reads from `src + off <= dst + off - 16`, which
        // is strictly before the current write cursor and already initialized.
        unsafe {
            let src = out_ptr.add(out_len - seq_offset);
            let dst = out_ptr.add(out_len);
            if seq_offset >= 16 {
                dst.cast::<u128>()
                    .write_unaligned(src.cast::<u128>().read_unaligned());
                if match_length > 16 {
                    let mut off = 16usize;
                    while off < match_length {
                        dst.add(off)
                            .cast::<u128>()
                            .write_unaligned(src.add(off).cast::<u128>().read_unaligned());
                        off += 16;
                    }
                }
            } else {
                copy_match_small_offset(src, dst, seq_offset, match_length);
            }
        }
        out_len += match_length;
    }

    // Commit final length.
    // SAFETY: Bytes `0..out_len` in `output` are all initialized and `out_len <= out_cap`.
    unsafe {
        output.set_len(out_len);
    }

    // RFC 8878 §3.1.1.3.2.1: after decoding all sequences, the bitstream must be completely
    // consumed with neither overrun nor unconsumed bits.
    reader.reload();
    if reader.ptr() != 0 || reader.bits_consumed() != 64 {
        return Err(ZstdError::SequenceError(
            "sequence bitstream not cleanly exhausted",
        ));
    }

    repeat_offsets[0] = rep0;
    repeat_offsets[1] = rep1;
    repeat_offsets[2] = rep2;

    if lit_pos < lit_len_total {
        let trailing = lit_len_total - lit_pos;
        let final_len = out_len.saturating_add(trailing);
        check_limit(final_len)?;
        output
            .try_reserve(trailing)
            .map_err(|_| ZstdError::SizeLimit(final_len as u64))?;
        output.extend_from_slice(&literals[lit_pos..]);
    }

    Ok(())
}

#[cold]
#[inline(never)]
fn grow_output_cold(
    output: &mut Vec<u8>,
    out_len: usize,
    needed: usize,
) -> Result<(usize, *mut u8)> {
    // SAFETY: Bytes `0..out_len` in `output` are all initialized and `out_len <= output.capacity()`.
    unsafe {
        output.set_len(out_len);
    }
    let grow = needed.max(128 * 1024 + 32);
    output
        .try_reserve(grow)
        .map_err(|_| ZstdError::SizeLimit(out_len.saturating_add(grow) as u64))?;
    Ok((output.capacity(), output.as_mut_ptr()))
}

/// # Safety
/// `src` must be valid for reads of `len` bytes, `dst` must be valid for writes of `len` bytes,
/// and the two memory regions must not overlap.
#[cold]
#[inline(never)]
unsafe fn copy_literals_slow(src: *const u8, dst: *mut u8, len: usize) {
    if len > 0 {
        // SAFETY: Upheld by caller.
        unsafe {
            core::ptr::copy_nonoverlapping(src, dst, len);
        }
    }
}

/// Handle a match whose offset did not fall within `[1 ..= frame_pos.min(window_size)]`:
/// either resolve it against the dictionary prefix (possibly crossing into frame output),
/// or return the appropriate `ZstdError`.
///
/// # Safety
/// - `frame_start_out <= out_len`, and `frame_pos == out_len - frame_start_out`.
/// - `[out_ptr, out_ptr + out_len)` is initialized.
/// - `[out_ptr + out_len, out_ptr + out_len + match_length + 32)` is writable capacity.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn copy_match_from_dict_or_err(
    dict_content: &[u8],
    frame_start_out: usize,
    frame_pos: usize,
    window_size: usize,
    single_segment: bool,
    out_ptr: *mut u8,
    out_len: usize,
    seq_offset: usize,
    match_length: usize,
) -> Result<()> {
    if seq_offset == 0 {
        return Err(ZstdError::CorruptData("zero offset"));
    }
    if seq_offset <= frame_pos {
        return Err(ZstdError::CorruptData("offset exceeds window size"));
    }
    if dict_content.is_empty() {
        return Err(ZstdError::CorruptData("offset exceeds available history"));
    }
    // RFC 8878 §5: the dictionary stays reachable while the frame's output so far is
    // less than or equal to `Window_Size`.
    if !single_segment && frame_pos > window_size {
        return Err(ZstdError::CorruptData("offset exceeds window size"));
    }
    let dict_dist = seq_offset - frame_pos;
    if dict_dist > dict_content.len() {
        return Err(ZstdError::CorruptData("offset exceeds available history"));
    }

    let dict_start = dict_content.len() - dict_dist;
    let from_dict = match_length.min(dict_dist);

    // SAFETY: `dict_start + from_dict <= dict_content.len()`, `[out_ptr + out_len, ... + from_dict)`
    // is within writable capacity, and `dict_content` (shared slice) cannot alias `out_ptr`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            dict_content.as_ptr().add(dict_start),
            out_ptr.add(out_len),
            from_dict,
        );
    }

    let rem = match_length - from_dict;
    if rem > 0 {
        // After copying `from_dict == dict_dist == seq_offset - frame_pos` bytes from the tail
        // of `dict_content`, `(out_len + from_dict) - frame_start_out == seq_offset`.
        // SAFETY: `src = out_ptr.add(frame_start_out)` has `seq_offset >= 1` initialized bytes
        // up to `dst = out_ptr.add(out_len + from_dict) == src.add(seq_offset)`, and `dst` has
        // at least `rem + 32` writable bytes of capacity.
        unsafe {
            let src = out_ptr.add(frame_start_out);
            let dst = out_ptr.add(out_len + from_dict);
            if seq_offset >= 16 {
                let mut off = 0usize;
                while off < rem {
                    dst.add(off)
                        .cast::<u128>()
                        .write_unaligned(src.add(off).cast::<u128>().read_unaligned());
                    off += 16;
                }
            } else {
                copy_match_small_offset(src, dst, seq_offset, rem);
            }
        }
    }

    Ok(())
}

/// # Safety
/// - `1 <= seq_offset < 16` and `dst == src.add(seq_offset)`.
/// - `src` must point to at least `seq_offset` initialized bytes.
/// - `dst` must have at least `match_length + 32` bytes of writable capacity.
#[cold]
#[inline(never)]
unsafe fn copy_match_small_offset(
    src: *const u8,
    dst: *mut u8,
    seq_offset: usize,
    match_length: usize,
) {
    // SAFETY: Caller guarantees `dst == src + seq_offset`, `[src, src + seq_offset)` is initialized,
    // and `[dst, dst + match_length + 32)` is writable.
    unsafe {
        if seq_offset >= 8 {
            // `src + off + 8 <= dst + off`, so each 8-byte read reads strictly before the current
            // write cursor; total write extent is at most `match_length + 7 < match_length + 32`.
            let mut off = 0usize;
            while off < match_length {
                dst.add(off)
                    .cast::<u64>()
                    .write_unaligned(src.add(off).cast::<u64>().read_unaligned());
                off += 8;
            }
        } else if seq_offset == 1 {
            core::ptr::write_bytes(dst, *src, match_length);
        } else {
            // Small overlapping offset (2..=7): `[src, src + seq_offset)` and `[dst, dst + seq_offset)`
            // are disjoint, and `seq_offset < 8 < match_length + 32`, then double-copy disjoint chunks.
            core::ptr::copy_nonoverlapping(src, dst, seq_offset);
            let mut copied = seq_offset;
            while copied < match_length {
                let chunk = copied.min(match_length - copied);
                core::ptr::copy_nonoverlapping(dst, dst.add(copied), chunk);
                copied += chunk;
            }
        }
    }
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

    let consumed =
        resolve_mode_table(data, ll_mode, TableType::LiteralLength, &mut prev_tables.ll)?;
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
            // RLE: single symbol (reuse owned Vec capacity when possible)
            if data.is_empty() {
                return Err(ZstdError::UnexpectedEof);
            }
            let sym = data[0];
            if let Some(SavedFseTable::Owned(existing)) = slot {
                existing.rebuild_rle(sym, ty)?;
            } else {
                *slot = Some(SavedFseTable::Owned(SeqFseTable::rle(sym, ty)?));
            }
            Ok(1)
        }
        2 => {
            // FSE-compressed table: decode directly into reusable SeqFseTable with zero allocs
            let mut norm_buf = [0i16; 256];
            let (norm_len, accuracy, consumed) = read_distribution_table_into(data, &mut norm_buf)?;
            let max_log = match ty {
                TableType::LiteralLength => 9,
                TableType::Offset => 8,
                TableType::MatchLength => 9,
            };
            if accuracy > max_log {
                return Err(ZstdError::SequenceError(
                    "FSE table accuracy_log exceeds max",
                ));
            }
            if let Some(SavedFseTable::Owned(existing)) = slot {
                existing.rebuild_from_norm(&norm_buf[..norm_len], accuracy, ty)?;
            } else {
                let mut t = SeqFseTable {
                    accuracy_log: 0,
                    table: Vec::with_capacity(1usize << max_log),
                };
                t.rebuild_from_norm(&norm_buf[..norm_len], accuracy, ty)?;
                *slot = Some(SavedFseTable::Owned(t));
            }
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

fn decode_sequence_bitstream(
    data: &[u8],
    num_sequences: usize,
    ll_table: &SeqFseTable,
    of_table: &SeqFseTable,
    ml_table: &SeqFseTable,
    repeat_offsets: &mut [usize; 3],
) -> Result<Vec<Sequence>> {
    let mut reader = BitReader::try_new(data)?;
    let ll_log = ll_table.accuracy_log as u32;
    let of_log = of_table.accuracy_log as u32;
    let ml_log = ml_table.accuracy_log as u32;

    if reader.bits_left() < ll_log + of_log + ml_log {
        return Err(ZstdError::SequenceError("truncated sequence bitstream"));
    }

    let mut ll_state = reader.read_bits(ll_log) as usize;
    let mut of_state = reader.read_bits(of_log) as usize;
    let mut ml_state = reader.read_bits(ml_log) as usize;

    if ll_state >= ll_table.table.len()
        || of_state >= of_table.table.len()
        || ml_state >= ml_table.table.len()
    {
        return Err(ZstdError::SequenceError("initial FSE state out of bounds"));
    }

    let mut sequences = Vec::new();
    sequences
        .try_reserve(num_sequences)
        .map_err(|_| ZstdError::SizeLimit(num_sequences as u64))?;

    for seq_idx in 0..num_sequences {
        let of_entry = of_table.table[of_state];
        let ml_entry = ml_table.table[ml_state];
        let ll_entry = ll_table.table[ll_state];

        let of_extra = reader.read_bits(of_entry.extra_bits as u32) as usize;
        let raw_offset = of_entry.base_value as usize + of_extra;

        let ml_extra = reader.read_bits(ml_entry.extra_bits as u32) as usize;
        let match_length = ml_entry.base_value as usize + ml_extra;

        let ll_extra = reader.read_bits(ll_entry.extra_bits as u32) as usize;
        let literal_length = ll_entry.base_value as usize + ll_extra;

        let offset = if raw_offset <= 3 {
            let rep_idx = raw_offset - 1;
            if literal_length == 0 {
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

        if seq_idx + 1 < num_sequences {
            let ll_extra_state = reader.read_bits(ll_entry.num_bits as u32) as usize;
            ll_state = ll_entry.base_line as usize + ll_extra_state;

            let ml_extra_state = reader.read_bits(ml_entry.num_bits as u32) as usize;
            ml_state = ml_entry.base_line as usize + ml_extra_state;

            let of_extra_state = reader.read_bits(of_entry.num_bits as u32) as usize;
            of_state = of_entry.base_line as usize + of_extra_state;
        }

        sequences.push(Sequence {
            literal_length,
            match_length,
            offset,
        });
    }

    reader.reload();
    if reader.ptr() != 0 || reader.bits_consumed() != 64 {
        return Err(ZstdError::SequenceError(
            "sequence bitstream not cleanly exhausted",
        ));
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
    let total_match = sequences
        .iter()
        .try_fold(0usize, |acc, seq| acc.checked_add(seq.match_length))
        .ok_or(ZstdError::CorruptData("decoded block size overflow"))?;
    let additional_output = literals
        .len()
        .checked_add(total_match)
        .ok_or(ZstdError::CorruptData("decoded block size overflow"))?;
    output
        .try_reserve(additional_output)
        .map_err(|_| ZstdError::SizeLimit(additional_output as u64))?;

    let mut lit_pos = 0usize;

    for seq in sequences {
        // Copy literal bytes
        let lit_end = lit_pos
            .checked_add(seq.literal_length)
            .ok_or(ZstdError::CorruptData("literal position overflow"))?;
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
fn copy_match_unchecked(output: &mut Vec<u8>, cur_len: usize, offset: usize, match_length: usize) {
    debug_assert!(offset > 0 && offset <= cur_len);
    debug_assert!(cur_len + match_length <= output.capacity());
    // SAFETY: Caller verified `1 <= offset <= cur_len == output.len()` and `execute_sequences`
    // reserved at least `cur_len + match_length` total capacity. All copy_nonoverlapping slices
    // are disjoint (`src_start + match_length <= cur_len` or `src_start + offset == cur_len`,
    // and in the doubling loop `chunk <= copied`).
    unsafe {
        let base = output.as_mut_ptr();
        let src_start = cur_len - offset;
        let dst = base.add(cur_len);
        if offset >= match_length {
            // Non-overlapping copy (vast majority of matches)
            core::ptr::copy_nonoverlapping(base.add(src_start), dst, match_length);
        } else if offset == 1 {
            // Single-byte RLE match
            let byte = *base.add(src_start);
            core::ptr::write_bytes(dst, byte, match_length);
        } else {
            // Overlapping match: copy initial `offset` bytes, then double-copy
            core::ptr::copy_nonoverlapping(base.add(src_start), dst, offset);
            let mut copied = offset;
            while copied < match_length {
                let chunk = copied.min(match_length - copied);
                core::ptr::copy_nonoverlapping(dst, dst.add(copied), chunk);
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
