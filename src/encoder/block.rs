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

use super::lz77::{MatchFinder, ParseSink, parse_ranges};
use crate::decoder::sequences::{
    DecoderFseTables, SavedFseTable, decode_sequences_with_state, execute_sequences,
};
use crate::error::Result;
use crate::fse::{
    BitWriter, FseCTable, build_decode_table, normalize_counts, optimal_table_log,
    write_distribution_table,
};
use crate::huffman::{HuffmanTable, MAX_SYMBOLS, write_huffman_header};
use crate::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, LITERALS_LENGTH_EXTRA,
    MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_EXTRA,
    OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use std::sync::OnceLock;

/// Saved encoder FSE table for cross-block Repeat mode (mode 3).
#[derive(Clone)]
pub enum SavedEncoderFseTable {
    Static(&'static FseCTable),
    Owned(FseCTable),
}

impl SavedEncoderFseTable {
    #[inline(always)]
    fn as_ref(&self) -> &FseCTable {
        match self {
            SavedEncoderFseTable::Static(t) => t,
            SavedEncoderFseTable::Owned(t) => t,
        }
    }
}

/// Frame-scoped previous sequence FSE tables for Repeat mode (mode 3).
#[derive(Default, Clone)]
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
    ll_code: usize,
    ll_extra: u32,
    ml_code: usize,
    ml_extra: u32,
    of_code: usize,
    of_extra: u32,
}

struct SequenceCollector<'a> {
    data: &'a [u8],
    literals: Vec<u8>,
    sequences: Vec<EncodedSequence>,
    pending_lit_len: usize,
    repeat_offsets: [usize; 3],
    use_repeat_offsets: bool,
    invalid: bool,
}

impl ParseSink for SequenceCollector<'_> {
    fn literals(&mut self, start: usize, end: usize) {
        if self.invalid {
            return;
        }
        self.literals.extend_from_slice(&self.data[start..end]);
        self.pending_lit_len += end - start;
    }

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
        let Some((of_code, of_extra)) =
            offset_code(offset, lit_len, &mut self.repeat_offsets, self.use_repeat_offsets)
        else {
            self.invalid = true;
            return;
        };

        self.sequences.push(EncodedSequence {
            ll_code,
            ll_extra,
            ml_code,
            ml_extra,
            of_code,
            of_extra,
        });
        self.pending_lit_len = 0;
    }
}

