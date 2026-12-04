//! zstd frame format: reading and writing the frame header, block loop, and checksum.
//!
//! Frame layout:
//! ```text
//! Magic (4 bytes) | Frame_Header | Block+ | [Checksum (4 bytes)]
//! ```
//!
//! # References
//! - <https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md#frame-concatenation>

use crate::decoder::sequences::DecoderFseTables;
use crate::decoder::{DecodeLimits, decode_block_with_dict_and_limits};
use crate::dict::Dictionary;
use crate::encoder::MatchConfig;
use crate::encoder::block::{BlockScratch, EncoderFseTables, encode_block_with_scratch};
use crate::encoder::lz77::{MatchFinder, validate_level};
use crate::error::{Result, ZstdError};
use crate::huffman::{HuffmanDecodeTable, HuffmanTable};
use crate::stream::{CompressOptions, DecompressOptions};
use crate::xxhash::xxhash32;
use alloc::vec::Vec;
#[cfg(feature = "std")]
use core::cell::RefCell;

/// Magic number identifying a zstd frame.
pub const MAGIC: u32 = 0xFD2F_B528;

/// Lowest magic number identifying an RFC 8878 §3.1.2 skippable frame (`0x184D2A50`).
pub const SKIPPABLE_MAGIC_START: u32 = 0x184D_2A50;

/// Highest magic number identifying an RFC 8878 §3.1.2 skippable frame (`0x184D2A5F`).
pub const SKIPPABLE_MAGIC_END: u32 = 0x184D_2A5F;

/// Append an RFC 8878 §3.1.2 skippable frame carrying `user_data` to `out`.
///
/// `variant` selects which of the 16 skippable magic numbers (`0..=15` -> `0x184D2A50..=0x184D2A5F`)
/// to emit.
pub fn write_skippable_frame(user_data: &[u8], variant: u8, out: &mut Vec<u8>) -> Result<()> {
    if variant > 15 {
        return Err(ZstdError::InvalidParameter(
            "skippable frame variant must be in 0..=15",
        ));
    }
    let frame_size =
        u32::try_from(user_data.len()).map_err(|_| ZstdError::SizeLimit(user_data.len() as u64))?;
    let magic = SKIPPABLE_MAGIC_START + variant as u32;
    out.reserve(8 + user_data.len());
    out.extend_from_slice(&magic.to_le_bytes());
    out.extend_from_slice(&frame_size.to_le_bytes());
    out.extend_from_slice(user_data);
    Ok(())
}

/// Default RFC 8878 maximum window log (`27` => 128 MiB).
pub const DEFAULT_MAX_WINDOW_LOG: u8 = 27;

/// Absolute RFC 8878 maximum window log (`31` => 2 GiB).
pub const MAX_WINDOW_LOG: u8 = 31;

/// Maximum block size (128 KiB).
pub(crate) const MAX_BLOCK_SIZE: usize = 128 * 1024;

/// Maximum ratio of initial pre-allocation to compressed input size for untrusted headers.
const MAX_INITIAL_PREALLOC_RATIO: u64 = 64;

/// Hard upper bound on initial upfront pre-allocation before decoding any blocks (64 MiB).
const MAX_INITIAL_PREALLOC_CAP: usize = 64 * 1024 * 1024;

/// Minimum initial pre-allocation floor for small non-empty frames (4 KiB).
const MIN_INITIAL_PREALLOC: usize = 4096;

/// Reusable zstd frame compressor that keeps match-finder tables and block scratch buffers allocated across calls.
pub struct Compressor {
    finder: Option<MatchFinder>,
    scratch: BlockScratch,
    dict_buf: Vec<u8>,
}

impl Compressor {
    /// Create a new reusable compressor with lazy table allocation.
    pub fn new() -> Self {
        Self {
            finder: None,
            scratch: BlockScratch::new(),
            dict_buf: Vec::new(),
        }
    }

    /// Compress `input` into a new `Vec<u8>` at `level` (`-5..=-1` or `1..=22`).
    pub fn compress(&mut self, input: &[u8], level: i32) -> Result<Vec<u8>> {
        validate_level(level)?;
        let cfg = MatchConfig::for_level(level);
        self.compress_with_config(input, &cfg, true)
    }

    /// Compress `input` at `level` (`-5..=-1` or `1..=22`), writing the zstd frame into `out` (cleared first).
    pub fn compress_into(&mut self, input: &[u8], level: i32, out: &mut Vec<u8>) -> Result<()> {
        validate_level(level)?;
        let cfg = MatchConfig::for_level(level);
        out.clear();
        self.compress_with_config_and_dict_into(input, &cfg, true, None, out)
    }

    /// Compress `input` at `level` (`-5..=-1` or `1..=22`) using a pre-parsed [`Dictionary`].
    pub fn compress_with_dict(
        &mut self,
        input: &[u8],
        level: i32,
        dict: &Dictionary,
    ) -> Result<Vec<u8>> {
        validate_level(level)?;
        let cfg = MatchConfig::for_level(level);
        self.compress_with_config_and_dict(input, &cfg, true, dict)
    }

    /// Compress `input` at `level` (`-5..=-1` or `1..=22`) using a pre-parsed [`Dictionary`], writing into `out` (cleared first).
    pub fn compress_with_dict_into(
        &mut self,
        input: &[u8],
        level: i32,
        dict: &Dictionary,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        validate_level(level)?;
        let cfg = MatchConfig::for_level(level);
        out.clear();
        self.compress_with_config_and_dict_into(input, &cfg, true, Some(dict), out)
    }

