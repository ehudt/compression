# Ideas Ledger

Structured experiment ledger for `zstd_rs` autoresearch.
Older narrative logs from Phase 1 (120 experiments) are archived in
`docs/ideas-archive.md`.

**Rule for agents:** Check the **Tried & Rejected** table below before editing
code. Never retry a rejected family unless a prerequisite architectural change
listed in `Reopen only if` has landed.

---

## Completed Architectural Milestones (Phase 2)

| Milestone | Key change | Primary effect |
|---|---|---|
| Fast / DFast fix | Reference `kSearchStrength = 6`, `min_match`-byte hashing, `rep0` probe, backward match extension, removed destructive `looks_incompressible` bailout | L1 ratio `1.216 -> 2.846`, L3 ratio `2.121 -> 3.145` |
| Decoder hot paths | Cached predefined FSE decode tables, branchless `BitReader::read_bits_fast`, 2 reloads/seq, fused decode+execute, zero-copy raw literals | `+18–26%` decompression throughput across levels |
| Adaptive FSE sequences | RFC 8878 NCount serialization/deserialization, O(table_size) `FseCTable`, per-block Predefined / RLE / Custom FSE / Repeat mode selection | `+12–19%` ratio across all levels |
| RFC 8878 Huffman literals | Two-state interleaved FSE weight compression (all 256 symbols), backward bitstreams, 4-stream ILP interleaved decoding, treeless repeat blocks, `u32`-chunked `BitWriter` | Full two-way `zstd` interop on Silesia; L1–L16 ratio within ~1–3% of ref |
| BT / Optimal + Greedy/Lazy + Contexts | Prefix-bounded BT traversal, Pareto multi-candidate + repcode-aware Optimal DP with per-byte literal entropy, 5-byte hashing + tail-byte filter for Greedy/Lazy, reusable `Compressor`/`Decompressor` (+ thread-local reuse) | L16 ratio `3.149 -> 3.734`, L5–L13 faster + higher ratio |

---

## High-Leverage Untried Directions (Next Frontier)

| Priority | Target | Idea | Expected axis | Notes |
|---|---|---|---|---|
| P0 | Decoder (all levels) | Huffman 2-symbol (`HUF_decompress4X2`) or 11-bit table + wildcopy literal/match loops | Decompress | Decompression is the largest remaining gap vs ref `zstd` |
| P0 | Greedy / Lazy (`5-12`) | Row-based hash matcher (SIMD/SWAR tag matching like modern zstd `ZSTD_RowFindBestMatch`) | Compress speed | Replaces chain-walking cache misses on levels 5–12 |
| P1 | Fast / DFast (`1-4`) | Unchecked hot-loop pointer indexing + fast `BitWriter` inline literal encoding | Compress speed | Ratio is already ~98.6% of ref; room to close speed gap |
| P1 | BtLazy2 (`13-15`) | Better BT interior insertion (bounded 2–3 positions or lazy-insert queue) + repcode check in `BtLazy2` | Ratio | Levels 13–15 currently trail L9 slightly (`3.412` vs `3.447`) |
| P2 | Optimal BT (`16-19`) | True block-level FSE/Huffman dynamic price table (update prices from previous block's actual LL/ML/OF/lit bit costs, matching `ZSTD_opt_updatePrices`) | Ratio | Closes remaining ~0.10 ratio gap at L16–19 |
| P2 | Encoder (all levels) | Scratch buffer reuse inside `Compressor` (`literals`, `sequences`, `BitWriter`, `dp` buffers) | Compress speed | Eliminates per-block `Vec` allocations |
| P3 | Frame / CLI | Small-input parameter clamping (`clevels.h` size tiers `<16K`, `<128K`, `<256K`) | Small-file speed | Avoids zeroing 4–16 MiB tables for tiny inputs |

---

## Tried & Rejected Families (Do Not Repeat)

| Idea family | Subsystem | Attempts | Why rejected | Reopen only if |
|---|---|---|---|---|
| Direct-only implied final Huffman weight (128→129) | Cross-cutting | 6 | Sub-visible gain without full FSE weights (now superseded by Phase 2 full FSE Huffman weights) | Superseded — already implemented |
| DFast isolated hash-load / slice-conversion micro-tweaks | DFast | 6+ | Below Silesia noise floor (`<2%`) or regressed L4 | Part of broader hot-loop rewrite |
| Blunt `target_length` chain-walk cutoff in Lazy/Lazy2 | Lazy/Lazy2 | 2 | Collapses L6 ratio (`target_length=4` is too short; `nice_len >= 64` is already implemented) | Using a separate `nice_len` heuristic, never `target_length` |
| Lazy/Lazy2 miss-skipping on `m0 == None` | Lazy/Lazy2 | 1 | Immediately drops ratio on L6/L8 | Paired with row-based matcher |
| Per-position DFast dual-candidate comparison (always eval both) | DFast | 2 | Costs 3–8% speed for ~0.001 ratio | Superseded by `pos+1` long lookahead |
| Broad `bt_find_insert` interior reinsertion in BtLazy2 | BtLazy2 | 1 | Perturbed BT state and cratered L13 ratio & speed | Using a proper DUBT lazy-insert queue |
| Storing Huffman decode table inside encoder `HuffmanTable` | Cross-cutting | 3 | Bloated encoder table copies (superseded by separate `HuffmanDecodeTable` cached in decoder) | Superseded — already implemented |
| Per-read branch in `BitReader::read_bits` | Decoder | 1 | Extra branch slower than unconditional reload (superseded by batched `read_bits_fast` + `reload`) | Superseded — already implemented |
| Deferring `Vec::set_len` inside overlapping match replay | Decoder | 1 | Regressed 1–3% vs chunked pointer copy | Replaced with full wildcopy buffer |
| Replacing DFast with Greedy wholesale at L3–4 | DFast | 1 | Cut L3/L4 speed in half | Never |
| Synthetic `weighted`-only micro-optimizations | Cross-cutting | 10+ | Repeatedly false-positived on tiny synthetic buffers while Silesia stayed flat | Never trust `weighted` without Silesia |
