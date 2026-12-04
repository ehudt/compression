# Fuzzing `zstd_rs`

This directory contains `cargo-fuzz` (libFuzzer) targets for `zstd_rs`:

- `fuzz_decompress`: feeds arbitrary bytes into `decompress_with_limit` and `Decompressor` to ensure untrusted input never panics, OOMs, or triggers UB.
- `fuzz_roundtrip`: compresses arbitrary `(level, data)` pairs across levels `-5..=-1` and `1..=19` and verifies byte-for-byte round-trip equality.
- `fuzz_diff_zstd`: differential fuzzing against the system `zstd` CLI in both directions (`ours -> zstd -d` and `zstd -> ours`).
- `fuzz_stream`: exercises chunked `StreamEncoder`/`StreamDecoder`/`Encoder`/`Decoder` round-trips (including flushes, LDM, and sliding-window compaction) and untrusted chunked decoding.
- `fuzz_dict`: exercises formatted & raw `Dictionary` parsing, dictionary round-trips, and untrusted decoding against dictionaries.

## Running with `cargo-fuzz` (requires nightly + `cargo-fuzz`)

```bash
rustup toolchain install nightly
cargo install cargo-fuzz

cargo +nightly fuzz run fuzz_decompress -- -max_len=16384
cargo +nightly fuzz run fuzz_roundtrip -- -max_len=65536
cargo +nightly fuzz run fuzz_diff_zstd -- -max_len=32768
cargo +nightly fuzz run fuzz_stream -- -max_len=65536
cargo +nightly fuzz run fuzz_dict -- -max_len=65536
```

`cargo fuzz` turns debug assertions on by default. Also run the encoder targets with `-O`, which
builds the same code users get:

```bash
cargo +nightly fuzz run -O fuzz_roundtrip -- -max_len=65536
cargo +nightly fuzz run -O fuzz_stream -- -max_len=65536
```

## Running with AddressSanitizer or Miri

```bash
# AddressSanitizer on unit/integration/proptest suites
RUSTFLAGS="-Z sanitizer=address" cargo +nightly test --release

# Miri on unit tests (strict provenance & aliasing check)
cargo +nightly miri test --lib
```

Randomized property-based fuzzing also runs automatically in standard `cargo test` via `tests/proptest_fuzz.rs`.
