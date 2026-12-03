//! Compressed block encoder.
//!
//! Encodes a block of input data into the zstd compressed block format:
//! 1. Literals section (Huffman-coded literal bytes)
//! 2. Sequences section (FSE-coded sequence commands)
//!
//! # Note on design
//!
//! The block encoder parses LZ77 events and emits sequence commands using the
//! predefined FSE tables for literal-length, match-length, and offset codes.

use super::lz77::{MatchFinder, ParseSink, parse_ranges_with_rep};
use crate::decoder::sequences::{
    DecoderFseTables, SavedFseTable, decode_sequences_with_state, execute_sequences,
};
use crate::error::Result;
use crate::fse::{
    FseCTable, build_decode_table, normalize_counts, optimal_table_log, write_distribution_table,
};
use crate::huffman::{HuffmanTable, MAX_SYMBOLS, write_huffman_header};
use crate::once::OnceLock;
use crate::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, LITERALS_LENGTH_EXTRA,
    MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_EXTRA,
    OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

/// Reusable scratch buffers for zero-allocation-per-block compressed block encoding.
#[derive(Default)]
pub struct BlockScratch {
    literals: Vec<u8>,
    sequences: Vec<EncodedSequence>,
    huff_streams: Vec<u8>,
    seq_section: Vec<u8>,
    payload: Vec<u8>,
}

impl BlockScratch {
    pub fn new() -> Self {
        Self::default()
    }
}

/// Saved encoder FSE table for cross-block Repeat mode (mode 3) and formatted dictionaries.
#[derive(Debug, Clone)]
pub enum SavedEncoderFseTable {
    Static(&'static FseCTable),
    Shared(Arc<FseCTable>),
    Owned(FseCTable),
}

impl SavedEncoderFseTable {
    #[inline(always)]
    fn as_ref(&self) -> &FseCTable {
        match self {
            SavedEncoderFseTable::Static(t) => t,
            SavedEncoderFseTable::Shared(t) => t,
            SavedEncoderFseTable::Owned(t) => t,
        }
    }
}

/// Frame-scoped previous sequence FSE tables for Repeat mode (mode 3).
#[derive(Debug, Default, Clone)]
pub struct EncoderFseTables {
    pub ll: Option<SavedEncoderFseTable>,
    pub of: Option<SavedEncoderFseTable>,
    pub ml: Option<SavedEncoderFseTable>,
}

/// Output of encoding a single compressed block.
pub struct EncodedBlock {
    pub payload: Vec<u8>,
    pub repeat_offsets: [usize; 3],
    /// Updated FSE tables if this block emitted >0 sequences (None if 0 sequences).
    pub fse_tables: Option<EncoderFseTables>,
    /// New Huffman table if this block emitted a type-2 Compressed literals section.
    pub huff_table: Option<HuffmanTable>,
}

#[derive(Debug, Clone, Copy)]
struct EncodedSequence {
    of_extra: u32,
    ll_extra: u16,
    ml_extra: u16,
    ll_code: u8,
    ml_code: u8,
    of_code: u8,
}

/// Fused sequence-code frequency histograms collected during LZ77 parsing.
struct SequenceCounts {
    ll: [u32; LITERALS_LENGTH_EXTRA.len()],
    of: [u32; 32],
    ml: [u32; MATCH_LENGTH_EXTRA.len()],
}

impl SequenceCounts {
    #[inline]
    fn new() -> Self {
        Self {
            ll: [0u32; LITERALS_LENGTH_EXTRA.len()],
            of: [0u32; 32],
            ml: [0u32; MATCH_LENGTH_EXTRA.len()],
        }
    }
}

/// Metadata returned by `encode_block_with_scratch` (compressed bytes live in `scratch.payload`).
pub struct EncodedBlockMeta {
    pub repeat_offsets: [usize; 3],
    pub fse_tables: Option<EncoderFseTables>,
    pub huff_table: Option<HuffmanTable>,
}

impl BlockScratch {
    #[inline]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }
}

struct SequenceCollector<'a> {
    data: &'a [u8],
    literals: &'a mut Vec<u8>,
    sequences: &'a mut Vec<EncodedSequence>,
    counts: SequenceCounts,
    pending_lit_len: usize,
    repeat_offsets: [usize; 3],
    use_repeat_offsets: bool,
    invalid: bool,
}

