# Autoresearch Campaign Prompts

Ready-to-paste prompts for running focused `/goal` autoresearch campaigns in Antigravity (or any coding agent) against this repo's current baselines in `docs/level-subsystem-baselines.md` and `ideas.md`.

**Recommended order:**
1. **Campaign 1 — Fast / DFast compression speed (levels 1–4)**
2. **Campaign 2 — Decoder throughput (all levels, `HUF_decompress4X2`)**
3. **Campaign 3 — Greedy / Lazy / Lazy2 throughput (levels 5–12)**
4. **Campaign 4 — BtLazy2 & Optimal BT (levels 13–19)**

Run one campaign at a time (never run concurrent benchmarks on the same machine).

---

## Campaign 1: Fast / DFast Compression Speed (Levels 1–4)

```text
/goal
Run an autonomous compression autoresearch campaign on this repo following `.codex/skills/compression-autoresearch/SKILL.md`.

### Setup
1. Create and work on a new branch: `git checkout -b autoresearch-fast-dfast`.
2. Read `docs/level-subsystem-baselines.md`, `ideas.md`, and `CLAUDE.md` before touching code. Never update `AGENTS.md`.
3. Ensure `results.tsv` and `campaigns.tsv` exist via `python3 scripts/autoresearch_log.py ensure-files --results results.tsv --campaigns campaigns.tsv`.
4. Use `~/silesia` as the corpus. Never run more than one benchmark at a time.

### Target for this campaign
Focus ONLY on: **Fast / DFast compression speed (levels 1–4)** — closing the speed gap from `250–328 MB/s` toward `zstd 1.5.7`'s `400–773 MB/s` while keeping compression ratio within `0.5%` of baseline (`2.846 / 3.002 / 3.145`) and decompression non-regressing.

Start from the P0/P2 items in `ideas.md`:
- Profile level 3 (`dickens`) first with `cargo run --profile profiling --features profiling -- --profile-cpu /tmp/profile.svg --profile-repeat 20 --profile-min-ms 500 compress 3 ~/silesia/dickens /tmp/out.zst` so every edit targets a real hotspot.
- High-leverage candidates: fusing sequence-count histogramming into `SequenceCollector`, skipping redundant `FseCTable` builds when Repeat/Predefined clearly wins, faster `build_huffman_table` / weight encoding, and batching/unrolling `parse_ranges_fast` & `parse_ranges_dfast`.

### Strict loop rules
- **NEVER pass `--implementation both`** during experiment iterations; always use `--implementation ours` and compare against `docs/level-subsystem-baselines.md`.
- **Two-stage benchmarking:**
  - Stage 1 fast screen (`--files dickens,ooffice,x-ray --levels 1,2,3 --warmup-iterations 0 --min-bench-ms 100`). Discard immediately if `< 1.5%` gain or unbudgeted regression.
  - Stage 2 full Silesia confirmation (`--levels 1,2,3 --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1`). Keep only if `>= 2%` throughput gain (rerun once if `2–4%`) with zero warnings.
- **Correctness gate:** Run `cargo test --test acceptance` on every candidate; run full `cargo test --release` before committing any kept change.
- **Pivot rule:** Do not retry anything in `ideas.md`'s `Tried & Rejected` table. After 2–3 discards in the same idea family, record 1 concise row in `Tried & Rejected` and pivot to a different hotspot.
- **Logging:** Log every experiment in `results.tsv` (and `campaigns.tsv`), write temp logs under `/tmp`, and commit each kept win cleanly on the branch.

### Done condition
Run **10 experiments** (or stop early if all high-leverage hotspots for this subsystem are exhausted). At the end:
1. Run full `cargo test --release` and verify zero compiler warnings.
2. If you kept meaningful wins, update `docs/level-subsystem-baselines.md` for the affected levels.
3. Commit `results.tsv`, `campaigns.tsv`, and `ideas.md`, and summarize kept vs. discarded experiments with a before/after table.
```

---

## Campaign 2: Decoder Throughput (All Levels)

