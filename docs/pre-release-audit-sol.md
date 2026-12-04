# Pre-Release Code Review — Sol 6.2

- **Reviewer:** Sol 6.2
- **Reviewed commit:** `main` at `f2dc9852d3f5604c503de509898e26f58579a15d`
- **Mode:** Read-only audit

---

## Status (2026-12-04)

*Added after the review by the author of the fixes. The review below is unchanged and describes `f2dc985`.*

Every finding is fixed except H4 (the package name) and part of L1.

| ID | Outcome | Regression test |
|---|---|---|
| C1 | Fixed. Positions, ranges and configurations are checked before the unchecked code runs. | Yes |
| C2 | Fixed. Reproduced as a heap overflow. The table slots are now private, so such code no longer compiles. | Yes |
| H1 | Fixed. | Yes, using the example below |
| H2 | Fixed. Unsent output is kept, and the new `Encoder::try_finish` can be retried. | Yes |
| H3 | Fixed. | Yes |
| H4 | **Partly done.** The README uses a Git dependency, and the link to another crate's docs.rs page is gone. The package still needs a new name. | Not needed |
| M1 | Fixed. The stricter limit applies. | Yes |
| M2 | Fixed. Decoded bytes are returned first, and the error on the next call. | Yes |
| M3 | Fixed. 64 MiB of repeated text at level 13 takes 0.06 s instead of 1.4 s. Silesia output grows by at most 0.012%. | Yes |
| M4 | Fixed. A failed command that reads stdin leaves an existing output file untouched. | Yes |
| M5 | Fixed. The fuzzer fails when `zstd` is missing or rejects our output. | Checked with a fake `zstd` |
| L1 | **Partly changed.** Content is copied only after validation. ID `0` and raw dictionaries under 8 bytes are still accepted, because C `zstd` accepts them. | Not for the copy order |
| L2 | Fixed. Alphabets over 256 symbols are rejected. | Yes |
| L3 | Fixed. A hand-built frame, also decoded by C `zstd`, tests the dictionary modes. The timing assertion is gone. | Yes |

README wording from section 3 is corrected for Miri, benchmark variance, threading, property tests and embedded targets.

**Open items from this review:**

- **Package name (H4):** the owner needs to choose one before publishing on crates.io.
- **Low-level APIs:** internal modules are still `#[doc(hidden)] pub`, so outside code can call them.
- **Benchmark harness:** it still always runs Rust first, reports no spread between runs, and does not check which
  files are in the corpus.

Other open items and the checks that were run are in [pre-release-audit.md](pre-release-audit.md).

---

## 1. Executive Summary

I reviewed `main` at `f2dc9852d3f5604c503de509898e26f58579a15d`. The repository is a substantial, working Zstandard implementation. Its release tests passed with the reference `zstd` installed, and I reproduced every published Silesia compression ratio. I also found safe Rust APIs that can access memory out of bounds, a dictionary configuration that produces unreadable output, and a streaming writer that can report a successful retry after losing compressed bytes.

- **GitHub showcase:** It is worth sharing as an experimental implementation once the README gives accurate installation and safety guidance. I would fix the soundness issues before inviting people to use it as a dependency.
- **Crates.io:** The current package name is already occupied. An available name, the soundness fixes, and regressions for the dictionary and streaming data-loss bugs are the release blockers. Decide which low-level APIs are supported before publishing — `#[doc(hidden)]` still exposes them to callers.
- **Audit workspace note:** The review was read-only. `main` stayed at the reviewed commit. The checkout moved to `pre-release-audit` during the review, and I verified that its only difference from `main` was an added audit document.

---

## 2. Findings Ranked by Severity

### Critical

#### C1. Safe match-finder calls can perform out-of-bounds loads or table accesses
There are two independent entry points:
1. `MatchFinder::find_match` accepts arbitrary positions and uses `pos + 4` and `pos + 8` as bounds checks. With a level-5 finder, a short slice, and `pos == usize::MAX`, both additions wrap in release builds and the code reaches an unchecked load. The public `skip` methods have the same unchecked addition inside a `checked_sub`.
2. Independently, a caller can set `MatchConfig::hash_log` to `0` and pass it to the `Fast` parser. The resulting table has one slot, while the hash code shifts by 64. The unchecked table lookup has no valid bounds proof.

- **Fix:** Restrict the internal entry points to crate visibility where possible. Validate complete ranges and configuration at every retained public boundary before entering the unchecked loops.
- **References:** `src/encoder/lz77.rs:2049`, `src/encoder/lz77.rs:2092`, `src/encoder/lz77.rs:2368`, `src/encoder/lz77.rs:45`, `src/encoder/lz77.rs:3106`