    /// Compress using an explicit `MatchConfig`, reusing this compressor's match-finder buffers.
    pub(crate) fn compress_with_config(
        &mut self,
        input: &[u8],
        cfg: &MatchConfig,
        content_checksum: bool,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() / 2 + 64);
        self.compress_with_config_and_dict_into(input, cfg, content_checksum, None, &mut out)?;
        Ok(out)
    }

    /// Compress using an explicit `MatchConfig` and a pre-parsed [`Dictionary`].
    pub(crate) fn compress_with_config_and_dict(
        &mut self,
        input: &[u8],
        cfg: &MatchConfig,
        content_checksum: bool,
        dict: &Dictionary,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() / 2 + 64);
        self.compress_with_config_and_dict_into(
            input,
            cfg,
            content_checksum,
            Some(dict),
            &mut out,
        )?;
        Ok(out)
    }

    /// Compress `input` using [`CompressOptions`], reusing this compressor's buffers.
    pub fn compress_with_options(
        &mut self,
        input: &[u8],
        options: &CompressOptions,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() / 2 + 64);
        self.compress_with_options_into(input, options, &mut out)?;
        Ok(out)
    }

    /// Compress `input` using [`CompressOptions`] into `out` (cleared first).
    pub fn compress_with_options_into(
        &mut self,
        input: &[u8],
        options: &CompressOptions,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if let Some(pledged) = options.get_pledged_src_size()
            && pledged != input.len() as u64
        {
            return Err(ZstdError::InvalidParameter(
                "input size does not match pledged source size",
            ));
        }
        let cfg = options.resolve_config()?;
        let ldm = options.has_long_distance_matching();
        out.clear();

        #[cfg(feature = "std")]
        {
            let workers = options.resolve_workers();
            if workers > 1 {
                let plan = JobPlan::new(&cfg, ldm, Some(input.len()), workers);
                if input.len() > plan.job_size {
                    return compress_parallel(
                        input,
                        plan,
                        workers,
                        &cfg,
                        options.has_content_checksum(),
                        options.get_dictionary(),
                        options.get_window_log().is_some(),
                        ldm,
                        out,
                    );
                }
            }
        }

        self.compress_with_config_and_dict_inner(
            input,
            &cfg,
            options.has_content_checksum(),
            options.get_dictionary(),
            options.get_window_log().is_some(),
            ldm,
            out,
        )
    }

    fn compress_with_config_and_dict_into(
        &mut self,
        input: &[u8],
        cfg: &MatchConfig,
        content_checksum: bool,
        dict: Option<&Dictionary>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.compress_with_config_and_dict_inner(
            input,
            cfg,
            content_checksum,
            dict,
            false,
            false,
            out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compress_with_config_and_dict_inner(
        &mut self,
        input: &[u8],
        cfg: &MatchConfig,
        content_checksum: bool,
        dict: Option<&Dictionary>,
        explicit_window_log: bool,
        ldm: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        out.reserve(input.len() / 2 + 64);
        let frame = FrameSetup::new(cfg, dict, explicit_window_log);
        write_frame_header(
            out,
            Some(input.len() as u64),
            content_checksum,
            frame.dict_id,
            frame.cfg.window_log,
        );

        // `encode_blocks` borrows `self` mutably, so take the reusable join buffer out meanwhile.
        let mut joined = core::mem::take(&mut self.dict_buf);
        let (full_data, data_start): (&[u8], usize) = if frame.dict_prefix.is_empty() {
            (input, 0)
        } else {
            joined.clear();
            let total_len = frame
                .dict_prefix
                .len()
                .checked_add(input.len())
                .ok_or(ZstdError::SizeLimit(u64::MAX))?;
            joined.reserve(total_len);
            joined.extend_from_slice(frame.dict_prefix);
            joined.extend_from_slice(input);
            (&joined, frame.dict_prefix.len())
        };

        let mut state = BlockState::initial(dict);
        let result = self.encode_blocks(
            full_data,
            data_start,
            &frame.cfg,
            ldm,
            usize::MAX,
            &mut state,
            true,
            out,
        );
        self.dict_buf = joined;
        result?;

        // Content checksum (always computed over original input, never dictionary bytes)
        if content_checksum {
            out.extend_from_slice(&xxhash32(input, 0).to_le_bytes());
        }
        Ok(())
    }

    /// Append `full_data[data_start..]` to `out` as zstd blocks of a frame whose header is
    /// already written. `full_data[..data_start]` is earlier frame content (or dictionary) that
    /// the decoder holds, at most a window of it.
    ///
    /// Up to `match_history` bytes of that history go into the regular match tables, and the
    /// whole window into the long-distance table. `state` is the decoder's state before the
    /// first block, or a safe stand-in for it (see [`BlockState::unknown`]), and is left as it is
    /// after the last block. With `last`, the last block is marked as the end of the frame, and
    /// empty input gives one empty last block.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_blocks(
        &mut self,
        full_data: &[u8],
        data_start: usize,
        cfg: &MatchConfig,
        ldm: bool,
        match_history: usize,
        state: &mut BlockState,
        last: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        #[cfg(test)]
        if full_data[data_start..].starts_with(tests::PANIC_MARKER) {
            panic!("injected encoder panic");
        }
        if data_start == full_data.len() {
            if last {
                // last=1, type=0 (raw), size=0
                out.extend_from_slice(&1u32.to_le_bytes()[..3]);
            }
            return Ok(());
        }
        let window_size = 1usize << cfg.window_log;
        let block_max_size = window_size.min(MAX_BLOCK_SIZE);

        // Reuse or allocate frame-scoped MatchFinder (clamping table sizes for small inputs).
        let finder = match &mut self.finder {
            Some(f) => {
                f.reset_for_size(cfg, full_data.len());
                f
            }
            None => {
                let f = MatchFinder::new_for_size(cfg, full_data.len());
                self.finder.insert(f)
            }
        };
        if ldm {
            finder.set_ldm(true, full_data.len());
        }
        if data_start > 0 {
            finder.load_prefix(full_data, data_start, match_history);
        }

        // Rebase slice & shift match-finder u32 positions well before u32::MAX (4 GiB)
        // so single-shot compression on >= 4 GiB slices never wraps u32 table indices.
        const REBASE_THRESHOLD: usize = (1usize << 31) + (1usize << 28);

        let mut full_data = full_data;
        let mut pos = data_start;
        while pos < full_data.len() {
            if pos >= REBASE_THRESHOLD {
                let keep = window_size.min(pos);
                let shift = pos - keep;
                if shift > 0 {
                    full_data = &full_data[shift..];
                    pos -= shift;
                    finder.shift_positions(shift);
                }
            }
            let block_end = (pos + block_max_size).min(full_data.len());
            let block_data = &full_data[pos..block_end];
            let is_last = last && block_end == full_data.len();

            let repeated_byte = repeated_byte(block_data);
            let meta = if repeated_byte.is_none() {
                Some(encode_block_with_scratch(
                    full_data,
                    pos,
                    block_end,
                    finder,
                    state.repeat_offsets,
                    true,
                    &state.fse,
                    state.huff.as_ref(),
                    &mut self.scratch,
                )?)
            } else {
                None
            };

            let use_rle = repeated_byte.is_some();
            let use_compressed =
                !use_rle && meta.is_some() && self.scratch.payload().len() < block_data.len();
            let block_type = if use_rle {
                1
            } else if use_compressed {
                2
            } else {
                0
            };
            let block_size = if use_compressed {
                self.scratch.payload().len()
            } else {
                block_data.len()
            };
            let header_val: u32 =
                (is_last as u32) | ((block_type as u32) << 1) | ((block_size as u32) << 3);
            out.extend_from_slice(&header_val.to_le_bytes()[..3]);
            if let Some(byte) = repeated_byte {
                out.push(byte);
            } else if use_compressed {
                let meta = meta.unwrap();
                out.extend_from_slice(self.scratch.payload());
                state.repeat_offsets = meta.repeat_offsets;
                if let Some(next_fse) = meta.fse_tables {
                    state.fse = next_fse;
                }
                if let Some(new_huff) = meta.huff_table {
                    state.huff = Some(new_huff);
                }
            } else {
                out.extend_from_slice(block_data);
            }

            pos = block_end;
        }
        Ok(())
    }
}

/// Encoder state carried from one block of a frame to the next.
#[derive(Clone)]
pub(crate) struct BlockState {
    /// Repeat offsets; `usize::MAX` marks one the encoder does not know.
    pub(crate) repeat_offsets: [usize; 3],
    pub(crate) fse: EncoderFseTables,
    pub(crate) huff: Option<HuffmanTable>,
}

impl BlockState {
    /// The decoder's state at the start of a frame, taken from the dictionary if it has one.
    pub(crate) fn initial(dict: Option<&Dictionary>) -> Self {
        match dict.and_then(Dictionary::entropy) {
            Some(ent) => Self {
                repeat_offsets: ent.repeat_offsets,
                fse: ent.fse_encode.clone(),
                huff: Some(ent.huff_encode.clone()),
            },
            None => Self {
                repeat_offsets: [1, 4, 8],
                fse: EncoderFseTables::default(),
                huff: None,
            },
        }
    }

