# Pre-release audit

Independent audit of commit `f2dc985` (`main` and `pre-release-complete`), 2026-12-03.
Line numbers and descriptions below refer to that commit. Most findings have since been fixed: see Status.

Findings were reproduced by running code, except where marked *(subagent)*: those were reported by a
delegated reviewer and not re-run by the lead auditor.

## Status (2026-12-04)

Every finding is fixed except those under "Open items". Regression tests were written first and run
against the unfixed code, where they failed. They pass now. They are in `tests/encoder_regressions.rs`,
`tests/stream_regressions.rs`, `tests/cli.rs` and the unit tests in `src/`.

### What was done

| ID | Outcome | Regression test |
|---|---|---|
| C1 | Fixed. The match finder drops a subtree instead of guessing its order. | Yes |
| H1 | Fixed. The debug check now panics. The planted bug fails 20 debug tests, up from 1. | Yes |
| H2 | Fixed. Positions, ranges and configurations are checked. All the listed triggers are clean under AddressSanitizer. | Yes |
| H3 | Fixed. The file is now byte-identical to the official text. | Not needed |
| M1 | Fixed in the third review. Workers write one frame, so its header gives the whole size. | Yes |
| M2 | Fixed. Since the third review, each job loads the window before it, so matches cross jobs. | Yes |
| M3 | Fixed. Unsent output is kept. The new `Encoder::try_finish` can be retried. | Yes |
| M4 | Fixed. libzstd decodes every case that failed. | Yes |
| M5 | Fixed. The trigger takes 1.1 s instead of 12.4 s, and peak memory rises from 141 MB to 206 MB. | Yes |
| M6 | Fixed. The stricter limit applies. | Yes |
| L1–L3 | Fixed. | Yes |
| L4 | Fixed. The trigger takes 0.04 s instead of 3.0 s. | Yes |
| L5 | Documented in the README. | Not needed |
| L6 | Fixed. CI sets `ZSTD_RS_REQUIRE_ZSTD`, which makes the tests fail without `zstd`. They pass on Linux, macOS and Windows. | Checked by hand |
| L7 | Fixed. The timing assertion is gone. | Not needed |
| L8, L9 | Fixed, along with the README claims in section 3. | Not needed |
| L10 | Partly done. `lzw.py` is removed. See open items. | Not needed |

**Verified after merging the fixes:**

- The original `nci` and `webster` command-line cases work at levels 19 and 22.
- Streaming 12 Silesia files (first 10 MB of each) at levels 13–22 gives no corrupt output.
- Tests pass in debug, release and `no_std` builds. Miri passes with and without `std`.
- Six fuzzing runs of 60 s each, three of them with `-O`, found nothing.
- Compression ratios are unchanged. Speeds are within noise on a machine with background load.

### Second review

A separate review of the same commit ([Sol 6.2](pre-release-audit-sol.md)) was also checked. Its finding IDs are marked "S-" here.

| ID | Outcome |
|---|---|
| S-C1, S-H1, S-H2, S-H3, S-M1, S-M2 | Already fixed above, as H2, M4, M3, L3, M6 and L1. S-H1's own example is now a regression test. |
| S-C2 | **Real, and missed by this audit.** Safe code could put a decoder table in the wrong slot and read out of bounds (reproduced as a heap overflow). The slots are now private, so such code no longer compiles. |
| S-H4 | The README now uses a Git dependency, and the link to another crate's docs.rs page is gone. The name is still an open item. |
| S-M3 | Fixed. Binary-tree searches stop at the end of the block. 64 MiB of repeated text at level 13 takes 0.06 s instead of 1.4 s. Silesia output grows by at most 0.012%. |
| S-M4 | Fixed. A failed `compress` or `decompress` that reads stdin leaves an existing output file untouched. |
| S-M5 | Fixed. The differential fuzzer fails when `zstd` is missing or rejects our output. |
| S-L1 | Partly changed. Dictionaries are validated before their content is copied. ID 0 and raw dictionaries under 8 bytes are still accepted, because C `zstd` accepts them. |
| S-L2 | Fixed. Alphabets over 256 symbols are rejected. |
| S-L3 | Fixed. A hand-built frame now tests reuse of dictionary tables in the first block, and C `zstd` decodes it too. |
| README wording | Corrected for Miri, benchmark variance, threading, property tests and embedded targets. |

