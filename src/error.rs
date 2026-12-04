//! Error types for the zstd_rs library.

use thiserror::Error;

/// Errors that can occur during compression or decompression.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ZstdError {
    /// Input did not begin with a valid zstd or skippable frame magic number.
    #[error("Invalid magic number: expected 0xFD2FB528, got {0:#010x}")]
    InvalidMagic(u32),

    /// Input bitstream violated RFC 8878 constraints, or a stream codec was used after failing.
    #[error("Corrupt data: {0}")]
    CorruptData(&'static str),

    /// Frame content checksum did not match the decoded payload.
    #[error("Checksum mismatch: expected {expected:#010x}, got {actual:#010x}")]
    ChecksumMismatch {
        /// Checksum stored at the end of the zstd frame.
        expected: u32,
        /// Checksum computed over the decoded payload.
        actual: u32,
    },

    /// Encountered the reserved RFC 8878 block type (`3`).
    #[error("Invalid block type {0}")]
    InvalidBlockType(u8),

    /// Declared or decoded output size exceeded the configured limit.
    #[error("Decompressed size exceeds limit: {0}")]
    SizeLimit(u64),

    /// Input ended before a frame, block, or header could be completed.
    #[error("Unexpected end of input")]
    UnexpectedEof,

    /// Malformed or incomplete Huffman table or literal bitstream.
    #[error("Huffman table error: {0}")]
    HuffmanError(&'static str),

    /// Malformed FSE distribution table or invalid table accuracy log.
    #[error("FSE table error: {0}")]
    FseError(&'static str),

    /// Malformed sequence header, table mode, or sequence execution error.
    #[error("Sequence decode error: {0}")]
    SequenceError(&'static str),

    /// Frame window size exceeded the configured `max_window_log` limit.
    #[error("Window too large: {0} bytes")]
    WindowTooLarge(u64),

    /// Requested compression level was outside `-5..=-1` and `1..=22`.
    #[error("Invalid level {0}: must be -5..=-1 or 1..=22")]
    InvalidLevel(i32),

    /// Frame's `Dictionary_ID` did not match the supplied [`crate::Dictionary`].
    #[error("Dictionary ID mismatch: expected {expected:#010x}, got {actual:#010x}")]
    DictionaryMismatch {
        /// Dictionary ID recorded in the frame header.
        expected: u32,
        /// Dictionary ID of the supplied dictionary (`0` if none or raw).
        actual: u32,
    },

    /// Formatted RFC 8878 §5 dictionary failed parsing or validation.
    #[error("Invalid dictionary: {0}")]
    InvalidDictionary(&'static str),

    /// A caller-supplied argument or call sequence was invalid (for example an out-of-range
    /// option, or input that did not match a pledged size). Nothing about the data is implied.
    #[error("Invalid parameter: {0}")]
    InvalidParameter(&'static str),
}

/// Convenience `Result` alias using [`ZstdError`].
pub type Result<T> = core::result::Result<T, ZstdError>;

#[cfg(feature = "std")]
impl From<ZstdError> for std::io::Error {
    fn from(err: ZstdError) -> Self {
        let kind = match err {
            ZstdError::UnexpectedEof => std::io::ErrorKind::UnexpectedEof,
            ZstdError::InvalidLevel(_) | ZstdError::InvalidParameter(_) => {
                std::io::ErrorKind::InvalidInput
            }
            _ => std::io::ErrorKind::InvalidData,
        };
        std::io::Error::new(kind, err)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::ZstdError;
    use std::io::ErrorKind;

    #[test]
    fn io_error_kinds_separate_caller_mistakes_from_bad_data() {
        let kind = |e: ZstdError| std::io::Error::from(e).kind();
        assert_eq!(kind(ZstdError::UnexpectedEof), ErrorKind::UnexpectedEof);
        assert_eq!(kind(ZstdError::InvalidLevel(0)), ErrorKind::InvalidInput);
        assert_eq!(
            kind(ZstdError::InvalidParameter("x")),
            ErrorKind::InvalidInput
        );
        assert_eq!(kind(ZstdError::CorruptData("x")), ErrorKind::InvalidData);
        assert_eq!(kind(ZstdError::InvalidMagic(0)), ErrorKind::InvalidData);
        assert_eq!(kind(ZstdError::SizeLimit(1)), ErrorKind::InvalidData);
    }

    #[test]
    fn io_errors_keep_the_original_error() {
        let io = std::io::Error::from(ZstdError::InvalidParameter(
            "window_log must be at least 10",
        ));
        let inner = io.get_ref().unwrap().downcast_ref::<ZstdError>().unwrap();
        assert_eq!(
            inner,
            &ZstdError::InvalidParameter("window_log must be at least 10")
        );
        assert_eq!(
            io.to_string(),
            "Invalid parameter: window_log must be at least 10"
        );
    }
}
