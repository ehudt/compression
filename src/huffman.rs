//! RFC 8878-compliant Huffman coding for zstd literal compression.
//!
//! zstd uses a weight-based canonical Huffman representation:
//! - Weight `w == 0` means the symbol is absent.
//! - For `w > 0`, code length is `max_bits + 1 - w` (`max_bits <= 11`).
//! - Canonical codes start at `0` for the **longest** codes (weight 1) and grow upward
//!   toward weight `max_bits` (RFC 8878 §4.2.1.3).
//! - Both direct (4-bit high-nibble-first) and FSE-compressed (two-state interleaved)
//!   weight headers omit the final active symbol's weight, which is implied by
//!   tree completeness (`sum(2^(w-1)) == 2^max_bits`).
//! - Huffman literal bitstreams are backward bitstreams (identical to FSE: LSB-first
//!   written in reverse with a trailing `'1'` sentinel bit, read MSB-first).

use crate::error::{Result, ZstdError};
use crate::fse::{
    BitReader, BitWriter, FseCTable, FseDecodeEntry, normalize_counts, optimal_table_log,
    read_distribution_table_into, write_distribution_table,
};
use alloc::vec;
use alloc::vec::Vec;

/// Maximum number of symbols in a Huffman tree (all 256 byte values).
pub const MAX_SYMBOLS: usize = 256;
/// Maximum Huffman code length allowed by zstd (RFC 8878 §4.2.1).
pub const MAX_CODE_LEN: u8 = 11;
/// Maximum FSE accuracy log allowed for Huffman weight compression (RFC 8878 §4.2.1.1).
const MAX_WEIGHT_FSE_LOG: u8 = 6;

/// A canonical zstd Huffman encoding table.
#[derive(Debug, Clone)]
pub struct HuffmanTable {
    /// Code length for each symbol (0 = absent).
    pub lengths: [u8; MAX_SYMBOLS],
    /// Canonical zstd prefix code for each symbol.
    pub codes: [u16; MAX_SYMBOLS],
    /// Maximum code length used (`1..=11`).
    pub max_bits: u8,
}

#[inline]
fn build_packed(lengths: &[u8; MAX_SYMBOLS], codes: &[u16; MAX_SYMBOLS]) -> [u32; MAX_SYMBOLS] {
    let mut packed = [0u32; MAX_SYMBOLS];
    for i in 0..MAX_SYMBOLS {
        let len = lengths[i].min(MAX_CODE_LEN) as u32;
        packed[i] = (len << 16) | (codes[i] as u32);
    }
    packed
}

/// Fast flat lookup table for Huffman decoding (`2^max_bits` 1-symbol entries + lazy 2048-entry
/// 2-symbol table for `HUF_decompress4X2`).
///
/// Built once per Huffman header and reused across all 4 streams and treeless blocks.
/// - `entries`: packed as `u16`: low byte = `symbol`, high byte = `code_length` (`1..=max_bits`).
/// - `entries2`: fixed 11-bit (`2048`-entry) 2-symbol table packed as `u32`:
///   `sym0 | (sym1 << 8) | (nb_bits << 16) | (nb_syms << 24)`.
#[derive(Debug, Clone)]
pub struct HuffmanDecodeTable {
    max_bits: u8,
    /// Flat lookup indexed by top `max_bits` bits: `(len << 8) | sym`.
    entries: Vec<u16>,
    /// True when every entry has `1 <= len <= max_bits <= MAX_CODE_LEN` (complete zstd tree).
    complete: bool,
    /// Lazy 11-bit (2048-entry) 2-symbol decode table (`HUF_DEltX2` equivalent).
    entries2: Vec<u32>,
    /// True when `entries2` is built and valid for the current `entries`.
    has_x2: bool,
}

const X2_TABLE_LOG: u32 = MAX_CODE_LEN as u32;
const X2_TABLE_SIZE: usize = 1usize << X2_TABLE_LOG;
const X2_SHIFT: u32 = 64 - X2_TABLE_LOG; // 53

impl HuffmanDecodeTable {
    /// Build a flat decode table from a `HuffmanTable`.
    pub fn from_huffman_table(table: &HuffmanTable) -> Self {
        let mut dt = Self {
            max_bits: 0,
            entries: Vec::new(),
            complete: false,
            entries2: Vec::new(),
            has_x2: false,
        };
        dt.rebuild_from(table);
        dt
    }

    /// Maximum code length in bits for this decode table.
    #[inline(always)]
    pub fn max_bits(&self) -> u8 {
        self.max_bits
    }

    /// Rebuild this decode table in-place from `table`, reusing its `Vec` allocation.
    pub fn rebuild_from(&mut self, table: &HuffmanTable) {
        let max_bits = table.max_bits;
        self.has_x2 = false;
        self.entries.clear();
        if max_bits == 0 || max_bits > MAX_CODE_LEN {
            self.max_bits = 0;
            self.complete = false;
            return;
        }
        let table_size = 1usize << max_bits;
        self.max_bits = max_bits;
        self.entries.resize(table_size, 0u16);
        let mut filled = 0usize;
        let mut valid = true;
        for sym in 0..MAX_SYMBOLS {
            let len = table.lengths[sym];
            if len == 0 {
                continue;
            }
            if len > max_bits {
                valid = false;
                break;
            }
            let shift = max_bits - len;
            let base = (table.codes[sym] as usize) << shift;
            let fill = 1usize << shift;
            if base.saturating_add(fill) > table_size {
                valid = false;
                break;
            }
            let packed = ((len as u16) << 8) | (sym as u16);
            self.entries[base..base + fill].fill(packed);
            filled += fill;
        }
        self.complete =
            valid && filled == table_size && self.entries.iter().all(|&e| (e >> 8) != 0);
    }

    /// Returns true if the 2-symbol table is already built for the current Huffman tree.
    #[inline(always)]
    pub(crate) fn has_x2(&self) -> bool {
        self.has_x2
    }

    /// Lazily build the 2048-entry 2-symbol (`HUF_DEltX2`) lookup table from `self.entries`.
    pub(crate) fn ensure_x2(&mut self) {
        if self.has_x2
            || !self.complete
            || self.max_bits == 0
            || self.max_bits > MAX_CODE_LEN
            || self.entries.len() != (1usize << self.max_bits)
        {
            return;
        }
        if self.entries2.len() != X2_TABLE_SIZE {
            self.entries2.resize(X2_TABLE_SIZE, 0u32);
        }
        let shift = (MAX_CODE_LEN - self.max_bits) as u32;
        let e1 = self.entries.as_slice();
        let e2 = self.entries2.as_mut_slice();
        let mask = X2_TABLE_SIZE - 1;
        for idx in 0..X2_TABLE_SIZE {
            // SAFETY: `idx < 2048 == 1 << MAX_CODE_LEN`, so `idx >> shift < 1 << max_bits == e1.len()`.
            let v0 = unsafe { *e1.get_unchecked(idx >> shift) };
            let sym0 = (v0 & 0xFF) as u32;
            let len0 = (v0 >> 8) as u32;
            let rem = (idx << len0) & mask;
            // SAFETY: `rem <= mask == 2047`, so `rem >> shift < 1 << max_bits == e1.len()`.
            let v1 = unsafe { *e1.get_unchecked(rem >> shift) };
            let sym1 = (v1 & 0xFF) as u32;
            let len1 = (v1 >> 8) as u32;
            let sum_len = len0 + len1;
            let packed = if sum_len <= X2_TABLE_LOG {
                sym0 | (sym1 << 8) | (sum_len << 16) | (2u32 << 24)
            } else {
                sym0 | (len0 << 16) | (1u32 << 24)
            };
            // SAFETY: `idx < X2_TABLE_SIZE == e2.len()`.
            unsafe {
                *e2.get_unchecked_mut(idx) = packed;
            }
        }
        self.has_x2 = true;
    }

