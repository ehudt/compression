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

- [ ] Extend `fuzz/` targets (or add a `fuzz_stream` / `fuzz_dict` target) so streaming chunk splits and dictionary decoding are exercised under libFuzzer.
- [ ] Run nightly fuzzing burn-in (minimum 10–30 minutes per target):
  ```bash
  cargo +nightly fuzz run fuzz_decompress -- -max_total_time=600
  cargo +nightly fuzz run fuzz_roundtrip -- -max_total_time=600
  cargo +nightly fuzz run fuzz_diff_zstd -- -max_total_time=600
  ```
- [ ] Run `miri` on small unit tests to verify strict provenance, alignment, and aliasing invariants:
  ```bash
  cargo +nightly miri test --lib
  ```
- [ ] Add regression tests in `tests/integration.rs` for any crash or edge case discovered.

---

## Step 3 — In-Process `libzstd` Benchmark Comparison

`examples/silesia_bench.rs` currently compares `zstd_rs` in-process against the system `zstd 1.5.7` CLI binary.

- [ ] Add a standalone dev/bench comparison against in-process C `libzstd` (e.g., via `zstd-safe` in a separate bench workspace or optional example so runtime dependencies stay unchanged).
- [ ] Capture apples-to-apples in-process Silesia numbers (ratio, compression MB/s, decompression MB/s across levels `1, 2, 3, 5, 9, 13, 16`) on both `aarch64` (Apple Silicon) and `x86_64` (Linux).
- [ ] Update `README.md` with the verified in-process C `libzstd` vs `zstd_rs` table and exact hardware/methodology notes.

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

1. **`no_std` + `alloc` support:** Gate `std::io` adapters behind the default `std` feature so core `compress`/`decompress` and streaming chunk APIs work in WASM, kernels, and embedded environments.
2. **Official Facebook `zstd` decode test corpus:** Vendor or fetch `zstd`'s `tests/files/` golden and malformed-frame suite into CI.
3. **Multi-threaded frame compression (`-T0` style):** Parallel block/job compression with bounded memory for multi-core throughput.
4. **Negative fast levels (`-1` to `-5`) & long-distance matching (`--long`):** Ultra-fast low-ratio mode and large-window (`>8 MiB`) deduplication.
5. **Targeted speed follow-ups (from `ideas.md`):**
   - `ZSTD_ROW_HASH_CACHE` for Greedy/Lazy (L5–12)
   - True 3-byte hashing (`PRIME3BYTES`) for Optimal BT (L18–19)
   - `rep1` zero-literal chaining + treeless Huffman reuse heuristic for Fast/DFast (L1–4)
