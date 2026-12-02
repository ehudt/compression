//! # zstd_rs — A Zstandard Compression Library
//!
//! This crate provides a pure-Rust implementation of the
//! [Zstandard](https://facebook.github.io/zstd/) compression algorithm,
//! written from scratch without any C dependencies.
//!
//! ## Quick Start
//!
//! ```rust
//! use zstd_rs::{compress, decompress};
//!
//! let original = b"Hello, world! This is some data to compress.";
//! let compressed = compress(original, 3).unwrap();
//! let decompressed = decompress(&compressed).unwrap();
//! assert_eq!(decompressed, original);
//! ```
//!
//! ## Compression Levels
//!
//! Levels 1–22 are supported (matching zstd conventions):
//! - **1–3**: Fast, lower compression ratio.
//! - **4–9**: Balanced speed and ratio.
//! - **10–19**: High compression ratio.
//! - **20–22**: Ultra compression (slow).
//!
//! ## Architecture
//!
//! | Module | Purpose |
//! |--------|---------|
//! | [`frame`] | Frame header encoding/decoding |
//! | [`stream`] | Streaming codecs (`StreamEncoder`/`StreamDecoder`), options, and `std::io` adapters (`Encoder`/`Decoder`) |
//! | [`encoder`] | Block encoder (LZ77 + literals/sequences packing) |
//! | [`decoder`] | Block decoder (literals + sequence execution) |
//! | [`fse`] | Finite State Entropy coding |
//! | [`huffman`] | Huffman coding for literals |
//! | [`xxhash`] | XXHash-64/32 content checksum |
//! | [`error`] | Error types |

pub mod decoder;
pub mod dict;
pub mod encoder;
pub mod error;
pub mod frame;
pub mod fse;
pub mod huffman;
pub mod profiling;
pub mod stream;
pub mod tables;
pub mod xxhash;

pub use crate::dict::{DICT_MAGIC, Dictionary};
use crate::error::Result;
pub use crate::frame::{
    Compressor, DEFAULT_MAX_WINDOW_LOG, Decompressor, MAX_WINDOW_LOG, SKIPPABLE_MAGIC_END,
    SKIPPABLE_MAGIC_START, write_skippable_frame,
};
pub use crate::stream::{
    AutoFinishEncoder, CompressOptions, Decoder, DecompressOptions, Encoder, StreamDecoder,
    StreamEncoder, StreamProgress,
};

/// Compress `data` at the given level (1–22).
///
/// Returns a complete zstd frame, compatible with the reference `zstd` tool.
///
/// # Errors
///
/// Returns [`error::ZstdError::InvalidLevel`] if `level` is outside 1–22.
///
/// # Example
///
/// ```rust
/// let compressed = zstd_rs::compress(b"hello world", 3).unwrap();
/// assert!(compressed.len() > 0);
/// ```
pub fn compress(data: &[u8], level: i32) -> Result<Vec<u8>> {
    frame::compress(data, level)
}

/// Decompress a zstd-compressed frame.
///
/// # Errors
///
/// - [`error::ZstdError::InvalidMagic`] — not a zstd frame.
/// - [`error::ZstdError::ChecksumMismatch`] — content checksum failed.
/// - [`error::ZstdError::CorruptData`] — malformed bitstream.
///
/// # Example
///
/// ```rust
/// let compressed = zstd_rs::compress(b"hello world", 3).unwrap();
/// let decompressed = zstd_rs::decompress(&compressed).unwrap();
/// assert_eq!(decompressed, b"hello world");
/// ```
pub fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    frame::decompress(data)
}

/// Decompress a zstd-compressed frame with an explicit maximum decompressed output size.
///
/// Rejects frames whose declared `Frame_Content_Size` or actual decompressed output
/// exceeds `max_output_size` with [`error::ZstdError::SizeLimit`].
pub fn decompress_with_limit(data: &[u8], max_output_size: usize) -> Result<Vec<u8>> {
    frame::decompress_with_limit(data, max_output_size)
}

/// Compress `data` at the given level (1–22) using a pre-parsed [`Dictionary`].
///
/// Supports both raw content dictionaries and RFC 8878 §5 formatted dictionaries.
pub fn compress_with_dict(data: &[u8], level: i32, dict: &Dictionary) -> Result<Vec<u8>> {
    frame::compress_with_dict(data, level, dict)
}

/// Decompress a zstd stream (single or concatenated frames, with optional skippable frames)
/// using a pre-parsed [`Dictionary`].
pub fn decompress_with_dict(data: &[u8], dict: &Dictionary) -> Result<Vec<u8>> {
    frame::decompress_with_dict(data, dict)
}

/// Decompress a zstd stream using a pre-parsed [`Dictionary`] and an explicit maximum
/// cumulative decompressed output size.
pub fn decompress_with_dict_and_limit(
    data: &[u8],
    dict: &Dictionary,
    max_output_size: usize,
) -> Result<Vec<u8>> {
    frame::decompress_with_dict_and_limit(data, dict, max_output_size)
}

/// Estimate the compressed size of `data` at the given level without allocating the output.
///
/// Returns a conservative upper bound: `data.len() + overhead`.
pub fn compress_bound(data_len: usize) -> usize {
    // zstd worst case: input + block headers + frame header + checksum
    data_len + (data_len / 128 + 3) * 3 + 18 + 4
}
