//! Streaming Zstandard compression and decompression APIs.
//!
//! Provides:
//! - Configuration builders: [`CompressOptions`] and [`DecompressOptions`].
//! - Low-level buffer-to-buffer streaming codecs with bounded sliding-window memory:
//!   [`StreamEncoder`] and [`StreamDecoder`].
//! - Ergonomic `std::io` adapters (when the `std` feature is enabled): `Encoder`,
//!   `AutoFinishEncoder`, and `Decoder`.

use crate::decoder::sequences::DecoderFseTables;
use crate::decoder::{DecodeLimits, decode_block_with_dict_and_limits};
use crate::dict::Dictionary;
use crate::encoder::MatchConfig;
use crate::encoder::block::{BlockScratch, EncoderFseTables, encode_block_with_scratch};
use crate::encoder::lz77::{MatchFinder, validate_level};
use crate::error::{Result, ZstdError};
use crate::frame::{
    DEFAULT_MAX_WINDOW_LOG, MAGIC, MAX_BLOCK_SIZE, MAX_WINDOW_LOG, SKIPPABLE_MAGIC_END,
    SKIPPABLE_MAGIC_START, decode_window_descriptor, repeated_byte,
};
use crate::huffman::{HuffmanDecodeTable, HuffmanTable};
use crate::xxhash::XxHash64;
use alloc::vec::Vec;
#[cfg(feature = "std")]
use std::io::{self, Read, Write};

/// Default staging buffer size for `Encoder` and `Decoder` `std::io` adapters (64 KiB).
#[cfg(feature = "std")]
const IO_BUF_SIZE: usize = 64 * 1024;

/// Hard upper bound on worker threads spawned for multi-threaded compression.
#[cfg(feature = "std")]
pub(crate) const MAX_WORKERS: usize = 64;

/// Builder configuring Zstandard compression for [`StreamEncoder`], `Encoder` (`std`),
/// and [`crate::Compressor::compress_with_options`].
///
/// # Example
///
/// ```rust
/// use zstd_rs::{CompressOptions, Compressor, decompress};
///
/// let opts = CompressOptions::new()
///     .level(5)
///     .content_checksum(true)
///     .window_log(18);
///
/// let mut comp = Compressor::new();
/// let compressed = comp.compress_with_options(b"hello streaming zstd!", &opts).unwrap();
/// assert_eq!(decompress(&compressed).unwrap(), b"hello streaming zstd!");
/// ```
#[derive(Debug, Clone)]
pub struct CompressOptions {
    level: i32,
    content_checksum: bool,
    pledged_src_size: Option<u64>,
    window_log: Option<u8>,
    dictionary: Option<Dictionary>,
    long_distance_matching: bool,
    #[cfg(feature = "std")]
    workers: usize,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl CompressOptions {
    /// Create default compression options (`level = 3`, `content_checksum = true`,
    /// no pledged source size, level-default `window_log`, no dictionary,
    /// `long_distance_matching = false`, and `workers = 1` when `std` is enabled).
    pub fn new() -> Self {
        Self {
            level: 3,
            content_checksum: true,
            pledged_src_size: None,
            window_log: None,
            dictionary: None,
            long_distance_matching: false,
            #[cfg(feature = "std")]
            workers: 1,
        }
    }

    /// Set the compression level (`-5..=-1` for ultra-fast negative levels or `1..=22`, default `3`).
    pub fn level(mut self, level: i32) -> Self {
        self.level = level;
        self
    }

    /// Enable or disable the 4-byte XXHash-64/32 frame content checksum (default `true`).
    pub fn content_checksum(mut self, enabled: bool) -> Self {
        self.content_checksum = enabled;
        self
    }

    /// Declare the exact uncompressed input size in the frame header (`Frame_Content_Size`).
    ///
    /// When set, the encoder verifies that the total compressed input equals `size` bytes.
    /// Note that when multi-threaded compression (`workers > 1`) splits input into multiple
    /// concatenated RFC 8878 frames, `pledged_src_size` validates cumulative input length
    /// across the stream while each emitted sub-frame records its own chunk size.
    pub fn pledged_src_size(mut self, size: u64) -> Self {
        self.pledged_src_size = Some(size);
        self
    }

    /// Override the history window log (`10..=31`, i.e. 1 KiB to 2 GiB).
    ///
    /// When unset, the level's default window log is used (automatically raised if needed
    /// to cover a supplied dictionary, or raised to `27` / 128 MiB when
    /// [`long_distance_matching`](Self::long_distance_matching) is enabled).
    pub fn window_log(mut self, window_log: u8) -> Self {
        self.window_log = Some(window_log);
        self
    }

    /// Attach a pre-parsed [`Dictionary`] (raw content or RFC 8878 §5 formatted).
    pub fn dictionary(mut self, dict: Dictionary) -> Self {
        self.dictionary = Some(dict);
        self
    }

    /// Enable or disable long-distance matching (`--long`, default `false`).
    ///
    /// When enabled, a sparse rolling-hash table searches for long (`>= 64`-byte) matches
    /// across a wide window (automatically raising default `window_log` to `27` / 128 MiB
    /// unless overridden via [`window_log`](Self::window_log)).
    ///
    /// This limits parallelism: see `workers`.
    pub fn long_distance_matching(mut self, enabled: bool) -> Self {
        self.long_distance_matching = enabled;
        self
    }

    /// Set the number of worker threads for multi-threaded compression (default `1`).
    ///
    /// - `1` runs single-threaded (default).
    /// - `0` auto-detects available CPU parallelism via `std::thread::available_parallelism`.
    /// - `n >= 2` uses up to `min(n, 64)` worker threads via `std::thread::scope` with bounded
    ///   memory, emitting standard RFC 8878 concatenated zstd frames.
    ///
    /// # Compatibility
    ///
    /// Output from more than one worker is usually several frames, and each frame header records
    /// only that frame's size. C code that calls `ZSTD_getFrameContentSize`, allocates that many
    /// bytes, and then calls `ZSTD_decompress` fails with "Destination buffer is too small".
    /// Such consumers need `ZSTD_findDecompressedSize` or streaming decompression instead.
    /// Use `workers(1)` when you don't control the consumer.
    ///
    /// # Long-distance matching
    ///
    /// Frames cannot refer to each other, so with
    /// [`long_distance_matching`](Self::long_distance_matching) each one-shot job covers at least
    /// a full window (128 MiB by default), and smaller inputs are compressed on one thread.
    /// Streaming encoders would have to buffer that much per worker, so they ignore `workers`
    /// when long-distance matching is enabled.
    #[cfg(feature = "std")]
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = workers;
        self
    }

    /// Return the configured compression level.
    pub fn get_level(&self) -> i32 {
        self.level
    }

    /// Return whether frame content checksums are enabled.
    pub fn has_content_checksum(&self) -> bool {
        self.content_checksum
    }

    /// Return the configured pledged uncompressed input size, if any.
    pub fn get_pledged_src_size(&self) -> Option<u64> {
        self.pledged_src_size
    }

    /// Return the explicit window log override, if any.
    pub fn get_window_log(&self) -> Option<u8> {
        self.window_log
    }

    /// Return the configured dictionary, if any.
    pub fn get_dictionary(&self) -> Option<&Dictionary> {
        self.dictionary.as_ref()
    }

    /// Return whether long-distance matching is enabled.
    pub fn has_long_distance_matching(&self) -> bool {
        self.long_distance_matching
    }

    /// Return the configured worker count (`0` means auto-detect parallelism).
    #[cfg(feature = "std")]
    pub fn get_workers(&self) -> usize {
        self.workers
    }

    /// Resolve the effective worker count (`1..=MAX_WORKERS`).
    #[cfg(feature = "std")]
    pub(crate) fn resolve_workers(&self) -> usize {
        let raw = match self.workers {
            0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
            n => n,
        };
        raw.clamp(1, MAX_WORKERS)
    }

    /// Resolve and validate `MatchConfig` for these options.
    pub(crate) fn resolve_config(&self) -> Result<MatchConfig> {
        validate_level(self.level)?;
        let mut cfg = MatchConfig::for_level(self.level);
        if let Some(wl) = self.window_log {
            if wl < 10 {
                return Err(ZstdError::InvalidParameter(
                    "window_log must be at least 10",
                ));
            }
            if wl > MAX_WINDOW_LOG {
                return Err(ZstdError::WindowTooLarge(1u64 << (wl.min(63) as u32)));
            }
            cfg.window_log = wl as usize;
        } else {
            if self.long_distance_matching {
                cfg.window_log = cfg.window_log.max(DEFAULT_MAX_WINDOW_LOG as usize);
            }
            if let Some(dict) = &self.dictionary {
                let dict_len = dict.content().len();
                if dict_len > (1usize << cfg.window_log) {
                    let needed = dict_len.saturating_sub(1).ilog2() as usize + 1;
                    cfg.window_log = needed
                        .max(cfg.window_log)
                        .min(DEFAULT_MAX_WINDOW_LOG as usize);
                }
            }
        }
        Ok(cfg)
    }
}

