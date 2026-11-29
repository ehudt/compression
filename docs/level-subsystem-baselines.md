# Compression Level Subsystem Baselines

This document records the current post-Phase-2 Silesia comparison against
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

Captured apples-to-apples on Silesia (12 files / 202.1 MiB):

```bash
cargo run --release --example silesia_bench -- \
  --implementation both \
  --levels 1,2,3,5,9,13,16 \
  --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1
```

## Baseline snapshot (Phase 2 complete)

| Level | Ours ratio | Ref ratio (`zstd 1.5.7`) | % of Ref | Ours comp | Ref comp | Ours decomp | Ref decomp |
| ----- | ----------:| ------------------------:| --------:| ---------:| --------:| -----------:| ----------:|
| `1`   | `2.846` | `2.892` | `98.4%` | `267.2 MB/s` | `773.5 MB/s` | `516.5 MB/s` | `958.9 MB/s` |
| `2`   | `3.003` | `3.054` | `98.3%` | `221.8 MB/s` | `617.2 MB/s` | `464.3 MB/s` | `895.0 MB/s` |
| `3`   | `3.145` | `3.201` | `98.3%` | `182.9 MB/s` | `400.4 MB/s` | `443.4 MB/s` | `859.2 MB/s` |
| `5`   | `3.299` | `3.372` | `97.8%` | `84.7 MB/s`  | `205.1 MB/s` | `454.0 MB/s` | `797.8 MB/s` |
| `9`   | `3.447` | `3.581` | `96.3%` | `23.3 MB/s`  | `87.7 MB/s`  | `476.4 MB/s` | `878.2 MB/s` |
| `13`  | `3.412` | `3.667` | `93.0%` | `19.8 MB/s`  | `14.9 MB/s`  | `505.2 MB/s` | `899.8 MB/s` |
| `16`  | `3.734` | `3.833` | `97.4%` | `5.3 MB/s`   | `7.1 MB/s`   | `513.4 MB/s` | `896.3 MB/s` |

## Current interpretation by subsystem

### Fast (`levels 1-2`) and DFast (`levels 3-4`)
- **State:** Compression ratio is now ~`98.3-98.4%` of reference `zstd`.
  Compression speed is ~`2.2-2.9x` behind reference; decompression is ~`1.9x` behind.
- **Policy:** **Speed-first** while holding ratio flat (do not sacrifice >`0.5%` ratio for speed).
  Highest leverage: reducing per-block scratch allocation churn, unchecked hot-loop
  indexing, and faster Huffman encoding.

### Greedy (`level 5`) and Lazy / Lazy2 (`levels 6-12`)
- **State:** Ratio is `96.3-97.8%` of reference, but compression speed is `2.4-3.8x` behind.
- **Policy:** **Throughput-first** while holding ratio flat (or improving both).
  Highest leverage: row-based hash matcher (SWAR/SIMD tag matching) to eliminate
  hash-chain pointer chasing, plus scratch buffer reuse.

### BtLazy2 (`levels 13-15`)
- **State:** Faster than reference (`19.8` vs `14.9 MB/s` at level 13), but ratio
  trails (`3.412` vs `3.667` — currently below level 9's `3.447`).
- **Policy:** **Ratio-first** — has meaningful compression speed headroom to spend
  on better BT insertion/repcode candidate generation.

### Optimal BT (`levels 16-19`)
- **State:** Ratio is `97.4%` of reference (`3.734` vs `3.833` at level 16) at
  `5.3` vs `7.1 MB/s`.
- **Policy:** **Balanced / Ratio-first** — highest leverage is dynamic per-block
  FSE/Huffman cost pricing (`ZSTD_opt_updatePrices` style) and faster BT/DP inner loops.

### Cross-cutting: Decompression (all levels)
- **State:** `443-517 MB/s` vs reference `800-960 MB/s` (~`1.8-1.9x` gap across all levels).
- **Policy:** **Pure win** — focus on 2-symbol Huffman decode (`HUF_decompress4X2`)
  and wildcopy literal/match loops without regressing ratio or compression speed.
