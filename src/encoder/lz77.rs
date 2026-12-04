//! LZ77 match-finding for zstd compression.
//!
//! Implements Fast/DFast hash tables, NEON/SSE2/SWAR row-based matchers (Greedy/Lazy/Lazy2),
//! binary-tree match finders (BtLazy2), and a dynamic-entropy-priced Optimal DP parser.

use crate::encoder::block::{literal_length_code, match_length_code};
use crate::tables::sequences::{
    LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM, LITERALS_LENGTH_EXTRA,
    MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_EXTRA,
    OFFSET_DEFAULT_ACCURACY, OFFSET_DEFAULT_NORM,
};
use alloc::vec::Vec;

/// A parsed LZ77 match.
#[derive(Debug, Clone, Copy)]
pub struct Match {
    /// Distance from the current position to the start of the match.
    pub offset: usize,
    /// Number of bytes matched.
    pub length: usize,
}

/// The compression algorithm family (mirrors zstd's strategy enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Fast,
    DFast,
    Greedy,
    Lazy,
    Lazy2,
    BtLazy2,
    BtOpt,
    BtUltra,
    BtUltra2,
}

/// Configuration for the LZ77 matcher, mirroring zstd's per-level parameters.
#[derive(Debug, Clone)]
pub struct MatchConfig {
    /// Log2 of the history window size (controls how far back matches can reach).
    pub window_log: usize,
    /// Log2 of the hash-chain / binary-tree table size.
    pub chain_log: usize,
    /// Log2 of the hash table size.
    pub hash_log: usize,
    /// Log2 of the maximum search attempts per position.
    pub search_log: usize,
    /// Minimum match length to emit.
    pub min_match: usize,
    /// Early-accept threshold: matches longer than this skip lazy evaluation (0 = disabled).
    pub target_length: usize,
    /// Algorithm family.
    pub strategy: Strategy,
    /// Maximum match length (zstd maximum is 131_074).
    pub max_match: usize,
}

impl MatchConfig {
    /// Derived: actual search attempt count = 1 << search_log.
    #[inline]
    pub fn search_depth(&self) -> usize {
        1 << self.search_log
    }
}

impl Default for MatchConfig {
    /// Returns level-5 (Greedy) parameters — the first level using the
    /// greedy algorithm that all current code implements.
    fn default() -> Self {
        Self::for_level(5)
    }
}

/// Validate a public compression level (`-5..=-1` or `1..=22`).
#[inline]
pub(crate) fn validate_level(level: i32) -> crate::error::Result<()> {
    if (-5..=-1).contains(&level) || (1..=22).contains(&level) {
        Ok(())
    } else {
        Err(crate::error::ZstdError::InvalidLevel(level))
    }
}

impl MatchConfig {
    /// Create a config tuned for a given compression level (`-5..=-1` or `1..=22`).
    ///
    /// - Negative levels (`-5..=-1`) enable ultra-fast accelerated `Strategy::Fast`
    ///   matching (higher skip step via `target_length`, mirroring `zstd --fast=1..5`).
    /// - Positive levels (`1..=22`) match the reference zstd implementation's `clevels.h`
    ///   table for inputs > 256 KiB. Levels 20–22 use level-19 values.
    pub fn for_level(level: i32) -> Self {
        let level = if level < 0 {
            level.clamp(-5, -1)
        } else {
            level.clamp(1, 22)
        };
        let (window_log, chain_log, hash_log, search_log, min_match, target_length, strategy) =
            match level {
                -5 => (19, 12, 12, 1, 7, 6, Strategy::Fast),
                -4 => (19, 12, 13, 1, 7, 5, Strategy::Fast),
                -3 => (19, 12, 13, 1, 7, 4, Strategy::Fast),
                -2 => (19, 13, 14, 1, 7, 3, Strategy::Fast),
                -1 => (19, 13, 14, 1, 7, 2, Strategy::Fast),
                1 => (19, 13, 14, 1, 7, 0, Strategy::Fast),
                2 => (20, 15, 16, 1, 6, 0, Strategy::Fast),
                3 => (21, 16, 17, 1, 5, 0, Strategy::DFast),
                4 => (21, 18, 18, 1, 5, 0, Strategy::DFast),
                5 => (21, 18, 19, 3, 5, 2, Strategy::Greedy),
                6 => (21, 18, 19, 3, 5, 4, Strategy::Lazy),
                7 => (21, 19, 20, 4, 5, 8, Strategy::Lazy),
                8 => (21, 19, 20, 4, 5, 16, Strategy::Lazy2),
                9 => (22, 20, 21, 4, 5, 16, Strategy::Lazy2),
                10 => (22, 21, 22, 5, 5, 16, Strategy::Lazy2),
                11 => (22, 21, 22, 6, 5, 16, Strategy::Lazy2),
                12 => (22, 22, 23, 6, 5, 32, Strategy::Lazy2),
                13 => (22, 22, 22, 4, 5, 32, Strategy::BtLazy2),
                14 => (22, 22, 23, 5, 5, 32, Strategy::BtLazy2),
                15 => (22, 23, 23, 6, 5, 32, Strategy::BtLazy2),
                16 => (22, 22, 22, 5, 5, 48, Strategy::BtOpt),
                17 => (23, 23, 22, 5, 4, 64, Strategy::BtOpt),
                18 => (23, 23, 22, 6, 3, 64, Strategy::BtUltra),
                // Levels 19-22 all use level-19 values.
                _ => (23, 24, 22, 7, 3, 256, Strategy::BtUltra2),
            };
        Self {
            window_log,
            chain_log,
            hash_log,
            search_log,
            min_match,
            target_length,
            strategy,
            max_match: MAX_MATCH,
        }
    }

    /// Force every field into the range the match finder's `unsafe` code relies on (the fields are
    /// public), and cap the tables at twice the window, like zstd's `ZSTD_adjustCParams`.
    ///
    /// Larger tables cannot hold more useful positions, and streaming rewrites them in full each
    /// time the window slides. The parameters from [`Self::for_level`] are never changed.
    fn sanitized(&self) -> Self {
        let window_log = self.window_log.min(31);
        let max_table_log = (window_log + 1).clamp(MIN_TABLE_LOG, MAX_TABLE_LOG);
        Self {
            window_log,
            chain_log: self.chain_log.clamp(MIN_TABLE_LOG, max_table_log),
            hash_log: self.hash_log.clamp(MIN_TABLE_LOG, max_table_log),
            search_log: self.search_log.min(MAX_TABLE_LOG),
            min_match: self.min_match.clamp(3, 8),
            target_length: self.target_length.min(MAX_MATCH),
            strategy: self.strategy,
            max_match: self.max_match.clamp(8, MAX_MATCH),
        }
    }
}

/// Smallest and largest log2 table sizes, matching zstd's `ZSTD_HASHLOG_MIN` / `ZSTD_HASHLOG_MAX`.
const MIN_TABLE_LOG: usize = 6;
const MAX_TABLE_LOG: usize = 30;
/// Longest match a zstd sequence can encode.
const MAX_MATCH: usize = 131_074;

/// An LZ77 match finder with a hash table and a secondary table.
///
/// Positions stored in the hash table and chain are **absolute** offsets from
/// the start of the frame (not relative to the current block). This allows
/// `MatchFinder` to be reused across multiple blocks within a frame, giving
/// the encoder access to cross-block match history.
///
/// The `chain` array serves different roles depending on the strategy:
/// - **Greedy / Lazy / Lazy2**: hash chain (`chain[pos & chain_mask]` = previous pos).
/// - **DFast**: long-match hash table (indexed by hash value, not position).
/// - **BT\* strategies**: interleaved binary-tree nodes. Node at position `p` uses
///   `chain[2 * (p & chain_mask)]` (left child) and `chain[2 * (p & chain_mask) + 1]`
///   (right child). Allocated at **double** the normal size for these strategies.
///
/// 16-slot cache-colocated row for the NEON/SWAR row-based hash matcher (L5-9).
/// Aligned to 128 bytes (one Apple Silicon cache line) so zero rows straddle cache lines
/// and indexing compiles to `row_idx << 7`.
#[repr(C, align(128))]
#[derive(Clone, Copy, Default)]
struct Row16 {
    tags: [u8; 16],
    entries: [u32; 16],
    head: u32,
}

/// 32-slot cache-colocated row for the NEON/SWAR row-based hash matcher (L10-12).
#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct Row32 {
    tags: [u8; 32],
    entries: [u32; 32],
    head: u32,
}

/// Quarter-bit (`4 * log2(total / count)`) entropy price clamped to `[min_q2, max_q2]`.
#[inline(always)]
fn freq_to_q2(count: u32, total: u64, min_q2: u32, max_q2: u32) -> u32 {
    let f = count.max(1) as u64;
    let scaled = ((total << 4) / f).max(1);
    let log2_floor = scaled.ilog2();
    let base_bits = log2_floor.saturating_sub(4);
    let frac = ((scaled >> log2_floor.saturating_sub(2)) & 0x3) as u32;
    (base_bits * 4 + frac).clamp(min_q2, max_q2)
}

/// Dynamic per-block entropy price tables (in quarter-bits) for Optimal BT parsing.
#[derive(Clone)]
struct OptPrices {
    lit_cost: [u32; 256],
    ll_cost: [u32; 36],
    ml_cost: [u32; 53],
    of_cost: [u32; 32],
    ll_price_lut: [u32; 128],
    ml_price_lut: [u32; 132],
    of_price_lut: [u32; 32],
    has_dynamic_lits: bool,
    has_dynamic_seqs: bool,
}

impl Default for OptPrices {
    fn default() -> Self {
        let mut p = Self {
            lit_cost: [32; 256],
            ll_cost: [16; 36],
            ml_cost: [16; 53],
            of_cost: [16; 32],
            ll_price_lut: [16; 128],
            ml_price_lut: [16; 132],
            of_price_lut: [16; 32],
            has_dynamic_lits: false,
            has_dynamic_seqs: false,
        };
        p.reset();
        p
    }
}

impl OptPrices {
    fn rebuild_luts(&mut self) {
        for ll in 0..128 {
            let code = literal_length_code(ll).map_or(35, |(c, _)| c);
            self.ll_price_lut[ll] = self.ll_cost[code] + (LITERALS_LENGTH_EXTRA[code].1 as u32) * 4;
        }
        for ml in 0..132 {
            let code = match_length_code(ml.max(3)).map_or(52, |(c, _)| c);
            self.ml_price_lut[ml] = self.ml_cost[code] + (MATCH_LENGTH_EXTRA[code].1 as u32) * 4;
        }
        for c in 0..32 {
            self.of_price_lut[c] = self.of_cost[c] + (c as u32) * 4;
        }
    }

    fn reset(&mut self) {
        self.lit_cost.fill(32);
        let ll_total = 1u64 << LITERALS_LENGTH_DEFAULT_ACCURACY;
        for (i, &n) in LITERALS_LENGTH_DEFAULT_NORM.iter().enumerate() {
            self.ll_cost[i] = freq_to_q2(n.unsigned_abs().max(1) as u32, ll_total, 1, 40);
        }
        let ml_total = 1u64 << MATCH_LENGTH_DEFAULT_ACCURACY;
        for (i, &n) in MATCH_LENGTH_DEFAULT_NORM.iter().enumerate() {
            self.ml_cost[i] = freq_to_q2(n.unsigned_abs().max(1) as u32, ml_total, 1, 40);
        }
        let of_total = 1u64 << OFFSET_DEFAULT_ACCURACY;
        for (i, &n) in OFFSET_DEFAULT_NORM.iter().enumerate() {
            self.of_cost[i] = freq_to_q2(n.unsigned_abs().max(1) as u32, of_total, 1, 40);
        }
        for c in &mut self.of_cost[OFFSET_DEFAULT_NORM.len()..] {
            *c = 36;
        }
        self.has_dynamic_lits = false;
        self.has_dynamic_seqs = false;
        self.rebuild_luts();
    }

    fn seed_lits_from_block(&mut self, block_data: &[u8]) {
        let mut freqs = [0u32; 256];
        for &b in block_data {
            freqs[b as usize] += 1;
        }
        let total = block_data.len().max(1) as u64;
        for b in 0..256 {
            self.lit_cost[b] = freq_to_q2(freqs[b], total, 4, 44);
        }
    }

    fn update(
        &mut self,
        literals: &[u8],
        ll_counts: &[u32; 36],
        ml_counts: &[u32; 53],
        of_counts: &[u32; 32],
        num_seqs: usize,
    ) {
        if literals.len() >= 64 {
            let mut freqs = [0u32; 256];
            for &b in literals {
                freqs[b as usize] += 1;
            }
            let total = literals.len() as u64;
            if self.has_dynamic_lits {
                for b in 0..256 {
                    let cur = freq_to_q2(freqs[b], total, 4, 44);
                    self.lit_cost[b] = (self.lit_cost[b] + 3 * cur + 2) >> 2;
                }
            } else {
                for b in 0..256 {
                    self.lit_cost[b] = freq_to_q2(freqs[b], total, 4, 44);
                }
                self.has_dynamic_lits = true;
            }
        }
        if num_seqs >= 32 {
            let total = num_seqs as u64;
            if self.has_dynamic_seqs {
                for i in 0..36 {
                    let cur = freq_to_q2(ll_counts[i], total, 1, 44);
                    self.ll_cost[i] = (self.ll_cost[i] + 3 * cur + 2) >> 2;
                }
                for i in 0..53 {
                    let cur = freq_to_q2(ml_counts[i], total, 1, 44);
                    self.ml_cost[i] = (self.ml_cost[i] + 3 * cur + 2) >> 2;
                }
                for i in 0..32 {
                    let cur = freq_to_q2(of_counts[i], total, 1, 44);
                    self.of_cost[i] = (self.of_cost[i] + 3 * cur + 2) >> 2;
                }
            } else {
                for i in 0..36 {
                    self.ll_cost[i] = freq_to_q2(ll_counts[i], total, 1, 44);
                }
                for i in 0..53 {
                    self.ml_cost[i] = freq_to_q2(ml_counts[i], total, 1, 44);
                }
                for i in 0..32 {
                    self.of_cost[i] = freq_to_q2(of_counts[i], total, 1, 44);
                }
                self.has_dynamic_seqs = true;
            }
            self.rebuild_luts();
        }
    }

    #[inline(always)]
    fn ll_price(&self, ll: usize) -> u32 {
        if ll < 128 {
            // SAFETY: `ll < 128 == self.ll_price_lut.len()`.
            unsafe { *self.ll_price_lut.get_unchecked(ll) }
        } else {
            let code = literal_length_code(ll).map_or(35, |(c, _)| c);
            self.ll_cost[code] + (LITERALS_LENGTH_EXTRA[code].1 as u32) * 4
        }
    }

    #[inline(always)]
    fn ml_price(&self, ml: usize) -> u32 {
        if ml < 132 {
            // SAFETY: `ml < 132 == self.ml_price_lut.len()`.
            unsafe { *self.ml_price_lut.get_unchecked(ml) }
        } else {
            let code = match_length_code(ml).map_or(52, |(c, _)| c);
            self.ml_cost[code] + (MATCH_LENGTH_EXTRA[code].1 as u32) * 4
        }
    }

    #[inline(always)]
    fn of_price(&self, offset: usize, rep_code: u8) -> u32 {
        let of_code = if rep_code != 0 {
            (rep_code != 1) as usize
        } else {
            let off_val = offset + 3;
            ((usize::BITS - 1 - off_val.leading_zeros()) as usize).min(31)
        };
        // SAFETY: `of_code <= 31 < 32 == self.of_price_lut.len()`.
        unsafe { *self.of_price_lut.get_unchecked(of_code) }
    }
}

/// Compact DP node for Optimal BT parsing (28 bytes, cache-friendly).
#[repr(C)]
#[derive(Clone, Copy)]
struct DpNode {
    price: u32,
    len: u32,
    off: u32,
    lits: u32,
    rep: [u32; 3],
}

impl Default for DpNode {
    fn default() -> Self {
        Self {
            price: u32::MAX / 2,
            len: 0,
            off: 0,
            lits: 0,
            rep: [1, 4, 8],
        }
    }
}

/// Reusable scratch buffers for Optimal BT parsing (zero per-block allocations).
#[derive(Default)]
struct OptScratch {
    cand_buf: Vec<Match>,
    dp: Vec<DpNode>,
    path: Vec<(usize, usize, usize)>,
}

/// Minimum match length for long-distance matching (64 bytes, matching zstd `--long`).
const LDM_MIN_MATCH: usize = 64;
const LDM_PRIME: u64 = 0x9E37_79B1_85EB_CA87;
const LDM_PRIME_POW_64: u64 = LDM_PRIME.wrapping_pow(LDM_MIN_MATCH as u32);
const LDM_BUCKET_SIZE: usize = 4;

#[derive(Clone, Copy, Default)]
struct LdmBucket {
    pos_plus_1: [u32; LDM_BUCKET_SIZE],
    tags: [u32; LDM_BUCKET_SIZE],
    next_slot: u8,
}

#[derive(Clone, Copy)]
struct LdmMatch {
    start: usize,
    offset: usize,
    len: usize,
}

/// Sparse rolling-hash long-distance match table (4-way associative, bounded memory).
struct LdmTable {
    buckets: Vec<LdmBucket>,
    bucket_log: usize,
    rate_shift: u32,
    matches: Vec<LdmMatch>,
}

impl LdmTable {
    fn new() -> Self {
        Self {
            buckets: Vec::new(),
            bucket_log: 0,
            rate_shift: 64 - 6,
            matches: Vec::new(),
        }
    }

    fn reset(&mut self, window_log: usize, input_len: usize) {
        let effective_log = if input_len < 4096 {
            12.min(window_log)
        } else if input_len < (1usize << window_log) {
            ((input_len - 1).ilog2() as usize + 1).clamp(12, window_log)
        } else {
            window_log
        };
        let bucket_log = effective_log.saturating_sub(9).clamp(12, 18);
        let num_buckets = 1usize << bucket_log;
        // Sample rate targets ~1-2x load across the full window.
        let hash_rate_log = window_log.saturating_sub(bucket_log + 2).clamp(2, 6);
        self.bucket_log = bucket_log;
        self.rate_shift = 64 - hash_rate_log as u32;
        if self.buckets.len() == num_buckets {
            self.buckets.fill(LdmBucket::default());
        } else {
            self.buckets.clear();
            self.buckets.resize(num_buckets, LdmBucket::default());
        }
        self.matches.clear();
    }

    #[inline(always)]
    fn rolling_init(slice: &[u8]) -> u64 {
        let mut h = 0u64;
        for &b in &slice[..LDM_MIN_MATCH] {
            h = h.wrapping_mul(LDM_PRIME).wrapping_add(b as u64);
        }
        h
    }

    #[inline(always)]
    fn insert(&mut self, hash: u64, pos: usize) {
        let b_idx = (hash.wrapping_mul(PRIME8BYTES) >> (64 - self.bucket_log)) as usize;
        let tag = (hash >> 32) as u32;
        let bucket = &mut self.buckets[b_idx];
        let slot = (bucket.next_slot as usize) & (LDM_BUCKET_SIZE - 1);
        bucket.pos_plus_1[slot] = (pos + 1) as u32;
        bucket.tags[slot] = tag;
        bucket.next_slot = bucket.next_slot.wrapping_add(1);
    }

    fn load_prefix(&mut self, full_data: &[u8], start_p: usize, dict_len: usize) {
        let limit = dict_len.min(full_data.len());
        if limit < start_p + LDM_MIN_MATCH {
            return;
        }
        let end_pos = limit - LDM_MIN_MATCH;
        let mut pos = start_p;
        let mut h = Self::rolling_init(&full_data[pos..pos + LDM_MIN_MATCH]);
        loop {
            if (h.wrapping_mul(LDM_PRIME) >> self.rate_shift) == 0 {
                self.insert(h, pos);
            }
            if pos >= end_pos {
                break;
            }
            let out_b = full_data[pos] as u64;
            let in_b = full_data[pos + LDM_MIN_MATCH] as u64;
            h = h
                .wrapping_mul(LDM_PRIME)
                .wrapping_sub(out_b.wrapping_mul(LDM_PRIME_POW_64))
                .wrapping_add(in_b);
            pos += 1;
        }
    }

    fn shift_positions(&mut self, shift: usize) {
        let shift32 = u32::try_from(shift).unwrap_or(u32::MAX);
        for bucket in &mut self.buckets {
            for p in &mut bucket.pos_plus_1 {
                *p = p.saturating_sub(shift32);
            }
        }
    }