/// Builder configuring Zstandard decompression for [`StreamDecoder`], `Decoder` (`std`),
/// and [`crate::Decompressor::decompress_with_options`].
///
/// # Example
///
/// ```rust
/// use zstd_rs::{DecompressOptions, Decompressor, compress};
///
/// let compressed = compress(b"bounded streaming decode", 3).unwrap();
/// let opts = DecompressOptions::new()
///     .max_window_log(22)
///     .max_output_size(1024);
///
/// let mut decomp = Decompressor::new();
/// let out = decomp.decompress_with_options(&compressed, &opts).unwrap();
/// assert_eq!(out, b"bounded streaming decode");
/// ```
#[derive(Debug, Clone)]
pub struct DecompressOptions {
    max_window_log: u8,
    max_output_size: Option<usize>,
    dictionary: Option<Dictionary>,
}

impl Default for DecompressOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl DecompressOptions {
    /// Create default decompression options (`max_window_log = DEFAULT_MAX_WINDOW_LOG` = 27,
    /// no explicit total output limit, no dictionary).
    pub fn new() -> Self {
        Self {
            max_window_log: DEFAULT_MAX_WINDOW_LOG,
            max_output_size: None,
            dictionary: None,
        }
    }

    /// Set the maximum permitted frame window log (clamped to `10..=31`, default `27` / 128 MiB).
    pub fn max_window_log(mut self, max_window_log: u8) -> Self {
        self.max_window_log = max_window_log.clamp(10, MAX_WINDOW_LOG);
        self
    }

    /// Set the maximum permitted cumulative decompressed output size in bytes.
    pub fn max_output_size(mut self, max_output_size: usize) -> Self {
        self.max_output_size = Some(max_output_size);
        self
    }

    /// Attach a pre-parsed [`Dictionary`] for decoding dictionary-compressed frames.
    pub fn dictionary(mut self, dict: Dictionary) -> Self {
        self.dictionary = Some(dict);
        self
    }

    /// Return the configured maximum permitted window log.
    pub fn get_max_window_log(&self) -> u8 {
        self.max_window_log
    }

    /// Return the configured maximum permitted output size, if any.
    pub fn get_max_output_size(&self) -> Option<usize> {
        self.max_output_size
    }

    /// Return the configured dictionary, if any.
    pub fn get_dictionary(&self) -> Option<&Dictionary> {
        self.dictionary.as_ref()
    }
}

/// Progress reported by [`StreamEncoder::compress_chunk`] and [`StreamDecoder::decompress_chunk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamProgress {
    /// Number of bytes consumed from the caller's input slice.
    pub bytes_read: usize,
    /// Number of bytes written to the caller's output slice.
    pub bytes_written: usize,
}

// ── Low-level Streaming Encoder ──────────────────────────────────────────────

#[cfg(feature = "std")]
struct ParallelStreamState {
    workers: usize,
    job_size: usize,
    batch_limit: usize,
    explicit_window_log: bool,
    dict: Option<Dictionary>,
    emitted_any: bool,
}

/// Low-level buffer-to-buffer Zstandard streaming encoder with bounded sliding-window memory.
///
/// Accepts arbitrary input chunks via [`compress_chunk`](Self::compress_chunk), emits valid
/// zstd blocks (up to `min(window_size, 128 KiB)`) incrementally while keeping cross-block
/// match history bounded to `O(window_size)`, and supports explicit [`flush`](Self::flush)
/// and [`finish`](Self::finish).
pub struct StreamEncoder {
    cfg: MatchConfig,
    window_size: usize,
    block_max_size: usize,
    compact_threshold: usize,
    content_checksum: bool,
    pledged_src_size: Option<u64>,
    dict_id: u32,
    ldm_enabled: bool,
    header_written: bool,
    finalized: bool,
    failed: bool,
    total_input_bytes: u64,
    hasher: XxHash64,
    /// Sliding window of recent history `[0..block_start]` plus currently accumulating
    /// uncompressed block `[block_start..history.len()]` (or bounded batch staging buffer
    /// when multi-threaded streaming is enabled).
    history: Vec<u8>,
    block_start: usize,
    finder: Option<MatchFinder>,
    scratch: BlockScratch,
    repeat_offsets: [usize; 3],
    prev_fse: EncoderFseTables,
    prev_huff: Option<HuffmanTable>,
    /// Encoded frame/block bytes waiting to be drained into caller output slices.
    pending_out: Vec<u8>,
    pending_out_pos: usize,
    #[cfg(feature = "std")]
    parallel: Option<ParallelStreamState>,
}

impl StreamEncoder {
    /// Create a new streaming encoder at compression `level` (`-5..=-1` or `1..=22`) with default options.
    pub fn new(level: i32) -> Result<Self> {
        Self::with_options(CompressOptions::new().level(level))
    }

    /// Create a new streaming encoder with explicit [`CompressOptions`].
    pub fn with_options(options: CompressOptions) -> Result<Self> {
        let cfg = options.resolve_config()?;
        let window_size = 1usize << cfg.window_log;
        let block_max_size = window_size.min(MAX_BLOCK_SIZE);
        // Compaction copies the whole window, so let large windows (such as the 128 MiB default for
        // long-distance matching) accumulate proportionally more input between compactions.
        // The 256 MiB cap keeps positions well inside `u32` for a 2 GiB window.
        let compact_slack = window_size
            .clamp(block_max_size, 1024 * 1024)
            .max((window_size / 2).min(256 * 1024 * 1024));
        let compact_threshold = window_size.saturating_add(compact_slack);
        let ldm_enabled = options.long_distance_matching;

        #[cfg(feature = "std")]
        let parallel = {
            let workers = options.resolve_workers();
            if workers > 1 && !ldm_enabled {
                let job_size = (1usize << cfg.window_log.min(20)).clamp(512 * 1024, 1024 * 1024);
                let batch_limit = workers.min(16).saturating_mul(job_size);
                Some(ParallelStreamState {
                    workers,
                    job_size,
                    batch_limit,
                    explicit_window_log: options.window_log.is_some(),
                    dict: options.dictionary.clone(),
                    emitted_any: false,
                })
            } else {
                None
            }
        };

        let dict = options.dictionary.as_ref();
        let dict_id = dict.map_or(0, Dictionary::id);
        let (repeat_offsets, prev_fse, prev_huff) =
            if let Some(ent) = dict.and_then(Dictionary::entropy) {
                (
                    ent.repeat_offsets,
                    ent.fse_encode.clone(),
                    Some(ent.huff_encode.clone()),
                )
            } else {
                ([1usize, 4, 8], EncoderFseTables::default(), None)
            };

        let mut history = Vec::new();
        #[cfg(feature = "std")]
        let seed_history = parallel.is_none();
        #[cfg(not(feature = "std"))]
        let seed_history = true;
        if seed_history
            && let Some(dict_content) = dict.map(Dictionary::content)
            && !dict_content.is_empty()
        {
            let tail_start = dict_content.len().saturating_sub(window_size);
            history.extend_from_slice(&dict_content[tail_start..]);
        }
        let block_start = history.len();

        Ok(Self {
            cfg,
            window_size,
            block_max_size,
            compact_threshold,
            content_checksum: options.content_checksum,
            pledged_src_size: options.pledged_src_size,
            dict_id,
            ldm_enabled,
            header_written: false,
            finalized: false,
            failed: false,
            total_input_bytes: 0,
            hasher: XxHash64::new(0),
            history,
            block_start,
            finder: None,
            scratch: BlockScratch::new(),
            repeat_offsets,
            prev_fse,
            prev_huff,
            pending_out: Vec::new(),
            pending_out_pos: 0,
            #[cfg(feature = "std")]
            parallel,
        })
    }

    /// Return the effective sliding window size in bytes (`1 << window_log`).
    pub fn window_size(&self) -> usize {
        self.window_size
    }

    /// Return the current number of bytes retained in the sliding history/block buffer.
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Return the number of compressed bytes buffered and waiting to be drained.
    pub fn pending_output_len(&self) -> usize {
        self.pending_out.len() - self.pending_out_pos
    }

    /// Return `true` once [`finish`](Self::finish) has emitted the final block (and checksum)
    /// and all output bytes have been drained.
    pub fn is_finished(&self) -> bool {
        self.finalized && self.pending_output_len() == 0
    }

