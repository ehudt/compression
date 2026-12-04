//! Finite State Entropy (FSE) encoding and decoding.
//!
//! FSE is an asymmetric numeral systems (ANS)-based entropy coder used
//! throughout zstd for encoding literal lengths, match lengths, and offsets.
//!
//! # References
//! - <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#fse-table-description>
//! - Jarek Duda's ANS paper: <https://arxiv.org/abs/1311.2540>

use crate::error::{Result, ZstdError};
use alloc::vec;
use alloc::vec::Vec;

/// Maximum FSE table log (accuracy_log).
pub const FSE_MAX_TABLELOG: u8 = 12;
/// Minimum FSE table log.
pub const FSE_MIN_TABLELOG: u8 = 5;

/// An FSE symbol with its normalized probability count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FseSymbol {
    /// Normalized probability (number of cells in the table). -1 means "less-than-1" probability.
    pub norm: i16,
}

/// A decoded FSE state used during decompression.
#[derive(Debug, Clone, Copy)]
pub struct FseDecodeEntry {
    /// The decoded symbol.
    pub symbol: u8,
    /// Number of bits to read to advance the state.
    pub num_bits: u8,
    /// Base value to add after reading bits.
    pub base_line: u16,
    /// Next state after advancing.
    pub next_state: u16,
}

/// An FSE decode table.
#[derive(Debug, Clone)]
pub struct FseDecodeTable {
    pub accuracy_log: u8,
    pub table: Vec<FseDecodeEntry>,
}

/// An FSE encode table entry (legacy).
#[derive(Debug, Clone, Copy)]
pub struct FseEncodeEntry {
    /// Delta to apply to the state.
    pub delta_find_state: i32,
    /// Number of bits to output.
    pub num_bits: u8,
    /// Minimum state value requiring this many bits.
    pub find_state_min: u16,
}

/// An FSE encode table (legacy).
#[derive(Debug, Clone)]
pub struct FseEncodeTable {
    pub accuracy_log: u8,
    pub table: Vec<FseEncodeEntry>,
}

/// Per-symbol transform parameters for O(1) tANS/FSE encoding (`FSE_symbolCompressionTransform`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FseSymbolTT {
    pub delta_nb_bits: u32,
    pub delta_find_state: i32,
}

/// Fast O(table_size) tANS/FSE compression table (supports FSE, predefined, and RLE modes).
#[derive(Debug, Clone)]
pub struct FseCTable {
    pub(crate) accuracy_log: u8,
    pub(crate) symbol_tt: Vec<FseSymbolTT>,
    pub(crate) state_table: Vec<u16>,
    /// Starting index in `state_table` for each symbol (used to pick initial state).
    pub(crate) sym_start: Vec<u16>,
    /// Normalized counts (empty for RLE mode); used for cost estimation and Repeat checks.
    pub(crate) norm: Vec<i16>,
    /// For RLE mode (`accuracy_log == 0`), the single symbol.
    pub(crate) rle_symbol: Option<u8>,
}

/// Symbols are stored as `u8`.
const MAX_SYMBOLS: usize = 256;

impl FseCTable {
    /// Build a fast FSE compression table from normalized counts (`sum(|norm|) == 1 << accuracy_log`).
    pub fn from_norm(norm: &[i16], accuracy_log: u8) -> Result<Self> {
        if !(FSE_MIN_TABLELOG..=FSE_MAX_TABLELOG).contains(&accuracy_log) {
            return Err(ZstdError::FseError(
                "accuracy_log out of range for FseCTable",
            ));
        }
        if norm.len() > MAX_SYMBOLS {
            return Err(ZstdError::FseError("too many symbols for FseCTable"));
        }
        let table_size = 1usize << accuracy_log;
        let high_threshold = table_size - 1;
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        let mask = table_size - 1;

        let mut cumul = vec![0usize; norm.len() + 1];
        let mut table_symbol = vec![0u8; table_size];
        let mut pos = high_threshold;
        let mut high_count = 0usize;

        for (sym, &n) in norm.iter().enumerate() {
            if n == -1 {
                cumul[sym + 1] = cumul[sym] + 1;
                if high_count >= table_size {
                    return Err(ZstdError::FseError("too many low-prob symbols"));
                }
                table_symbol[pos] = sym as u8;
                pos = pos.wrapping_sub(1);
                high_count += 1;
            } else if n > 0 {
                cumul[sym + 1] = cumul[sym] + n as usize;
            } else if n == 0 {
                cumul[sym + 1] = cumul[sym];
            } else {
                return Err(ZstdError::FseError("invalid normalized count"));
            }
        }

        if cumul[norm.len()] != table_size {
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
            for _ in 0..n {
                table_symbol[spread_pos] = sym as u8;
                spread_pos = (spread_pos + step) & mask;
                while spread_pos >= limit {
                    spread_pos = (spread_pos + step) & mask;
                }
            }
        }

        let mut next_idx = cumul[..norm.len()].to_vec();
        let mut state_table = vec![0u16; table_size];
        for (i, &sym) in table_symbol.iter().enumerate() {
            let idx = next_idx[sym as usize];
            next_idx[sym as usize] += 1;
            state_table[idx] = (table_size + i) as u16;
        }

        let mut symbol_tt = vec![FseSymbolTT::default(); norm.len()];
        let mut sym_start = vec![u16::MAX; norm.len()];
        for (sym, &n) in norm.iter().enumerate() {
            if n == 0 {
                continue;
            }
            sym_start[sym] = cumul[sym] as u16;
            let count = if n == -1 { 1u32 } else { n as u32 };
            let max_bits_out = accuracy_log as u32 - count.ilog2();
            let min_state_plus = count << max_bits_out;
            symbol_tt[sym] = FseSymbolTT {
                delta_nb_bits: (max_bits_out << 16).wrapping_sub(min_state_plus),
                delta_find_state: cumul[sym] as i32 - count as i32,
            };
        }

        Ok(Self {
            accuracy_log,
            symbol_tt,
            state_table,
            sym_start,
            norm: norm.to_vec(),
            rle_symbol: None,
        })
    }