    /// Scan `full_data[start..end]` with an O(1) rolling hash, indexing sparse anchors and
    /// collecting non-overlapping long matches (`len >= LDM_MIN_MATCH`) into `self.matches`.
    fn find_block_matches(
        &mut self,
        full_data: &[u8],
        start: usize,
        end: usize,
        window_size: usize,
        max_match: usize,
    ) {
        self.matches.clear();
        if end < start + LDM_MIN_MATCH {
            return;
        }
        let data = &full_data[..end];
        let end_pos = end - LDM_MIN_MATCH;
        let bucket_shift = (64 - self.bucket_log) as u32;
        let rate_shift = self.rate_shift;

        let mut pos = start;
        let mut min_next_start = start;
        let mut h = Self::rolling_init(&data[pos..pos + LDM_MIN_MATCH]);

        loop {
            if (h.wrapping_mul(LDM_PRIME) >> rate_shift) == 0 {
                let b_idx = (h.wrapping_mul(PRIME8BYTES) >> bucket_shift) as usize;
                let tag = (h >> 32) as u32;
                let min_pos = pos.saturating_sub(window_size);

                // Probe 4-way bucket for longest valid match.
                let mut best_start = 0usize;
                let mut best_offset = 0usize;
                let mut best_len = 0usize;
                let head_u64 = load_u64(data, pos);
                let bucket = self.buckets[b_idx];
                for s in 0..LDM_BUCKET_SIZE {
                    let prev = bucket.pos_plus_1[s];
                    if prev == 0 || bucket.tags[s] != tag {
                        continue;
                    }
                    let cand = (prev - 1) as usize;
                    if cand < min_pos || cand >= pos || load_u64(data, cand) != head_u64 {
                        continue;
                    }
                    let mut m_pos = pos;
                    let mut m_cand = cand;
                    while m_pos > min_next_start
                        && m_cand > 0
                        && (pos - m_pos) + LDM_MIN_MATCH < max_match
                        && data[m_pos - 1] == data[m_cand - 1]
                    {
                        m_pos -= 1;
                        m_cand -= 1;
                    }
                    let max_len = (end - m_pos).min(max_match);
                    let len = match_length(data, m_cand, m_pos, max_len);
                    if len >= LDM_MIN_MATCH && len > best_len {
                        best_start = m_pos;
                        best_offset = m_pos - m_cand;
                        best_len = len;
                    }
                }

                // Always insert current anchor into the bucket (round-robin replacement).
                let slot = (self.buckets[b_idx].next_slot as usize) & (LDM_BUCKET_SIZE - 1);
                self.buckets[b_idx].pos_plus_1[slot] = (pos + 1) as u32;
                self.buckets[b_idx].tags[slot] = tag;
                self.buckets[b_idx].next_slot = self.buckets[b_idx].next_slot.wrapping_add(1);

                if best_len >= LDM_MIN_MATCH {
                    self.matches.push(LdmMatch {
                        start: best_start,
                        offset: best_offset,
                        len: best_len,
                    });
                    min_next_start = best_start + best_len;
                    if min_next_start > end_pos {
                        break;
                    }
                    pos = min_next_start;
                    h = Self::rolling_init(&data[pos..pos + LDM_MIN_MATCH]);
                    continue;
                }
            }

            if pos >= end_pos {
                break;
            }
            let out_b = data[pos] as u64;
            let in_b = data[pos + LDM_MIN_MATCH] as u64;
            h = h
                .wrapping_mul(LDM_PRIME)
                .wrapping_sub(out_b.wrapping_mul(LDM_PRIME_POW_64))
                .wrapping_add(in_b);
            pos += 1;
        }
    }
}

pub struct MatchFinder {
    cfg: MatchConfig,
    /// Hash table: most-recent absolute position (Fast/DFast/BT).
    hash_table: Vec<u32>,
    /// Secondary table (DFast long hash / BT interleaved nodes).
    chain: Vec<u32>,
    /// Packed 16-slot rows for Greedy/Lazy/Lazy2 (`search_log <= 4`).
    rows16: Vec<Row16>,
    /// Packed 32-slot rows for Lazy2 (`search_log >= 5`).
    rows32: Vec<Row32>,
    /// Log2 of number of rows for row-based matcher.
    row_log: usize,
    /// Log2 of row width (`4` => 16 slots/row, `5` => 32 slots/row).
    row_width_log: usize,
    /// `(1 << cfg.chain_log) - 1` — mask for the node/slot index.
    chain_mask: usize,
    /// `1 << cfg.window_log` — maximum match offset allowed.
    window_size: usize,
    /// Deferred DUBT watermark: next absolute position not yet linked into `hash_table`.
    next_to_update: usize,
    /// Dynamic per-block entropy prices for Optimal BT parsing.
    opt_prices: OptPrices,
    /// Reused Optimal BT DP scratch buffers.
    opt_scratch: OptScratch,
    /// Optional long-distance match table (lazily allocated when LDM is enabled).
    ldm: Option<LdmTable>,
    /// Whether LDM is enabled for the active frame.
    ldm_enabled: bool,
    /// Bytes compared by binary-tree searches, so tests can check that they stay linear.
    #[cfg(test)]
    bt_bytes_compared: usize,
}

const BT_EMPTY: u32 = u32::MAX;
const DUBT_UNSORTED_MARK: u32 = u32::MAX - 1;

const HASH_PRIME: u64 = 0x9E3779B1_9E3779B1;
const PRIME5BYTES: u64 = 889_523_592_379;
const PRIME6BYTES: u64 = 227_718_039_650_203;
const PRIME7BYTES: u64 = 58_295_818_150_454_627;
const PRIME8BYTES: u64 = 0xCF1B_BCDC_B7A5_6463;
/// Reference zstd fast/dfast skip strength: step = 1 + ((pos - anchor) >> 6).
const FAST_SEARCH_STRENGTH: usize = 6;

impl MatchFinder {
    /// The maximum match offset this finder allows (= `1 << cfg.window_log`).
    pub fn window_size(&self) -> usize {
        self.window_size
    }

    /// Create a new `MatchFinder` sized according to `cfg`.
    pub fn new(cfg: &MatchConfig) -> Self {
        Self::new_for_size(cfg, usize::MAX)
    }

    /// Create a new `MatchFinder` sized according to `cfg`, clamping table allocations for
    /// small inputs (`< 256 KiB`) to avoid allocating multi-megabyte tables unnecessarily.
    pub fn new_for_size(cfg: &MatchConfig, input_len: usize) -> Self {
        let mut finder = Self {
            cfg: cfg.clone(),
            hash_table: Vec::new(),
            chain: Vec::new(),
            rows16: Vec::new(),
            rows32: Vec::new(),
            row_log: 0,
            row_width_log: 4,
            chain_mask: 0,
            window_size: 0,
            next_to_update: 0,
            opt_prices: OptPrices::default(),
            opt_scratch: OptScratch::default(),
            ldm: None,
            ldm_enabled: false,
            #[cfg(test)]
            bt_bytes_compared: 0,
        };
        finder.reset_for_size(cfg, input_len);
        finder
    }

    /// Enable or disable long-distance matching for the current frame.
    ///
    /// Must be called after [`Self::reset_for_size`] and before [`Self::load_dict_prefix`]
    /// or block parsing.
    pub fn set_ldm(&mut self, enabled: bool, input_len: usize) {
        if !enabled || input_len < LDM_MIN_MATCH {
            self.ldm_enabled = false;
            return;
        }
        self.ldm_enabled = true;
        let ldm = self.ldm.get_or_insert_with(LdmTable::new);
        ldm.reset(self.cfg.window_log, input_len);
    }

    /// Returns true if this finder uses dynamic per-block Optimal BT pricing.
    #[inline]
    pub fn uses_optimal_prices(&self) -> bool {
        matches!(
            self.cfg.strategy,
            Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2
        )
    }

    /// Update dynamic per-block entropy prices from the just-encoded block's literals & sequences.
    pub fn update_opt_prices(
        &mut self,
        literals: &[u8],
        ll_counts: &[u32; 36],
        ml_counts: &[u32; 53],
        of_counts: &[u32; 32],
        num_seqs: usize,
    ) {
        self.opt_prices
            .update(literals, ll_counts, ml_counts, of_counts, num_seqs);
    }

    /// Reset and reconfigure this `MatchFinder` for a new frame, reusing its heap allocations.
    pub fn reset(&mut self, cfg: &MatchConfig) {
        self.reset_for_size(cfg, usize::MAX);
    }

    /// Reset and reconfigure this `MatchFinder`, optionally clamping hash/chain sizes for
    /// small inputs (`< 256 KiB`) to avoid zero-filling multi-megabyte tables for tiny files.
    pub fn reset_for_size(&mut self, cfg: &MatchConfig, input_len: usize) {
        let mut effective = cfg.sanitized();
        if input_len < (1 << 18) {
            let size_log = if input_len <= 1 {
                12
            } else {
                ((input_len - 1).ilog2() as usize + 2).clamp(12, 18)
            };
            effective.hash_log = effective.hash_log.min(size_log);
            effective.chain_log = effective.chain_log.min(size_log);
        }

        self.cfg = effective.clone();
        self.window_size = 1usize << effective.window_log;
        self.next_to_update = 0;
        self.ldm_enabled = false;
        if matches!(
            effective.strategy,
            Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2
        ) {
            self.opt_prices.reset();
        }

        if matches!(
            effective.strategy,
            Strategy::Greedy | Strategy::Lazy | Strategy::Lazy2
        ) {
            // Row-based SWAR/NEON hash matcher: 16 slots/row (L5-9) or 32 slots/row (L10-12).
            let row_width_log = if effective.search_log >= 5 { 5 } else { 4 };
            let row_log = effective.hash_log.saturating_sub(row_width_log).max(8);
            let num_rows = 1usize << row_log;

            self.row_log = row_log;
            self.row_width_log = row_width_log;
            self.chain_mask = 0;

            // Only `tags` (0 = empty) and `head` need zeroing — `entries` are guarded by tags.
            if row_width_log == 4 {
                if self.rows16.len() < num_rows {
                    self.rows16.resize(num_rows, Row16::default());
                }
                for row in &mut self.rows16[..num_rows] {
                    row.tags = [0; 16];
                    row.head = 0;
                }
            } else {
                if self.rows32.len() < num_rows {
                    self.rows32.resize(num_rows, Row32::default());
                }
                for row in &mut self.rows32[..num_rows] {
                    row.tags = [0; 32];
                    row.head = 0;
                }
            }
            return;
        }

        let table_size = 1usize << effective.hash_log;
        let chain_slots = 1usize << effective.chain_log;
        let chain_size = match effective.strategy {
            Strategy::Fast => 0,
            Strategy::BtLazy2 | Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2 => {
                2 * chain_slots
            }
            _ => chain_slots,
        };
        let empty_sentinel = match effective.strategy {
            Strategy::Fast | Strategy::DFast => 0u32,
            _ => u32::MAX,
        };

        self.chain_mask = chain_slots - 1;

        if self.hash_table.len() == table_size {
            self.hash_table.fill(empty_sentinel);
        } else {
            self.hash_table.clear();
            self.hash_table.resize(table_size, empty_sentinel);
        }

        if chain_size > 0 {
            if self.chain.len() == chain_size {
                self.chain.fill(empty_sentinel);
            } else {
                self.chain.clear();
                self.chain.resize(chain_size, empty_sentinel);
            }
        }
    }

    /// Pre-populate match-finder tables with dictionary prefix history `full_data[..dict_len]`.
    ///
    /// Must be called after [`Self::reset_for_size`] and before parsing blocks starting at
    /// `pos = dict_len` in `full_data`.
    pub fn load_dict_prefix(&mut self, full_data: &[u8], dict_len: usize) {
        self.load_prefix(full_data, dict_len, self.window_size);
    }

    /// Like [`Self::load_dict_prefix`], but load only the last `match_history` bytes of the
    /// prefix into the regular match tables. Long-distance matching still gets the whole window.
    ///
    /// Matches can then only reach back `match_history` bytes into the prefix, except
    /// long-distance and repeat-offset matches.
    pub fn load_prefix(&mut self, full_data: &[u8], dict_len: usize, match_history: usize) {
        let dict_len = dict_len.min(full_data.len());
        if self.ldm_enabled
            && let Some(ldm) = &mut self.ldm
        {
            ldm.load_prefix(
                full_data,
                dict_len.saturating_sub(self.window_size),
                dict_len,
            );
        }
        let start_p = dict_len.saturating_sub(self.window_size.min(match_history));
        if dict_len < 4 || start_p >= dict_len {
            self.next_to_update = dict_len;
            return;
        }
        match self.cfg.strategy {
            Strategy::Fast => {
                let limit = dict_len.min(full_data.len().saturating_sub(8));
                let shift = (64 - self.cfg.hash_log) as u32;
                let min_match = self.cfg.min_match;
                for p in start_p..limit {
                    let word = load_u64(full_data, p);
                    let h = match min_match {
                        7 => hash_mml_const::<7>(word, shift),
                        6 => hash_mml_const::<6>(word, shift),
                        5 => hash_mml_const::<5>(word, shift),
                        _ => hash_mml_const::<4>(word, shift),
                    };
                    self.hash_table[h] = (p + 1) as u32;
                }
            }
            Strategy::DFast => {
                let limit = dict_len.min(full_data.len().saturating_sub(8));
                let short_shift = (64 - self.cfg.hash_log) as u32;
                let long_shift = (64 - self.cfg.chain_log) as u32;
                let min_match = self.cfg.min_match;
                for p in start_p..limit {
                    let word = load_u64(full_data, p);
                    let h_short = if min_match == 5 {
                        hash_mml_const::<5>(word, short_shift)
                    } else {
                        hash_mml_const::<4>(word, short_shift)
                    };
                    let h_long = (word.wrapping_mul(PRIME8BYTES) >> long_shift) as usize;
                    self.hash_table[h_short] = (p + 1) as u32;
                    self.chain[h_long] = (p + 1) as u32;
                }
            }
            Strategy::Greedy | Strategy::Lazy | Strategy::Lazy2 => {
                let limit = dict_len.min(full_data.len().saturating_sub(4));
                for p in start_p..limit {
                    self.row_insert(full_data, p);
                }
            }
            Strategy::BtLazy2 | Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2 => {
                self.next_to_update = start_p;
                self.dubt_update(full_data, dict_len);
            }
        }
    }

    /// Shift all stored match-finder positions down by `shift` bytes after compacting a
    /// streaming encoder's sliding history buffer (`history.copy_within(shift.., 0)`).
    ///
    /// Entries referring to bytes older than `shift` are invalidated cleanly; entries within
    /// the retained window remain valid for cross-block matches.
    pub fn shift_positions(&mut self, shift: usize) {
        if shift == 0 {
            return;
        }
        let shift32 = u32::try_from(shift).unwrap_or(u32::MAX);
        match self.cfg.strategy {
            Strategy::Fast => {
                for slot in &mut self.hash_table {
                    *slot = slot.saturating_sub(shift32);
                }
            }
            Strategy::DFast => {
                for slot in &mut self.hash_table {
                    *slot = slot.saturating_sub(shift32);
                }
                for slot in &mut self.chain {
                    *slot = slot.saturating_sub(shift32);
                }
            }
            Strategy::Greedy | Strategy::Lazy | Strategy::Lazy2 => {
                let num_rows = 1usize << self.row_log;
                if self.row_width_log == 4 {
                    for row in &mut self.rows16[..num_rows] {
                        for i in 0..16 {
                            if row.tags[i] != 0 {
                                if row.entries[i] >= shift32 {
                                    row.entries[i] -= shift32;
                                } else {
                                    row.tags[i] = 0;
                                }
                            }
                        }
                    }
                } else {
                    for row in &mut self.rows32[..num_rows] {
                        for i in 0..32 {
                            if row.tags[i] != 0 {
                                if row.entries[i] >= shift32 {
                                    row.entries[i] -= shift32;
                                } else {
                                    row.tags[i] = 0;
                                }
                            }
                        }
                    }
                }
            }
            Strategy::BtLazy2 | Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2 => {
                // Binary-tree chain slots are indexed by `pos & chain_mask`, so an arbitrary
                // shift invalidates slot alignment. Clearing hash/chain and resetting
                // `next_to_update = 0` lets `dubt_update` lazily re-index the retained window
                // on the next block in O(1)/byte while keeping learned `opt_prices`.
                self.hash_table.fill(BT_EMPTY);
                self.chain.fill(BT_EMPTY);
                self.next_to_update = 0;
            }
        }
        if self.ldm_enabled
            && let Some(ldm) = &mut self.ldm
        {
            ldm.shift_positions(shift);
        }
    }

    #[inline]
    fn hash4_value(&self, bytes: u32) -> usize {
        let h = (bytes as u64).wrapping_mul(HASH_PRIME);
        (h >> (64 - self.cfg.hash_log)) as usize
    }

    /// Hash `min_match` bytes (4..=8) from a preloaded 8-byte word into `hash_log` bits.
    #[inline]
    fn hash_mml_word(&self, word: u64) -> usize {
        let shift = 64 - self.cfg.hash_log;
        match self.cfg.min_match {
            0..=4 => ((word as u32 as u64).wrapping_mul(HASH_PRIME) >> shift) as usize,
            5 => (((word << 24).wrapping_mul(PRIME5BYTES)) >> shift) as usize,
            6 => (((word << 16).wrapping_mul(PRIME6BYTES)) >> shift) as usize,
            7 => (((word << 8).wrapping_mul(PRIME7BYTES)) >> shift) as usize,
            _ => (word.wrapping_mul(PRIME8BYTES) >> shift) as usize,
        }
    }

    /// Hash `min_match` bytes starting at `pos` (falls back to 4-byte hash near end of slice).
    #[inline(always)]
    fn hash_mml(&self, data: &[u8], pos: usize) -> usize {
        if pos + 8 <= data.len() {
            let word = load_u64(data, pos);
            let shift = 64 - self.cfg.hash_log;
            match self.cfg.min_match {
                5 => (((word << 24).wrapping_mul(PRIME5BYTES)) >> shift) as usize,
                0..=4 => ((word as u32 as u64).wrapping_mul(HASH_PRIME) >> shift) as usize,
                6 => (((word << 16).wrapping_mul(PRIME6BYTES)) >> shift) as usize,
                7 => (((word << 8).wrapping_mul(PRIME7BYTES)) >> shift) as usize,
                _ => (word.wrapping_mul(PRIME8BYTES) >> shift) as usize,
            }
        } else {
            self.hash4_value(load_u32(data, pos))
        }
    }

    #[inline]
    fn hash8_value(&self, bytes: u64) -> usize {
        (bytes.wrapping_mul(PRIME8BYTES) >> (64 - self.cfg.chain_log)) as usize
    }

    /// Fast strategy: single hash-table lookup + insert using `min_match`-byte hashing.
    ///
    /// Returns a match if `length >= cfg.min_match`; always updates `hash_table`.
    #[allow(dead_code)]
    fn lookup_fast(&mut self, data: &[u8], pos: usize) -> Option<Match> {
        let h = self.hash_mml(data, pos);
        let prev = self.hash_table[h];
        self.hash_table[h] = (pos + 1) as u32;
        let min_idx = pos.saturating_sub(self.window_size) as u32;
        if prev <= min_idx || prev > pos as u32 {
            return None;
        }
        let cand = (prev - 1) as usize;
        if load_u32(data, cand) != load_u32(data, pos) {
            return None;
        }
        let max_len = (data.len() - pos).min(self.cfg.max_match);
        let len = match_length(data, cand, pos, max_len);
        if len >= self.cfg.min_match {
            Some(Match {
                offset: pos - cand,
                length: len,
            })
        } else {
            None
        }
    }

    /// Double-fast strategy: tries the long (8-byte) hash table first, then the
    /// short (`min_match`-byte) table. Both tables are always updated.
    ///
    /// The `chain` array is repurposed as the long hash table (indexed by hash value,
    /// not position). This is exclusive with the chain usage in Greedy/Lazy modes.
    #[allow(dead_code)]
    fn lookup_dfast(&mut self, data: &[u8], pos: usize) -> Option<Match> {
        let needle4 = load_u32(data, pos);
        let h_short = self.hash_mml(data, pos);
        let min_idx = pos.saturating_sub(self.window_size) as u32;

        // Try the long (8-byte) hash table first.
        if pos + 8 <= data.len() {
            let needle8 = load_u64(data, pos);
            let h_long = self.hash8_value(needle8);
            let prev_long = self.chain[h_long];
            self.chain[h_long] = (pos + 1) as u32;
            if prev_long > min_idx && prev_long <= pos as u32 {
                let cand = (prev_long - 1) as usize;
                if load_u32(data, cand) == needle4 {
                    let max_len = (data.len() - pos).min(self.cfg.max_match);
                    let len = match_length(data, cand, pos, max_len);
                    if len >= self.cfg.min_match {
                        // Keep the short table fresh for later short-match probes.
                        self.hash_table[h_short] = (pos + 1) as u32;
                        return Some(Match {
                            offset: pos - cand,
                            length: len,
                        });
                    }
                }
            }
        }

        // Fall back to short hash table.
        let prev = self.hash_table[h_short];
        self.hash_table[h_short] = (pos + 1) as u32;
        if prev <= min_idx || prev > pos as u32 {
            return None;
        }
        let cand = (prev - 1) as usize;
        if load_u32(data, cand) != needle4 {
            return None;
        }
        let max_len = (data.len() - pos).min(self.cfg.max_match);
        let len = match_length(data, cand, pos, max_len);
        if len >= self.cfg.min_match {
            Some(Match {
                offset: pos - cand,
                length: len,
            })
        } else {
            None
        }
    }