impl ParseSink for SequenceCollector<'_> {
    #[inline(always)]
    fn literals(&mut self, start: usize, end: usize) {
        if self.invalid {
            return;
        }
        debug_assert!(start <= end && end <= self.data.len());
        let len = end - start;
        let dst_len = self.literals.len();
        if dst_len + len + 16 <= self.literals.capacity() {
            // SAFETY: `start + len == end <= self.data.len()` and `dst_len + len + 16 <= capacity`.
            // The 8B/16B fast paths additionally check `start + 8 <= data.len()` / `start + 16 <= data.len()`,
            // and `self.data` (borrowed) cannot alias `self.literals` (mutably owned).
            unsafe {
                let src = self.data.as_ptr().add(start);
                let dst = self.literals.as_mut_ptr().add(dst_len);
                if len <= 8 && start + 8 <= self.data.len() {
                    dst.cast::<u64>()
                        .write_unaligned(src.cast::<u64>().read_unaligned());
                } else if len <= 16 && start + 16 <= self.data.len() {
                    dst.cast::<u64>()
                        .write_unaligned(src.cast::<u64>().read_unaligned());
                    dst.add(8)
                        .cast::<u64>()
                        .write_unaligned(src.add(8).cast::<u64>().read_unaligned());
                } else {
                    core::ptr::copy_nonoverlapping(src, dst, len);
                }
                self.literals.set_len(dst_len + len);
            }
        } else {
            self.literals.extend_from_slice(&self.data[start..end]);
        }
        self.pending_lit_len += len;
    }

    #[inline(always)]
    fn matched(&mut self, _pos: usize, offset: usize, length: usize) {
        if self.invalid {
            return;
        }
        let lit_len = self.pending_lit_len;
        let Some((ll_code, ll_extra)) = literal_length_code(lit_len) else {
            self.invalid = true;
            return;
        };
        let Some((ml_code, ml_extra)) = match_length_code(length) else {
            self.invalid = true;
            return;
        };
        let Some((of_code, of_extra)) = offset_code(
            offset,
            lit_len,
            &mut self.repeat_offsets,
            self.use_repeat_offsets,
        ) else {
            self.invalid = true;
            return;
        };

        // SAFETY: `literal_length_code` returns `< 36`, `match_length_code` returns `< 53`,
        // and `offset_code` returns `< OFFSET_DEFAULT_NORM.len() == 29 < 32`.
        unsafe {
            *self.counts.ll.get_unchecked_mut(ll_code) += 1;
            *self.counts.ml.get_unchecked_mut(ml_code) += 1;
            *self.counts.of.get_unchecked_mut(of_code) += 1;
        }

        let seq = EncodedSequence {
            of_extra,
            ll_extra: ll_extra as u16,
            ml_extra: ml_extra as u16,
            ll_code: ll_code as u8,
            ml_code: ml_code as u8,
            of_code: of_code as u8,
        };
        let seq_len = self.sequences.len();
        if seq_len < self.sequences.capacity() {
            // SAFETY: `seq_len < self.sequences.capacity()`, so slot `seq_len` is writable.
            unsafe {
                self.sequences.as_mut_ptr().add(seq_len).write(seq);
                self.sequences.set_len(seq_len + 1);
            }
        } else {
            self.sequences.push(seq);
        }
        self.pending_lit_len = 0;
    }

    #[inline(always)]
    fn sequence(&mut self, lit_start: usize, lit_end: usize, offset: usize, length: usize) {
        debug_assert!(lit_start <= lit_end && lit_end <= self.data.len());
        let lit_len = lit_end - lit_start;
        // Fast path for the 99.999% common case: valid block-bounded lengths & pre-reserved buffers.
        if !self.invalid
            && self.pending_lit_len == 0
            && lit_len <= 131_071
            && (3..=131_074).contains(&length)
            && offset > 0
            && offset < (1usize << 31)
        {
            if lit_len > 0 {
                let dst_len = self.literals.len();
                let cap = self.literals.capacity();
                if dst_len + lit_len + 16 <= cap && lit_end + 16 <= self.data.len() {
                    // SAFETY: `dst_len + lit_len + 16 <= cap` and `lit_end + 16 <= data.len()`.
                    // Each loop iteration runs with `dst < end_dst == dst_start + lit_len`, so
                    // the 16B read/write touches at most `lit_end + 15` and `dst_len + lit_len + 15`.
                    unsafe {
                        let mut src = self.data.as_ptr().add(lit_start);
                        let mut dst = self.literals.as_mut_ptr().add(dst_len);
                        let end_dst = dst.add(lit_len);
                        // 16-byte wildcopy loop (1 iteration for ~85% of LZ77 literal runs).
                        loop {
                            dst.cast::<u128>()
                                .write_unaligned(src.cast::<u128>().read_unaligned());
                            dst = dst.add(16);
                            if dst >= end_dst {
                                break;
                            }
                            src = src.add(16);
                        }
                        self.literals.set_len(dst_len + lit_len);
                    }
                } else if dst_len + lit_len <= cap {
                    // SAFETY: `lit_start + lit_len == lit_end <= data.len()` and `dst_len + lit_len <= cap`.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            self.data.as_ptr().add(lit_start),
                            self.literals.as_mut_ptr().add(dst_len),
                            lit_len,
                        );
                        self.literals.set_len(dst_len + lit_len);
                    }
                } else {
                    self.literals
                        .extend_from_slice(&self.data[lit_start..lit_end]);
                }
            }

            let (ll_code, ll_extra) = if lit_len < 16 {
                (lit_len, 0u16)
            } else if lit_len < 128 {
                // SAFETY: `lit_len < 128 == LL_SMALL_CODE.len()`, and `LL_SMALL_CODE` entries are `<= 25 < 36`.
                let c = unsafe { *LL_SMALL_CODE.get_unchecked(lit_len) } as usize;
                let base = unsafe { LITERALS_LENGTH_EXTRA.get_unchecked(c).0 };
                (c, (lit_len as u32 - base) as u16)
            } else {
                let log2 = lit_len.ilog2() as usize;
                (25 + (log2 - 6), (lit_len - (1usize << log2)) as u16)
            };

            let adj = length - 3;
            let (ml_code, ml_extra) = if adj < 32 {
                (adj, 0u16)
            } else if adj < 128 {
                // SAFETY: `adj < 128 == ML_SMALL_CODE.len()`, and `ML_SMALL_CODE` entries are `<= 42 < 53`.
                let c = unsafe { *ML_SMALL_CODE.get_unchecked(adj) } as usize;
                let base = unsafe { MATCH_LENGTH_EXTRA.get_unchecked(c).0 };
                (c, (length as u32 - base) as u16)
            } else {
                let log2 = adj.ilog2() as usize;
                (43 + (log2 - 7), (adj - (1usize << log2)) as u16)
            };

            let raw = if self.use_repeat_offsets {
                repeat_offset_raw_value(offset, lit_len, &mut self.repeat_offsets)
                    .unwrap_or(offset + 3)
            } else {
                offset + 3
            };
            let of_code = usize::BITS as usize - 1 - raw.leading_zeros() as usize;
            let of_extra = (raw - (1usize << of_code)) as u32;

            // SAFETY: Bounds above enforce `ll_code <= 35 < 36`, `ml_code <= 52 < 53`,
            // and `raw <= (1 << 28) + 2` => `of_code <= 28 < 32`.
            unsafe {
                *self.counts.ll.get_unchecked_mut(ll_code) += 1;
                *self.counts.ml.get_unchecked_mut(ml_code) += 1;
                *self.counts.of.get_unchecked_mut(of_code) += 1;
            }

            let seq = EncodedSequence {
                of_extra,
                ll_extra,
                ml_extra,
                ll_code: ll_code as u8,
                ml_code: ml_code as u8,
                of_code: of_code as u8,
            };
            let seq_len = self.sequences.len();
            if seq_len < self.sequences.capacity() {
                // SAFETY: `seq_len < self.sequences.capacity()`, so slot `seq_len` is writable.
                unsafe {
                    self.sequences.as_mut_ptr().add(seq_len).write(seq);
                    self.sequences.set_len(seq_len + 1);
                }
            } else {
                self.sequences.push(seq);
            }
            return;
        }

        if lit_len > 0 {
            self.literals(lit_start, lit_end);
        }
        self.matched(lit_end, offset, length);
    }
}