    /// Compress bytes from `input` into `output`.
    ///
    /// Drains any buffered compressed output first, then consumes input bytes and emits
    /// full zstd blocks incrementally. May consume fewer than `input.len()` bytes if `output`
    /// fills up; call again with `&input[progress.bytes_read..]`.
    pub fn compress_chunk(&mut self, input: &[u8], output: &mut [u8]) -> Result<StreamProgress> {
        if self.failed {
            return Err(ZstdError::CorruptData(
                "stream encoder is in a failed state",
            ));
        }
        if self.finalized {
            return Err(ZstdError::InvalidParameter(
                "cannot compress input after stream finish",
            ));
        }

        let mut bytes_read = 0usize;
        let mut bytes_written = self.drain_pending(output);

        #[cfg(feature = "std")]
        if self.parallel.is_some() {
            while bytes_read < input.len() && self.pending_output_len() == 0 {
                let batch_limit = self.parallel.as_ref().unwrap().batch_limit;
                let room = batch_limit - self.history.len();
                let take = room.min(input.len() - bytes_read);
                let slice = &input[bytes_read..bytes_read + take];

                let new_total =
                    self.total_input_bytes
                        .checked_add(take as u64)
                        .ok_or_else(|| {
                            self.failed = true;
                            ZstdError::SizeLimit(u64::MAX)
                        })?;
                if let Some(pledged) = self.pledged_src_size
                    && new_total > pledged
                {
                    self.failed = true;
                    return Err(ZstdError::InvalidParameter(
                        "input size exceeds pledged source size",
                    ));
                }

                self.history.extend_from_slice(slice);
                self.total_input_bytes = new_total;
                bytes_read += take;

                if self.history.len() >= batch_limit {
                    if let Err(err) = self.flush_parallel_batch(false) {
                        self.failed = true;
                        return Err(err);
                    }
                    bytes_written += self.drain_pending(&mut output[bytes_written..]);
                    if self.pending_output_len() > 0 {
                        break;
                    }
                }
            }
            return Ok(StreamProgress {
                bytes_read,
                bytes_written,
            });
        }

        while bytes_read < input.len() && self.pending_output_len() == 0 {
            let buffered_in_block = self.history.len() - self.block_start;
            let room = self.block_max_size - buffered_in_block;
            let take = room.min(input.len() - bytes_read);
            let slice = &input[bytes_read..bytes_read + take];

            let new_total = self
                .total_input_bytes
                .checked_add(take as u64)
                .ok_or_else(|| {
                    self.failed = true;
                    ZstdError::SizeLimit(u64::MAX)
                })?;
            if let Some(pledged) = self.pledged_src_size
                && new_total > pledged
            {
                self.failed = true;
                return Err(ZstdError::InvalidParameter(
                    "input size exceeds pledged source size",
                ));
            }

            self.history.extend_from_slice(slice);
            if self.content_checksum {
                self.hasher.update(slice);
            }
            self.total_input_bytes = new_total;
            bytes_read += take;

            if self.history.len() - self.block_start == self.block_max_size {
                if let Err(err) = self.emit_current_block(false) {
                    self.failed = true;
                    return Err(err);
                }
                bytes_written += self.drain_pending(&mut output[bytes_written..]);
                if self.pending_output_len() > 0 {
                    break;
                }
            }
        }

        Ok(StreamProgress {
            bytes_read,
            bytes_written,
        })
    }

    /// Flush any buffered uncompressed input as a complete non-final zstd block (or as complete
    /// concatenated zstd frame(s) when multi-threaded `workers > 1` is enabled) and drain
    /// compressed bytes into `output`.
    ///
    /// Call repeatedly while [`pending_output_len`](Self::pending_output_len) `> 0` if `output`
    /// is smaller than the emitted block.
    pub fn flush(&mut self, output: &mut [u8]) -> Result<usize> {
        if self.failed {
            return Err(ZstdError::CorruptData(
                "stream encoder is in a failed state",
            ));
        }
        if self.finalized {
            return Ok(self.drain_pending(output));
        }

        let mut written = self.drain_pending(output);
        #[cfg(feature = "std")]
        if self.parallel.is_some() {
            if self.pending_output_len() == 0 && !self.history.is_empty() {
                if let Err(err) = self.flush_parallel_batch(false) {
                    self.failed = true;
                    return Err(err);
                }
                written += self.drain_pending(&mut output[written..]);
            }
            return Ok(written);
        }
        if self.pending_output_len() == 0 && self.history.len() > self.block_start {
            if let Err(err) = self.emit_current_block(false) {
                self.failed = true;
                return Err(err);
            }
            written += self.drain_pending(&mut output[written..]);
        }
        Ok(written)
    }

    /// Finalize the zstd frame (emitting the final block and optional content checksum) and
    /// drain compressed bytes into `output`.
    ///
    /// Call repeatedly until [`is_finished`](Self::is_finished) returns `true`.
    pub fn finish(&mut self, output: &mut [u8]) -> Result<usize> {
        if self.failed {
            return Err(ZstdError::CorruptData(
                "stream encoder is in a failed state",
            ));
        }

        let mut written = self.drain_pending(output);
        if !self.finalized && self.pending_output_len() == 0 {
            if let Some(pledged) = self.pledged_src_size
                && self.total_input_bytes != pledged
            {
                self.failed = true;
                return Err(ZstdError::InvalidParameter(
                    "input size does not match pledged source size",
                ));
            }
            #[cfg(feature = "std")]
            if self.parallel.is_some() {
                if let Err(err) = self.flush_parallel_batch(true) {
                    self.failed = true;
                    return Err(err);
                }
                self.finalized = true;
                written += self.drain_pending(&mut output[written..]);
                return Ok(written);
            }
            if let Err(err) = self.emit_current_block(true) {
                self.failed = true;
                return Err(err);
            }
            self.finalized = true;
            written += self.drain_pending(&mut output[written..]);
        }
        Ok(written)
    }

    #[cfg(feature = "std")]
    fn flush_parallel_batch(&mut self, is_final: bool) -> Result<()> {
        let Some(p) = &mut self.parallel else {
            return Ok(());
        };
        if self.history.is_empty() {
            if is_final && !p.emitted_any {
                p.emitted_any = true;
                crate::frame::compress_chunks_parallel(
                    &[],
                    p.job_size,
                    p.workers,
                    &self.cfg,
                    self.content_checksum,
                    p.dict.as_ref(),
                    p.explicit_window_log,
                    self.ldm_enabled,
                    &mut self.pending_out,
                )?;
            }
            return Ok(());
        }
        p.emitted_any = true;
        let workers = p.workers;
        let job_size = p.job_size;
        let explicit_window_log = p.explicit_window_log;
        let dict = p.dict.as_ref();
        crate::frame::compress_chunks_parallel(
            &self.history,
            job_size,
            workers,
            &self.cfg,
            self.content_checksum,
            dict,
            explicit_window_log,
            self.ldm_enabled,
            &mut self.pending_out,
        )?;
        self.history.clear();
        Ok(())
    }

    fn drain_pending(&mut self, output: &mut [u8]) -> usize {
        let avail = self.pending_out.len() - self.pending_out_pos;
        if avail == 0 || output.is_empty() {
            return 0;
        }
        let n = avail.min(output.len());
        output[..n]
            .copy_from_slice(&self.pending_out[self.pending_out_pos..self.pending_out_pos + n]);
        self.pending_out_pos += n;
        if self.pending_out_pos == self.pending_out.len() {
            self.pending_out.clear();
            self.pending_out_pos = 0;
        }
        n
    }

    fn emit_frame_header(&mut self) {
        if self.header_written {
            return;
        }
        self.header_written = true;

        self.pending_out.extend_from_slice(&MAGIC.to_le_bytes());

        let fcs_flag: u8 = match self.pledged_src_size {
            None => 0,
            Some(sz) if sz <= u32::MAX as u64 => 2,
            Some(_) => 3,
        };
        let checksum_flag: u8 = if self.content_checksum { 1 } else { 0 };
        let dict_id_flag: u8 = if self.dict_id == 0 {
            0
        } else if self.dict_id <= u8::MAX as u32 {
            1
        } else if self.dict_id <= u16::MAX as u32 {
            2
        } else {
            3
        };
        let fhd: u8 = (fcs_flag << 6) | (checksum_flag << 2) | dict_id_flag;
        self.pending_out.push(fhd);

        // Window descriptor (single_segment is always false for streaming frames)
        let window_byte = ((self.cfg.window_log - 10) as u8) << 3;
        self.pending_out.push(window_byte);

        // Dictionary_ID
        match dict_id_flag {
            0 => {}
            1 => self.pending_out.push(self.dict_id as u8),
            2 => self
                .pending_out
                .extend_from_slice(&(self.dict_id as u16).to_le_bytes()),
            3 => self
                .pending_out
                .extend_from_slice(&self.dict_id.to_le_bytes()),
            _ => unreachable!(),
        }

        // Optional Frame_Content_Size
        match (fcs_flag, self.pledged_src_size) {
            (2, Some(sz)) => self
                .pending_out
                .extend_from_slice(&(sz as u32).to_le_bytes()),
            (3, Some(sz)) => self.pending_out.extend_from_slice(&sz.to_le_bytes()),
            _ => {}
        }
    }

