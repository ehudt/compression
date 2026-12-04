//! Zstandard dictionaries (RFC 8878 §5).
//!
//! Supports both **raw content dictionaries** (arbitrary prefix history bytes with
//! `dict_id == 0`, default repeat offsets `[1, 4, 8]`, and no pre-populated entropy tables)
//! and **formatted zstd dictionaries** starting with magic `0xEC30A437`:
//!
//! ```text
//! Magic (4B) | Dictionary_ID (4B) | Huffman_Table | OF_FSE | ML_FSE | LL_FSE | Repeat_Offsets (12B) | Content
//! ```
//!
//! Parsing a [`Dictionary`] once pre-builds both encoder and decoder entropy tables so
//! the dictionary can be reused across many [`crate::Compressor`] and [`crate::Decompressor`] calls.

use crate::decoder::sequences::{DecoderFseTables, SavedFseTable};
use crate::encoder::block::{EncoderFseTables, SavedEncoderFseTable};
use crate::error::{Result, ZstdError};
use crate::fse::{FseCTable, read_distribution_table_into};
use crate::huffman::{HuffmanDecodeTable, HuffmanTable, read_huffman_header};
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Magic number identifying an RFC 8878 §5 formatted dictionary (`0xEC30A437`).
pub const DICT_MAGIC: u32 = 0xEC30_A437;

/// Pre-built entropy tables and initial repeat offsets extracted from a formatted dictionary.
#[derive(Debug, Clone)]
pub(crate) struct DictEntropy {
    pub(crate) huff_encode: HuffmanTable,
    pub(crate) huff_decode: HuffmanDecodeTable,
    pub(crate) fse_decode: DecoderFseTables,
    pub(crate) fse_encode: EncoderFseTables,
    pub(crate) repeat_offsets: [usize; 3],
}

/// A parsed Zstandard dictionary (raw content or RFC 8878 §5 formatted) ready for reuse
/// in both compression and decompression.
#[derive(Debug, Clone)]
pub struct Dictionary {
    id: u32,
    content: Vec<u8>,
    entropy: Option<DictEntropy>,
}