#### C2. Safe decoder code can substitute the wrong FSE table and overrun an unchecked bit-reader reload
`DecoderFseTables` exposes three interchangeable public fields. A caller can put an offset table in both length slots and invoke the fused decoder with repeat mode. Repeat mode checks that a table exists. The hot loop assumes each length reads at most 16 extra bits, while an offset table can request 31. That can break the reload invariant and cause a pointer subtraction to wrap before an unchecked read.

- **Fix:** Make the slots private and typed by role, or validate table roles before use. Enforce the actual bit budget before calling the unchecked reload.
- **References:** `src/decoder/sequences.rs:338`, `src/decoder/sequences.rs:1201`, `src/decoder/sequences.rs:691`, `src/fse.rs:852`

> **Note on C1 & C2:** These are source-verified soundness findings in public low-level APIs. The ordinary frame and dictionary parsers populate FSE slots by role. I did not establish a route from compressed input alone to either finding.

---

### High

#### H1. A formatted dictionary can make the release encoder emit a frame its own decoder rejects
The repeat-offset probe checks the distance against the combined dictionary and input buffer. It can select a dictionary match after the frame has already moved past the dictionary's legal window.

- **Repro:** Reproduced at levels `5`, `6`, `9`, and `13` with `window_log(10)`, a 2,048-byte formatted dictionary with initial offsets `[2048, 4, 8]`, and a payload consisting of 1,024 `'A'` bytes, one separator byte, and bytes `1025..=1299` of the dictionary content. Compression succeeded and decoding returned `offset exceeds window size`. Debug builds can silently replace invalid sequences with literals, hiding the bug from debug round-trip tests.
- **Fix:** Check repeat candidates against frame-relative history at the match position, preserve the wire repeat registers, and add release-mode one-shot and streaming regressions.
- **References:** `src/encoder/lz77.rs:2690`, `src/encoder/block.rs:428`

#### H2. `Encoder<W>` loses compressed bytes on a recoverable sink error
`Encoder<W>` consumes input and drains compressed bytes into scratch before calling `write_all`. The error path loses the unwritten bytes and can report `Err` after accepting input.

