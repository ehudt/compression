# Release & Post-v0.1.0 Plan

Actionable end-to-end checklist to review, finalize, publish, and evolve this pure-Rust Zstandard crate.

---

## Completed Pre-Release Work

- [x] **Core engine & productization (Phases 2–3E on `main`):** Full level range `1..=22`, ARM64 NEON + `x86_64` SSE2 + SWAR tag matching, concatenated & skippable frames, raw & formatted dictionaries, streaming `StreamEncoder`/`StreamDecoder` + `Encoder`/`Decoder`, resource/OOM limits, cross-platform CI (`7a2a2cc`).
- [x] **`no_std` + `alloc` support (`098a9f0`):** Default `std` feature, `no_std` + `alloc` library build, `wasm32-unknown-unknown` `no_std` verified, CI job added.
- [x] **RFC 8878 golden & malformed decode conformance (`c4d55a7`):** `tests/conformance.rs` cross-checked against `zstd 1.5.7`, plus Huffman 4-stream/zero-regen/weight-range & mid-frame FCS fixes.
- [x] **Negative fast levels (`-5..=-1`), LDM (`--long`), and multi-threading (`88e20dc`):** Ultra-fast negative levels, 64-byte rolling-hash LDM up to 128 MiB window, bounded-memory `std::thread::scope` parallel compression (`CompressOptions::workers`), two-way `zstd 1.5.7` interop & speedup tests.
- [x] **`miri` & `cargo-fuzz` burn-in (`518315b`):**
  - `cargo +nightly miri test --lib` (`std` 60/60 + `no_std`) — **0 UB**.
  - 5-target ASan + libFuzzer burn-in (`fuzz_decompress`, `fuzz_roundtrip`, `fuzz_diff_zstd`, `fuzz_stream`, `fuzz_dict`) — **15.6M+ executions, 0 crashes/panics/OOMs/UB**.
- [x] **In-process C `libzstd` benchmark comparison (`5310bfc`):** Standalone `benches/c_zstd_compare/` crate (`zstd-safe 7.4.2` / C `libzstd 1.6.0`), excluded from `cargo package --list`, verified on Silesia (Apple M1 Max, levels `-3, -1, 1, 2, 3, 5, 9, 13, 16` + 10-worker MT), `README.md` & `docs/level-subsystem-baselines.md` updated.
- [x] **MSRV 1.88 & release metadata:** Verified `cargo +1.88.0 check` across `--lib`, `--no-default-features --lib`, and `--all-targets`; added MSRV CI job, `[package.metadata.docs.rs]`, and updated `CHANGELOG.md`.

---

## Phase A — Final Pre-Review Decisions & API Polish (On `pre-release-complete`)

Resolve these product/SemVer decisions **before** opening the review PR so reviewers see the exact public crate surface:

- [ ] **Choose crates.io package name:** `zstd-rs` is already taken on crates.io (and crates.io treats `_` and `-` as identical), so `zstd_rs` cannot be published under its current name. Pick an available crate name and update `Cargo.toml`, `README.md`, `CHANGELOG.md`, `src/lib.rs`, tests, examples, and benches.
- [ ] **Finalize public API & SemVer surface (`src/lib.rs`, `src/error.rs`):**
  - Re-export `ZstdError` (and optionally `Result`) at crate root?
  - Mark `ZstdError` as `#[non_exhaustive]` so adding error variants later is non-breaking?
  - Decide module visibility: keep internal modules (`decoder`, `encoder`, `frame`, `fse`, `huffman`, `tables`, `xxhash`, `profiling`) `pub mod`, mark low-level modules `#[doc(hidden)]`, or restrict to `pub(crate)`?
- [ ] **CLI binary packaging (`src/main.rs`):** Keep `[[bin]]` in the published crate, gate it behind an optional `cli` feature, or move it to `examples/`?
- [ ] **License:** Keep MIT-only or dual-license `MIT OR Apache-2.0`?

---

## Phase B — Automated & Manual Review Gate (PR `pre-release-complete` → `main`)

**This is where manual and automated reviews fit:** right after Phase A locks down the public API/name, and **before** merging to `main` or tagging `v0.1.0`.

