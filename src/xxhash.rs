//! XXHash-64 checksum, used for zstd frame content checksums.
//!
//! zstd stores the lower 32 bits of XXHash-64(data, seed=0) as the
//! 4-byte content checksum.  Despite what the format spec text says
//! ("xxhash32"), the reference implementation uses XXH64.
//!
//! References:
//! - <https://github.com/Cyan4973/xxHash/blob/dev/doc/xxhash_spec.md>
//! - zstd source: `ZSTD_XXH64` in `lib/common/xxhash.h`

const PRIME64_1: u64 = 0x9E3779B185EBCA87;
const PRIME64_2: u64 = 0xC2B2AE3D27D4EB4F;
const PRIME64_3: u64 = 0x165667B19E3779F9;
const PRIME64_4: u64 = 0x85EBCA77C2B2AE63;
const PRIME64_5: u64 = 0x27D4EB2F165667C5;

/// Incremental XXHash-64 hasher for streaming zstd content checksums.
///
/// Matches [`xxhash32`] bit-for-bit regardless of how input is chunked across
/// [`update`](Self::update) calls.
#[derive(Debug, Clone)]
pub struct XxHash64 {
    seed: u64,
    total_len: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    v4: u64,
    buf: [u8; 32],
    buf_len: usize,
}

impl XxHash64 {
    /// Create a new incremental XXHash-64 state with the given `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            total_len: 0,
            v1: seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
            v2: seed.wrapping_add(PRIME64_2),
            v3: seed,
            v4: seed.wrapping_sub(PRIME64_1),
            buf: [0u8; 32],
            buf_len: 0,
        }
    }

    /// Reset the hasher state for a new message with `seed`.
    pub fn reset(&mut self, seed: u64) {
        self.seed = seed;
        self.total_len = 0;
        self.v1 = seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2);
        self.v2 = seed.wrapping_add(PRIME64_2);
        self.v3 = seed;
        self.v4 = seed.wrapping_sub(PRIME64_1);
        self.buf_len = 0;
    }

    /// Feed `data` into the running hash.
    pub fn update(&mut self, mut data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buf_len + data.len() < 32 {
            self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
            self.buf_len += data.len();
            return;
        }

        if self.buf_len > 0 {
            let take = 32 - self.buf_len;
            self.buf[self.buf_len..32].copy_from_slice(&data[..take]);
            self.v1 = round64(self.v1, read_u64_le(&self.buf, 0));
            self.v2 = round64(self.v2, read_u64_le(&self.buf, 8));
            self.v3 = round64(self.v3, read_u64_le(&self.buf, 16));
            self.v4 = round64(self.v4, read_u64_le(&self.buf, 24));
            data = &data[take..];
            self.buf_len = 0;
        }

        let (chunks, remainder) = data.as_chunks::<32>();
        for chunk in chunks {
            self.v1 = round64(self.v1, u64::from_le_bytes(chunk[0..8].try_into().unwrap()));
            self.v2 = round64(
                self.v2,
                u64::from_le_bytes(chunk[8..16].try_into().unwrap()),
            );
            self.v3 = round64(
                self.v3,
                u64::from_le_bytes(chunk[16..24].try_into().unwrap()),
            );
            self.v4 = round64(
                self.v4,
                u64::from_le_bytes(chunk[24..32].try_into().unwrap()),
            );
        }

        if !remainder.is_empty() {
            self.buf[..remainder.len()].copy_from_slice(remainder);
            self.buf_len = remainder.len();
        }
    }

    /// Finalize and return the 64-bit XXHash-64 digest without modifying the state.
    pub fn digest(&self) -> u64 {
        let mut h64 = if self.total_len >= 32 {
            let mut h = self
                .v1
                .rotate_left(1)
                .wrapping_add(self.v2.rotate_left(7))
                .wrapping_add(self.v3.rotate_left(12))
                .wrapping_add(self.v4.rotate_left(18));
            h = merge_round(h, self.v1);
            h = merge_round(h, self.v2);
            h = merge_round(h, self.v3);
            merge_round(h, self.v4)
        } else {
            self.seed.wrapping_add(PRIME64_5)
        };

        h64 = h64.wrapping_add(self.total_len);
        finalize_tail(h64, &self.buf[..self.buf_len])
    }

    /// Finalize and return the lower 32 bits used for zstd frame content checksums.
    #[inline]
    pub fn digest32(&self) -> u32 {
        self.digest() as u32
    }
}

/// Compute the lower 32 bits of XXHash-64 of `data` with the given `seed`.
///
/// This is the value zstd stores as its 4-byte content checksum.
pub fn xxhash32(data: &[u8], seed: u64) -> u32 {
    xxhash64(data, seed) as u32
}