- **Repro:** A sink returned `WouldBlock` on its first write, then accepted subsequent writes. Writing 128 KiB, retrying the same input, and calling `finish` appeared to succeed, but the resulting stream was missing its frame header. `flush` has the same pending-output problem.
- **Fix:** Retain pending bytes and a write cursor across calls, return the input count once accepted, and test short writes followed by a recoverable error.
- **References:** `src/stream.rs:1699`, `src/stream.rs:1712`, [Rust `Write::write` contract](https://doc.rust-lang.org/std/io/trait.Write.html#tymethod.write)

#### H3. The decoder rejects a legal dictionary reference at exactly the window boundary
The decoder evicts dictionary history when `frame_pos >= window_size`. RFC 8878 keeps the dictionary accessible at equality. The existing test expects rejection after two 512-byte RLE blocks followed by a dictionary reference at offset 1025. I ran that fixture against C `libzstd 1.5.7`, which decoded all 1,040 expected bytes. The shared helper affects both one-shot and streaming decode.

- **Fix:** Change the guard to `>` and test both equality and one byte past it.
- **References:** `src/decoder/sequences.rs:998`, `tests/integration.rs:997`, [RFC 8878 §5](https://www.rfc-editor.org/rfc/rfc8878.html#section-5)

#### H4. The crates.io name is unavailable and the README install snippet cannot fetch this repository
The registry already contains `zstd-rs 0.1.0`, and crates.io treats hyphens and underscores as equivalent for name collisions. The repository's release plan already records this.

- **Fix:** Use a Git dependency in the current README, select an available package name before publishing, and update the `docs.rs` URL. The Rust library name can remain `zstd_rs`.
- **References:** `Cargo.toml:2`, `README.md:22`, `docs/release-plan.md:25`, [Registry record (`zstd-rs`)](https://index.crates.io/zs/td/zstd-rs), [Cargo naming rules](https://doc.rust-lang.org/cargo/reference/registry-index.html#name-restrictions)

---

### Medium

#### M1. Per-call decode options silently replace limits configured on a reusable context
I decoded a 32-byte payload through a `Decompressor` capped at 8 bytes. `decompress` returned `SizeLimit(32)`. Calling `decompress_with_options` with `DecompressOptions::new()` on the same context returned all 32 bytes. The same code ignores the context's window limit. This matters when an application configures limits once and later passes per-call options to supply a dictionary.

- **Fix:** Apply the stricter limits, or make replacement explicit in the API and its documentation.
- **References:** `src/frame.rs:536`, `src/frame.rs:622`

#### M2. `Decoder<R>` can consume valid output and return an error with no byte count
With a complete 32-byte frame followed by an invalid frame magic, a 64-byte read copied all 32 valid bytes into the buffer, then returned `InvalidData`. The caller cannot account for those bytes through `Read`, and the visible valid prefix depends on the read-buffer size.

- **Fix:** Return produced bytes first and report the saved error on the next call.
- **References:** `src/stream.rs:1062`, `src/stream.rs:1867`, [Rust `Read::read` contract](https://doc.rust-lang.org/std/io/trait.Read.html#tymethod.read)

#### M3. The one-shot binary-tree parser rescans far beyond the current block
Match comparison can run to the end of the input before the result gets capped to the block. On repeated `abcdefg` at level 13, 16 MiB took about `0.10 s` and 64 MiB took `1.33 s` in my release probe. Level 9 took `0.005 s` and `0.019 s` on the same inputs and produced the same compressed sizes. Repeating suffix scans across blocks accounts for the superlinear growth.

- **Fix:** Stop as soon as the candidate reaches the usable match limit, and handle a capped common prefix explicitly before choosing a tree branch.
- **References:** `src/encoder/lz77.rs:1347`, `src/encoder/lz77.rs:1373`, `src/encoder/lz77.rs:1532`

#### M4. The CLI can truncate an existing destination before rejecting invalid arguments
In stdin-to-file mode, a numeric but unsupported level such as `0` gets through argument parsing. `File::create` truncates the destination before `Encoder::new` checks the level. The streaming decoder also opens its destination before validating input.

- **Fix:** Validate the level before touching the destination and stage file output until the operation succeeds.
- **References:** `src/main.rs:126`, `src/main.rs:143`

#### M5. The differential fuzzer treats reference rejection as a skipped check
When `zstd -d` rejects bytes produced by this encoder, the helper returns `None` and the assertion never runs. A missing executable behaves the same way.

- **Fix:** Check the reference dependency at startup and fail on reference rejection of an encoder-produced frame. An in-process reference would also avoid launching two subprocesses per case.
- **References:** `fuzz/fuzz_targets/fuzz_diff_zstd.rs:25`, `fuzz/fuzz_targets/fuzz_diff_zstd.rs:42`

---

### Low

#### L1. Dictionary parsing is looser than the documented strict format and copies content before final validation
With otherwise valid entropy tables, a formatted dictionary with ID `0` is accepted. Auto-detection also accepts raw inputs shorter than the RFC's 8-byte minimum. A dictionary with a large content tail and an invalid repeat offset gets its whole tail copied before rejection.

- **Fix:** Enforce the RFC in the strict parser, document any arbitrary-prefix extension, and validate the content length and repeat offsets before copying.
- **References:** `src/dict.rs:52`, `src/dict.rs:93`, `src/dict.rs:177`, [RFC 8878 §5](https://www.rfc-editor.org/rfc/rfc8878.html#section-5)

#### L2. The public FSE decode-table builder can panic on an oversized alphabet
A 257-entry normalized table with all 32 counts assigned to symbol `256` passes the total check at accuracy log 5. The builder casts the symbol to `u8`, aliases it to `0`, and calls `ilog2` on a zero count.

- **Fix:** Reject alphabets larger than 256 before allocating or narrowing symbols, including in the companion compression-table builder.
- **References:** `src/fse.rs:400`, `src/fse.rs:450`, `src/fse.rs:87`

#### L3. Two tests assert weaker or less stable properties than their names imply
- The formatted-dictionary test for first-block Repeat FSE plus Treeless Huffman asks the local encoder to pick a representation and never checks which modes it picked.
- The parallel integration test fails if one timed 4-worker run loses to one timed 1-worker run, which depends on CI load.

- **Fix:** Use an explicit mode fixture verified against C and keep the speed assertion in the benchmark harness.
- **References:** `tests/conformance.rs:509`, `tests/integration.rs:1809`

---

## 3. Benchmark and README Claims Check

### Reproducibility
Compression ratios reproduced. Throughput is a machine-and-run-specific result. I reran all nine single-threaded rows and all three ten-worker rows on the 10-core M1 Max with 12 Silesia files totaling 202.1 MiB, C `libzstd 1.6.0`, and the stated 500 ms minimum. Both codecs' ratios matched every displayed row to the published precision. Several speed figures moved materially (`README.md:151`, `benches/c_zstd_compare/src/main.rs:261`):

| Case | README Rust throughput as % of C | Review rerun |
|---|---:|---:|
| Level 3 compression | 93.6% | 80.2% |
| Level 5 decompression | 102.6% | 86.7% |
| Level 13 compression | 83.9% | 68.3% |
| Level 13 decompression | 97.1% | 55.3% |
| Level 3, ten-worker compression | 260.3% | 257.3% |
| Level 5, ten-worker compression | 249.0% | 215.2% |

### Methodology Notes
- **Single-threaded comparison:** Both sides run in-process on preloaded inputs with checksums, reused contexts, output buffers, warmup, and byte-for-byte round-trip verification. `MB/s` is decimal. Each decoder reads its own encoder's output, so these are end-to-end results on different compressed streams. The harness always runs Rust first, has no spread across trials, and can time a single corpus pass at slow levels. The README's standard-level ranges cover seven sampled levels between 1 and 16. The corpus loader also accepts extra files without verifying a manifest (`benches/c_zstd_compare/src/main.rs:29,75,143,279`).
- **Ten-worker comparison:** Rust uses smaller independent frames and fresh worker contexts per wave. C can use larger, overlapping jobs in one frame. The benchmark measures those two strategies with the same worker setting. Rust's ratio was 2.7–3.7% lower, and decode ran on one thread on both sides. The harness does not measure per-core utilization, so it cannot substantiate the claim about scaling across all ten cores (`README.md:185`, `src/frame.rs:194,727`, `benches/c_zstd_compare/src/main.rs:122`).
- **Safety and verification:** The current Miri commands passed 61 `std` and 57 `no_std` unit tests. The README should describe that tested coverage instead of presenting "zero UB" as a property of the public APIs. The 15.6M fuzz executions are recorded as a historical run and were not rerun. The default property-test seed is random, the reference acceptance suite samples the upper positive levels, and some conformance cases skip the reference check. Levels 19–22 share the same encoder configuration (`README.md:200`, `docs/release-plan.md:13`, `tests/proptest_fuzz.rs:280`, `tests/acceptance.rs:237`, `tests/conformance.rs:198`, `src/encoder/lz77.rs:124`).
- **Resource limits:** The window cap and initial reservation budget do useful work. Default `decompress` has no cumulative output cap, and the CLI's file-to-file path buffers the entire result, so a stream can expand far beyond its window. An explicit `max_output_size` caps produced bytes. Decoder scratch space, spare capacity, and dictionary storage have separate costs. The README's zip-bomb claim should name the required opt-in limit (`README.md:14`, `src/frame.rs:831,1106`, `src/decoder/sequences.rs:624`, `src/main.rs:85`).

---

## 4. What Checked Out Clean

- **Frame handling and wire interoperability:** Verified frame-size field decoding, reserved and unused bit handling, skippable framing, raw and RLE blocks, Huffman bitstream termination, ordinary FSE transitions, and the low 32 bits of XXH64 used for checksums. Frame-local entropy and repeat state reset on concatenation, and back-references are isolated from earlier frames. The release suite passed 174 tests with `zstd 1.5.7` on `PATH`, plus 3 CLI tests (`src/frame.rs:954`, `tests/conformance.rs:244`).
- **Core memory invariants and state reuse:** For the normal typed decoder path, the copy logic checks initialized history and literal bounds and reserves the over-copy margin. NEON and SSE2 loads use fixed-width tag arrays with `target_feature` guards. The `no_std` `OnceLock` publishes fully initialized values with acquire/release ordering and has appropriate `Send` and `Sync` bounds. Thread-local contexts reset frame state after errors, and parallel jobs are joined and emitted in input order. Traced the 32-bit match-position rebasing and streaming compaction logic (did not run a full 4 GiB round trip or an `x86_64` runtime test on this ARM host) (`src/decoder/sequences.rs:789`, `src/encoder/lz77.rs:2324`, `src/lib.rs:72`, `src/frame.rs:385,727`).
- **Build and packaging:** Rust 1.88 library checks passed with and without `std`, as did both WASM library checks, the native `no_std` tests, the all-feature build check, formatting, and default all-target Clippy. The package file list excludes the C comparison harness, and the default library has no C dependency. The README should qualify embedded support to targets with pointer-width atomics, which `Arc` and the `no_std` `OnceLock` require. CI covers the intended desktop platforms, WASM, MSRV, and profiling; it does not run Miri or fuzzing, and it installs the reference CLI only in the Linux and macOS jobs (`Cargo.toml:14,69`, `src/lib.rs:68`, `.github/workflows/ci.yml:44`).