    /// Decode a single backward Huffman bitstream of exact `expected_count` symbols directly into `out`.
    pub fn decode_stream_into(
        &self,
        stream: &[u8],
        expected_count: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if self.max_bits == 0
            || self.max_bits > MAX_CODE_LEN
            || self.entries.len() != (1usize << self.max_bits)
        {
            return Err(ZstdError::HuffmanError("invalid Huffman decode table"));
        }

        let max_bits = self.max_bits as u32;
        let entries = self.entries.as_slice();
        let mut reader = BitReader::try_new(stream)?;
        reader.reload();

        if expected_count == 0 {
            if reader.ptr() != 0 || reader.bits_consumed() != 64 {
                return Err(ZstdError::HuffmanError(
                    "Huffman bitstream not cleanly exhausted",
                ));
            }
            return Ok(());
        }

        let reserve_bytes = expected_count.saturating_add(4);
        out.try_reserve(reserve_bytes)
            .map_err(|_| ZstdError::SizeLimit(reserve_bytes as u64))?;
        let start_len = out.len();
        let out_ptr = out.as_mut_ptr();
        let mut written = 0usize;

        if self.complete && expected_count >= 4 && reader.ptr() >= 8 {
            let shift = 64 - max_bits;
            let s_ptr = stream.as_ptr();
            let mut p = reader.ptr();
            let mut bc = reader.bits_consumed();
            let mut buf = reader.bit_container().wrapping_shl(bc);

            macro_rules! sdec1 {
                () => {{
                    // SAFETY: `shift == 64 - max_bits` with `1 <= max_bits <= 11`, so
                    // `(buf >> shift) < (1 << max_bits) == entries.len()`.
                    let e = unsafe { *entries.get_unchecked((buf >> shift) as usize) };
                    let nb = (e >> 8) as u32;
                    buf <<= nb;
                    bc += nb;
                    (e & 0xFF) as u32
                }};
            }

            // Fast branchless 4-symbol unrolled loop while p >= 8 (guarantees >= 64 bits left).
            while written + 4 <= expected_count && p >= 8 {
                let mut word = sdec1!();
                word |= sdec1!() << 8;
                word |= sdec1!() << 16;
                // SAFETY: `(buf >> shift) < (1 << max_bits) == entries.len()`.
                let e3 = unsafe { *entries.get_unchecked((buf >> shift) as usize) };
                bc += (e3 >> 8) as u32;
                word |= ((e3 & 0xFF) as u32) << 24;

                // Each complete-table entry has `nb <= 11`, and `bc` starts `<= 7`, so
                // `bc <= 7 + 44 = 51` => `(bc >> 3) <= 6 < 8 <= p`, and `p` monotonically
                // decreases from `stream.len() - 8`, preserving `p + 8 <= stream.len()`.
                p -= (bc >> 3) as usize;
                bc &= 7;
                // SAFETY: `p + 8 <= stream.len()`, so unaligned 8-byte read is in bounds.
                let raw = unsafe { u64::from_le(s_ptr.add(p).cast::<u64>().read_unaligned()) };
                buf = raw << bc;

                // SAFETY: `out` has spare capacity `>= expected_count + 4` and `written + 4 <= expected_count`.
                unsafe {
                    out_ptr
                        .add(start_len + written)
                        .cast::<u32>()
                        .write_unaligned(word.to_le());
                }
                written += 4;
            }
            if written > 0 {
                // SAFETY: `p + 8 <= stream.len()` is maintained by every iteration above.
                let raw = unsafe { u64::from_le(s_ptr.add(p).cast::<u64>().read_unaligned()) };
                reader.set_state(p, raw, bc);
            }
        }

        // Tail loop for remaining symbols
        while written < expected_count {
            reader.reload();
            if reader.is_empty() {
                return Err(ZstdError::HuffmanError(
                    "unexpected end of Huffman bitstream",
                ));
            }
            // SAFETY: `peek_bits(max_bits) < (1 << max_bits) == entries.len()`.
            let e = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
            let len = (e >> 8) as u32;
            if len == 0 {
                return Err(ZstdError::HuffmanError(
                    "invalid Huffman code during decode",
                ));
            }
            if reader.bits_left() < len {
                return Err(ZstdError::HuffmanError("Huffman bitstream overrun"));
            }
            reader.skip_bits(len);
            // SAFETY: `written < expected_count` and `out` reserved `expected_count + 4` bytes.
            unsafe {
                *out_ptr.add(start_len + written) = e as u8;
            }
            written += 1;
        }

        reader.reload();
        if reader.ptr() != 0 || reader.bits_consumed() != 64 {
            return Err(ZstdError::HuffmanError(
                "Huffman bitstream not cleanly exhausted",
            ));
        }

        // SAFETY: All `written == expected_count` bytes in `start_len..start_len + written` were initialized.
        unsafe {
            out.set_len(start_len + written);
        }
        Ok(())
    }