### B.1 — Push Branch & Open PR (Cross-Platform CI Gate)
- [ ] Push `pre-release-complete` to `origin` and open a PR against `main`.
- [ ] Verify **all 7 CI jobs** pass cleanly on the PR:
  - `ubuntu-latest` (`x86_64`, SSE2 `match_tags_16` + `zstd` interop)
  - `macos-latest` (`aarch64`, NEON + `zstd` interop)
  - `windows-latest` (`x86_64`, MSVC + SSE2)
  - `wasm32-unknown-unknown` (`std` + `no_std`)
  - `lint` (`rustfmt`, `clippy --all-targets`, `no_std` clippy/tests, `rustdoc -D warnings`)
  - `profiling` (`--features profiling`)
  - `msrv` (Rust `1.88.0`, `std` + `no_std`)

### B.2 — Automated Reviews
- [ ] **Multi-angle automated code & security review** on the PR diff (`main..pre-release-complete`):
  - Unsafe & soundness audit (all `unsafe` blocks, `no_std` `OnceLock`, wildcopy bounds, SIMD intrinsics).
  - Public API & rustdoc ergonomics audit.
  - Concurrency & bounded-memory review (`compress_chunks_parallel`, `StreamEncoder` parallel batching).
  - RFC 8878 spec compliance & edge-case review (`tests/conformance.rs`, LDM `LdmGapSink`).
- [ ] **Automated dependency & packaging hygiene:**
  - `cargo package --list` (verify zero stray `fuzz/`, `benches/c_zstd_compare/`, `docs/`, or corpus files).
  - `cargo publish --dry-run` (verify tarball builds cleanly in isolation).
  - Optional: `cargo audit` (if installed) and `RUSTFLAGS="-Z sanitizer=address" cargo +nightly test --release` on Linux/macOS.

### B.3 — Manual Review (Human Sign-Off)
Focused high-leverage review areas:
- [ ] **Public API contract:** `src/lib.rs`, `src/error.rs`, `src/stream.rs` (`CompressOptions`, `DecompressOptions`, `StreamEncoder`, `StreamDecoder`, `Encoder`, `Decoder`), `src/frame.rs` (`Compressor`, `Decompressor`), `src/dict.rs` (`Dictionary`).
- [ ] **Safety-critical `unsafe` blocks:** `src/lib.rs` (`once::OnceLock`), `src/decoder/sequences.rs`, `src/huffman.rs`, `src/fse.rs`, `src/encoder/lz77.rs`.
- [ ] **New Milestone 1–5 logic:** `no_std` feature gating, Huffman conformance fixes, negative fast levels (`-5..=-1`), LDM rolling hash + `LdmGapSink`, multi-threaded wave scheduler.
- [ ] **External-facing docs:** `README.md`, `CHANGELOG.md`, `Cargo.toml` metadata, and crate-level rustdoc (`cargo doc --no-deps --open`).
- [ ] Address all automated + manual review findings on `pre-release-complete` and confirm CI stays green.

---

## Phase C — Merge, Tag & Publish `v0.1.0`

- [ ] Set final release date in `CHANGELOG.md`.
- [ ] Merge `pre-release-complete` → `main` and confirm CI is green on `main`.
- [ ] Run final local pre-publish check on clean `main`:
  ```bash
  cargo package --list
  cargo publish --dry-run
  ```
- [ ] Tag and publish to crates.io:
  ```bash
  git tag -a v0.1.0 -m "v0.1.0: Initial pure-Rust Zstandard release"
  git push origin v0.1.0
  cargo publish
  ```
- [ ] Verify the crate page on crates.io and confirm the `docs.rs` documentation build succeeds.
- [ ] Create a GitHub Release for `v0.1.0` from `CHANGELOG.md`.
- [ ] Clean up merged local & remote feature branches (`phase2-architecture`, `autoresearch-*`, `phase3*`, `pre-release-complete`).

---

## Post-`v0.1.0` Roadmap (v0.2+)

- [ ] Capture `x86_64` Linux in-process C `libzstd` vs `zstd_rs` benchmark numbers and add them to `README.md`.
- [ ] Targeted speed follow-ups (from `ideas.md`):
  - `ZSTD_ROW_HASH_CACHE` for Greedy/Lazy (L5–12)
  - True 3-byte hashing (`PRIME3BYTES`) for Optimal BT (L18–19)
  - `rep1` zero-literal chaining + treeless Huffman reuse heuristic for Fast/DFast (L1–4)
- [ ] Single-frame overlapped multi-threaded compression (bringing MT ratio within `<0.2%` of single-threaded).
