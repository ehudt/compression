# Compression Level Subsystem Baselines

This document records Silesia corpus reference numbers for `zstd_rs` and the tradeoff
policy for each compression subsystem.

## Current In-Process Baseline (`zstd_rs` vs. C `libzstd 1.6.0`, Apple M1 Max)

Captured apples-to-apples **in-process** on Silesia (12 files / 202.1 MiB, checksums enabled,
reusable contexts, zero CLI subprocess overhead) via:

```bash
cargo run --release --manifest-path benches/c_zstd_compare/Cargo.toml -- \
  --corpus ~/silesia --levels -3,-1,1,2,3,5,9,13,16 --min-ms 500
```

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

*(Multi-threaded `workers = 10`: L1 `2631.0 MB/s`, L3 `1727.0 MB/s`, L5 `830.5 MB/s`.)*

---

## Historical CLI Reference Snapshot (Post-Phase-2.5 Autoresearch)

Use this static reference table during autoresearch runs (`examples/silesia_bench --implementation ours`).
Note that the `Ref` columns below invoked the `zstd 1.5.7` CLI binary as a subprocess.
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

## Baseline snapshot (Phase 2.5 + Decoder + Row/Lazy + BT/Optimal campaigns complete)

| Level | Ours ratio | Ref ratio (`zstd 1.5.7`) | % of Ref | Ours comp | Ref comp | Ours decomp | Ref decomp |
| ----- | ----------:| ------------------------:| --------:| ---------:| --------:| -----------:| ----------:|
| `1`   | `2.846` | `2.892` | `98.4%` | `478.2 MB/s` | `773.5 MB/s` | `1188.4 MB/s` | `958.9 MB/s` |
| `2`   | `3.002` | `3.054` | `98.3%` | `391.9 MB/s` | `617.2 MB/s` | `1124.0 MB/s` | `895.0 MB/s` |
| `3`   | `3.145` | `3.201` | `98.3%` | `317.0 MB/s` | `400.4 MB/s` | `1089.7 MB/s` | `859.2 MB/s` |
| `5`   | `3.366` | `3.372` | `99.8%` | `161.3 MB/s` | `205.1 MB/s` | `1125.5 MB/s` | `797.8 MB/s` |
| `9`   | `3.559` | `3.581` | `99.4%` | `61.9 MB/s`  | `87.7 MB/s`  | `1263.2 MB/s` | `878.2 MB/s` |
| `13`  | `3.640` | `3.667` | `99.3%` | `12.9 MB/s`  | `14.9 MB/s`  | `1239.7 MB/s` | `899.8 MB/s` |
| `16`  | `3.816` | `3.833` | `99.6%` | `6.4 MB/s`   | `7.1 MB/s`   | `1175.3 MB/s` | `896.3 MB/s` |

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
- **State:** Ratio reached `99.3%` of reference (`3.640` vs `3.667` at L13, up from `3.626`;
  `3.651` at L15), compression speed jumped to `12.9-13.3 MB/s` vs `14.9 MB/s` at L13
  (`87-89%` of C `zstd`, `+42-46%` vs campaign baseline `9.1 MB/s`) and `10.7 MB/s` at L15
  (`+33.8%` vs `8.0 MB/s`), and decompression is `1240-1288 MB/s` (`138-143%` of C `zstd`).
- **Policy:** **Balanced / Speed-first** — true deferred DUBT (`dubt_update` + lazy
  `dubt_sort_bucket`) eliminated the 59% `bt_skip` hotspot. Remaining leverage: checking
  `rep1`/`rep2` in `parse_ranges_bt_lazy2` and deeper cache-friendly DUBT sorting without
  truncating bucket depth below 16.

### Optimal BT (`levels 16-19`)
- **State:** Ratio jumped to `99.6%` of reference (`3.816` vs `3.833` at L16, up `+1.44%`
  from `3.762`; `3.889` at L18, up `+1.43%` from `3.834`) at `6.4` vs `7.1 MB/s` (`90%` of
  C `zstd` speed!), with decompression at `1175.3 MB/s` (`131%` of C `zstd`).
- **Policy:** **Balanced** — online natural-cut-point `ZSTD_OPT_NUM=4096` DP, apples-to-apples
  `ll_price` potential, precomputed `ll/ml/of` price LUTs, and repcode-first BT pruning closed
  76% of the L16 ratio gap while speeding up L16 (`5.9 -> 6.4 MB/s`). Remaining leverage: true
  3-byte hashing (`PRIME3BYTES`) for `min_match == 3` (`L18-19`), first-block / mid-block
  dynamic `OptPrices` adaptation, and faster SLC-bound `bt_get_all_matches` traversal.

### Cross-cutting: Decompression (all levels)
- **State:** `1090-1299 MB/s` vs reference `798-959 MB/s`. That reference, like the decompression
  percentages above, was measured through the `zstd` CLI. Against in-process `libzstd`, decompression
  is about `92-103%` of C at levels 1-13 (see `README.md`).
- **Policy:** **Hold** — target surpassed across every level (`+44%` to `+66%` vs prior baseline)
  via 16B unconditional literal/match wildcopy, exact `content_size+32` pre-reservation (zero
  last-block `Vec` reallocation), adaptive 2-symbol `4X2` + left-aligned branchless `4X1` Huffman,
  zero-alloc stack FSE/Huffman header decoding, and single-reload left-aligned sequence bit-reading.