    /// Decode 4 independent backward Huffman streams interleaved in parallel (ILP),
    /// writing all `total_regen` bytes directly into `out`.
    pub fn decode_four_streams_into(
        &self,
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        s4: &[u8],
        total_regen: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.decode_four_streams_with_mode(s1, s2, s3, s4, total_regen, self.has_x2, out)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn decode_four_streams_with_mode(
        &self,
        s1: &[u8],
        s2: &[u8],
        s3: &[u8],
        s4: &[u8],
        total_regen: usize,
        use_x2: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if total_regen < 6 {
            return Err(ZstdError::HuffmanError(
                "4-stream Huffman literals require regenerated size >= 6",
            ));
        }
        if self.max_bits == 0
            || self.max_bits > MAX_CODE_LEN
            || self.entries.len() != (1usize << self.max_bits)
        {
            return Err(ZstdError::HuffmanError("invalid Huffman decode table"));
        }
        let per = total_regen.div_ceil(4);
        let c1 = per.min(total_regen);
        let c2 = per.min(total_regen.saturating_sub(c1));
        let c3 = per.min(total_regen.saturating_sub(c1 + c2));
        let c4 = total_regen.saturating_sub(c1 + c2 + c3);

        // If any stream is very short or table incomplete, fall back to sequential decode
        if !self.complete
            || c4 < 8
            || s1.is_empty()
            || s2.is_empty()
            || s3.is_empty()
            || s4.is_empty()
        {
            self.decode_stream_into(s1, c1, out)?;
            self.decode_stream_into(s2, c2, out)?;
            self.decode_stream_into(s3, c3, out)?;
            self.decode_stream_into(s4, c4, out)?;
            return Ok(());
        }

        let max_bits = self.max_bits as u32;
        let entries = self.entries.as_slice();

        let mut r1 = BitReader::try_new(s1)?;
        let mut r2 = BitReader::try_new(s2)?;
        let mut r3 = BitReader::try_new(s3)?;
        let mut r4 = BitReader::try_new(s4)?;
        r1.reload();
        r2.reload();
        r3.reload();
        r4.reload();

        let reserve_bytes = total_regen.saturating_add(16);
        out.try_reserve(reserve_bytes)
            .map_err(|_| ZstdError::SizeLimit(reserve_bytes as u64))?;
        let base = out.len();
        let out_ptr = out.as_mut_ptr();
        let o1 = base;
        let o2 = base + c1;
        let o3 = base + c1 + c2;
        let o4 = base + c1 + c2 + c3;

        let (k1, k2, k3, k4) = if use_x2
            && self.has_x2
            && self.entries2.len() == X2_TABLE_SIZE
            && c4 >= 8
        {
            let entries2 = self.entries2.as_slice();
            let s1_ptr = s1.as_ptr();
            let s2_ptr = s2.as_ptr();
            let s3_ptr = s3.as_ptr();
            let s4_ptr = s4.as_ptr();

            let mut p1 = r1.ptr();
            let mut p2 = r2.ptr();
            let mut p3 = r3.ptr();
            let mut p4 = r4.ptr();

            let mut bc1 = r1.bits_consumed();
            let mut bc2 = r2.bits_consumed();
            let mut bc3 = r3.bits_consumed();
            let mut bc4 = r4.bits_consumed();

            let mut buf1 = r1.bit_container().wrapping_shl(bc1);
            let mut buf2 = r2.bit_container().wrapping_shl(bc2);
            let mut buf3 = r3.bit_container().wrapping_shl(bc3);
            let mut buf4 = r4.bit_container().wrapping_shl(bc4);

            // SAFETY: `o1..o4` and `o_i + c_i - 8` are all within `base..=base + total_regen`,
            // which is inside `out`'s reserved allocation (`c1 >= c2 >= c3 >= c4 >= 8`).
            let mut d1 = unsafe { out_ptr.add(o1) };
            let mut d2 = unsafe { out_ptr.add(o2) };
            let mut d3 = unsafe { out_ptr.add(o3) };
            let mut d4 = unsafe { out_ptr.add(o4) };

            // SAFETY: `o_i + c_i - 8` are within `base..=base + total_regen` (`c1 >= c2 >= c3 >= c4 >= 8`).
            let end1 = unsafe { out_ptr.add(o1 + c1 - 8) };
            let end2 = unsafe { out_ptr.add(o2 + c2 - 8) };
            let end3 = unsafe { out_ptr.add(o3 + c3 - 8) };
            let end4 = unsafe { out_ptr.add(o4 + c4 - 8) };

            macro_rules! dec2 {
                ($buf:expr, $bc:expr, $dst:expr) => {{
                    // SAFETY: `X2_SHIFT == 53`, so `$buf >> 53 < 2048 == entries2.len()`.
                    let e = unsafe { *entries2.get_unchecked(($buf >> X2_SHIFT) as usize) };
                    let nb = (e >> 16) & 0xFF;
                    $buf <<= nb;
                    $bc += nb;
                    // SAFETY: Loop entry guarantees `$dst <= start + c_i - 8`; 4 calls write at most
                    // 2 bytes per call (`<= start + c_i`), never overlapping adjacent stream segments.
                    unsafe {
                        $dst.cast::<u16>().write_unaligned((e as u16).to_le());
                        $dst = $dst.add((e >> 24) as usize);
                    }
                }};
            }

            macro_rules! dec2_last {
                ($buf:expr, $bc:expr, $dst:expr) => {{
                    // SAFETY: `$buf >> X2_SHIFT < 2048 == entries2.len()`.
                    let e = unsafe { *entries2.get_unchecked(($buf >> X2_SHIFT) as usize) };
                    $bc += (e >> 16) & 0xFF;
                    // SAFETY: After 3 prior `dec2!` calls (`<= +6` bytes), `$dst <= start + c_i - 2`,
                    // so writing 2 bytes stays strictly within `[start, start + c_i)`.
                    unsafe {
                        $dst.cast::<u16>().write_unaligned((e as u16).to_le());
                        $dst = $dst.add((e >> 24) as usize);
                    }
                }};
            }

            macro_rules! refill {
                ($sptr:expr, $p:expr, $bc:expr, $buf:expr) => {{
                    // `$bc` starts `<= 7` and 4 `dec2` calls add at most `4 * 11 = 44`, so
                    // `($bc >> 3) <= 6 < 8 <= $p` and `$p + 8 <= stream.len()`.
                    $p -= ($bc >> 3) as usize;
                    $bc &= 7;
                    // SAFETY: `$p + 8 <= stream.len()`, so unaligned 8-byte read is in bounds.
                    let raw = unsafe { u64::from_le($sptr.add($p).cast::<u64>().read_unaligned()) };
                    $buf = raw << $bc;
                }};
            }

            // 4-stream x 4-lookup 2-symbol ILP loop (up to 32 literals per iteration).
            while d1 <= end1
                && d2 <= end2
                && d3 <= end3
                && d4 <= end4
                && p1 >= 8
                && p2 >= 8
                && p3 >= 8
                && p4 >= 8
            {
                dec2!(buf1, bc1, d1);
                dec2!(buf2, bc2, d2);
                dec2!(buf3, bc3, d3);
                dec2!(buf4, bc4, d4);

                dec2!(buf1, bc1, d1);
                dec2!(buf2, bc2, d2);
                dec2!(buf3, bc3, d3);
                dec2!(buf4, bc4, d4);

                dec2!(buf1, bc1, d1);
                dec2!(buf2, bc2, d2);
                dec2!(buf3, bc3, d3);
                dec2!(buf4, bc4, d4);

                dec2_last!(buf1, bc1, d1);
                dec2_last!(buf2, bc2, d2);
                dec2_last!(buf3, bc3, d3);
                dec2_last!(buf4, bc4, d4);

                refill!(s1_ptr, p1, bc1, buf1);
                refill!(s2_ptr, p2, bc2, buf2);
                refill!(s3_ptr, p3, bc3, buf3);
                refill!(s4_ptr, p4, bc4, buf4);
            }

            // Finish any remaining bulk bytes of individual streams with 2-symbol decode.
            macro_rules! drain_x2 {
                ($sptr:expr, $p:expr, $bc:expr, $buf:expr, $d:expr, $end:expr, $r:expr, $base_off:expr) => {{
                    while $d <= $end && $p >= 8 {
                        dec2!($buf, $bc, $d);
                        dec2!($buf, $bc, $d);
                        dec2!($buf, $bc, $d);
                        dec2_last!($buf, $bc, $d);
                        refill!($sptr, $p, $bc, $buf);
                    }
                    // SAFETY: `$base_off <= base + total_regen <= out.capacity()`, and `$d` was
                    // derived from `out_ptr.add($base_off)` within the same allocation.
                    let start_d = unsafe { out_ptr.add($base_off) };
                    if $d != start_d {
                        // SAFETY: `$p + 8 <= stream.len()` holds after every `refill!`.
                        let raw =
                            unsafe { u64::from_le($sptr.add($p).cast::<u64>().read_unaligned()) };
                        $r.set_state($p, raw, $bc);
                    }
                    // SAFETY: `$d >= start_d` and both point into `out`'s single allocation.
                    unsafe { $d.offset_from(start_d) as usize }
                }};
            }

            let k1 = drain_x2!(s1_ptr, p1, bc1, buf1, d1, end1, r1, o1);
            let k2 = drain_x2!(s2_ptr, p2, bc2, buf2, d2, end2, r2, o2);
            let k3 = drain_x2!(s3_ptr, p3, bc3, buf3, d3, end3, r3, o3);
            let k4 = drain_x2!(s4_ptr, p4, bc4, buf4, d4, end4, r4, o4);
            (k1, k2, k3, k4)
        } else {
            let shift = 64 - max_bits;
            let s1_ptr = s1.as_ptr();
            let s2_ptr = s2.as_ptr();
            let s3_ptr = s3.as_ptr();
            let s4_ptr = s4.as_ptr();

            let mut p1 = r1.ptr();
            let mut p2 = r2.ptr();
            let mut p3 = r3.ptr();
            let mut p4 = r4.ptr();

            let mut bc1 = r1.bits_consumed();
            let mut bc2 = r2.bits_consumed();
            let mut bc3 = r3.bits_consumed();
            let mut bc4 = r4.bits_consumed();

            let mut buf1 = r1.bit_container().wrapping_shl(bc1);
            let mut buf2 = r2.bit_container().wrapping_shl(bc2);
            let mut buf3 = r3.bit_container().wrapping_shl(bc3);
            let mut buf4 = r4.bit_container().wrapping_shl(bc4);

            macro_rules! dec1 {
                ($buf:expr, $bc:expr) => {{
                    // SAFETY: `shift == 64 - max_bits`, so `$buf >> shift < entries.len()`.
                    let e = unsafe { *entries.get_unchecked(($buf >> shift) as usize) };
                    let nb = (e >> 8) as u32;
                    $buf <<= nb;
                    $bc += nb;
                    (e & 0xFF) as u32
                }};
            }

            macro_rules! dec1_last {
                ($buf:expr, $bc:expr) => {{
                    // SAFETY: `$buf >> shift < entries.len()`.
                    let e = unsafe { *entries.get_unchecked(($buf >> shift) as usize) };
                    $bc += (e >> 8) as u32;
                    (e & 0xFF) as u32
                }};
            }

            macro_rules! refill1 {
                ($sptr:expr, $p:expr, $bc:expr, $buf:expr) => {{
                    // `$bc <= 7 + 44 = 51` => `($bc >> 3) <= 6 < 8 <= $p` and `$p + 8 <= stream.len()`.
                    $p -= ($bc >> 3) as usize;
                    $bc &= 7;
                    // SAFETY: `$p + 8 <= stream.len()`, so unaligned 8-byte read is in bounds.
                    let raw = unsafe { u64::from_le($sptr.add($p).cast::<u64>().read_unaligned()) };
                    $buf = raw << $bc;
                }};
            }

            let mut i = 0usize;
            // Branchless 4-stream x 4-symbol left-aligned ILP loop (16 literals per iteration, 4 u32 stores).
            while i + 4 <= c4 && p1 >= 8 && p2 >= 8 && p3 >= 8 && p4 >= 8 {
                let mut w1 = dec1!(buf1, bc1);
                let mut w2 = dec1!(buf2, bc2);
                let mut w3 = dec1!(buf3, bc3);
                let mut w4 = dec1!(buf4, bc4);

                w1 |= dec1!(buf1, bc1) << 8;
                w2 |= dec1!(buf2, bc2) << 8;
                w3 |= dec1!(buf3, bc3) << 8;
                w4 |= dec1!(buf4, bc4) << 8;

                w1 |= dec1!(buf1, bc1) << 16;
                w2 |= dec1!(buf2, bc2) << 16;
                w3 |= dec1!(buf3, bc3) << 16;
                w4 |= dec1!(buf4, bc4) << 16;

                w1 |= dec1_last!(buf1, bc1) << 24;
                w2 |= dec1_last!(buf2, bc2) << 24;
                w3 |= dec1_last!(buf3, bc3) << 24;
                w4 |= dec1_last!(buf4, bc4) << 24;

                refill1!(s1_ptr, p1, bc1, buf1);
                refill1!(s2_ptr, p2, bc2, buf2);
                refill1!(s3_ptr, p3, bc3, buf3);
                refill1!(s4_ptr, p4, bc4, buf4);

                // SAFETY: `i + 4 <= c4 <= c3 <= c2 <= c1`, so each 4-byte write stays inside its
                // disjoint stream slice `[o_k, o_k + c_k)` within `out`'s reserved capacity.
                unsafe {
                    out_ptr
                        .add(o1 + i)
                        .cast::<u32>()
                        .write_unaligned(w1.to_le());
                    out_ptr
                        .add(o2 + i)
                        .cast::<u32>()
                        .write_unaligned(w2.to_le());
                    out_ptr
                        .add(o3 + i)
                        .cast::<u32>()
                        .write_unaligned(w3.to_le());
                    out_ptr
                        .add(o4 + i)
                        .cast::<u32>()
                        .write_unaligned(w4.to_le());
                }
                i += 4;
            }
            if i > 0 {
                // SAFETY: `p1..p4` each satisfy `p_k + 8 <= s_k.len()` after `refill1!`.
                let raw1 = unsafe { u64::from_le(s1_ptr.add(p1).cast::<u64>().read_unaligned()) };
                let raw2 = unsafe { u64::from_le(s2_ptr.add(p2).cast::<u64>().read_unaligned()) };
                let raw3 = unsafe { u64::from_le(s3_ptr.add(p3).cast::<u64>().read_unaligned()) };
                let raw4 = unsafe { u64::from_le(s4_ptr.add(p4).cast::<u64>().read_unaligned()) };
                r1.set_state(p1, raw1, bc1);
                r2.set_state(p2, raw2, bc2);
                r3.set_state(p3, raw3, bc3);
                r4.set_state(p4, raw4, bc4);
            }
            (i, i, i, i)
        };

        // Finish remaining tail of each of the 4 streams
        let finish_tail = |reader: &mut BitReader,
                           start_idx: usize,
                           count: usize,
                           dst_off: usize|
         -> Result<()> {
            let mut k = start_idx;
            while k < count {
                reader.reload();
                if reader.is_empty() {
                    return Err(ZstdError::HuffmanError(
                        "unexpected end of Huffman bitstream",
                    ));
                }
                // SAFETY: `peek_bits(max_bits) < (1 << max_bits) == entries.len()`.
                let e = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
                let len = (e >> 8) as u32;
                if len == 0 {
                    return Err(ZstdError::HuffmanError(
                        "invalid Huffman code during decode",
                    ));
                }
                if reader.bits_left() < len {
                    return Err(ZstdError::HuffmanError("Huffman bitstream overrun"));
                }
                reader.skip_bits(len);
                // SAFETY: `dst_off + k < base + total_regen <= out.capacity()`.
                unsafe {
                    *out_ptr.add(dst_off + k) = e as u8;
                }
                k += 1;
            }
            reader.reload();
            if reader.ptr() != 0 || reader.bits_consumed() != 64 {
                return Err(ZstdError::HuffmanError(
                    "Huffman bitstream not cleanly exhausted",
                ));
            }
            Ok(())
        };

        finish_tail(&mut r1, k1, c1, o1)?;
        finish_tail(&mut r2, k2, c2, o2)?;
        finish_tail(&mut r3, k3, c3, o3)?;
        finish_tail(&mut r4, k4, c4, o4)?;

        // SAFETY: All 4 disjoint segments `[o1..o2)`, `[o2..o3)`, `[o3..o4)`, `[o4..base + total_regen)`
        // are fully initialized (`c1 + c2 + c3 + c4 == total_regen`).
        unsafe {
            out.set_len(base + total_regen);
        }
        Ok(())
    }
}

impl HuffmanTable {
    /// Build a Huffman table from **complete** symbol weights (all symbols present,
    /// `sum(2^(w-1)) == 2^max_bits`).
    pub fn from_weights(weights: &[u8]) -> Result<Self> {
        if weights.len() > MAX_SYMBOLS {
            return Err(ZstdError::HuffmanError("too many symbols"));
        }

        let mut sum_weight: u32 = 0;
        let mut max_w: u8 = 0;
        for &w in weights {
            if w > MAX_CODE_LEN {
                return Err(ZstdError::HuffmanError("weight exceeds max_bits"));
            }
            if w > 0 {
                sum_weight += 1u32 << (w as u32 - 1);
                if w > max_w {
                    max_w = w;
                }
            }
        }
        if sum_weight == 0 {
            return Err(ZstdError::HuffmanError("all weights are zero"));
        }
        let max_bits = sum_weight.next_power_of_two().ilog2() as u8;
        if max_bits == 0 || max_bits > MAX_CODE_LEN || max_w > max_bits {
            return Err(ZstdError::HuffmanError("max_bits out of range"));
        }

        let mut lengths = [0u8; MAX_SYMBOLS];
        for (i, &w) in weights.iter().enumerate() {
            if w > 0 {
                lengths[i] = max_bits + 1 - w;
            }
        }

        let codes = canonical_codes_zstd(&lengths, max_bits)?;
        Ok(Self {
            lengths,
            codes,
            max_bits,
        })
    }