    /// Deferred DUBT update (`ZSTD_updateDUBT`): link every skipped position in
    /// `[self.next_to_update .. target_pos)` into `hash_table` as an unsorted node in O(1)/byte.
    ///
    /// No byte comparisons or tree traversals happen here; buckets are lazily sorted only
    /// when later probed by `bt_find_insert_bounded` or `bt_get_all_matches`.
    #[inline]
    fn dubt_update(&mut self, full_data: &[u8], target_pos: usize) {
        let mut idx = self.next_to_update;
        if idx >= target_pos {
            return;
        }
        let limit = target_pos.min(full_data.len().saturating_sub(4));
        if idx < limit {
            let fast_limit = limit.min(full_data.len().saturating_sub(8));
            let shift = 64 - self.cfg.hash_log;
            let mask = self.chain_mask;
            let ht = self.hash_table.as_mut_ptr();
            let ch = self.chain.as_mut_ptr();
            let data_ptr = full_data.as_ptr();

            match self.cfg.min_match {
                5 => {
                    while idx < fast_limit {
                        // SAFETY: `idx < fast_limit <= full_data.len() - 8`, so 8 bytes are readable.
                        let word = unsafe {
                            u64::from_le(data_ptr.add(idx).cast::<u64>().read_unaligned())
                        };
                        let h = ((word << 24).wrapping_mul(PRIME5BYTES) >> shift) as usize;
                        let slot = (idx & mask) << 1;
                        // SAFETY: `h < (1 << hash_log) == hash_table.len()` and
                        // `slot + 1 <= 2 * chain_mask + 1 < chain.len()` (BT strategies allocate `2 * chain_slots`).
                        unsafe {
                            let prev = *ht.add(h);
                            *ht.add(h) = idx as u32;
                            *ch.add(slot) = prev;
                            *ch.add(slot + 1) = DUBT_UNSORTED_MARK;
                        }
                        idx += 1;
                    }
                }
                0..=4 => {
                    while idx < fast_limit {
                        // SAFETY: `idx < fast_limit <= full_data.len() - 8`, so 4 bytes are readable.
                        let bytes = unsafe {
                            u32::from_le(data_ptr.add(idx).cast::<u32>().read_unaligned())
                        };
                        let h = ((bytes as u64).wrapping_mul(HASH_PRIME) >> shift) as usize;
                        let slot = (idx & mask) << 1;
                        // SAFETY: `h < hash_table.len()` and `slot + 1 < chain.len()`.
                        unsafe {
                            let prev = *ht.add(h);
                            *ht.add(h) = idx as u32;
                            *ch.add(slot) = prev;
                            *ch.add(slot + 1) = DUBT_UNSORTED_MARK;
                        }
                        idx += 1;
                    }
                }
                _ => {
                    while idx < fast_limit {
                        // SAFETY: `idx < fast_limit <= full_data.len() - 8`, so 8 bytes are readable.
                        let word = unsafe {
                            u64::from_le(data_ptr.add(idx).cast::<u64>().read_unaligned())
                        };
                        let h = self.hash_mml_word(word);
                        let slot = (idx & mask) << 1;
                        // SAFETY: `h < hash_table.len()` and `slot + 1 < chain.len()`.
                        unsafe {
                            let prev = *ht.add(h);
                            *ht.add(h) = idx as u32;
                            *ch.add(slot) = prev;
                            *ch.add(slot + 1) = DUBT_UNSORTED_MARK;
                        }
                        idx += 1;
                    }
                }
            }

            while idx < limit {
                let h = self.hash_mml(full_data, idx);
                let slot = (idx & mask) << 1;
                // SAFETY: `h < hash_table.len()` and `slot + 1 < chain.len()`.
                unsafe {
                    let prev = *ht.add(h);
                    *ht.add(h) = idx as u32;
                    *ch.add(slot) = prev;
                    *ch.add(slot + 1) = DUBT_UNSORTED_MARK;
                }
                idx += 1;
            }
        }
        self.next_to_update = target_pos;
    }

    /// Insert a single unsorted position `u` into an already-sorted BT rooted at `tree_root`.
    #[inline]
    fn dubt_insert_sorted(
        &mut self,
        full_data: &[u8],
        u: usize,
        tree_root: u32,
        min_valid_pos: usize,
        max_searches: usize,
    ) {
        let mask = self.chain_mask;
        let cmp_limit = (full_data.len() - u).min(self.cfg.target_length.max(128));
        let ch = self.chain.as_mut_ptr();
        let data_ptr = full_data.as_ptr();

        let u_slot = (u & mask) << 1;
        let mut smaller_write = u_slot;
        let mut larger_write = u_slot + 1;
        let mut match_len_smaller = 0usize;
        let mut match_len_larger = 0usize;
        let mut match_idx = tree_root;
        let mut searches = max_searches;

        while searches > 0 && match_idx != BT_EMPTY {
            searches -= 1;
            let cand = match_idx as usize;
            if cand >= u || cand < min_valid_pos {
                break;
            }
            let cand_slot = (cand & mask) << 1;
            let start_common = match_len_smaller.min(match_len_larger);
            let common = match_length_from(full_data, cand, u, start_common, cmp_limit);
            if common >= cmp_limit {
                // No differing byte is known yet, so the order of `cand` and `u` is undecided.
                // Guessing it would leave the tree unsorted once a streaming encoder buffers more
                // input, and later searches would then skip bytes that differ. Drop the subtree.
                break;
            }
            // SAFETY: `common < cmp_limit <= full_data.len() - u` and `cand < u`,
            // so both `cand + common` and `u + common` are `< full_data.len()`.
            let go_left = unsafe { *data_ptr.add(cand + common) >= *data_ptr.add(u + common) };
            if go_left {
                // SAFETY: `larger_write` and `cand_slot` are `< chain.len()`.
                unsafe {
                    *ch.add(larger_write) = match_idx;
                    larger_write = cand_slot;
                    match_len_larger = common;
                    match_idx = *ch.add(cand_slot);
                }
            } else {
                // SAFETY: `smaller_write` and `cand_slot + 1` are `< chain.len()`.
                unsafe {
                    *ch.add(smaller_write) = match_idx;
                    smaller_write = cand_slot + 1;
                    match_len_smaller = common;
                    match_idx = *ch.add(cand_slot + 1);
                }
            }
        }

        // SAFETY: `smaller_write` and `larger_write` are `< chain.len()`.
        unsafe {
            *ch.add(smaller_write) = BT_EMPTY;
            *ch.add(larger_write) = BT_EMPTY;
        }
    }

    /// Lazily sort the unsorted prefix of a DUBT hash bucket rooted at `root` (called only when
    /// `root` is marked `DUBT_UNSORTED_MARK`). After returning, `root` is a valid sorted BT root.
    #[inline(never)]
    fn dubt_sort_bucket(&mut self, full_data: &[u8], pos: usize, root: u32, min_valid_pos: usize) {
        let mask = self.chain_mask;
        let cap = self.cfg.search_depth().min(128);
        let mut unsorted = [0u32; 128];
        let mut count = 0usize;
        let mut cur = root;
        let mut prev_pos = pos;
        let mut sorted_root = BT_EMPTY;
        let ch = self.chain.as_ptr();

        while cur != BT_EMPTY {
            let c = cur as usize;
            if c >= prev_pos || c < min_valid_pos {
                sorted_root = BT_EMPTY;
                break;
            }
            let c_slot = (c & mask) << 1;
            // SAFETY: `c_slot + 1 <= 2 * chain_mask + 1 < chain.len()`.
            let right = unsafe { *ch.add(c_slot + 1) };
            if right != DUBT_UNSORTED_MARK {
                sorted_root = cur;
                break;
            }
            if count < cap {
                unsorted[count] = cur;
                count += 1;
                prev_pos = c;
                // SAFETY: `c_slot < chain.len()`.
                cur = unsafe { *ch.add(c_slot) };
            } else {
                sorted_root = BT_EMPTY;
                break;
            }
        }

        let insert_depth = self.cfg.search_depth().min(16);
        let mut tree_root = sorted_root;
        for j in (0..count).rev() {
            let u_u32 = unsorted[j];
            let u = u_u32 as usize;
            if tree_root == BT_EMPTY {
                let u_slot = (u & mask) << 1;
                // SAFETY: `u_slot + 1 < chain.len()`.
                unsafe {
                    let ch_mut = self.chain.as_mut_ptr();
                    *ch_mut.add(u_slot) = BT_EMPTY;
                    *ch_mut.add(u_slot + 1) = BT_EMPTY;
                }
            } else {
                self.dubt_insert_sorted(full_data, u, tree_root, min_valid_pos, insert_depth);
            }
            tree_root = u_u32;
        }
    }

    /// Binary-tree match finder: insert `pos` into the DUBT and return the longest match.
    ///
    /// Uses tracked left/right common-prefix bounds (`match_len_smaller`, `match_len_larger`)
    /// so repeated prefix bytes are never re-compared during tree descent.
    #[allow(dead_code)]
    fn bt_find_insert(&mut self, data: &[u8], pos: usize) -> Option<Match> {
        self.bt_find_insert_bounded(data, data.len(), pos)
    }

    fn bt_find_insert_bounded(
        &mut self,
        full_data: &[u8],
        block_end: usize,
        pos: usize,
    ) -> Option<Match> {
        if pos + 4 > block_end {
            return None;
        }

        if self.next_to_update < pos {
            self.dubt_update(full_data, pos);
        }
        if self.next_to_update <= pos {
            self.next_to_update = pos + 1;
        }

        let h = self.hash_mml(full_data, pos);
        // SAFETY: `hash_mml` shifts a `u64` right by `64 - hash_log`, so `h < hash_table.len()`.
        let root = unsafe { *self.hash_table.get_unchecked(h) };
        unsafe { *self.hash_table.get_unchecked_mut(h) = pos as u32 };

        let max_offset = self.window_size.min(self.chain_mask);
        let min_valid_pos = pos.saturating_sub(max_offset);
        let mask = self.chain_mask;
        let pos_slot = (pos & mask) << 1;

        if root == BT_EMPTY || (root as usize) >= pos || (root as usize) < min_valid_pos {
            // SAFETY: `pos_slot + 1 <= 2 * chain_mask + 1 < chain.len()`.
            unsafe {
                let ch = self.chain.as_mut_ptr();
                *ch.add(pos_slot) = BT_EMPTY;
                *ch.add(pos_slot + 1) = BT_EMPTY;
            }
            return None;
        }

        let root_slot = ((root as usize) & mask) << 1;
        // SAFETY: `root_slot + 1 < chain.len()`.
        if unsafe { *self.chain.get_unchecked(root_slot + 1) } == DUBT_UNSORTED_MARK {
            self.dubt_sort_bucket(full_data, pos, root, min_valid_pos);
        }

        // Compare only up to the end of the block: more cannot lengthen the match, and on repetitive
        // input it would make one-shot compression quadratic.
        let max_len = (block_end - pos).min(self.cfg.max_match);
        let nice_len = self.cfg.target_length.max(64).min(max_len);
        let mut searches = self.cfg.search_depth();
        let ch = self.chain.as_mut_ptr();
        let data_ptr = full_data.as_ptr();

        let mut smaller_write = pos_slot;
        let mut larger_write = pos_slot + 1;
        let mut match_len_smaller = 0usize;
        let mut match_len_larger = 0usize;

        let mut best_len = 0usize;
        let mut best_off = 0usize;
        let mut match_idx = root;

        while searches > 0 && match_idx != BT_EMPTY {
            searches -= 1;

            let cand = match_idx as usize;
            if cand >= pos || cand < min_valid_pos {
                break;
            }

            let cand_slot = (cand & mask) << 1;
            let start_common = match_len_smaller.min(match_len_larger);
            let common = match_length_from(full_data, cand, pos, start_common, max_len);
            #[cfg(test)]
            {
                self.bt_bytes_compared += common - start_common;
            }

            if common > best_len {
                let off = pos - cand;
                if best_len == 0
                    || prefer_match(
                        Match {
                            offset: off,
                            length: common,
                        },
                        Match {
                            offset: best_off,
                            length: best_len,
                        },
                    )
                {
                    best_len = common;
                    best_off = off;
                    if best_len >= nice_len {
                        // SAFETY: `smaller_write` and `larger_write` are `< chain.len()`.
                        unsafe {
                            *ch.add(smaller_write) = BT_EMPTY;
                            *ch.add(larger_write) = BT_EMPTY;
                        }
                        return if best_len >= self.cfg.min_match {
                            Some(Match {
                                offset: best_off,
                                length: best_len,
                            })
                        } else {
                            None
                        };
                    }
                }
            }

            if common >= max_len {
                // Equal up to the limit: the order is undecided, so drop the
                // subtree instead of guessing (see `dubt_insert_sorted`).
                break;
            }
            // SAFETY: `common < max_len <= full_data.len() - pos` and `cand < pos`,
            // so `cand + common < pos + common < full_data.len()`.
            let go_left = unsafe { *data_ptr.add(cand + common) >= *data_ptr.add(pos + common) };

            if go_left {
                // SAFETY: `larger_write` and `cand_slot` are `< chain.len()`.
                unsafe {
                    *ch.add(larger_write) = match_idx;
                    larger_write = cand_slot;
                    match_len_larger = common;
                    match_idx = *ch.add(cand_slot);
                }
            } else {
                // SAFETY: `smaller_write` and `cand_slot + 1` are `< chain.len()`.
                unsafe {
                    *ch.add(smaller_write) = match_idx;
                    smaller_write = cand_slot + 1;
                    match_len_smaller = common;
                    match_idx = *ch.add(cand_slot + 1);
                }
            }
        }

        // SAFETY: `smaller_write` and `larger_write` are `< chain.len()`.
        unsafe {
            *ch.add(smaller_write) = BT_EMPTY;
            *ch.add(larger_write) = BT_EMPTY;
        }

        if best_len >= self.cfg.min_match {
            Some(Match {
                offset: best_off,
                length: best_len,
            })
        } else {
            None
        }
    }

    /// Binary-tree match finder for Optimal DP: inserts `pos` into the DUBT and appends
    /// all Pareto-optimal `(length, offset)` matches (strictly increasing length > `min_len_floor`)
    /// to `out`.
    ///
    /// Stops early once `best_len >= sufficient_len` (`cfg.target_length`), mirroring `ZSTD_BtGetAllMatches`.
    /// Returns the longest match length found (or 0 if none > `min_len_floor.max(min_match - 1)`).
    fn bt_get_all_matches(
        &mut self,
        full_data: &[u8],
        block_end: usize,
        pos: usize,
        min_len_floor: usize,
        out: &mut Vec<Match>,
    ) -> usize {
        if pos + 4 > block_end {
            return 0;
        }

        if self.next_to_update < pos {
            self.dubt_update(full_data, pos);
        }
        if self.next_to_update <= pos {
            self.next_to_update = pos + 1;
        }

        let h = self.hash_mml(full_data, pos);
        // SAFETY: `hash_mml` produces `h < (1 << hash_log) == hash_table.len()`.
        let root = unsafe { *self.hash_table.get_unchecked(h) };
        unsafe { *self.hash_table.get_unchecked_mut(h) = pos as u32 };

        let max_offset = self.window_size.min(self.chain_mask);
        let min_valid_pos = pos.saturating_sub(max_offset);
        let mask = self.chain_mask;
        let pos_slot = (pos & mask) << 1;

        if root == BT_EMPTY || (root as usize) >= pos || (root as usize) < min_valid_pos {
            // SAFETY: `pos_slot + 1 < chain.len()`.
            unsafe {
                let ch = self.chain.as_mut_ptr();
                *ch.add(pos_slot) = BT_EMPTY;
                *ch.add(pos_slot + 1) = BT_EMPTY;
            }
            return 0;
        }

        let root_slot = ((root as usize) & mask) << 1;
        // SAFETY: `root_slot + 1 < chain.len()`.
        if unsafe { *self.chain.get_unchecked(root_slot + 1) } == DUBT_UNSORTED_MARK {
            self.dubt_sort_bucket(full_data, pos, root, min_valid_pos);
        }

        // Compare only up to the end of the block, as in `bt_find_insert_bounded`.
        let max_len = (block_end - pos).min(self.cfg.max_match);
        let sufficient_len = if self.cfg.target_length > 0 {
            self.cfg.target_length.min(max_len)
        } else {
            max_len
        };
        let min_match = self.cfg.min_match;
        let mut searches = self.cfg.search_depth();
        let ch = self.chain.as_mut_ptr();
        let data_ptr = full_data.as_ptr();

        let mut smaller_write = pos_slot;
        let mut larger_write = pos_slot + 1;
        let mut match_len_smaller = 0usize;
        let mut match_len_larger = 0usize;

        let init_best = min_match.saturating_sub(1).max(min_len_floor);
        let mut best_len = init_best;
        let mut match_idx = root;

        while searches > 0 && match_idx != BT_EMPTY {
            searches -= 1;

            let cand = match_idx as usize;
            if cand >= pos || cand < min_valid_pos {
                break;
            }

            let cand_slot = (cand & mask) << 1;
            let start_common = match_len_smaller.min(match_len_larger);
            let common = match_length_from(full_data, cand, pos, start_common, max_len);
            #[cfg(test)]
            {
                self.bt_bytes_compared += common - start_common;
            }

            if common > best_len {
                best_len = common;
                out.push(Match {
                    offset: pos - cand,
                    length: common,
                });
                if best_len >= sufficient_len {
                    // SAFETY: `smaller_write` and `larger_write` are `< chain.len()`.
                    unsafe {
                        *ch.add(smaller_write) = BT_EMPTY;
                        *ch.add(larger_write) = BT_EMPTY;
                    }
                    return best_len;
                }
            }

            if common >= max_len {
                // Equal up to the limit: the order is undecided, so drop the
                // subtree instead of guessing (see `dubt_insert_sorted`).
                break;
            }
            // SAFETY: `common < max_len <= full_data.len() - pos` and `cand < pos`,
            // so `cand + common < pos + common < full_data.len()`.
            let go_left = unsafe { *data_ptr.add(cand + common) >= *data_ptr.add(pos + common) };

            if go_left {
                // SAFETY: `larger_write` and `cand_slot` are `< chain.len()`.
                unsafe {
                    *ch.add(larger_write) = match_idx;
                    larger_write = cand_slot;
                    match_len_larger = common;
                    match_idx = *ch.add(cand_slot);
                }
            } else {
                // SAFETY: `smaller_write` and `cand_slot + 1` are `< chain.len()`.
                unsafe {
                    *ch.add(smaller_write) = match_idx;
                    smaller_write = cand_slot + 1;
                    match_len_smaller = common;
                    match_idx = *ch.add(cand_slot + 1);
                }
            }
        }

        // SAFETY: `smaller_write` and `larger_write` are `< chain.len()`.
        unsafe {
            *ch.add(smaller_write) = BT_EMPTY;
            *ch.add(larger_write) = BT_EMPTY;
        }

        if best_len > init_best { best_len } else { 0 }
    }

    /// Compute `(row_idx, tag)` for the row-based hash matcher from a preloaded 8-byte word.
    #[inline(always)]
    fn row_hash_word<const MIN_MATCH: usize>(&self, word: u64) -> (usize, u8) {
        let h = match MIN_MATCH {
            0..=4 => (word as u32 as u64).wrapping_mul(HASH_PRIME),
            5 => (word << 24).wrapping_mul(PRIME5BYTES),
            6 => (word << 16).wrapping_mul(PRIME6BYTES),
            7 => (word << 8).wrapping_mul(PRIME7BYTES),
            _ => word.wrapping_mul(PRIME8BYTES),
        };
        let row_idx = (h >> (64 - self.row_log)) as usize;
        let tag = ((h >> (64 - self.row_log - 8)) as u8) | 0x80;
        (row_idx, tag)
    }

    /// Compute `(row_idx, tag)` for the row-based hash matcher (`tag` in `0x80..=0xFF`).
    #[inline(always)]
    fn row_hash(&self, data: &[u8], pos: usize) -> (usize, u8) {
        let h = if pos + 8 <= data.len() {
            let word = load_u64(data, pos);
            match self.cfg.min_match {
                0..=4 => (word as u32 as u64).wrapping_mul(HASH_PRIME),
                5 => (word << 24).wrapping_mul(PRIME5BYTES),
                6 => (word << 16).wrapping_mul(PRIME6BYTES),
                7 => (word << 8).wrapping_mul(PRIME7BYTES),
                _ => word.wrapping_mul(PRIME8BYTES),
            }
        } else {
            (load_u32(data, pos) as u64).wrapping_mul(HASH_PRIME)
        };
        let row_idx = (h >> (64 - self.row_log)) as usize;
        let tag = ((h >> (64 - self.row_log - 8)) as u8) | 0x80;
        (row_idx, tag)
    }

    /// Insert `pos` into a 16-slot row using a preloaded 8-byte word.
    #[inline(always)]
    fn row_insert16_word<const MIN_MATCH: usize>(&mut self, word: u64, pos: usize) {
        let (row_idx, tag) = self.row_hash_word::<MIN_MATCH>(word);
        // SAFETY: `row_idx < (1 << self.row_log) <= self.rows16.len()` (initialized in `reset_for_size`).
        let row = unsafe { self.rows16.get_unchecked_mut(row_idx) };
        let new_head = (row.head.wrapping_sub(1) & 15) as usize;
        row.head = new_head as u32;
        // SAFETY: `new_head < 16 == row.tags.len() == row.entries.len()`.
        unsafe {
            *row.tags.get_unchecked_mut(new_head) = tag;
            *row.entries.get_unchecked_mut(new_head) = pos as u32;
        }
    }

    /// Insert `pos` into a 32-slot row using a preloaded 8-byte word.
    #[inline(always)]
    fn row_insert32_word<const MIN_MATCH: usize>(&mut self, word: u64, pos: usize) {
        let (row_idx, tag) = self.row_hash_word::<MIN_MATCH>(word);
        // SAFETY: `row_idx < (1 << self.row_log) <= self.rows32.len()`.
        let row = unsafe { self.rows32.get_unchecked_mut(row_idx) };
        let new_head = (row.head.wrapping_sub(1) & 31) as usize;
        row.head = new_head as u32;
        // SAFETY: `new_head < 32 == row.tags.len() == row.entries.len()`.
        unsafe {
            *row.tags.get_unchecked_mut(new_head) = tag;
            *row.entries.get_unchecked_mut(new_head) = pos as u32;
        }
    }

    /// Insert `pos` into the row-based hash table without searching.
    #[inline(always)]
    fn row_insert(&mut self, data: &[u8], pos: usize) {
        let (row_idx, tag) = self.row_hash(data, pos);
        if self.row_width_log == 4 {
            // SAFETY: `row_idx < (1 << self.row_log) <= self.rows16.len()`.
            let row = unsafe { self.rows16.get_unchecked_mut(row_idx) };
            let new_head = (row.head.wrapping_sub(1) & 15) as usize;
            row.head = new_head as u32;
            // SAFETY: `new_head < 16`.
            unsafe {
                *row.tags.get_unchecked_mut(new_head) = tag;
                *row.entries.get_unchecked_mut(new_head) = pos as u32;
            }
        } else {
            // SAFETY: `row_idx < (1 << self.row_log) <= self.rows32.len()`.
            let row = unsafe { self.rows32.get_unchecked_mut(row_idx) };
            let new_head = (row.head.wrapping_sub(1) & 31) as usize;
            row.head = new_head as u32;
            // SAFETY: `new_head < 32`.
            unsafe {
                *row.tags.get_unchecked_mut(new_head) = tag;
                *row.entries.get_unchecked_mut(new_head) = pos as u32;
            }
        }
    }

