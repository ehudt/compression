//! Error types for the zstd_rs library.

use thiserror::Error;

/// Errors that can occur during compression or decompression.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ZstdError {
    #[error("Invalid magic number: expected 0xFD2FB528, got {0:#010x}")]
    InvalidMagic(u32),

    #[error("Unsupported frame type")]
    UnsupportedFrameType,

    #[error("Corrupt data: {0}")]
    CorruptData(&'static str),

    #[error("Checksum mismatch: expected {expected:#010x}, got {actual:#010x}")]
    ChecksumMismatch { expected: u32, actual: u32 },

    #[error("Invalid block type {0}")]
    InvalidBlockType(u8),

    #[error("Decompressed size exceeds limit: {0}")]
    SizeLimit(u64),

    #[error("Unexpected end of input")]
    UnexpectedEof,

    #[error("Huffman table error: {0}")]
    HuffmanError(&'static str),

    #[error("FSE table error: {0}")]
    FseError(&'static str),

    #[error("Sequence decode error: {0}")]
    SequenceError(&'static str),

    #[error("Window too large: {0} bytes")]
    WindowTooLarge(u64),

    #[error("Invalid level {0}: must be -5..=-1 or 1..=22")]
    InvalidLevel(i32),

    #[error("Dictionary ID mismatch: expected {expected:#010x}, got {actual:#010x}")]
    DictionaryMismatch { expected: u32, actual: u32 },

    #[error("Invalid dictionary: {0}")]
    InvalidDictionary(&'static str),
}

pub type Result<T> = core::result::Result<T, ZstdError>;

#[cfg(feature = "std")]
impl From<ZstdError> for std::io::Error {
    fn from(err: ZstdError) -> Self {
        let kind = match err {
            ZstdError::UnexpectedEof => std::io::ErrorKind::UnexpectedEof,
            ZstdError::InvalidLevel(_) => std::io::ErrorKind::InvalidInput,
            _ => std::io::ErrorKind::InvalidData,
        };
        std::io::Error::new(kind, err)
    }
}