```text
/goal
Run an autonomous compression autoresearch campaign on this repo following `.codex/skills/compression-autoresearch/SKILL.md`.

### Setup
1. Create and work on a new branch: `git checkout -b autoresearch-decoder`.
2. Read `docs/level-subsystem-baselines.md`, `ideas.md`, and `CLAUDE.md` before touching code. Never update `AGENTS.md`.
3. Ensure `results.tsv` and `campaigns.tsv` exist via `python3 scripts/autoresearch_log.py ensure-files --results results.tsv --campaigns campaigns.tsv`.
4. Use `~/silesia` as the corpus. Never run more than one benchmark at a time.

### Target for this campaign
Focus ONLY on: **Decompression throughput across all levels** — closing the remaining gap from `698–784 MB/s` toward `zstd 1.5.7`'s `800–960 MB/s` with zero compression ratio or compression speed regression.

Start from the P0 decoder items in `ideas.md`:
- Profile decompression first on a level-3 `dickens` frame (`cargo run --profile profiling --features profiling -- --profile-cpu /tmp/profile-decomp.svg --profile-repeat 40 --profile-min-ms 500 decompress /tmp/dickens.l3.zst /tmp/dickens.out`) so every edit targets a real hotspot.
- High-leverage candidates: 2-symbol Huffman decode table (`HUF_decompress4X2`, decoding 2 symbols per table lookup across 4 interleaved streams), branchless 4-stream Huffman bit-refill, and inlining/specializing the non-overlapping fast path in `execute_sequences` (`src/decoder/sequences.rs`).

### Strict loop rules
- **NEVER pass `--implementation both`** during experiment iterations; always use `--implementation ours` and compare against `docs/level-subsystem-baselines.md`.
- **Two-stage benchmarking:**
  - Stage 1 fast screen (`--files dickens,ooffice,x-ray --levels 1,3,9,16 --warmup-iterations 0 --min-bench-ms 100`). Discard immediately if `< 1.5%` decomp gain or any ratio/comp regression.
  - Stage 2 full Silesia confirmation (`--levels 1,3,9,16 --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1`). Keep only if `>= 2%` decomp gain (rerun once if `2–4%`) with zero warnings.
- **Correctness gate:** Run `cargo test --test acceptance` on every candidate; run full `cargo test --release` plus two-way `zstd` interop on Silesia before committing any kept change. Never panic on malformed input.
- **Pivot rule:** Do not retry anything in `ideas.md`'s `Tried & Rejected` table. After 2–3 discards in the same idea family, record 1 concise row in `Tried & Rejected` and pivot to a different hotspot.
- **Logging:** Log every experiment in `results.tsv` (and `campaigns.tsv`), write temp logs under `/tmp`, and commit each kept win cleanly on the branch.

### Done condition
Run **10 experiments** (or stop early if all high-leverage decoder hotspots are exhausted). At the end:
1. Run full `cargo test --release` and verify zero compiler warnings.
2. If you kept meaningful wins, update `docs/level-subsystem-baselines.md` for the affected levels.
3. Commit `results.tsv`, `campaigns.tsv`, and `ideas.md`, and summarize kept vs. discarded experiments with a before/after table.
```

---

## Campaign 3: Greedy / Lazy / Lazy2 Throughput (Levels 5–12)

```text
/goal
Run an autonomous compression autoresearch campaign on this repo following `.codex/skills/compression-autoresearch/SKILL.md`.

### Setup
1. Create and work on a new branch: `git checkout -b autoresearch-row-lazy`.
2. Read `docs/level-subsystem-baselines.md`, `ideas.md`, and `CLAUDE.md` before touching code. Never update `AGENTS.md`.
3. Ensure `results.tsv` and `campaigns.tsv` exist via `python3 scripts/autoresearch_log.py ensure-files --results results.tsv --campaigns campaigns.tsv`.
4. Use `~/silesia` as the corpus. Never run more than one benchmark at a time.

### Target for this campaign
Focus ONLY on: **Greedy / Lazy / Lazy2 compression speed (levels 5–12)** — closing the speed gap from `116 / 47.5 MB/s` (L5 / L9) toward `zstd 1.5.7`'s `205 / 87.7 MB/s` while holding compression ratio within `0.3%` of baseline (`3.366` at L5, `3.559` at L9, `3.600` at L12).

Start from the P0 row-matcher items in `ideas.md`:
- Profile level 5 and level 9 on `~/silesia/dickens` first (`--profile profiling --features profiling`) to see time split between `row_find_match`, `row_insert` / `skip`, and entropy encoding.
- High-leverage candidates: deferred/lazy row-table updates (`next_to_update` watermark like `ZSTD_row_update` so skipped interior positions are updated lazily/boundedly), software prefetching of row entries/candidates, tuning `Row16`/`Row32` layout and `skip` cadence, and reducing work on miss streaks.

### Strict loop rules
- **NEVER pass `--implementation both`** during experiment iterations; always use `--implementation ours` and compare against `docs/level-subsystem-baselines.md`.
- **Two-stage benchmarking:**
  - Stage 1 fast screen (`--files dickens,ooffice,x-ray --levels 5,6,9,12 --warmup-iterations 0 --min-bench-ms 100`). Discard immediately if `< 1.5%` gain or unbudgeted ratio drop (`> 0.3%`).
  - Stage 2 full Silesia confirmation (`--levels 5,9,12 --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1`). Keep only if `>= 2%` throughput gain (rerun once if `2–4%`) with zero warnings.
- **Correctness gate:** Run `cargo test --test acceptance` on every candidate; run full `cargo test --release` before committing any kept change.
- **Pivot rule:** Do not retry anything in `ideas.md`'s `Tried & Rejected` table. After 2–3 discards in the same idea family, record 1 concise row in `Tried & Rejected` and pivot to a different hotspot.
- **Logging:** Log every experiment in `results.tsv` (and `campaigns.tsv`), write temp logs under `/tmp`, and commit each kept win cleanly on the branch.

### Done condition
Run **10 experiments** (or stop early if all high-leverage hotspots for this subsystem are exhausted). At the end:
1. Run full `cargo test --release` and verify zero compiler warnings.
2. If you kept meaningful wins, update `docs/level-subsystem-baselines.md` for the affected levels.
3. Commit `results.tsv`, `campaigns.tsv`, and `ideas.md`, and summarize kept vs. discarded experiments with a before/after table.
```