/// Encode a block of data into compressed form (allocating temporary buffers).
#[allow(clippy::too_many_arguments)]
pub fn encode_block(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    repeat_offsets: [usize; 3],
    use_repeat_offsets: bool,
    prev_fse: &EncoderFseTables,
    prev_huff: Option<&HuffmanTable>,
) -> Result<EncodedBlock> {
    let mut scratch = BlockScratch::new();
    let meta = encode_block_with_scratch(
        full_data,
        start,
        end,
        finder,
        repeat_offsets,
        use_repeat_offsets,
        prev_fse,
        prev_huff,
        &mut scratch,
    )?;
    Ok(EncodedBlock {
        payload: scratch.payload,
        repeat_offsets: meta.repeat_offsets,
        fse_tables: meta.fse_tables,
        huff_table: meta.huff_table,
    })
}

/// Encode a block of data into `scratch.payload`, reusing all internal scratch buffers.
#[allow(clippy::too_many_arguments)]
pub fn encode_block_with_scratch(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    repeat_offsets: [usize; 3],
    use_repeat_offsets: bool,
    prev_fse: &EncoderFseTables,
    prev_huff: Option<&HuffmanTable>,
    scratch: &mut BlockScratch,
) -> Result<EncodedBlockMeta> {
    scratch.payload.clear();
    if start == end {
        scratch.payload.extend_from_slice(&[0x00, 0x00]);
        return Ok(EncodedBlockMeta {
            repeat_offsets,
            fse_tables: None,
            huff_table: None,
        });
    }

    let block_data = &full_data[start..end];
    let (mut next_repeat_offsets, seq_counts) = collect_sequences_into(
        full_data,
        start,
        end,
        finder,
        repeat_offsets,
        use_repeat_offsets,
        &mut scratch.literals,
        &mut scratch.sequences,
    );
    if finder.uses_optimal_prices() && !scratch.sequences.is_empty() {
        finder.update_opt_prices(
            &scratch.literals,
            &seq_counts.ll,
            &seq_counts.ml,
            &seq_counts.of,
            scratch.sequences.len(),
        );
    }
    let mut next_fse = encode_sequences_into(
        &scratch.sequences,
        &seq_counts,
        prev_fse,
        &mut scratch.seq_section,
    );
    if should_validate_sequences() && !scratch.sequences.is_empty() {
        let prior_start = start.saturating_sub(finder.window_size());
        let prior = &full_data[prior_start..start];
        if !validate_sequences(
            block_data,
            prior,
            &scratch.literals,
            &scratch.seq_section,
            repeat_offsets,
            prev_fse,
        ) {
            scratch.literals.clear();
            scratch.literals.extend_from_slice(block_data);
            scratch.sequences.clear();
            let empty_counts = SequenceCounts::new();
            encode_sequences_into(
                &scratch.sequences,
                &empty_counts,
                prev_fse,
                &mut scratch.seq_section,
            );
            next_repeat_offsets = repeat_offsets;
            next_fse = None;
        }
    }

    let new_huff = encode_literals_into(
        &scratch.literals,
        prev_huff,
        &mut scratch.huff_streams,
        &mut scratch.payload,
    )?;
    scratch.payload.extend_from_slice(&scratch.seq_section);
    Ok(EncodedBlockMeta {
        repeat_offsets: next_repeat_offsets,
        fse_tables: next_fse,
        huff_table: new_huff,
    })
}

#[inline]
fn should_validate_sequences() -> bool {
    cfg!(debug_assertions)
}

fn saved_encoder_to_decoder(t: &SavedEncoderFseTable, kind: u8) -> Option<SavedFseTable> {
    let ct = t.as_ref();
    let raw = if let Some(sym) = ct.rle_symbol {
        crate::fse::FseDecodeTable {
            accuracy_log: 0,
            table: vec![crate::fse::FseDecodeEntry {
                symbol: sym,
                num_bits: 0,
                base_line: 0,
                next_state: 0,
            }],
        }
    } else {
        build_decode_table(&ct.norm, ct.accuracy_log).ok()?
    };
    match kind {
        0 => SavedFseTable::from_ll_decode(&raw).ok(),
        1 => SavedFseTable::from_of_decode(&raw).ok(),
        _ => SavedFseTable::from_ml_decode(&raw).ok(),
    }
}