    fn emit_current_block(&mut self, is_last: bool) -> Result<()> {
        self.emit_frame_header();

        let pos = self.block_start;
        let block_end = self.history.len();
        if pos == block_end {
            if is_last {
                // Empty last raw block (last=1, type=0, size=0)
                let header_val: u32 = 1;
                self.pending_out
                    .extend_from_slice(&header_val.to_le_bytes()[..3]);
                if self.content_checksum {
                    let checksum = self.hasher.digest32();
                    self.pending_out.extend_from_slice(&checksum.to_le_bytes());
                }
            }
            return Ok(());
        }

        let block_data = &self.history[pos..block_end];
        let rle_byte = repeated_byte(block_data);

        let meta = if rle_byte.is_none() {
            let finder = match &mut self.finder {
                Some(f) => f,
                None => {
                    let size_hint = if let Some(pledged) = self.pledged_src_size {
                        pos.saturating_add(pledged.min(usize::MAX as u64) as usize)
                    } else if is_last {
                        block_end
                    } else {
                        usize::MAX
                    };
                    let mut f = MatchFinder::new_for_size(&self.cfg, size_hint);
                    if self.ldm_enabled {
                        f.set_ldm(true, size_hint);
                    }
                    if pos > 0 {
                        f.load_dict_prefix(&self.history, pos);
                    }
                    self.finder.insert(f)
                }
            };
            Some(encode_block_with_scratch(
                &self.history,
                pos,
                block_end,
                finder,
                self.repeat_offsets,
                true,
                &self.prev_fse,
                self.prev_huff.as_ref(),
                &mut self.scratch,
            )?)
        } else {
            None
        };

        let block_len = block_end - pos;
        let use_rle = rle_byte.is_some();
        let use_compressed = !use_rle && meta.is_some() && self.scratch.payload().len() < block_len;
        let block_type = if use_rle {
            1u32
        } else if use_compressed {
            2u32
        } else {
            0u32
        };
        let block_size = if use_compressed {
            self.scratch.payload().len()
        } else {
            block_len
        };

        let header_val: u32 = (is_last as u32) | (block_type << 1) | ((block_size as u32) << 3);
        self.pending_out
            .extend_from_slice(&header_val.to_le_bytes()[..3]);

        if let Some(byte) = rle_byte {
            self.pending_out.push(byte);
        } else if use_compressed {
            let meta = meta.unwrap();
            self.pending_out.extend_from_slice(self.scratch.payload());
            self.repeat_offsets = meta.repeat_offsets;
            if let Some(next_fse) = meta.fse_tables {
                self.prev_fse = next_fse;
            }
            if let Some(new_huff) = meta.huff_table {
                self.prev_huff = Some(new_huff);
            }
        } else {
            self.pending_out
                .extend_from_slice(&self.history[pos..block_end]);
        }

        self.block_start = block_end;

        if is_last {
            if self.content_checksum {
                let checksum = self.hasher.digest32();
                self.pending_out.extend_from_slice(&checksum.to_le_bytes());
            }
        } else if self.block_start >= self.compact_threshold {
            // Compact sliding window to retain exactly `window_size` bytes of match history.
            let keep = self.window_size;
            let shift = self.block_start - keep;
            self.history.copy_within(shift.., 0);
            self.history.truncate(keep);
            self.block_start = keep;
            if let Some(finder) = &mut self.finder {
                finder.shift_positions(shift);
            }
        }

        Ok(())
    }
}

// ── Low-level Streaming Decoder ──────────────────────────────────────────────

/// Output kept beyond the window before the oldest part is dropped.
///
/// Dropping moves `window_size` bytes, so slack proportional to the window keeps the total cost
/// linear: at most two bytes moved per byte of output.
fn window_slack(window_size: usize) -> usize {
    let minimum = window_size.clamp(MAX_BLOCK_SIZE, 2 * 1024 * 1024);
    minimum.max(window_size / 2)
}

struct ActiveFrame {
    window_size: usize,
    block_max_size: usize,
    single_segment: bool,
    content_size: Option<u64>,
    has_checksum: bool,
    repeat_offsets: [usize; 3],
    frame_decoded_bytes: u64,
    compacted: bool,
    hasher: XxHash64,
}

enum DecodeState {
    FrameMagic {
        buf: [u8; 4],
        filled: usize,
        seen_any_frame: bool,
    },
    SkippableSize {
        buf: [u8; 4],
        filled: usize,
    },
    SkippablePayload {
        remaining: u64,
    },
    FrameHeader {
        buf: [u8; 14],
        filled: usize,
        needed: usize,
    },
    BlockHeader {
        buf: [u8; 3],
        filled: usize,
    },
    BlockPayload {
        last_block: bool,
        block_type: u8,
        block_size: usize,
        payload_size: usize,
    },
    Checksum {
        buf: [u8; 4],
        filled: usize,
    },
    Failed,
}

/// Low-level buffer-to-buffer Zstandard streaming decoder with bounded sliding-window memory.
///
/// Decodes arbitrary compressed input chunks into caller output buffers without buffering
/// the entire output stream in memory. Supports concatenated frames, skippable frames,
/// dictionaries, incremental XXHash-64/32 content checksum verification, and
/// `max_window_log` / `max_output_size` limits.
///
/// # Memory
///
/// The history buffer grows with the output, up to 1.5 times the frame's window size plus one
/// 128 KiB block for windows over 4 MiB, or the window size plus about 2 MiB for smaller ones.
/// That is about 192 MiB for the default `max_window_log` limit of 27.
pub struct StreamDecoder {
    max_window_log: u8,
    max_output_size: Option<u64>,
    dict: Option<Dictionary>,
    state: DecodeState,
    active_frame: Option<ActiveFrame>,
    fse_tables: DecoderFseTables,
    prev_huff: Option<HuffmanDecodeTable>,
    lit_scratch: Vec<u8>,
    /// Staging buffer for block payloads split across input chunks (<= 128 KiB).
    block_buf: Vec<u8>,
    /// Sliding decode window holding recent frame history `[0..unread_start]` plus
    /// newly decoded unread bytes `[unread_start..window_buf.len()]`.
    window_buf: Vec<u8>,
    unread_start: usize,
    /// Error found after output was already written in the same call; reported by the next call.
    deferred_error: Option<ZstdError>,
    /// Cumulative decompressed bytes produced across all frames in this stream.
    total_output_bytes: u64,
    /// Bytes copied by window compaction, so tests can check that it stays linear.
    #[cfg(test)]
    compaction_bytes_moved: u64,
}

impl core::fmt::Debug for StreamEncoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamEncoder")
            .field("window_size", &self.window_size)
            .field("total_input_bytes", &self.total_input_bytes)
            .field("pending_output_len", &self.pending_output_len())
            .field("finalized", &self.finalized)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl Default for StreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for StreamDecoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StreamDecoder")
            .field("max_window_log", &self.max_window_log)
            .field("max_output_size", &self.max_output_size)
            .field("total_output_bytes", &self.total_output_bytes)
            .field("pending_output_len", &self.pending_output_len())
            .finish_non_exhaustive()
    }
}

impl StreamDecoder {
    /// Create a new streaming decoder with default RFC 8878 resource limits.
    pub fn new() -> Self {
        Self::with_options(DecompressOptions::new())
    }

    /// Create a new streaming decoder with explicit [`DecompressOptions`].
    pub fn with_options(options: DecompressOptions) -> Self {
        Self {
            max_window_log: options.max_window_log,
            max_output_size: options.max_output_size.map(|n| n as u64),
            dict: options.dictionary,
            state: DecodeState::FrameMagic {
                buf: [0u8; 4],
                filled: 0,
                seen_any_frame: false,
            },
            active_frame: None,
            fse_tables: DecoderFseTables::default(),
            prev_huff: None,
            lit_scratch: Vec::new(),
            block_buf: Vec::new(),
            window_buf: Vec::new(),
            unread_start: 0,
            deferred_error: None,
            total_output_bytes: 0,
            #[cfg(test)]
            compaction_bytes_moved: 0,
        }
    }

    /// Return the number of decoded bytes currently buffered and awaiting drain.
    pub fn pending_output_len(&self) -> usize {
        self.window_buf.len() - self.unread_start
    }

    /// Return the current length of the internal sliding window buffer (for diagnostics/tests).
    pub fn window_buf_len(&self) -> usize {
        self.window_buf.len()
    }

    /// Return `true` if at least one frame has completed cleanly, no partial next frame has
    /// started, and all decoded bytes have been drained.
    pub fn is_at_frame_boundary(&self) -> bool {
        matches!(
            self.state,
            DecodeState::FrameMagic {
                filled: 0,
                seen_any_frame: true,
                ..
            }
        ) && self.pending_output_len() == 0
    }

    /// Decompress bytes from `input` into `output`.
    ///
    /// Drains any buffered decoded bytes first, then parses frame/block boundaries and decodes
    /// blocks incrementally. Call [`finish`](Self::finish) after reaching input EOF to verify
    /// that the stream was not truncated.
    ///
    /// If an error follows output already written by the same call, this returns `Ok` with that
    /// progress, and the next call to this method or to [`finish`](Self::finish) returns the error.
    pub fn decompress_chunk(&mut self, input: &[u8], output: &mut [u8]) -> Result<StreamProgress> {
        if let Some(err) = self.deferred_error.take() {
            return Err(err);
        }
        if matches!(self.state, DecodeState::Failed) {
            return Err(ZstdError::CorruptData(
                "stream decoder is in a failed state",
            ));
        }

        let mut progress = StreamProgress {
            bytes_read: 0,
            bytes_written: 0,
        };
        match self.advance(
            input,
            output,
            &mut progress.bytes_read,
            &mut progress.bytes_written,
        ) {
            Ok(()) => Ok(progress),
            Err(err) => {
                // Discard anything left by a partially decoded block.
                self.window_buf.truncate(self.unread_start);
                if progress.bytes_written == 0 {
                    return Err(err);
                }
                self.deferred_error = Some(err);
                Ok(progress)
            }
        }
    }