    /// A state for blocks encoded without the blocks before them, as parallel jobs are.
    ///
    /// The encoder then uses no repeat offset and no entropy table from earlier blocks. Each
    /// repeat offset it tracks stays either equal to the decoder's or unknown, so the offsets
    /// it does use always mean the same to the decoder.
    #[cfg(feature = "std")]
    pub(crate) fn unknown() -> Self {
        Self {
            repeat_offsets: [usize::MAX; 3],
            fse: EncoderFseTables::default(),
            huff: None,
        }
    }
}

/// Frame parameters that depend on the dictionary.
struct FrameSetup<'a> {
    cfg: MatchConfig,
    dict_id: u32,
    /// The dictionary content within the window, which every frame starts with as history.
    dict_prefix: &'a [u8],
}

impl<'a> FrameSetup<'a> {
    fn new(cfg: &MatchConfig, dict: Option<&'a Dictionary>, explicit_window_log: bool) -> Self {
        let dict_content = dict.map_or(&[][..], Dictionary::content);
        // Ensure window_log covers dictionary prefix content (up to DEFAULT_MAX_WINDOW_LOG)
        // when window_log was not explicitly overridden by the caller.
        let mut cfg = cfg.clone();
        if !explicit_window_log
            && !dict_content.is_empty()
            && dict_content.len() > (1usize << cfg.window_log)
        {
            let needed = dict_content.len().saturating_sub(1).ilog2() as usize + 1;
            cfg.window_log = needed
                .max(cfg.window_log)
                .min(DEFAULT_MAX_WINDOW_LOG as usize);
        }
        let window_size = 1usize << cfg.window_log;
        let dict_prefix = &dict_content[dict_content.len().saturating_sub(window_size)..];
        Self {
            cfg,
            dict_id: dict.map_or(0, Dictionary::id),
            dict_prefix,
        }
    }
}

/// Append a frame header (RFC 8878 §3.1.1.1). Frames are never single-segment, so the window
/// descriptor is always present.
pub(crate) fn write_frame_header(
    out: &mut Vec<u8>,
    content_size: Option<u64>,
    content_checksum: bool,
    dict_id: u32,
    window_log: usize,
) {
    out.extend_from_slice(&MAGIC.to_le_bytes());
    let fcs_flag: u8 = match content_size {
        None => 0,
        Some(size) if size <= u32::MAX as u64 => 2,
        Some(_) => 3,
    };
    let dict_id_flag: u8 = if dict_id == 0 {
        0
    } else if dict_id <= u8::MAX as u32 {
        1
    } else if dict_id <= u16::MAX as u32 {
        2
    } else {
        3
    };
    out.push((fcs_flag << 6) | (u8::from(content_checksum) << 2) | dict_id_flag);
    out.push(((window_log - 10) as u8) << 3);
    match dict_id_flag {
        0 => {}
        1 => out.push(dict_id as u8),
        2 => out.extend_from_slice(&(dict_id as u16).to_le_bytes()),
        _ => out.extend_from_slice(&dict_id.to_le_bytes()),
    }
    match content_size {
        Some(size) if fcs_flag == 2 => out.extend_from_slice(&(size as u32).to_le_bytes()),
        Some(size) => out.extend_from_slice(&size.to_le_bytes()),
        None => {}
    }
}

impl Default for Compressor {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for Compressor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Compressor")
            .field("initialized", &self.finder.is_some())
            .finish_non_exhaustive()
    }
}

/// Reusable zstd frame decompressor with configurable RFC 8878 resource limits.
pub struct Decompressor {
    fse_tables: DecoderFseTables,
    prev_huff: Option<HuffmanDecodeTable>,
    lit_scratch: Vec<u8>,
    /// `None` until a limit is set explicitly, which means `DEFAULT_MAX_WINDOW_LOG`.
    max_window_log: Option<u8>,
    max_output_size: Option<u64>,
}

impl Default for Decompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for Decompressor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Decompressor")
            .field("max_window_log", &self.max_window_log())
            .field("max_output_size", &self.max_output_size)
            .finish_non_exhaustive()
    }
}

impl Decompressor {
    /// Create a new reusable decompressor with RFC 8878 default limits
    /// (`max_window_log = 27` / 128 MiB, no explicit total output cap).
    pub fn new() -> Self {
        Self {
            fse_tables: DecoderFseTables::default(),
            prev_huff: None,
            lit_scratch: Vec::new(),
            max_window_log: None,
            max_output_size: None,
        }
    }

    /// Configure the maximum permitted window log (clamped to `10..=31`).
    pub fn with_max_window_log(mut self, max_window_log: u8) -> Self {
        self.set_max_window_log(max_window_log);
        self
    }

    /// Update the maximum permitted window log (clamped to `10..=31`).
    pub fn set_max_window_log(&mut self, max_window_log: u8) {
        self.max_window_log = Some(max_window_log.clamp(10, MAX_WINDOW_LOG));
    }

    /// Return the configured maximum permitted window log.
    pub fn max_window_log(&self) -> u8 {
        self.max_window_log.unwrap_or(DEFAULT_MAX_WINDOW_LOG)
    }

    /// Configure a maximum permitted decompressed output size in bytes.
    pub fn with_max_output_size(mut self, max_output_size: usize) -> Self {
        self.max_output_size = Some(max_output_size as u64);
        self
    }

    /// Update the maximum permitted decompressed output size (`None` = unlimited).
    pub fn set_max_output_size(&mut self, max_output_size: Option<usize>) {
        self.max_output_size = max_output_size.map(|n| n as u64);
    }

    /// Return the configured maximum decompressed output size, if any.
    pub fn max_output_size(&self) -> Option<usize> {
        self.max_output_size
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
    }

    /// Decompress a zstd stream (single or concatenated frames, with optional skippable frames)
    /// into a newly allocated `Vec<u8>`.
    pub fn decompress(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        self.decompress_into(input, &mut output)?;
        Ok(output)
    }

    /// Decompress a zstd stream into `output` (cleared first, preserving its heap allocation).
    pub fn decompress_into(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<()> {
        output.clear();
        let max_window_log = self.max_window_log();
        decompress_stream_into(
            input,
            None,
            &mut self.fse_tables,
            &mut self.prev_huff,
            &mut self.lit_scratch,
            max_window_log,
            self.max_output_size,
            output,
        )
    }

    /// Decompress a zstd stream using a pre-parsed [`Dictionary`] into a newly allocated `Vec<u8>`.
    pub fn decompress_with_dict(&mut self, input: &[u8], dict: &Dictionary) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        self.decompress_with_dict_into(input, dict, &mut output)?;
        Ok(output)
    }

    /// Decompress a zstd stream using a pre-parsed [`Dictionary`] into `output` (cleared first).
    pub fn decompress_with_dict_into(
        &mut self,
        input: &[u8],
        dict: &Dictionary,
        output: &mut Vec<u8>,
    ) -> Result<()> {
        output.clear();
        let max_window_log = self.max_window_log();
        decompress_stream_into(
            input,
            Some(dict),
            &mut self.fse_tables,
            &mut self.prev_huff,
            &mut self.lit_scratch,
            max_window_log,
            self.max_output_size,
            output,
        )
    }

