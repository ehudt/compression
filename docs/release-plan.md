# Release & Post-v0.1.0 Plan

Actionable checklist to validate, publish, and evolve `zstd_rs` now that Phases 2–3E are complete on `main`.

---

## Step 1 — Push `main` & Verify Cross-Platform CI

`main` is currently ahead of `origin/main` with Phases 3A–3E.

- [ ] Push `main` to `origin` to trigger `.github/workflows/ci.yml`.
- [ ] Verify all CI jobs pass cleanly:
  - `ubuntu-latest` (`x86_64`, SSE2 `match_tags_16` path + `zstd` interop)
  - `macos-latest` (`aarch64`, NEON path + `zstd` interop)
  - `windows-latest` (`x86_64`, MSVC + SSE2 path)
  - `wasm32-unknown-unknown` (portable SWAR fallback + 32-bit `usize` check)
  - `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `cargo doc --no-deps`, and `--features profiling`
- [ ] Fix any platform-specific or formatting issues uncovered by CI before tagging.

---

## Step 2 — Fuzzing & `miri` Burn-In (Covering Phases 3C & 3D)

Phases 3C (dictionaries, concatenated & skippable frames) and 3D (streaming `StreamEncoder`/`StreamDecoder`, `Encoder`/`Decoder`) landed after the Phase 3B audit.

- [x] Extend `fuzz/` targets (`fuzz_stream` and `fuzz_dict`) so streaming chunk splits and dictionary decoding are exercised under libFuzzer.
- [x] Run nightly fuzzing burn-in across all 5 targets (5 minutes / 15.6M+ total ASan-instrumented executions, 0 crashes/OOMs/UB):
  ```bash
  cargo +nightly fuzz run fuzz_decompress -- -max_total_time=300
  cargo +nightly fuzz run fuzz_roundtrip -- -max_total_time=300
  cargo +nightly fuzz run fuzz_diff_zstd -- -max_total_time=300
  cargo +nightly fuzz run fuzz_stream -- -max_total_time=300
  cargo +nightly fuzz run fuzz_dict -- -max_total_time=300
  ```
- [x] Run `miri` on library unit tests (60/60 `std` + `no_std` tests clean, zero UB):
  ```bash
  cargo +nightly miri test --lib
  ```
- [x] Add regression tests in `tests/conformance.rs` and `tests/integration.rs` for edge cases discovered during conformance audit and hardening.

---

## Step 3 — In-Process `libzstd` Benchmark Comparison

`examples/silesia_bench.rs` compares `zstd_rs` in-process against the system `zstd 1.5.7` CLI binary; `benches/c_zstd_compare/` now provides a standalone apples-to-apples in-process comparison against C `libzstd` (`zstd-safe`).

- [x] Add a standalone dev/bench comparison against in-process C `libzstd` (`benches/c_zstd_compare/` via `zstd-safe`, excluded from `cargo package --list` so runtime dependencies stay unchanged).
- [x] Capture apples-to-apples in-process Silesia numbers (ratio, compression MB/s, decompression MB/s across levels `-3, -1, 1, 2, 3, 5, 9, 13, 16` + 10-worker multi-threaded) on `aarch64` (Apple M1 Max). *(Optional follow-up: capture `x86_64` Linux numbers as well.)*
- [x] Update `README.md` with the verified in-process C `libzstd 1.6.0` vs `zstd_rs` table and exact hardware/methodology notes.

---

## Step 4 — Publish `v0.1.0`

- [ ] Check crate name availability on [crates.io](https://crates.io) (note: crates.io treats `_` and `-` as equivalent; verify `zstd_rs` / `zstd-rs` availability or choose a distinct name if taken).
- [ ] Verify package contents and dry-run publish:
  ```bash
  cargo package --list
  cargo publish --dry-run
  ```
- [ ] Tag and publish:
  ```bash
  git tag -a v0.1.0 -m "v0.1.0: Initial pure-Rust Zstandard release"
  git push origin v0.1.0
  cargo publish
  ```
- [ ] Clean up merged local feature branches (`phase2-architecture`, `autoresearch-*`, `phase3*`).

---

## Step 5 — Post-`v0.1.0` Roadmap (v0.2+)

Prioritized follow-up features after the initial release:

- [x] **1. `no_std` + `alloc` support:** Gate `std::io` adapters behind the default `std` feature so core `compress`/`decompress` and streaming chunk APIs work in WASM, kernels, and embedded environments.
- [x] **2. Official Facebook `zstd` decode test corpus:** Comprehensive RFC 8878 golden and malformed-frame conformance suite (`tests/conformance.rs`) verified against `zstd 1.5.7` in CI.
- [x] **3. Multi-threaded frame compression (`-T0` style):** Bounded-memory parallel chunk compression (`CompressOptions::workers(usize)`) via `std::thread::scope` with zero extra runtime dependencies.
- [x] **4. Negative fast levels (`-1` to `-5`) & long-distance matching (`--long`):** Ultra-fast accelerated mode (`-5..=-1`) and large-window (`window_log` up to `27` / 128 MiB) rolling-hash LDM (`CompressOptions::long_distance_matching(true)`).
- [ ] **5. Targeted speed follow-ups (from `ideas.md`):**
   - `ZSTD_ROW_HASH_CACHE` for Greedy/Lazy (L5–12)
   - True 3-byte hashing (`PRIME3BYTES`) for Optimal BT (L18–19)
   - `rep1` zero-literal chaining + treeless Huffman reuse heuristic for Fast/DFast (L1–4)