    /// Run the decoder until it needs more input or output room. Every error leaves `self.state`
    /// as [`DecodeState::Failed`]; the positions are valid on both success and failure.
    fn advance(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        in_pos: &mut usize,
        out_pos: &mut usize,
    ) -> Result<()> {
        loop {
            // 1. Always drain unread decoded bytes before advancing to the next block.
            if self.unread_start < self.window_buf.len() {
                let avail = self.window_buf.len() - self.unread_start;
                let room = output.len() - *out_pos;
                if room == 0 {
                    break;
                }
                let n = avail.min(room);
                output[*out_pos..*out_pos + n]
                    .copy_from_slice(&self.window_buf[self.unread_start..self.unread_start + n]);
                self.unread_start += n;
                *out_pos += n;
                if self.unread_start < self.window_buf.len() {
                    break;
                }
            }

            // 2. All decoded bytes have been drained: compact the sliding window if needed.
            self.maybe_compact_window();

            // 3. Advance the frame/block state machine.
            match &mut self.state {
                DecodeState::FrameMagic { buf, filled, .. } => {
                    if *in_pos == input.len() {
                        break;
                    }
                    let take = (4 - *filled).min(input.len() - *in_pos);
                    buf[*filled..*filled + take].copy_from_slice(&input[*in_pos..*in_pos + take]);
                    *filled += take;
                    *in_pos += take;
                    if *filled < 4 {
                        break;
                    }
                    let magic = u32::from_le_bytes(*buf);
                    if (SKIPPABLE_MAGIC_START..=SKIPPABLE_MAGIC_END).contains(&magic) {
                        self.state = DecodeState::SkippableSize {
                            buf: [0u8; 4],
                            filled: 0,
                        };
                    } else if magic == MAGIC {
                        self.state = DecodeState::FrameHeader {
                            buf: [0u8; 14],
                            filled: 0,
                            needed: 1,
                        };
                    } else {
                        self.state = DecodeState::Failed;
                        return Err(ZstdError::InvalidMagic(magic));
                    }
                }

                DecodeState::SkippableSize { buf, filled } => {
                    if *in_pos == input.len() {
                        break;
                    }
                    let take = (4 - *filled).min(input.len() - *in_pos);
                    buf[*filled..*filled + take].copy_from_slice(&input[*in_pos..*in_pos + take]);
                    *filled += take;
                    *in_pos += take;
                    if *filled < 4 {
                        break;
                    }
                    let frame_size = u32::from_le_bytes(*buf) as u64;
                    if frame_size == 0 {
                        self.state = DecodeState::FrameMagic {
                            buf: [0u8; 4],
                            filled: 0,
                            seen_any_frame: true,
                        };
                    } else {
                        self.state = DecodeState::SkippablePayload {
                            remaining: frame_size,
                        };
                    }
                }

                DecodeState::SkippablePayload { remaining } => {
                    if *in_pos == input.len() {
                        break;
                    }
                    let avail = input.len() - *in_pos;
                    let skip = (*remaining).min(avail as u64) as usize;
                    *in_pos += skip;
                    *remaining -= skip as u64;
                    if *remaining == 0 {
                        self.state = DecodeState::FrameMagic {
                            buf: [0u8; 4],
                            filled: 0,
                            seen_any_frame: true,
                        };
                    }
                }

                DecodeState::FrameHeader {
                    buf,
                    filled,
                    needed,
                } => {
                    if *in_pos == input.len() {
                        break;
                    }
                    if *filled == 0 {
                        let fhd = input[*in_pos];
                        *in_pos += 1;
                        buf[0] = fhd;
                        *filled = 1;

                        let reserved = (fhd >> 3) & 0x1;
                        if reserved != 0 {
                            self.state = DecodeState::Failed;
                            return Err(ZstdError::CorruptData(
                                "reserved bit set in frame header descriptor",
                            ));
                        }
                        let dict_id_flag = fhd & 0x3;
                        let single_segment = (fhd >> 5) & 0x1 != 0;
                        let fcs_flag = (fhd >> 6) & 0x3;

                        let wd_len = usize::from(!single_segment);
                        let dict_id_len = match dict_id_flag {
                            0 => 0,
                            1 => 1,
                            2 => 2,
                            _ => 4,
                        };
                        let fcs_len = match (single_segment, fcs_flag) {
                            (true, 0) => 1,
                            (false, 0) => 0,
                            (_, 1) => 2,
                            (_, 2) => 4,
                            _ => 8,
                        };
                        *needed = 1 + wd_len + dict_id_len + fcs_len;
                    }

                    if *filled < *needed {
                        let take = (*needed - *filled).min(input.len() - *in_pos);
                        buf[*filled..*filled + take]
                            .copy_from_slice(&input[*in_pos..*in_pos + take]);
                        *filled += take;
                        *in_pos += take;
                    }
                    if *filled < *needed {
                        break;
                    }

                    let hdr = *buf;
                    let hdr_len = *needed;
                    if let Err(err) = self.start_frame(&hdr[..hdr_len]) {
                        self.state = DecodeState::Failed;
                        return Err(err);
                    }
                    self.state = DecodeState::BlockHeader {
                        buf: [0u8; 3],
                        filled: 0,
                    };
                }

                DecodeState::BlockHeader { buf, filled } => {
                    if *in_pos == input.len() {
                        break;
                    }
                    let take = (3 - *filled).min(input.len() - *in_pos);
                    buf[*filled..*filled + take].copy_from_slice(&input[*in_pos..*in_pos + take]);
                    *filled += take;
                    *in_pos += take;
                    if *filled < 3 {
                        break;
                    }

                    let header_val =
                        (buf[0] as u32) | ((buf[1] as u32) << 8) | ((buf[2] as u32) << 16);
                    let last_block = (header_val & 1) != 0;
                    let block_type = ((header_val >> 1) & 0x3) as u8;
                    let block_size = (header_val >> 3) as usize;

                    if block_type == 3 {
                        self.state = DecodeState::Failed;
                        return Err(ZstdError::InvalidBlockType(3));
                    }
                    let block_max_size = self.active_frame.as_ref().unwrap().block_max_size;
                    if block_size > block_max_size {
                        self.state = DecodeState::Failed;
                        return Err(ZstdError::CorruptData(
                            "block size exceeds block maximum size",
                        ));
                    }
                    let payload_size = if block_type == 1 { 1 } else { block_size };
                    self.block_buf.clear();
                    self.state = DecodeState::BlockPayload {
                        last_block,
                        block_type,
                        block_size,
                        payload_size,
                    };
                }

                DecodeState::BlockPayload {
                    last_block,
                    block_type,
                    block_size,
                    payload_size,
                } => {
                    let last_block = *last_block;
                    let block_type = *block_type;
                    let block_size = *block_size;
                    let payload_size = *payload_size;

                    // If caller gave no output room and this block can produce bytes, pause
                    // before decoding so we don't buffer an extra block unnecessarily.
                    if *out_pos == output.len() && block_size > 0 {
                        break;
                    }

                    // Fast zero-copy path when the entire block payload is in `input[*in_pos..]`.
                    if self.block_buf.is_empty() && input.len() - *in_pos >= payload_size {
                        let block_data = &input[*in_pos..*in_pos + payload_size];
                        *in_pos += payload_size;
                        if let Err(err) =
                            self.decode_staged_block(block_data, last_block, block_type, block_size)
                        {
                            self.state = DecodeState::Failed;
                            return Err(err);
                        }
                    } else {
                        if *in_pos == input.len() {
                            break;
                        }
                        let take = (payload_size - self.block_buf.len()).min(input.len() - *in_pos);
                        self.block_buf
                            .extend_from_slice(&input[*in_pos..*in_pos + take]);
                        *in_pos += take;
                        if self.block_buf.len() < payload_size {
                            break;
                        }
                        // Temporarily take `block_buf` to satisfy borrow checker without cloning.
                        let staged = core::mem::take(&mut self.block_buf);
                        let res = self.decode_staged_block(
                            &staged[..payload_size],
                            last_block,
                            block_type,
                            block_size,
                        );
                        self.block_buf = staged;
                        self.block_buf.clear();
                        if let Err(err) = res {
                            self.state = DecodeState::Failed;
                            return Err(err);
                        }
                    }

                    if !last_block {
                        self.state = DecodeState::BlockHeader {
                            buf: [0u8; 3],
                            filled: 0,
                        };
                    } else if self.active_frame.as_ref().unwrap().has_checksum {
                        self.state = DecodeState::Checksum {
                            buf: [0u8; 4],
                            filled: 0,
                        };
                    } else {
                        self.active_frame = None;
                        self.state = DecodeState::FrameMagic {
                            buf: [0u8; 4],
                            filled: 0,
                            seen_any_frame: true,
                        };
                    }
                }

                DecodeState::Checksum { buf, filled } => {
                    if *in_pos == input.len() {
                        break;
                    }
                    let take = (4 - *filled).min(input.len() - *in_pos);
                    buf[*filled..*filled + take].copy_from_slice(&input[*in_pos..*in_pos + take]);
                    *filled += take;
                    *in_pos += take;
                    if *filled < 4 {
                        break;
                    }
                    let stored = u32::from_le_bytes(*buf);
                    let computed = self.active_frame.as_ref().unwrap().hasher.digest32();
                    if stored != computed {
                        self.state = DecodeState::Failed;
                        return Err(ZstdError::ChecksumMismatch {
                            expected: stored,
                            actual: computed,
                        });
                    }
                    self.active_frame = None;
                    self.state = DecodeState::FrameMagic {
                        buf: [0u8; 4],
                        filled: 0,
                        seen_any_frame: true,
                    };
                }

                DecodeState::Failed => {
                    return Err(ZstdError::CorruptData(
                        "stream decoder is in a failed state",
                    ));
                }
            }
        }

        Ok(())
    }