    /// Build a Huffman table from serialized weights where the final symbol's weight
    /// is **omitted** and implied by tree completeness (RFC 8878 §4.2.1).
    pub fn from_serialized_weights(serialized_weights: &[u8]) -> Result<Self> {
        if serialized_weights.is_empty() || serialized_weights.len() >= MAX_SYMBOLS {
            return Err(ZstdError::HuffmanError("invalid serialized weight count"));
        }

        let mut sum_weight: u32 = 0;
        for &w in serialized_weights {
            if w > MAX_CODE_LEN {
                return Err(ZstdError::HuffmanError("weight exceeds max code length"));
            }
            if w > 0 {
                sum_weight += 1u32 << (w as u32 - 1);
            }
        }
        if sum_weight == 0 {
            return Err(ZstdError::HuffmanError("all serialized weights are zero"));
        }

        let max_bits = (sum_weight.ilog2() as u8) + 1;
        if max_bits > MAX_CODE_LEN {
            return Err(ZstdError::HuffmanError("implied max_bits out of range"));
        }

        let total_weight = 1u32 << max_bits;
        let leftover = total_weight - sum_weight;
        if !leftover.is_power_of_two() {
            return Err(ZstdError::HuffmanError("invalid implied Huffman weight"));
        }
        let last_weight = (leftover.ilog2() as u8) + 1;

        let mut lengths = [0u8; MAX_SYMBOLS];
        for (i, &w) in serialized_weights.iter().enumerate() {
            if w > 0 {
                lengths[i] = max_bits + 1 - w;
            }
        }
        lengths[serialized_weights.len()] = max_bits + 1 - last_weight;

        let codes = canonical_codes_zstd(&lengths, max_bits)?;
        Ok(Self {
            lengths,
            codes,
            max_bits,
        })
    }