Each code fix has a regression test that failed first, except S-M5 (checked with a fake `zstd` that rejects
everything) and the S-L1 copy order.

### Third review (2026-12-04)

A whole-repo review of `ffdccef`. Its finding IDs are marked "R-" here. Each fix has a regression test that
failed against the unfixed code.

| ID | Outcome |
|---|---|
| R-1 | Fixed. `StreamDecoder::finish()` called while decoded output was still buffered put the decoder in the failed state, so that output was lost. It now returns `InvalidParameter` and the decoder stays usable. |
| R-2 | Fixed. With `--profile-cpu`, the CLI treated `-` as a file name. |
| R-3 | Fixed. File-to-file CLI runs wrote the destination in place, so a failed write left it truncated. They now use the staged output. |
| R-4 | Fixed. Caller mistakes (`window_log < 10`, skippable variant over 15, pledged-size mismatch, compressing after finish) were `CorruptData`, which maps to `io::ErrorKind::InvalidData`. They are now the new `InvalidParameter`, which maps to `InvalidInput`. |
| R-5 | Fixed. `decoder/literals.rs`, `decoder/mod.rs`, `tables/sequences.rs`, `profiling.rs` and `error.rs` had no unit tests. The unused `OFFSET_EXTRA_BITS` table, which was all zeros, is removed. |
| R-6 | Fixed. `--help` exited with status 1. |
| Workers | Fixes M1 and M2 fully. Jobs are now encoded as blocks of one frame. Each job loads part of the window before it as match history, in the same shares as the C library (1/8 of the window at the fastest levels, all of it at levels 19–22), and the whole window for long-distance matching. Jobs after the first start with fresh entropy tables and with every repeat offset marked unknown, so they never use one the decoder may not hold. Streaming with workers also writes one frame and keeps a window of history between batches. Jobs are at least four times as long as the history they load. |
| Worker panics | Fixed. A panic in a worker thread reached the caller as "compression worker thread panicked: Any { .. }". It is now re-raised with its own payload. A test-only marker makes the encoder panic in any job, and the thread-local `Compressor` stays usable afterwards. |
| Tests | With zstd 1.5.5, three conformance checks failed because that version accepts frames RFC 8878 forbids. Those checks now need zstd 1.5.6 or newer (1.5.6, 1.5.7 and 1.6.0 all reject the frames). As root, a CLI test failed because root can write read-only files. That check is now skipped when the file is still writable. |

**Also checked:** every `unsafe` site in `lz77.rs` was read, and no problems were found (this was "not covered"
in section 4). An interop run compressed 29,160 frames and checked each one by decoding it with zstd 1.5.5. It
covered levels −5 to 22, window logs 10, 11, 12 and 17, repeats at the window size ±2, long-distance matching,
raw dictionaries, and streaming in random chunks. There were no failures. A reused `Compressor` gives the same
bytes as a fresh one after errors and dictionary frames.

After the worker change, the same interop run with 4 workers compressed another 29,160 frames, checked with zstd
1.5.5 and 1.6.0, with no failures. A randomized unit test splits input into jobs of 1 byte to 20 KB with random
history lengths, worker counts, dictionaries, long-distance matching and stream batches. It passed 20,000 cases,
and fails if later jobs reuse the first job's repeat offsets. A new acceptance test decodes worker output with
`zstd -d`, and passes with zstd 1.5.5, 1.5.6 and 1.6.0. Fuzzing ran all seven targets for two minutes each
(about 9 million runs, including `-O` builds) with no findings. No fuzz target reaches the worker path, since
jobs are at least 256 KiB. Miri passes the library tests with and without default features.

On a 100 MB local corpus (Silesia was not reachable), 4 workers now lose 0–6% of the one-thread ratio, against
up to 51% before. Level 19 on a 24 MB source tarball went from 12.7 to 25.95, against 25.97 single-threaded.
Parallel speed-ups at levels 9 and above are smaller than before, because each job loads history and the
strongest levels need longer jobs. Inputs under four windows (32 MiB at level 19) use one thread, as with
C `zstd -T`.

