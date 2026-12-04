# Changelog

All notable changes to `zstd_rs` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Unreleased

### Added
- **Pure-Rust Zstandard (RFC 8878) codec** with zero C/FFI dependencies (`no_std` + `alloc` capable via `default-features = false`, MSRV Rust 1.88):
  - Ultra-fast negative levels (`-5..=-1`, mirroring `zstd --fast=1..5`).
  - Fast / DFast hash-table matchers (levels 1–4).
  - Row-based SIMD/SWAR Greedy, Lazy, and Lazy2 matchers (levels 5–12) with ARM64 NEON, `x86_64` SSE2, and portable SWAR tag matching.
  - Deferred binary-tree (`BtLazy2`, levels 13–15) and dynamic-entropy-priced Optimal BT DP parsers (levels 16–22).
  - Optional rolling-hash long-distance matching (`CompressOptions::long_distance_matching(true)`, automatically raising default `window_log` to `27` / 128 MiB).
  - Bounded-memory multi-threaded compression (`CompressOptions::workers(usize)` via `std::thread::scope`, zero extra runtime dependencies, gated on `std`). One-shot and streaming output is a single frame: jobs load the window before them as match history, so matches, including long-distance ones, cross job boundaries.
  - Canonical Huffman literal coding (single-stream, 4-stream interleaved, treeless reuse, and adaptive 4X2/4X1 decoding).
  - Finite State Entropy (FSE/tANS) sequence coding (predefined, RLE, custom compressed, and cross-block repeat mode) with repeat offsets and XXHash-64/32 content checksums.
- **RFC 8878 completeness & conformance:**
  - Concatenated multi-frame streams and skippable frames (`0x184D2A50..=0x184D2A5F`, `write_skippable_frame`).
  - Raw content dictionaries and RFC 8878 §5 formatted dictionaries (`Dictionary::parse`, `Dictionary::from_raw`, `Dictionary::from_formatted`, `compress_with_dict`, `decompress_with_dict`).
  - Golden & malformed RFC 8878 decode conformance suite (`tests/conformance.rs`) cross-checked against `zstd 1.5.7`.
- **Streaming & ergonomic public API:**
  - Root-level re-exports (`ZstdError` with `#[non_exhaustive]`, `Result`, `Compressor`, `Decompressor`, `Dictionary`, `StreamEncoder`, `StreamDecoder`, `Encoder`, `Decoder`, options) with internal low-level modules marked `#[doc(hidden)]`.
  - Reusable contexts (`Compressor`, `Decompressor`) with zero-reallocation `*_into` helpers.
  - Low-level bounded-memory streaming codecs (`StreamEncoder`, `StreamDecoder`) with sliding-window compaction (available in `no_std` + `alloc`).
  - `std::io` adapters (`Encoder`, `AutoFinishEncoder`, `Decoder`, gated on `std`; `Encoder::try_finish` can be retried after a writer error), optional CLI binary (`--features cli`), and builder options (`CompressOptions`, `DecompressOptions`).
  - `ZstdError::InvalidParameter` for mistakes in the caller's own arguments (out-of-range options, a pledged size that does not match the input, `finish` while decoded output is pending), mapped to `io::ErrorKind::InvalidInput`.
  - Dual-licensed under `MIT OR Apache-2.0`.
- **Untrusted-input hardening, Miri & fuzzing:**
  - Configurable `max_window_log` (default 27 / 128 MiB, up to 31 / 2 GiB) and `max_output_size` / `decompress_with_limit` OOM and zip-bomb protections.
  - Capped upfront pre-allocation on untrusted `Frame_Content_Size` headers and explicit `// SAFETY:` invariants on all `unsafe` blocks.
  - Verified clean under `cargo +nightly miri test --lib` (`std` and `no_std`), with ASan-instrumented `cargo-fuzz` targets (`fuzz_decompress`, `fuzz_roundtrip`, `fuzz_diff_zstd`, `fuzz_stream`, `fuzz_dict`), plus `proptest` and two-way `zstd 1.5.7` acceptance tests.
- **Benchmarks & cross-platform CI:**
  - Standalone in-process C `libzstd` benchmark comparison crate (`benches/c_zstd_compare/`, excluded from published crate dependencies).
  - GitHub Actions CI covering Linux (`x86_64`), macOS (`aarch64`), Windows (`x86_64`), `no_std` + `alloc`, `wasm32-unknown-unknown`, MSRV 1.88, `rustfmt`, `clippy`, `rustdoc`, and Unix profiling builds.