/// Encode a block of data into compressed form.
///
/// `full_data` is the entire frame input; `start..end` is the current block range.
/// `finder` is the frame-scoped match finder (carries cross-block history).
/// `prev_fse` holds the previous emitted compressed block's FSE sequence tables.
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
    if start == end {
        // One-byte "0 raw literals" + one-byte "0 sequences"
        return Ok(EncodedBlock {
            payload: vec![0x00, 0x00],
            repeat_offsets,
            fse_tables: None,
            huff_table: None,
        });
    }

    let block_data = &full_data[start..end];
    let (mut literals, mut sequences, mut next_repeat_offsets) =
        collect_sequences(full_data, start, end, finder, repeat_offsets, use_repeat_offsets);
    let (mut seq_section, mut next_fse) = encode_sequences(&sequences, prev_fse);
    if should_validate_sequences() && !sequences.is_empty() {
        // Prior history: up to one window worth of bytes preceding this block.
        let prior_start = start.saturating_sub(finder.window_size());
        let prior = &full_data[prior_start..start];
        if !validate_sequences(
            block_data,
            prior,
            &literals,
            &seq_section,
            repeat_offsets,
            prev_fse,
        ) {
            literals = block_data.to_vec();
            sequences.clear();
            let (empty_seq, _) = encode_sequences(&sequences, prev_fse);
            seq_section = empty_seq;
            next_repeat_offsets = repeat_offsets;
            next_fse = None;
        }
    }

    let (mut out, new_huff) = encode_literals(&literals, prev_huff)?;
    out.extend_from_slice(&seq_section);
    Ok(EncodedBlock {
        payload: out,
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
    std::panic::catch_unwind(|| {
        let mut rep = initial_repeat_offsets;
        let mut dec_fse = DecoderFseTables {
            ll: prev_fse.ll.as_ref().and_then(|t| saved_encoder_to_decoder(t, 0)),
            of: prev_fse.of.as_ref().and_then(|t| saved_encoder_to_decoder(t, 1)),
            ml: prev_fse.ml.as_ref().and_then(|t| saved_encoder_to_decoder(t, 2)),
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
    })
    .unwrap_or(false)
}

fn collect_sequences(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    repeat_offsets: [usize; 3],
    use_repeat_offsets: bool,
) -> (Vec<u8>, Vec<EncodedSequence>, [usize; 3]) {
    let block_len = end - start;
    let mut collector = SequenceCollector {
        data: full_data,
        literals: Vec::with_capacity(block_len / 4),
        sequences: Vec::with_capacity(block_len / 32),
        pending_lit_len: 0,
        repeat_offsets,
        use_repeat_offsets,
        invalid: false,
    };
    parse_ranges(full_data, start, end, finder, &mut collector);

    if collector.invalid {
        (full_data[start..end].to_vec(), Vec::new(), repeat_offsets)
    } else {
        (collector.literals, collector.sequences, collector.repeat_offsets)
    }
}

fn literal_length_code(value: usize) -> Option<(usize, u32)> {
    static TABLE: OnceLock<Vec<(u8, u32)>> = OnceLock::new();
    lookup_length_code(
        value,
        TABLE.get_or_init(|| build_length_code_table(&LITERALS_LENGTH_EXTRA)),
    )
}

fn match_length_code(value: usize) -> Option<(usize, u32)> {
    static TABLE: OnceLock<Vec<(u8, u32)>> = OnceLock::new();
    lookup_length_code(
        value,
        TABLE.get_or_init(|| build_length_code_table(&MATCH_LENGTH_EXTRA)),
    )
}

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
        repeat_offset_raw_value(offset, lit_len, repeat_offsets).unwrap_or(offset + 3)
    } else {
        offset + 3
    };
    let code = usize::BITS as usize - 1 - raw.leading_zeros() as usize;
    if code >= OFFSET_DEFAULT_NORM.len() {
        return None; // offset too large for predefined table
    }
    Some((code, (raw - (1 << code)) as u32))
}

fn repeat_offset_raw_value(
    offset: usize,
    lit_len: usize,
    repeat_offsets: &mut [usize; 3],
) -> Option<usize> {
    if lit_len == 0 {
        if offset + 1 == repeat_offsets[0] {
            let repeated = repeat_offsets[0];
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = repeated - 1;
            return Some(3);
        }
        if offset == repeat_offsets[1] {
            let repeated = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = repeated;
            return Some(1);
        }
        if offset == repeat_offsets[2] {
            let repeated = repeat_offsets[2];
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = repeated;
            return Some(2);
        }
    } else {
        for rep_idx in 0..3 {
            if offset == repeat_offsets[rep_idx] {
                let repeated = repeat_offsets[rep_idx];
                for i in (1..=rep_idx).rev() {
                    repeat_offsets[i] = repeat_offsets[i - 1];
                }
                repeat_offsets[0] = repeated;
                return Some(rep_idx + 1);
            }
        }
    }

    repeat_offsets[2] = repeat_offsets[1];
    repeat_offsets[1] = repeat_offsets[0];
    repeat_offsets[0] = offset;
    None
}

fn lookup_length_code(value: usize, table: &[(u8, u32)]) -> Option<(usize, u32)> {
    table
        .get(value)
        .copied()
        .map(|(code, extra)| (code as usize, extra))
}