    /// Signal end-of-input and verify that the stream ended cleanly on a frame boundary
    /// with no unread output remaining.
    ///
    /// If decoded output is still buffered ([`pending_output_len`](Self::pending_output_len)
    /// is non-zero), this returns [`ZstdError::InvalidParameter`] and leaves the decoder usable:
    /// drain the output with [`decompress_chunk`](Self::decompress_chunk), then call `finish`
    /// again.
    pub fn finish(&mut self) -> Result<()> {
        if let Some(err) = self.deferred_error.take() {
            return Err(err);
        }
        if matches!(self.state, DecodeState::Failed) {
            return Err(ZstdError::CorruptData(
                "stream decoder is in a failed state",
            ));
        }
        if self.pending_output_len() > 0 {
            return Err(ZstdError::InvalidParameter(
                "decoded output is still pending; drain it before finishing",
            ));
        }
        if self.is_at_frame_boundary() {
            Ok(())
        } else {
            self.state = DecodeState::Failed;
            Err(ZstdError::UnexpectedEof)
        }
    }

    fn maybe_compact_window(&mut self) {
        if self.unread_start != self.window_buf.len() {
            return;
        }
        let Some(frame) = &mut self.active_frame else {
            return;
        };
        if frame.single_segment {
            return;
        }
        let w = frame.window_size;
        if self.window_buf.len() > w.saturating_add(window_slack(w)) {
            let drop = self.window_buf.len() - w;
            self.window_buf.copy_within(drop.., 0);
            #[cfg(test)]
            {
                self.compaction_bytes_moved += w as u64;
            }
            self.window_buf.truncate(w);
            self.unread_start = w;
            frame.compacted = true;
        }
    }

    /// Make room for one more block without letting `Vec` doubling overshoot the most this frame
    /// can ever need.
    fn reserve_block(&mut self) -> Result<()> {
        // Slack for the sequence decoder's over-long copies.
        const WILDCOPY_SLOP: usize = 32;
        let frame = self.active_frame.as_ref().unwrap();
        let history = if frame.single_segment {
            frame.window_size
        } else {
            frame
                .window_size
                .saturating_add(window_slack(frame.window_size))
        };
        let block = frame.block_max_size + WILDCOPY_SLOP;
        let max_capacity = history.saturating_add(block);
        let (len, capacity) = (self.window_buf.len(), self.window_buf.capacity());
        if capacity - len < block && capacity.saturating_mul(2) > max_capacity {
            let additional = max_capacity.saturating_sub(len).max(block);
            self.window_buf
                .try_reserve_exact(additional)
                .map_err(|_| ZstdError::SizeLimit(max_capacity as u64))?;
        }
        Ok(())
    }

    fn start_frame(&mut self, hdr: &[u8]) -> Result<()> {
        let fhd = hdr[0];
        let mut pos = 1usize;

        let dict_id_flag = fhd & 0x3;
        let content_checksum_flag = (fhd >> 2) & 0x1;
        let single_segment = (fhd >> 5) & 0x1 != 0;
        let content_size_flag = (fhd >> 6) & 0x3;

        let max_window_size = 1u64 << self.max_window_log.clamp(10, MAX_WINDOW_LOG);

        let explicit_window_size = if single_segment {
            0
        } else {
            let wd = hdr[pos];
            pos += 1;
            let ws = decode_window_descriptor(wd);
            if ws > max_window_size {
                return Err(ZstdError::WindowTooLarge(ws));
            }
            ws
        };

        let frame_dict_id: u32 = match dict_id_flag {
            0 => 0,
            1 => {
                let id = hdr[pos] as u32;
                pos += 1;
                id
            }
            2 => {
                let id = u16::from_le_bytes(hdr[pos..pos + 2].try_into().unwrap()) as u32;
                pos += 2;
                id
            }
            3 => {
                let id = u32::from_le_bytes(hdr[pos..pos + 4].try_into().unwrap());
                pos += 4;
                id
            }
            _ => unreachable!(),
        };

        if frame_dict_id != 0 {
            let supplied_id = self.dict.as_ref().map_or(0, Dictionary::id);
            if supplied_id != frame_dict_id {
                return Err(ZstdError::DictionaryMismatch {
                    expected: frame_dict_id,
                    actual: supplied_id,
                });
            }
        }

        let content_size: Option<u64> = match (single_segment, content_size_flag) {
            (true, 0) => Some(hdr[pos] as u64),
            (false, 0) => None,
            (_, 1) => Some(u16::from_le_bytes(hdr[pos..pos + 2].try_into().unwrap()) as u64 + 256),
            (_, 2) => Some(u32::from_le_bytes(hdr[pos..pos + 4].try_into().unwrap()) as u64),
            (_, 3) => Some(u64::from_le_bytes(hdr[pos..pos + 8].try_into().unwrap())),
            _ => None,
        };

        if let (Some(sz), Some(limit)) = (content_size, self.max_output_size) {
            let projected = self.total_output_bytes.saturating_add(sz);
            if projected > limit {
                return Err(ZstdError::SizeLimit(projected));
            }
        }

        let window_size: u64 = if single_segment {
            let fcs = content_size.ok_or(ZstdError::CorruptData(
                "single-segment frame missing content size",
            ))?;
            if fcs > max_window_size {
                return Err(ZstdError::WindowTooLarge(fcs));
            }
            fcs
        } else {
            explicit_window_size
        };

        let block_max_size = window_size.min(MAX_BLOCK_SIZE as u64) as usize;

        // Reset per-frame window and entropy state cleanly.
        self.window_buf.clear();
        self.unread_start = 0;

        let repeat_offsets = if let Some(ent) = self.dict.as_ref().and_then(Dictionary::entropy) {
            self.fse_tables = ent.fse_decode.clone();
            self.prev_huff = Some(ent.huff_decode.clone());
            ent.repeat_offsets
        } else {
            self.fse_tables = DecoderFseTables::default();
            self.prev_huff = None;
            [1usize, 4, 8]
        };

        self.active_frame = Some(ActiveFrame {
            window_size: window_size.min(usize::MAX as u64) as usize,
            block_max_size,
            single_segment,
            content_size,
            has_checksum: content_checksum_flag != 0,
            repeat_offsets,
            frame_decoded_bytes: 0,
            compacted: false,
            hasher: XxHash64::new(0),
        });

        Ok(())
    }

    fn decode_staged_block(
        &mut self,
        block_data: &[u8],
        last_block: bool,
        block_type: u8,
        block_size: usize,
    ) -> Result<()> {
        self.reserve_block()?;
        let frame = self.active_frame.as_mut().unwrap();
        let block_out_start = self.window_buf.len();

        let block_output_limit = self.max_output_size.map(|limit| {
            let remaining = limit.saturating_sub(self.total_output_bytes);
            (block_out_start as u64).saturating_add(remaining)
        });
        let limits = DecodeLimits {
            window_size: frame.window_size,
            block_max_size: frame.block_max_size,
            max_output_size: block_output_limit,
        };
        let dict_content = if frame.compacted {
            &[][..]
        } else {
            self.dict.as_ref().map_or(&[][..], Dictionary::content)
        };

        decode_block_with_dict_and_limits(
            block_data,
            block_type,
            block_size,
            &mut frame.repeat_offsets,
            &mut self.fse_tables,
            &mut self.prev_huff,
            &mut self.lit_scratch,
            limits,
            dict_content,
            0,
            frame.single_segment,
            &mut self.window_buf,
        )
        .map_err(|err| match err {
            ZstdError::SizeLimit(raw) => ZstdError::SizeLimit(
                self.total_output_bytes
                    .saturating_add(raw.saturating_sub(block_out_start as u64)),
            ),
            other => other,
        })?;

        let decoded_len = self.window_buf.len() - block_out_start;
        frame.frame_decoded_bytes = frame.frame_decoded_bytes.saturating_add(decoded_len as u64);
        self.total_output_bytes = self.total_output_bytes.saturating_add(decoded_len as u64);

        if let Some(expected) = frame.content_size
            && (frame.frame_decoded_bytes > expected
                || (last_block && frame.frame_decoded_bytes != expected))
        {
            return Err(ZstdError::CorruptData(
                "decompressed size does not match frame content size",
            ));
        }

        if frame.has_checksum {
            frame.hasher.update(&self.window_buf[block_out_start..]);
        }

        Ok(())
    }
}