/// Validate that `seq_section` + `literals` reconstructs `original` when applied
/// against `prior` history (the preceding window bytes from earlier blocks).
fn validate_sequences(
    original: &[u8],
    prior: &[u8],
    literals: &[u8],
    seq_section: &[u8],
    initial_repeat_offsets: [usize; 3],
    prev_fse: &EncoderFseTables,
) -> bool {
    let check = || {
        let mut rep = initial_repeat_offsets;
        let mut dec_fse = DecoderFseTables {
            ll: prev_fse
                .ll
                .as_ref()
                .and_then(|t| saved_encoder_to_decoder(t, 0)),
            of: prev_fse
                .of
                .as_ref()
                .and_then(|t| saved_encoder_to_decoder(t, 1)),
            ml: prev_fse
                .ml
                .as_ref()
                .and_then(|t| saved_encoder_to_decoder(t, 2)),
        };
        let Ok((decoded, _)) = decode_sequences_with_state(seq_section, &mut rep, &mut dec_fse)
        else {
            return false;
        };
        // Seed the output buffer with prior history so cross-block offsets resolve.
        let mut reconstructed = prior.to_vec();
        let prior_len = reconstructed.len();
        if execute_sequences(&decoded, literals, &mut reconstructed).is_err() {
            return false;
        }
        reconstructed[prior_len..] == *original
    };
    #[cfg(feature = "std")]
    {
        std::panic::catch_unwind(check).unwrap_or(false)
    }
    #[cfg(not(feature = "std"))]
    {
        check()
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_sequences_into(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    repeat_offsets: [usize; 3],
    use_repeat_offsets: bool,
    literals: &mut Vec<u8>,
    sequences: &mut Vec<EncodedSequence>,
) -> ([usize; 3], SequenceCounts) {
    let block_len = end - start;
    literals.clear();
    let lit_need = block_len + 16;
    if literals.capacity() < lit_need {
        literals.reserve(lit_need - literals.len());
    }
    sequences.clear();
    let seq_need = block_len / 3 + 1;
    if sequences.capacity() < seq_need {
        sequences.reserve(seq_need - sequences.len());
    }
    let mut collector = SequenceCollector {
        data: full_data,
        literals,
        sequences,
        counts: SequenceCounts::new(),
        pending_lit_len: 0,
        repeat_offsets,
        use_repeat_offsets,
        invalid: false,
    };
    parse_ranges_with_rep(
        full_data,
        start,
        end,
        finder,
        repeat_offsets,
        &mut collector,
    );

    if collector.invalid {
        collector.literals.clear();
        collector.literals.extend_from_slice(&full_data[start..end]);
        collector.sequences.clear();
        (repeat_offsets, SequenceCounts::new())
    } else {
        (collector.repeat_offsets, collector.counts)
    }
}

/// Compact 128-byte LUT mapping literal lengths `0..128` -> code `0..=25` (fits in 2 L1 cache lines).
const LL_SMALL_CODE: [u8; 128] = {
    let mut tbl = [0u8; 128];
    let mut i = 0usize;
    while i < 16 {
        tbl[i] = i as u8;
        i += 1;
    }
    tbl[16] = 16;
    tbl[17] = 16;
    tbl[18] = 17;
    tbl[19] = 17;
    tbl[20] = 18;
    tbl[21] = 18;
    tbl[22] = 19;
    tbl[23] = 19;
    i = 24;
    while i < 28 {
        tbl[i] = 20;
        i += 1;
    }
    i = 28;
    while i < 32 {
        tbl[i] = 21;
        i += 1;
    }
    i = 32;
    while i < 40 {
        tbl[i] = 22;
        i += 1;
    }
    i = 40;
    while i < 48 {
        tbl[i] = 23;
        i += 1;
    }
    i = 48;
    while i < 64 {
        tbl[i] = 24;
        i += 1;
    }
    i = 64;
    while i < 128 {
        tbl[i] = 25;
        i += 1;
    }
    tbl
};

/// Compact 128-byte LUT mapping `(match_length - 3)` in `0..128` -> code `0..=42`.
const ML_SMALL_CODE: [u8; 128] = {
    let mut tbl = [0u8; 128];
    let mut i = 0usize;
    while i < 32 {
        tbl[i] = i as u8;
        i += 1;
    }
    tbl[32] = 32;
    tbl[33] = 32;
    tbl[34] = 33;
    tbl[35] = 33;
    tbl[36] = 34;
    tbl[37] = 34;
    tbl[38] = 35;
    tbl[39] = 35;
    i = 40;
    while i < 44 {
        tbl[i] = 36;
        i += 1;
    }
    i = 44;
    while i < 48 {
        tbl[i] = 37;
        i += 1;
    }
    i = 48;
    while i < 56 {
        tbl[i] = 38;
        i += 1;
    }
    i = 56;
    while i < 64 {
        tbl[i] = 39;
        i += 1;
    }
    i = 64;
    while i < 80 {
        tbl[i] = 40;
        i += 1;
    }
    i = 80;
    while i < 96 {
        tbl[i] = 41;
        i += 1;
    }
    i = 96;
    while i < 128 {
        tbl[i] = 42;
        i += 1;
    }
    tbl
};

#[inline(always)]
pub(crate) fn literal_length_code(value: usize) -> Option<(usize, u32)> {
    if value < 16 {
        return Some((value, 0));
    }
    if value < 128 {
        let code = LL_SMALL_CODE[value] as usize;
        return Some((code, (value as u32) - LITERALS_LENGTH_EXTRA[code].0));
    }
    if value <= 131_071 {
        let log2 = value.ilog2() as usize;
        let code = 25 + (log2 - 6);
        let base = 1usize << log2;
        return Some((code, (value - base) as u32));
    }
    None
}

#[inline(always)]
pub(crate) fn match_length_code(value: usize) -> Option<(usize, u32)> {
    if value < 3 {
        return None;
    }
    let adj = value - 3;
    if adj < 32 {
        return Some((adj, 0));
    }
    if adj < 128 {
        let code = ML_SMALL_CODE[adj] as usize;
        return Some((code, (value as u32) - MATCH_LENGTH_EXTRA[code].0));
    }
    if adj <= 131_071 {
        let log2 = adj.ilog2() as usize;
        let code = 43 + (log2 - 7);
        let base = 1usize << log2;
        return Some((code, (adj - base) as u32));
    }
    None
}

#[inline(always)]
fn offset_code(
    offset: usize,
    lit_len: usize,
    repeat_offsets: &mut [usize; 3],
    use_repeat_offsets: bool,
) -> Option<(usize, u32)> {
    if offset == 0 {
        return None;
    }
    let raw = if use_repeat_offsets {
        match repeat_offset_raw_value(offset, lit_len, repeat_offsets) {
            Some(v) => v,
            None => offset.checked_add(3)?,
        }
    } else {
        offset.checked_add(3)?
    };
    let code = usize::BITS as usize - 1 - raw.leading_zeros() as usize;
    if code >= 32 {
        return None; // RFC 8878 offset codes are 0..=31
    }
    Some((code, (raw - (1 << code)) as u32))
}

#[inline(always)]
fn repeat_offset_raw_value(
    offset: usize,
    lit_len: usize,
    repeat_offsets: &mut [usize; 3],
) -> Option<usize> {
    if lit_len != 0 {
        if offset == repeat_offsets[0] {
            return Some(1);
        }
        if offset == repeat_offsets[1] {
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return Some(2);
        }
        if offset == repeat_offsets[2] {
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return Some(3);
        }
    } else {
        if offset + 1 == repeat_offsets[0] {
            let repeated = repeat_offsets[0];
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = repeated - 1;
            return Some(3);
        }
        if offset == repeat_offsets[1] {
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return Some(1);
        }
        if offset == repeat_offsets[2] {
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return Some(2);
        }
    }

    repeat_offsets[2] = repeat_offsets[1];
    repeat_offsets[1] = repeat_offsets[0];
    repeat_offsets[0] = offset;
    None
}

struct ChosenFseMode {
    mode: u8,
    header: Vec<u8>,
    table: SavedEncoderFseTable,
}

fn select_fse_mode(
    counts: &[u32],
    total: usize,
    max_log: u8,
    predefined: &'static FseCTable,
    prev: Option<&SavedEncoderFseTable>,
) -> ChosenFseMode {
    let mut distinct = 0usize;
    let mut single_sym = 0u8;
    let mut max_sym = 0usize;
    for (s, &c) in counts.iter().enumerate() {
        if c > 0 {
            distinct += 1;
            single_sym = s as u8;
            max_sym = s;
        }
    }

    // Mode 1: RLE (single symbol — 1 byte header, 0 bits per sequence)
    if distinct == 1 {
        return ChosenFseMode {
            mode: 1,
            header: vec![single_sym],
            table: SavedEncoderFseTable::Owned(FseCTable::rle(single_sym)),
        };
    }

    // Candidate A: Predefined (mode 0) if it covers all present symbols
    let mut best_bits = u64::MAX;
    let mut best_mode: Option<ChosenFseMode> = None;

    if predefined.covers(counts) {
        best_bits = predefined.estimate_bits(counts);
        best_mode = Some(ChosenFseMode {
            mode: 0,
            header: Vec::new(),
            table: SavedEncoderFseTable::Static(predefined),
        });
    }

    // Candidate B: Repeat previous block's table (mode 3) — 0 header bytes
    if let Some(prev_tbl) = prev
        && prev_tbl.as_ref().covers(counts)
    {
        let repeat_bits = prev_tbl.as_ref().estimate_bits(counts);
        if repeat_bits < best_bits {
            best_bits = repeat_bits;
            best_mode = Some(ChosenFseMode {
                mode: 3,
                header: Vec::new(),
                table: prev_tbl.clone(),
            });
        }
    }

    // Candidate C: Custom FSE table (mode 2) when enough sequences to amortize header
    if total >= 16 || best_mode.is_none() {
        let table_log = optimal_table_log(max_log, total, max_sym);
        if let Ok(norm) = normalize_counts(&counts[..=max_sym], total as u32, table_log)
            && let (Ok(ctable), Ok(header)) = (
                FseCTable::from_norm(&norm, table_log),
                write_distribution_table(&norm, table_log),
            )
        {
            let custom_bits = ctable.estimate_bits(counts) + (header.len() as u64) * 8;
            if custom_bits + 16 < best_bits || best_mode.is_none() {
                best_mode = Some(ChosenFseMode {
                    mode: 2,
                    header,
                    table: SavedEncoderFseTable::Owned(ctable),
                });
            }
        }
    }

    best_mode.unwrap_or_else(|| ChosenFseMode {
        mode: 0,
        header: Vec::new(),
        table: SavedEncoderFseTable::Static(predefined),
    })
}

fn encode_sequences_into(
    sequences: &[EncodedSequence],
    counts: &SequenceCounts,
    prev_fse: &EncoderFseTables,
    out: &mut Vec<u8>,
) -> Option<EncoderFseTables> {
    out.clear();
    if sequences.is_empty() {
        out.push(0x00);
        return None;
    }

    let ll_choice = select_fse_mode(
        &counts.ll,
        sequences.len(),
        9,
        predefined_ll_ctable(),
        prev_fse.ll.as_ref(),
    );
    let of_choice = select_fse_mode(
        &counts.of,
        sequences.len(),
        8,
        predefined_of_ctable(),
        prev_fse.of.as_ref(),
    );
    let ml_choice = select_fse_mode(
        &counts.ml,
        sequences.len(),
        9,
        predefined_ml_ctable(),
        prev_fse.ml.as_ref(),
    );

    let ll_table = ll_choice.table.as_ref();
    let of_table = of_choice.table.as_ref();
    let ml_table = ml_choice.table.as_ref();

    // Worst-case per sequence: 31 + 16 + 16 + 9 + 9 + 8 = 89 bits (< 12 bytes) + 64 bytes slop.
    let reserve_len = 8
        + ll_choice.header.len()
        + of_choice.header.len()
        + ml_choice.header.len()
        + sequences.len() * 12
        + 64;
    if out.capacity() < reserve_len {
        out.reserve(reserve_len);
    }

    write_sequence_count(out, sequences.len());
    let mode_byte = (ll_choice.mode << 6) | (of_choice.mode << 4) | (ml_choice.mode << 2);
    out.push(mode_byte);
    out.extend_from_slice(&ll_choice.header);
    out.extend_from_slice(&of_choice.header);
    out.extend_from_slice(&ml_choice.header);

    let last = sequences[sequences.len() - 1];
    let mut ll_state = ll_table.init_state(last.ll_code as usize);
    let mut of_state = of_table.init_state(last.of_code as usize);
    let mut ml_state = ml_table.init_state(last.ml_code as usize);

    // Direct branchless u64 bitstream writer into `out`'s spare capacity.
    let bit_start = out.len();
    debug_assert!(bit_start + sequences.len() * 12 + 64 <= out.capacity());
    // SAFETY: `bit_start == out.len() <= out.capacity()`, so `dst` points to the spare region.
    let dst = unsafe { out.as_mut_ptr().add(bit_start) };
    let mut pending: u64 = 0;
    let mut pending_bits: u32 = 0;
    let mut written = 0usize;

    macro_rules! flush_u64 {
        () => {{
            let n_bytes = (pending_bits >> 3) as usize;
            // SAFETY: Each sequence emits at most 89 bits (< 12 bytes), and `out` reserved
            // `bit_start + sequences.len() * 12 + 64` bytes, so `written + 8` stays in capacity.
            unsafe {
                dst.add(written)
                    .cast::<u64>()
                    .write_unaligned(pending.to_le());
            }
            written += n_bytes;
            pending >>= (n_bytes << 3) as u32;
            pending_bits &= 7;
        }};
    }

    macro_rules! encode_fse_sym {
        ($tbl:expr, $state:expr, $sym:expr) => {{
            if $tbl.accuracy_log > 0 {
                debug_assert!($sym < $tbl.symbol_tt.len());
                // SAFETY: `select_fse_mode` only selects tables covering every active symbol in `counts`,
                // and `state_table` invariants guarantee `next_idx < state_table.len()` for valid states.
                let tt = unsafe { *$tbl.symbol_tt.get_unchecked($sym) };
                let s = $state as u32;
                let nb_bits = s.wrapping_add(tt.delta_nb_bits) >> 16;
                pending |= ((s & ((1u32 << nb_bits) - 1)) as u64) << pending_bits;
                pending_bits += nb_bits;
                let next_idx = (tt.delta_find_state + (s >> nb_bits) as i32) as usize;
                debug_assert!(next_idx < $tbl.state_table.len());
                // SAFETY: Valid FSE transitions guarantee `next_idx < state_table.len()`.
                $state = unsafe { *$tbl.state_table.get_unchecked(next_idx) };
            }
        }};
    }

    for i in (0..sequences.len()).rev() {
        // SAFETY: `i` iterates over `0..sequences.len()`.
        let seq = unsafe { *sequences.get_unchecked(i) };
        let ll_c = seq.ll_code as usize;
        let ml_c = seq.ml_code as usize;
        let of_c = seq.of_code as usize;
        if i + 1 < sequences.len() {
            // Total transition bits <= 8 + 9 + 9 = 26 (+ <=7 leftover = <=33 <= 64).
            encode_fse_sym!(of_table, of_state, of_c);
            encode_fse_sym!(ml_table, ml_state, ml_c);
            encode_fse_sym!(ll_table, ll_state, ll_c);
            flush_u64!();
        }
        // LL extra (<=16) + ML extra (<=16) + <=7 leftover = <=39 <= 64.
        // SAFETY: `SequenceCollector` bounds `ll_c < LITERALS_LENGTH_EXTRA.len()` and `ml_c < MATCH_LENGTH_EXTRA.len()`.
        let ll_nb = unsafe { LITERALS_LENGTH_EXTRA.get_unchecked(ll_c).1 } as u32;
        pending |= (seq.ll_extra as u64) << pending_bits;
        pending_bits += ll_nb;
        let ml_nb = unsafe { MATCH_LENGTH_EXTRA.get_unchecked(ml_c).1 } as u32;
        pending |= (seq.ml_extra as u64) << pending_bits;
        pending_bits += ml_nb;
        flush_u64!();

        // OF extra (<=31) + <=7 leftover = <=38 <= 64.
        pending |= (seq.of_extra as u64) << pending_bits;
        pending_bits += of_c as u32;
        flush_u64!();
    }

    // Initial states: ML (lowest), OF, LL (highest) + sentinel '1' bit (<= 26 + 7 + 1 = 34 <= 64).
    if ml_table.accuracy_log > 0 {
        let ts = 1u16 << ml_table.accuracy_log;
        pending |= ((ml_state - ts) as u64) << pending_bits;
        pending_bits += ml_table.accuracy_log as u32;
    }
    if of_table.accuracy_log > 0 {
        let ts = 1u16 << of_table.accuracy_log;
        pending |= ((of_state - ts) as u64) << pending_bits;
        pending_bits += of_table.accuracy_log as u32;
    }
    if ll_table.accuracy_log > 0 {
        let ts = 1u16 << ll_table.accuracy_log;
        pending |= ((ll_state - ts) as u64) << pending_bits;
        pending_bits += ll_table.accuracy_log as u32;
    }
    pending |= 1u64 << pending_bits;
    pending_bits += 1;
    let rem_bytes = pending_bits.div_ceil(8) as usize;
    // SAFETY: `bit_start + written + 8 <= out.capacity()`, `rem_bytes <= 5 <= 8`, and every byte
    // in `bit_start..bit_start + written + rem_bytes` has been written.
    unsafe {
        dst.add(written)
            .cast::<u64>()
            .write_unaligned(pending.to_le());
        out.set_len(bit_start + written + rem_bytes);
    }

    Some(EncoderFseTables {
        ll: Some(ll_choice.table),
        of: Some(of_choice.table),
        ml: Some(ml_choice.table),
    })
}

fn write_sequence_count(out: &mut Vec<u8>, count: usize) {
    if count < 128 {
        out.push(count as u8);
    } else if count < 0x7F00 {
        out.push((128 + (count >> 8)) as u8);
        out.push((count & 0xFF) as u8);
    } else {
        let adjusted = count - 0x7F00;
        out.push(255);
        out.push((adjusted & 0xFF) as u8);
        out.push(((adjusted >> 8) & 0xFF) as u8);
    }
}

fn predefined_ll_ctable() -> &'static FseCTable {
    static TABLE: OnceLock<FseCTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        FseCTable::from_norm(
            &LITERALS_LENGTH_DEFAULT_NORM,
            LITERALS_LENGTH_DEFAULT_ACCURACY,
        )
        .expect("valid predefined LL CTable")
    })
}