    /// Decompress a zstd stream using [`DecompressOptions`] into a newly allocated `Vec<u8>`.
    ///
    /// Limits set on this decompressor still apply: when a limit is set in both places, the
    /// stricter one wins.
    pub fn decompress_with_options(
        &mut self,
        input: &[u8],
        options: &DecompressOptions,
    ) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        self.decompress_with_options_into(input, options, &mut output)?;
        Ok(output)
    }

    /// Decompress a zstd stream using [`DecompressOptions`] into `output` (cleared first).
    ///
    /// Limits set on this decompressor still apply: when a limit is set in both places, the
    /// stricter one wins.
    pub fn decompress_with_options_into(
        &mut self,
        input: &[u8],
        options: &DecompressOptions,
        output: &mut Vec<u8>,
    ) -> Result<()> {
        output.clear();
        let max_window_log = self
            .max_window_log
            .unwrap_or(MAX_WINDOW_LOG)
            .min(options.get_max_window_log());
        let option_limit = options.get_max_output_size().map(|n| n as u64);
        let max_output_size = match (self.max_output_size, option_limit) {
            (Some(own), Some(option)) => Some(own.min(option)),
            (own, option) => own.or(option),
        };
        decompress_stream_into(
            input,
            options.get_dictionary(),
            &mut self.fse_tables,
            &mut self.prev_huff,
            &mut self.lit_scratch,
            max_window_log,
            max_output_size,
            output,
        )
    }
}

#[cfg(feature = "std")]
thread_local! {
    static TLS_COMPRESSOR: RefCell<Compressor> = RefCell::new(Compressor::new());
    static TLS_DECOMPRESSOR: RefCell<Decompressor> = RefCell::new(Decompressor::new());
}

/// Run `f` on the thread-local context, or on a fresh one when the thread-local is already in use
/// or has been destroyed (when called from another thread-local's destructor).
#[cfg(feature = "std")]
fn with_tls_or_new<T: Default, R>(
    key: &'static std::thread::LocalKey<RefCell<T>>,
    f: impl FnOnce(&mut T) -> R,
) -> R {
    let mut f = Some(f);
    let reused = key.try_with(|cell| {
        let mut context = cell.try_borrow_mut().ok()?;
        f.take().map(|f| f(&mut context))
    });
    match reused {
        Ok(Some(result)) => result,
        _ => {
            let f = f.take().expect("`f` runs at most once");
            f(&mut T::default())
        }
    }
}

fn with_compressor<R>(f: impl FnOnce(&mut Compressor) -> R) -> R {
    #[cfg(feature = "std")]
    {
        with_tls_or_new(&TLS_COMPRESSOR, f)
    }
    #[cfg(not(feature = "std"))]
    {
        f(&mut Compressor::new())
    }
}

fn with_decompressor<R>(f: impl FnOnce(&mut Decompressor) -> R) -> R {
    #[cfg(feature = "std")]
    {
        with_tls_or_new(&TLS_DECOMPRESSOR, f)
    }
    #[cfg(not(feature = "std"))]
    {
        f(&mut Decompressor::new())
    }
}

/// How input is split into jobs that compress in parallel as blocks of one frame.
#[cfg(feature = "std")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct JobPlan {
    /// Input bytes per job.
    pub(crate) job_size: usize,
    /// History before each job's start loaded into its regular match tables. Long-distance
    /// matching always loads the whole window.
    pub(crate) overlap: usize,
}

#[cfg(feature = "std")]
impl JobPlan {
    /// Plan jobs for `input_len` bytes, or for a stream when `input_len` is `None`.
    pub(crate) fn new(
        cfg: &MatchConfig,
        ldm: bool,
        input_len: Option<usize>,
        workers: usize,
    ) -> Self {
        use crate::encoder::lz77::Strategy;
        let window = 1usize << cfg.window_log;
        // As in the C library (`ZSTDMT_overlapLog_default`): stronger strategies gain more from
        // history and cost more per byte, so they get more of the window.
        let overlap_shift = match cfg.strategy {
            Strategy::BtUltra2 => 0,
            Strategy::BtUltra | Strategy::BtOpt => 1,
            Strategy::BtLazy2 | Strategy::Lazy2 => 2,
            _ => 3,
        };
        let overlap = window >> overlap_shift;
        // Loading history costs about as much as compressing it, so jobs are at least four
        // times as long as the history they load, which keeps the cost under a quarter. At the
        // strongest levels that gives the C library's default of four windows per job.
        // Long-distance matching loads a whole window per job.
        let min_job = if ldm {
            window.max(8 * 1024 * 1024)
        } else {
            overlap.saturating_mul(4).max(256 * 1024)
        };
        let max_job = (1usize << cfg.window_log.min(22))
            .clamp(512 * 1024, 2 * 1024 * 1024)
            .max(min_job);
        let job_size = match input_len {
            Some(len) => len
                .div_ceil(workers.saturating_mul(2))
                .clamp(min_job, max_job),
            None => max_job.min(min_job.max(1024 * 1024)),
        };
        Self { job_size, overlap }
    }
}

/// Encode `data[start..]` as blocks of a frame whose header is already written, in parallel
/// jobs of `plan.job_size` bytes, appending them to `out` in order.
///
/// The decoder's history is `dict_prefix` followed by `data[..start]`. The first job continues
/// from `state`; later jobs start from [`BlockState::unknown`] and with fresh entropy tables, and
/// get the history before them as a prefix, so matches cross job boundaries. On return `state`
/// is the last job's, which is again safe to continue from. With `last`, the final block ends the
/// frame.
///
/// Jobs run in bounded waves, so memory is `O(workers * (sizeof(Compressor) + job_size))` on top
/// of the input.
#[cfg(feature = "std")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_blocks_parallel(
    dict_prefix: &[u8],
    data: &[u8],
    start: usize,
    plan: JobPlan,
    workers: usize,
    cfg: &MatchConfig,
    ldm: bool,
    state: &mut BlockState,
    last: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    use core::sync::atomic::{AtomicUsize, Ordering};

    let window = 1usize << cfg.window_log;
    let job_size = plan.job_size.max(1);
    let jobs: Vec<(usize, usize)> = (start..data.len())
        .step_by(job_size)
        .map(|a| (a, data.len().min(a + job_size)))
        .collect();
    if jobs.len() <= 1 || workers <= 1 {
        let mut comp = Compressor::new();
        return encode_job(
            &mut comp,
            dict_prefix,
            data,
            (start, data.len()),
            window,
            cfg,
            ldm,
            state,
            last,
            out,
        );
    }

    let num_threads = workers.clamp(1, crate::stream::MAX_WORKERS).min(jobs.len());
    // Bounded waves keep at most O(workers * job_size) of compressed output in flight.
    let wave_size = num_threads.saturating_mul(2).max(2);
    let first_state = core::mem::replace(state, BlockState::unknown());

    for (wave_index, wave) in jobs.chunks(wave_size).enumerate() {
        let wave_start = wave_index * wave_size;
        let next_idx = AtomicUsize::new(0);
        let thread_count = num_threads.min(wave.len());
        type JobBatch = Vec<(usize, Vec<u8>, BlockState)>;

        let run_worker = || -> Result<JobBatch> {
            let mut comp = Compressor::new();
            let mut local = Vec::new();
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= wave.len() {
                    break;
                }
                let job = wave_start + idx;
                let range = wave[idx];
                let mut job_state = if job == 0 {
                    first_state.clone()
                } else {
                    BlockState::unknown()
                };
                let history = if job == 0 { window } else { plan.overlap };
                let mut buf = Vec::with_capacity((range.1 - range.0) / 2 + 64);
                encode_job(
                    &mut comp,
                    dict_prefix,
                    data,
                    range,
                    history,
                    cfg,
                    ldm,
                    &mut job_state,
                    last && job + 1 == jobs.len(),
                    &mut buf,
                )?;
                local.push((idx, buf, job_state));
            }
            Ok(local)
        };

        let wave_results: Vec<Result<JobBatch>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(thread_count.saturating_sub(1));
            for _ in 1..thread_count {
                match std::thread::Builder::new().spawn_scoped(s, run_worker) {
                    Ok(h) => handles.push(h),
                    Err(_) => break,
                }
            }
            let mut results = Vec::with_capacity(handles.len() + 1);
            results.push(run_worker());
            for h in handles {
                // An encoder panic is a bug. Re-raise it unchanged, as single-threaded
                // compression would, instead of replacing its message.
                results.push(
                    h.join()
                        .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
                );
            }
            results
        });

        let mut ordered: Vec<Option<(Vec<u8>, BlockState)>> =
            (0..wave.len()).map(|_| None).collect();
        for res in wave_results {
            for (idx, buf, job_state) in res? {
                ordered[idx] = Some((buf, job_state));
            }
        }
        for (buf, job_state) in ordered.into_iter().flatten() {
            out.extend_from_slice(&buf);
            *state = job_state;
        }
    }

    Ok(())
}