    /// Build a length-limited (<= 11 bits) complete Huffman table from symbol frequencies.
    pub fn from_frequencies(freqs: &[u32]) -> Result<Self> {
        let n = freqs.len().min(MAX_SYMBOLS);
        if freqs.iter().take(n).all(|&f| f == 0) {
            return Err(ZstdError::HuffmanError("all frequencies are zero"));
        }

        let lengths = build_lengths(freqs, MAX_CODE_LEN)?;
        let max_bits = lengths.iter().copied().max().unwrap_or(1).max(1);
        let codes = canonical_codes_zstd(&lengths, max_bits)?;

        Ok(Self {
            lengths,
            codes,
            max_bits,
        })
    }

    /// Return true if every symbol with `freqs[s] > 0` has a code in this table.
    pub fn covers(&self, freqs: &[u32; MAX_SYMBOLS]) -> bool {
        for s in 0..MAX_SYMBOLS {
            if freqs[s] > 0 && self.lengths[s] == 0 {
                return false;
            }
        }
        true
    }

    /// Compute exact encoded bit count (excluding sentinel padding and headers) for `freqs`.
    pub fn estimate_bits(&self, freqs: &[u32; MAX_SYMBOLS]) -> usize {
        let mut bits = 0usize;
        for s in 0..MAX_SYMBOLS {
            let f = freqs[s] as usize;
            if f > 0 {
                bits += f * self.lengths[s] as usize;
            }
        }
        bits
    }

    /// Encode `data` as a single RFC 8878 backward Huffman bitstream.
    pub fn encode(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len() + 16);
        self.encode_stream_into(data, &mut out)?;
        Ok(out)
    }

    /// Encode `data` assuming every byte in `data` is already known to be present in `self`.
    #[inline]
    pub fn encode_stream_unchecked_into(&self, data: &[u8], out: &mut Vec<u8>) {
        let packed = build_packed(&self.lengths, &self.codes);
        Self::encode_stream_with_packed(&packed, data, out);
    }

    #[inline(always)]
    fn encode_stream_with_packed(packed: &[u32; MAX_SYMBOLS], data: &[u8], out: &mut Vec<u8>) {
        // Worst case: 11 bits/symbol (< 1.5 B/sym) + sentinel + 8B unaligned flush slop <= 2*len + 16.
        out.reserve(data.len().saturating_mul(2).saturating_add(16));
        let start_len = out.len();
        // SAFETY: `start_len == out.len() <= out.capacity()`, so `dst` points to the spare region.
        let dst = unsafe { out.as_mut_ptr().add(start_len) };
        let src = data.as_ptr();

        let mut pending: u64 = 0;
        let mut pending_bits: u32 = 0;
        let mut written = 0usize;
        let mut i = data.len();

        while i >= 4 {
            i -= 4;
            // SAFETY: `i + 4 <= data.len()`, so 4 bytes from `src.add(i)` are readable unaligned.
            let w = unsafe { u32::from_le(src.add(i).cast::<u32>().read_unaligned()) };
            // SAFETY: Each extracted byte is in `0..256 == MAX_SYMBOLS == packed.len()`.
            let p0 = unsafe { *packed.get_unchecked((w >> 24) as usize) };
            let p1 = unsafe { *packed.get_unchecked(((w >> 16) & 0xFF) as usize) };
            let p2 = unsafe { *packed.get_unchecked(((w >> 8) & 0xFF) as usize) };
            let p3 = unsafe { *packed.get_unchecked((w & 0xFF) as usize) };

            let l0 = p0 >> 16;
            let l1 = p1 >> 16;
            let l2 = p2 >> 16;
            let l3 = p3 >> 16;
            debug_assert!(l0 > 0 && l1 > 0 && l2 > 0 && l3 > 0);

            let c0 = (p0 & 0xFFFF) as u64;
            let c1 = (p1 & 0xFFFF) as u64;
            let c2 = (p2 & 0xFFFF) as u64;
            let c3 = (p3 & 0xFFFF) as u64;

            let b01 = l0 + l1;
            let quad = (c0 | (c1 << l0)) | ((c2 | (c3 << l2)) << b01);

            pending |= quad << pending_bits;
            pending_bits += b01 + l2 + l3;

            let n_bytes = (pending_bits >> 3) as usize;
            // SAFETY: Each symbol is `<= 11` bits, so `written + 8 <= data.len() * 2 + 16 <= spare`.
            unsafe {
                dst.add(written)
                    .cast::<u64>()
                    .write_unaligned(pending.to_le());
            }
            written += n_bytes;
            pending >>= (n_bytes << 3) as u32;
            pending_bits &= 7;
        }

        while i > 0 {
            i -= 1;
            // SAFETY: `i < data.len()` and `*src.add(i) as usize < 256 == packed.len()`.
            let p = unsafe { *packed.get_unchecked(*src.add(i) as usize) };
            let l = p >> 16;
            debug_assert!(l > 0);
            pending |= ((p & 0xFFFF) as u64) << pending_bits;
            pending_bits += l;
        }

        pending |= 1u64 << pending_bits;
        pending_bits += 1;
        let rem_bytes = pending_bits.div_ceil(8) as usize;
        // SAFETY: `written + 8 <= data.len() * 2 + 16` (reserved above), `rem_bytes <= 6 <= 8`,
        // and all bytes in `start_len..start_len + written + rem_bytes` have been initialized.
        unsafe {
            dst.add(written)
                .cast::<u64>()
                .write_unaligned(pending.to_le());
            out.set_len(start_len + written + rem_bytes);
        }
    }

    /// Encode `data` as 4 RFC 8878 interleaved backward Huffman streams directly into `out`,
    /// assuming every byte in `data` is already covered by `self`.
    pub fn encode_four_streams_unchecked_into(&self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let packed = build_packed(&self.lengths, &self.codes);
        let per = data.len().div_ceil(4);
        let s1_end = per.min(data.len());
        let s2_end = (2 * per).min(data.len());
        let s3_end = (3 * per).min(data.len());

        let base = out.len();
        out.reserve(data.len().saturating_mul(2).saturating_add(64));
        out.extend_from_slice(&[0u8; 6]); // placeholder jump table

        let p1 = out.len();
        Self::encode_stream_with_packed(&packed, &data[..s1_end], out);
        let c1_len = out.len() - p1;

        let p2 = out.len();
        Self::encode_stream_with_packed(&packed, &data[s1_end..s2_end], out);
        let c2_len = out.len() - p2;

        let p3 = out.len();
        Self::encode_stream_with_packed(&packed, &data[s2_end..s3_end], out);
        let c3_len = out.len() - p3;

        Self::encode_stream_with_packed(&packed, &data[s3_end..], out);

        if c1_len > u16::MAX as usize || c2_len > u16::MAX as usize || c3_len > u16::MAX as usize {
            out.truncate(base);
            return Err(ZstdError::HuffmanError("Huffman sub-stream exceeds 64 KiB"));
        }

        out[base..base + 2].copy_from_slice(&(c1_len as u16).to_le_bytes());
        out[base + 2..base + 4].copy_from_slice(&(c2_len as u16).to_le_bytes());
        out[base + 4..base + 6].copy_from_slice(&(c3_len as u16).to_le_bytes());
        Ok(())
    }