    /// Build a trivial RLE compression table for a single symbol (`accuracy_log == 0`).
    pub fn rle(symbol: u8) -> Self {
        Self {
            accuracy_log: 0,
            symbol_tt: Vec::new(),
            state_table: Vec::new(),
            sym_start: Vec::new(),
            norm: Vec::new(),
            rle_symbol: Some(symbol),
        }
    }

    /// Check if this table can encode every symbol with nonzero frequency in `counts`.
    pub fn covers(&self, counts: &[u32]) -> bool {
        if let Some(rle_sym) = self.rle_symbol {
            return counts
                .iter()
                .enumerate()
                .all(|(s, &c)| c == 0 || s == rle_sym as usize);
        }
        for (s, &c) in counts.iter().enumerate() {
            if c > 0 && (s >= self.norm.len() || self.norm[s] == 0) {
                return false;
            }
        }
        true
    }

    /// Estimate encoded bitstream bits (excluding header) for `counts`.
    pub fn estimate_bits(&self, counts: &[u32]) -> u64 {
        if self.rle_symbol.is_some() {
            return 0;
        }
        // Scaled fixed-point bit cost: accuracy_log - log2(count), using 8 fractional bits.
        // Sum(freq[s] * cost_q8[s]) >> 8 + accuracy_log (for initial state).
        let al_q8 = (self.accuracy_log as u64) << 8;
        let mut total_q8 = 0u64;
        for (s, &freq) in counts.iter().enumerate() {
            if freq == 0 {
                continue;
            }
            let n = self.norm[s];
            let c = if n <= 0 { 1u32 } else { n as u32 };
            let log2_floor = c.ilog2() as u64;
            // Linear interpolation for fractional log2: log2(c) ≈ floor + (c - 2^floor) / 2^floor
            let frac = (((c as u64) - (1u64 << log2_floor)) << 8) >> log2_floor;
            let cost_q8 = al_q8.saturating_sub((log2_floor << 8) + frac);
            total_q8 += (freq as u64) * cost_q8;
        }
        (total_q8 >> 8) + self.accuracy_log as u64
    }

    /// Initial encoded state (for the last symbol in reverse order).
    #[inline(always)]
    pub fn init_state(&self, sym: usize) -> u16 {
        if self.accuracy_log == 0 {
            return 0;
        }
        self.state_table[self.sym_start[sym] as usize]
    }

    /// Encode one symbol in reverse order, updating `state` and writing transition bits.
    #[inline(always)]
    pub fn encode_symbol(&self, state: &mut u16, sym: usize, writer: &mut BitWriter) {
        if self.accuracy_log == 0 {
            return;
        }
        let tt = self.symbol_tt[sym];
        let s = *state as u32;
        let nb_bits = s.wrapping_add(tt.delta_nb_bits) >> 16;
        writer.write_bits((s & ((1u32 << nb_bits) - 1)) as u64, nb_bits);
        let next_idx = (tt.delta_find_state + (s >> nb_bits) as i32) as usize;
        *state = self.state_table[next_idx];
    }

    /// Flush the final (= decoder initial) state into `writer`.
    #[inline(always)]
    pub fn flush_state(&self, state: u16, writer: &mut BitWriter) {
        if self.accuracy_log == 0 {
            return;
        }
        let table_size = 1u16 << self.accuracy_log;
        writer.write_bits((state - table_size) as u64, self.accuracy_log as u32);
    }
}

/// Choose an appropriate FSE table log for `total` symbols and `max_symbol`, capped by `max_log`.
pub fn optimal_table_log(max_log: u8, total: usize, max_symbol: usize) -> u8 {
    let mut table_log = max_log.min(FSE_MAX_TABLELOG);
    // Avoid huge tables on small inputs: need enough samples per table cell.
    if total > 1 {
        let max_bits_src = (total - 1).ilog2() as u8;
        let target = max_bits_src.saturating_sub(2);
        if target < table_log {
            table_log = target;
        }
    }
    // Must be large enough to hold every active symbol (at least 1 slot each).
    let min_bits_sym = if max_symbol > 0 {
        (max_symbol.ilog2() as u8) + 1
    } else {
        1
    };
    table_log.max(min_bits_sym).clamp(FSE_MIN_TABLELOG, max_log)
}