---

## Campaign 4: BtLazy2 & Optimal BT (Levels 13–19)

```text
/goal
Run an autonomous compression autoresearch campaign on this repo following `.codex/skills/compression-autoresearch/SKILL.md`.

### Setup
1. Create and work on a new branch: `git checkout -b autoresearch-bt-opt`.
2. Read `docs/level-subsystem-baselines.md`, `ideas.md`, and `CLAUDE.md` before touching code. Never update `AGENTS.md`.
3. Ensure `results.tsv` and `campaigns.tsv` exist via `python3 scripts/autoresearch_log.py ensure-files --results results.tsv --campaigns campaigns.tsv`.
4. Use `~/silesia` as the corpus. Never run more than one benchmark at a time.

### Target for this campaign
Focus ONLY on: **BtLazy2 (levels 13–15) and Optimal BT (levels 16–19)** — pushing L13 speed from `8.6 MB/s` toward `zstd 1.5.7`'s `14.9 MB/s` (holding or improving `3.626` ratio) and pushing L16 from `3.762 @ 5.8 MB/s` toward `zstd 1.5.7`'s `3.833 @ 7.1 MB/s`.

Start from the P1 BT/Optimal items in `ideas.md`:
- Profile level 13 and level 16 on `~/silesia/dickens` first (`--profile profiling --features profiling`) to see time split between `bt_insert_only` / `bt_skip`, `bt_get_all_matches`, and the DP `flush_chunk` inner loop.
- High-leverage candidates: true deferred DUBT updates (`ZSTD_updateDUBT`: only link skipped positions into the hash/pending queue and sort into the BT lazily on search), precomputed `ml_price` / `ll_price` LUTs in `OptPrices`, pruning dominated lengths in `flush_chunk`, and testing larger DP chunk windows (`1024–4096`, `ZSTD_OPT_NUM`).

### Strict loop rules
- **NEVER pass `--implementation both`** during experiment iterations; always use `--implementation ours` and compare against `docs/level-subsystem-baselines.md`.
- **Two-stage benchmarking:**
  - Stage 1 fast screen (`--files dickens,ooffice,x-ray --levels 13,16 --warmup-iterations 0 --min-bench-ms 100`). Discard immediately if `< 1.5%` speed gain and `< 0.2%` ratio gain, or on any unbudgeted regression.
  - Stage 2 full Silesia confirmation (`--levels 13,15,16,18 --min-bench-ms 200 --warmup-iterations 1 --measure-iterations 1`). Keep only if clear speed (`>= 2%`) or ratio (`>= 0.3%`) win without regressing the other axis, with zero warnings.
- **Correctness gate:** Run `cargo test --test acceptance` on every candidate; run full `cargo test --release` before committing any kept change.
- **Pivot rule:** Do not retry anything in `ideas.md`'s `Tried & Rejected` table. After 2–3 discards in the same idea family, record 1 concise row in `Tried & Rejected` and pivot to a different hotspot.
- **Logging:** Log every experiment in `results.tsv` (and `campaigns.tsv`), write temp logs under `/tmp`, and commit each kept win cleanly on the branch.

### Done condition
Run **10 experiments** (or stop early if all high-leverage hotspots for this subsystem are exhausted). At the end:
1. Run full `cargo test --release` and verify zero compiler warnings.
2. If you kept meaningful wins, update `docs/level-subsystem-baselines.md` for the affected levels.
3. Commit `results.tsv`, `campaigns.tsv`, and `ideas.md`, and summarize kept vs. discarded experiments with a before/after table.
```