    /// Encode `data` as a single RFC 8878 backward Huffman bitstream, appending directly to `out`.
    ///
    /// Uses 4-symbol unrolled branchless `u64` flushing with zero intermediate allocations.
    pub fn encode_stream_into(&self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if self.max_bits > MAX_CODE_LEN || self.lengths.iter().any(|&l| l > MAX_CODE_LEN) {
            return Err(ZstdError::HuffmanError("Huffman code length exceeds 11"));
        }
        // Worst case: 11 bits/symbol + sentinel + 8-byte unaligned flush slop.
        out.reserve(data.len().saturating_mul(2).saturating_add(16));
        let start_len = out.len();
        // SAFETY: `start_len == out.len() <= out.capacity()`, so `dst` points to the spare region.
        let dst = unsafe { out.as_mut_ptr().add(start_len) };
        let lengths = &self.lengths;
        let codes = &self.codes;

        let mut pending: u64 = 0;
        let mut pending_bits: u32 = 0;
        let mut written = 0usize;
        let mut i = data.len();

        while i >= 4 {
            // SAFETY: `i >= 4` and `i <= data.len()`, so indices `i-4..i` are in bounds.
            let s0 = unsafe { *data.get_unchecked(i - 1) } as usize;
            let s1 = unsafe { *data.get_unchecked(i - 2) } as usize;
            let s2 = unsafe { *data.get_unchecked(i - 3) } as usize;
            let s3 = unsafe { *data.get_unchecked(i - 4) } as usize;
            i -= 4;

            let l0 = lengths[s0];
            let l1 = lengths[s1];
            let l2 = lengths[s2];
            let l3 = lengths[s3];
            if (l0 == 0) | (l1 == 0) | (l2 == 0) | (l3 == 0) {
                return Err(ZstdError::HuffmanError("symbol not in table"));
            }

            // pending_bits <= 7 before loop; 7 + 4*11 = 51 <= 64 bits.
            pending |= (codes[s0] as u64) << pending_bits;
            pending_bits += l0 as u32;
            pending |= (codes[s1] as u64) << pending_bits;
            pending_bits += l1 as u32;
            pending |= (codes[s2] as u64) << pending_bits;
            pending_bits += l2 as u32;
            pending |= (codes[s3] as u64) << pending_bits;
            pending_bits += l3 as u32;

            let n_bytes = (pending_bits >> 3) as usize;
            // SAFETY: Every code length `<= 11`, so `written + 8 <= data.len() * 2 + 16 <= spare`.
            unsafe {
                dst.add(written)
                    .cast::<u64>()
                    .write_unaligned(pending.to_le());
            }
            written += n_bytes;
            pending >>= (n_bytes << 3) as u32;
            pending_bits &= 7;
        }

        while i > 0 {
            i -= 1;
            // SAFETY: `i < data.len()`.
            let s = unsafe { *data.get_unchecked(i) } as usize;
            let l = lengths[s];
            if l == 0 {
                return Err(ZstdError::HuffmanError("symbol not in table"));
            }
            pending |= (codes[s] as u64) << pending_bits;
            pending_bits += l as u32;
        }

        // Write sentinel '1' bit and flush remaining bytes (pending_bits <= 7 + 33 + 1 = 41 <= 64).
        pending |= 1u64 << pending_bits;
        pending_bits += 1;
        let rem_bytes = pending_bits.div_ceil(8) as usize;
        // SAFETY: `written + 8 <= data.len() * 2 + 16` (reserved above), `rem_bytes <= 6 <= 8`,
        // and all bytes in `start_len..start_len + written + rem_bytes` are initialized.
        unsafe {
            dst.add(written)
                .cast::<u64>()
                .write_unaligned(pending.to_le());
            out.set_len(start_len + written + rem_bytes);
        }
        Ok(())
    }

    /// Encode `data` as 4 RFC 8878 interleaved backward Huffman streams with a 6-byte jump table.
    pub fn encode_four_streams(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len() + 32);
        self.encode_four_streams_into(data, &mut out)?;
        Ok(out)
    }

    /// Encode `data` as 4 RFC 8878 interleaved backward Huffman streams directly into `out`.
    pub fn encode_four_streams_into(&self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let per = data.len().div_ceil(4);
        let s1_end = per.min(data.len());
        let s2_end = (2 * per).min(data.len());
        let s3_end = (3 * per).min(data.len());

        let base = out.len();
        out.reserve(data.len().saturating_mul(2).saturating_add(64));
        out.extend_from_slice(&[0u8; 6]); // placeholder jump table

        let p1 = out.len();
        self.encode_stream_into(&data[..s1_end], out)?;
        let c1_len = out.len() - p1;

        let p2 = out.len();
        self.encode_stream_into(&data[s1_end..s2_end], out)?;
        let c2_len = out.len() - p2;

        let p3 = out.len();
        self.encode_stream_into(&data[s2_end..s3_end], out)?;
        let c3_len = out.len() - p3;

        self.encode_stream_into(&data[s3_end..], out)?;

        if c1_len > u16::MAX as usize || c2_len > u16::MAX as usize || c3_len > u16::MAX as usize {
            out.truncate(base);
            return Err(ZstdError::HuffmanError("Huffman sub-stream exceeds 64 KiB"));
        }

        out[base..base + 2].copy_from_slice(&(c1_len as u16).to_le_bytes());
        out[base + 2..base + 4].copy_from_slice(&(c2_len as u16).to_le_bytes());
        out[base + 4..base + 6].copy_from_slice(&(c3_len as u16).to_le_bytes());
        Ok(())
    }

    /// Decode a single backward Huffman bitstream into `max_symbols` symbols.
    pub fn decode(&self, data: &[u8], _bit_count: usize, max_symbols: usize) -> Result<Vec<u8>> {
        let dt = HuffmanDecodeTable::from_huffman_table(self);
        let mut out = Vec::with_capacity(max_symbols);
        dt.decode_stream_into(data, max_symbols, &mut out)?;
        Ok(out)
    }

    /// Compute full symbol weights (trimmed of trailing zeros; includes last active symbol).
    pub fn to_weights(&self) -> Vec<u8> {
        let mut weights = vec![0u8; MAX_SYMBOLS];
        for sym in 0..MAX_SYMBOLS {
            let len = self.lengths[sym];
            if len > 0 {
                weights[sym] = self.max_bits + 1 - len;
            }
        }
        while weights.last() == Some(&0) {
            weights.pop();
        }
        weights
    }
}

/// Assign canonical zstd Huffman codes per RFC 8878 §4.2.1.3.
///
/// Longest codes (weight 1) start at 0; shorter codes occupy the upper range.
fn canonical_codes_zstd(lengths: &[u8; MAX_SYMBOLS], max_bits: u8) -> Result<[u16; MAX_SYMBOLS]> {
    let mut weight_count = [0u32; MAX_CODE_LEN as usize + 2];
    for &len in lengths {
        if len > 0 {
            if len > max_bits {
                return Err(ZstdError::HuffmanError("length exceeds max_bits"));
            }
            let w = (max_bits + 1 - len) as usize;
            weight_count[w] += 1;
        }
    }

    if weight_count[1] == 0 {
        return Err(ZstdError::HuffmanError(
            "Huffman table missing weight-1 symbols",
        ));
    }

    let mut next_code = [0u32; MAX_CODE_LEN as usize + 2];
    let mut val = 0u32;
    for w in 1..=max_bits as usize {
        next_code[w] = val;
        val = (val + weight_count[w]) >> 1;
    }

    let mut codes = [0u16; MAX_SYMBOLS];
    for sym in 0..MAX_SYMBOLS {
        let len = lengths[sym];
        if len > 0 {
            let w = (max_bits + 1 - len) as usize;
            codes[sym] = next_code[w] as u16;
            next_code[w] += 1;
        }
    }

    Ok(codes)
}

