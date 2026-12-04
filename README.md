# zstd_rs

A pure-Rust implementation of the [Zstandard (RFC 8878)](https://datatracker.ietf.org/doc/html/rfc8878)
compression algorithm, written from scratch with zero C/FFI dependencies.

> [!NOTE]
> **Status:** Experimental, AI-assisted pet project and engineering showcase — **not actively maintained** for production use. For supported production workloads, use [`zstd`](https://crates.io/crates/zstd) (C `libzstd` / `libzstd-rs-sys`) or [`ruzstd`](https://crates.io/crates/ruzstd). Dual-licensed MIT / Apache-2.0; forks and reuse are welcome.

## Features

- **Pure Rust, `no_std` + `alloc` capable** — no C compiler, `libzstd`, or FFI bindings required (default build depends only on `thiserror`); disable default `std` feature (`default-features = false`) for `no_std` + `alloc` targets with pointer-width atomics (`wasm32-unknown-unknown`, kernels, embedded). Compiles cleanly on `x86_64`, `aarch64`, Windows, macOS, Linux, and WASM.
- **RFC 8878 compliant** — full frame and block format (raw, RLE, and compressed blocks), 1-stream and 4-stream canonical Huffman literals (including treeless reuse), FSE sequences (predefined, RLE, custom compressed, and repeat modes), repeat offsets, and XXHash-64/32 content checksums.
- **Multi-frame & skippable frames** — seamlessly decodes concatenated zstd frames and skips RFC 8878 §3.1.2 skippable frames (`0x184D2A50..=0x184D2A5F`), with `write_skippable_frame` for emitting custom metadata.
- **Raw & formatted dictionaries** — supports both raw content prefix dictionaries and RFC 8878 §5 formatted dictionaries (`Dictionary::parse`, pre-populated Huffman/FSE tables, initial repeat offsets, and `Dictionary_ID` validation).
- **Streaming `Read`/`Write` & buffer-to-buffer APIs** — bounded sliding-window `StreamEncoder`/`StreamDecoder` (available in `no_std` + `alloc`) plus ergonomic `std::io` adapters (`Encoder`, `AutoFinishEncoder`, `Decoder`) and `CompressOptions`/`DecompressOptions` builders.
- **Full level range (`-5..=-1`, `1..=22`), LDM & multi-threading** — ultra-fast negative levels (`-5..=-1`, mirroring `zstd --fast=1..5`), Fast/DFast hash tables (L1–4), row-based Greedy/Lazy/Lazy2 matchers (L5–12) with ARM64 NEON, `x86_64` SSE2, and portable SWAR tag matching, deferred binary-tree `BtLazy2` (L13–15), dynamic-entropy Optimal BT parsing (L16–22; levels 20–22 currently use the level 19 settings), optional long-distance matching (`CompressOptions::long_distance_matching(true)` up to 128 MiB window), and bounded-memory multi-threaded compression (`CompressOptions::workers(usize)` via `std::thread::scope`, zero extra dependencies).
- **Untrusted-input resource limits** — capped upfront pre-allocation against crafted `Frame_Content_Size` headers, configurable `max_window_log` (default 27 / 128 MiB), and opt-in output caps against zip bombs (`max_output_size` / `decompress_with_limit`). Plain `decompress` does not cap its output.

## Quick Start

Add `zstd_rs` to your `Cargo.toml` (MSRV: **Rust 1.88**, Edition 2024):

```toml
[dependencies]
zstd_rs = { git = "https://github.com/ehudt/compression" }

# For no_std + alloc environments (WASM, kernels, embedded):
# zstd_rs = { git = "https://github.com/ehudt/compression", default-features = false }
```

### One-shot compression and decompression

```rust
use zstd_rs::{compress, decompress};

fn main() -> zstd_rs::Result<()> {
    let original = b"Hello, world! Pure-Rust Zstandard compression.";
    let compressed = compress(original, 3)?;
    let decompressed = decompress(&compressed)?;
    assert_eq!(decompressed, original);
    Ok(())
}
```

### Reusable `Compressor` and `Decompressor` contexts

Reuse internal match-finder tables and scratch buffers across calls to avoid per-frame allocations:

```rust
use zstd_rs::{Compressor, Decompressor};

fn main() -> zstd_rs::Result<()> {
    let mut comp = Compressor::new();
    let mut decomp = Decompressor::new();
    let mut compressed = Vec::new();
    let mut recovered = Vec::new();

    for payload in [b"first frame payload".as_slice(), b"second frame payload"] {
        comp.compress_into(payload, 5, &mut compressed)?;
        decomp.decompress_into(&compressed, &mut recovered)?;
        assert_eq!(recovered, payload);
    }
    Ok(())
}
```

### Streaming `Encoder` (`Write`) and `Decoder` (`Read`)

```rust
use std::io::{Read, Write};
use zstd_rs::{CompressOptions, Decoder, DecompressOptions, Encoder};

fn main() -> std::io::Result<()> {
    let enc_opts = CompressOptions::new()
        .level(5)
        .content_checksum(true)
        .window_log(18);

    let mut encoder = Encoder::with_options(Vec::new(), enc_opts)?;
    encoder.write_all(b"streaming zstd frame in bounded memory")?;
    let compressed = encoder.finish()?;

    let dec_opts = DecompressOptions::new()
        .max_window_log(22)
        .max_output_size(64 * 1024);

    let mut decoder = Decoder::with_options(&compressed[..], dec_opts);
    let mut decompressed = Vec::new();
    decoder.read_to_end(&mut decompressed)?;
    assert_eq!(decompressed, b"streaming zstd frame in bounded memory");
    Ok(())
}
```

### Dictionary compression and decompression

```rust
use zstd_rs::{Dictionary, compress_with_dict, decompress_with_dict};

fn main() -> zstd_rs::Result<()> {
    // Accepts either raw prefix bytes or a formatted RFC 8878 §5 dictionary (`zstd --train`).
    let dict = Dictionary::parse(b"{\"service\":\"billing\",\"region\":\"us-east-1\",\"status\":")?;
    let record = b"{\"service\":\"billing\",\"region\":\"us-east-1\",\"status\":\"ok\"}";

    let compressed = compress_with_dict(record, 5, &dict)?;
    let decompressed = decompress_with_dict(&compressed, &dict)?;
    assert_eq!(decompressed, record);
    Ok(())
}
```

### Negative fast levels, long-distance matching, and multi-threading

```rust
use zstd_rs::{CompressOptions, Compressor, decompress};

fn main() -> zstd_rs::Result<()> {
    let payload = b"repeated block data for fast and parallel zstd compression! ".repeat(8192);
    let mut comp = Compressor::new();

    // Ultra-fast negative levels (-5..=-1)
    let fast = zstd_rs::compress(&payload, -3)?;
    assert_eq!(decompress(&fast)?, payload);

    // Long-distance matching (raises default window_log to 27 / 128 MiB)
    let ldm_opts = CompressOptions::new().level(3).long_distance_matching(true);
    let ldm = comp.compress_with_options(&payload, &ldm_opts)?;
    assert_eq!(decompress(&ldm)?, payload);

    // Multi-threaded compression (workers(0) auto-detects CPU parallelism; requires `std`)
    let mt_opts = CompressOptions::new().level(3).workers(0);
    let mt = comp.compress_with_options(&payload, &mt_opts)?;
    assert_eq!(decompress(&mt)?, payload);
    Ok(())
}
```

### Bounded decompression (`decompress_with_limit`)

Protect against zip bombs or oversized untrusted frames:

```rust
use zstd_rs::{compress, decompress_with_limit};
use zstd_rs::error::ZstdError;

fn main() -> zstd_rs::Result<()> {
    let bomb = compress(&vec![0u8; 256 * 1024], 3)?;
    let err = decompress_with_limit(&bomb, 4096).unwrap_err();
    assert!(matches!(err, ZstdError::SizeLimit(_)));
    Ok(())
}
```

## Benchmarks (In-Process vs. C `libzstd` on Silesia Corpus)

Apples-to-apples **in-process** benchmark comparing `zstd_rs` against C **`libzstd 1.6.0`**
(via `zstd-safe 7.4.2`) on the 12-file **Silesia corpus** (202.1 MiB) on **Apple M1 Max**
(`aarch64-apple-darwin`, 10 cores, Rust `1.100.1`). Ratios are reproducible. Speeds come from a single run,
and other runs on the same machine have varied widely.

### Single-Threaded

| Level | `zstd_rs` ratio | C `libzstd` ratio | Ratio % | `zstd_rs` comp | C `libzstd` comp | Comp % | `zstd_rs` decomp | C `libzstd` decomp | Decomp % |
| ----- | --------------: | ----------------: | ------: | -------------: | ---------------: | -----: | ---------------: | -----------------: | -------: |
| `-3`  | `2.445` | `2.240` | `109.2%` | `626.8 MB/s` | `705.3 MB/s` | `88.9%` | `1207.5 MB/s` | `1831.1 MB/s` | `65.9%` |
| `-1`  | `2.659` | `2.438` | `109.1%` | `548.5 MB/s` | `638.5 MB/s` | `85.9%` | `1164.2 MB/s` | `1703.9 MB/s` | `68.3%` |
| `1`   | `2.846` | `2.894` | `98.4%`  | `478.2 MB/s` | `564.6 MB/s` | `84.7%` | `1236.5 MB/s` | `1314.6 MB/s` | `94.1%` |
| `2`   | `3.002` | `3.057` | `98.2%`  | `395.1 MB/s` | `431.0 MB/s` | `91.7%` | `1189.9 MB/s` | `1227.6 MB/s` | `96.9%` |
| `3`   | `3.145` | `3.205` | `98.1%`  | `317.3 MB/s` | `339.0 MB/s` | `93.6%` | `1169.0 MB/s` | `1192.0 MB/s` | `98.1%` |
| `5`   | `3.366` | `3.377` | `99.7%`  | `160.6 MB/s` | `163.7 MB/s` | `98.1%` | `1208.5 MB/s` | `1177.7 MB/s` | `102.6%` |
| `9`   | `3.559` | `3.587` | `99.2%`  | `60.9 MB/s`  | `80.3 MB/s`  | `75.8%` | `1286.9 MB/s` | `1310.3 MB/s` | `98.2%` |
| `13`  | `3.640` | `3.673` | `99.1%`  | `14.1 MB/s`  | `16.8 MB/s`  | `83.9%` | `1363.2 MB/s` | `1403.9 MB/s` | `97.1%` |
| `16`  | `3.816` | `3.836` | `99.5%`  | `6.3 MB/s`   | `6.7 MB/s`   | `94.3%` | `1296.7 MB/s` | `1305.9 MB/s` | `99.3%` |

At the negative levels, `zstd_rs` Huffman-codes literals that C stores raw. That makes its ratio higher
and its decompression slower, so those rows are not like for like.

Across standard levels `1..=16`, pure-Rust `zstd_rs` achieves **`98.1%–99.7%`** of C `libzstd`'s
compression ratio, **`75.8%–98.1%`** of its single-threaded compression throughput, and
**`94.1%–102.6%`** of its in-process decompression throughput (`1.17–1.36 GB/s`).

### Multi-Threaded (`workers = 10`, Apple M1 Max)

These figures predate single-frame worker output, which raised the multi-threaded ratio. They have
not been re-measured on this machine since: see the note under "Methodology & Reproducing".

| Level | `zstd_rs` ratio | C `libzstd` ratio | Ratio % | `zstd_rs` comp | C `libzstd` comp | Comp % | `zstd_rs` decomp | C `libzstd` decomp | Decomp % |
| ----- | --------------: | ----------------: | ------: | -------------: | ---------------: | -----: | ---------------: | -----------------: | -------: |
| `1` (`-T10`) | `2.814` | `2.892` | `97.3%` | `2631.0 MB/s` | `2577.3 MB/s` | `102.1%` | `1151.7 MB/s` | `1322.7 MB/s` | `87.1%` |
| `3` (`-T10`) | `3.081` | `3.201` | `96.3%` | `1727.0 MB/s` | `663.5 MB/s`  | `260.3%` | `1090.1 MB/s` | `1200.2 MB/s` | `90.8%` |
| `5` (`-T10`) | `3.267` | `3.372` | `96.9%` | `830.5 MB/s`  | `333.6 MB/s`  | `249.0%` | `1113.8 MB/s` | `1197.9 MB/s` | `93.0%` |

The large leads at levels 3 and 5 come from job size, not codec speed. C `libzstd`'s default jobs are
too large to split most Silesia files across threads, while `zstd_rs` uses jobs of at most 2 MiB.
With C's job size set to 1 MiB, `zstd_rs` runs at about **94%**, **93%** and **106%** of C's speed at
levels 1, 3 and 5, and C still compresses better (`3.178` vs `3.081` at level 3).

### Methodology & Reproducing

Both codecs run strictly **in-process on pre-loaded memory buffers** using reusable contexts
(`Compressor`/`Decompressor` vs. `CCtx`/`DCtx`), with XXHash-64/32 content checksums enabled on
both sides, zero CLI subprocess or disk I/O overhead, sequential level-by-level execution
(`--min-ms 500` after warmup + byte-for-byte verification), and decimal `MB/s` (`10^6 bytes/s`).
In multi-threaded mode, `zstd_rs` writes one frame from jobs of `256 KiB..=2 MiB` (larger at the
strongest levels), so even 5–10 MiB Silesia files are split across threads. Each job loads the
same share of the window before it as C `libzstd` does (1/8 at the fastest levels up to all of it
at levels 19–22), but C's default jobs are `4 × window_size`, so they start over less often.

To reproduce using the standalone benchmark crate (kept outside `zstd_rs`'s published dependencies):

```bash
cargo run --release --manifest-path benches/c_zstd_compare/Cargo.toml -- \
  --corpus ~/silesia --levels -3,-1,1,2,3,5,9,13,16 --min-ms 500
```

## Safety & Testing

- **Miri-tested `unsafe` code:** Hot-path `unsafe` blocks (unaligned LE loads/stores, wildcopy loops, NEON/SSE2 tag comparisons, and pre-validated table lookups) carry explicit `// SAFETY:` invariants and pass `cargo +nightly miri test --lib` (both `std` and `no_std`). That covers the unit tests, on small inputs.
- **RFC 8878 conformance suite:** `tests/conformance.rs` covers golden & malformed decode edge cases (0-byte/RLE blocks, max `window_log=31`, FHD reserved/unused bits, direct & FSE Huffman headers, 1-stream & 4-stream limits, sequence mode & offset edge cases, all 16 skippable magics, and dictionary edge cases) cross-checked against `zstd 1.5.7`.
- **Resource & OOM hardening:** Decoder paths reject invalid magic, reserved bits, corrupt Huffman/FSE headers, out-of-window offsets, truncated streams, and bad checksums cleanly with `ZstdError` — never panicking on untrusted input.
- **Property-based & coverage-guided fuzzing:**
  - `tests/proptest_fuzz.rs` runs randomized `proptest` suites covering arbitrary malformed inputs, round-trips across levels, and differential checks.
  - `fuzz/` provides five `cargo-fuzz` / libFuzzer targets (`fuzz_decompress`, `fuzz_roundtrip`, `fuzz_diff_zstd`, `fuzz_stream`, `fuzz_dict`). See `fuzz/README.md` for how to run them, with and without debug assertions.
- **Two-way `zstd 1.5.7` interoperability:** `tests/acceptance.rs` tests both `zstd_rs -> zstd -d` and `zstd -> zstd_rs` across edge cases, level sweeps (`-5..=-1`, `1..=19`), multi-block streams, concatenated frames, skippable frames, LDM, multi-threaded frames, streaming codecs, and raw/formatted dictionaries.
- **Cross-platform CI:** Automated on Linux (`x86_64`), macOS (`aarch64`), Windows (`x86_64`), `no_std` + `alloc`, and `wasm32-unknown-unknown`.

## CLI & Development Commands

```bash
# Compress / decompress via the optional CLI binary (`--features cli`)
cargo run --release --features cli --bin zstd_rs -- compress 3 input.txt output.zst
cargo run --release --features cli --bin zstd_rs -- decompress output.zst result.txt

# Run the full test suite (unit, integration, acceptance, conformance, proptest, doctests)
cargo test --release
cargo test --release --features cli --bins --test cli

# Run Criterion microbenchmarks
cargo bench
cargo bench --bench squash
```

Optional CPU flamegraph profiling is available on Unix via `--features profiling` and
`--profile profiling` (see `docs/benchmarking.md` in the repository for details).

## License

Dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