impl Dictionary {
    /// Parse a dictionary from raw bytes, automatically detecting whether it is an
    /// RFC 8878 §5 formatted dictionary (starting with magic `0xEC30A437`) or a raw
    /// content dictionary.
    ///
    /// If the input starts with [`DICT_MAGIC`] (`0xEC30A437`), it is strictly validated as
    /// a formatted dictionary and returns [`ZstdError::InvalidDictionary`] if malformed.
    /// Otherwise, it is treated as a raw content dictionary with `id() == 0`.
    ///
    /// Like C `libzstd`, this accepts two things RFC 8878 does not: raw dictionaries shorter than
    /// 8 bytes, and formatted dictionaries with ID 0.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() >= 4 && u32::from_le_bytes(bytes[0..4].try_into().unwrap()) == DICT_MAGIC {
            Self::from_formatted(bytes)
        } else {
            Ok(Self::from_raw(bytes))
        }
    }

    /// Construct a raw content dictionary from arbitrary prefix history bytes.
    ///
    /// Raw content dictionaries have `id() == 0`, no pre-populated entropy tables,
    /// and standard initial repeat offsets `[1, 4, 8]`. This treats `content` strictly
    /// as raw bytes even if it happens to begin with [`DICT_MAGIC`].
    pub fn from_raw(content: &[u8]) -> Self {
        Self {
            id: 0,
            content: content.to_vec(),
            entropy: None,
        }
    }

    /// Strictly parse an RFC 8878 §5 formatted dictionary.
    ///
    /// # Errors
    /// Returns [`ZstdError::InvalidDictionary`] if the magic does not match [`DICT_MAGIC`],
    /// any entropy table is invalid or out of spec bounds, the header is truncated, or any
    /// repeat offset is zero or exceeds the dictionary content length.
    pub fn from_formatted(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 {
            return Err(ZstdError::InvalidDictionary(
                "formatted dictionary shorter than 8-byte header",
            ));
        }

        let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        if magic != DICT_MAGIC {
            return Err(ZstdError::InvalidDictionary(
                "invalid formatted dictionary magic number",
            ));
        }

        let dict_id = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let mut pos = 8usize;

        // 1. Huffman table description
        let (huff_encode, huff_consumed) = read_huffman_header(&bytes[pos..])
            .map_err(|_| ZstdError::InvalidDictionary("invalid dictionary Huffman table"))?;
        pos += huff_consumed;
        let huff_decode = HuffmanDecodeTable::from_huffman_table(&huff_encode);

        // 2. Offset FSE table (RFC 8878 §5 order: OF -> ML -> LL; max accuracy_log = 8)
        let mut norm_buf = [0i16; 256];
        let (of_len, of_acc, of_consumed) =
            read_distribution_table_into(&bytes[pos..], &mut norm_buf)
                .map_err(|_| ZstdError::InvalidDictionary("invalid dictionary offset FSE table"))?;
        if of_acc > 8 {
            return Err(ZstdError::InvalidDictionary(
                "dictionary offset FSE accuracy_log exceeds 8",
            ));
        }
        let of_norm = &norm_buf[..of_len];
        let of_decode = SavedFseTable::from_of_norm_shared(of_norm, of_acc)
            .map_err(|_| ZstdError::InvalidDictionary("invalid dictionary offset FSE symbols"))?;
        let of_ctable = FseCTable::from_norm(of_norm, of_acc).map_err(|_| {
            ZstdError::InvalidDictionary("failed to build dictionary offset encode table")
        })?;
        pos += of_consumed;

        // 3. Match-length FSE table (max accuracy_log = 9)
        let (ml_len, ml_acc, ml_consumed) =
            read_distribution_table_into(&bytes[pos..], &mut norm_buf).map_err(|_| {
                ZstdError::InvalidDictionary("invalid dictionary match-length FSE table")
            })?;
        if ml_acc > 9 {
            return Err(ZstdError::InvalidDictionary(
                "dictionary match-length FSE accuracy_log exceeds 9",
            ));
        }
        let ml_norm = &norm_buf[..ml_len];
        let ml_decode = SavedFseTable::from_ml_norm_shared(ml_norm, ml_acc).map_err(|_| {
            ZstdError::InvalidDictionary("invalid dictionary match-length FSE symbols")
        })?;
        let ml_ctable = FseCTable::from_norm(ml_norm, ml_acc).map_err(|_| {
            ZstdError::InvalidDictionary("failed to build dictionary match-length encode table")
        })?;
        pos += ml_consumed;

        // 4. Literal-length FSE table (max accuracy_log = 9)
        let (ll_len, ll_acc, ll_consumed) =
            read_distribution_table_into(&bytes[pos..], &mut norm_buf).map_err(|_| {
                ZstdError::InvalidDictionary("invalid dictionary literal-length FSE table")
            })?;
        if ll_acc > 9 {
            return Err(ZstdError::InvalidDictionary(
                "dictionary literal-length FSE accuracy_log exceeds 9",
            ));
        }
        let ll_norm = &norm_buf[..ll_len];
        let ll_decode = SavedFseTable::from_ll_norm_shared(ll_norm, ll_acc).map_err(|_| {
            ZstdError::InvalidDictionary("invalid dictionary literal-length FSE symbols")
        })?;
        let ll_ctable = FseCTable::from_norm(ll_norm, ll_acc).map_err(|_| {
            ZstdError::InvalidDictionary("failed to build dictionary literal-length encode table")
        })?;
        pos += ll_consumed;

        // 5. Repeat offsets (3 x 4-byte little-endian unsigned integers)
        if pos + 12 > bytes.len() {
            return Err(ZstdError::InvalidDictionary(
                "truncated dictionary repeat offsets",
            ));
        }
        let rep0 = usize::try_from(u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()))
            .map_err(|_| ZstdError::InvalidDictionary("dictionary repeat offset overflow"))?;
        let rep1 = usize::try_from(u32::from_le_bytes(
            bytes[pos + 4..pos + 8].try_into().unwrap(),
        ))
        .map_err(|_| ZstdError::InvalidDictionary("dictionary repeat offset overflow"))?;
        let rep2 = usize::try_from(u32::from_le_bytes(
            bytes[pos + 8..pos + 12].try_into().unwrap(),
        ))
        .map_err(|_| ZstdError::InvalidDictionary("dictionary repeat offset overflow"))?;
        pos += 12;

        // 6. Content (remaining bytes)
        let content = &bytes[pos..];

        // RFC 8878 §5: each repeat offset must be > 0 and <= content.len()
        for rep in [rep0, rep1, rep2] {
            if rep == 0 || rep > content.len() {
                return Err(ZstdError::InvalidDictionary(
                    "dictionary repeat offset out of content bounds",
                ));
            }
        }

        let fse_decode = DecoderFseTables {
            ll: Some(ll_decode),
            of: Some(of_decode),
            ml: Some(ml_decode),
        };
        let fse_encode = EncoderFseTables {
            ll: Some(SavedEncoderFseTable::Shared(Arc::new(ll_ctable))),
            of: Some(SavedEncoderFseTable::Shared(Arc::new(of_ctable))),
            ml: Some(SavedEncoderFseTable::Shared(Arc::new(ml_ctable))),
        };

        Ok(Self {
            id: dict_id,
            content: content.to_vec(),
            entropy: Some(DictEntropy {
                huff_encode,
                huff_decode,
                fse_decode,
                fse_encode,
                repeat_offsets: [rep0, rep1, rep2],
            }),
        })
    }

    /// Return the dictionary ID (`0` for raw content dictionaries or formatted dictionaries with ID 0).
    #[inline]
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Return the dictionary's prefix history content bytes.
    #[inline]
    pub fn content(&self) -> &[u8] {
        &self.content
    }

    /// Return `true` if this is a formatted RFC 8878 §5 dictionary with pre-populated entropy tables.
    #[inline]
    pub fn is_formatted(&self) -> bool {
        self.entropy.is_some()
    }

    /// Return the initial repeat offsets (`[1, 4, 8]` for raw content dictionaries).
    #[inline]
    pub fn repeat_offsets(&self) -> [usize; 3] {
        self.entropy
            .as_ref()
            .map_or([1, 4, 8], |e| e.repeat_offsets)
    }

    #[inline]
    pub(crate) fn entropy(&self) -> Option<&DictEntropy> {
        self.entropy.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fse::write_distribution_table;
    use crate::huffman::write_huffman_header;
    use crate::tables::sequences::{
        LITERALS_LENGTH_DEFAULT_ACCURACY, LITERALS_LENGTH_DEFAULT_NORM,
        MATCH_LENGTH_DEFAULT_ACCURACY, MATCH_LENGTH_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY,
        OFFSET_DEFAULT_NORM,
    };
    use alloc::vec;

    fn make_valid_formatted_dict(dict_id: u32, rep: [u32; 3], content: &[u8]) -> Vec<u8> {
        let mut freqs = [0u32; 256];
        for &b in b"hello world dictionary entropy sample 1234567890" {
            freqs[b as usize] += 1;
        }
        let huff = HuffmanTable::from_frequencies(&freqs).unwrap();
        let huff_hdr = write_huffman_header(&huff).unwrap();
        let of_hdr =
            write_distribution_table(&OFFSET_DEFAULT_NORM, OFFSET_DEFAULT_ACCURACY).unwrap();
        let ml_hdr =
            write_distribution_table(&MATCH_LENGTH_DEFAULT_NORM, MATCH_LENGTH_DEFAULT_ACCURACY)
                .unwrap();
        let ll_hdr = write_distribution_table(
            &LITERALS_LENGTH_DEFAULT_NORM,
            LITERALS_LENGTH_DEFAULT_ACCURACY,
        )
        .unwrap();

        let mut out = Vec::new();
        out.extend_from_slice(&DICT_MAGIC.to_le_bytes());
        out.extend_from_slice(&dict_id.to_le_bytes());
        out.extend_from_slice(&huff_hdr);
        out.extend_from_slice(&of_hdr);
        out.extend_from_slice(&ml_hdr);
        out.extend_from_slice(&ll_hdr);
        for r in rep {
            out.extend_from_slice(&r.to_le_bytes());
        }
        out.extend_from_slice(content);
        out
    }

    #[test]
    fn test_raw_dictionary() {
        let raw = b"common prefix history bytes";
        let dict = Dictionary::parse(raw).unwrap();
        assert_eq!(dict.id(), 0);
        assert_eq!(dict.content(), raw);
        assert!(!dict.is_formatted());
        assert_eq!(dict.repeat_offsets(), [1, 4, 8]);

        // Empty raw dictionary is valid.
        let empty = Dictionary::parse(b"").unwrap();
        assert_eq!(empty.id(), 0);
        assert!(empty.content().is_empty());
        assert!(!empty.is_formatted());

        // `from_raw` treats magic-prefixed bytes strictly as raw content.
        let magic_bytes = DICT_MAGIC.to_le_bytes();
        let forced_raw = Dictionary::from_raw(&magic_bytes);
        assert_eq!(forced_raw.id(), 0);
        assert_eq!(forced_raw.content(), &magic_bytes);
        assert!(!forced_raw.is_formatted());
    }

    #[test]
    fn test_formatted_dictionary_valid() {
        let content = b"the quick brown fox jumps over the lazy dog";
        let bytes = make_valid_formatted_dict(0x1234_5678, [1, 4, 8], content);
        let dict = Dictionary::parse(&bytes).unwrap();
        assert!(dict.is_formatted());
        assert_eq!(dict.id(), 0x1234_5678);
        assert_eq!(dict.content(), content);
        assert_eq!(dict.repeat_offsets(), [1, 4, 8]);
    }

    #[test]
    fn test_formatted_dictionary_malformed_cases() {
        // Too short with formatted magic
        assert!(matches!(
            Dictionary::parse(&DICT_MAGIC.to_le_bytes()),
            Err(ZstdError::InvalidDictionary(_))
        ));
        assert!(matches!(
            Dictionary::from_formatted(b"not a dict"),
            Err(ZstdError::InvalidDictionary(_))
        ));

        // Zero repeat offset
        let bad_rep0 = make_valid_formatted_dict(42, [0, 4, 8], b"1234567890");
        assert!(matches!(
            Dictionary::parse(&bad_rep0),
            Err(ZstdError::InvalidDictionary(_))
        ));

        // Repeat offset exceeding content length
        let bad_rep_oob = make_valid_formatted_dict(42, [1, 4, 11], b"1234567890");
        assert!(matches!(
            Dictionary::parse(&bad_rep_oob),
            Err(ZstdError::InvalidDictionary(_))
        ));

        // Empty content (no repeat offset can be in 1..=0)
        let empty_content = make_valid_formatted_dict(42, [1, 1, 1], b"");
        assert!(matches!(
            Dictionary::parse(&empty_content),
            Err(ZstdError::InvalidDictionary(_))
        ));

        // Truncated at every prefix of a valid formatted dictionary (before content)
        let valid = make_valid_formatted_dict(99, [1, 4, 8], b"abcdefgh");
        let content_start = valid.len() - 8;
        for cut in 4..content_start {
            assert!(
                matches!(
                    Dictionary::parse(&valid[..cut]),
                    Err(ZstdError::InvalidDictionary(_))
                ),
                "expected InvalidDictionary at truncation {cut}"
            );
        }

        // Single-symbol FSE table (norm[0] == 1 << accuracy_log) must parse and build cleanly
        // without integer underflow in FseCTable::from_norm.
        let mut freqs = [0u32; 256];
        for &b in b"single symbol fse test dictionary content" {
            freqs[b as usize] += 1;
        }
        let huff = HuffmanTable::from_frequencies(&freqs).unwrap();
        let huff_hdr = write_huffman_header(&huff).unwrap();
        let single_norm = [32i16]; // 1 << 5 = 32 on symbol 0
        let single_fse = write_distribution_table(&single_norm, 5).unwrap();
        let mut single_dict = Vec::new();
        single_dict.extend_from_slice(&DICT_MAGIC.to_le_bytes());
        single_dict.extend_from_slice(&7u32.to_le_bytes());
        single_dict.extend_from_slice(&huff_hdr);
        single_dict.extend_from_slice(&single_fse); // OF
        single_dict.extend_from_slice(&single_fse); // ML
        single_dict.extend_from_slice(&single_fse); // LL
        for r in [1u32, 2, 3] {
            single_dict.extend_from_slice(&r.to_le_bytes());
        }
        single_dict.extend_from_slice(b"abcdef");
        let parsed = Dictionary::from_formatted(&single_dict).unwrap();
        assert_eq!(parsed.id(), 7);
        assert_eq!(parsed.repeat_offsets(), [1, 2, 3]);

        // OF accuracy_log = 9 (> max 8) must be rejected.
        let mut bad_of_norm = vec![0i16; 32];
        bad_of_norm[0] = 256;
        bad_of_norm[1] = 256;
        let bad_of_fse = write_distribution_table(&bad_of_norm, 9).unwrap();
        let mut bad_of_dict = Vec::new();
        bad_of_dict.extend_from_slice(&DICT_MAGIC.to_le_bytes());
        bad_of_dict.extend_from_slice(&8u32.to_le_bytes());
        bad_of_dict.extend_from_slice(&huff_hdr);
        bad_of_dict.extend_from_slice(&bad_of_fse);
        bad_of_dict.extend_from_slice(&single_fse);
        bad_of_dict.extend_from_slice(&single_fse);
        for r in [1u32, 2, 3] {
            bad_of_dict.extend_from_slice(&r.to_le_bytes());
        }
        bad_of_dict.extend_from_slice(b"abcdef");
        assert!(matches!(
            Dictionary::from_formatted(&bad_of_dict),
            Err(ZstdError::InvalidDictionary(_))
        ));

        // OF symbol 32 (out of 0..=31 range) must be rejected.
        let mut oob_of_norm = vec![0i16; 33];
        oob_of_norm[0] = 31;
        oob_of_norm[32] = 1;
        let oob_of_fse = write_distribution_table(&oob_of_norm, 5).unwrap();
        let mut oob_dict = Vec::new();
        oob_dict.extend_from_slice(&DICT_MAGIC.to_le_bytes());
        oob_dict.extend_from_slice(&9u32.to_le_bytes());
        oob_dict.extend_from_slice(&huff_hdr);
        oob_dict.extend_from_slice(&oob_of_fse);
        oob_dict.extend_from_slice(&single_fse);
        oob_dict.extend_from_slice(&single_fse);
        for r in [1u32, 2, 3] {
            oob_dict.extend_from_slice(&r.to_le_bytes());
        }
        oob_dict.extend_from_slice(b"abcdef");
        assert!(matches!(
            Dictionary::from_formatted(&oob_dict),
            Err(ZstdError::InvalidDictionary(_))
        ));
    }
}