/// Normalize symbol frequencies into FSE probabilities summing to `1 << accuracy_log`.
///
/// Uses `-1` ("less-than-1") probabilities for rare symbols so they consume only 1 table cell
/// without distorting high-probability symbols.
pub fn normalize_counts(counts: &[u32], total: u32, accuracy_log: u8) -> Result<Vec<i16>> {
    if !(FSE_MIN_TABLELOG..=FSE_MAX_TABLELOG).contains(&accuracy_log) {
        return Err(ZstdError::FseError("accuracy_log out of range"));
    }
    let table_size = 1i32 << accuracy_log;
    let active: usize = counts.iter().filter(|&&c| c > 0).count();
    if active == 0 || total == 0 {
        return Err(ZstdError::FseError("empty frequency distribution"));
    }
    if active > table_size as usize {
        return Err(ZstdError::FseError(
            "more active symbols than FSE table slots",
        ));
    }

    let mut norm = vec![0i16; counts.len()];
    if active == 1 {
        let sym = counts.iter().position(|&c| c > 0).unwrap();
        norm[sym] = table_size as i16;
        return Ok(norm);
    }

    // Trim trailing zero entries? Keep same length as `counts` for caller convenience.
    let low_threshold = (total as u64) >> accuracy_log; // counts <= low_threshold get -1
    let mut still_to_distribute = table_size;
    let mut largest_idx = 0usize;
    let mut largest_count = 0u32;
    let mut distributed_total = 0u64;

    // Pass 1: assign -1 to very rare symbols and track largest symbol
    for (i, &c) in counts.iter().enumerate() {
        if c == 0 {
            continue;
        }
        if c > largest_count {
            largest_count = c;
            largest_idx = i;
        }
        if (c as u64) <= low_threshold {
            norm[i] = -1;
            still_to_distribute -= 1;
        } else {
            distributed_total += c as u64;
        }
    }

    // Pass 2: proportionally scale remaining symbols
    let mut sum_assigned = 0i32;
    let remaining_slots = still_to_distribute;
    if distributed_total > 0 {
        for (i, &c) in counts.iter().enumerate() {
            if c == 0 || norm[i] == -1 {
                continue;
            }
            let num = (c as u64) * (remaining_slots as u64) + (distributed_total / 2);
            let scaled = num.checked_div(distributed_total).unwrap_or(0) as i32;
            let val = scaled.max(1);
            norm[i] = val as i16;
            sum_assigned += val;
        }
    }

    // Adjust rounding error so total probability equals `table_size` exactly.
    let mut diff = remaining_slots - sum_assigned;
    if diff != 0 {
        if norm[largest_idx] == -1 {
            // Promote largest symbol if everything was below threshold
            norm[largest_idx] = (1 + diff).max(1) as i16;
            diff = table_size
                - norm
                    .iter()
                    .map(|&n| if n == -1 { 1i32 } else { n as i32 })
                    .sum::<i32>();
        }
        if diff > 0 {
            norm[largest_idx] = (norm[largest_idx] as i32 + diff) as i16;
        } else if diff < 0 {
            let mut excess = -diff;
            // First try reducing largest_idx while keeping it >= 1
            let can_take = (norm[largest_idx] as i32 - 1).max(0).min(excess);
            norm[largest_idx] -= can_take as i16;
            excess -= can_take;
            // If still excess, shave from other symbols with norm > 1 (largest first)
            while excess > 0 {
                let mut best = None;
                let mut best_val = 1i16;
                for (i, &n) in norm.iter().enumerate() {
                    if n > best_val {
                        best_val = n;
                        best = Some(i);
                    }
                }
                let Some(idx) = best else {
                    return Err(ZstdError::FseError(
                        "unable to normalize counts to table_size",
                    ));
                };
                norm[idx] -= 1;
                excess -= 1;
            }
        }
    }

    debug_assert_eq!(
        norm.iter()
            .map(|&n| if n == -1 { 1i32 } else { n as i32 })
            .sum::<i32>(),
        table_size
    );

    Ok(norm)
}