fn build_length_code_table(table: &[(u32, u8)]) -> Vec<(u8, u32)> {
    let max_value = table
        .iter()
        .map(|&(base, extra_bits)| base as usize + ((1usize << extra_bits) - 1))
        .max()
        .unwrap_or(0);
    let mut lookup = vec![(0u8, 0u32); max_value + 1];
    for (code, &(base, extra_bits)) in table.iter().enumerate() {
        let span = 1usize << extra_bits;
        for extra in 0..span {
            lookup[base as usize + extra] = (code as u8, extra as u32);
        }
    }
    lookup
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
    if let Some(prev_tbl) = prev {
        if prev_tbl.as_ref().covers(counts) {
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
    }

    // Candidate C: Custom FSE table (mode 2) when enough sequences to amortize header
    if total >= 16 || best_mode.is_none() {
        let table_log = optimal_table_log(max_log, total, max_sym);
        if let Ok(norm) = normalize_counts(&counts[..=max_sym], total as u32, table_log) {
            if let (Ok(ctable), Ok(header)) = (
                FseCTable::from_norm(&norm, table_log),
                write_distribution_table(&norm, table_log),
            ) {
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
    }

    best_mode.unwrap_or_else(|| ChosenFseMode {
        mode: 0,
        header: Vec::new(),
        table: SavedEncoderFseTable::Static(predefined),
    })
}

fn encode_sequences(
    sequences: &[EncodedSequence],
    prev_fse: &EncoderFseTables,
) -> (Vec<u8>, Option<EncoderFseTables>) {
    if sequences.is_empty() {
        return (vec![0x00], None);
    }

    let mut ll_counts = [0u32; LITERALS_LENGTH_EXTRA.len()];
    let mut of_counts = [0u32; 32];
    let mut ml_counts = [0u32; MATCH_LENGTH_EXTRA.len()];

    for seq in sequences {
        ll_counts[seq.ll_code] += 1;
        of_counts[seq.of_code] += 1;
        ml_counts[seq.ml_code] += 1;
    }

    let ll_choice = select_fse_mode(
        &ll_counts,
        sequences.len(),
        9,
        predefined_ll_ctable(),
        prev_fse.ll.as_ref(),
    );
    let of_choice = select_fse_mode(
        &of_counts,
        sequences.len(),
        8,
        predefined_of_ctable(),
        prev_fse.of.as_ref(),
    );
    let ml_choice = select_fse_mode(
        &ml_counts,
        sequences.len(),
        9,
        predefined_ml_ctable(),
        prev_fse.ml.as_ref(),
    );

    let ll_table = ll_choice.table.as_ref();
    let of_table = of_choice.table.as_ref();
    let ml_table = ml_choice.table.as_ref();

    let mut out = Vec::with_capacity(
        4 + ll_choice.header.len() + of_choice.header.len() + ml_choice.header.len() + sequences.len() * 4,
    );
    write_sequence_count(&mut out, sequences.len());
    let mode_byte = (ll_choice.mode << 6) | (of_choice.mode << 4) | (ml_choice.mode << 2);
    out.push(mode_byte);
    out.extend_from_slice(&ll_choice.header);
    out.extend_from_slice(&of_choice.header);
    out.extend_from_slice(&ml_choice.header);

    let last = sequences[sequences.len() - 1];
    let mut ll_state = ll_table.init_state(last.ll_code);
    let mut of_state = of_table.init_state(last.of_code);
    let mut ml_state = ml_table.init_state(last.ml_code);

    // Encode sequences in reverse order (last sequence → lowest bits, first → highest).
    // Within each sequence block: state transitions (OF, ML, LL) go lower, extra bits
    // (LL, ML, OF) go higher, so decoder reading MSB-first sees OF/ML/LL extras then LL/ML/OF transitions.
    let mut bits = BitWriter::new();

    for i in (0..sequences.len()).rev() {
        let seq = sequences[i];
        if i + 1 < sequences.len() {
            of_table.encode_symbol(&mut of_state, seq.of_code, &mut bits);
            ml_table.encode_symbol(&mut ml_state, seq.ml_code, &mut bits);
            ll_table.encode_symbol(&mut ll_state, seq.ll_code, &mut bits);
        }
        bits.write_bits(
            seq.ll_extra as u64,
            LITERALS_LENGTH_EXTRA[seq.ll_code].1 as u32,
        );
        bits.write_bits(
            seq.ml_extra as u64,
            MATCH_LENGTH_EXTRA[seq.ml_code].1 as u32,
        );
        bits.write_bits(seq.of_extra as u64, seq.of_code as u32);
    }

    // Initial states: ML (lowest), OF, LL (highest) so decoder reads LL, OF, ML.
    ml_table.flush_state(ml_state, &mut bits);
    of_table.flush_state(of_state, &mut bits);
    ll_table.flush_state(ll_state, &mut bits);

    out.extend_from_slice(&bits.finish());
    let next_fse = EncoderFseTables {
        ll: Some(ll_choice.table),
        of: Some(of_choice.table),
        ml: Some(ml_choice.table),
    };
    (out, Some(next_fse))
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

/// Encode the literals section (Raw, RLE, Compressed, or Treeless; 1-stream or 4-stream).
///
/// Returns `(encoded_section, Some(new_table))` when emitting a type-2 Compressed section.
fn encode_literals(
    data: &[u8],
    prev_huff: Option<&HuffmanTable>,
) -> Result<(Vec<u8>, Option<HuffmanTable>)> {
    if data.is_empty() {
        return Ok((encode_raw(data)?, None));
    }

    // Count symbol frequencies
    let mut freqs = [0u32; MAX_SYMBOLS];
    for &b in data {
        freqs[b as usize] += 1;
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
        return Ok((encode_rle(single_sym, data.len())?, None));
    }

    // Too small for Huffman to beat raw
    if data.len() < 32 {
        return Ok((encode_raw(data)?, None));
    }

    let use_four_streams = data.len() >= 256;
    let stream_overhead = if use_four_streams { 10 } else { 2 };

    // Estimate Treeless (type=3) cost if previous Huffman table covers all symbols
    let treeless_est = prev_huff
        .filter(|t| t.covers(&freqs))
        .map(|t| t.estimate_bits(&freqs).div_ceil(8) + stream_overhead);

    // Build a fresh Huffman table for this block
    let fresh_candidate = HuffmanTable::from_frequencies(&freqs).ok().and_then(|table| {
        let huff_header = write_huffman_header(&table)?;
        let est = huff_header.len() + table.estimate_bits(&freqs).div_ceil(8) + stream_overhead;
        Some((table, huff_header, est))
    });

    // Pick the better of Treeless vs Fresh vs Raw
    let use_treeless = match (treeless_est, &fresh_candidate) {
        (Some(tl), Some((_, _, fr))) => tl <= *fr && tl + 4 < data.len(),
        (Some(tl), None) => tl + 4 < data.len(),
        _ => false,
    };

    if use_treeless {
        let prev = prev_huff.unwrap();
        let encoded = if use_four_streams {
            prev.encode_four_streams(data)
        } else {
            prev.encode(data)
        };
        if let Ok(encoded) = encoded {
            if encoded.len() + 2 < data.len() {
                if let Some(section) = encode_compressed_section(3, use_four_streams, data.len(), &[], &encoded) {
                    return Ok((section, None));
                }
            }
        }
    }

    if let Some((table, huff_header, est)) = fresh_candidate {
        if est + 2 < data.len() {
            let encoded = if use_four_streams {
                table.encode_four_streams(data)
            } else {
                table.encode(data)
            };
            if let Ok(encoded) = encoded {
                let comp_size = huff_header.len() + encoded.len();
                if comp_size + 2 < data.len() {
                    if let Some(section) = encode_compressed_section(
                        2,
                        use_four_streams,
                        data.len(),
                        &huff_header,
                        &encoded,
                    ) {
                        return Ok((section, Some(table)));
                    }
                }
            }
        }
    }

    Ok((encode_raw(data)?, None))
}

// ── Literals type=0 (raw) ─────────────────────────────────────────────────────
// Byte 0: bits[1:0]=0 (type), bits[3:2]=sf, bits[7:3]=size_low

fn encode_raw(data: &[u8]) -> Result<Vec<u8>> {
    let n = data.len();
    let mut out = Vec::with_capacity(3 + n);
    if n < 32 {
        // sf=0: 5-bit size in bits [7:3] of byte 0
        out.push((n << 3) as u8); // type=0, sf=0
    } else if n < 4096 {
        // sf=1: 12-bit size: bits[7:4] of byte0 + byte1
        out.push(0x04 | (((n & 0xF) << 4) as u8)); // type=0, sf=1
        out.push((n >> 4) as u8);
    } else {
        // sf=3: 20-bit size: bits[7:4] of byte0 + byte1 + byte2
        out.push(0x0C | (((n & 0xF) << 4) as u8)); // type=0, sf=3
        out.push(((n >> 4) & 0xFF) as u8);
        out.push(((n >> 12) & 0xFF) as u8);
    }
    out.extend_from_slice(data);
    Ok(out)
}

// ── Literals type=1 (RLE) ─────────────────────────────────────────────────────

fn encode_rle(sym: u8, count: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(4);
    if count < 32 {
        // sf=0: 5-bit size in bits [7:3]
        out.push(0x01 | ((count << 3) as u8)); // type=1, sf=0
    } else if count < 4096 {
        // sf=1: 12-bit size: bits[7:4] of byte0 + byte1
        out.push(0x05 | (((count & 0xF) << 4) as u8)); // type=1, sf=1
        out.push((count >> 4) as u8);
    } else {
        // sf=3: 20-bit size: bits[7:4] of byte0 + byte1 + byte2
        out.push(0x0D | (((count & 0xF) << 4) as u8)); // type=1, sf=3
        out.push(((count >> 4) & 0xFF) as u8);
        out.push(((count >> 12) & 0xFF) as u8);
    }
    out.push(sym);
    Ok(out)
}

// ── Literals type=2 (Compressed) and type=3 (Treeless) ────────────────────────
// Per RFC 8878 §3.1.1.3.1.1:
// - sf=0: 1 stream,  10-bit regen + 10-bit comp (3-byte header)
// - sf=1: 4 streams, 10-bit regen + 10-bit comp (3-byte header)
// - sf=2: 4 streams, 14-bit regen + 14-bit comp (4-byte header)
// - sf=3: 4 streams, 18-bit regen + 18-bit comp (5-byte header)

fn encode_compressed_section(
    lit_type: u8,
    four_streams: bool,
    regen: usize,
    huff_header: &[u8],
    encoded: &[u8],
) -> Option<Vec<u8>> {
    let comp = huff_header.len() + encoded.len();
    let mut out;

    if !four_streams {
        if regen >= (1 << 10) || comp >= (1 << 10) {
            return None;
        }
        // sf=0 (1 stream), 3-byte header
        out = Vec::with_capacity(3 + comp);
        out.push(lit_type | (((regen & 0xF) << 4) as u8));
        out.push((((regen >> 4) & 0x3F) | ((comp & 0x3) << 6)) as u8);
        out.push(((comp >> 2) & 0xFF) as u8);
    } else if regen < (1 << 10) && comp < (1 << 10) {
        // sf=1 (4 streams), 3-byte header
        out = Vec::with_capacity(3 + comp);
        out.push(lit_type | (1 << 2) | (((regen & 0xF) << 4) as u8));
        out.push((((regen >> 4) & 0x3F) | ((comp & 0x3) << 6)) as u8);
        out.push(((comp >> 2) & 0xFF) as u8);
    } else if regen < (1 << 14) && comp < (1 << 14) {
        // sf=2 (4 streams), 4-byte header
        out = Vec::with_capacity(4 + comp);
        out.push(lit_type | (2 << 2) | (((regen & 0xF) << 4) as u8));
        out.push(((regen >> 4) & 0xFF) as u8);
        out.push((((regen >> 12) & 0x3) | ((comp & 0x3F) << 2)) as u8);
        out.push(((comp >> 6) & 0xFF) as u8);
    } else if regen < (1 << 18) && comp < (1 << 18) {
        // sf=3 (4 streams), 5-byte header
        out = Vec::with_capacity(5 + comp);
        out.push(lit_type | (3 << 2) | (((regen & 0xF) << 4) as u8));
        out.push(((regen >> 4) & 0xFF) as u8);
        out.push((((regen >> 12) & 0x3F) | ((comp & 0x3) << 6)) as u8);
        out.push(((comp >> 2) & 0xFF) as u8);
        out.push(((comp >> 10) & 0xFF) as u8);
    } else {
        return None;
    }

    out.extend_from_slice(huff_header);
    out.extend_from_slice(encoded);
    Some(out)
}