    /// Specialized 16-slot row search + insert for `MIN_MATCH = 5` (L5-L9), assuming `pos + 8 <= data.len()`.
    /// Only returns matches with `length >= min_len` (used to prune lazy lookahead candidates in O(1)).
    #[inline(always)]
    fn row_find_match16_m5(
        &mut self,
        data: &[u8],
        pos: usize,
        word: u64,
        min_len: usize,
    ) -> Option<Match> {
        let (row_idx, tag) = self.row_hash_word::<5>(word);
        let max_len = (data.len() - pos).min(self.cfg.max_match);

        // SAFETY: `row_idx < (1 << self.row_log) <= self.rows16.len()`.
        let row = unsafe { self.rows16.get_unchecked_mut(row_idx) };
        let head = row.head as usize;

        if min_len > max_len {
            let new_head = head.wrapping_sub(1) & 15;
            row.head = new_head as u32;
            // SAFETY: `new_head < 16`.
            unsafe {
                *row.tags.get_unchecked_mut(new_head) = tag;
                *row.entries.get_unchecked_mut(new_head) = pos as u32;
            }
            return None;
        }

        let max_offset = self.window_size;
        let nice_len = self.cfg.target_length.max(64).min(max_len);
        let mut matches = TagMatches16::new(&row.tags, tag, head);

        let mut best_len = 0usize;
        let mut best_off = 0usize;
        let mut best_off_bits = 0i32;

        if !matches.is_empty() {
            let mut tail_off = min_len - 4;
            let mut tail4 = load_u32(data, pos + tail_off);
            while let Some(rel) = matches.next_rel() {
                let slot = (head + rel) & 15;
                // SAFETY: `slot < 16 == row.entries.len()`.
                let cand_pos = unsafe { *row.entries.get_unchecked(slot) } as usize;

                let off = pos.wrapping_sub(cand_pos);
                if off.wrapping_sub(1) >= max_offset {
                    continue;
                }
                if load_u32(data, cand_pos + tail_off) != tail4 {
                    continue;
                }
                let diff = load_u64(data, cand_pos) ^ word;
                if (diff & 0x00FF_FFFF_FFFF) != 0 {
                    continue;
                }
                let len = if diff != 0 {
                    (diff.trailing_zeros() >> 3) as usize
                } else {
                    match_length_from(data, cand_pos, pos, 8, max_len)
                };
                if len >= min_len {
                    let accept = if best_len == 0 {
                        true
                    } else if len > best_len {
                        let off_bits = offset_code_bits(off) as i32;
                        4 * (len - best_len) as i32 > (off_bits - best_off_bits)
                    } else {
                        false
                    };
                    if accept {
                        best_len = len;
                        best_off = off;
                        best_off_bits = offset_code_bits(off) as i32;
                        if best_len >= nice_len {
                            break;
                        }
                        tail_off = best_len - 3;
                        tail4 = load_u32(data, pos + tail_off);
                    }
                }
            }
        }

        let new_head = head.wrapping_sub(1) & 15;
        row.head = new_head as u32;
        // SAFETY: `new_head < 16`.
        unsafe {
            *row.tags.get_unchecked_mut(new_head) = tag;
            *row.entries.get_unchecked_mut(new_head) = pos as u32;
        }

        if best_len >= min_len {
            Some(Match {
                offset: best_off,
                length: best_len,
            })
        } else {
            None
        }
    }

    /// Specialized 32-slot row search + insert for `MIN_MATCH = 5` (L10-L12), assuming `pos + 8 <= data.len()`.
    /// Only returns matches with `length >= min_len` (used to prune lazy lookahead candidates in O(1)).
    #[inline(always)]
    fn row_find_match32_m5(
        &mut self,
        data: &[u8],
        pos: usize,
        word: u64,
        min_len: usize,
    ) -> Option<Match> {
        let (row_idx, tag) = self.row_hash_word::<5>(word);
        let max_len = (data.len() - pos).min(self.cfg.max_match);

        // SAFETY: `row_idx < (1 << self.row_log) <= self.rows32.len()`.
        let row = unsafe { self.rows32.get_unchecked_mut(row_idx) };
        let head = row.head as usize;

        if min_len > max_len {
            let new_head = head.wrapping_sub(1) & 31;
            row.head = new_head as u32;
            // SAFETY: `new_head < 32`.
            unsafe {
                *row.tags.get_unchecked_mut(new_head) = tag;
                *row.entries.get_unchecked_mut(new_head) = pos as u32;
            }
            return None;
        }

        let max_offset = self.window_size;
        let nice_len = self.cfg.target_length.max(64).min(max_len);
        let lo = match_tags_16(row.tags[0..16].try_into().unwrap(), tag) as u32;
        let hi = match_tags_16(row.tags[16..32].try_into().unwrap(), tag) as u32;
        let mut matches = (lo | (hi << 16)).rotate_right(head as u32);

        let mut best_len = 0usize;
        let mut best_off = 0usize;
        let mut best_off_bits = 0i32;

        if matches != 0 {
            let mut tail_off = min_len - 4;
            let mut tail4 = load_u32(data, pos + tail_off);
            while matches != 0 {
                let rel = matches.trailing_zeros() as usize;
                matches &= matches - 1;
                let slot = (head + rel) & 31;
                // SAFETY: `slot < 32 == row.entries.len()`.
                let cand_pos = unsafe { *row.entries.get_unchecked(slot) } as usize;

                let off = pos.wrapping_sub(cand_pos);
                if off.wrapping_sub(1) >= max_offset {
                    continue;
                }
                if load_u32(data, cand_pos + tail_off) != tail4 {
                    continue;
                }
                let diff = load_u64(data, cand_pos) ^ word;
                if (diff & 0x00FF_FFFF_FFFF) != 0 {
                    continue;
                }
                let len = if diff != 0 {
                    (diff.trailing_zeros() >> 3) as usize
                } else {
                    match_length_from(data, cand_pos, pos, 8, max_len)
                };
                if len >= min_len {
                    let accept = if best_len == 0 {
                        true
                    } else if len > best_len {
                        let off_bits = offset_code_bits(off) as i32;
                        4 * (len - best_len) as i32 > (off_bits - best_off_bits)
                    } else {
                        false
                    };
                    if accept {
                        best_len = len;
                        best_off = off;
                        best_off_bits = offset_code_bits(off) as i32;
                        if best_len >= nice_len {
                            break;
                        }
                        tail_off = best_len - 3;
                        tail4 = load_u32(data, pos + tail_off);
                    }
                }
            }
        }

        let new_head = head.wrapping_sub(1) & 31;
        row.head = new_head as u32;
        // SAFETY: `new_head < 32`.
        unsafe {
            *row.tags.get_unchecked_mut(new_head) = tag;
            *row.entries.get_unchecked_mut(new_head) = pos as u32;
        }

        if best_len >= min_len {
            Some(Match {
                offset: best_off,
                length: best_len,
            })
        } else {
            None
        }
    }

    /// Search row for best match at `pos` using SIMD/SWAR tag matching, then insert `pos`.
    #[inline]
    fn row_find_match(&mut self, data: &[u8], pos: usize) -> Option<Match> {
        if pos + 4 > data.len() {
            return None;
        }
        if self.cfg.min_match == 5 && pos + 8 <= data.len() {
            let word = load_u64(data, pos);
            return if self.row_width_log == 4 {
                self.row_find_match16_m5(data, pos, word, 5)
            } else {
                self.row_find_match32_m5(data, pos, word, 5)
            };
        }

        let (row_idx, tag) = self.row_hash(data, pos);
        let max_offset = self.window_size;
        let max_len = (data.len() - pos).min(self.cfg.max_match);
        let nice_len = self.cfg.target_length.max(64).min(max_len);
        let min_match = self.cfg.min_match;

        let mut best_len = 0usize;
        let mut best_off = 0usize;

        if self.row_width_log == 4 {
            // SAFETY: `row_idx < (1 << self.row_log) <= self.rows16.len()`.
            let row = unsafe { self.rows16.get_unchecked_mut(row_idx) };
            let head = row.head as usize;
            let mut matches = TagMatches16::new(&row.tags, tag, head);

            if !matches.is_empty() {
                let needle = load_u32(data, pos);
                let mut best_end_byte = 0u8;
                while let Some(rel) = matches.next_rel() {
                    let slot = (head + rel) & 15;
                    // SAFETY: `slot < 16`.
                    let cand_pos = unsafe { *row.entries.get_unchecked(slot) } as usize;

                    let off = pos.wrapping_sub(cand_pos);
                    if off.wrapping_sub(1) >= max_offset {
                        continue;
                    }
                    // SAFETY: `cand_pos < pos` and `best_len < max_len <= data.len() - pos`,
                    // so `cand_pos + best_len < pos + best_len < data.len()`.
                    if best_len >= 4
                        && best_len < max_len
                        && unsafe { *data.get_unchecked(cand_pos + best_len) != best_end_byte }
                    {
                        continue;
                    }
                    if load_u32(data, cand_pos) != needle {
                        continue;
                    }
                    let len = match_length(data, cand_pos, pos, max_len);
                    if len > best_len
                        && (best_len == 0
                            || prefer_match(
                                Match {
                                    offset: off,
                                    length: len,
                                },
                                Match {
                                    offset: best_off,
                                    length: best_len,
                                },
                            ))
                    {
                        best_len = len;
                        best_off = off;
                        if best_len >= nice_len {
                            break;
                        }
                        if best_len < max_len {
                            // SAFETY: `best_len < max_len <= data.len() - pos`.
                            best_end_byte = unsafe { *data.get_unchecked(pos + best_len) };
                        }
                    }
                }
            }

            let new_head = head.wrapping_sub(1) & 15;
            row.head = new_head as u32;
            // SAFETY: `new_head < 16`.
            unsafe {
                *row.tags.get_unchecked_mut(new_head) = tag;
                *row.entries.get_unchecked_mut(new_head) = pos as u32;
            }
        } else {
            // SAFETY: `row_idx < (1 << self.row_log) <= self.rows32.len()`.
            let row = unsafe { self.rows32.get_unchecked_mut(row_idx) };
            let head = row.head as usize;
            let lo = match_tags_16(row.tags[0..16].try_into().unwrap(), tag) as u32;
            let hi = match_tags_16(row.tags[16..32].try_into().unwrap(), tag) as u32;
            let mut matches = (lo | (hi << 16)).rotate_right(head as u32);

            if matches != 0 {
                let needle = load_u32(data, pos);
                let mut best_end_byte = 0u8;
                while matches != 0 {
                    let rel = matches.trailing_zeros() as usize;
                    matches &= matches - 1;
                    let slot = (head + rel) & 31;
                    // SAFETY: `slot < 32`.
                    let cand_pos = unsafe { *row.entries.get_unchecked(slot) } as usize;

                    let off = pos.wrapping_sub(cand_pos);
                    if off.wrapping_sub(1) >= max_offset {
                        continue;
                    }
                    // SAFETY: `cand_pos < pos` and `best_len < max_len <= data.len() - pos`.
                    if best_len >= 4
                        && best_len < max_len
                        && unsafe { *data.get_unchecked(cand_pos + best_len) != best_end_byte }
                    {
                        continue;
                    }
                    if load_u32(data, cand_pos) != needle {
                        continue;
                    }
                    let len = match_length(data, cand_pos, pos, max_len);
                    if len > best_len
                        && (best_len == 0
                            || prefer_match(
                                Match {
                                    offset: off,
                                    length: len,
                                },
                                Match {
                                    offset: best_off,
                                    length: best_len,
                                },
                            ))
                    {
                        best_len = len;
                        best_off = off;
                        if best_len >= nice_len {
                            break;
                        }
                        if best_len < max_len {
                            // SAFETY: `best_len < max_len <= data.len() - pos`.
                            best_end_byte = unsafe { *data.get_unchecked(pos + best_len) };
                        }
                    }
                }
            }

            let new_head = head.wrapping_sub(1) & 31;
            row.head = new_head as u32;
            // SAFETY: `new_head < 32`.
            unsafe {
                *row.tags.get_unchecked_mut(new_head) = tag;
                *row.entries.get_unchecked_mut(new_head) = pos as u32;
            }
        }

        if best_len >= min_match {
            Some(Match {
                offset: best_off,
                length: best_len,
            })
        } else {
            None
        }
    }

    /// Find the best match starting at absolute position `pos` in `data`.
    pub fn find_match(&mut self, data: &[u8], pos: usize) -> Option<Match> {
        // `pos` is caller-controlled, so `pos + 4` could overflow.
        if data.len() < 4 || pos > data.len() - 4 {
            return None;
        }
        match self.cfg.strategy {
            Strategy::Fast => self.lookup_fast(data, pos),
            Strategy::DFast => self.lookup_dfast(data, pos),
            Strategy::Greedy | Strategy::Lazy | Strategy::Lazy2 => self.row_find_match(data, pos),
            Strategy::BtLazy2 | Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2 => {
                self.bt_find_insert_bounded(data, data.len(), pos)
            }
        }
    }

    /// Specialized skip for `MIN_MATCH = 5` and const `ROW16` (true = Row16, false = Row32).
    #[inline(always)]
    fn skip_m5<const ROW16: bool>(&mut self, data: &[u8], pos: usize, length: usize) {
        let (dense_prefix, dense_suffix, sparse_step) = match self.cfg.strategy {
            Strategy::Greedy => {
                let step = match length {
                    0..=32 => 2,
                    33..=128 => 4,
                    _ => 8,
                };
                (2usize, 2usize, step)
            }
            Strategy::Lazy => {
                let step = match length {
                    0..=48 => 2,
                    49..=160 => 4,
                    _ => 8,
                };
                (3usize, 3usize, step)
            }
            _ => {
                let step = match length {
                    0..=24 => 1,
                    25..=96 => 2,
                    97..=256 => 4,
                    _ => 8,
                };
                (6usize, 6usize, step)
            }
        };
        let Some(valid_len) = data.len().checked_sub(pos + 8).map(|tail| tail + 1) else {
            return;
        };
        let limit = length.min(valid_len);
        let prefix_end = dense_prefix.min(limit);

        for i in 0..prefix_end {
            let p = pos + i;
            let w = load_u64(data, p);
            if ROW16 {
                self.row_insert16_word::<5>(w, p);
            } else {
                self.row_insert32_word::<5>(w, p);
            }
        }

        let middle_end = length.saturating_sub(dense_suffix).min(limit);
        if prefix_end < middle_end {
            let middle_start = prefix_end.next_multiple_of(sparse_step);
            for i in (middle_start..middle_end).step_by(sparse_step) {
                let p = pos + i;
                let w = load_u64(data, p);
                if ROW16 {
                    self.row_insert16_word::<5>(w, p);
                } else {
                    self.row_insert32_word::<5>(w, p);
                }
            }
        }

        for i in middle_end.max(prefix_end)..limit {
            let p = pos + i;
            let w = load_u64(data, p);
            if ROW16 {
                self.row_insert16_word::<5>(w, p);
            } else {
                self.row_insert32_word::<5>(w, p);
            }
        }
    }

    /// Register positions in a matched run so the row-based hash table stays up-to-date.
    pub fn skip(&mut self, data: &[u8], pos: usize, length: usize) {
        // `pos` is caller-controlled: rejecting `pos >= data.len()` keeps `pos + 8` from overflowing.
        if pos >= data.len()
            || !matches!(
                self.cfg.strategy,
                Strategy::Greedy | Strategy::Lazy | Strategy::Lazy2
            )
        {
            return;
        }
        if self.cfg.min_match == 5 {
            if self.row_width_log == 4 {
                self.skip_m5::<true>(data, pos, length);
            } else {
                self.skip_m5::<false>(data, pos, length);
            }
            return;
        }
        let (dense_prefix, dense_suffix, sparse_step) = match self.cfg.strategy {
            Strategy::Greedy => {
                let step = match length {
                    0..=32 => 2,
                    33..=128 => 4,
                    _ => 8,
                };
                (2usize, 2usize, step)
            }
            Strategy::Lazy => {
                let step = match length {
                    0..=48 => 2,
                    49..=160 => 4,
                    _ => 8,
                };
                (3usize, 3usize, step)
            }
            _ => {
                let step = match length {
                    0..=24 => 1,
                    25..=96 => 2,
                    97..=256 => 4,
                    _ => 8,
                };
                (6usize, 6usize, step)
            }
        };
        let Some(valid_len) = data.len().checked_sub(pos + 4).map(|tail| tail + 1) else {
            return;
        };
        let limit = length.min(valid_len);
        let prefix_end = dense_prefix.min(limit);

        for i in 0..prefix_end {
            self.row_insert(data, pos + i);
        }

        let middle_end = length.saturating_sub(dense_suffix).min(limit);
        if prefix_end < middle_end {
            let middle_start = prefix_end.next_multiple_of(sparse_step);
            for i in (middle_start..middle_end).step_by(sparse_step) {
                self.row_insert(data, pos + i);
            }
        }

        for i in middle_end.max(prefix_end)..limit {
            self.row_insert(data, pos + i);
        }
    }
}

/// Rotated match-mask iterator over a 16-slot row starting at `head`.
///
/// Uses a 64-bit nibble mask on `aarch64` NEON (`vshrn_n_u16`, avoiding two horizontal adds)
/// and a direct 16-bit bitmask on `x86_64` SSE2 (`_mm_movemask_epi8`) and portable SWAR.
#[derive(Clone, Copy)]
struct TagMatches16 {
    #[cfg(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    ))]
    mask: u64,
    #[cfg(not(all(
        target_arch = "aarch64",
        target_feature = "neon",
        target_endian = "little"
    )))]
    mask: u16,
}

impl TagMatches16 {
    #[inline(always)]
    fn new(tags: &[u8; 16], tag: u8, head: usize) -> Self {
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        {
            Self {
                mask: match_tags_16_nibble(tags, tag).rotate_right(((head & 15) * 4) as u32),
            }
        }
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )))]
        {
            Self {
                mask: match_tags_16(tags, tag).rotate_right((head & 15) as u32),
            }
        }
    }

    #[inline(always)]
    fn is_empty(self) -> bool {
        self.mask == 0
    }

    #[inline(always)]
    fn next_rel(&mut self) -> Option<usize> {
        if self.mask == 0 {
            return None;
        }
        #[cfg(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ))]
        let rel = (self.mask.trailing_zeros() >> 2) as usize;
        #[cfg(not(all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        )))]
        let rel = self.mask.trailing_zeros() as usize;
        self.mask &= self.mask - 1;
        Some(rel)
    }
}

/// Compare 16 tag bytes in parallel against `tag`, returning a 64-bit mask where bit `4*i` is 1 iff `tags[i] == tag`.
#[cfg(all(
    target_arch = "aarch64",
    target_feature = "neon",
    target_endian = "little"
))]
#[inline(always)]
fn match_tags_16_nibble(tags: &[u8; 16], tag: u8) -> u64 {
    // SAFETY: `tags` is a valid `&[u8; 16]`, so NEON `vld1q_u8` reads 16 valid bytes.
    unsafe {
        use core::arch::aarch64::*;
        let v = vld1q_u8(tags.as_ptr());
        let eq = vceqq_u8(v, vdupq_n_u8(tag));
        let nibbles = vshrn_n_u16(vreinterpretq_u16_u8(eq), 4);
        vget_lane_u64(vreinterpret_u64_u8(nibbles), 0) & 0x1111_1111_1111_1111
    }
}

/// Portable SWAR fallback for `match_tags_16`, comparing 16 tag bytes in two 64-bit words.
#[cfg_attr(
    any(
        all(
            target_arch = "aarch64",
            target_feature = "neon",
            target_endian = "little"
        ),
        all(target_arch = "x86_64", target_feature = "sse2")
    ),
    allow(dead_code)
)]
#[inline(always)]
fn match_tags_16_swar(tags: &[u8; 16], tag: u8) -> u16 {
    let mut mask = 0u16;
    let spread = 0x0101_0101_0101_0101u64.wrapping_mul(tag as u64);
    for half in 0..2usize {
        let word = u64::from_le_bytes(tags[half * 8..half * 8 + 8].try_into().unwrap());
        let x = word ^ spread;
        // Borrow/carry-free exact per-byte zero detection: `(b & 0x7F) + 0x7F` never carries
        // out of a byte lane, and sets bit 7 iff `b & 0x7F != 0`.
        let mut eq =
            !(((x & 0x7F7F_7F7F_7F7F_7F7F) + 0x7F7F_7F7F_7F7F_7F7F) | x) & 0x8080_8080_8080_8080;
        while eq != 0 {
            let lane = (eq.trailing_zeros() >> 3) as usize;
            mask |= 1u16 << (half * 8 + lane);
            eq &= eq - 1;
        }
    }
    mask
}

/// Compare 16 tag bytes in parallel against `tag`, returning a 16-bit bitmask of matching lanes.
#[inline(always)]
fn match_tags_16(tags: &[u8; 16], tag: u8) -> u16 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    // SAFETY: `tags` and `BIT_MASK` are valid 16-byte arrays for NEON `vld1q_u8`.
    unsafe {
        use core::arch::aarch64::*;
        const BIT_MASK: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
        let v = vld1q_u8(tags.as_ptr());
        let eq = vceqq_u8(v, vdupq_n_u8(tag));
        let masked = vandq_u8(eq, vld1q_u8(BIT_MASK.as_ptr()));
        let lo = vaddv_u8(vget_low_u8(masked)) as u16;
        let hi = vaddv_u8(vget_high_u8(masked)) as u16;
        lo | (hi << 8)
    }

    #[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
    // SAFETY: `tags` is a valid `&[u8; 16]` for unaligned 128-bit load `_mm_loadu_si128`,
    // and `target_feature = "sse2"` guarantees SSE2 intrinsics are available.
    unsafe {
        use core::arch::x86_64::*;
        let v = _mm_loadu_si128(tags.as_ptr().cast::<__m128i>());
        let eq = _mm_cmpeq_epi8(v, _mm_set1_epi8(tag as i8));
        _mm_movemask_epi8(eq) as u16
    }

    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", target_feature = "sse2")
    )))]
    {
        match_tags_16_swar(tags, tag)
    }
}

