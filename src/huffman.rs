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
    BitReader, BitWriter, FseCTable, build_decode_table, normalize_counts, optimal_table_log,
    read_distribution_table, write_distribution_table,
};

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
        packed[i] = ((lengths[i] as u32) << 16) | (codes[i] as u32);
    }
    packed
}

/// Fast flat lookup table for Huffman decoding (`2^max_bits` entries).
///
/// Built once per Huffman header and reused across all 4 streams and treeless blocks.
/// Packed as `u16`: low byte = `symbol`, high byte = `code_length` (guaranteed `1..=max_bits`).
#[derive(Debug, Clone)]
pub struct HuffmanDecodeTable {
    pub max_bits: u8,
    /// Flat lookup indexed by top `max_bits` bits: `(len << 8) | sym`.
    pub entries: Vec<u16>,
    /// True when every entry has `len >= 1` (guaranteed for complete zstd trees).
    pub complete: bool,
}

impl HuffmanDecodeTable {
    /// Build a flat decode table from a `HuffmanTable`.
    pub fn from_huffman_table(table: &HuffmanTable) -> Self {
        let mut dt = Self {
            max_bits: 0,
            entries: Vec::new(),
            complete: false,
        };
        dt.rebuild_from(table);
        dt
    }

    /// Rebuild this decode table in-place from `table`, reusing its `Vec` allocation.
    pub fn rebuild_from(&mut self, table: &HuffmanTable) {
        let max_bits = table.max_bits;
        let table_size = 1usize << max_bits;
        self.max_bits = max_bits;
        self.entries.clear();
        self.entries.resize(table_size, 0u16);
        let mut filled = 0usize;
        for sym in 0..MAX_SYMBOLS {
            let len = table.lengths[sym];
            if len == 0 {
                continue;
            }
            let shift = max_bits - len;
            let base = (table.codes[sym] as usize) << shift;
            let fill = 1usize << shift;
            let packed = ((len as u16) << 8) | (sym as u16);
            self.entries[base..base + fill].fill(packed);
            filled += fill;
        }
        self.complete = filled == table_size;
    }