// ── std::io Adapters ─────────────────────────────────────────────────────────

#[cfg(feature = "std")]
mod io_adapters {
    use super::*;

    /// Streaming Zstandard encoder implementing [`std::io::Write`].
    ///
    /// Call [`finish`](Self::finish) when done writing to emit the final zstd block and
    /// optional content checksum, or wrap with [`auto_finish`](Self::auto_finish) to
    /// finalize automatically on drop.
    ///
    /// # Writer errors
    ///
    /// Compressed output that the writer has not accepted yet is kept, so after an error such as
    /// [`WouldBlock`](io::ErrorKind::WouldBlock) you can repeat the same call without losing or
    /// duplicating data. Output may stay buffered here until the next call, so a writer error can
    /// surface in a later `write`, `flush` or `finish`. `finish` consumes the encoder: if it may
    /// need to be retried, call [`try_finish`](Self::try_finish) first.
    ///
    /// # Example
    ///
    /// ```rust
    /// use std::io::Write;
    /// use zstd_rs::{Encoder, decompress};
    ///
    /// let mut encoder = Encoder::new(Vec::new(), 3).unwrap();
    /// encoder.write_all(b"streaming ").unwrap();
    /// encoder.write_all(b"zstd compression!").unwrap();
    /// let compressed = encoder.finish().unwrap();
    ///
    /// assert_eq!(decompress(&compressed).unwrap(), b"streaming zstd compression!");
    /// ```
    pub struct Encoder<W> {
        writer: W,
        stream: StreamEncoder,
        out_buf: Vec<u8>,
        /// Compressed bytes the writer has not accepted yet: `out_buf[out_pos..out_len]`.
        out_pos: usize,
        out_len: usize,
    }