/// Build an FSE decode table from normalized counts.
pub fn build_decode_table(norm: &[i16], accuracy_log: u8) -> Result<FseDecodeTable> {
    if !(FSE_MIN_TABLELOG..=FSE_MAX_TABLELOG).contains(&accuracy_log) {
        return Err(ZstdError::FseError("accuracy_log out of range"));
    }
    if norm.len() > MAX_SYMBOLS {
        return Err(ZstdError::FseError("too many symbols"));
    }
    let table_size = 1usize << accuracy_log;
    let high_threshold = table_size - 1;

    // Phase 1: spread symbols across the table using the zstd "spread" formula.
    // step = (table_size >> 1) + (table_size >> 3) + 3
    let step = (table_size >> 1) + (table_size >> 3) + 3;
    let mask = table_size - 1;

    let mut symbol_next = vec![0u16; norm.len()];
    let mut table_symbol = vec![0u8; table_size];

    // Validate sum and place "less-than-1-probability" symbols at high threshold positions
    let mut pos = high_threshold;
    let mut high_count = 0usize;
    let mut total = 0usize;
    for (sym, &n) in norm.iter().enumerate() {
        if n == -1 {
            if high_count >= table_size {
                return Err(ZstdError::FseError("too many low-prob symbols"));
            }
            table_symbol[pos] = sym as u8;
            pos = pos.wrapping_sub(1);
            high_count += 1;
            symbol_next[sym] = 1;
            total += 1;
        } else if n > 0 {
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

    // Spread remaining symbols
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
            // Skip positions reserved for low-prob symbols
            while spread_pos >= limit {
                spread_pos = (spread_pos + step) & mask;
            }
        }
    }

    // Phase 2: Build decode entries
    let mut table = vec![
        FseDecodeEntry {
            symbol: 0,
            num_bits: 0,
            base_line: 0,
            next_state: 0,
        };
        table_size
    ];

    for (i, &sym) in table_symbol.iter().enumerate() {
        let x = symbol_next[sym as usize];
        symbol_next[sym as usize] += 1;
        let num_bits = (accuracy_log as u16 - x.ilog2() as u16) as u8;
        let base_line = ((x as u32) << num_bits) as u16 - table_size as u16;
        table[i] = FseDecodeEntry {
            symbol: sym,
            num_bits,
            base_line,
            next_state: x,
        };
    }

    Ok(FseDecodeTable {
        accuracy_log,
        table,
    })
}

/// Build an FSE encode table from normalized counts.
pub fn build_encode_table(norm: &[i16], accuracy_log: u8) -> Result<FseEncodeTable> {
    let table_size = 1i32 << accuracy_log;
    let mut entries = vec![
        FseEncodeEntry {
            delta_find_state: 0,
            num_bits: 0,
            find_state_min: 0,
        };
        norm.len()
    ];

    let mut cumul = 0i32;
    for (sym, &n) in norm.iter().enumerate() {
        if n == 0 {
            continue;
        }
        // -1 means "less-than-1" probability: gets exactly 1 cell in the table.
        let count = if n == -1 { 1i32 } else { n as i32 };
        entries[sym].delta_find_state = cumul - count;
        cumul += count;
        if n == -1 {
            // Low-probability symbol: emit the full state as bits.
            entries[sym].num_bits = accuracy_log;
            entries[sym].find_state_min = 0;
        } else {
            let nb = accuracy_log - (n as u16).ilog2() as u8;
            entries[sym].num_bits = nb;
            entries[sym].find_state_min = ((n as u16) << nb) - (1 << accuracy_log);
        }
    }
    debug_assert_eq!(cumul, table_size, "norm sum mismatch");

    Ok(FseEncodeTable {
        accuracy_log,
        table: entries,
    })
}

