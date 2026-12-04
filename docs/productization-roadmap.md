# Productization Roadmap

Path from the current high-performance pure-Rust core engine (`zstd_rs`) to a
production-ready, drop-in pure-Rust Zstandard library.

## Current State (Core Engine)

Verified on Silesia (12 files / 202.1 MiB, Apple Silicon) vs `zstd 1.5.7`:

- **Compression ratio:** `98.1%–99.8%` of `zstd 1.5.7` across levels 1–16.
- **Decompression speed:** `1,090–1,299 MB/s` (`124%–144%` of the `zstd 1.5.7` CLI; about `92%–103%` of in-process `libzstd`).
- **Compression speed:** `317–478 MB/s` on L1–L3 (`62%–79%` of C `zstd`), `6.4 MB/s` on L16 (`90%` of C `zstd`).
- **Correctness:** 109+ unit/integration/acceptance tests and two-way `zstd 1.5.7` Silesia interop passing with zero warnings.

Core engine performance is already viable. The remaining gap to production use is
**memory safety under untrusted input, RFC 8878 completeness, streaming APIs, and cross-platform CI**.

---

## Phase 3A — Finish Core Performance Campaigns (Optional / In Progress)

Complete the remaining two autoresearch campaigns in `docs/autoresearch-prompts.md`:

- **Campaign 3 (`Greedy` / `Lazy` / `Lazy2`, levels 5–12):** Deferred row-table updates (`ZSTD_row_update` watermark) and prefetching to close the remaining speed gap (`122 / 49.6` → `~180+ / 75+ MB/s`).
- **Campaign 4 (`BtLazy2` / `Optimal BT`, levels 13–19):** Deferred DUBT insertion (`ZSTD_updateDUBT`) + DP inner-loop LUTs to bring L13 toward `14–15 MB/s` and L16 toward `3.80+` / `7 MB/s`.

**Exit gate:** Updated baselines in `docs/level-subsystem-baselines.md`, zero warnings, full test suite + Silesia interop green.

---

## Phase 3B — Security, `unsafe` Hardening & Fuzzing (Required Before Any Release)

Hot-path optimizations introduced `unsafe` wildcopies, unchecked pointer arithmetic,
and branchless bit readers. Before handling untrusted inputs, every `unsafe` boundary
must be audited and fuzzed.

1. **Untrusted-input resource limits:**
   - Cap initial output pre-allocation on untrusted `Frame_Content_Size` headers (do not blindly `reserve(content_size + 32)` on a crafted multi-GB header; grow incrementally or enforce a configurable `max_output_size` / `max_window_log` limit).
   - Enforce RFC 8878 maximum window size limits (`window_log <= 27` default, configurable up to `31`) and reject frames exceeding configured bounds cleanly with `ZstdError`.
2. **Fuzzing suite (`fuzz/` with `cargo-fuzz` / libFuzzer):**
   - `fuzz_decompress`: arbitrary bytes must never panic, OOM, or trigger UB.
   - `fuzz_roundtrip`: arbitrary `(level, data)` must round-trip byte-for-byte.
   - `fuzz_diff_zstd`: differential fuzzing against reference `zstd` (both `ours -> zstd -d` and `zstd -> ours`).
   - Run corpus-seeded fuzzing for millions of executions covering truncated frames, corrupt Huffman/FSE headers, overlapping wildcopies near buffer ends, and 0-byte / 128 KiB block boundaries.
3. **`miri` & Sanitizers:**
   - Run `cargo miri test` on unit/small-input tests to verify strict provenance, alignment, and aliasing rules across all `unsafe` blocks (especially `BitReader`, `SeqFseTable`, wildcopy loops, and `Row16`/`Row32`).
   - Run AddressSanitizer (`-Z sanitizer=address`) on release acceptance + Silesia tests.
4. **Safety documentation:**
   - Add `// SAFETY:` invariants on every `unsafe` block and run `cargo clippy --all-targets`.

**Exit gate:** Zero crashes/UB across fuzz targets, `miri` clean on small tests, OOM/zip-bomb tests in `tests/integration.rs`.

---

## Phase 3C — RFC 8878 Completeness

Close the remaining format gaps so any valid `.zst` file in the wild decodes cleanly:

1. **Concatenated (multi-frame) streams:** Loop frame decoding until EOF so concatenated zstd frames decode seamlessly.
2. **Skippable frames (`0x184D2A50..=0x184D2A5F`):** Skip payload per RFC 8878 §3.1.2 without failing.
3. **Dictionaries:**
   - Support `Dictionary_ID` header parsing/emission.
   - Support raw content dictionaries and formatted zstd dictionaries (pre-populated Huffman + FSE tables + repeat offsets + prefix history) in both encoder and decoder.
4. **Official zstd decode corpus:**
   - Add Facebook `zstd`'s official `tests/files/` golden & malformed-frame test suite to CI.
5. **Negative fast levels (`-1` to `-5`) & long-distance matching (`--long`):**
   - Optional follow-up once core spec compliance is 100%.

**Exit gate:** 100% pass rate on official zstd golden/malformed test corpus + multi-frame, skippable-frame, and dictionary interop tests against `zstd 1.5.7`.

---

## Phase 3D — Streaming & Ergonomic Public API

Whole-slice `compress(&[u8])` / `decompress(&[u8])` is great for in-memory buffers,
but real Rust applications need streaming and zero-copy ergonomics.

1. **Low-level buffer-to-buffer streaming API:**
   - `Compressor::compress_chunk` / `finish` and `Decompressor::decompress_chunk` operating on `&[u8]` / `&mut [u8]` with a ring-buffer window (no full-file allocation).
2. **`std::io` adapters:**
   - `Encoder<W: Write>` (with `finish()` / `auto_finish()`) and `Decoder<R: Read>`.
3. **Configuration builder:**
   - Clean `CompressOptions` / `DecompressOptions` (level, checksum, content size, window log, max output size, dictionary).
4. **Optional feature flags:**
   - `std` (default) vs `no_std` + `alloc` support (enables WASM, kernels, and embedded targets).
   - Pure-safe fallback or audit-friendly feature separation if needed.

**Exit gate:** Streaming round-trip and partial-read/partial-write tests (1-byte, 7-byte, 4 KiB, 128 KiB chunking) plus rustdoc examples.

---

## Phase 3E — Cross-Platform CI & Crate Release Readiness

1. **Cross-platform CI (GitHub Actions):**
   - Test and benchmark on `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `wasm32-unknown-unknown` (catch 32-bit `usize` / endianness / SIMD assumptions).
   - Add an `x86_64` SSE2/AVX2 path for `match_tags_16` (the NEON path is already implemented; the portable SWAR fallback works on `x86_64`, and `_mm_cmpeq_epi8` + `_mm_movemask_epi8` will bring parity on x86).
2. **Packaging & benchmarks:**
   - Clean `Cargo.toml` metadata, MSRV policy, `CHANGELOG.md`, license/README with reproducible benchmark methodology (explicitly comparing in-process library vs `zstd` C library / `zstd-safe` FFI, not just CLI subprocess).
   - Separate dev/bench dependencies cleanly so downstream builds stay minimal and zero-dependency.

**Exit gate:** Green multi-platform CI, reproducible in-process C-FFI vs pure-Rust benchmarks, ready for `v0.1.0` publication.