    impl<W: core::fmt::Debug> core::fmt::Debug for Encoder<W> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("Encoder")
                .field("writer", &self.writer)
                .field("stream", &self.stream)
                .finish_non_exhaustive()
        }
    }

    impl<W> Encoder<W> {
        /// Borrow the underlying writer.
        pub fn get_ref(&self) -> &W {
            &self.writer
        }

        /// Mutably borrow the underlying writer.
        pub fn get_mut(&mut self) -> &mut W {
            &mut self.writer
        }
    }

    impl<W: Write> Encoder<W> {
        /// Create a new streaming encoder writing compressed data to `writer` at `level` (`-5..=-1` or `1..=22`).
        pub fn new(writer: W, level: i32) -> io::Result<Self> {
            Self::with_options(writer, CompressOptions::new().level(level))
        }

        /// Create a new streaming encoder writing compressed data to `writer` with [`CompressOptions`].
        pub fn with_options(writer: W, options: CompressOptions) -> io::Result<Self> {
            let stream = StreamEncoder::with_options(options)?;
            Ok(Self {
                writer,
                stream,
                out_buf: vec![0u8; IO_BUF_SIZE],
                out_pos: 0,
                out_len: 0,
            })
        }

        /// Finalize the zstd frame, flush the underlying writer, and return it.
        pub fn finish(mut self) -> io::Result<W> {
            self.try_finish()?;
            Ok(self.writer)
        }

        /// Finalize the zstd frame and flush the underlying writer, without consuming the encoder.
        ///
        /// After a writer error, call this again to continue where it stopped. Once it succeeds,
        /// use [`finish`](Self::finish) to get the writer back; further writes are rejected.
        pub fn try_finish(&mut self) -> io::Result<()> {
            self.drain_to_writer()?;
            while !self.stream.is_finished() {
                self.out_len = self.stream.finish(&mut self.out_buf)?;
                self.drain_to_writer()?;
            }
            self.writer.flush()
        }

        /// Wrap this encoder so that the zstd frame is finalized automatically when dropped.
        ///
        /// Note that errors encountered during drop are ignored; call
        /// [`AutoFinishEncoder::finish`] explicitly if you need to inspect I/O errors.
        pub fn auto_finish(self) -> AutoFinishEncoder<W> {
            AutoFinishEncoder {
                encoder: Some(self),
            }
        }

        /// Write all compressed output produced so far. On error, unaccepted bytes are kept.
        fn drain_to_writer(&mut self) -> io::Result<()> {
            loop {
                while self.out_pos < self.out_len {
                    match self.writer.write(&self.out_buf[self.out_pos..self.out_len]) {
                        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                        Ok(n) => self.out_pos += n,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) => return Err(err),
                    }
                }
                self.out_pos = 0;
                self.out_len = self.stream.drain_pending(&mut self.out_buf);
                if self.out_len == 0 {
                    return Ok(());
                }
            }
        }
    }

    impl<W: Write> Write for Encoder<W> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            // Write earlier output before accepting input, so that an error means none of `buf`
            // was consumed.
            self.drain_to_writer()?;
            let prog = self.stream.compress_chunk(buf, &mut self.out_buf)?;
            self.out_len = prog.bytes_written;
            Ok(prog.bytes_read)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.drain_to_writer()?;
            self.out_len = self.stream.flush(&mut self.out_buf)?;
            self.drain_to_writer()?;
            self.writer.flush()
        }
    }

    /// Wrapper around [`Encoder`] that automatically finishes the zstd frame on [`Drop`].
    ///
    /// Created via [`Encoder::auto_finish`].
    pub struct AutoFinishEncoder<W: Write> {
        encoder: Option<Encoder<W>>,
    }

    impl<W: Write + core::fmt::Debug> core::fmt::Debug for AutoFinishEncoder<W> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("AutoFinishEncoder")
                .field("encoder", &self.encoder)
                .finish()
        }
    }

    impl<W: Write> AutoFinishEncoder<W> {
        /// Borrow the underlying writer.
        pub fn get_ref(&self) -> &W {
            self.encoder
                .as_ref()
                .expect("AutoFinishEncoder already finished")
                .get_ref()
        }

        /// Mutably borrow the underlying writer.
        pub fn get_mut(&mut self) -> &mut W {
            self.encoder
                .as_mut()
                .expect("AutoFinishEncoder already finished")
                .get_mut()
        }

        /// Explicitly finalize the frame and return the underlying writer (propagating any error).
        pub fn finish(mut self) -> io::Result<W> {
            self.encoder
                .take()
                .expect("AutoFinishEncoder already finished")
                .finish()
        }
    }

    impl<W: Write> Write for AutoFinishEncoder<W> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.encoder
                .as_mut()
                .expect("AutoFinishEncoder already finished")
                .write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.encoder
                .as_mut()
                .expect("AutoFinishEncoder already finished")
                .flush()
        }
    }

    impl<W: Write> Drop for AutoFinishEncoder<W> {
        fn drop(&mut self) {
            if let Some(encoder) = self.encoder.take() {
                let _ = encoder.finish();
            }
        }
    }

    /// Streaming Zstandard decoder implementing [`std::io::Read`].
    ///
    /// Supports single frames, concatenated frames, skippable frames, dictionaries,
    /// incremental checksum verification, and configurable window/output limits.
    ///
    /// # Example
    ///
    /// ```rust
    /// use std::io::Read;
    /// use zstd_rs::{Decoder, compress};
    ///
    /// let compressed = compress(b"hello from Decoder<R>!", 3).unwrap();
    /// let mut decoder = Decoder::new(&compressed[..]);
    /// let mut out = String::new();
    /// decoder.read_to_string(&mut out).unwrap();
    /// assert_eq!(out, "hello from Decoder<R>!");
    /// ```
    pub struct Decoder<R> {
        reader: R,
        stream: StreamDecoder,
        in_buf: Vec<u8>,
        in_pos: usize,
        in_len: usize,
        eof_reached: bool,
    }

    impl<R: core::fmt::Debug> core::fmt::Debug for Decoder<R> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("Decoder")
                .field("reader", &self.reader)
                .field("stream", &self.stream)
                .field("eof_reached", &self.eof_reached)
                .finish_non_exhaustive()
        }
    }

    impl<R> Decoder<R> {
        /// Borrow the underlying reader.
        pub fn get_ref(&self) -> &R {
            &self.reader
        }

        /// Mutably borrow the underlying reader.
        pub fn get_mut(&mut self) -> &mut R {
            &mut self.reader
        }

        /// Consume this decoder and return the underlying reader.
        pub fn into_inner(self) -> R {
            self.reader
        }
    }

    impl<R: Read> Decoder<R> {
        /// Create a new streaming decoder reading compressed bytes from `reader` with default options.
        pub fn new(reader: R) -> Self {
            Self::with_options(reader, DecompressOptions::new())
        }

        /// Create a new streaming decoder reading compressed bytes from `reader` with [`DecompressOptions`].
        pub fn with_options(reader: R, options: DecompressOptions) -> Self {
            Self {
                reader,
                stream: StreamDecoder::with_options(options),
                in_buf: vec![0u8; IO_BUF_SIZE],
                in_pos: 0,
                in_len: 0,
                eof_reached: false,
            }
        }
    }

    impl<R: Read> Read for Decoder<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }

            loop {
                let prog = self
                    .stream
                    .decompress_chunk(&self.in_buf[self.in_pos..self.in_len], buf)?;
                self.in_pos += prog.bytes_read;
                if prog.bytes_written > 0 {
                    return Ok(prog.bytes_written);
                }

                if self.eof_reached {
                    return Ok(0);
                }

                self.in_pos = 0;
                self.in_len = 0;
                loop {
                    match self.reader.read(&mut self.in_buf) {
                        Ok(0) => {
                            self.stream.finish()?;
                            self.eof_reached = true;
                            return Ok(0);
                        }
                        Ok(n) => {
                            self.in_len = n;
                            break;
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }
}

#[cfg(feature = "std")]
pub use io_adapters::{AutoFinishEncoder, Decoder, Encoder};

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "std")]
    use crate::frame::write_skippable_frame;
    use alloc::format;

    #[test]
    fn test_stream_encoder_decoder_roundtrip_and_memory_bounds() {
        // Use small window_log over multi-window data to exercise multiple
        // compactions in both StreamEncoder and StreamDecoder.
        let (total_len, wlog, in_chunk) = if cfg!(miri) {
            (12 * 1024, 11, 1500)
        } else {
            (512 * 1024, 15, 10_000)
        };
        let mut data = Vec::with_capacity(total_len);
        for i in 0..(total_len / 64) {
            let line = format!(
                "record-{:05}: the quick brown fox jumps over the lazy dog!\n",
                i % 97
            );
            data.extend_from_slice(line.as_bytes());
        }

        let mut enc_opts = CompressOptions::new()
            .level(3)
            .window_log(wlog)
            .content_checksum(true);
        if cfg!(miri) {
            enc_opts = enc_opts.pledged_src_size(data.len() as u64);
        }
        let mut enc = StreamEncoder::with_options(enc_opts).unwrap();
        let mut compressed = Vec::new();
        let mut out_chunk = [0u8; 4096];

        let mut peak_enc_history = 0usize;
        for chunk in data.chunks(in_chunk) {
            let mut pos = 0;
            while pos < chunk.len() {
                let p = enc.compress_chunk(&chunk[pos..], &mut out_chunk).unwrap();
                pos += p.bytes_read;
                compressed.extend_from_slice(&out_chunk[..p.bytes_written]);
                peak_enc_history = peak_enc_history.max(enc.history_len());
            }
        }
        while !enc.is_finished() {
            let n = enc.finish(&mut out_chunk).unwrap();
            compressed.extend_from_slice(&out_chunk[..n]);
        }

        // Encoder history must remain strictly bounded to O(window_size), far below 512 KiB.
        assert!(
            peak_enc_history <= 3 * enc.window_size(),
            "encoder history grew too large: {peak_enc_history} vs window {}",
            enc.window_size()
        );

        let mut dec = StreamDecoder::new();
        let mut decompressed = Vec::new();
        let mut peak_dec_window = 0usize;
        for chunk in compressed.chunks(137) {
            let mut pos = 0;
            while pos < chunk.len() || dec.pending_output_len() > 0 {
                let p = dec.decompress_chunk(&chunk[pos..], &mut out_chunk).unwrap();
                pos += p.bytes_read;
                decompressed.extend_from_slice(&out_chunk[..p.bytes_written]);
                peak_dec_window = peak_dec_window.max(dec.window_buf_len());
                if p.bytes_read == 0 && p.bytes_written == 0 {
                    break;
                }
            }
        }
        dec.finish().unwrap();
        assert_eq!(decompressed, data);

        // Decoder sliding window must stay bounded around window_size + slack (~160 KiB),
        // strictly less than the full 512 KiB output! (Under Miri, input is scaled to 12 KiB
        // which is below the 128 KiB compaction slack.)
        if !cfg!(miri) {
            assert!(
                peak_dec_window < data.len(),
                "decoder window was not compacted: {peak_dec_window} vs total {}",
                data.len()
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "decodes 64 MiB")]
    fn test_large_window_compaction_is_linear_and_bounded() {
        const WINDOW: usize = 16 * 1024 * 1024;
        const BLOCKS: usize = 512;
        const TOTAL: usize = BLOCKS * MAX_BLOCK_SIZE;
        // 16 MiB window, then 64 MiB of output as RLE blocks.
        let mut frame = MAGIC.to_le_bytes().to_vec();
        frame.extend_from_slice(&[0, 14 << 3]);
        for i in 0..BLOCKS {
            let last = u32::from(i == BLOCKS - 1);
            let header = last | (1 << 1) | ((MAX_BLOCK_SIZE as u32) << 3);
            frame.extend_from_slice(&header.to_le_bytes()[..3]);
            frame.push(i as u8);
        }

        let mut dec = StreamDecoder::new();
        let mut out = alloc::vec![0u8; MAX_BLOCK_SIZE];
        let (mut pos, mut total, mut peak) = (0, 0, 0);
        while total < TOTAL {
            let p = dec.decompress_chunk(&frame[pos..], &mut out).unwrap();
            assert_eq!(p.bytes_written, MAX_BLOCK_SIZE);
            assert_eq!(out[0], (total / MAX_BLOCK_SIZE) as u8);
            pos += p.bytes_read;
            total += p.bytes_written;
            peak = peak.max(dec.window_buf.capacity());
        }
        dec.finish().unwrap();
        assert!(
            dec.compaction_bytes_moved <= 2 * TOTAL as u64,
            "moved {} bytes for {TOTAL} bytes of output",
            dec.compaction_bytes_moved
        );
        assert!(
            peak <= WINDOW / 2 * 3 + 2 * MAX_BLOCK_SIZE + 1024,
            "window buffer grew to {peak} bytes for a {WINDOW}-byte window"
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_auto_finish_encoder_drops_valid_frame() {
        let mut compressed = Vec::new();
        {
            let mut enc = Encoder::new(&mut compressed, 3).unwrap().auto_finish();
            enc.write_all(b"auto finished frame payload").unwrap();
        }
        assert_eq!(
            crate::decompress(&compressed).unwrap(),
            b"auto finished frame payload"
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_stream_decoder_skippable_and_concatenated() {
        let f1 = crate::compress(b"part one ", 1).unwrap();
        let f2 = crate::compress(b"part two", 5).unwrap();
        let mut wire = Vec::new();
        write_skippable_frame(b"meta-start", 0, &mut wire).unwrap();
        wire.extend_from_slice(&f1);
        write_skippable_frame(b"meta-mid", 15, &mut wire).unwrap();
        wire.extend_from_slice(&f2);

        let mut dec = Decoder::new(&wire[..]);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"part one part two");
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_pledged_src_size_validation() {
        // Exact match succeeds
        let opts = CompressOptions::new().level(3).pledged_src_size(5);
        let mut enc = Encoder::with_options(Vec::new(), opts).unwrap();
        enc.write_all(b"hello").unwrap();
        let compressed = enc.finish().unwrap();
        assert_eq!(crate::decompress(&compressed).unwrap(), b"hello");

        // Writing more than pledged fails immediately
        let opts = CompressOptions::new().level(3).pledged_src_size(4);
        let mut enc = Encoder::with_options(Vec::new(), opts).unwrap();
        assert!(enc.write_all(b"hello").is_err());

        // Finishing with fewer bytes than pledged fails on finish
        let opts = CompressOptions::new().level(3).pledged_src_size(10);
        let mut enc = Encoder::with_options(Vec::new(), opts).unwrap();
        enc.write_all(b"hello").unwrap();
        assert!(enc.finish().is_err());
    }

    #[cfg(feature = "std")]
    #[test]
    fn test_all_strategies_compact_cleanly() {
        // Exercise Fast (1), DFast (3), Greedy (5), Lazy (7), Lazy2 (10), BtLazy2 (13), BtOpt (16),
        // BtUltra2 (19, 22) with small window_log so compaction triggers across every strategy.
        let (total_len, wlog) = if cfg!(miri) {
            (6 * 1024, 11)
        } else {
            (96 * 1024, 14)
        };
        let data: Vec<u8> = b"alpha beta gamma delta epsilon zeta eta theta 0123456789\n"
            .iter()
            .copied()
            .cycle()
            .take(total_len)
            .collect();

        for level in [1, 3, 5, 7, 10, 13, 16, 19, 22] {
            let mut opts = CompressOptions::new().level(level).window_log(wlog);
            if cfg!(miri) {
                opts = opts.pledged_src_size(data.len() as u64);
            }
            let mut enc = Encoder::with_options(Vec::new(), opts).unwrap();
            enc.write_all(&data).unwrap();
            let compressed = enc.finish().unwrap();

            let mut dec = Decoder::new(&compressed[..]);
            let mut out = Vec::new();
            dec.read_to_end(&mut out).unwrap();
            assert_eq!(out, data, "streaming compaction failed at level {level}");
        }
    }
}
