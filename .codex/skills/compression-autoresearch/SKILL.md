---
name: compression-autoresearch
description: Autonomous research loop to improve this repo's compression engine toward reference zstd baselines. Uses a two-stage ours-only Silesia flow (fast subset screen + full Silesia confirmation) and a structured ideas ledger.
---

# Compression Autoresearch

Run an autonomous experiment loop for `zstd_rs` (`src/`).
The goal is to close the remaining gap with reference `zstd` on compression
throughput, decompression throughput, and compression ratio at each level.

Never accept an unbudgeted tradeoff (check `docs/level-subsystem-baselines.md`).
Never compromise frame correctness or two-way `zstd` interoperability.

## When NOT to use this single-experiment loop

Single-shot hill-climbing stalls on multi-file architectural features (such as
new format sections or whole new matcher data structures). If a task requires
implementing a multi-step feature from `ideas.md`, build it on a feature branch
with unit + interop tests first, and return to autoresearch for tuning.

## Required reading (compact)

Read these before changing code:

1. `docs/level-subsystem-baselines.md` — current per-level `zstd_rs` vs `zstd` numbers & tradeoff budgets
2. `ideas.md` — compact ledger of untried high-leverage ideas and **Tried & Rejected** families (do not repeat rejected families!)
3. `tests/acceptance.rs` — two-way interop contract with system `zstd`

Do not edit benchmarks or tests unless the task is explicitly about measurement
or missing coverage.

## Setup

1. **Stay on the current branch.** Stack commits cleanly on HEAD.
2. Confirm clean worktree and schema:
   ```bash
   python3 scripts/autoresearch_log.py ensure-files --results results.tsv --campaigns campaigns.tsv
   ```
3. Create a temp log directory outside the repo:
   ```bash
   LOG_DIR=$(mktemp -d /tmp/compression-autoresearch-XXXXXX)
   ```
4. Ensure `~/silesia/` exists (`--download` once if absent).
5. Read `docs/level-subsystem-baselines.md` and `ideas.md`.
6. **Check deduplication:** verify your planned idea family is NOT in `ideas.md`'s
   `Tried & Rejected` table.
7. Establish **one** campaign baseline before editing code (reuse it across 5–10
   experiments while HEAD, target, and levels match).

## Benchmark policy (fast, ours-only, two-stage)

**NEVER pass `--implementation both` during experiment iterations.**
Re-running reference `zstd` (especially `-19`) on every experiment wastes
minutes and causes timeouts. Compare against the static reference table in
`docs/level-subsystem-baselines.md`, and run `--implementation ours` only.

### Stage 1: Fast Silesia subset screen (~2–5s)

Run a 3-file representative subset (`dickens` text, `ooffice` binary, `x-ray`
high-entropy image, ~24 MiB total) with `--warmup-iterations 0` first:

```bash
cargo run --release --example silesia_bench -- \
  --implementation ours \
  --files dickens,ooffice,x-ray \
  --levels <affected-levels> \
  --warmup-iterations 0 \
  --min-bench-ms 100 \
  > "$LOG_DIR/silesia-fast.log" 2>&1
```

If Stage 1 is flat (`<1.5%` on target axis) or regresses an unbudgeted axis,
**discard immediately** without spending time on full Silesia!

### Stage 2: Full Silesia confirmation (only when Stage 1 clears)

```bash
cargo run --release --example silesia_bench -- \
  --implementation ours \
  --levels <affected-levels> \
  --min-bench-ms 200 \
  --warmup-iterations 1 \
  --measure-iterations 1 \
  > "$LOG_DIR/silesia-full.log" 2>&1
```

Subsystem level spreads:
- `Fast`: `1,2`
- `DFast`: `3,4`
- `Greedy`: `5`
- `Lazy / Lazy2`: `6,8,12`
- `BtLazy2`: `13,15`
- `Optimal BT`: `16,18,19` (use `16,18` for faster iteration, confirm `19` on keeps)
- `Cross-cutting / Decoder`: `1,3,9,16`

## Experiment loop

1. **Pick a target** from `ideas.md` (High-Leverage Untried Directions) and
   `docs/level-subsystem-baselines.md`.
2. **Profile first** if optimizing throughput (do not guess hot paths):
   ```bash
   cargo run --profile profiling --features profiling -- \
     --profile-cpu /tmp/profile.svg --profile-repeat 20 --profile-min-ms 500 \
     compress 3 ~/silesia/dickens /tmp/out.zst
   ```
3. **Edit code** cleanly (zero warnings).
4. **Correctness check** (fast, ~0.5s):
   ```bash
   cargo test --test acceptance > "$LOG_DIR/acceptance.log" 2>&1
   ```
   If acceptance fails, fix or discard immediately.
5. **Stage 1 fast screen** on the 3-file Silesia subset (`--implementation ours`).
   Discard immediately if it misses.
6. **Stage 2 full Silesia confirmation** (`--implementation ours`).
   - Throughput wins must be **≥ 2%** on affected levels (rerun once if 2–4% to confirm).
   - Ratio wins must be **≥ 0.3%** (or clearly visible across multiple files) without exceeding the subsystem speed budget.
   - If the change touches frame, literals, sequences, or checksums, run full `cargo test` before keeping.
7. **Log outcome** in `results.tsv` (and `campaigns.tsv`), keep or revert, and
   update `ideas.md` table (add 1 concise row to `Tried & Rejected` if a family
   fails twice; never append multi-paragraph essays).
8. **Pivot rule:** after 2–3 discards in the same idea family, stop probing it,
   add it to `Tried & Rejected` in `ideas.md`, and pivot to a different row in
   `High-Leverage Untried Directions`.

## Safety & Committing

- **Never run more than one benchmark at a time.**
- Write temp logs under `/tmp`, never in the repo root.
- Commit `results.tsv`, `campaigns.tsv`, and `ideas.md` at the end of a run
  even if all experiments were discarded.
- Aim for **5–10 experiments per campaign baseline** (enabled by Stage 1 fast
  subset screening + `--implementation ours`).