/// Read an FSE distribution table (NCount) from a bitstream into a caller-provided stack buffer
/// per RFC 8878 §4.1.1 (zero heap allocation).
///
/// Returns `(num_symbols, accuracy_log, bytes_consumed)`.
pub(crate) fn read_distribution_table_into(
    data: &[u8],
    norm_out: &mut [i16; 256],
) -> Result<(usize, u8, usize)> {
    if data.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }

    let accuracy_log = (data[0] & 0x0F) + 5;
    if accuracy_log > FSE_MAX_TABLELOG {
        return Err(ZstdError::FseError("accuracy_log too large in header"));
    }

    let table_size = 1i32 << accuracy_log;
    let mut remaining = table_size + 1;
    let mut threshold = table_size;
    let mut nb_bits = accuracy_log as u32 + 1;
    let mut norm_len: usize = 0;
    let mut bit_pos: usize = 4; // consumed low 4 bits of data[0]
    let data_len = data.len();
    let total_bits = data_len.saturating_mul(8);
    let data_ptr = data.as_ptr();

    let peek_bits = |pos: usize| -> u32 {
        let byte_idx = pos >> 3;
        let bit_off = pos & 7;
        let word = if byte_idx + 8 <= data_len {
            // SAFETY: `byte_idx + 8 <= data_len == data.len()`, so 8 bytes from `data_ptr.add(byte_idx)`
            // are valid to read unaligned.
            unsafe { u64::from_le(data_ptr.add(byte_idx).cast::<u64>().read_unaligned()) }
        } else {
            let mut w = 0u64;
            let avail = data_len.saturating_sub(byte_idx).min(8);
            for i in 0..avail {
                // SAFETY: `i < avail <= data_len - byte_idx`, so `byte_idx + i < data_len`.
                w |= (unsafe { *data_ptr.add(byte_idx + i) } as u64) << (i * 8);
            }
            w
        };
        (word >> bit_off) as u32
    };

    let mut previous0 = false;
    while remaining > 1 && norm_len < 256 {
        if previous0 {
            // Zero-run RLE: read 2-bit chunks (0..=3) while == 3
            loop {
                if bit_pos + 2 > total_bits {
                    return Err(ZstdError::UnexpectedEof);
                }
                let repeat = (peek_bits(bit_pos) & 0x3) as usize;
                bit_pos += 2;
                if norm_len + repeat > 256 {
                    return Err(ZstdError::FseError("too many symbols in NCount table"));
                }
                for k in 0..repeat {
                    norm_out[norm_len + k] = 0;
                }
                norm_len += repeat;
                if repeat != 3 {
                    break;
                }
            }
            if norm_len >= 256 {
                break;
            }
        }

        // Truncated binary decoding per RFC 8878 §4.1.1 / FSE_readNCount
        let max = (2 * threshold - 1) - remaining;
        let low_bits = nb_bits - 1;
        if bit_pos + low_bits as usize > total_bits {
            return Err(ZstdError::UnexpectedEof);
        }
        let bits = peek_bits(bit_pos);
        let low_mask = (threshold - 1) as u32;
        let raw = if (bits & low_mask) < max as u32 {
            bit_pos += low_bits as usize;
            (bits & low_mask) as i32
        } else {
            if bit_pos + nb_bits as usize > total_bits {
                return Err(ZstdError::UnexpectedEof);
            }
            bit_pos += nb_bits as usize;
            let full = (bits & ((2 * threshold - 1) as u32)) as i32;
            if full >= threshold { full - max } else { full }
        };

        let count = raw - 1; // 0 -> -1, 1 -> 0, 2 -> +1, ...
        norm_out[norm_len] = count as i16;
        norm_len += 1;
        let abs_count = if count < 0 { -count } else { count };
        remaining -= abs_count;
        if remaining < 1 {
            return Err(ZstdError::FseError("FSE NCount probability sum overflow"));
        }
        previous0 = count == 0;

        while remaining < threshold {
            nb_bits -= 1;
            threshold >>= 1;
        }
    }

    if remaining != 1 {
        return Err(ZstdError::FseError("incomplete FSE NCount table"));
    }

    let bytes_consumed = (bit_pos + 7) >> 3;
    if bytes_consumed > data_len {
        return Err(ZstdError::UnexpectedEof);
    }

    Ok((norm_len, accuracy_log, bytes_consumed))
}

/// Read an FSE distribution table (NCount) from a bitstream per RFC 8878 §4.1.1.
///
/// Returns `(norm_counts, accuracy_log, bytes_consumed)`.
pub fn read_distribution_table(data: &[u8]) -> Result<(Vec<i16>, u8, usize)> {
    let mut norm_buf = [0i16; 256];
    let (len, accuracy_log, consumed) = read_distribution_table_into(data, &mut norm_buf)?;
    Ok((norm_buf[..len].to_vec(), accuracy_log, consumed))
}

/// Serialize an FSE distribution table (NCount) per RFC 8878 §4.1.1 (`FSE_writeNCount`).
pub fn write_distribution_table(norm: &[i16], accuracy_log: u8) -> Result<Vec<u8>> {
    if !(FSE_MIN_TABLELOG..=FSE_MAX_TABLELOG).contains(&accuracy_log) {
        return Err(ZstdError::FseError("accuracy_log out of range"));
    }
    let table_size = 1i32 << accuracy_log;
    let mut out = Vec::with_capacity(norm.len() + 4);
    let mut bit_buf: u64 = (accuracy_log - 5) as u64;
    let mut bit_count: u32 = 4;

    let flush_bytes = |buf: &mut u64, count: &mut u32, out: &mut Vec<u8>| {
        while *count >= 8 {
            out.push(*buf as u8);
            *buf >>= 8;
            *count -= 8;
        }
    };

    let mut remaining = table_size + 1;
    let mut threshold = table_size;
    let mut nb_bits = accuracy_log as u32 + 1;
    let mut idx = 0usize;

    while remaining > 1 && idx < norm.len() {
        let count = norm[idx] as i32;
        idx += 1;

        let max = (2 * threshold - 1) - remaining;
        let val = count + 1; // -1 -> 0, 0 -> 1, +1 -> 2, ...
        if val < 0 || val > remaining {
            return Err(ZstdError::FseError(
                "norm count out of range during NCount write",
            ));
        }

        if val < max {
            bit_buf |= (val as u64) << bit_count;
            bit_count += nb_bits - 1;
        } else if val < threshold {
            bit_buf |= (val as u64) << bit_count;
            bit_count += nb_bits;
        } else {
            bit_buf |= ((val + max) as u64) << bit_count;
            bit_count += nb_bits;
        }
        flush_bytes(&mut bit_buf, &mut bit_count, &mut out);

        let abs_count = if count < 0 { -count } else { count };
        remaining -= abs_count;
        if remaining < 1 {
            return Err(ZstdError::FseError("norm sum exceeded table_size"));
        }

        while remaining < threshold {
            nb_bits -= 1;
            threshold >>= 1;
        }

        if count == 0 && remaining > 1 {
            // Count additional consecutive zeros before next non-zero symbol
            let mut extra_zeros = 0usize;
            while idx < norm.len() && norm[idx] == 0 {
                extra_zeros += 1;
                idx += 1;
            }
            let mut z = extra_zeros;
            while z >= 3 {
                bit_buf |= 3u64 << bit_count;
                bit_count += 2;
                z -= 3;
                flush_bytes(&mut bit_buf, &mut bit_count, &mut out);
            }
            bit_buf |= (z as u64) << bit_count;
            bit_count += 2;
            flush_bytes(&mut bit_buf, &mut bit_count, &mut out);
        }
    }

    if remaining != 1 {
        return Err(ZstdError::FseError("norm sum did not reach table_size"));
    }

    if bit_count > 0 {
        out.push(bit_buf as u8);
    }

    Ok(out)
}