#[inline]
fn load_u32(data: &[u8], pos: usize) -> u32 {
    debug_assert!(pos + 4 <= data.len());
    // SAFETY: Callers verify `pos + 4 <= data.len()`. The public entry points (`find_match`, `skip`,
    // `parse_ranges_with_rep`) check their arguments, so `pos + 4` cannot overflow.
    unsafe { u32::from_le(data.as_ptr().add(pos).cast::<u32>().read_unaligned()) }
}

#[inline]
fn load_u64(data: &[u8], pos: usize) -> u64 {
    debug_assert!(pos + 8 <= data.len());
    // SAFETY: Callers verify `pos + 8 <= data.len()`; see `load_u32`.
    unsafe { u64::from_le(data.as_ptr().add(pos).cast::<u64>().read_unaligned()) }
}

/// Match length starting from a known common prefix `start_len`.
///
/// Used by prefix-bounded BT traversal so already-verified prefix bytes are skipped.
#[inline(always)]
fn match_length_from(data: &[u8], a: usize, b: usize, start_len: usize, max_len: usize) -> usize {
    let mut len = start_len;
    while len + 8 <= max_len {
        let diff = load_u64(data, a + len) ^ load_u64(data, b + len);
        if diff != 0 {
            return len + (diff.trailing_zeros() >> 3) as usize;
        }
        len += 8;
    }
    if len + 4 <= max_len {
        let diff = load_u32(data, a + len) ^ load_u32(data, b + len);
        if diff != 0 {
            return len + (diff.trailing_zeros() >> 3) as usize;
        }
        len += 4;
    }
    // SAFETY: Callers guarantee `a < b` and `b + max_len <= data.len()`, so `a + len < b + len < data.len()`.
    while len < max_len && unsafe { *data.get_unchecked(a + len) == *data.get_unchecked(b + len) } {
        len += 1;
    }
    len
}

#[inline(always)]
fn match_length(data: &[u8], cand_pos: usize, pos: usize, max_len: usize) -> usize {
    let mut len = 4;

    while len + 8 <= max_len {
        let diff = load_u64(data, cand_pos + len) ^ load_u64(data, pos + len);
        if diff != 0 {
            return len + (diff.trailing_zeros() >> 3) as usize;
        }
        len += 8;
    }

    if len + 4 <= max_len {
        let diff = load_u32(data, cand_pos + len) ^ load_u32(data, pos + len);
        if diff != 0 {
            return len + (diff.trailing_zeros() >> 3) as usize;
        }
        len += 4;
    }

    // SAFETY: Callers guarantee `cand_pos < pos` and `pos + max_len <= data.len()`.
    while len < max_len
        && unsafe { *data.get_unchecked(cand_pos + len) == *data.get_unchecked(pos + len) }
    {
        len += 1;
    }

    len
}

/// A parsed "event" produced by the LZ77 pass.
#[derive(Debug, Clone)]
pub enum Event {
    /// Literal bytes that should be emitted as-is.
    Literals(usize, usize), // (start, end)
    /// A back-reference match.
    Match {
        pos: usize,
        offset: usize,
        length: usize,
    },
}

pub trait ParseSink {
    fn literals(&mut self, start: usize, end: usize);
    fn matched(&mut self, pos: usize, offset: usize, length: usize);

    #[inline(always)]
    fn sequence(&mut self, lit_start: usize, lit_end: usize, offset: usize, length: usize) {
        if lit_start < lit_end {
            self.literals(lit_start, lit_end);
        }
        self.matched(lit_end, offset, length);
    }
}

impl<T: ParseSink + ?Sized> ParseSink for &mut T {
    #[inline(always)]
    fn literals(&mut self, start: usize, end: usize) {
        (**self).literals(start, end);
    }

    #[inline(always)]
    fn matched(&mut self, pos: usize, offset: usize, length: usize) {
        (**self).matched(pos, offset, length);
    }

    #[inline(always)]
    fn sequence(&mut self, lit_start: usize, lit_end: usize, offset: usize, length: usize) {
        (**self).sequence(lit_start, lit_end, offset, length);
    }
}

struct EventSink<'a> {
    events: &'a mut Vec<Event>,
}

impl ParseSink for EventSink<'_> {
    fn literals(&mut self, start: usize, end: usize) {
        self.events.push(Event::Literals(start, end));
    }

    fn matched(&mut self, pos: usize, offset: usize, length: usize) {
        self.events.push(Event::Match {
            pos,
            offset,
            length,
        });
    }
}

/// Run LZ77 on `data` and produce a sequence of events.
pub fn parse(data: &[u8], cfg: &MatchConfig) -> Vec<Event> {
    let mut events = Vec::new();
    let mut finder = MatchFinder::new_for_size(cfg, data.len());
    parse_ranges(
        data,
        0,
        data.len(),
        &mut finder,
        EventSink {
            events: &mut events,
        },
    );
    events
}

/// Run LZ77 on `data` and stream events to `sink`.
pub fn parse_with_sink(data: &[u8], cfg: &MatchConfig, sink: impl ParseSink) {
    let mut finder = MatchFinder::new_for_size(cfg, data.len());
    parse_ranges(data, 0, data.len(), &mut finder, sink);
}

/// Run LZ77 on the range `[start, end)` of `full_data`, streaming events to `sink`.
///
/// Positions in emitted events are absolute (offset from the start of `full_data`).
/// `finder` is updated in-place so it can be reused across consecutive blocks to
/// enable cross-block match history. Panics unless `start <= end <= full_data.len()`.
///
/// The parsing strategy is selected from `finder.cfg.strategy`:
/// - `Greedy | Fast | DFast` → greedy (take the first sufficient match)
/// - `Lazy` → 1-position lookahead before committing
/// - `Lazy2 | BtLazy2 | BtOpt | BtUltra | BtUltra2` → 2-position lookahead
pub fn parse_ranges(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    sink: impl ParseSink,
) {
    parse_ranges_with_rep(full_data, start, end, finder, [1, 4, 8], sink);
}

/// Sink wrapper used when splicing long-distance matches into a block parsed by the
/// underlying strategy: forwards sequences directly while holding trailing gap literals
/// so the immediately following LDM match absorbs them cleanly.
struct LdmGapSink<'a, S: ParseSink> {
    inner: &'a mut S,
    pending_lit_start: usize,
    rep: [usize; 3],
}

impl<S: ParseSink> ParseSink for LdmGapSink<'_, S> {
    #[inline]
    fn literals(&mut self, _lit_start: usize, _lit_end: usize) {
        // Hold trailing literals so the next match (or LDM match / tail flush) emits them.
    }

    #[inline]
    fn matched(&mut self, pos: usize, offset: usize, length: usize) {
        let lit_start = self.pending_lit_start;
        self.inner.sequence(lit_start, pos, offset, length);
        update_repcodes(&mut self.rep, offset, pos > lit_start);
        self.pending_lit_start = pos + length;
    }

    #[inline]
    fn sequence(&mut self, _lit_start: usize, lit_end: usize, offset: usize, length: usize) {
        self.matched(lit_end, offset, length);
    }
}

fn dispatch_strategy(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    sink: impl ParseSink,
) {
    match finder.cfg.strategy {
        Strategy::Fast => {
            parse_ranges_fast(full_data, start, end, finder, initial_rep[0], sink);
        }
        Strategy::DFast => {
            parse_ranges_dfast(full_data, start, end, finder, initial_rep[0], sink);
        }
        Strategy::Greedy => {
            parse_ranges_greedy(full_data, start, end, finder, initial_rep, sink);
        }
        Strategy::Lazy => {
            parse_ranges_lazy(full_data, start, end, finder, initial_rep, sink, 1);
        }
        Strategy::Lazy2 => {
            parse_ranges_lazy(full_data, start, end, finder, initial_rep, sink, 2);
        }
        Strategy::BtLazy2 => {
            parse_ranges_bt_lazy2(full_data, start, end, finder, initial_rep, sink);
        }
        Strategy::BtOpt | Strategy::BtUltra | Strategy::BtUltra2 => {
            parse_ranges_optimal(full_data, start, end, finder, initial_rep, sink);
        }
    }
}

/// Run LZ77 on `[start, end)` of `full_data` seeded with the frame's current repeat offsets.
///
/// # Panics
///
/// Panics unless `start <= end <= full_data.len()`.
pub fn parse_ranges_with_rep(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
) {
    // The parsers' `unsafe` code relies on this.
    assert!(
        start <= end && end <= full_data.len(),
        "invalid block range {start}..{end} for {} bytes",
        full_data.len()
    );
    // A dictionary can supply repeat offsets larger than the window, which decoders reject. Hide
    // them from the parser only: the encoder's own history still has to match the decoder's.
    // Offsets found later are always within the window, so this is the only place to check.
    let window_size = finder.window_size;
    let initial_rep = initial_rep.map(|offset| {
        if (1..=window_size).contains(&offset) {
            offset
        } else {
            usize::MAX
        }
    });
    if finder.ldm_enabled && end >= start + LDM_MIN_MATCH {
        let max_match = finder.cfg.max_match;
        if let Some(mut ldm) = finder.ldm.take() {
            ldm.find_block_matches(full_data, start, end, window_size, max_match);
            let has_matches = !ldm.matches.is_empty();
            if has_matches {
                let mut cur = start;
                let mut gap_sink = LdmGapSink {
                    inner: &mut sink,
                    pending_lit_start: start,
                    rep: initial_rep,
                };
                for &m in &ldm.matches {
                    if m.start > cur {
                        dispatch_strategy(
                            full_data,
                            cur,
                            m.start,
                            finder,
                            gap_sink.rep,
                            &mut gap_sink,
                        );
                    }
                    let lit_start = gap_sink.pending_lit_start;
                    gap_sink.inner.sequence(lit_start, m.start, m.offset, m.len);
                    update_repcodes(&mut gap_sink.rep, m.offset, m.start > lit_start);
                    cur = m.start + m.len;
                    gap_sink.pending_lit_start = cur;
                }
                let final_lit_start = gap_sink.pending_lit_start;
                let final_rep = gap_sink.rep;
                if cur < end {
                    let mut tail_sink = LdmGapSink {
                        inner: &mut sink,
                        pending_lit_start: final_lit_start,
                        rep: final_rep,
                    };
                    dispatch_strategy(full_data, cur, end, finder, tail_sink.rep, &mut tail_sink);
                    if tail_sink.pending_lit_start < end {
                        tail_sink.inner.literals(tail_sink.pending_lit_start, end);
                    }
                }
                finder.ldm = Some(ldm);
                return;
            }
            finder.ldm = Some(ldm);
        }
    }

    dispatch_strategy(full_data, start, end, finder, initial_rep, sink);
}

/// Update the 3 repeat-offset history registers per RFC 8878 §3.1.1.5.
#[inline(always)]
fn update_repcodes(rep: &mut [usize; 3], offset: usize, has_literals: bool) {
    if has_literals {
        if offset == rep[0] {
            return;
        }
        if offset == rep[1] {
            rep.swap(0, 1);
            return;
        }
        if offset == rep[2] {
            let o = rep[2];
            rep[2] = rep[1];
            rep[1] = rep[0];
            rep[0] = o;
            return;
        }
    } else if offset == rep[1] {
        rep.swap(0, 1);
        return;
    } else if offset == rep[2] {
        let o = rep[2];
        rep[2] = rep[1];
        rep[1] = rep[0];
        rep[0] = o;
        return;
    }
    rep[2] = rep[1];
    rep[1] = rep[0];
    rep[0] = offset;
}

/// Probe a single candidate repeat offset at `pos` using a preloaded `needle4`, returning a match if length >= 4.
#[inline(always)]
fn probe_rep_offset_u32(
    data: &[u8],
    pos: usize,
    end: usize,
    offset: usize,
    max_match: usize,
    needle4: u32,
) -> Option<Match> {
    if offset == 0 || pos < offset {
        return None;
    }
    let cand = pos - offset;
    if load_u32(data, cand) != needle4 {
        return None;
    }
    let max_len = (end - pos).min(max_match);
    let len = match_length(data, cand, pos, max_len);
    Some(Match {
        offset,
        length: len,
    })
}

/// Probe a single candidate repeat offset at `pos`, returning a match if length >= 4.
#[inline(always)]
fn probe_rep_offset(
    data: &[u8],
    pos: usize,
    end: usize,
    offset: usize,
    max_match: usize,
) -> Option<Match> {
    if offset == 0 || pos < offset || pos + 4 > end {
        return None;
    }
    probe_rep_offset_u32(data, pos, end, offset, max_match, load_u32(data, pos))
}

/// Compare two matches, giving repeat-offset matches a 1-bit offset cost advantage.
#[inline(always)]
fn prefer_match_rep(new: Match, new_is_rep: bool, old: Match, old_is_rep: bool) -> bool {
    let new_bits = if new_is_rep {
        1
    } else {
        offset_code_bits(new.offset) as i32
    };
    let old_bits = if old_is_rep {
        1
    } else {
        offset_code_bits(old.offset) as i32
    };
    4 * new.length as i32 > 4 * old.length as i32 + (new_bits - old_bits)
}

/// Choose the better of an optional hash match and an optional repeat-offset match at the same position.
#[inline(always)]
fn pick_best_candidate(hash_m: Option<Match>, rep_m: Option<Match>) -> Option<(Match, bool)> {
    match (hash_m, rep_m) {
        (Some(hm), Some(rm)) => {
            if prefer_match_rep(rm, true, hm, false) {
                Some((rm, true))
            } else {
                Some((hm, false))
            }
        }
        (None, Some(rm)) => Some((rm, true)),
        (Some(hm), None) => Some((hm, false)),
        (None, None) => None,
    }
}

/// Greedy LZ77: take the first match found at each position, with repcode probing.
fn parse_ranges_greedy(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    sink: impl ParseSink,
) {
    if finder.cfg.min_match == 5 {
        if finder.row_width_log == 4 {
            parse_ranges_greedy_m5::<true>(full_data, start, end, finder, initial_rep, sink);
        } else {
            parse_ranges_greedy_m5::<false>(full_data, start, end, finder, initial_rep, sink);
        }
        return;
    }
    parse_ranges_greedy_generic(full_data, start, end, finder, initial_rep, sink);
}