/// Build an exact complete length-limited Huffman code-length array (<= `max_len` bits).
///
/// Uses zero-allocation stack-resident two-queue Huffman tree construction.
fn build_lengths(freqs: &[u32], max_len: u8) -> Result<[u8; MAX_SYMBOLS]> {
    let n_in = freqs.len().min(MAX_SYMBOLS);
    let mut lengths = [0u8; MAX_SYMBOLS];

    let mut leaves = [(0u32, 0u8); MAX_SYMBOLS];
    let mut num_sym = 0usize;
    for (i, &f) in freqs[..n_in].iter().enumerate() {
        if f > 0 {
            leaves[num_sym] = (f, i as u8);
            num_sym += 1;
        }
    }

    if num_sym == 0 {
        return Err(ZstdError::HuffmanError("no symbols with nonzero frequency"));
    }
    if num_sym == 1 {
        lengths[leaves[0].1 as usize] = 1;
        return Ok(lengths);
    }

    leaves[..num_sym].sort_unstable();

    // Two-queue linear-time Huffman construction (leaves[0..num_sym] and internal[0..num_sym-1]).
    // Node indices: 0..num_sym are leaves, num_sym..2*num_sym-1 are internal nodes.
    let mut internal = [0u64; MAX_SYMBOLS];
    let mut parent = [0u16; MAX_SYMBOLS * 2];
    let mut leaf_head = 0usize;
    let mut int_head = 0usize;

    let total_nodes = 2 * num_sym - 1;
    for (int_tail, cur_node) in (num_sym..total_nodes).enumerate() {
        let mut pick = || -> (u64, usize) {
            let take_leaf = leaf_head < num_sym
                && (int_head >= int_tail || (leaves[leaf_head].0 as u64) <= internal[int_head]);
            if take_leaf {
                let idx = leaf_head;
                leaf_head += 1;
                (leaves[idx].0 as u64, idx)
            } else {
                let idx = int_head;
                int_head += 1;
                (internal[idx], num_sym + idx)
            }
        };
        let (f1, c1) = pick();
        let (f2, c2) = pick();
        parent[c1] = cur_node as u16;
        parent[c2] = cur_node as u16;
        internal[int_tail] = f1 + f2;
    }

    // Compute depths top-down in one reverse pass (root is total_nodes - 1 with depth 0).
    let mut depth = [0u8; MAX_SYMBOLS * 2];
    for node in (0..total_nodes - 1).rev() {
        depth[node] = depth[parent[node] as usize] + 1;
    }

    let mut any_clamped = false;
    for i in 0..num_sym {
        let sym = leaves[i].1 as usize;
        let d = depth[i];
        if d > max_len {
            lengths[sym] = max_len;
            any_clamped = true;
        } else {
            lengths[sym] = d;
        }
    }

    if any_clamped {
        // Restore exact Kraft completeness: sum(2^(max_len - len)) == 2^max_len.
        // `leaves[..num_sym]` is already sorted ascending by `(freq, sym)`.
        let target: u64 = 1u64 << max_len;
        let mut kraft: u64 = 0;
        for &(_, s) in &leaves[..num_sym] {
            kraft += 1u64 << (max_len - lengths[s as usize]);
        }

        while kraft > target {
            let mut changed = false;
            for &(_, s) in &leaves[..num_sym] {
                let si = s as usize;
                if lengths[si] < max_len {
                    let delta = 1u64 << (max_len - lengths[si] - 1);
                    lengths[si] += 1;
                    kraft -= delta;
                    changed = true;
                    if kraft <= target {
                        break;
                    }
                }
            }
            if !changed {
                return Err(ZstdError::HuffmanError("cannot enforce max code length"));
            }
        }

        while kraft < target {
            let mut changed = false;
            for &(_, s) in leaves[..num_sym].iter().rev() {
                let si = s as usize;
                if lengths[si] > 1 {
                    let delta = 1u64 << (max_len - lengths[si]);
                    if kraft + delta <= target {
                        lengths[si] -= 1;
                        kraft += delta;
                        changed = true;
                        if kraft == target {
                            break;
                        }
                    }
                }
            }
            if !changed {
                return Err(ZstdError::HuffmanError("cannot balance Kraft sum"));
            }
        }
    }

    Ok(lengths)
}

/// Read an RFC 8878 Huffman tree description from a compressed literals section (zero heap alloc).
///
/// Returns `(table, bytes_consumed)`.
pub fn read_huffman_header(data: &[u8]) -> Result<(HuffmanTable, usize)> {
    if data.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }
    let header_byte = data[0];
    let mut weights_buf = [0u8; MAX_SYMBOLS];

    if header_byte < 128 {
        // FSE-compressed weights (two-state interleaved)
        let fse_size = header_byte as usize;
        if fse_size == 0 || data.len() < 1 + fse_size {
            return Err(ZstdError::UnexpectedEof);
        }
        let fse_data = &data[1..1 + fse_size];
        let num_weights = decode_fse_weights_into(fse_data, &mut weights_buf)?;
        let table = HuffmanTable::from_serialized_weights(&weights_buf[..num_weights])?;
        Ok((table, 1 + fse_size))
    } else {
        // Direct representation: header_byte = num_weights + 127 (1..=128 weights, +1 implied)
        // High nibble first per RFC 8878 §4.2.1.2!
        let num_weights = header_byte as usize - 127;
        let weight_bytes = num_weights.div_ceil(2);
        if data.len() < 1 + weight_bytes {
            return Err(ZstdError::UnexpectedEof);
        }
        for i in 0..num_weights {
            let byte = data[1 + (i >> 1)];
            weights_buf[i] = if (i & 1) == 0 { byte >> 4 } else { byte & 0x0F };
        }
        let table = HuffmanTable::from_serialized_weights(&weights_buf[..num_weights])?;
        Ok((table, 1 + weight_bytes))
    }
}

/// Serialize a Huffman tree description in RFC 8878 format, choosing the smaller of
/// direct 4-bit representation (<= 128 stored weights) and two-state FSE compression.
///
/// Returns `None` only if the table cannot be serialized (e.g. >128 weights and FSE > 127 bytes).
pub fn write_huffman_header(table: &HuffmanTable) -> Option<Vec<u8>> {
    let full_weights = table.to_weights();
    if full_weights.len() < 2 {
        return None;
    }
    // Omit the final active symbol's weight (implied by tree completeness).
    let serialized = &full_weights[..full_weights.len() - 1];
    let num_weights = serialized.len();

    let direct = if num_weights <= 128 {
        let weight_bytes = num_weights.div_ceil(2);
        let mut out = Vec::with_capacity(1 + weight_bytes);
        out.push((num_weights + 127) as u8);
        for i in (0..num_weights).step_by(2) {
            let hi = serialized[i];
            let lo = if i + 1 < num_weights {
                serialized[i + 1]
            } else {
                0
            };
            out.push((hi << 4) | lo);
        }
        Some(out)
    } else {
        None
    };

    let fse = encode_fse_weights(serialized);

    match (direct, fse) {
        (Some(d), Some(f)) => {
            if f.len() < d.len() {
                Some(f)
            } else {
                Some(d)
            }
        }
        (Some(d), None) => Some(d),
        (None, Some(f)) => Some(f),
        (None, None) => None,
    }
}

/// Compress Huffman weights using RFC 8878 §4.2.1.1 two-state interleaved FSE.
fn encode_fse_weights(weights: &[u8]) -> Option<Vec<u8>> {
    if weights.len() < 2 {
        return None;
    }
    let mut counts = [0u32; MAX_CODE_LEN as usize + 1];
    let mut distinct = 0usize;
    let mut max_w = 0usize;
    for &w in weights {
        let wi = w as usize;
        if wi >= counts.len() {
            return None;
        }
        if counts[wi] == 0 {
            distinct += 1;
        }
        counts[wi] += 1;
        if wi > max_w {
            max_w = wi;
        }
    }
    if distinct < 2 {
        return None;
    }

    let table_log = optimal_table_log(MAX_WEIGHT_FSE_LOG, weights.len(), max_w);
    let norm = normalize_counts(&counts[..=max_w], weights.len() as u32, table_log).ok()?;
    let ncount = write_distribution_table(&norm, table_log).ok()?;
    let ctable = FseCTable::from_norm(&norm, table_log).ok()?;

    // Two-state interleaved FSE encoding (exact inverse of FSE_decompress_wksp)
    let mut writer = BitWriter::new();
    let mut idx = weights.len();
    let (mut state1, mut state2);
    if idx & 1 != 0 {
        idx -= 1;
        state1 = ctable.init_state(weights[idx] as usize);
        idx -= 1;
        state2 = ctable.init_state(weights[idx] as usize);
        idx -= 1;
        ctable.encode_symbol(&mut state1, weights[idx] as usize, &mut writer);
    } else {
        idx -= 1;
        state2 = ctable.init_state(weights[idx] as usize);
        idx -= 1;
        state1 = ctable.init_state(weights[idx] as usize);
    }
    while idx >= 2 {
        idx -= 1;
        ctable.encode_symbol(&mut state2, weights[idx] as usize, &mut writer);
        idx -= 1;
        ctable.encode_symbol(&mut state1, weights[idx] as usize, &mut writer);
    }
    ctable.flush_state(state2, &mut writer);
    ctable.flush_state(state1, &mut writer);
    let bitstream = writer.finish();

    let payload_len = ncount.len() + bitstream.len();
    if payload_len == 0 || payload_len >= 128 {
        return None;
    }

    let mut out = Vec::with_capacity(1 + payload_len);
    out.push(payload_len as u8);
    out.extend_from_slice(&ncount);
    out.extend_from_slice(&bitstream);
    Some(out)
}

