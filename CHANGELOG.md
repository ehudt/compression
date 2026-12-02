# Changelog

All notable changes to `zstd_rs` will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-02

### Added
- **Pure-Rust Zstandard (RFC 8878) codec** with zero C/FFI dependencies and full compression level support (`1..=22`):
  - Fast / DFast hash-table matchers (levels 1–4).
  - Row-based SIMD/SWAR Greedy, Lazy, and Lazy2 matchers (levels 5–12) with ARM64 NEON, `x86_64` SSE2, and portable SWAR tag matching.
  - Deferred binary-tree (`BtLazy2`, levels 13–15) and dynamic-entropy-priced Optimal BT DP parsers (levels 16–22).
  - Canonical Huffman literal coding (single-stream, 4-stream interleaved, treeless reuse, and adaptive 4X2/4X1 decoding).
  - Finite State Entropy (FSE/tANS) sequence coding (predefined, RLE, compressed custom tables, and cross-block repeat mode) with repeat offsets and XXHash-64/32 content checksums.
- **RFC 8878 completeness:**
  - Concatenated multi-frame streams and skippable frames (`0x184D2A50..=0x184D2A5F`, `write_skippable_frame`).
  - Raw content dictionaries and RFC 8878 §5 formatted dictionaries (`Dictionary::parse`, `Dictionary::from_raw`, `Dictionary::from_formatted`, `compress_with_dict`, `decompress_with_dict`).
- **Streaming & ergonomic public API:**
  - Reusable contexts (`Compressor`, `Decompressor`) with zero-reallocation `*_into` helpers.
  - Low-level bounded-memory streaming codecs (`StreamEncoder`, `StreamDecoder`) with sliding-window compaction.
  - `std::io` adapters (`Encoder`, `AutoFinishEncoder`, `Decoder`) and builder options (`CompressOptions`, `DecompressOptions`).
- **Untrusted-input hardening & safety:**
  - Configurable `max_window_log` (default 27 / 128 MiB, up to 31 / 2 GiB) and `max_output_size` / `decompress_with_limit` OOM and zip-bomb protections.
  - Capped upfront pre-allocation on untrusted `Frame_Content_Size` headers and explicit `// SAFETY:` invariants on all `unsafe` blocks.
  - Property-based tests (`proptest`), `cargo-fuzz` targets (`fuzz_decompress`, `fuzz_roundtrip`, `fuzz_diff_zstd`), and two-way `zstd 1.5.7` acceptance tests.
- **Cross-platform CI & packaging:**
  - GitHub Actions CI covering Linux (`x86_64`), macOS (`aarch64`), Windows (`x86_64`), `wasm32-unknown-unknown`, `rustfmt`, `clippy`, `rustdoc`, and Unix profiling builds.