/// Encode `data[range.0..range.1]` with up to `history` bytes before it as match history,
/// taken from `dict_prefix` followed by `data`. Long-distance matching gets a whole window.
#[cfg(feature = "std")]
#[allow(clippy::too_many_arguments)]
fn encode_job(
    comp: &mut Compressor,
    dict_prefix: &[u8],
    data: &[u8],
    range: (usize, usize),
    history: usize,
    cfg: &MatchConfig,
    ldm: bool,
    state: &mut BlockState,
    last: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let window = 1usize << cfg.window_log;
    let (a, b) = range;
    let wanted = if ldm { window } else { history.min(window) };
    let available = dict_prefix.len() + a;
    let prefix = wanted.min(available);
    if prefix <= a {
        return comp.encode_blocks(
            &data[a - prefix..b],
            prefix,
            cfg,
            ldm,
            history,
            state,
            last,
            out,
        );
    }
    // The history reaches into the dictionary: join the two.
    let from_dict = prefix - a;
    let mut joined = Vec::with_capacity(from_dict + b);
    joined.extend_from_slice(&dict_prefix[dict_prefix.len() - from_dict..]);
    joined.extend_from_slice(&data[..b]);
    comp.encode_blocks(&joined, prefix, cfg, ldm, history, state, last, out)
}

/// Compress `input` as one zstd frame whose blocks are encoded by `workers` threads in parallel.
#[cfg(feature = "std")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn compress_parallel(
    input: &[u8],
    plan: JobPlan,
    workers: usize,
    cfg: &MatchConfig,
    content_checksum: bool,
    dict: Option<&Dictionary>,
    explicit_window_log: bool,
    ldm: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    out.reserve(input.len() / 2 + 64);
    let frame = FrameSetup::new(cfg, dict, explicit_window_log);
    write_frame_header(
        out,
        Some(input.len() as u64),
        content_checksum,
        frame.dict_id,
        frame.cfg.window_log,
    );
    let mut state = BlockState::initial(dict);
    encode_blocks_parallel(
        frame.dict_prefix,
        input,
        0,
        plan,
        workers,
        &frame.cfg,
        ldm,
        &mut state,
        true,
        out,
    )?;
    if content_checksum {
        out.extend_from_slice(&xxhash32(input, 0).to_le_bytes());
    }
    Ok(())
}

/// Compress `input` into a zstd frame using the given compression level (`-5..=-1` or `1..=22`).
///
/// Reuses a thread-local [`Compressor`] context when the `std` feature is enabled.
pub fn compress(input: &[u8], level: i32) -> Result<Vec<u8>> {
    validate_level(level)?;
    let cfg = MatchConfig::for_level(level);
    compress_with_config(input, &cfg, true)
}

/// Compress `input` into a zstd frame using the given compression level (`-5..=-1` or `1..=22`) and [`Dictionary`].
pub fn compress_with_dict(input: &[u8], level: i32, dict: &Dictionary) -> Result<Vec<u8>> {
    validate_level(level)?;
    let cfg = MatchConfig::for_level(level);
    with_compressor(|comp| comp.compress_with_config_and_dict(input, &cfg, true, dict))
}

/// Compress using an explicit `MatchConfig`, optionally including a content checksum.
pub(crate) fn compress_with_config(
    input: &[u8],
    cfg: &MatchConfig,
    content_checksum: bool,
) -> Result<Vec<u8>> {
    with_compressor(|comp| comp.compress_with_config(input, cfg, content_checksum))
}

pub(crate) fn repeated_byte(data: &[u8]) -> Option<u8> {
    let (&first, rest) = data.split_first()?;
    let repeated_word = u64::from_ne_bytes([first; 8]);
    let (chunks, remainder) = rest.as_chunks::<8>();
    for chunk in chunks {
        if u64::from_ne_bytes(*chunk) != repeated_word {
            return None;
        }
    }

    if remainder.iter().all(|&byte| byte == first) {
        Some(first)
    } else {
        None
    }
}

/// Decompress a zstd stream from `input` using default RFC 8878 resource limits.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>> {
    with_decompressor(|decomp| {
        decomp.set_max_window_log(DEFAULT_MAX_WINDOW_LOG);
        decomp.set_max_output_size(None);
        decomp.decompress(input)
    })
}

/// Decompress a zstd stream from `input`, rejecting outputs larger than `max_output_size`.
pub fn decompress_with_limit(input: &[u8], max_output_size: usize) -> Result<Vec<u8>> {
    with_decompressor(|decomp| {
        decomp.set_max_window_log(DEFAULT_MAX_WINDOW_LOG);
        decomp.set_max_output_size(Some(max_output_size));
        let res = decomp.decompress(input);
        decomp.set_max_output_size(None);
        res
    })
}

/// Decompress a zstd stream from `input` using a pre-parsed [`Dictionary`].
pub fn decompress_with_dict(input: &[u8], dict: &Dictionary) -> Result<Vec<u8>> {
    with_decompressor(|decomp| {
        decomp.set_max_window_log(DEFAULT_MAX_WINDOW_LOG);
        decomp.set_max_output_size(None);
        decomp.decompress_with_dict(input, dict)
    })
}

/// Decompress a zstd stream from `input` using a pre-parsed [`Dictionary`] and a cumulative
/// `max_output_size` limit.
pub fn decompress_with_dict_and_limit(
    input: &[u8],
    dict: &Dictionary,
    max_output_size: usize,
) -> Result<Vec<u8>> {
    with_decompressor(|decomp| {
        decomp.set_max_window_log(DEFAULT_MAX_WINDOW_LOG);
        decomp.set_max_output_size(Some(max_output_size));
        let res = decomp.decompress_with_dict(input, dict);
        decomp.set_max_output_size(None);
        res
    })
}

/// Decode an RFC 8878 §3.1.1.1.2 `Window_Descriptor` byte into a window size in bytes.
#[inline]
pub(crate) fn decode_window_descriptor(wd: u8) -> u64 {
    let exponent = (wd >> 3) as u32;
    let mantissa = (wd & 0x7) as u64;
    let window_base = 1u64 << (10 + exponent);
    window_base + (window_base >> 3) * mantissa
}

