# zstd_rs

A pure-Rust implementation of the [Zstandard (RFC 8878)](https://datatracker.ietf.org/doc/html/rfc8878)
compression algorithm, written from scratch with zero C/FFI dependencies.

## Features

- **Pure Rust, minimal dependencies** — no C compiler, `libzstd`, or FFI bindings required (default build depends only on `thiserror`); compiles cleanly on `x86_64`, `aarch64`, Windows, macOS, Linux, and `wasm32-unknown-unknown`.
- **RFC 8878 compliant** — full frame and block format (raw, RLE, and compressed blocks), 1-stream and 4-stream canonical Huffman literals (including treeless reuse), FSE sequences (predefined, RLE, custom compressed, and repeat modes), repeat offsets, and XXHash-64/32 content checksums.
- **Multi-frame & skippable frames** — seamlessly decodes concatenated zstd frames and skips RFC 8878 §3.1.2 skippable frames (`0x184D2A50..=0x184D2A5F`), with `write_skippable_frame` for emitting custom metadata.
- **Raw & formatted dictionaries** — supports both raw content prefix dictionaries and RFC 8878 §5 formatted dictionaries (`Dictionary::parse`, pre-populated Huffman/FSE tables, initial repeat offsets, and `Dictionary_ID` validation).
- **Streaming `Read`/`Write` & buffer-to-buffer APIs** — bounded sliding-window `StreamEncoder`/`StreamDecoder` plus ergonomic `std::io` adapters (`Encoder`, `AutoFinishEncoder`, `Decoder`) and `CompressOptions`/`DecompressOptions` builders.
- **Full level range (`1..=22`) with SIMD acceleration** — Fast/DFast hash tables (L1–4), row-based Greedy/Lazy/Lazy2 matchers (L5–12) with ARM64 NEON, `x86_64` SSE2, and portable SWAR tag matching, deferred binary-tree `BtLazy2` (L13–15), and dynamic-entropy Optimal BT parsing (L16–22).
- **Untrusted-input resource limits** — defends against zip bombs and crafted `Frame_Content_Size` headers via capped upfront pre-allocation, configurable `max_window_log` (default 27 / 128 MiB), and `max_output_size` / `decompress_with_limit`.

## Quick Start

Add `zstd_rs` to your `Cargo.toml` (MSRV: **Rust 1.88**, Edition 2024):

```toml
[dependencies]
zstd_rs = "0.1"
```

### One-shot compression and decompression

```rust
use zstd_rs::{compress, decompress};

fn main() -> zstd_rs::error::Result<()> {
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

fn main() -> zstd_rs::error::Result<()> {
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

fn main() -> zstd_rs::error::Result<()> {
    // Accepts either raw prefix bytes or a formatted RFC 8878 §5 dictionary (`zstd --train`).
    let dict = Dictionary::parse(b"{\"service\":\"billing\",\"region\":\"us-east-1\",\"status\":")?;
    let record = b"{\"service\":\"billing\",\"region\":\"us-east-1\",\"status\":\"ok\"}";

    let compressed = compress_with_dict(record, 5, &dict)?;
    let decompressed = decompress_with_dict(&compressed, &dict)?;
    assert_eq!(decompressed, record);
    Ok(())
}
```

### Bounded decompression (`decompress_with_limit`)

Protect against zip bombs or oversized untrusted frames:

```rust
use zstd_rs::{compress, decompress_with_limit};
use zstd_rs::error::ZstdError;

fn main() -> zstd_rs::error::Result<()> {
    let bomb = compress(&vec![0u8; 256 * 1024], 3)?;
    let err = decompress_with_limit(&bomb, 4096).unwrap_err();
    assert!(matches!(err, ZstdError::SizeLimit(_)));
    Ok(())
}
```

## Benchmarks (Silesia Corpus)

Measured on the 12-file **Silesia corpus** (202.1 MiB) on Apple Silicon against `zstd 1.5.7`
(snapshot from `docs/level-subsystem-baselines.md`):

| Level | `zstd_rs` ratio | `zstd 1.5.7` ratio | Ratio % of Ref | `zstd_rs` comp | `zstd 1.5.7` comp | `zstd_rs` decomp | `zstd 1.5.7` decomp |
| ----- | ---------------:| ------------------:| --------------:| --------------:| -----------------:| ----------------:| -------------------:|
| `1`   | `2.846` | `2.892` | `98.4%` | `478.2 MB/s` | `773.5 MB/s` | `1188.4 MB/s` | `958.9 MB/s` |
| `2`   | `3.002` | `3.054` | `98.3%` | `391.9 MB/s` | `617.2 MB/s` | `1124.0 MB/s` | `895.0 MB/s` |
| `3`   | `3.145` | `3.201` | `98.3%` | `317.0 MB/s` | `400.4 MB/s` | `1089.7 MB/s` | `859.2 MB/s` |
| `5`   | `3.366` | `3.372` | `99.8%` | `161.3 MB/s` | `205.1 MB/s` | `1125.5 MB/s` | `797.8 MB/s` |
| `9`   | `3.559` | `3.581` | `99.4%` | `61.9 MB/s`  | `87.7 MB/s`  | `1263.2 MB/s` | `878.2 MB/s` |
| `13`  | `3.640` | `3.667` | `99.3%` | `12.9 MB/s`  | `14.9 MB/s`  | `1239.7 MB/s` | `899.8 MB/s` |
| `16`  | `3.816` | `3.833` | `99.6%` | `6.4 MB/s`   | `7.1 MB/s`   | `1175.3 MB/s` | `896.3 MB/s` |

### Methodology & Reproducing

To reproduce the comparison locally (requires `zstd` in `PATH`, plus `curl` and `python3` for `--download`):

```bash
cargo run --release --example silesia_bench -- \
  --download \
  --implementation both \
  --levels 1,2,3,5,9,13,16 \
  --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1
```

> **Methodology note (in-process vs. CLI):** The `zstd 1.5.7` reference numbers above were
> captured by `examples/silesia_bench.rs`, which benchmarks `zstd_rs` **in-process on
> memory buffers** while invoking the system **`zstd` CLI** (`zstd -q -f -<level> <file> -c`
> and `zstd -q -f -d <file> -c`) per file as a subprocess. Compression ratios are exact
> apples-to-apples, whereas `zstd 1.5.7` throughput includes subprocess spawn and file I/O
> overhead (most noticeable during fast decompression). For strict library-to-library
> throughput comparisons against C `libzstd`, measure both codecs in-process (for example
> via `zstd-safe` / C FFI) without subprocess overhead.

## Safety & Testing

- **Audited `unsafe` boundaries:** Hot-path `unsafe` blocks (unaligned LE loads/stores, wildcopy loops, NEON/SSE2 tag comparisons, and pre-validated table lookups) carry explicit `// SAFETY:` invariants and have been audited for bounds, provenance, and alignment.
- **Resource & OOM hardening:** Decoder paths reject invalid magic, reserved bits, corrupt Huffman/FSE headers, out-of-window offsets, truncated streams, and bad checksums cleanly with `ZstdError` — never panicking on untrusted input.
- **Property-based & coverage-guided fuzzing:**
  - `tests/proptest_fuzz.rs` runs deterministic `proptest` suites covering arbitrary malformed inputs, round-trips across levels, and differential checks.
  - `fuzz/` provides three `cargo-fuzz` / libFuzzer targets: `fuzz_decompress` (arbitrary bytes), `fuzz_roundtrip` (arbitrary levels & payloads), and `fuzz_diff_zstd` (differential fuzzing against `zstd`).
- **Two-way `zstd 1.5.7` interoperability:** `tests/acceptance.rs` tests both `zstd_rs -> zstd -d` and `zstd -> zstd_rs` across edge cases, level sweeps `1..=19`, multi-block streams, concatenated frames, skippable frames, streaming codecs, and raw/formatted dictionaries.
- **Cross-platform CI:** Automated on Linux (`x86_64`), macOS (`aarch64`), Windows (`x86_64`), and `wasm32-unknown-unknown`.

## CLI & Development Commands

```bash
# Compress / decompress via the included CLI binary
cargo run --release --bin zstd_rs -- compress 3 input.txt output.zst
cargo run --release --bin zstd_rs -- decompress output.zst result.txt

# Run the full test suite (unit, integration, acceptance, proptest, doctests)
cargo test --release

# Run Criterion microbenchmarks
cargo bench
cargo bench --bench squash
```

Optional CPU flamegraph profiling is available on Unix via `--features profiling` and
`--profile profiling` (see `docs/benchmarking.md` in the repository for details).

## License

Licensed under the [MIT License](LICENSE).