/// A bit-stream reader used during FSE decoding.
///
/// Implements the zstd backward bitstream format: bytes are loaded as a
/// little-endian integer (`byte[0]` at bit 0, `byte[last]` at high bits).
/// The sentinel bit (highest set bit in the stream) is stripped on init.
/// Bits are then read from the HIGH end downward (MSB-first).
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Index of the start of the currently loaded 8-byte window.
    ptr: usize,
    /// 8 bytes loaded as LE u64 from data[ptr..ptr+8].
    bit_container: u64,
    /// Number of bits consumed from the MSB of bit_container.
    bits_consumed: u32,
}

impl<'a> BitReader<'a> {
    /// Create a new bit-reader after validating RFC 8878 backward bitstream framing:
    /// `data` must be non-empty and its final byte must be non-zero (containing the sentinel `'1'` bit).
    pub fn try_new(data: &'a [u8]) -> Result<Self> {
        let Some(&last) = data.last() else {
            return Err(ZstdError::UnexpectedEof);
        };
        if last == 0 {
            return Err(ZstdError::CorruptData(
                "backward bitstream missing sentinel bit in final byte",
            ));
        }
        Ok(Self::new(data))
    }

    /// Create a new bit-reader.  Loads the last ≤8 bytes as a LE u64,
    /// finds the sentinel (highest set bit), and positions the reader
    /// just past it.
    pub fn new(data: &'a [u8]) -> Self {
        let n = data.len();
        if n == 0 {
            return Self {
                data,
                ptr: 0,
                bit_container: 0,
                bits_consumed: 64,
            };
        }

        let (ptr, bit_container) = if n >= 8 {
            let ptr = n - 8;
            (ptr, load_bitreader_window(data, ptr))
        } else {
            (0usize, load_bitreader_window(data, 0))
        };

        // Sentinel = highest set bit.  Consume it and all zero bits above it.
        let bits_consumed = 1 + bit_container.leading_zeros();

        Self {
            data,
            ptr,
            bit_container,
            bits_consumed,
        }
    }

    /// Reload the window: move ptr backward so that sub-byte alignment is
    /// maintained, then re-load 8 bytes as a fresh LE u64.
    #[inline(always)]
    pub fn reload(&mut self) {
        let full_bytes = (self.bits_consumed >> 3) as usize;
        if full_bytes == 0 || self.ptr == 0 {
            return;
        }
        let go_back = full_bytes.min(self.ptr);
        self.ptr -= go_back;
        self.bits_consumed -= (go_back << 3) as u32;
        debug_assert!(self.ptr + 8 <= self.data.len());
        // SAFETY: `self.ptr > 0` before decrementing implies `self.data.len() >= 8` (set in `new`
        // and maintained monotonically downward), so `self.ptr + 8 <= self.data.len()`.
        self.bit_container = unsafe {
            u64::from_le(
                self.data
                    .as_ptr()
                    .add(self.ptr)
                    .cast::<u64>()
                    .read_unaligned(),
            )
        };
    }

    /// Safe fast reload: uses the branchless path when `self.ptr >= 8 && self.bits_consumed < 64`,
    /// otherwise falls back to [`Self::reload`].
    #[inline(always)]
    pub fn reload_fast(&mut self) {
        if self.ptr >= 8 && self.bits_consumed < 64 {
            // SAFETY: Just verified `self.ptr >= 8` and `self.bits_consumed < 64`.
            unsafe { self.reload_fast_unchecked() };
        } else {
            self.reload();
        }
    }