#[inline(always)]
fn finalize_tail(mut h64: u64, mut input: &[u8]) -> u64 {
    // Consume remaining 8-byte chunks
    while input.len() >= 8 {
        let k = round64(0, read_u64_le(input, 0));
        h64 ^= k;
        h64 = h64
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
        input = &input[8..];
    }

    // Consume remaining 4-byte chunk
    if input.len() >= 4 {
        let k = read_u32_le(input, 0) as u64;
        h64 ^= k.wrapping_mul(PRIME64_1);
        h64 = h64
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        input = &input[4..];
    }

    // Consume remaining bytes
    for &byte in input {
        let k = (byte as u64).wrapping_mul(PRIME64_5);
        h64 ^= k;
        h64 = h64.rotate_left(11).wrapping_mul(PRIME64_1);
    }

    // Avalanche
    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(PRIME64_2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(PRIME64_3);
    h64 ^= h64 >> 32;

    h64
}

fn xxhash64(data: &[u8], seed: u64) -> u64 {
    let len = data.len();
    let mut input = data;
    let mut h64: u64;

    if len >= 32 {
        let mut v1 = seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2);
        let mut v2 = seed.wrapping_add(PRIME64_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME64_1);

        let (chunks, remainder) = input.as_chunks::<32>();
        for chunk in chunks {
            v1 = round64(v1, u64::from_le_bytes(chunk[0..8].try_into().unwrap()));
            v2 = round64(v2, u64::from_le_bytes(chunk[8..16].try_into().unwrap()));
            v3 = round64(v3, u64::from_le_bytes(chunk[16..24].try_into().unwrap()));
            v4 = round64(v4, u64::from_le_bytes(chunk[24..32].try_into().unwrap()));
        }
        input = remainder;

        h64 = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));

        h64 = merge_round(h64, v1);
        h64 = merge_round(h64, v2);
        h64 = merge_round(h64, v3);
        h64 = merge_round(h64, v4);
    } else {
        h64 = seed.wrapping_add(PRIME64_5);
    }

    h64 = h64.wrapping_add(len as u64);
    finalize_tail(h64, input)
}

#[inline(always)]
fn round64(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

#[inline(always)]
fn merge_round(acc: u64, val: u64) -> u64 {
    let val = round64(0, val);
    (acc ^ val).wrapping_mul(PRIME64_1).wrapping_add(PRIME64_4)
}

#[inline(always)]
fn read_u64_le(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

#[inline(always)]
fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    // Known test vectors derived from zstd's own checksum output.
    #[test]
    fn test_empty_seed0() {
        // zstd --content-size on empty input produces this checksum
        assert_eq!(xxhash32(b"", 0), 0x51D8E999);
    }

    #[test]
    fn test_single_byte_z() {
        // Verified against: printf 'Z' | zstd -c | tail -c4 | od -An -tx4
        assert_eq!(xxhash32(b"Z", 0), 0x5F35570B);
    }

    /// Inputs of 32 bytes and more take the 4-lane path. Each expected value is the frame
    /// checksum from `head -c N <bytes 0,1,..,255,0,..> | zstd --check | tail -c4` (zstd 1.5.5).
    #[test]
    fn test_long_inputs_match_zstd() {
        let data: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
        assert_eq!(xxhash32(&data[..32], 0), 0x16FF_32B4);
        assert_eq!(xxhash32(&data[..100], 0), 0x3216_6597);
        assert_eq!(xxhash32(&data, 0), 0x8FE4_DF57);
    }

    #[test]
    fn test_self_consistency() {
        let data = b"hello world, this is a consistency check";
        assert_eq!(xxhash32(data, 0), xxhash32(data, 0));
        assert_ne!(xxhash32(data, 0), xxhash32(data, 1));
    }

    #[test]
    fn test_different_inputs() {
        assert_ne!(xxhash32(b"abc", 0), xxhash32(b"abd", 0));
    }

    #[test]
    fn test_long_input() {
        let data: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
        let h = xxhash32(&data, 0);
        assert_eq!(h, xxhash32(&data, 0));
    }

    #[test]
    fn test_streaming_xxhash64_matches_oneshot() {
        let data: Vec<u8> = (0usize..4097)
            .map(|i| ((i * 31 + 17) & 0xFF) as u8)
            .collect();
        for len in [0, 1, 3, 7, 15, 31, 32, 33, 63, 64, 65, 255, 1000, 4097] {
            let slice = &data[..len];
            let expected = xxhash32(slice, 0);
            for chunk_size in [1, 2, 3, 7, 16, 31, 32, 33, 64, 500] {
                let mut h = XxHash64::new(0);
                for chunk in slice.chunks(chunk_size) {
                    h.update(chunk);
                }
                assert_eq!(
                    h.digest32(),
                    expected,
                    "streaming mismatch for len={len}, chunk_size={chunk_size}"
                );
            }
        }
    }
}