### Open items

- **Crate name:** `zstd_rs` can't be published on crates.io. The owner needs to choose a name.
- **Personal email address (L10):** it is still in the history of five commits.
- **Research logs (L10):** `results.tsv`, `campaigns.tsv` and `docs/autoresearch-prompts.md` stay, because scripts use them.
- **Long-distance matching with workers:** one-shot jobs are at least a window long (128 MiB by default), so
  smaller inputs use one thread. Streaming ignores `workers` when long-distance matching is on, because it would
  buffer a window per worker.
- **Levels 20–22 (L5)** still use the level 19 settings.
- **Internal modules (H2)** are still `#[doc(hidden)] pub`, so outside code can call them.
- **Benchmark harness:** it always runs Rust first, reports no spread between runs, and does not check which
  files are in the corpus.
- **Not audited:** see "Not covered" in section 4.

## 1. Verdict

**Don't publish yet.** Most of this is solid engineering, and the decompressor is especially good.
But streaming compression at levels 13–22 can write a corrupt file and report success, so someone who
deletes the original loses data. One-shot `compress()` showed no corruption.

| Target | Must fix first |
|---|---|
| GitHub | C1 (corruption), H3 (licence file), and the overstated README claims in section 3 |
| crates.io | All of the above, H2 (out-of-bounds reads from safe code), and the crate name |

