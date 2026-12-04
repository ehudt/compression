# CLAUDE.md — Agent guide for zstd_rs

Pure-Rust [Zstandard](https://facebook.github.io/zstd/) compression library
(`src/`, crate `zstd_rs`). Public API in `src/lib.rs`:

```rust
compress(data: &[u8], level: i32) -> Result<Vec<u8>>   // level -5..=-1, 1..=22 (reuses thread-local buffers)
decompress(data: &[u8])            -> Result<Vec<u8>>
compress_bound(data_len: usize)    -> usize              // worst-case output size
Compressor::new()                                        // reusable compression context
Decompressor::new()                                      // reusable decompression context
```

---

## Essential commands

```bash
cargo build              # compile library + binary
cargo test               # unit + integration + doctests (must all pass)
cargo test --test integration  # integration tests only
cargo test --test acceptance   # interop tests against system zstd
cargo bench              # fast signal benchmark (speed + ratio)
cargo bench --bench weighted   # weighted composite benchmark
cargo bench --bench squash     # squash-style multi-corpus benchmark
cargo run --example basic      # demo
cargo run --features cli --bin zstd_rs -- compress 3 input.txt out.zst
cargo run --features cli --bin zstd_rs -- decompress out.zst result.txt
cargo test --features profiling       # verify profiling build path
cargo bench --features profiling --no-run  # compile Criterion + pprof
```

Run the tests in **both** debug and `--release`. Only debug builds check the encoder's own output, and
only release builds run the code users get.

**Never run more than one benchmark at a time.** Concurrent benchmarks cause
CPU contention and unreliable numbers.

See `docs/benchmarking.md` for full benchmark/profiling details (Silesia,
squash, signal, profiling workflow, env vars).

### Acceptance tests

`tests/acceptance.rs` checks interop with the system `zstd` binary in both directions: edge cases,
level sweeps, multi-frame input, long-distance matching, workers, streaming and dictionaries.

Requires `zstd` CLI (v1.4+) in `PATH`. Tests are skipped if it is
absent, unless `ZSTD_RS_REQUIRE_ZSTD` is set (as in CI), which makes them fail.
`tests/conformance.rs` also uses it. A few of its malformed-frame checks need v1.5.6+, because
older versions accept those frames; with an older `zstd` only those checks are skipped.

```bash
sudo apt-get install zstd   # Debian/Ubuntu
brew install zstd            # macOS
```

Tests must pass before committing. Zero warnings policy -- do not introduce new warnings.

---

## Repository layout

```
src/
  lib.rs                 Public API and re-exports
  main.rs                CLI binary (`cli` feature)
  profiling.rs           Optional pprof session wrapper for CLI/tests
  error.rs               ZstdError enum — all error variants live here
  xxhash.rs              XXH64 (frames store its low 32 bits as the checksum)
  frame.rs               One-shot Compressor / Decompressor, workers, skippable frames
  stream.rs              StreamEncoder / StreamDecoder, io adapters, option builders
  dict.rs                Raw and formatted dictionaries
  fse.rs                 Finite State Entropy tables + bit I/O
  huffman.rs             Canonical Huffman coding for literals
  encoder/
    block.rs             Compressed block encoder (Huffman literals + FSE sequences)
    lz77.rs              Match finders and parsers for every level, long-distance matching
  decoder/
    mod.rs               decode_block() dispatcher
    literals.rs          Literal section decoder (raw / RLE / Huffman)
    sequences.rs         Sequence section decoder (FSE) + sequence execution
  tables/
    sequences.rs         Predefined FSE norms; LL/ML/offset extra-bits tables
tests/
  integration.rs         End-to-end round trips, options and error cases
  acceptance.rs          Interop with the system `zstd`
  conformance.rs         RFC 8878 golden and malformed frames
  proptest_fuzz.rs       Property-based tests
  cli.rs                 CLI binary (`cargo test --features cli --test cli`)
  *_regressions.rs       Tests for bugs found in the pre-release audit
fuzz/                    cargo-fuzz targets (see fuzz/README.md)
benches/
  compression.rs         Criterion speed benchmarks + ratio summary
  squash.rs              Squash-style multi-corpus benchmark (8 data categories)
  weighted.rs            Weighted composite benchmark
  c_zstd_compare/        In-process comparison with C libzstd (separate crate)
examples/
  basic.rs               Simple compress/decompress demo
  silesia_bench.rs       Silesia corpus benchmark vs system zstd + SVG/JSON/MD
```

---

## Compression ratio: current state

Compression combines Huffman-coded literals with LZ77/FSE sequence coding.

| Data type | Typical ratio |
|---|---|
| Single repeated byte (`'a' * 10 000`) | < 0.1% of original |
| Short English text (repetitive) | materially better than literals-only mode |
| Truly random bytes | ~100% (falls back to raw block) |

---

## Error handling rules

- All public functions return `Result<_, ZstdError>` from `error.rs`.
- Corrupt input returns `ZstdError::CorruptData` or a specific variant.
- Never panic on malformed input -- return an error.
- Decoder must handle: wrong magic, truncated stream, bad checksum, invalid block type.

---

## Testing policy

- Every new module gets at least one `#[cfg(test)]` block.
- Encoder/decoder pairs need round-trip tests asserting byte-for-byte equality.
- `tests/integration.rs` covers sizes 0, 1, 255, 256, 1024, 10000, 100000 bytes;
  all fast levels; and all error paths. New features should add cases there.
- Run `cargo test` before every commit.

---

## Format & algorithm references

These docs have detailed encoding tables, invariants, and implementation notes:

- `docs/zstd-format.md` -- frame structure, block headers, literals section encoding, Huffman invariants
- `docs/fse-details.md` -- FSE/tANS theory, decoder/encoder implementation, current constraints
- `docs/benchmarking.md` -- all benchmark types, Silesia setup, profiling workflow