fn parse_ranges_greedy_m5<const ROW16: bool>(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
) {
    let data = &full_data[..end];
    let max_match = finder.cfg.max_match;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep = initial_rep;

    while pos + 8 <= end {
        let word = load_u64(data, pos);
        let active_rep = if pos > lit_start { rep[0] } else { rep[1] };
        let rep_m = probe_rep_offset_u32(data, pos, end, active_rep, max_match, word as u32);
        let chosen = if let Some(rm) = rep_m {
            if rm.length >= 12 {
                if ROW16 {
                    finder.row_insert16_word::<5>(word, pos);
                } else {
                    finder.row_insert32_word::<5>(word, pos);
                }
                Some((rm, true))
            } else {
                let min_len = (rm.length + 1).max(5);
                let hash_m = if ROW16 {
                    finder.row_find_match16_m5(data, pos, word, min_len)
                } else {
                    finder.row_find_match32_m5(data, pos, word, min_len)
                };
                pick_best_candidate(hash_m, Some(rm))
            }
        } else {
            let hash_m = if ROW16 {
                finder.row_find_match16_m5(data, pos, word, 5)
            } else {
                finder.row_find_match32_m5(data, pos, word, 5)
            };
            hash_m.map(|m| (m, false))
        };

        if let Some((mut m, is_rep)) = chosen {
            let mut m_pos = pos;
            while m_pos > lit_start
                && m_pos > m.offset
                && m.length < max_match
                // SAFETY: `m_pos <= pos < data.len()`, `m_pos > 0`, and `m_pos > m.offset`,
                // so both `m_pos - 1` and `m_pos - m.offset - 1` are in bounds.
                && unsafe {
                    *data.get_unchecked(m_pos - 1) == *data.get_unchecked(m_pos - m.offset - 1)
                }
            {
                if is_rep && m_pos - 1 == lit_start {
                    break;
                }
                m_pos -= 1;
                m.length += 1;
            }

            let has_lits = m_pos > lit_start;
            sink.sequence(lit_start, m_pos, m.offset, m.length);
            update_repcodes(&mut rep, m.offset, has_lits);

            let match_end = m_pos + m.length;
            let skip_start = pos + 1;
            if skip_start < match_end {
                finder.skip_m5::<ROW16>(data, skip_start, match_end - skip_start);
            }
            pos = match_end;
            lit_start = pos;
        } else {
            pos += 1;
        }
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

fn parse_ranges_greedy_generic(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
) {
    // Expose only data up to `end` so `data.len()` naturally bounds match lengths
    // to the current block while still allowing lookback into previous blocks.
    let data = &full_data[..end];
    let min_match = finder.cfg.min_match;
    let max_match = finder.cfg.max_match;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep = initial_rep;

    while pos < end {
        if pos + 4 > end {
            // Not enough bytes left in block for a match; emit tail as literals.
            break;
        }

        let active_rep = if pos > lit_start { rep[0] } else { rep[1] };
        let rep_m = probe_rep_offset(data, pos, end, active_rep, max_match);
        let chosen = if let Some(rm) = rep_m {
            if rm.length >= 12 {
                finder.row_insert(data, pos);
                Some((rm, true))
            } else {
                let hash_m = finder
                    .row_find_match(data, pos)
                    .filter(|m| m.length >= min_match);
                pick_best_candidate(hash_m, Some(rm))
            }
        } else {
            finder
                .row_find_match(data, pos)
                .filter(|m| m.length >= min_match)
                .map(|m| (m, false))
        };

        if let Some((mut m, is_rep)) = chosen {
            let mut m_pos = pos;
            while m_pos > lit_start
                && m_pos > m.offset
                && m.length < max_match
                // SAFETY: `m_pos <= pos < data.len()`, `m_pos > 0`, and `m_pos > m.offset`,
                // so both `m_pos - 1` and `m_pos - m.offset - 1` are in bounds.
                && unsafe {
                    *data.get_unchecked(m_pos - 1) == *data.get_unchecked(m_pos - m.offset - 1)
                }
            {
                if is_rep && m_pos - 1 == lit_start {
                    break;
                }
                m_pos -= 1;
                m.length += 1;
            }

            let has_lits = m_pos > lit_start;
            sink.sequence(lit_start, m_pos, m.offset, m.length);
            update_repcodes(&mut rep, m.offset, has_lits);

            let match_end = m_pos + m.length;
            let skip_start = pos + 1;
            if skip_start < match_end {
                finder.skip(data, skip_start, match_end - skip_start);
            }
            pos = match_end;
            lit_start = pos;
        } else {
            pos += 1;
        }
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

#[inline(always)]
fn hash_mml_const<const MIN_MATCH: usize>(word: u64, shift: u32) -> usize {
    match MIN_MATCH {
        0..=4 => ((word as u32 as u64).wrapping_mul(HASH_PRIME) >> shift) as usize,
        5 => (((word << 24).wrapping_mul(PRIME5BYTES)) >> shift) as usize,
        6 => (((word << 16).wrapping_mul(PRIME6BYTES)) >> shift) as usize,
        7 => (((word << 8).wrapping_mul(PRIME7BYTES)) >> shift) as usize,
        _ => (word.wrapping_mul(PRIME8BYTES) >> shift) as usize,
    }
}

/// Fast LZ77: single `min_match`-byte hash table + rep0 probe + backward extension.
///
/// Mirrors reference zstd's `ZSTD_compressBlock_fast_generic`:
/// - Hashes `min_match` bytes (5/6/7) to avoid short-prefix self-eviction.
/// - Checks `rep0` at `pos + 1` before hash lookup.
/// - Extends matches backward up to `lit_start` to recover skipped bytes.
/// - Advances misses by `step = 1 + ((pos - lit_start) >> 6)` (`kSearchStrength = 6`).
fn parse_ranges_fast(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep0: usize,
    sink: impl ParseSink,
) {
    if finder.cfg.target_length > 1 {
        parse_ranges_fast_accel::<7>(full_data, start, end, finder, initial_rep0, sink);
        return;
    }
    match finder.cfg.min_match {
        7 => parse_ranges_fast_impl::<7>(full_data, start, end, finder, initial_rep0, sink),
        6 => parse_ranges_fast_impl::<6>(full_data, start, end, finder, initial_rep0, sink),
        5 => parse_ranges_fast_impl::<5>(full_data, start, end, finder, initial_rep0, sink),
        _ => parse_ranges_fast_impl::<4>(full_data, start, end, finder, initial_rep0, sink),
    }
}

/// Ultra-fast accelerated LZ77 for negative levels (`-1..=-5`), mirroring `zstd --fast=N`.
///
/// Advances misses by `step = base_step + ((pos - lit_start) >> 5)` where `base_step` is
/// `cfg.target_length` (`2..=6`), trading modest ratio for maximum throughput.
fn parse_ranges_fast_accel<const MIN_MATCH: usize>(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep0: usize,
    mut sink: impl ParseSink,
) {
    let data = &full_data[..end];
    let window_size = finder.window_size;
    let max_match = finder.cfg.max_match;
    let hash_log = finder.cfg.hash_log;
    let base_step = finder.cfg.target_length.max(2);
    let shift = (64 - hash_log) as u32;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep0 = if initial_rep0 <= window_size {
        initial_rep0
    } else {
        usize::MAX
    };

    let hash_table = finder.hash_table.as_mut_slice();
    debug_assert_eq!(hash_table.len(), 1usize << hash_log);

    while pos + 8 <= end {
        let word = load_u64(data, pos);
        let h = hash_mml_const::<MIN_MATCH>(word, shift);
        // SAFETY: `shift == 64 - hash_log`, so `h < (1 << hash_log) == hash_table.len()`.
        let prev = unsafe { *hash_table.get_unchecked(h) };
        unsafe { *hash_table.get_unchecked_mut(h) = (pos + 1) as u32 };

        let rep_pos = pos + 1;
        if rep_pos >= rep0 && load_u32(data, rep_pos - rep0) == (word >> 8) as u32 {
            let max_len = (end - rep_pos).min(max_match);
            let len = match_length(data, rep_pos - rep0, rep_pos, max_len);
            sink.sequence(lit_start, rep_pos, rep0, len);
            let match_end = rep_pos + len;
            if match_end >= 2 && match_end - 2 + 8 <= end && len >= 8 {
                let p = match_end - 2;
                let h_end = hash_mml_const::<MIN_MATCH>(load_u64(data, p), shift);
                // SAFETY: `h_end < hash_table.len()`.
                unsafe { *hash_table.get_unchecked_mut(h_end) = (p + 1) as u32 };
            }
            pos = match_end;
            lit_start = pos;
            continue;
        }

        let min_pos = pos.saturating_sub(window_size);
        if prev != 0 {
            let cand = (prev - 1) as usize;
            if cand >= min_pos && cand < pos && load_u32(data, cand) == word as u32 {
                let mut m_pos = pos;
                let mut m_cand = cand;
                while m_pos > lit_start
                    && m_cand > 0
                    && (pos - m_pos) + 4 < max_match
                    // SAFETY: `0 < m_cand < m_pos <= pos < data.len()`.
                    && unsafe { *data.get_unchecked(m_pos - 1) == *data.get_unchecked(m_cand - 1) }
                {
                    m_pos -= 1;
                    m_cand -= 1;
                }
                let max_len = (end - m_pos).min(max_match);
                let len = match_length(data, m_cand, m_pos, max_len);
                let offset = m_pos - m_cand;
                sink.sequence(lit_start, m_pos, offset, len);
                rep0 = offset;

                let match_end = m_pos + len;
                if match_end >= 2 && match_end - 2 + 8 <= end {
                    let p2 = match_end - 2;
                    let h2 = hash_mml_const::<MIN_MATCH>(load_u64(data, p2), shift);
                    // SAFETY: `h2 < hash_table.len()`.
                    unsafe { *hash_table.get_unchecked_mut(h2) = (p2 + 1) as u32 };
                }
                pos = match_end;
                lit_start = pos;
                continue;
            }
        }

        let step = base_step + ((pos - lit_start) >> 5);
        pos += step;
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

fn parse_ranges_fast_impl<const MIN_MATCH: usize>(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep0: usize,
    mut sink: impl ParseSink,
) {
    let data = &full_data[..end];
    let window_size = finder.window_size;
    let max_match = finder.cfg.max_match;
    let hash_log = finder.cfg.hash_log;
    let shift = (64 - hash_log) as u32;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep0 = if initial_rep0 <= window_size {
        initial_rep0
    } else {
        usize::MAX
    };

    let hash_table = finder.hash_table.as_mut_slice();
    debug_assert_eq!(hash_table.len(), 1usize << hash_log);

    while pos + 8 <= end {
        let word = load_u64(data, pos);
        let h = hash_mml_const::<MIN_MATCH>(word, shift);
        // SAFETY: `shift == 64 - hash_log`, so `h < (1 << hash_log) == hash_table.len()`.
        let prev = unsafe { *hash_table.get_unchecked(h) };
        unsafe { *hash_table.get_unchecked_mut(h) = (pos + 1) as u32 };

        // Check repeat offset 0 at pos + 1 (reuses bytes 1..5 from `word`, guarantees lit_len >= 1).
        let rep_pos = pos + 1;
        if rep_pos >= rep0 && load_u32(data, rep_pos - rep0) == (word >> 8) as u32 {
            let max_len = (end - rep_pos).min(max_match);
            let len = match_length(data, rep_pos - rep0, rep_pos, max_len);
            sink.sequence(lit_start, rep_pos, rep0, len);
            let match_end = rep_pos + len;
            if match_end >= 2 && match_end - 2 + 8 <= end && len >= 6 {
                let p = match_end - 2;
                let h_end = hash_mml_const::<MIN_MATCH>(load_u64(data, p), shift);
                // SAFETY: `h_end < hash_table.len()`.
                unsafe { *hash_table.get_unchecked_mut(h_end) = (p + 1) as u32 };
            }
            pos = match_end;
            lit_start = pos;
            continue;
        }

        let min_pos = pos.saturating_sub(window_size);
        if prev != 0 {
            let cand = (prev - 1) as usize;
            if cand >= min_pos && cand < pos && load_u32(data, cand) == word as u32 {
                let mut m_pos = pos;
                let mut m_cand = cand;
                while m_pos > lit_start
                    && m_cand > 0
                    && (pos - m_pos) + 4 < max_match
                    // SAFETY: `0 < m_cand < m_pos <= pos < data.len()`.
                    && unsafe { *data.get_unchecked(m_pos - 1) == *data.get_unchecked(m_cand - 1) }
                {
                    m_pos -= 1;
                    m_cand -= 1;
                }
                let max_len = (end - m_pos).min(max_match);
                let len = match_length(data, m_cand, m_pos, max_len);
                let offset = m_pos - m_cand;
                sink.sequence(lit_start, m_pos, offset, len);
                rep0 = offset;

                let match_end = m_pos + len;
                if m_pos + 2 + 8 <= end && len >= 4 {
                    let p1 = m_pos + 2;
                    let h1 = hash_mml_const::<MIN_MATCH>(load_u64(data, p1), shift);
                    // SAFETY: `h1 < hash_table.len()`.
                    unsafe { *hash_table.get_unchecked_mut(h1) = (p1 + 1) as u32 };
                }
                if match_end >= 2 && match_end - 2 > m_pos + 2 && match_end - 2 + 8 <= end {
                    let p2 = match_end - 2;
                    let h2 = hash_mml_const::<MIN_MATCH>(load_u64(data, p2), shift);
                    // SAFETY: `h2 < hash_table.len()`.
                    unsafe { *hash_table.get_unchecked_mut(h2) = (p2 + 1) as u32 };
                }
                pos = match_end;
                lit_start = pos;
                continue;
            }
        }

        let step = 1 + ((pos - lit_start) >> FAST_SEARCH_STRENGTH);
        pos += step;
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

/// Double-fast LZ77: 8-byte long hash + `min_match`-byte short hash + `pos+1` long lookahead.
fn parse_ranges_dfast(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep0: usize,
    sink: impl ParseSink,
) {
    if finder.cfg.min_match == 5 {
        parse_ranges_dfast_impl::<5>(full_data, start, end, finder, initial_rep0, sink);
    } else {
        parse_ranges_dfast_impl::<4>(full_data, start, end, finder, initial_rep0, sink);
    }
}

fn parse_ranges_dfast_impl<const MIN_MATCH: usize>(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep0: usize,
    mut sink: impl ParseSink,
) {
    let data = &full_data[..end];
    let window_size = finder.window_size;
    let max_match = finder.cfg.max_match;
    let hash_log = finder.cfg.hash_log;
    let chain_log = finder.cfg.chain_log;
    let short_shift = (64 - hash_log) as u32;
    let long_shift = (64 - chain_log) as u32;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep0 = if initial_rep0 <= window_size {
        initial_rep0
    } else {
        usize::MAX
    };

    let hash_table = finder.hash_table.as_mut_slice();
    let long_table = finder.chain.as_mut_slice();
    debug_assert_eq!(hash_table.len(), 1usize << hash_log);
    debug_assert_eq!(long_table.len(), 1usize << chain_log);

    #[inline(always)]
    fn hash_long(word: u64, long_shift: u32) -> usize {
        (word.wrapping_mul(PRIME8BYTES) >> long_shift) as usize
    }

    while pos + 9 <= end {
        let word = load_u64(data, pos);
        let h_long = hash_long(word, long_shift);
        let h_short = hash_mml_const::<MIN_MATCH>(word, short_shift);
        // SAFETY: `h_long < (1 << chain_log) == long_table.len()` and `h_short < (1 << hash_log) == hash_table.len()`.
        let prev_long = unsafe { *long_table.get_unchecked(h_long) };
        let prev_short = unsafe { *hash_table.get_unchecked(h_short) };
        unsafe {
            *long_table.get_unchecked_mut(h_long) = (pos + 1) as u32;
            *hash_table.get_unchecked_mut(h_short) = (pos + 1) as u32;
        }

        // 1. Check repeat offset 0 at pos + 1 (reuses bytes 1..5 from `word`).
        let rep_pos = pos + 1;
        if rep_pos >= rep0 && load_u32(data, rep_pos - rep0) == (word >> 8) as u32 {
            let max_len = (end - rep_pos).min(max_match);
            let len = match_length(data, rep_pos - rep0, rep_pos, max_len);
            sink.sequence(lit_start, rep_pos, rep0, len);
            let match_end = rep_pos + len;
            if match_end >= 2 && match_end - 2 + 8 <= end {
                let p = match_end - 2;
                let w = load_u64(data, p);
                // SAFETY: Hash shifts produce indices `< hash_table.len()` and `< long_table.len()`.
                unsafe {
                    *hash_table.get_unchecked_mut(hash_mml_const::<MIN_MATCH>(w, short_shift)) =
                        (p + 1) as u32;
                    *long_table.get_unchecked_mut(hash_long(w, long_shift)) = (p + 1) as u32;
                }
            }
            pos = match_end;
            lit_start = pos;
            continue;
        }

        // 2. Check long (8-byte) hash match at pos.
        let min_pos = pos.saturating_sub(window_size);
        let mut chosen: Option<(usize, usize)> = None;
        if prev_long != 0 {
            let cand_long = (prev_long - 1) as usize;
            if cand_long >= min_pos && cand_long < pos && load_u32(data, cand_long) == word as u32 {
                chosen = Some((pos, cand_long));
            }
        }
        if chosen.is_none() && prev_short != 0 {
            // 3. Check short (5-byte) hash match at pos.
            let cand_short = (prev_short - 1) as usize;
            if cand_short >= min_pos
                && cand_short < pos
                && load_u32(data, cand_short) == word as u32
            {
                let pos1 = pos + 1;
                let word1 = load_u64(data, pos1);
                let h_long1 = hash_long(word1, long_shift);
                // SAFETY: `h_long1 < long_table.len()`.
                let prev_long1 = unsafe { *long_table.get_unchecked(h_long1) };
                unsafe { *long_table.get_unchecked_mut(h_long1) = (pos1 + 1) as u32 };
                let min_pos1 = pos1.saturating_sub(window_size);
                if prev_long1 != 0 {
                    let cand_long1 = (prev_long1 - 1) as usize;
                    if cand_long1 >= min_pos1
                        && cand_long1 < pos1
                        && load_u32(data, cand_long1) == word1 as u32
                    {
                        chosen = Some((pos1, cand_long1));
                    }
                }
                if chosen.is_none() {
                    chosen = Some((pos, cand_short));
                }
            }
        }

        if let Some((mut m_pos, mut m_cand)) = chosen {
            let orig_pos = m_pos;
            while m_pos > lit_start
                && m_cand > 0
                && (orig_pos - m_pos) + 4 < max_match
                // SAFETY: `0 < m_cand < m_pos <= pos + 1 < data.len()`.
                && unsafe { *data.get_unchecked(m_pos - 1) == *data.get_unchecked(m_cand - 1) }
            {
                m_pos -= 1;
                m_cand -= 1;
            }
            let max_len = (end - m_pos).min(max_match);
            let len = match_length(data, m_cand, m_pos, max_len);
            let offset = m_pos - m_cand;
            sink.sequence(lit_start, m_pos, offset, len);
            rep0 = offset;

            let match_end = m_pos + len;
            if m_pos + 2 < match_end && m_pos + 2 + 8 <= end {
                let p = m_pos + 2;
                let w = load_u64(data, p);
                // SAFETY: Hash shifts produce indices `< hash_table.len()` and `< long_table.len()`.
                unsafe {
                    *hash_table.get_unchecked_mut(hash_mml_const::<MIN_MATCH>(w, short_shift)) =
                        (p + 1) as u32;
                    *long_table.get_unchecked_mut(hash_long(w, long_shift)) = (p + 1) as u32;
                }
            }
            if match_end >= 2 && match_end - 2 > m_pos + 2 && match_end - 2 + 8 <= end {
                let p = match_end - 2;
                let w = load_u64(data, p);
                // SAFETY: Hash shifts produce indices `< hash_table.len()` and `< long_table.len()`.
                unsafe {
                    *hash_table.get_unchecked_mut(hash_mml_const::<MIN_MATCH>(w, short_shift)) =
                        (p + 1) as u32;
                    *long_table.get_unchecked_mut(hash_long(w, long_shift)) = (p + 1) as u32;
                }
            }
            pos = match_end;
            lit_start = pos;
            continue;
        }

        let step = 1 + ((pos - lit_start) >> FAST_SEARCH_STRENGTH);
        pos += step;
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

/// Lazy LZ77: try 1 or 2 lookahead positions before committing to a match.
///
/// `max_lookahead` is 1 for `Lazy` and 2 for `Lazy2` (and BT strategies until Step 5).
///
/// At each position P, the encoder:
/// 1. Finds match M0 at P (greedy candidate).
/// 2. Finds match M1 at P+1 (and M2 at P+2 for lazy2).
/// 3. If a later match is better (per `prefer_match`), emit P as a literal and
///    use the later match instead.
///
/// When a match exceeds `target_length` (and target_length > 0), it is accepted
/// immediately without lookahead.
///
/// **Insert discipline**: `find_match` always inserts the queried position. After
/// choosing `best_pos`, positions `pos..=pos+lookahead_called` are already in the
/// hash table. The skip call starts from `pos+lookahead_called+1` to avoid
/// double-inserting positions (which would create self-loops in the chain).
fn parse_ranges_lazy(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    sink: impl ParseSink,
    max_lookahead: usize,
) {
    if finder.cfg.min_match == 5 {
        match (finder.row_width_log == 4, max_lookahead) {
            (true, 1) => {
                parse_ranges_lazy_m5::<true, 1>(full_data, start, end, finder, initial_rep, sink)
            }
            (true, _) => {
                parse_ranges_lazy_m5::<true, 2>(full_data, start, end, finder, initial_rep, sink)
            }
            (false, 1) => {
                parse_ranges_lazy_m5::<false, 1>(full_data, start, end, finder, initial_rep, sink)
            }
            (false, _) => {
                parse_ranges_lazy_m5::<false, 2>(full_data, start, end, finder, initial_rep, sink)
            }
        }
        return;
    }
    parse_ranges_lazy_generic(
        full_data,
        start,
        end,
        finder,
        initial_rep,
        sink,
        max_lookahead,
    );
}

fn parse_ranges_lazy_m5<const ROW16: bool, const MAX_LA: usize>(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
) {
    let data = &full_data[..end];
    let early_accept = finder.cfg.target_length.max(64);
    let max_match = finder.cfg.max_match;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep = initial_rep;

    while pos + 8 <= end {
        let word = load_u64(data, pos);
        let active_rep = if pos > lit_start { rep[0] } else { rep[1] };
        let rep0_m = probe_rep_offset_u32(data, pos, end, active_rep, max_match, word as u32);
        let chosen = if let Some(rm) = rep0_m {
            if rm.length >= early_accept {
                if ROW16 {
                    finder.row_insert16_word::<5>(word, pos);
                } else {
                    finder.row_insert32_word::<5>(word, pos);
                }
                Some((rm, true))
            } else {
                let min_len = (rm.length + 1).max(5);
                let hash0_m = if ROW16 {
                    finder.row_find_match16_m5(data, pos, word, min_len)
                } else {
                    finder.row_find_match32_m5(data, pos, word, min_len)
                };
                pick_best_candidate(hash0_m, Some(rm))
            }
        } else {
            let hash0_m = if ROW16 {
                finder.row_find_match16_m5(data, pos, word, 5)
            } else {
                finder.row_find_match32_m5(data, pos, word, 5)
            };
            hash0_m.map(|m| (m, false))
        };

        let Some((mut best, mut best_is_rep)) = chosen else {
            pos += 1;
            continue;
        };

        let mut best_pos = pos;
        let mut last_inserted = pos;

        // Cascading lazy lookahead: keep advancing as long as pos+1..=pos+MAX_LA improves best.
        while best.length < early_accept {
            let mut improved = false;
            let best_bits = if best_is_rep {
                1usize
            } else {
                offset_code_bits(best.offset)
            };
            let base_min_needed = (best.length + 1).saturating_sub(best_bits >> 2).max(5);
            for la in 1..=MAX_LA {
                let cand_pos = best_pos + la;
                if cand_pos + 8 > end {
                    break;
                }
                let cand_word = load_u64(data, cand_pos);
                let rep_m =
                    probe_rep_offset_u32(data, cand_pos, end, rep[0], max_match, cand_word as u32);
                let cand_choice = if let Some(rm) = rep_m {
                    if rm.length >= early_accept {
                        if ROW16 {
                            finder.row_insert16_word::<5>(cand_word, cand_pos);
                        } else {
                            finder.row_insert32_word::<5>(cand_word, cand_pos);
                        }
                        Some((rm, true))
                    } else {
                        let min_needed = base_min_needed.max(rm.length + 1);
                        let hash_m = if ROW16 {
                            finder.row_find_match16_m5(data, cand_pos, cand_word, min_needed)
                        } else {
                            finder.row_find_match32_m5(data, cand_pos, cand_word, min_needed)
                        };
                        pick_best_candidate(hash_m, Some(rm))
                    }
                } else {
                    let hash_m = if ROW16 {
                        finder.row_find_match16_m5(data, cand_pos, cand_word, base_min_needed)
                    } else {
                        finder.row_find_match32_m5(data, cand_pos, cand_word, base_min_needed)
                    };
                    hash_m.map(|m| (m, false))
                };
                last_inserted = cand_pos;
                if let Some((cand, cand_is_rep)) = cand_choice
                    && prefer_match_rep(cand, cand_is_rep, best, best_is_rep)
                {
                    best = cand;
                    best_pos = cand_pos;
                    best_is_rep = cand_is_rep;
                    improved = true;
                    break;
                }
            }
            if !improved {
                break;
            }
        }

        // Backward extension recovers literals already covered by the winning match.
        while best_pos > lit_start
            && best_pos > best.offset
            && best.length < max_match
            // SAFETY: `0 < best_pos < data.len()` and `best_pos > best.offset`.
            && unsafe {
                *data.get_unchecked(best_pos - 1)
                    == *data.get_unchecked(best_pos - best.offset - 1)
            }
        {
            if best_is_rep && best_pos - 1 == lit_start {
                break;
            }
            best_pos -= 1;
            best.length += 1;
        }

        let has_lits = lit_start < best_pos;
        sink.sequence(lit_start, best_pos, best.offset, best.length);
        update_repcodes(&mut rep, best.offset, has_lits);

        let skip_start = (last_inserted + 1).max(best_pos + 1);
        let match_end = best_pos + best.length;
        if skip_start < match_end {
            finder.skip_m5::<ROW16>(data, skip_start, match_end - skip_start);
        }
        pos = match_end;
        lit_start = pos;
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

fn parse_ranges_lazy_generic(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
    max_lookahead: usize,
) {
    let data = &full_data[..end];
    let early_accept = finder.cfg.target_length.max(64);
    let max_match = finder.cfg.max_match;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep = initial_rep;

    while pos < end {
        if pos + 4 > end {
            break;
        }

        let active_rep = if pos > lit_start { rep[0] } else { rep[1] };
        let rep0_m = probe_rep_offset(data, pos, end, active_rep, max_match);
        let hash0_m = finder.row_find_match(data, pos);
        let Some((mut best, mut best_is_rep)) = pick_best_candidate(hash0_m, rep0_m) else {
            pos += 1;
            continue;
        };

        let mut best_pos = pos;
        let mut last_inserted = pos;

        // Cascading lazy lookahead: keep advancing as long as pos+1..=pos+max_lookahead improves best.
        while best.length < early_accept {
            let mut improved = false;
            for la in 1..=max_lookahead {
                let cand_pos = best_pos + la;
                if cand_pos + 4 > end {
                    break;
                }
                let hash_m = finder.row_find_match(data, cand_pos);
                last_inserted = cand_pos;
                // cand_pos > best_pos >= lit_start so rep[0] is always valid here.
                let rep_m = probe_rep_offset(data, cand_pos, end, rep[0], max_match);
                if let Some((cand, cand_is_rep)) = pick_best_candidate(hash_m, rep_m)
                    && prefer_match_rep(cand, cand_is_rep, best, best_is_rep)
                {
                    best = cand;
                    best_pos = cand_pos;
                    best_is_rep = cand_is_rep;
                    improved = true;
                    break;
                }
            }
            if !improved {
                break;
            }
        }

        // Backward extension recovers literals already covered by the winning match.
        while best_pos > lit_start
            && best_pos > best.offset
            && best.length < max_match
            // SAFETY: `0 < best_pos < data.len()` and `best_pos > best.offset`.
            && unsafe {
                *data.get_unchecked(best_pos - 1)
                    == *data.get_unchecked(best_pos - best.offset - 1)
            }
        {
            if best_is_rep && best_pos - 1 == lit_start {
                break;
            }
            best_pos -= 1;
            best.length += 1;
        }

        let has_lits = lit_start < best_pos;
        sink.sequence(lit_start, best_pos, best.offset, best.length);
        update_repcodes(&mut rep, best.offset, has_lits);

        let skip_start = (last_inserted + 1).max(best_pos + 1);
        let match_end = best_pos + best.length;
        if skip_start < match_end {
            finder.skip(data, skip_start, match_end - skip_start);
        }
        pos = match_end;
        lit_start = pos;
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

/// BT + lazy2: binary-tree match finding with cascading 2-position lookahead,
/// repeat-offset probing, backward extension, and bounded interior BT inserts.
fn parse_ranges_bt_lazy2(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
) {
    let data = &full_data[..end];
    let early_accept = finder.cfg.target_length.max(64);
    let max_match = finder.cfg.max_match;
    let mut pos = start;
    let mut lit_start = start;
    let mut rep = initial_rep;

    while pos < end {
        if pos + 4 > end {
            break;
        }

        let active_rep = if pos > lit_start { rep[0] } else { rep[1] };
        let rep0_m = probe_rep_offset(data, pos, end, active_rep, max_match);
        let bt0_m = finder.bt_find_insert_bounded(full_data, end, pos);
        let Some((mut best, mut best_is_rep)) = pick_best_candidate(bt0_m, rep0_m) else {
            pos += 1;
            continue;
        };

        let mut best_pos = pos;

        while best.length < early_accept {
            let mut improved = false;
            for la in 1..=2usize {
                let cand_pos = best_pos + la;
                if cand_pos + 4 > end {
                    break;
                }
                let bt_m = finder.bt_find_insert_bounded(full_data, end, cand_pos);
                let rep_m = probe_rep_offset(data, cand_pos, end, rep[0], max_match);
                if let Some((cand, cand_is_rep)) = pick_best_candidate(bt_m, rep_m)
                    && prefer_match_rep(cand, cand_is_rep, best, best_is_rep)
                {
                    best = cand;
                    best_pos = cand_pos;
                    best_is_rep = cand_is_rep;
                    improved = true;
                    break;
                }
            }
            if !improved {
                break;
            }
        }

        while best_pos > lit_start
            && best_pos > best.offset
            && best.length < max_match
            // SAFETY: `0 < best_pos < data.len()` and `best_pos > best.offset`.
            && unsafe {
                *data.get_unchecked(best_pos - 1)
                    == *data.get_unchecked(best_pos - best.offset - 1)
            }
        {
            if best_is_rep && best_pos - 1 == lit_start {
                break;
            }
            best_pos -= 1;
            best.length += 1;
        }

        let has_lits = lit_start < best_pos;
        if has_lits {
            sink.literals(lit_start, best_pos);
        }
        sink.matched(best_pos, best.offset, best.length);
        update_repcodes(&mut rep, best.offset, has_lits);

        pos = best_pos + best.length;
        lit_start = pos;
    }

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

/// Maximum DP window size for the optimal parser (mirrors `ZSTD_OPT_NUM`).
const OPT_NUM: usize = 4096;

/// Update repeat-offset history for an emitted match (mirrors zstd sequence state machine).
///
/// Returns `(next_rep, rep_code)` where `rep_code` is `1..=3` for repeat offsets or `0` for normal.
#[inline(always)]
fn advance_rep_with_code(rep: [u32; 3], offset: u32, lit_len: u32) -> ([u32; 3], u8) {
    if lit_len == 0 {
        if offset == rep[1] {
            return ([rep[1], rep[0], rep[2]], 1);
        }
        if offset == rep[2] {
            return ([rep[2], rep[0], rep[1]], 2);
        }
        if offset + 1 == rep[0] && rep[0] > 1 {
            return ([rep[0] - 1, rep[0], rep[1]], 3);
        }
    } else {
        if offset == rep[0] {
            return (rep, 1);
        }
        if offset == rep[1] {
            return ([rep[1], rep[0], rep[2]], 2);
        }
        if offset == rep[2] {
            return ([rep[2], rep[0], rep[1]], 3);
        }
    }
    ([offset, rep[0], rep[1]], 0)
}

/// Probe the 3 active repeat offsets at `abs_pos`, returning `(reps, count, best_len, best_off)`.
#[inline(always)]
fn probe_opt_repcodes(
    data: &[u8],
    abs_pos: usize,
    rem: usize,
    rep: [u32; 3],
    lits: u32,
    window_size: usize,
) -> ([(u32, usize, u8); 3], usize, usize, usize) {
    let mut found = [(0u32, 0usize, 0u8); 3];
    let mut count = 0usize;
    let mut best_len = 0usize;
    let mut best_off = 0usize;
    if rem < 3 {
        return (found, 0, 0, 0);
    }
    let candidates: [(u32, u8); 3] = if lits == 0 {
        [(rep[1], 1), (rep[2], 2), (rep[0].saturating_sub(1), 3)]
    } else {
        [(rep[0], 1), (rep[1], 2), (rep[2], 3)]
    };
    let d_ptr = data.as_ptr();
    // SAFETY: `rem >= 3` and `rem <= data.len() - abs_pos`, so `abs_pos + 2 < data.len()`.
    let b0 = unsafe { *d_ptr.add(abs_pos) };
    let b1 = unsafe { *d_ptr.add(abs_pos + 1) };
    let b2 = unsafe { *d_ptr.add(abs_pos + 2) };
    for &(rep_off_u32, rep_code) in &candidates {
        let rep_off = rep_off_u32 as usize;
        if rep_off == 0 || rep_off > abs_pos || rep_off > window_size {
            continue;
        }
        let cand_pos = abs_pos - rep_off;
        // SAFETY: `cand_pos < abs_pos` and `abs_pos + 2 < data.len()`, so `cand_pos + 2 < data.len()`.
        if unsafe {
            *d_ptr.add(cand_pos) != b0
                || *d_ptr.add(cand_pos + 1) != b1
                || *d_ptr.add(cand_pos + 2) != b2
        } {
            continue;
        }
        let rlen = match_length_from(data, cand_pos, abs_pos, 3, rem);
        found[count] = (rep_off_u32, rlen, rep_code);
        count += 1;
        if rlen > best_len {
            best_len = rlen;
            best_off = rep_off;
        }
    }
    (found, count, best_len, best_off)
}

/// Cost-based optimal parser: online natural-cut-point `ZSTD_OPT_NUM=4096` DP with
/// apples-to-apples `ll_price` potential, precomputed price LUTs, and repcode-first BT pruning.
fn parse_ranges_optimal(
    full_data: &[u8],
    start: usize,
    end: usize,
    finder: &mut MatchFinder,
    initial_rep: [usize; 3],
    mut sink: impl ParseSink,
) {
    const INF: u32 = u32::MAX / 2;

    let data = &full_data[..end];
    let target_length = finder.cfg.target_length;
    let sufficient_len = if target_length > 0 {
        target_length.min(OPT_NUM - 1)
    } else {
        OPT_NUM - 1
    };
    let window_size = finder.window_size;
    let max_match = finder.cfg.max_match;

    if !finder.opt_prices.has_dynamic_lits {
        finder
            .opt_prices
            .seed_lits_from_block(&full_data[start..end]);
    }
    let prices = finder.opt_prices.clone();
    let ll0_price = prices.ll_price(0);

    let mut scratch = core::mem::take(&mut finder.opt_scratch);
    scratch.cand_buf.clear();
    if scratch.dp.len() < OPT_NUM + 1 {
        scratch.dp.resize(OPT_NUM + 1, DpNode::default());
    }
    scratch.path.clear();

    let mut pos = start;
    let mut lit_start = start;
    let mut cur_rep = [
        initial_rep[0] as u32,
        initial_rep[1] as u32,
        initial_rep[2] as u32,
    ];

    #[inline]
    fn backtrack_emit(
        anchor: usize,
        end_idx: usize,
        dp: &[DpNode],
        path: &mut Vec<(usize, usize, usize)>,
        lit_start: &mut usize,
        sink: &mut impl ParseSink,
    ) {
        if end_idx == 0 {
            return;
        }
        path.clear();
        let mut c = end_idx;
        while c > 0 {
            // SAFETY: `c <= end_idx <= OPT_NUM < dp.len()`.
            let node = unsafe { *dp.get_unchecked(c) };
            let len = node.len as usize;
            if len == 0 {
                c -= 1;
            } else {
                path.push((c - len, len, node.off as usize));
                c -= len;
            }
        }
        for &(chunk_pos, len, off) in path.iter().rev() {
            let abs_pos = anchor + chunk_pos;
            if *lit_start < abs_pos {
                sink.literals(*lit_start, abs_pos);
            }
            sink.matched(abs_pos, off, len);
            *lit_start = abs_pos + len;
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn relax_position(
        i: usize,
        p: u32,
        rep_i: [u32; 3],
        lits_i: u32,
        dp_rem: usize,
        reps: &[(u32, usize, u8); 3],
        rep_count: usize,
        bt_cands: &[Match],
        prices: &OptPrices,
        ll0_price: u32,
        dp: &mut [DpNode],
    ) {
        let base_seq_price = p + ll0_price;
        let mut best_rep_len = 0usize;

        for &(rep_off_u32, rlen_full, rep_code) in &reps[..rep_count] {
            let rlen = rlen_full.min(dp_rem);
            if rlen < 3 {
                continue;
            }
            if rlen > best_rep_len {
                best_rep_len = rlen;
            }
            let (next_rep, _) = advance_rep_with_code(rep_i, rep_off_u32, lits_i);
            let fixed_cost = base_seq_price + prices.of_price(rep_off_u32 as usize, rep_code);
            for len in 3..=rlen {
                let mp = fixed_cost + prices.ml_price(len);
                // SAFETY: `len <= rlen <= dp_rem == dp_max - i`, so `i + len <= dp_max <= OPT_NUM < dp.len()`.
                let dst = unsafe { dp.get_unchecked_mut(i + len) };
                if mp < dst.price {
                    *dst = DpNode {
                        price: mp,
                        len: len as u32,
                        off: rep_off_u32,
                        lits: 0,
                        rep: next_rep,
                    };
                }
            }
        }

        let mut prev_len = best_rep_len.max(2);
        for m in bt_cands {
            let capped = m.length.min(dp_rem);
            if capped <= prev_len {
                continue;
            }
            let off_u32 = m.offset as u32;
            let (next_rep, rep_code) = advance_rep_with_code(rep_i, off_u32, lits_i);
            let len_lo = if rep_code != 0 {
                3
            } else {
                (prev_len + 1).max(3)
            };
            let fixed_cost = base_seq_price + prices.of_price(m.offset, rep_code);
            for len in len_lo..=capped {
                let mp = fixed_cost + prices.ml_price(len);
                // SAFETY: `len <= capped <= dp_rem == dp_max - i`, so `i + len <= dp_max <= OPT_NUM < dp.len()`.
                let dst = unsafe { dp.get_unchecked_mut(i + len) };
                if mp < dst.price {
                    *dst = DpNode {
                        price: mp,
                        len: len as u32,
                        off: off_u32,
                        lits: 0,
                        rep: next_rep,
                    };
                }
            }
            prev_len = capped;
        }
    }

    while pos + 4 <= end {
        let rem0 = (end - pos).min(max_match);
        let lits0 = (pos - lit_start) as u32;

        // 1. Repcode probe first: immediate early-accept if >= sufficient_len (skips BT search!)
        let (reps0, rep_cnt0, best_rep_len0, best_rep_off0) =
            probe_opt_repcodes(data, pos, rem0, cur_rep, lits0, window_size);
        if best_rep_len0 >= sufficient_len {
            if lit_start < pos {
                sink.literals(lit_start, pos);
            }
            sink.matched(pos, best_rep_off0, best_rep_len0);
            cur_rep = advance_rep_with_code(cur_rep, best_rep_off0 as u32, lits0).0;
            pos += best_rep_len0;
            lit_start = pos;
            continue;
        }

        // 2. BT Pareto-optimal matches strictly longer than best_rep_len0
        scratch.cand_buf.clear();
        let bt_best0 =
            finder.bt_get_all_matches(full_data, end, pos, best_rep_len0, &mut scratch.cand_buf);
        if bt_best0 >= sufficient_len {
            let long_m = *scratch.cand_buf.last().unwrap();
            if lit_start < pos {
                sink.literals(lit_start, pos);
            }
            sink.matched(pos, long_m.offset, long_m.length);
            cur_rep = advance_rep_with_code(cur_rep, long_m.offset as u32, lits0).0;
            pos += long_m.length;
            lit_start = pos;
            continue;
        }

        let max_len0 = bt_best0.max(best_rep_len0);
        if max_len0 < 3 {
            pos += 1;
            continue;
        }

        // 3. Start online natural-cut-point DP window anchored at `pos`
        let anchor = pos;
        let dp_max = (end - anchor).min(OPT_NUM);
        let mut last_pos = max_len0.min(dp_max);
        let dp = &mut scratch.dp;

        let p0 = prices.ll_price(lits0 as usize);
        dp[0] = DpNode {
            price: p0,
            len: 0,
            off: 0,
            lits: lits0,
            rep: cur_rep,
        };
        for node in &mut dp[1..=last_pos] {
            node.price = INF;
        }

        // Literal transition 0 -> 1
        // SAFETY: `anchor == pos` and loop condition guarantees `pos + 4 <= end == data.len()`.
        let lp0 = prices.lit_cost[unsafe { *data.get_unchecked(anchor) } as usize]
            + prices.ll_price((lits0 + 1) as usize);
        dp[1] = DpNode {
            price: lp0,
            len: 0,
            off: 0,
            lits: lits0 + 1,
            rep: cur_rep,
        };

        // Match transitions from 0
        relax_position(
            0,
            p0,
            cur_rep,
            lits0,
            dp_max,
            &reps0,
            rep_cnt0,
            &scratch.cand_buf,
            &prices,
            ll0_price,
            dp,
        );

        let mut cur = 1usize;
        let mut broke_on_long = false;
        while cur < last_pos {
            // SAFETY: `cur < last_pos <= dp_max <= OPT_NUM < dp.len()`.
            let node = unsafe { *dp.get_unchecked(cur) };
            let p = node.price;
            if p == INF {
                cur += 1;
                continue;
            }
            let abs_pos = anchor + cur;
            let rep_i = node.rep;
            let lits_i = node.lits;

            // Literal transition cur -> cur + 1 (apples-to-apples ll_price potential)
            let base_p = p - prices.ll_price(lits_i as usize);
            // SAFETY: `abs_pos == anchor + cur < anchor + last_pos <= end == data.len()`.
            let lp = base_p
                + prices.lit_cost[unsafe { *data.get_unchecked(abs_pos) } as usize]
                + prices.ll_price((lits_i + 1) as usize);
            // SAFETY: `cur + 1 <= last_pos <= dp_max <= OPT_NUM < dp.len()`.
            let dst1 = unsafe { dp.get_unchecked_mut(cur + 1) };
            if lp < dst1.price {
                *dst1 = DpNode {
                    price: lp,
                    len: 0,
                    off: 0,
                    lits: lits_i + 1,
                    rep: rep_i,
                };
            }

            let rem = (end - abs_pos).min(max_match);
            let dp_rem = dp_max - cur;
            if rem < 3 || dp_rem < 3 {
                cur += 1;
                continue;
            }

            // Repcodes at cur
            let (reps, rep_cnt, best_rep_len, best_rep_off) =
                probe_opt_repcodes(data, abs_pos, rem, rep_i, lits_i, window_size);
            if best_rep_len >= sufficient_len {
                backtrack_emit(
                    anchor,
                    cur,
                    dp,
                    &mut scratch.path,
                    &mut lit_start,
                    &mut sink,
                );
                if lit_start < abs_pos {
                    sink.literals(lit_start, abs_pos);
                }
                sink.matched(abs_pos, best_rep_off, best_rep_len);
                cur_rep = advance_rep_with_code(rep_i, best_rep_off as u32, lits_i).0;
                pos = abs_pos + best_rep_len;
                lit_start = pos;
                broke_on_long = true;
                break;
            }

            // BT candidates at cur
            scratch.cand_buf.clear();
            let bt_best = if abs_pos + 4 <= end {
                finder.bt_get_all_matches(
                    full_data,
                    end,
                    abs_pos,
                    best_rep_len,
                    &mut scratch.cand_buf,
                )
            } else {
                0
            };
            if bt_best >= sufficient_len {
                let long_m = *scratch.cand_buf.last().unwrap();
                backtrack_emit(
                    anchor,
                    cur,
                    dp,
                    &mut scratch.path,
                    &mut lit_start,
                    &mut sink,
                );
                if lit_start < abs_pos {
                    sink.literals(lit_start, abs_pos);
                }
                sink.matched(abs_pos, long_m.offset, long_m.length);
                cur_rep = advance_rep_with_code(rep_i, long_m.offset as u32, lits_i).0;
                pos = abs_pos + long_m.length;
                lit_start = pos;
                broke_on_long = true;
                break;
            }

            let best_here = bt_best.max(best_rep_len).min(dp_rem);
            if best_here >= 3 {
                let new_last = cur + best_here;
                if new_last > last_pos {
                    for n in &mut dp[last_pos + 1..=new_last] {
                        n.price = INF;
                    }
                    last_pos = new_last;
                }
                relax_position(
                    cur,
                    p,
                    rep_i,
                    lits_i,
                    dp_rem,
                    &reps,
                    rep_cnt,
                    &scratch.cand_buf,
                    &prices,
                    ll0_price,
                    dp,
                );
            }

            cur += 1;
        }

        if !broke_on_long {
            backtrack_emit(
                anchor,
                last_pos,
                dp,
                &mut scratch.path,
                &mut lit_start,
                &mut sink,
            );
            cur_rep = dp[last_pos].rep;
            pos = anchor + last_pos;
        }
    }

    finder.opt_scratch = scratch;

    if lit_start < end {
        sink.literals(lit_start, end);
    }
}

/// Returns true if `new_match` is preferable to `old_match`.
///
/// Prefers the new match when its length advantage (weighted 4×) outweighs the
/// additional offset cost (in offset-code bits). This matches the reference zstd
/// lazy-matching heuristic.
#[inline]
fn prefer_match(new: Match, old: Match) -> bool {
    let new_bits = offset_code_bits(new.offset) as i32;
    let old_bits = offset_code_bits(old.offset) as i32;
    4 * new.length as i32 > 4 * old.length as i32 + (new_bits - old_bits)
}

/// Number of bits needed to encode the offset (= floor(log2(offset + 3)) + 1).
#[inline]
fn offset_code_bits(offset: usize) -> usize {
    let raw = offset + 3;
    (usize::BITS - raw.leading_zeros()) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn test_no_match_on_random_data() {
        let data: Vec<u8> = (0..128).map(|i| (i * 37 + 11) as u8).collect();
        let events = parse(&data, &MatchConfig::default());
        // Should mostly be literals
        let literal_bytes: usize = events
            .iter()
            .filter_map(|e| {
                if let Event::Literals(s, end) = e {
                    Some(end - s)
                } else {
                    None
                }
            })
            .sum();
        assert!(literal_bytes > 0);
    }

    #[test]
    fn test_match_on_repetitive_data() {
        let data = b"abcabcabcabcabcabcabcabc".repeat(4);
        let events = parse(&data, &MatchConfig::default());
        let has_match = events.iter().any(|e| matches!(e, Event::Match { .. }));
        assert!(has_match, "should find matches in repetitive data");
    }

    /// Expected params for each level: (window_log, chain_log, hash_log, search_log, min_match, target_length)
    #[rustfmt::skip]
    const LEVEL_PARAMS: &[(usize, usize, usize, usize, usize, usize)] = &[
        (19, 13, 14, 1, 7,   0),  // 1
        (20, 15, 16, 1, 6,   0),  // 2
        (21, 16, 17, 1, 5,   0),  // 3
        (21, 18, 18, 1, 5,   0),  // 4
        (21, 18, 19, 3, 5,   2),  // 5
        (21, 18, 19, 3, 5,   4),  // 6
        (21, 19, 20, 4, 5,   8),  // 7
        (21, 19, 20, 4, 5,  16),  // 8
        (22, 20, 21, 4, 5,  16),  // 9
        (22, 21, 22, 5, 5,  16),  // 10
        (22, 21, 22, 6, 5,  16),  // 11
        (22, 22, 23, 6, 5,  32),  // 12
        (22, 22, 22, 4, 5,  32),  // 13
        (22, 22, 23, 5, 5,  32),  // 14
        (22, 23, 23, 6, 5,  32),  // 15
        (22, 22, 22, 5, 5,  48),  // 16
        (23, 23, 22, 5, 4,  64),  // 17
        (23, 23, 22, 6, 3,  64),  // 18
        (23, 24, 22, 7, 3, 256),  // 19
    ];

    #[rustfmt::skip]
    const LEVEL_STRATEGIES: &[Strategy] = &[
        Strategy::Fast,     // 1
        Strategy::Fast,     // 2
        Strategy::DFast,    // 3
        Strategy::DFast,    // 4
        Strategy::Greedy,   // 5
        Strategy::Lazy,     // 6
        Strategy::Lazy,     // 7
        Strategy::Lazy2,    // 8
        Strategy::Lazy2,    // 9
        Strategy::Lazy2,    // 10
        Strategy::Lazy2,    // 11
        Strategy::Lazy2,    // 12
        Strategy::BtLazy2,  // 13
        Strategy::BtLazy2,  // 14
        Strategy::BtLazy2,  // 15
        Strategy::BtOpt,    // 16
        Strategy::BtOpt,    // 17
        Strategy::BtUltra,  // 18
        Strategy::BtUltra2, // 19
    ];

    #[test]
    fn test_for_level_params() {
        for (i, &(wlog, clog, hlog, slog, mml, tlen)) in LEVEL_PARAMS.iter().enumerate() {
            let level = (i + 1) as i32;
            let cfg = MatchConfig::for_level(level);
            assert_eq!(cfg.window_log, wlog, "window_log mismatch at level {level}");
            assert_eq!(cfg.chain_log, clog, "chain_log mismatch at level {level}");
            assert_eq!(cfg.hash_log, hlog, "hash_log mismatch at level {level}");
            assert_eq!(cfg.search_log, slog, "search_log mismatch at level {level}");
            assert_eq!(cfg.min_match, mml, "min_match mismatch at level {level}");
            assert_eq!(
                cfg.target_length, tlen,
                "target_length mismatch at level {level}"
            );
        }
    }

    #[test]
    fn test_for_level_strategy() {
        for (i, &expected) in LEVEL_STRATEGIES.iter().enumerate() {
            let level = (i + 1) as i32;
            let cfg = MatchConfig::for_level(level);
            assert_eq!(cfg.strategy, expected, "strategy mismatch at level {level}");
        }
    }

    #[test]
    fn test_sanitized_keeps_level_params() {
        for level in (-5..=22).filter(|&l| l != 0) {
            let cfg = MatchConfig::for_level(level);
            let same = cfg.sanitized();
            assert_eq!(
                alloc::format!("{cfg:?}"),
                alloc::format!("{same:?}"),
                "level {level}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "takes hours under Miri")]
    fn test_binary_tree_search_stays_near_the_current_block() {
        // On repetitive input every candidate matches to the end of the input. Comparing that far
        // from each block makes one-shot compression quadratic.
        const BLOCK: usize = 64 * 1024;
        const BLOCKS: usize = 16;
        struct Discard;
        impl ParseSink for Discard {
            fn literals(&mut self, _: usize, _: usize) {}
            fn matched(&mut self, _: usize, _: usize, _: usize) {}
        }
        let data: Vec<u8> = b"abcdefg"
            .iter()
            .copied()
            .cycle()
            .take(BLOCK * BLOCKS)
            .collect();

        let mut finder = MatchFinder::new(&MatchConfig::for_level(13));
        for start in (0..data.len()).step_by(BLOCK) {
            parse_ranges(&data, start, start + BLOCK, &mut finder, Discard);
        }
        assert!(
            finder.bt_bytes_compared <= 4 * data.len(),
            "level 13 compared {} bytes for {} bytes of input",
            finder.bt_bytes_compared,
            data.len()
        );

        // The optimal parsers usually avoid this search on such input, so call it directly.
        let mut finder = MatchFinder::new(&MatchConfig::for_level(16));
        let mut matches = Vec::new();
        for pos in 0..8 {
            finder.bt_get_all_matches(&data, BLOCK, pos, 0, &mut matches);
        }
        assert!(
            finder.bt_bytes_compared <= 2 * BLOCK,
            "one level 16 search compared {} bytes with {BLOCK} bytes left in the block",
            finder.bt_bytes_compared
        );
    }

    #[test]
    fn test_tables_shrink_with_small_windows() {
        // Streaming rewrites the tables each time the window slides, so a 1 KiB window must not
        // come with multi-megabyte tables.
        for level in (-5..=22).filter(|&l| l != 0) {
            let mut cfg = MatchConfig::for_level(level);
            cfg.window_log = 10;
            let finder = MatchFinder::new(&cfg);
            let bytes = size_of_val(&finder.hash_table[..])
                + size_of_val(&finder.chain[..])
                + size_of_val(&finder.rows16[..])
                + size_of_val(&finder.rows32[..]);
            assert!(bytes <= 64 * 1024, "level {level}: {bytes} bytes of tables");
        }
    }

    #[test]
    fn test_for_level_clamp() {
        // Levels 20-22 should return the same params as level 19.
        let base = MatchConfig::for_level(19);
        for level in [20, 21, 22] {
            let cfg = MatchConfig::for_level(level);
            assert_eq!(cfg.window_log, base.window_log, "level {level}");
            assert_eq!(cfg.chain_log, base.chain_log, "level {level}");
            assert_eq!(cfg.hash_log, base.hash_log, "level {level}");
            assert_eq!(cfg.search_log, base.search_log, "level {level}");
            assert_eq!(cfg.min_match, base.min_match, "level {level}");
            assert_eq!(cfg.target_length, base.target_length, "level {level}");
            assert_eq!(cfg.strategy, base.strategy, "level {level}");
        }
    }

    #[test]
    fn test_reconstructs_original() {
        let original = b"hello world, hello world again, hello everyone!";
        let events = parse(original, &MatchConfig::default());

        let mut reconstructed = Vec::new();
        let mut pos = 0usize;
        for event in &events {
            match event {
                Event::Literals(s, e) => {
                    reconstructed.extend_from_slice(&original[*s..*e]);
                }
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src_start = reconstructed.len() - offset;
                    for i in 0..*length {
                        let b = reconstructed[src_start + i];
                        reconstructed.push(b);
                    }
                    pos += length;
                }
            }
        }
        assert_eq!(reconstructed, original);
    }

    #[test]
    fn test_lookup_fast_single_lookup() {
        // pos=0 and pos=8 share only the first 4 bytes ("abcd"), then diverge.
        // match_length will measure exactly 4.
        // pos=16 and pos=8 also share only "abcd" (same structure).
        let data = b"abcdEFGHabcdIJKLabcdMNOP";
        //            0       8       16

        // min_match=3: a 4-byte match qualifies.
        let cfg3 = MatchConfig {
            min_match: 3,
            ..MatchConfig::for_level(1)
        };
        let mut finder3 = MatchFinder::new_for_size(&cfg3, data.len());

        // First lookup inserts pos=0; no prior entry → no match.
        assert!(finder3.lookup_fast(data, 0).is_none());
        // pos=8 has the same 4-byte prefix as pos=0 → finds a 4-byte match.
        let m = finder3.lookup_fast(data, 8);
        assert!(m.is_some(), "should find match at pos=8 referencing pos=0");
        assert_eq!(m.unwrap().offset, 8);

        // pos=16 finds pos=8 (the new hash-table head), NOT pos=0 (would need chain).
        let m2 = finder3.lookup_fast(data, 16);
        assert!(m2.is_some());
        assert_eq!(
            m2.unwrap().offset,
            8,
            "fast should only find the most-recent entry (no chain)"
        );

        // min_match=7: a 4-byte match is too short → rejected.
        let cfg7 = MatchConfig {
            min_match: 7,
            ..MatchConfig::for_level(1)
        };
        let mut finder7 = MatchFinder::new_for_size(&cfg7, data.len());
        finder7.lookup_fast(data, 0);
        assert!(
            finder7.lookup_fast(data, 8).is_none(),
            "min_match=7 should reject a 4-byte match"
        );
    }

    #[test]
    fn test_lookup_dfast_long_table_priority() {
        // Craft data where pos=0 and pos=16 share an 8-byte prefix but NOT the same
        // 4-byte prefix in the short table (different bytes at positions 4-7).
        // The long hash should find the 8-byte match.
        let mut data = [0u8; 48];
        // pos=0: "ABCDEFGHXXX..."
        data[0..8].copy_from_slice(b"ABCDEFGH");
        // pos=16: same 8-byte prefix
        data[16..24].copy_from_slice(b"ABCDEFGH");
        // pos=32: different 4-byte prefix but same 8-byte prefix as pos=16
        data[32..40].copy_from_slice(b"ABCDEFGH");

        let cfg = MatchConfig {
            min_match: 4,
            ..MatchConfig::for_level(3)
        }; // DFast
        let mut finder = MatchFinder::new_for_size(&cfg, data.len());

        // Insert pos=0; no prior entries → no match.
        assert!(finder.lookup_dfast(&data, 0).is_none());
        // pos=16 should match pos=0 via long table.
        let m = finder.lookup_dfast(&data, 16);
        assert!(
            m.is_some(),
            "dfast should find 8-byte match from long table"
        );
        assert_eq!(m.unwrap().offset, 16);
    }

    #[test]
    fn test_optimal_reconstructs_original() {
        // BtOpt parse must reconstruct the original bytes exactly.
        let data: Vec<u8> = b"abcdefghijklmnop"
            .iter()
            .cycle()
            .take(512)
            .cloned()
            .collect();
        let cfg = MatchConfig::for_level(16); // BtOpt
        let events = parse(&data, &cfg);
        let mut out = Vec::new();
        for e in &events {
            match e {
                Event::Literals(s, end) => out.extend_from_slice(&data[*s..*end]),
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src = out.len() - offset;
                    for i in 0..*length {
                        let b = out[src + i];
                        out.push(b);
                    }
                }
            }
        }
        assert_eq!(out, data, "BtOpt parse must reconstruct original");
    }

    #[test]
    fn test_optimal_prefers_deferred_longer_match() {
        // Craft input where greedy takes a short match at pos 0, but optimal
        // finds it cheaper to emit a literal and take a longer match at pos 1.
        //
        // Greedy at level 5: may match "abc" at pos 4 → length 3.
        // Optimal at level 16: should find the longer "abcXYZ" if deferring 1 byte helps.
        //
        // Key property: the optimal parse must at least reconstruct the original.
        // We verify optimal finds at least as many match bytes as literals.
        let pattern = b"abcXYZabcXYZabcXYZ";
        let data: Vec<u8> = pattern.iter().cycle().take(256).cloned().collect();

        let opt_cfg = MatchConfig::for_level(16);
        let events = parse(&data, &opt_cfg);

        // Verify reconstruction.
        let mut out = Vec::new();
        for e in &events {
            match e {
                Event::Literals(s, end) => out.extend_from_slice(&data[*s..*end]),
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src = out.len() - offset;
                    for i in 0..*length {
                        let b = out[src + i];
                        out.push(b);
                    }
                }
            }
        }
        assert_eq!(out, data, "optimal parse must reconstruct original");

        // Verify the optimal parser finds meaningful matches (more match bytes than literals).
        let match_bytes: usize = events
            .iter()
            .filter_map(|e| {
                if let Event::Match { length, .. } = e {
                    Some(*length)
                } else {
                    None
                }
            })
            .sum();
        let lit_bytes: usize = events
            .iter()
            .filter_map(|e| {
                if let Event::Literals(s, end) = e {
                    Some(end - s)
                } else {
                    None
                }
            })
            .sum();
        assert!(
            match_bytes > lit_bytes,
            "optimal parser should encode mostly matches on repetitive data (match={match_bytes}, lit={lit_bytes})"
        );
    }

    #[test]
    fn test_bt_finds_match_on_repetitive_data() {
        // BT should find matches in repetitive data, just like greedy.
        let data: Vec<u8> = b"abcdefgh".iter().cycle().take(256).cloned().collect();
        let cfg = MatchConfig {
            min_match: 4,
            ..MatchConfig::for_level(13)
        };
        let mut finder = MatchFinder::new_for_size(&cfg, data.len());
        let full_data_len = data.len();
        let data_slice = &data[..full_data_len];

        // Insert the first 8 positions (no matches yet).
        for i in 0..8 {
            finder.bt_find_insert(data_slice, i);
        }
        // Now position 8 should find a match back to 0 (same 8-byte pattern).
        let m = finder.bt_find_insert(data_slice, 8);
        assert!(m.is_some(), "BT should find a match in repetitive data");
        let m = m.unwrap();
        assert!(m.length >= 4, "match length should be >= min_match");
        assert!(m.offset > 0 && m.offset <= 8);
    }

    #[test]
    fn test_bt_respects_window_size() {
        // Insert a position, then verify candidates outside window_size are rejected.
        let data: Vec<u8> = b"abcdefgh".iter().cycle().take(4096).cloned().collect();
        // Use a tiny window (2^10 = 1024 bytes) to exercise the window check.
        let cfg = MatchConfig {
            window_log: 10,
            min_match: 4,
            ..MatchConfig::for_level(13)
        };
        let mut finder = MatchFinder::new_for_size(&cfg, data.len());
        let data_slice = &data[..];

        // Insert pos=0.
        finder.bt_find_insert(data_slice, 0);
        // pos=8: within window → should find match.
        let m = finder.bt_find_insert(data_slice, 8);
        assert!(m.is_some(), "match within window should be found");

        // Skip ahead well past the window (1025 bytes).
        // Insert pos=1025: pos=0 is now outside the window → should not be returned.
        for i in 1..1025 {
            finder.bt_find_insert(data_slice, i);
        }
        // pos=1025: offset back to pos=0 is 1025 > window_size=1024 → not a candidate.
        // But pos=1 .. pos=1024 are inside window, so we still expect a match.
        let m2 = finder.bt_find_insert(data_slice, 1025);
        assert!(m2.is_some(), "should still find a match within window");
        assert!(
            m2.unwrap().offset <= 1024,
            "match offset must not exceed window_size"
        );
    }

    #[test]
    fn test_bt_reconstructs_original() {
        // Full parse via BtLazy2 must reconstruct the original bytes.
        let data: Vec<u8> = b"abcdefghijklmnop"
            .iter()
            .cycle()
            .take(512)
            .cloned()
            .collect();
        let cfg = MatchConfig::for_level(13); // BtLazy2
        let events = parse(&data, &cfg);
        let mut out = Vec::new();
        for e in &events {
            match e {
                Event::Literals(s, end) => out.extend_from_slice(&data[*s..*end]),
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src = out.len() - offset;
                    for i in 0..*length {
                        let b = out[src + i];
                        out.push(b);
                    }
                }
            }
        }
        assert_eq!(out, data, "BtLazy2 parse must reconstruct original");
    }

    #[test]
    fn test_prefer_match_same_length_smaller_offset() {
        // Same length, smaller offset → prefer new (fewer offset bits).
        let old = Match {
            offset: 1000,
            length: 10,
        };
        let new = Match {
            offset: 4,
            length: 10,
        };
        assert!(prefer_match(new, old), "smaller offset should be preferred");
    }

    #[test]
    fn test_prefer_match_longer_same_offset() {
        // Longer match, same offset → prefer new.
        let old = Match {
            offset: 100,
            length: 8,
        };
        let new = Match {
            offset: 100,
            length: 12,
        };
        assert!(
            prefer_match(new, old),
            "longer match at same offset should be preferred"
        );
    }

    #[test]
    fn test_prefer_match_slight_length_gain_huge_offset() {
        // +1 length but offset jumps from 8 to 1_000_000 (many more offset bits) → prefer old.
        let old = Match {
            offset: 8,
            length: 10,
        };
        let new = Match {
            offset: 1_000_000,
            length: 11,
        };
        assert!(
            !prefer_match(new, old),
            "huge offset penalty should outweigh +1 length"
        );
    }

    #[test]
    fn test_lazy_finds_better_match_than_greedy() {
        // Craft input where greedy finds a short match at pos 0, but lazy finds a
        // longer match at pos 1.
        //
        // Input: "xABCDEFGH...  ABCDEFGHxx..."
        // At pos 0: 'x' doesn't match much.
        // At pos 1: "ABCDEFGH" matches a later repeat — longer match via lookahead.
        //
        // Simpler approach: use repetitive input and count sequences.
        let pattern = b"abcdefghijklmnop"; // 16 bytes
        let mut data = Vec::new();
        data.extend_from_slice(pattern);
        data.push(b'X'); // break pattern
        data.extend_from_slice(pattern);
        data.extend_from_slice(pattern);

        let greedy_cfg = MatchConfig::for_level(5); // Greedy
        let lazy2_cfg = MatchConfig::for_level(8); // Lazy2

        let greedy_events = parse(&data, &greedy_cfg);
        let lazy2_events = parse(&data, &lazy2_cfg);

        let count_matches = |events: &[Event]| {
            events
                .iter()
                .filter(|e| matches!(e, Event::Match { .. }))
                .count()
        };

        // Lazy2 should find at least as many matches (and typically more/longer ones).
        // The key invariant: both must reconstruct the original correctly.
        let mut greedy_out = Vec::new();
        for e in &greedy_events {
            match e {
                Event::Literals(s, end) => greedy_out.extend_from_slice(&data[*s..*end]),
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src = greedy_out.len() - offset;
                    for i in 0..*length {
                        let b = greedy_out[src + i];
                        greedy_out.push(b);
                    }
                }
            }
        }
        assert_eq!(greedy_out, data, "greedy must reconstruct original");

        let mut lazy2_out = Vec::new();
        for e in &lazy2_events {
            match e {
                Event::Literals(s, end) => lazy2_out.extend_from_slice(&data[*s..*end]),
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src = lazy2_out.len() - offset;
                    for i in 0..*length {
                        let b = lazy2_out[src + i];
                        lazy2_out.push(b);
                    }
                }
            }
        }
        assert_eq!(lazy2_out, data, "lazy2 must reconstruct original");

        // Both should find some matches on repetitive data.
        assert!(
            count_matches(&lazy2_events) > 0,
            "lazy2 should find matches"
        );
    }

    #[test]
    fn test_target_length_early_accept() {
        // With a very low target_length, the encoder should accept long matches immediately.
        // Use highly repetitive data so there are many long matches.
        let data: Vec<u8> = b"abcdefgh".iter().cycle().take(1024).cloned().collect();

        // Level 6 has target_length=4; any match >= 4 should be accepted without lookahead.
        let cfg = MatchConfig::for_level(6);
        assert_eq!(cfg.target_length, 4);

        // Verify the result round-trips (correctness, not just that it runs).
        let events = parse(&data, &cfg);
        let mut out = Vec::new();
        for e in &events {
            match e {
                Event::Literals(s, end) => out.extend_from_slice(&data[*s..*end]),
                Event::Match {
                    pos: _,
                    offset,
                    length,
                } => {
                    let src = out.len() - offset;
                    for i in 0..*length {
                        let b = out[src + i];
                        out.push(b);
                    }
                }
            }
        }
        assert_eq!(
            out, data,
            "target_length early-accept must reconstruct original"
        );
    }

    #[test]
    fn test_cross_block_history() {
        // Build two "blocks" where the second block can match content from the first.
        // Pattern appears in block 1 (bytes 0-63) and is repeated in block 2 (bytes 64-127).
        let pattern = b"abcdefghijklmnop"; // 16 bytes, repeated
        let block1: Vec<u8> = pattern.iter().cycle().take(64).cloned().collect();
        let block2: Vec<u8> = pattern.iter().cycle().take(64).cloned().collect();
        let full_data: Vec<u8> = [block1.as_slice(), block2.as_slice()].concat();

        // Use a config with enough window to cover both blocks.
        let cfg = MatchConfig {
            window_log: 17, // 128 KiB window
            min_match: 3,
            ..MatchConfig::for_level(5)
        };
        let mut finder = MatchFinder::new_for_size(&cfg, full_data.len());
        let mut events = Vec::new();

        // Process block 1 first to populate the history.
        parse_ranges(
            &full_data,
            0,
            64,
            &mut finder,
            EventSink {
                events: &mut events,
            },
        );

        let mut events2 = Vec::new();
        // Process block 2 — should find matches back into block 1.
        parse_ranges(
            &full_data,
            64,
            128,
            &mut finder,
            EventSink {
                events: &mut events2,
            },
        );

        let has_cross_block_match = events2.iter().any(|e| {
            if let Event::Match { pos, offset, .. } = e {
                // A match whose source is in block 1 (pos - offset < 64)
                *pos >= 64 && pos.saturating_sub(*offset) < 64
            } else {
                false
            }
        });
        assert!(
            has_cross_block_match,
            "expected at least one match spanning block boundary"
        );
    }

    #[test]
    fn test_match_tags_16_parity_with_swar() {
        let test_tags: &[u8] = &[0x00, 0x01, 0x7E, 0x7F, 0x80, 0x81, 0xAA, 0xFE, 0xFF];
        let mut cases: Vec<[u8; 16]> = vec![
            [0x00; 16],
            [0xFF; 16],
            [0x80; 16],
            [
                0x00, 0x01, 0x7F, 0x80, 0x81, 0xAA, 0xFE, 0xFF, 0xFF, 0xFE, 0xAA, 0x81, 0x80, 0x7F,
                0x01, 0x00,
            ],
        ];
        // Single matching lane for every lane 0..16
        for lane in 0..16 {
            let mut arr = [0x11u8; 16];
            arr[lane] = 0x80;
            cases.push(arr);
        }
        // Pseudo-random rows covering high-bit tags (0x80..=0xFF) and zeros
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        for _ in 0..64 {
            let mut arr = [0u8; 16];
            for slot in &mut arr {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *slot = (state >> 56) as u8;
            }
            cases.push(arr);
        }

        for tags in &cases {
            for &tag in test_tags {
                let mut expected = 0u16;
                for (lane, &b) in tags.iter().enumerate() {
                    if b == tag {
                        expected |= 1u16 << lane;
                    }
                }
                assert_eq!(
                    match_tags_16_swar(tags, tag),
                    expected,
                    "SWAR mismatch for tag={tag:#x} tags={tags:?}"
                );
                assert_eq!(
                    match_tags_16(tags, tag),
                    expected,
                    "SIMD/active match_tags_16 mismatch for tag={tag:#x} tags={tags:?}"
                );
            }
        }
    }

    #[test]
    fn test_tag_matches_16_rotation_and_order() {
        let tags: [u8; 16] = [
            0x80, 0x00, 0x80, 0xFF, 0x00, 0x80, 0x7F, 0x80, 0x00, 0x80, 0xFF, 0x80, 0x00, 0x00,
            0x80, 0xFF,
        ];
        for tag in [0x00u8, 0x7F, 0x80, 0xAA, 0xFF] {
            for head in 0..16usize {
                let expected: Vec<usize> = (0..16usize)
                    .filter(|&rel| tags[(head + rel) & 15] == tag)
                    .collect();
                let mut iter = TagMatches16::new(&tags, tag, head);
                assert_eq!(iter.is_empty(), expected.is_empty());
                let mut got = Vec::new();
                while let Some(rel) = iter.next_rel() {
                    got.push(rel);
                }
                assert_eq!(
                    got, expected,
                    "TagMatches16 mismatch for tag={tag:#x}, head={head}"
                );
            }
        }
    }
}