The name `zstd_rs` is not available: `zstd-rs` already exists on crates.io, which treats `-` and `_`
as the same. [README.md:22](../README.md?plain=1#L22) tells users to depend on `zstd_rs = "0.1"`.

| ID | Severity | Finding |
|---|---|---|
| C1 | Critical | Streaming compression at levels 13–22 can write corrupt frames |
| H1 | High | A debug-only safety net hides encoder bugs from tests and fuzzing |
| H2 | High | Safe public functions can read out of bounds |
| H3 | High | `LICENSE-APACHE` is not the Apache licence text |
| M1 | Medium | `workers > 1` output breaks a common C decoding pattern |
| M2 | Medium | Workers limit long-distance matching to 8 MiB |
| M3 | Medium | `Encoder` can lose data after a write error and still return `Ok` |
| M4 | Medium | Invalid offsets with some dictionaries and a small window |
| M5 | Medium | Streaming decode is very slow with large windows |
| M6 | Medium | `decompress_with_options` ignores the decompressor's limits |
| L1–L10 | Low | See below |

## 2. Findings

### Critical

#### C1. Streaming compression at levels 13–22 can write corrupt frames

[lz77.rs:1192](../src/encoder/lz77.rs#L1192), [lz77.rs:1412](../src/encoder/lz77.rs#L1412), [lz77.rs:1553](../src/encoder/lz77.rs#L1553)

**Cause.** These levels keep earlier positions in a sorted binary tree. When a comparison reaches the
end of the input buffered so far, the code guesses the sort order. Later input can prove the guess
wrong, which leaves the tree unsorted. Later searches then skip bytes they assume are equal and emit
false matches.

**Trigger.** With the Silesia corpus in `~/silesia`, this exits 0:

```bash
cat ~/silesia/nci | zstd_rs compress 19 - - > x.zst
```

`zstd -t x.zst` then reports a checksum mismatch, and `zstd_rs` can't decode the file either. The CLI is
not affected when given file paths, because it then uses one-shot compression. Appendix A.1 has a
self-contained program that needs no corpus.

**How often it happened:**

| Test | Corrupt results |
|---|---|
| Default `Encoder`, no flush, 12 Silesia files capped at 10 MB | L13–16: 0; L17–18: 1 each; L19–22: 2 each |
| Flush every 1000 bytes, 49 real files | L13: 0; L19: 16 |
| Synthetic flushed streams (A.1), 2000 per level | L12: 0; L13: 84; L15: 85; L19: 12 |
| One-shot `compress()`, 12 Silesia files | 0 at L13, 16, 18 and 19 |

With checksums off, all 16 of the L19 flushed files decoded without an error, to the wrong bytes.

**Fix.** Stop when a comparison reaches the limit, leaving both links as `BT_EMPTY`:

```rust
// lines 1412 and 1553: replace the `common >= cmp_limit || ...` expression
if common >= cmp_limit {
    break;
}
let go_left = unsafe { *data_ptr.add(cand + common) >= *data_ptr.add(pos + common) };

// line 1192: delete the `if u + common >= full_data.len()` branch and
// always run its `else` body, which writes BT_EMPTY to both links
```

In a scratch copy, this fixed every failing case that was re-run, including A.1 at levels 13, 15 and 19.
One-shot output sizes were identical and times about the same at levels 13, 16 and 19. The effect on
streaming compression ratio was not measured.

**Why the tests missed it.** H1 hides it from debug tests, Miri and default fuzzing. CI's release-mode
streaming tests stop at level 16 and use a few synthetic payloads
([acceptance.rs:718](../tests/acceptance.rs#L718), [stream.rs:2063](../src/stream.rs#L2063)). A 102,000-case
`fuzz_stream -O` run also missed it. Add release-mode streaming round trips of real files at levels
13–22, with and without flushes.

### High

#### H1. A debug-only safety net hides encoder bugs

[block.rs:428](../src/encoder/block.rs#L428), [block.rs:469](../src/encoder/block.rs#L469)

When debug assertions are on, the encoder checks its own output and silently replaces bad sequences with
literals. Release builds don't. Debug tests, Miri and default `cargo fuzz` therefore test a safer encoder
than the one users get.

**Proof.** In a scratch copy, some matches were deliberately made one byte too long, by adding
`+ (len == 12) as usize` to the return value at [lz77.rs:2405](../src/encoder/lz77.rs#L2405).

| Check | Result with the planted bug |
|---|---|
| Debug tests | 173 of 174 pass; the one failure is a size check |
| `cargo fuzz run fuzz_roundtrip` | 1,002,209 runs, no failure |
| `cargo fuzz run fuzz_diff_zstd` | 2,166 runs, no failure |
| Release tests | 17 of 174 fail |
| `fuzz_roundtrip` with `-O` | Crashes |

**Fix.** Make the check panic instead of repairing the output, and also fuzz with `-O`.

#### H2. Safe public functions can read out of bounds

[lz77.rs:2048](../src/encoder/lz77.rs#L2048), [lz77.rs:2358](../src/encoder/lz77.rs#L2358)

`pos + 4 > data.len()` wraps around for very large `pos`, so the bounds check passes. The `// SAFETY:`
comments on `load_u32` and `load_u64` say that all internal callers check bounds, but these functions are
reachable from safe outside code through `#[doc(hidden)] pub` modules.

**Triggers**, all memory faults under AddressSanitizer:

- `find_match(&data, usize::MAX - 2)` (Appendix A.2)
- `skip(&data, usize::MAX - 6, 50)` at levels 5 and 10
- `parse_ranges` with `start = usize::MAX - 3`
- a `MatchConfig` with `hash_log = 0` or `chain_log = 0`

No route to this was found through `compress`, `decompress` or the rest of the documented API.

**Fix.** Make the module `pub(crate)`, or put it behind an internals feature, since tests and fuzz targets
use it. Otherwise use overflow-safe bounds checks and validate the configuration.

#### H3. `LICENSE-APACHE` is not the Apache licence text

[LICENSE-APACHE:85](../LICENSE-APACHE#L85)

The file is a reworded version. For example, the official "contributory patent infringement" became
"indirect patent infringement", and other sections, such as section 9, also differ.

**Fix.** Replace it with the official Apache-2.0 text.

### Medium

#### M1. `workers > 1` output breaks a common C decoding pattern

[frame.rs:199](../src/frame.rs#L199)

The output is several frames rather than one. This is valid and documented, and `zstd -d` handles it.
But C programs often call `ZSTD_getFrameContentSize`, allocate that much, then call `ZSTD_decompress`.

**Trigger.** Compress 8,000,000 bytes at level 3 with `workers(4)`. The first frame reports 1,000,000 bytes,
so the C pattern fails with "Destination buffer is too small". C's own multi-threaded output is one frame.

**Fix.** Warn about this pattern explicitly in the docs, or emit one frame.

#### M2. Workers limit long-distance matching to 8 MiB

[frame.rs:194](../src/frame.rs#L194)

With workers on, the input is split into independent jobs of at most 8 MiB, so repeats further apart than
that are never found.

**Trigger.** 20 MB of random data repeated twice, level 3, long-distance matching on:

| Compressor | Output |
|---|---|
| `zstd_rs`, 1 worker | 20,002,326 bytes |
| `zstd_rs`, 4 workers | 40,000,988 bytes |
| C `zstd --long=27 -T4` | 20,022,973 bytes |

**Fix.** Use larger or overlapping jobs, or document or reject the combination.

#### M3. `Encoder` can lose data after a write error and still return `Ok`

[stream.rs:1680](../src/stream.rs#L1680), [stream.rs:1694](../src/stream.rs#L1694)

Compressed bytes are removed from the internal buffer before the writer accepts them. If the writer fails
once and the caller retries, those bytes are gone.

**Trigger.** A writer that returns `WouldBlock` once. `finish()` returns `Ok`, and decoding the result
gives `CorruptData` (Appendix A.3).

**Fix.** Keep unsent bytes until they are written, or mark the encoder as failed.

#### M4. Invalid offsets with some dictionaries and a small window

[lz77.rs:2698](../src/encoder/lz77.rs#L2698), [lz77.rs:2722](../src/encoder/lz77.rs#L2722)

Repeat offsets loaded from a formatted dictionary are never checked against the window size.

**Trigger.** A dictionary with repeat offsets of 5000 and `window_log(10)`. One-shot output at levels 5, 6,
8, 10 and 12 is rejected by both `zstd_rs` and libzstd's streaming decoder. Streaming with a flush also
fails in `zstd_rs`, at levels up to 13. This needs an unusual dictionary.

**Fix.** Reject repeat offsets larger than the window.

#### M5. Streaming decode is very slow with large windows

[stream.rs:1389](../src/stream.rs#L1389)

The decoder shifts its whole history buffer far too often, about 60 times more copying than output.

**Trigger.** A 262 KB input with a 128 MiB window and 8 GiB of output copies 474 GiB and takes 12 s of CPU.
Legitimate `zstd --long=27` files are affected too.

**Fix.** Allow spare space equal to the window size, or use a ring buffer.

#### M6. `decompress_with_options` ignores the decompressor's limits

[frame.rs:615](../src/frame.rs#L615)

**Trigger.** Set a 1 KiB output limit and window log 10 on a `Decompressor`. `decompress` rejects a 50 MiB
frame, but `decompress_with_options` with default options returns all 50 MiB (Appendix A.4).

**Fix.** Apply the stricter of the two limits, or document that the options replace them.

### Low

| ID | Location | Problem and trigger | Fix |
|---|---|---|---|
| L1 | [stream.rs:1050](../src/stream.rs#L1050) | Decoded bytes are dropped when an error follows in the same call. A 26,000-byte frame followed by 8 zero bytes delivers only 16,384 bytes; `zstd -dc` delivers all of them *(subagent)*. | Return the bytes first and the error on the next call |
| L2 | [frame.rs:660](../src/frame.rs#L660) | Calling `decompress` from a thread-local destructor can abort the process. | Use `try_with` |
| L3 | [sequences.rs:998](../src/decoder/sequences.rs#L998) | One valid dictionary position is rejected. A hand-built frame that libzstd decodes fails here; 26,800 ordinary libzstd dictionary frames decoded correctly *(subagent)*. | Change `>=` to `>`, and check the streaming path too |
| L4 | [lz77.rs:875](../src/encoder/lz77.rs#L875) | Streaming with a small window is about 100 times slower: 1 MiB at level 19 with `window_log` 10 takes 3.0 s, against 0.03 s one-shot. | Cap table sizes by `window_log` |
| L5 | [lz77.rs:122](../src/encoder/lz77.rs#L122) | Levels 20–22 use level 19's settings, while the README says "Full level range". | Document it, or add real settings |
| L6 | [tests/acceptance.rs](../tests/acceptance.rs) | All 30 interop tests pass when `zstd` is not installed. CI doesn't install it on Windows; whether the image includes it was not checked. | Fail in CI when `zstd` is missing |
| L7 | [integration.rs:1810](../tests/integration.rs#L1810) | The test asserts that 4 threads beat 1 on wall-clock time, so it may fail on a busy machine. | Remove the timing assertion |
| L8 | [CLAUDE.md](../CLAUDE.md) | It says XXHash-32 and has old test counts, layout and levels. | Update it |
| L9 | [benchmarking.md:81](benchmarking.md?plain=1#L81), [level-subsystem-baselines.md:115](level-subsystem-baselines.md?plain=1#L115) | The first has a command missing `--features cli`; the second claims 124–144% decompression speed *(subagent)*. | Correct both |
| L10 | Repository | `lzw.py`, `results.tsv`, `campaigns.tsv` and `docs/autoresearch-prompts.md` are tracked. Five commits carry a personal email address. | Remove the files, and decide whether the address should stay public |

## 3. Benchmark and claims audit

**The single-threaded performance claims hold. The multi-threaded ones are misleading. The safety claims
mostly hold, but the fuzzing claim has no evidence behind it.**

Benchmarks were re-run once on this commit (Silesia, Apple M1 Max, `--min-ms 3000`), with some background
load. Small differences are noise.

| Claim | Verdict |
|---|---|
| Single-threaded speed and ratio | **Holds.** Ratios match exactly, and speeds are consistent with the README. The comparison with C is fair for levels 1–16. |
| Multi-threaded speed of 260% and 249% of C | **Misleading.** See the table below. |
| Multi-threading costs about 2–3% in ratio | **Understated.** The README's own figures give 2.7–3.7%. |
| Negative levels beat C's ratio by 9% | **Not like for like.** C stores raw literals there, while `zstd_rs` compresses them *(subagent)*. Its decompression speed is 66–71% of C's at those levels, which the prose summary leaves out. |
| Full level range to 22 | **Misleading.** See L5. |
| Miri-verified `unsafe` | **Holds** for the library tests. Inputs are shrunk under Miri, no library test uses long-distance matching or workers *(subagent)*, and H1 hides encoder errors. |
| 15.6M clean fuzz executions | **Unbacked.** There is no log or corpus in git, and H1 weakens any such run ([README.md:207](../README.md?plain=1#L207), [CHANGELOG.md:33](../CHANGELOG.md?plain=1#L33), [release-plan.md:15](release-plan.md?plain=1#L15)). |
| Never panics on untrusted input | **No counterexample found** in the decoder. |
| Defends against zip bombs | **Opt-in.** Default `decompress` turned 16 KB into 512 MiB. `decompress_with_limit` works. |
| RFC 8878 compliant | **Mostly.** The exceptions are C1, M4 and L3. |
| Two-way interop with C | **Holds** with `zstd` 1.5.7, but see L6. |
| Cross-platform CI | **Partly.** CI runs no Miri, fuzzing, 32-bit or big-endian tests, and has no true `no_std` target. Wasm is only type-checked, and the `std` integration suites run only in release mode. |

C's default job size is too large to split most of these files across threads. With 1 MiB jobs for C,
most of the advantage disappears:

| Level | README: speed vs C | Re-run, C defaults | Re-run, C with 1 MiB jobs |
|---|---|---|---|
| 1 | 102% | 104% | 94% |
| 3 | 260% | 266% | 93% |
| 5 | 249% | 253% | 106% |

C still compresses better with 1 MiB jobs: 3.178 against 3.081 at level 3.

## 4. What checked out clean

- **Decoder memory safety:** every `unsafe` block in the block decoder, Huffman and FSE code was read.
  2.7M hostile calls under AddressSanitizer, with overflow checks, gave no memory errors or panics.
- **Decoder against libzstd** *(subagent)*: about 150,000 differential cases, 900,000 mutated dictionaries
  and 3,300 spliced-frame tests for leaked state were clean. L1 and L3 came from separate targeted tests.
- **Fuzzing:** all five targets ran for 90 s each. Four ran again with `-O`, for 2.3M executions. No failures.
- **One-shot compression:** clean at every tested level, including 25,600 cases at levels 13–19 *(subagent)*.
  Real 4.7 GB inputs round-trip at levels 1 and 5.
- **Streaming compression at levels −5 to 12:** 30,000 cases *(subagent)*, no failures.
- **Portability:** Miri passes 61 of 61 library tests on ARM64, x86-64, 32-bit x86 and big-endian s390x, and
  57 of 57 with `no_std`.
- **Other code:** checksums, the `no_std` `OnceLock`, and reusing a match finder with a shorter buffer.
  The README's "XXHash-64/32" means the low 32 bits of XXH64, which is correct.
- **Build:** 174 of 174 tests pass in debug and release, Clippy is clean, and `cargo package` verifies *(subagent)*.

**Not covered:** the roughly 100 `unsafe` sites in `lz77.rs` were stress-tested but not read one by one.
Worker-thread panics and reusing a `Compressor` after an error were not tested. (The third review, above,
has since read the `lz77.rs` sites and tested both.)

## Appendix: reproductions

Each program needs only `zstd_rs` as a path dependency. Build with `--release`.

### A.1 Streaming corruption (C1)

Pass a level as the argument. Level 13 reports 84 of 2000 streams; with the fix it reports 0.

```rust
use std::io::Write;
use zstd_rs::{decompress, CompressOptions, Encoder};

fn main() {
    let level: i32 = std::env::args().nth(1).unwrap().parse().unwrap();
    let mut bad = 0;
    for seed in 1..=2000u64 {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x >> 33 };
        let options = CompressOptions::new().level(level).window_log(17);
        let mut encoder = Encoder::with_options(Vec::new(), options).unwrap();
        let mut data = Vec::new();
        for _ in 0..400 {
            let len = 8 + next() % 24;
            let record: Vec<u8> = (0..len).map(|_| b'0' + (next() & 1) as u8).collect();
            encoder.write_all(&record).unwrap();
            encoder.flush().unwrap();
            data.extend_from_slice(&record);
        }
        let frame = encoder.finish().unwrap();
        if decompress(&frame).ok().as_deref() != Some(&data[..]) { bad += 1; }
    }
    println!("level {level}: {bad}/2000 streams do not round-trip");
}
```

### A.2 Out-of-bounds read from safe code (H2)

This may appear to run normally. Build it with nightly and `RUSTFLAGS=-Zsanitizer=address` to see the
`heap-buffer-overflow` report.

```rust
#![forbid(unsafe_code)]
use zstd_rs::encoder::lz77::{MatchConfig, MatchFinder};

fn main() {
    let data = vec![7u8; 5000];
    let mut finder = MatchFinder::new(&MatchConfig::for_level(5));
    std::hint::black_box(finder.find_match(&data, usize::MAX - 2));
}
```

### A.3 Data lost after a write error (M3)

Prints `Err(CorruptData(..))`, although `finish()` returned `Ok`.

```rust
use std::io::{self, Write};
use zstd_rs::{decompress, Encoder};

struct Flaky { out: Vec<u8>, calls: usize }
impl Write for Flaky {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.calls == 2 { return Err(io::ErrorKind::WouldBlock.into()); }
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn main() {
    let mut x = 1u64;
    let data: Vec<u8> = (0..600_000).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
    let mut encoder = Encoder::new(Flaky { out: vec![], calls: 0 }, 3).unwrap();
    let mut pos = 0;
    while pos < data.len() {
        let end = (pos + 50_000).min(data.len());
        if let Ok(n) = encoder.write(&data[pos..end]) { pos += n; } // retry on WouldBlock
    }
    let writer = encoder.finish().unwrap(); // Ok
    println!("{:?}", decompress(&writer.out).map(|d| d == data));
}
```

### A.4 Ignored limits (M6)

The first call is rejected. The second returns `Ok(52428800)`.

```rust
use zstd_rs::{compress, DecompressOptions, Decompressor};

fn main() {
    let bomb = compress(&vec![0u8; 50 << 20], 3).unwrap();
    let mut d = Decompressor::new().with_max_output_size(1024).with_max_window_log(10);
    println!("{:?}", d.decompress(&bomb).map(|v| v.len()));
    println!("{:?}", d.decompress_with_options(&bomb, &DecompressOptions::new()).map(|v| v.len()));
}
```
