# Compression Level Subsystem Baselines

This document records the current post-Phase-2.5 Silesia comparison against
reference `zstd` (`v1.5.7`) and the tradeoff policy for each compression
subsystem.

Use this as the static reference table during autoresearch runs (`--implementation ours`).
Do **not** re-run `--implementation both` on every experiment.

## Subsystems

- `Fast`: levels `1-2`
- `DFast`: levels `3-4`
- `Greedy`: level `5`
- `Lazy` / `Lazy2`: levels `6-12`
- `BtLazy2`: levels `13-15`
- `Optimal BT`: levels `16-19` (levels `20-22` currently mirror level `19`)

## Baseline source

Captured apples-to-apples on Silesia (12 files / 202.1 MiB) on Apple Silicon:

```bash
cargo run --release --example silesia_bench -- \
  --implementation ours \
  --levels 1,2,3,5,9,13,16 \
  --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1
```

Reference `zstd 1.5.7` baseline captured on the same machine and corpus.

## Baseline snapshot (Phase 2.5 + Decoder + Row/Lazy campaigns complete)

| Level | Ours ratio | Ref ratio (`zstd 1.5.7`) | % of Ref | Ours comp | Ref comp | Ours decomp | Ref decomp |
| ----- | ----------:| ------------------------:| --------:| ---------:| --------:| -----------:| ----------:|
| `1`   | `2.846` | `2.892` | `98.4%` | `478.2 MB/s` | `773.5 MB/s` | `1188.4 MB/s` | `958.9 MB/s` |
| `2`   | `3.002` | `3.054` | `98.3%` | `391.9 MB/s` | `617.2 MB/s` | `1124.0 MB/s` | `895.0 MB/s` |
| `3`   | `3.145` | `3.201` | `98.3%` | `317.0 MB/s` | `400.4 MB/s` | `1089.7 MB/s` | `859.2 MB/s` |
| `5`   | `3.366` | `3.372` | `99.8%` | `161.3 MB/s` | `205.1 MB/s` | `1125.5 MB/s` | `797.8 MB/s` |
| `9`   | `3.559` | `3.581` | `99.4%` | `61.9 MB/s`  | `87.7 MB/s`  | `1263.2 MB/s` | `878.2 MB/s` |
| `13`  | `3.626` | `3.667` | `98.9%` | `10.4 MB/s`  | `14.9 MB/s`  | `1299.4 MB/s` | `899.8 MB/s` |
| `16`  | `3.762` | `3.833` | `98.1%` | `6.4 MB/s`   | `7.1 MB/s`   | `1124.9 MB/s` | `896.3 MB/s` |

## Current interpretation by subsystem

### Fast (`levels 1-2`) and DFast (`levels 3-4`)
- **State:** Ratio is `98.3-98.4%` of reference `zstd`; compression speed is
  `317-478 MB/s` (`62-81%` of C `zstd`); decompression is now `1090-1188 MB/s`
  (`124-127%` of C `zstd`).
- **Policy:** **Speed-first** while holding ratio flat (do not sacrifice >`0.5%` ratio for speed).
  Remaining leverage: `rep1` (`offset_2`) zero-literal chaining after matches,
  reusable output buffer / allocator overhead in single-shot `compress()`, and
  fast Huffman weight serialization / treeless early-accept heuristics.

### Greedy (`level 5`) and Lazy / Lazy2 (`levels 6-12`)
- **State:** Ratio is `99.4-99.8%` of reference (`3.366` vs `3.372` at L5; `3.559` vs
  `3.581` at L9; `3.600` at L12). Compression speed reached `159.8-164.0 MB/s` at L5
  (`~79%` of C `zstd`), `56.7-61.9 MB/s` at L9 (`~68-71%` of C `zstd`), and
  `39.5-42.5 MB/s` at L12 (+39-42% L5, +11-21% L9, +14-23% L12 vs campaign baseline)
  with bit-exact ratios; decompression is `1126-1263 MB/s` (`141-144%` of C `zstd`).
- **Policy:** **Throughput-first** while holding ratio flat (`<= 0.3%` budget).
  Remaining leverage: `ZSTD_ROW_HASH_CACHE` circular 8-entry hash cache (eliminating
  recomputed hashes on lookahead/prefetch) and tighter multi-block/window-relative
  row hashing (e.g., `hash_log` vs `chain_log` sizing at L9-L12).

### BtLazy2 (`levels 13-15`)
- **State:** Ratio is `98.9%` of reference (`3.626` vs `3.667` at L13; `3.648` at L15),
  compression speed is `10.4 MB/s` vs `14.9 MB/s` at L13, and decompression is `1299.4 MB/s`
  (`144%` of C `zstd`).
- **Policy:** **Balanced / Speed-first** — highest leverage is a true deferred DUBT
  update queue (`ZSTD_updateDUBT` inserting only into hash buckets until probed) so
  skipped match positions cost ~1 write instead of full tree traversal.

### Optimal BT (`levels 16-19`)
- **State:** Ratio is `98.1%` of reference (`3.762` vs `3.833` at L16; `3.837` at L18)
  at `6.4` vs `7.1 MB/s` (`90%` of C `zstd` speed!), with decompression at `1124.9 MB/s`
  (`126%` of C `zstd`).
- **Policy:** **Balanced** — highest leverage is faster DP inner loops (pruning
  dominated lengths, faster `ml_price` LUT), dual-pass or larger DP chunk window
  (e.g. `1024-4096` like `ZSTD_OPT_NUM`), and true `ZSTD_updateDUBT` deferred BT inserts.

### Cross-cutting: Decompression (all levels)
- **State:** `1090-1299 MB/s` vs reference `798-959 MB/s` (`124-144%` of C `zstd` across all levels!).
- **Policy:** **Hold** — target surpassed across every level (`+44%` to `+66%` vs prior baseline)
  via 16B unconditional literal/match wildcopy, exact `content_size+32` pre-reservation (zero
  last-block `Vec` reallocation), adaptive 2-symbol `4X2` + left-aligned branchless `4X1` Huffman,
  zero-alloc stack FSE/Huffman header decoding, and single-reload left-aligned sequence bit-reading.