    /// Branchless fast reload without bounds checks.
    ///
    /// # Safety
    /// Caller must ensure `self.ptr >= 8` (which also guarantees `self.ptr + 8 <= self.data.len()`)
    /// and `self.bits_consumed <= 64` (so `full_bytes <= 8 <= self.ptr`).
    #[inline(always)]
    pub(crate) unsafe fn reload_fast_unchecked(&mut self) {
        debug_assert!(self.ptr >= 8 && self.bits_consumed <= 64);
        let full_bytes = (self.bits_consumed >> 3) as usize;
        self.ptr -= full_bytes;
        self.bits_consumed &= 7;
        // SAFETY: Caller guarantees `full_bytes <= 8 <= old_ptr` and `old_ptr + 8 <= data.len()`,
        // so `self.ptr + 8 <= self.data.len()` holds for an unaligned 8-byte read.
        self.bit_container = unsafe {
            u64::from_le(
                self.data
                    .as_ptr()
                    .add(self.ptr)
                    .cast::<u64>()
                    .read_unaligned(),
            )
        };
    }

    /// Current unread byte offset from the start of the bitstream (`>= 8` enables `reload_fast`).
    #[inline(always)]
    pub fn ptr(&self) -> usize {
        self.ptr
    }

    /// Current bit offset within the loaded 8-byte window.
    #[inline(always)]
    pub(crate) fn bits_consumed(&self) -> u32 {
        self.bits_consumed
    }

    /// Current loaded 8-byte little-endian container.
    #[inline(always)]
    pub(crate) fn bit_container(&self) -> u64 {
        self.bit_container
    }

    /// Restore `BitReader` state after a register-resident fast loop (`ptr == 0 || ptr + 8 <= data.len()`).
    #[inline(always)]
    pub(crate) fn set_state(&mut self, ptr: usize, bit_container: u64, bits_consumed: u32) {
        debug_assert!(ptr == 0 || ptr + 8 <= self.data.len());
        self.ptr = ptr;
        self.bit_container = bit_container;
        self.bits_consumed = bits_consumed;
    }

    /// Peek at the next `n` bits (1..=57) from the HIGH end without advancing.
    #[inline(always)]
    pub fn peek_bits(&self, n: u32) -> usize {
        ((self.bit_container.wrapping_shl(self.bits_consumed) >> 1) >> (63 - n)) as usize
    }

    /// Advance the reader by `n` bits without reloading.
    #[inline(always)]
    pub fn skip_bits(&mut self, n: u32) {
        self.bits_consumed += n;
    }

    /// Read `n` bits (0..=57) from the HIGH end (MSB-first) without reloading.
    ///
    /// Caller must ensure `reload()` is called before `bits_consumed + n` exceeds 64.
    #[inline(always)]
    pub fn read_bits_fast(&mut self, n: u32) -> u64 {
        let val = (self.bit_container.wrapping_shl(self.bits_consumed) >> 1) >> (63 - n);
        self.bits_consumed += n;
        val
    }

    /// Read `n` bits from the HIGH end (MSB-first) and reload the window.
    #[inline(always)]
    pub fn read_bits(&mut self, n: u32) -> u64 {
        let val = self.read_bits_fast(n);
        self.reload();
        val
    }

    /// Number of bits still available.
    pub fn bits_left(&self) -> u32 {
        let ptr_bytes = u32::try_from(self.ptr).unwrap_or(u32::MAX);
        64u32
            .saturating_sub(self.bits_consumed)
            .saturating_add(ptr_bytes.saturating_mul(8))
    }

    pub fn is_empty(&self) -> bool {
        self.bits_consumed >= 64 && self.ptr == 0
    }

    /// True if the reader consumed past the start of the bitstream.
    pub fn is_overrun(&self) -> bool {
        self.ptr == 0 && self.bits_consumed > 64
    }
}

#[inline]
fn load_bitreader_window(data: &[u8], ptr: usize) -> u64 {
    let avail = data.len() - ptr;
    if avail >= 8 {
        // SAFETY: `avail = data.len() - ptr >= 8`, so `ptr + 8 <= data.len()` for unaligned read.
        unsafe { u64::from_le(data.as_ptr().add(ptr).cast::<u64>().read_unaligned()) }
    } else {
        let mut bytes = [0u8; 8];
        // SAFETY: `avail < 8`, `ptr + avail == data.len()`, and `bytes` is a distinct stack buffer of size 8.
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr().add(ptr), bytes.as_mut_ptr(), avail);
        }
        u64::from_le_bytes(bytes)
    }
}

/// A bit-stream writer (LSB first, reversed) used during FSE encoding.
pub struct BitWriter {
    buf: Vec<u8>,
    pending: u64,
    pending_bits: u32,
}

