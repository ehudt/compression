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
//! Levels `-5..=-1` and `1..=22` are supported (matching zstd conventions):
//! - **-5 to -1**: Ultra-fast accelerated compression (mirrors `zstd --fast=1..5`).
//! - **1–3**: Fast, balanced speed and compression ratio.
//! - **4–9**: Medium-high compression ratio.
//! - **10–19**: High compression ratio (Lazy2 / BT / Optimal DP).
//! - **20–22**: Ultra compression (slow).
//!
//! ## Public Modules
//!
//! | Module | Purpose |
//! |--------|---------|
//! | [`frame`] | Frame compression/decompression (`Compressor`, `Decompressor`, skippable frames) |
//! | [`stream`] | Streaming codecs (`StreamEncoder`/`StreamDecoder`), options, and `std::io` adapters (`Encoder`/`Decoder`) |
//! | [`dict`] | Raw and RFC 8878 §5 formatted dictionaries (`Dictionary`) |
//! | [`error`] | Error types (`ZstdError`, `Result`) |

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::vec::Vec;

#[doc(hidden)]
pub mod decoder;
pub mod dict;
#[doc(hidden)]
pub mod encoder;
pub mod error;
pub mod frame;
#[doc(hidden)]
pub mod fse;
#[doc(hidden)]
pub mod huffman;
#[cfg(feature = "std")]
#[doc(hidden)]
pub mod profiling;
pub mod stream;
#[doc(hidden)]
pub mod tables;
#[doc(hidden)]
pub mod xxhash;

pub(crate) mod once {
    #[cfg(feature = "std")]
    pub(crate) use std::sync::OnceLock;

    #[cfg(not(feature = "std"))]
    pub(crate) struct OnceLock<T> {
        ptr: core::sync::atomic::AtomicPtr<T>,
        _marker: core::marker::PhantomData<core::cell::UnsafeCell<T>>,
    }

    // SAFETY: Mirrors `std::sync::OnceLock` bounds; initialization is synchronized via
    // `AcqRel`/`Acquire` atomic pointer publication and the inner value is never mutated
    // after publication.
    #[cfg(not(feature = "std"))]
    unsafe impl<T: Send> Send for OnceLock<T> {}
    #[cfg(not(feature = "std"))]
    unsafe impl<T: Send + Sync> Sync for OnceLock<T> {}

    #[cfg(not(feature = "std"))]
    impl<T> OnceLock<T> {
        pub(crate) const fn new() -> Self {
            Self {
                ptr: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
                _marker: core::marker::PhantomData,
            }
        }

        pub(crate) fn get_or_init(&self, init: impl FnOnce() -> T) -> &T {
            use alloc::boxed::Box;
            use core::sync::atomic::Ordering;

            let ptr = self.ptr.load(Ordering::Acquire);
            if !ptr.is_null() {
                // SAFETY: non-null pointer was initialized via `Box::into_raw` and lives
                // for at least `&self`.
                return unsafe { &*ptr };
            }
            let boxed = Box::into_raw(Box::new(init()));
            match self.ptr.compare_exchange(
                core::ptr::null_mut(),
                boxed,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // SAFETY: `boxed` was just published and remains valid while `&self` is alive.
                    unsafe { &*boxed }
                }
                Err(existing) => {
                    // SAFETY: `boxed` was never published; `existing` is validly initialized.
                    unsafe {
                        drop(Box::from_raw(boxed));
                        &*existing
                    }
                }
            }
        }
    }

    #[cfg(not(feature = "std"))]
    impl<T> Drop for OnceLock<T> {
        fn drop(&mut self) {
            let ptr = *self.ptr.get_mut();
            if !ptr.is_null() {
                // SAFETY: `ptr` came from `Box::into_raw` and `&mut self` guarantees exclusivity.
                unsafe {
                    drop(alloc::boxed::Box::from_raw(ptr));
                }
            }
        }
    }
}

pub use crate::dict::{DICT_MAGIC, Dictionary};
pub use crate::error::{Result, ZstdError};
pub use crate::frame::{
    Compressor, DEFAULT_MAX_WINDOW_LOG, Decompressor, MAGIC, MAX_WINDOW_LOG, SKIPPABLE_MAGIC_END,
    SKIPPABLE_MAGIC_START, write_skippable_frame,
};
#[cfg(feature = "std")]
pub use crate::stream::{AutoFinishEncoder, Decoder, Encoder};
pub use crate::stream::{
    CompressOptions, DecompressOptions, StreamDecoder, StreamEncoder, StreamProgress,
};

/// Compress `data` at the given level (`-5..=-1` or `1..=22`).
///
/// Returns a complete zstd frame, compatible with the reference `zstd` tool.
///
/// # Errors
///
/// Returns [`error::ZstdError::InvalidLevel`] if `level` is `0`, `< -5`, or `> 22`.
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

/// Compress `data` at the given level (`-5..=-1` or `1..=22`) using a pre-parsed [`Dictionary`].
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

/// Estimate the maximum compressed size for an input of `data_len` bytes without allocating.
///
/// Returns a conservative upper bound (`data_len + overhead`), saturating at `usize::MAX`
/// on arithmetic overflow.
pub fn compress_bound(data_len: usize) -> usize {
    // zstd worst case: input + block headers + frame header + checksum
    data_len
        .saturating_add((data_len / 128).saturating_add(3).saturating_mul(3))
        .saturating_add(22)
}