fn predefined_of_ctable() -> &'static FseCTable {
    static TABLE: OnceLock<FseCTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        FseCTable::from_norm(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY)
            .expect("valid predefined OF CTable")
    })
}

fn predefined_ml_ctable() -> &'static FseCTable {
    static TABLE: OnceLock<FseCTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        FseCTable::from_norm(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY)
            .expect("valid predefined ML CTable")
    })
}

/// Encode the literals section directly into `out`, reusing `huff_streams` scratch buffer.
fn encode_literals_into(
    data: &[u8],
    prev_huff: Option<&HuffmanTable>,
    huff_streams: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<Option<HuffmanTable>> {
    if data.is_empty() {
        write_raw_into(data, out);
        return Ok(None);
    }

    // Count symbol frequencies (4-way unrolled for larger buffers to avoid store-forwarding stalls)
    let mut freqs = [0u32; MAX_SYMBOLS];
    if data.len() >= 256 {
        let mut c0 = [0u32; MAX_SYMBOLS];
        let mut c1 = [0u32; MAX_SYMBOLS];
        let mut c2 = [0u32; MAX_SYMBOLS];
        let mut c3 = [0u32; MAX_SYMBOLS];
        let (chunks, remainder) = data.as_chunks::<4>();
        for chunk in chunks {
            c0[chunk[0] as usize] += 1;
            c1[chunk[1] as usize] += 1;
            c2[chunk[2] as usize] += 1;
            c3[chunk[3] as usize] += 1;
        }
        for &b in remainder {
            c0[b as usize] += 1;
        }
        for s in 0..MAX_SYMBOLS {
            freqs[s] = c0[s] + c1[s] + c2[s] + c3[s];
        }
    } else {
        for &b in data {
            freqs[b as usize] += 1;
        }
    }

    // Single-symbol input → use RLE (type=1)
    let mut nonzero_count = 0usize;
    let mut single_sym = 0u8;
    for (s, &f) in freqs.iter().enumerate() {
        if f > 0 {
            nonzero_count += 1;
            single_sym = s as u8;
        }
    }
    if nonzero_count == 1 {
        write_rle_into(single_sym, data.len(), out);
        return Ok(None);
    }

    if data.len() < 32 && prev_huff.is_none() {
        write_raw_into(data, out);
        return Ok(None);
    }

    let use_four_streams = data.len() >= 256;
    let stream_overhead = if use_four_streams { 10 } else { 2 };

    let treeless_est = prev_huff
        .filter(|t| t.covers(&freqs))
        .map(|t| t.estimate_bits(&freqs).div_ceil(8) + stream_overhead);

    let fresh_candidate = if data.len() >= 32 {
        HuffmanTable::from_frequencies(&freqs)
            .ok()
            .and_then(|table| {
                let huff_header = write_huffman_header(&table)?;
                let est =
                    huff_header.len() + table.estimate_bits(&freqs).div_ceil(8) + stream_overhead;
                Some((table, huff_header, est))
            })
    } else {
        None
    };

    let use_treeless = match (treeless_est, &fresh_candidate) {
        (Some(tl), Some((_, _, fr))) => tl <= *fr && tl + 4 < data.len(),
        (Some(tl), None) => tl + 4 < data.len(),
        _ => false,
    };

    if use_treeless {
        let prev = prev_huff.unwrap();
        huff_streams.clear();
        let res = if use_four_streams {
            prev.encode_four_streams_unchecked_into(data, huff_streams)
        } else {
            prev.encode_stream_unchecked_into(data, huff_streams);
            Ok(())
        };
        if res.is_ok()
            && huff_streams.len() + 2 < data.len()
            && write_compressed_section_into(
                3,
                use_four_streams,
                data.len(),
                &[],
                huff_streams,
                out,
            )
        {
            return Ok(None);
        }
    }

    if let Some((table, huff_header, est)) = fresh_candidate
        && est + 2 < data.len()
    {
        huff_streams.clear();
        let res = if use_four_streams {
            table.encode_four_streams_unchecked_into(data, huff_streams)
        } else {
            table.encode_stream_unchecked_into(data, huff_streams);
            Ok(())
        };
        if res.is_ok() {
            let comp_size = huff_header.len() + huff_streams.len();
            if comp_size + 2 < data.len()
                && write_compressed_section_into(
                    2,
                    use_four_streams,
                    data.len(),
                    &huff_header,
                    huff_streams,
                    out,
                )
            {
                return Ok(Some(table));
            }
        }
    }

    write_raw_into(data, out);
    Ok(None)
}

fn write_raw_into(data: &[u8], out: &mut Vec<u8>) {
    let n = data.len();
    out.reserve(3 + n);
    if n < 32 {
        out.push((n << 3) as u8);
    } else if n < 4096 {
        out.push(0x04 | (((n & 0xF) << 4) as u8));
        out.push((n >> 4) as u8);
    } else {
        out.push(0x0C | (((n & 0xF) << 4) as u8));
        out.push(((n >> 4) & 0xFF) as u8);
        out.push(((n >> 12) & 0xFF) as u8);
    }
    out.extend_from_slice(data);
}

fn write_rle_into(sym: u8, count: usize, out: &mut Vec<u8>) {
    out.reserve(4);
    if count < 32 {
        out.push(0x01 | ((count << 3) as u8));
    } else if count < 4096 {
        out.push(0x05 | (((count & 0xF) << 4) as u8));
        out.push((count >> 4) as u8);
    } else {
        out.push(0x0D | (((count & 0xF) << 4) as u8));
        out.push(((count >> 4) & 0xFF) as u8);
        out.push(((count >> 12) & 0xFF) as u8);
    }
    out.push(sym);
}

fn write_compressed_section_into(
    lit_type: u8,
    four_streams: bool,
    regen: usize,
    huff_header: &[u8],
    encoded: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    let comp = huff_header.len() + encoded.len();
    out.reserve(5 + comp);

    if !four_streams {
        if regen >= (1 << 10) || comp >= (1 << 10) {
            return false;
        }
        out.push(lit_type | (((regen & 0xF) << 4) as u8));
        out.push((((regen >> 4) & 0x3F) | ((comp & 0x3) << 6)) as u8);
        out.push(((comp >> 2) & 0xFF) as u8);
    } else if regen < (1 << 10) && comp < (1 << 10) {
        out.push(lit_type | (1 << 2) | (((regen & 0xF) << 4) as u8));
        out.push((((regen >> 4) & 0x3F) | ((comp & 0x3) << 6)) as u8);
        out.push(((comp >> 2) & 0xFF) as u8);
    } else if regen < (1 << 14) && comp < (1 << 14) {
        out.push(lit_type | (2 << 2) | (((regen & 0xF) << 4) as u8));
        out.push(((regen >> 4) & 0xFF) as u8);
        out.push((((regen >> 12) & 0x3) | ((comp & 0x3F) << 2)) as u8);
        out.push(((comp >> 6) & 0xFF) as u8);
    } else if regen < (1 << 18) && comp < (1 << 18) {
        out.push(lit_type | (3 << 2) | (((regen & 0xF) << 4) as u8));
        out.push(((regen >> 4) & 0xFF) as u8);
        out.push((((regen >> 12) & 0x3F) | ((comp & 0x3) << 6)) as u8);
        out.push(((comp >> 2) & 0xFF) as u8);
        out.push(((comp >> 10) & 0xFF) as u8);
    } else {
        return false;
    }

    out.extend_from_slice(huff_header);
    out.extend_from_slice(encoded);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_length_code_tables_exact() {
        for (code, &(base, bits)) in LITERALS_LENGTH_EXTRA.iter().enumerate() {
            let span = 1usize << bits;
            for extra in [0, span / 2, span - 1] {
                let val = base as usize + extra;
                assert_eq!(literal_length_code(val), Some((code, extra as u32)));
            }
        }
        assert_eq!(literal_length_code(131_072), None);

        assert_eq!(match_length_code(0), None);
        assert_eq!(match_length_code(2), None);
        for (code, &(base, bits)) in MATCH_LENGTH_EXTRA.iter().enumerate() {
            let span = 1usize << bits;
            for extra in [0, span / 2, span - 1] {
                let val = base as usize + extra;
                assert_eq!(match_length_code(val), Some((code, extra as u32)));
            }
        }
        assert_eq!(match_length_code(131_075), None);
    }

    #[test]
    fn test_offset_code_high_range_29_to_31() {
        let mut rep = [1usize, 4, 8];
        // Offsets whose raw value `offset + 3` falls in codes 29, 30, 31 (512 MiB .. < 4 GiB)
        for code in 29usize..=31 {
            let offset = (1usize << code) - 3;
            let res = offset_code(offset, 1, &mut rep, false);
            assert_eq!(res, Some((code, 0)), "failed for offset code {code}");
        }
        if usize::BITS >= 64 {
            let too_large = (1usize << 32) - 3;
            assert_eq!(offset_code(too_large, 1, &mut rep, false), None);
        }

        // Verify select_fse_mode + encode_sequences_into handles high offset codes (29..=31)
        // via custom FSE table rather than predefined (which only covers 0..=28).
        let seqs = [
            EncodedSequence {
                ll_code: 0,
                ll_extra: 0,
                ml_code: 0,
                ml_extra: 0,
                of_code: 30,
                of_extra: 12345,
            },
            EncodedSequence {
                ll_code: 1,
                ll_extra: 0,
                ml_code: 1,
                ml_extra: 0,
                of_code: 2,
                of_extra: 1,
            },
        ];
        let mut counts = SequenceCounts::new();
        for s in &seqs {
            counts.ll[s.ll_code as usize] += 1;
            counts.ml[s.ml_code as usize] += 1;
            counts.of[s.of_code as usize] += 1;
        }
        let mut encoded = Vec::new();
        let tables =
            encode_sequences_into(&seqs, &counts, &EncoderFseTables::default(), &mut encoded);
        assert!(tables.is_some());
        assert!(!encoded.is_empty());
    }
}