    /// Decode a single backward Huffman bitstream of exact `expected_count` symbols directly into `out`.
    pub fn decode_stream_into(
        &self,
        stream: &[u8],
        expected_count: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if expected_count == 0 {
            return Ok(());
        }
        if stream.is_empty() {
            return Err(ZstdError::UnexpectedEof);
        }

        let max_bits = self.max_bits as u32;
        let entries = self.entries.as_slice();
        let mut reader = BitReader::new(stream);
        reader.reload();

        out.reserve(expected_count + 4);
        let start_len = out.len();
        let out_ptr = out.as_mut_ptr();
        let mut written = 0usize;

        if self.complete {
            // Fast branchless 4-symbol unrolled loop while ptr >= 8 (guarantees >= 64 bits left).
            while written + 4 <= expected_count && reader.ptr() >= 8 {
                let e0 = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
                reader.skip_bits((e0 >> 8) as u32);
                let e1 = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
                reader.skip_bits((e1 >> 8) as u32);
                let e2 = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
                reader.skip_bits((e2 >> 8) as u32);
                let e3 = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
                reader.skip_bits((e3 >> 8) as u32);
                reader.reload_fast();

                let word = (e0 & 0xFF) as u32
                    | (((e1 & 0xFF) as u32) << 8)
                    | (((e2 & 0xFF) as u32) << 16)
                    | (((e3 & 0xFF) as u32) << 24);
                unsafe {
                    out_ptr
                        .add(start_len + written)
                        .cast::<u32>()
                        .write_unaligned(word.to_le());
                }
                written += 4;
            }
        }

        // Tail loop for remaining symbols
        while written < expected_count {
            reader.reload();
            if reader.is_empty() {
                return Err(ZstdError::HuffmanError("unexpected end of Huffman bitstream"));
            }
            let e = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
            let len = (e >> 8) as u32;
            if len == 0 {
                return Err(ZstdError::HuffmanError("invalid Huffman code during decode"));
            }
            if reader.bits_left() < len {
                return Err(ZstdError::HuffmanError("Huffman bitstream overrun"));
            }
            reader.skip_bits(len);
            unsafe {
                *out_ptr.add(start_len + written) = e as u8;
            }
            written += 1;
        }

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
        if total_regen == 0 {
            return Ok(());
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

        let mut r1 = BitReader::new(s1);
        let mut r2 = BitReader::new(s2);
        let mut r3 = BitReader::new(s3);
        let mut r4 = BitReader::new(s4);
        r1.reload();
        r2.reload();
        r3.reload();
        r4.reload();

        out.reserve(total_regen + 4);
        let base = out.len();
        let out_ptr = out.as_mut_ptr();
        let o1 = base;
        let o2 = base + c1;
        let o3 = base + c1 + c2;
        let o4 = base + c1 + c2 + c3;

        let mut i = 0usize;
        // Branchless 4-stream x 4-symbol ILP loop (16 literals per iteration, 4 u32 stores).
        // Checking ptr >= 8 guarantees >= 64 bits left in every reader with zero reload branches.
        while i + 4 <= c4
            && r1.ptr() >= 8
            && r2.ptr() >= 8
            && r3.ptr() >= 8
            && r4.ptr() >= 8
        {
            macro_rules! dec1 {
                ($r:expr) => {{
                    let e = unsafe { *entries.get_unchecked($r.peek_bits(max_bits)) };
                    $r.skip_bits((e >> 8) as u32);
                    (e & 0xFF) as u32
                }};
            }

            let mut w1 = dec1!(r1);
            let mut w2 = dec1!(r2);
            let mut w3 = dec1!(r3);
            let mut w4 = dec1!(r4);

            w1 |= dec1!(r1) << 8;
            w2 |= dec1!(r2) << 8;
            w3 |= dec1!(r3) << 8;
            w4 |= dec1!(r4) << 8;

            w1 |= dec1!(r1) << 16;
            w2 |= dec1!(r2) << 16;
            w3 |= dec1!(r3) << 16;
            w4 |= dec1!(r4) << 16;

            w1 |= dec1!(r1) << 24;
            w2 |= dec1!(r2) << 24;
            w3 |= dec1!(r3) << 24;
            w4 |= dec1!(r4) << 24;

            r1.reload_fast();
            r2.reload_fast();
            r3.reload_fast();
            r4.reload_fast();

            unsafe {
                out_ptr.add(o1 + i).cast::<u32>().write_unaligned(w1.to_le());
                out_ptr.add(o2 + i).cast::<u32>().write_unaligned(w2.to_le());
                out_ptr.add(o3 + i).cast::<u32>().write_unaligned(w3.to_le());
                out_ptr.add(o4 + i).cast::<u32>().write_unaligned(w4.to_le());
            }
            i += 4;
        }

        // Finish remaining tail of each of the 4 streams
        let finish_tail =
            |reader: &mut BitReader, start_idx: usize, count: usize, dst_off: usize| -> Result<()> {
                let mut k = start_idx;
                while k < count {
                    reader.reload();
                    if reader.is_empty() {
                        return Err(ZstdError::HuffmanError("unexpected end of Huffman bitstream"));
                    }
                    let e = unsafe { *entries.get_unchecked(reader.peek_bits(max_bits)) };
                    let len = (e >> 8) as u32;
                    if len == 0 {
                        return Err(ZstdError::HuffmanError("invalid Huffman code during decode"));
                    }
                    if reader.bits_left() < len {
                        return Err(ZstdError::HuffmanError("Huffman bitstream overrun"));
                    }
                    reader.skip_bits(len);
                    unsafe {
                        *out_ptr.add(dst_off + k) = e as u8;
                    }
                    k += 1;
                }
                Ok(())
            };

        finish_tail(&mut r1, i, c1, o1)?;
        finish_tail(&mut r2, i, c2, o2)?;
        finish_tail(&mut r3, i, c3, o3)?;
        finish_tail(&mut r4, i, c4, o4)?;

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
        out.reserve(data.len() * 2 + 16);
        let start_len = out.len();
        let dst = unsafe { out.as_mut_ptr().add(start_len) };
        let src = data.as_ptr();

        let mut pending: u64 = 0;
        let mut pending_bits: u32 = 0;
        let mut written = 0usize;
        let mut i = data.len();

        while i >= 4 {
            i -= 4;
            let w = unsafe { u32::from_le(src.add(i).cast::<u32>().read_unaligned()) };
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
            let p = unsafe { *packed.get_unchecked(*src.add(i) as usize) };
            let l = p >> 16;
            debug_assert!(l > 0);
            pending |= ((p & 0xFFFF) as u64) << pending_bits;
            pending_bits += l;
        }

        pending |= 1u64 << pending_bits;
        pending_bits += 1;
        let rem_bytes = pending_bits.div_ceil(8) as usize;
        unsafe {
            dst.add(written)
                .cast::<u64>()
                .write_unaligned(pending.to_le());
            out.set_len(start_len + written + rem_bytes);
        }
    }

    /// Encode `data` as 4 RFC 8878 interleaved backward Huffman streams directly into `out`,
    /// assuming every byte in `data` is already covered by `self`.
    pub fn encode_four_streams_unchecked_into(
        &self,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let packed = build_packed(&self.lengths, &self.codes);
        let per = data.len().div_ceil(4);
        let s1_end = per.min(data.len());
        let s2_end = (2 * per).min(data.len());
        let s3_end = (3 * per).min(data.len());

        let base = out.len();
        out.reserve(data.len() * 2 + 64);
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

        if c1_len > u16::MAX as usize
            || c2_len > u16::MAX as usize
            || c3_len > u16::MAX as usize
        {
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
        // Worst case: 11 bits/symbol + sentinel + 8-byte unaligned flush slop.
        out.reserve(data.len() * 2 + 16);
        let start_len = out.len();
        let dst = unsafe { out.as_mut_ptr().add(start_len) };
        let lengths = &self.lengths;
        let codes = &self.codes;

        let mut pending: u64 = 0;
        let mut pending_bits: u32 = 0;
        let mut written = 0usize;
        let mut i = data.len();

        while i >= 4 {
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
        out.reserve(data.len() * 2 + 64);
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

        if c1_len > u16::MAX as usize
            || c2_len > u16::MAX as usize
            || c3_len > u16::MAX as usize
        {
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
    let mut int_tail = 0usize;

    let total_nodes = 2 * num_sym - 1;
    for cur_node in num_sym..total_nodes {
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
        int_tail += 1;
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

/// Read an RFC 8878 Huffman tree description from a compressed literals section.
///
/// Returns `(table, bytes_consumed)`.
pub fn read_huffman_header(data: &[u8]) -> Result<(HuffmanTable, usize)> {
    if data.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }
    let header_byte = data[0];

    if header_byte < 128 {
        // FSE-compressed weights (two-state interleaved)
        let fse_size = header_byte as usize;
        if fse_size == 0 || data.len() < 1 + fse_size {
            return Err(ZstdError::UnexpectedEof);
        }
        let fse_data = &data[1..1 + fse_size];
        let weights = decode_fse_weights(fse_data)?;
        let table = HuffmanTable::from_serialized_weights(&weights)?;
        Ok((table, 1 + fse_size))
    } else {
        // Direct representation: header_byte = num_weights + 127 (1..=128 weights, +1 implied)
        // High nibble first per RFC 8878 §4.2.1.2!
        let num_weights = header_byte as usize - 127;
        let weight_bytes = num_weights.div_ceil(2);
        if data.len() < 1 + weight_bytes {
            return Err(ZstdError::UnexpectedEof);
        }
        let mut weights = vec![0u8; num_weights];
        for i in 0..num_weights {
            let byte = data[1 + (i >> 1)];
            weights[i] = if (i & 1) == 0 {
                byte >> 4
            } else {
                byte & 0x0F
            };
        }
        let table = HuffmanTable::from_serialized_weights(&weights)?;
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

/// Decode RFC 8878 §4.2.1.1 two-state interleaved FSE-encoded Huffman weights.
fn decode_fse_weights(data: &[u8]) -> Result<Vec<u8>> {
    let (norm, accuracy_log, consumed) = read_distribution_table(data)?;
    if accuracy_log > MAX_WEIGHT_FSE_LOG {
        return Err(ZstdError::HuffmanError(
            "FSE weight table accuracy_log exceeds 6",
        ));
    }
    let decode_table = build_decode_table(&norm, accuracy_log)?;

    let bitstream = &data[consumed..];
    if bitstream.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }

    let mut reader = BitReader::new(bitstream);
    let state_bits = accuracy_log as u32;
    if reader.bits_left() < 2 * state_bits {
        return Err(ZstdError::UnexpectedEof);
    }
    let mut state1 = reader.read_bits(state_bits) as usize;
    let mut state2 = reader.read_bits(state_bits) as usize;
    let table = decode_table.table.as_slice();

    let mut weights = Vec::with_capacity(255);
    loop {
        if weights.len() >= 255 {
            return Err(ZstdError::HuffmanError("too many FSE-decoded weights"));
        }
        if state1 >= table.len() || state2 >= table.len() {
            return Err(ZstdError::HuffmanError("FSE weight state out of bounds"));
        }
        let e1 = table[state1];
        weights.push(e1.symbol);
        let nb1 = e1.num_bits as u32;
        if reader.bits_left() < nb1 {
            weights.push(table[state2].symbol);
            break;
        }
        let extra1 = reader.read_bits(nb1) as usize;
        state1 = e1.base_line as usize + extra1;

        if weights.len() >= 255 {
            return Err(ZstdError::HuffmanError("too many FSE-decoded weights"));
        }
        let e2 = table[state2];
        weights.push(e2.symbol);
        let nb2 = e2.num_bits as u32;
        if reader.bits_left() < nb2 {
            weights.push(table[state1].symbol);
            break;
        }
        let extra2 = reader.read_bits(nb2) as usize;
        state2 = e2.base_line as usize + extra2;
    }

    Ok(weights)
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
        let decoded = table.decode(&encoded, encoded.len() * 8, data.len()).unwrap();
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
        for i in 0..MAX_SYMBOLS {
            freqs[i] = if i < 16 {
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
        assert!(header[0] < 128, "256-symbol table must use FSE-compressed weights");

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
        dt.decode_stream_into(&four[p..p + s1_len], per, &mut out).unwrap();
        dt.decode_stream_into(&four[p + s1_len..p + s1_len + s2_len], per, &mut out).unwrap();
        dt.decode_stream_into(&four[p + s1_len + s2_len..p + s1_len + s2_len + s3_len], per, &mut out).unwrap();
        dt.decode_stream_into(&four[p + s1_len + s2_len + s3_len..], sample.len() - 3 * per, &mut out).unwrap();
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