impl BitWriter {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            pending: 0,
            pending_bits: 0,
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            pending: 0,
            pending_bits: 0,
        }
    }

    /// Append `n` bits from `val` (LSB first).
    #[inline(always)]
    pub fn write_bits(&mut self, val: u64, n: u32) {
        debug_assert!(n <= 32);
        self.pending |= val << self.pending_bits;
        self.pending_bits += n;
        if self.pending_bits >= 32 {
            self.buf
                .extend_from_slice(&(self.pending as u32).to_le_bytes());
            self.pending >>= 32;
            self.pending_bits -= 32;
        }
    }

    /// Flush remaining bits with a sentinel '1' bit and pad to byte boundary.
    pub fn finish(mut self) -> Vec<u8> {
        // Write sentinel bit
        self.pending |= 1u64 << self.pending_bits;
        self.pending_bits += 1;
        while self.pending_bits > 0 {
            self.buf.push(self.pending as u8);
            self.pending >>= 8;
            self.pending_bits = self.pending_bits.saturating_sub(8);
        }
        self.buf
    }
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bit_writer_reader_roundtrip() {
        // BitWriter accumulates bits LSB-first; BitReader reads MSB-first.
        // So the decoder reads in the reverse order of writes.
        let mut w = BitWriter::new();
        w.write_bits(0b11, 2); // written first → lowest bits → read last
        w.write_bits(0b1101, 4); // written second → middle bits
        w.write_bits(0b101, 3); // written last → highest bits → read first
        let data = w.finish();

        let mut r = BitReader::new(&data);
        assert_eq!(r.read_bits(3), 0b101); // reads highest bits first
        assert_eq!(r.read_bits(4), 0b1101);
        assert_eq!(r.read_bits(2), 0b11); // reads lowest bits last
    }

    #[test]
    fn test_normalize_single_symbol() {
        let counts = vec![100u32];
        let norm = normalize_counts(&counts, 100, 6).unwrap();
        assert_eq!(norm[0], 64);
    }

    #[test]
    fn test_normalize_two_symbols_equal() {
        let counts = vec![50u32, 50];
        let norm = normalize_counts(&counts, 100, 6).unwrap();
        assert_eq!(norm[0] + norm[1], 64);
        assert!(norm[0] > 0 && norm[1] > 0);
    }

    #[test]
    fn test_build_decode_table_basic() {
        let norm = vec![32i16, 32];
        let table = build_decode_table(&norm, 6).unwrap();
        assert_eq!(table.table.len(), 64);
        // Every entry should be symbol 0 or 1
        for entry in &table.table {
            assert!(entry.symbol <= 1);
        }
    }

    #[test]
    fn test_ncount_roundtrip_predefined_and_sparse() {
        use crate::tables::sequences::{
            LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM,
            MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY,
            OFFSET_DEFAULT_NORM,
        };

        let cases: &[(&[i16], u8)] = &[
            (
                &LITERALS_LENGTH_DEFAULT_NORM,
                LITERALS_LENGTH_DEFAULT_ACCURACY,
            ),
            (&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY),
            (&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY),
            (&[10, 0, 0, 0, 0, 0, 12, -1, 0, -1, 8], 5),
            (&[0, 0, 0, 0, 0, 0, 0, 16, 15, -1], 5),
        ];

        for &(norm, al) in cases {
            let encoded = write_distribution_table(norm, al).unwrap();
            let (decoded, dec_al, consumed) = read_distribution_table(&encoded).unwrap();
            assert_eq!(dec_al, al);
            assert_eq!(consumed, encoded.len());
            // Compare trimmed (trailing zeros are implicit)
            let mut trimmed = norm.to_vec();
            while trimmed.last() == Some(&0) {
                trimmed.pop();
            }
            assert_eq!(decoded, trimmed);
        }
    }

    #[test]
    fn test_fse_ctable_decode_roundtrip() {
        let counts = [40u32, 0, 15, 25, 1, 0, 0, 19, 2];
        let total: u32 = counts.iter().sum();
        let norm = normalize_counts(&counts, total, 6).unwrap();
        let ctable = FseCTable::from_norm(&norm, 6).unwrap();
        let dtable = build_decode_table(&norm, 6).unwrap();

        let symbols: Vec<usize> = vec![0, 3, 2, 7, 4, 0, 8, 0, 3, 7, 2, 0, 0, 3];
        let mut writer = BitWriter::new();
        let mut state = ctable.init_state(*symbols.last().unwrap());
        for &sym in symbols[..symbols.len() - 1].iter().rev() {
            ctable.encode_symbol(&mut state, sym, &mut writer);
        }
        ctable.flush_state(state, &mut writer);
        let bytes = writer.finish();

        let mut reader = BitReader::new(&bytes);
        let mut dstate = reader.read_bits(dtable.accuracy_log as u32) as usize;
        let mut decoded = Vec::with_capacity(symbols.len());
        for i in 0..symbols.len() {
            let entry = dtable.table[dstate];
            decoded.push(entry.symbol as usize);
            if i + 1 < symbols.len() {
                let extra = reader.read_bits(entry.num_bits as u32) as usize;
                dstate = entry.base_line as usize + extra;
            }
        }
        assert_eq!(decoded, symbols);
    }

    #[test]
    fn table_builders_reject_alphabets_over_256_symbols() {
        // Symbol 256 would be truncated to 0, whose count is zero.
        let mut norm = vec![0i16; 257];
        norm[256] = 32;
        assert!(build_decode_table(&norm, 5).is_err());
        assert!(FseCTable::from_norm(&norm, 5).is_err());
    }
}