/// Decode RFC 8878 §4.2.1.1 two-state interleaved FSE-encoded Huffman weights directly into a
/// stack buffer (zero heap allocations; weight FSE table size is at most 2^6 = 64).
fn decode_fse_weights_into(data: &[u8], weights_out: &mut [u8; MAX_SYMBOLS]) -> Result<usize> {
    let mut norm_buf = [0i16; 256];
    let (norm_len, accuracy_log, consumed) = read_distribution_table_into(data, &mut norm_buf)?;
    if accuracy_log > MAX_WEIGHT_FSE_LOG {
        return Err(ZstdError::HuffmanError(
            "FSE weight table accuracy_log exceeds 6",
        ));
    }

    // Build stack-resident FSE decode table (table_size <= 64).
    let table_size = 1usize << accuracy_log;
    let high_threshold = table_size - 1;
    let step = (table_size >> 1) + (table_size >> 3) + 3;
    let mask = table_size - 1;

    let mut symbol_next = [0u16; 256];
    let mut table_symbol = [0u8; 64];
    let mut pos = high_threshold;
    let mut high_count = 0usize;
    let mut total = 0usize;

    for (sym, &n) in norm_buf[..norm_len].iter().enumerate() {
        if n == -1 {
            if sym > MAX_CODE_LEN as usize {
                return Err(ZstdError::HuffmanError(
                    "FSE weight symbol exceeds max code length",
                ));
            }
            if high_count >= table_size {
                return Err(ZstdError::FseError("too many low-prob symbols"));
            }
            table_symbol[pos] = sym as u8;
            pos = pos.wrapping_sub(1);
            high_count += 1;
            symbol_next[sym] = 1;
            total += 1;
        } else if n > 0 {
            if sym > MAX_CODE_LEN as usize {
                return Err(ZstdError::HuffmanError(
                    "FSE weight symbol exceeds max code length",
                ));
            }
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
    for (sym, &n) in norm_buf[..norm_len].iter().enumerate() {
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

    let mut table = [FseDecodeEntry {
        symbol: 0,
        num_bits: 0,
        base_line: 0,
        next_state: 0,
    }; 64];
    for i in 0..table_size {
        let sym = table_symbol[i];
        let x = symbol_next[sym as usize];
        symbol_next[sym as usize] = x + 1;
        let num_bits = (accuracy_log as u16 - x.ilog2() as u16) as u8;
        let base_line = ((x as u32) << num_bits) as u16 - table_size as u16;
        table[i] = FseDecodeEntry {
            symbol: sym,
            num_bits,
            base_line,
            next_state: x,
        };
    }

    let bitstream = &data[consumed..];
    let mut reader = BitReader::try_new(bitstream)?;
    let state_bits = accuracy_log as u32;
    if reader.bits_left() < 2 * state_bits {
        return Err(ZstdError::UnexpectedEof);
    }
    let mut state1 = reader.read_bits(state_bits) as usize;
    let mut state2 = reader.read_bits(state_bits) as usize;
    let table_slice = &table[..table_size];

    let mut weights_len = 0usize;
    loop {
        if weights_len >= 255 {
            return Err(ZstdError::HuffmanError("too many FSE-decoded weights"));
        }
        if state1 >= table_size || state2 >= table_size {
            return Err(ZstdError::HuffmanError("FSE weight state out of bounds"));
        }
        let e1 = table_slice[state1];
        weights_out[weights_len] = e1.symbol;
        weights_len += 1;
        let nb1 = e1.num_bits as u32;
        if reader.bits_left() < nb1 {
            weights_out[weights_len] = table_slice[state2].symbol;
            weights_len += 1;
            break;
        }
        let extra1 = reader.read_bits(nb1) as usize;
        state1 = e1.base_line as usize + extra1;

        if weights_len >= 255 {
            return Err(ZstdError::HuffmanError("too many FSE-decoded weights"));
        }
        let e2 = table_slice[state2];
        weights_out[weights_len] = e2.symbol;
        weights_len += 1;
        let nb2 = e2.num_bits as u32;
        if reader.bits_left() < nb2 {
            weights_out[weights_len] = table_slice[state1].symbol;
            weights_len += 1;
            break;
        }
        let extra2 = reader.read_bits(nb2) as usize;
        state2 = e2.base_line as usize + extra2;
    }

    Ok(weights_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_huffman_roundtrip() {
        let data: Vec<u8> = b"hello world, this is a test of huffman coding!".to_vec();
        let mut freqs = [0u32; MAX_SYMBOLS];
        for &b in &data {
            freqs[b as usize] += 1;
        }
        let table = HuffmanTable::from_frequencies(&freqs).unwrap();
        let encoded = table.encode(&data).unwrap();
        let decoded = table
            .decode(&encoded, encoded.len() * 8, data.len())
            .unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn test_huffman_single_symbol() {
        let mut freqs = [0u32; MAX_SYMBOLS];
        freqs[b'a' as usize] = 100;
        let table = HuffmanTable::from_frequencies(&freqs).unwrap();
        assert_eq!(table.lengths[b'a' as usize], 1);
    }

    #[test]
    fn test_weights_roundtrip() {
        // Complete tree: weights [3, 2, 1, 1] -> 4 + 2 + 1 + 1 = 8 = 2^3
        let weights = vec![3u8, 2, 1, 1];
        let table = HuffmanTable::from_weights(&weights).unwrap();
        let recovered = table.to_weights();
        assert_eq!(recovered, weights);

        let header = write_huffman_header(&table).unwrap();
        let (decoded_table, consumed) = read_huffman_header(&header).unwrap();
        assert_eq!(consumed, header.len());
        assert_eq!(decoded_table.lengths, table.lengths);
        assert_eq!(decoded_table.codes, table.codes);
    }

    #[test]
    fn test_fse_compressed_weights_all_256_symbols() {
        // Skewed distribution across all 256 byte values (>128 symbols -> requires FSE weights!)
        let mut freqs = [0u32; MAX_SYMBOLS];
        for (i, slot) in freqs.iter_mut().enumerate() {
            *slot = if i < 16 {
                1000 - (i as u32 * 40)
            } else if i < 64 {
                50
            } else {
                1 + (i as u32 % 5)
            };
        }
        let table = HuffmanTable::from_frequencies(&freqs).unwrap();
        assert!(table.max_bits <= MAX_CODE_LEN);

        let header = write_huffman_header(&table).expect("FSE weight header must succeed");
        assert!(
            header[0] < 128,
            "256-symbol table must use FSE-compressed weights"
        );

        let (decoded_table, consumed) = read_huffman_header(&header).unwrap();
        assert_eq!(consumed, header.len());
        assert_eq!(decoded_table.lengths, table.lengths);
        assert_eq!(decoded_table.codes, table.codes);

        // Verify 4-stream encode/decode roundtrip
        let sample: Vec<u8> = (0..1024).map(|i| (i % 256) as u8).collect();
        let four = table.encode_four_streams(&sample).unwrap();
        let dt = HuffmanDecodeTable::from_huffman_table(&decoded_table);
        let s1_len = u16::from_le_bytes([four[0], four[1]]) as usize;
        let s2_len = u16::from_le_bytes([four[2], four[3]]) as usize;
        let s3_len = u16::from_le_bytes([four[4], four[5]]) as usize;
        let mut out = Vec::new();
        let per = sample.len().div_ceil(4);
        let p = 6;
        dt.decode_stream_into(&four[p..p + s1_len], per, &mut out)
            .unwrap();
        dt.decode_stream_into(&four[p + s1_len..p + s1_len + s2_len], per, &mut out)
            .unwrap();
        dt.decode_stream_into(
            &four[p + s1_len + s2_len..p + s1_len + s2_len + s3_len],
            per,
            &mut out,
        )
        .unwrap();
        dt.decode_stream_into(
            &four[p + s1_len + s2_len + s3_len..],
            sample.len() - 3 * per,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, sample);
    }

    #[test]
    fn test_canonical_codes_ordered() {
        let mut freqs = [0u32; MAX_SYMBOLS];
        for (i, f) in [10u32, 8, 5, 3, 1].iter().enumerate() {
            freqs[i] = *f;
        }
        let table = HuffmanTable::from_frequencies(&freqs).unwrap();
        // Shorter codes should be assigned to more frequent symbols
        assert!(table.lengths[0] <= table.lengths[4]);
    }
}