#[allow(clippy::too_many_arguments)]
fn decompress_stream_into(
    input: &[u8],
    dict: Option<&Dictionary>,
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    max_window_log: u8,
    max_output_size: Option<u64>,
    output: &mut Vec<u8>,
) -> Result<()> {
    if input.is_empty() {
        return Err(ZstdError::UnexpectedEof);
    }

    let mut pos = 0usize;
    while pos < input.len() {
        if input.len() - pos < 4 {
            return Err(ZstdError::UnexpectedEof);
        }
        let magic = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
        if (SKIPPABLE_MAGIC_START..=SKIPPABLE_MAGIC_END).contains(&magic) {
            if input.len() - pos < 8 {
                return Err(ZstdError::UnexpectedEof);
            }
            let frame_size =
                u32::from_le_bytes(input[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let payload_end = pos
                .checked_add(8)
                .and_then(|v| v.checked_add(frame_size))
                .ok_or(ZstdError::UnexpectedEof)?;
            if payload_end > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            pos = payload_end;
            continue;
        }
        if magic != MAGIC {
            return Err(ZstdError::InvalidMagic(magic));
        }

        let consumed = decode_single_frame_into(
            &input[pos..],
            dict,
            fse_tables,
            prev_huff,
            lit_scratch,
            max_window_log,
            max_output_size,
            output,
        )?;
        pos += consumed;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_single_frame_into(
    input: &[u8],
    dict: Option<&Dictionary>,
    fse_tables: &mut DecoderFseTables,
    prev_huff: &mut Option<HuffmanDecodeTable>,
    lit_scratch: &mut Vec<u8>,
    max_window_log: u8,
    max_output_size: Option<u64>,
    output: &mut Vec<u8>,
) -> Result<usize> {
    let frame_start_out = output.len();

    // Reset per-frame entropy and repeat-offset state cleanly (seeding from formatted dict if any).
    let mut repeat_offsets = if let Some(ent) = dict.and_then(Dictionary::entropy) {
        *fse_tables = ent.fse_decode.clone();
        *prev_huff = Some(ent.huff_decode.clone());
        ent.repeat_offsets
    } else {
        *fse_tables = DecoderFseTables::default();
        *prev_huff = None;
        [1usize, 4, 8]
    };

    // Magic already verified by caller (`input.len() >= 4` and `magic == MAGIC`).
    let mut pos = 4usize;

    // Frame Header Descriptor
    if pos >= input.len() {
        return Err(ZstdError::UnexpectedEof);
    }
    let fhd = input[pos];
    pos += 1;

    let dict_id_flag = fhd & 0x3;
    let content_checksum_flag = (fhd >> 2) & 0x1;
    let reserved = (fhd >> 3) & 0x1; // RFC 8878 §3.1.1.1.1: must be 0
    if reserved != 0 {
        return Err(ZstdError::CorruptData(
            "reserved bit set in frame header descriptor",
        ));
    }
    let single_segment = (fhd >> 5) & 0x1 != 0;
    let content_size_flag = (fhd >> 6) & 0x3;

    let max_window_size = 1u64 << max_window_log.clamp(10, MAX_WINDOW_LOG);

    // Window descriptor (only if not single_segment)
    let explicit_window_size: u64 = if single_segment {
        0 // determined by Frame_Content_Size
    } else {
        if pos >= input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let wd = input[pos];
        pos += 1;
        let ws = decode_window_descriptor(wd);
        if ws > max_window_size {
            return Err(ZstdError::WindowTooLarge(ws));
        }
        ws
    };

    // Dictionary ID (RFC 8878 §3.1.1.1.3)
    let frame_dict_id: u32 = match dict_id_flag {
        0 => 0,
        1 => {
            if pos + 1 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let id = input[pos] as u32;
            pos += 1;
            id
        }
        2 => {
            if pos + 2 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let id = u16::from_le_bytes(input[pos..pos + 2].try_into().unwrap()) as u32;
            pos += 2;
            id
        }
        3 => {
            if pos + 4 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let id = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
            pos += 4;
            id
        }
        _ => unreachable!(),
    };

    if frame_dict_id != 0 {
        let supplied_id = dict.map_or(0, Dictionary::id);
        if supplied_id != frame_dict_id {
            return Err(ZstdError::DictionaryMismatch {
                expected: frame_dict_id,
                actual: supplied_id,
            });
        }
    }

    // Content size
    // FCS_flag: 0=no field (unless single_segment→1 byte), 1=2 bytes, 2=4 bytes, 3=8 bytes
    let content_size: Option<u64> = match (single_segment, content_size_flag) {
        (true, 0) => {
            if pos >= input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = input[pos] as u64;
            pos += 1;
            Some(v)
        }
        (_, 0) => None,
        (_, 1) => {
            if pos + 2 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = u16::from_le_bytes(input[pos..pos + 2].try_into().unwrap()) as u64 + 256;
            pos += 2;
            Some(v)
        }
        (_, 2) => {
            if pos + 4 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap()) as u64;
            pos += 4;
            Some(v)
        }
        (_, 3) => {
            if pos + 8 > input.len() {
                return Err(ZstdError::UnexpectedEof);
            }
            let v = u64::from_le_bytes(input[pos..pos + 8].try_into().unwrap());
            pos += 8;
            Some(v)
        }
        _ => None,
    };

    if let (Some(sz), Some(limit)) = (content_size, max_output_size) {
        let projected = (frame_start_out as u64).saturating_add(sz);
        if projected > limit {
            return Err(ZstdError::SizeLimit(projected));
        }
    }

    // Per RFC 8878 §3.1.1.1.2, single-segment frames use Frame_Content_Size as Window_Size.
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

    // Per RFC 8878 §3.1.1.2.1: Block_Maximum_Size = min(Window_Size, 128 KiB).
    let block_max_size = window_size.min(MAX_BLOCK_SIZE as u64) as usize;

    // Cap initial pre-allocation on untrusted Frame_Content_Size headers so a small crafted
    // input declaring a multi-GB size cannot OOM, while legitimate compressed inputs up to
    // 64x ratio and <= 64 MiB still pre-allocate in one shot (+32B wildcopy slop).
    const WILDCOPY_SLOP: usize = 32;
    let remaining_limit = max_output_size.map(|l| l.saturating_sub(frame_start_out as u64));
    let ratio_budget = (input.len() as u64)
        .saturating_mul(MAX_INITIAL_PREALLOC_RATIO)
        .clamp(MIN_INITIAL_PREALLOC as u64, MAX_INITIAL_PREALLOC_CAP as u64);
    let initial_cap = match content_size {
        Some(0) => 0,
        Some(sz) => {
            let mut capped = sz.min(ratio_budget);
            if let Some(rem) = remaining_limit {
                capped = capped.min(rem);
            }
            (capped as usize).saturating_add(WILDCOPY_SLOP)
        }
        None => {
            let mut est = (input.len() as u64)
                .saturating_mul(4)
                .clamp(MIN_INITIAL_PREALLOC as u64, MAX_INITIAL_PREALLOC_CAP as u64);
            if let Some(rem) = remaining_limit {
                est = est.min(rem);
            }
            (est as usize).saturating_add(WILDCOPY_SLOP)
        }
    };
    if initial_cap > 0 && output.capacity() - output.len() < initial_cap {
        output
            .try_reserve(initial_cap)
            .map_err(|_| ZstdError::SizeLimit(initial_cap as u64))?;
    }

    let limits = DecodeLimits {
        window_size: window_size.min(usize::MAX as u64) as usize,
        block_max_size,
        max_output_size,
    };
    let dict_content = dict.map_or(&[][..], Dictionary::content);

    loop {
        if pos + 3 > input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let h0 = input[pos] as u32;
        let h1 = input[pos + 1] as u32;
        let h2 = input[pos + 2] as u32;
        pos += 3;
        let header_val = h0 | (h1 << 8) | (h2 << 16);

        let last_block = (header_val & 1) != 0;
        let block_type = ((header_val >> 1) & 0x3) as u8;
        let block_size = (header_val >> 3) as usize;

        if block_type == 3 {
            return Err(ZstdError::InvalidBlockType(3));
        }
        if block_size > block_max_size {
            return Err(ZstdError::CorruptData(
                "block size exceeds block maximum size",
            ));
        }

        let payload_size = if block_type == 1 { 1 } else { block_size };
        let payload_end = pos
            .checked_add(payload_size)
            .ok_or(ZstdError::UnexpectedEof)?;
        if payload_end > input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let block_data = &input[pos..payload_end];
        pos = payload_end;

        decode_block_with_dict_and_limits(
            block_data,
            block_type,
            block_size,
            &mut repeat_offsets,
            fse_tables,
            prev_huff,
            lit_scratch,
            limits,
            dict_content,
            frame_start_out,
            single_segment,
            output,
        )?;

        if let Some(expected_size) = content_size
            && ((output.len() - frame_start_out) as u64) > expected_size
        {
            return Err(ZstdError::CorruptData(
                "decompressed size does not match frame content size",
            ));
        }

        if last_block {
            break;
        }
    }

    let frame_out_len = (output.len() - frame_start_out) as u64;
    if let Some(expected_size) = content_size
        && frame_out_len != expected_size
    {
        return Err(ZstdError::CorruptData(
            "decompressed size does not match frame content size",
        ));
    }

    // Content checksum (computed over this frame's decoded bytes only)
    if content_checksum_flag != 0 {
        if pos + 4 > input.len() {
            return Err(ZstdError::UnexpectedEof);
        }
        let stored = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let computed = xxhash32(&output[frame_start_out..], 0);
        if stored != computed {
            return Err(ZstdError::ChecksumMismatch {
                expected: stored,
                actual: computed,
            });
        }
    }

    Ok(pos)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Input starting with this makes the encoder panic in test builds, standing in for a bug.
    pub(super) const PANIC_MARKER: &[u8] = b"\0zstd_rs test: panic here\0";

    #[cfg(feature = "std")]
    fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
        payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
    }

    /// A panic in any worker reaches the caller with its own message, whichever job it is in.
    #[cfg(feature = "std")]
    #[test]
    fn worker_panics_propagate_unchanged() {
        const JOB: usize = 64 * 1024;
        let data: Vec<u8> = (0..8 * JOB as u32).map(|i| (i % 251) as u8).collect();
        let cfg = MatchConfig::for_level(3);
        let plan = JobPlan {
            job_size: JOB,
            overlap: JOB,
        };
        for job in [0, 1, 4, 7] {
            let mut input = data.clone();
            input[job * JOB..job * JOB + PANIC_MARKER.len()].copy_from_slice(PANIC_MARKER);
            let result = std::panic::catch_unwind(|| {
                let mut out = Vec::new();
                compress_parallel(&input, plan, 4, &cfg, true, None, false, false, &mut out)
            });
            let payload = result.expect_err("the injected panic must reach the caller");
            assert_eq!(
                panic_message(&*payload),
                Some("injected encoder panic"),
                "job {job}"
            );
        }
        // Without the marker the same call succeeds.
        let mut out = Vec::new();
        compress_parallel(&data, plan, 4, &cfg, true, None, false, false, &mut out).unwrap();
        assert_eq!(decompress(&out).unwrap(), data);
    }

    /// Data with matches at every distance: random runs, copies from earlier, and byte runs.
    #[cfg(feature = "std")]
    fn mixed_data(rng: &mut u64, len: usize) -> Vec<u8> {
        let mut next = move || {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            *rng
        };
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let r = next();
            let run = 1 + (r >> 40) as usize % 3000;
            match r % 4 {
                0 | 1 if out.len() > 8 => {
                    let distance = 1 + (r >> 20) as usize % out.len();
                    let from = out.len() - distance;
                    for i in 0..run {
                        out.push(out[from + i]);
                    }
                }
                2 => out.resize(out.len() + run, r as u8),
                _ => out.extend((0..run).map(|_| next() as u8)),
            }
        }
        out.truncate(len);
        out
    }

    /// Any split into jobs, any history length, and any batching decodes to the input: jobs may
    /// only use history, repeat offsets and tables that the decoder has too.
    #[cfg(feature = "std")]
    #[test]
    fn parallel_jobs_round_trip_for_any_split() {
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let cases = if cfg!(debug_assertions) { 120 } else { 600 };
        for case in 0..cases {
            let mut seed = next();
            let len = (next() % 150_000) as usize;
            let data = mixed_data(&mut seed, len);
            let level = [-3, 1, 2, 3, 5, 7, 12, 16, 19][(next() % 9) as usize];
            let mut cfg = MatchConfig::for_level(level);
            cfg.window_log = cfg.window_log.min(10 + (next() % 8) as usize);
            let ldm = next() % 4 == 0;
            let plan = JobPlan {
                job_size: 1 + (next() % 20_000) as usize,
                overlap: (next() % 40_000) as usize,
            };
            let workers = 1 + (next() % 5) as usize;
            let dict = (next() % 3 == 0).then(|| {
                let dict_len = (next() % 50_000) as usize;
                Dictionary::from_raw(&mixed_data(&mut seed, dict_len))
            });
            let dict_prefix = dict.as_ref().map_or(&[][..], |d| {
                let content = d.content();
                &content[content.len().saturating_sub(1 << cfg.window_log)..]
            });
            let label = format!(
                "case {case}: {len} bytes, level {level}, window_log {}, ldm {ldm}, {plan:?}, \
                 {workers} workers, dictionary {}",
                cfg.window_log,
                dict_prefix.len()
            );

            // Batches, as streaming compression sends them; one batch is one-shot compression.
            let batches = 1 + (next() % 4) as usize;
            let mut splits: Vec<usize> = (1..batches)
                .map(|_| (next() as usize) % (len + 1))
                .collect();
            splits.push(len);
            splits.sort_unstable();
            let mut out = Vec::new();
            write_frame_header(&mut out, Some(len as u64), true, 0, cfg.window_log);
            let mut state = BlockState::initial(dict.as_ref());
            let mut start = 0;
            for (i, &end) in splits.iter().enumerate() {
                encode_blocks_parallel(
                    dict_prefix,
                    &data[..end],
                    start,
                    plan,
                    workers,
                    &cfg,
                    ldm,
                    &mut state,
                    i + 1 == splits.len(),
                    &mut out,
                )
                .unwrap_or_else(|e| panic!("{label}: {e}"));
                start = end;
            }
            out.extend_from_slice(&xxhash32(&data, 0).to_le_bytes());

            let decoded = match &dict {
                Some(d) => decompress_with_dict(&out, d),
                None => decompress(&out),
            };
            assert!(decoded.as_deref() == Ok(&data[..]), "{label}");
        }
    }

    /// The thread-local context stays usable after a panic, and gives the same bytes as a new one.
    #[cfg(feature = "std")]
    #[test]
    fn thread_local_compressor_survives_a_panic() {
        let data: Vec<u8> = (0..100_000u32)
            .map(|i| (i % 13) as u8 ^ (i >> 9) as u8)
            .collect();
        let mut marked = PANIC_MARKER.to_vec();
        marked.extend_from_slice(&data);
        for level in [1, 3, 7, 13, 19] {
            assert!(std::panic::catch_unwind(|| compress(&marked, level)).is_err());
            let expected = Compressor::new().compress(&data, level).unwrap();
            assert!(compress(&data, level).unwrap() == expected, "level {level}");
        }
    }

    #[test]
    fn test_compress_decompress_empty() {
        let data = b"";
        let compressed = compress(data, 3).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data);
    }

    #[test]
    fn test_compress_decompress_small() {
        let data = b"hello world";
        let compressed = compress(data, 3).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data);
    }

    #[test]
    fn test_compress_decompress_repetitive() {
        let data = b"aaaaaaaaaa".repeat(1000);
        let compressed = compress(&data, 3).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data.as_slice());
        // Repetitive data should compress well
        assert!(compressed.len() < data.len() / 2);
    }

    #[test]
    fn test_invalid_magic() {
        let bad = b"\x00\x00\x00\x00hello";
        let result = decompress(bad);
        assert!(matches!(result, Err(ZstdError::InvalidMagic(_))));
    }

    #[test]
    fn test_checksum_mismatch() {
        let data = b"hello world";
        let mut compressed = compress(data, 1).unwrap();
        // Corrupt the checksum (last 4 bytes)
        let len = compressed.len();
        compressed[len - 1] ^= 0xFF;
        let result = decompress(&compressed);
        assert!(matches!(result, Err(ZstdError::ChecksumMismatch { .. })));
    }

    #[test]
    fn test_various_sizes() {
        let sizes: &[usize] = if cfg!(miri) {
            &[0, 1, 255, 256, 1024, 4096]
        } else {
            &[0, 1, 255, 256, 1024, 10_000, 100_000]
        };
        for &size in sizes {
            let data: Vec<u8> = (0..size).map(|i| (i * 7 + 13) as u8).collect();
            let compressed = compress(&data, 1).unwrap();
            let decompressed = decompress(&compressed).unwrap();
            assert_eq!(decompressed, data, "failed at size {size}");
        }
    }

    #[test]
    fn test_level_range() {
        let data = b"test data for compression level testing";
        for level in [1, 3, 6, 9, 12, 22] {
            let compressed = compress(data, level).unwrap();
            let decompressed = decompress(&compressed).unwrap();
            assert_eq!(&decompressed, data, "failed at level {level}");
        }
    }

    #[test]
    fn test_window_descriptor_encoding() {
        // window = 1 << (10 + exponent), mantissa = 0 → byte = exponent << 3.
        for window_log in 10usize..=23 {
            let expected_byte = ((window_log - 10) as u8) << 3;
            assert_eq!(
                decode_window_descriptor(expected_byte),
                1u64 << window_log,
                "window descriptor mismatch for window_log={window_log}"
            );
        }
        // RFC 8878 §3.1.1.1.2 mantissa cases: windowBase + (windowBase / 8) * mantissa.
        assert_eq!(decode_window_descriptor(0x00), 1024);
        assert_eq!(decode_window_descriptor(0x01), 1024 + 128);
        assert_eq!(decode_window_descriptor(0x07), 1024 + 7 * 128);
        assert_eq!(
            decode_window_descriptor((17 << 3) | 1),
            (1u64 << 27) + (1u64 << 24)
        );
        // Max possible descriptor (0xFF): exponent=31, mantissa=7 => must not overflow u64.
        assert_eq!(
            decode_window_descriptor(0xFF),
            (1u64 << 41) + 7 * (1u64 << 38)
        );
    }

    #[test]
    fn test_large_window_round_trip() {
        // 512 KiB of repetitive text — spans 4 blocks, level 9 window_log=22 (4 MiB).
        // Cross-block history should improve compression vs no history.
        let total = if cfg!(miri) { 8 * 1024 } else { 512 * 1024 };
        let data: Vec<u8> = b"the quick brown fox jumps over the lazy dog. "
            .iter()
            .cycle()
            .take(total)
            .cloned()
            .collect();
        let compressed = compress(&data, 9).unwrap();
        let decompressed = decompress(&compressed).unwrap();
        assert_eq!(decompressed, data);
        // With cross-block history the ratio should be excellent on this repetitive text.
        assert!(
            compressed.len() < data.len() / 10,
            "expected > 10x compression on repetitive text, got {}",
            data.len() as f64 / compressed.len() as f64
        );
    }

    #[test]
    fn test_reusable_compressor_and_decompressor() {
        let mut comp = Compressor::new();
        let mut decomp = Decompressor::new();
        let mut cbuf = Vec::new();
        let mut dbuf = Vec::new();

        let rep_count = if cfg!(miri) { 40 } else { 400 };
        let cycle_len = if cfg!(miri) { 2048 } else { 16_384 };
        let rep_buf = b"the quick brown fox jumps over the lazy dog. ".repeat(rep_count);
        let cycle_buf: Vec<u8> = (0..=255u8).cycle().take(cycle_len).collect();
        let inputs: &[&[u8]] = &[b"", b"short test", &rep_buf, &cycle_buf];

        for &level in &[1, 3, 5, 9, 16] {
            for &data in inputs {
                comp.compress_into(data, level, &mut cbuf).unwrap();
                decomp.decompress_into(&cbuf, &mut dbuf).unwrap();
                assert_eq!(dbuf.as_slice(), data, "mismatch at level {level}");
            }
        }
    }

    #[test]
    fn test_concatenated_frames_and_skippable_unit() {
        let f1 = compress(b"first frame ", 1).unwrap();
        let f2 = compress(b"", 3).unwrap();
        let f3 = compress(b"third frame!", 9).unwrap();

        let mut stream = Vec::new();
        write_skippable_frame(b"lead", 0, &mut stream).unwrap();
        stream.extend_from_slice(&f1);
        write_skippable_frame(b"mid-meta", 7, &mut stream).unwrap();
        stream.extend_from_slice(&f2);
        stream.extend_from_slice(&f3);
        write_skippable_frame(b"", 15, &mut stream).unwrap();

        assert_eq!(decompress(&stream).unwrap(), b"first frame third frame!");

        // Skippable-only stream decodes to empty.
        let mut skip_only = Vec::new();
        for v in 0u8..=15 {
            write_skippable_frame(&[v; 3], v, &mut skip_only).unwrap();
        }
        assert_eq!(decompress(&skip_only).unwrap(), b"");

        // Trailing garbage bytes rejected.
        for extra in [&[0x01u8][..], &[1, 2, 3], &[0xDE, 0xAD, 0xBE, 0xEF]] {
            let mut bad = f1.clone();
            bad.extend_from_slice(extra);
            assert!(
                decompress(&bad).is_err(),
                "expected error for trailing {extra:?}"
            );
        }
    }
}
