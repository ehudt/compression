# Ideas Ledger

Structured experiment ledger for `zstd_rs` autoresearch.
Older narrative logs from Phase 1 (120 experiments) are archived in
`docs/ideas-archive.md`.

**Rule for agents:** Check the **Tried & Rejected** table below before editing
code. Never retry a rejected family unless a prerequisite architectural change
listed in `Reopen only if` has landed.

---

## Completed Architectural Milestones (Phase 2 & 2.5)

| Milestone | Key change | Primary effect |
|---|---|---|
| Fast / DFast fix | Reference `kSearchStrength = 6`, `min_match`-byte hashing, `rep0` probe, backward match extension, removed destructive `looks_incompressible` bailout | L1 ratio `1.216 -> 2.846`, L3 ratio `2.121 -> 3.145` |
| Decoder hot paths | Cached predefined FSE decode tables, `SeqFseTable` packed entries, branchless `BitReader` reload, fused decode+execute, wildcopy literal/match loops, `xxhash` fast path, reusable `lit_scratch` | Decomp `443-517 -> 698-784 MB/s` (`76-92%` of C `zstd`) |
| Adaptive FSE sequences | RFC 8878 NCount serialization/deserialization, O(table_size) `FseCTable`, per-block Predefined / RLE / Custom FSE / Repeat mode selection | `+12-19%` ratio across all levels |
| RFC 8878 Huffman literals | Two-state interleaved FSE weight compression (all 256 symbols), backward bitstreams, 4-stream ILP interleaved decoding, treeless repeat blocks, fast inline bit-packing | Full two-way `zstd` interop on Silesia; L1-L16 ratio `98.1-99.8%` of ref |
| Encoder scratch & Fast/DFast speed | `BlockScratch` zero-alloc per-block buffer reuse, 128B length-code LUTs, unchecked Fast/DFast hot loops, small-input `<256 KiB` table clamping | L1 `267 -> 328 MB/s`, L3 `183 -> 251 MB/s` |
| NEON/SWAR row-based matcher (L5-12) | Cache-colocated `Row16`/`Row32` structs, NEON `vceqq_u8` + SWAR 7-bit tag matching, repcode probing, backward extension, cascading lazy lookahead | L5 `3.299/85 -> 3.366/116 MB/s`, L9 `3.447/23 -> 3.559/47.5 MB/s` |
| BtLazy2 & Optimal BT dynamic pricing | `BtLazy2` repcodes + cascading lazy + bounded `bt_skip`; `Optimal BT` dynamic per-block `OptPrices` (LL/ML/OF/lit quarter-bits), 3-byte repcodes & match splitting, `sufficient_len` BT early exit, packed `DpNode` + reused `OptScratch` | L13 `3.412 -> 3.626`, L16 `3.734/5.3 -> 3.762/5.8 MB/s`, L18 `3.837` |

---

## High-Leverage Untried Directions (Next Frontier for Autoresearch)

| Priority | Target | Idea | Expected axis | Notes |
|---|---|---|---|---|
| P0 | Decoder (all levels) | 2-symbol Huffman decode table (`HUF_decompress4X2`, 2 symbols per lookup) + fast non-overlapping match replay | Decompress | Remaining ~10-20% decomp gap to C `zstd` (`700-784` vs `800-959 MB/s`) |
| P0 | Fast / DFast (`1-4`) | Unroll / batch `parse_ranges_fast` & `dfast` + fuse sequence-count histogramming into `SequenceCollector` + faster Huffman tree/weight building | Compress speed | Ratio is `98.3-98.4%` of ref; main remaining gap is comp speed (`251-328` vs `400-773 MB/s`) |
| P0 | Greedy / Lazy (`5-12`) | Deferred/lazy row updates (`next_to_update` watermark like `ZSTD_row_update`) + prefetch next row/candidate | Compress speed | Ratio is already `99.4-99.8%` of ref; `skip` currently inserts immediately on every match |
| P1 | BtLazy2 (`13-15`) | True DUBT deferred tree insertion (`ZSTD_updateDUBT`: only link into `hash_table`, sort into BT lazily on search) | Compress speed & ratio | Would speed up L13 from `8.6` toward `15+ MB/s` while keeping or improving `3.626` ratio |
| P1 | Optimal BT (`16-19`) | Larger DP chunk (`1024-4096`, `ZSTD_OPT_NUM`), precomputed `ml_price` table (128 entries), and DUBT deferred insertion | Ratio & speed | L16 is `3.762 @ 5.8 MB/s` vs ref `3.833 @ 7.1 MB/s` |
| P2 | Encoder (all levels) | Faster FSE table mode selection (skip full `FseCTable` build when heuristic shows Repeat/Predefined clearly wins) + fast `build_huffman_table` | Compress speed | Cuts per-block entropy-coding overhead across L1-L5 |
| P2 | Fast / DFast (`1-4`) | 2-repcode (`rep0`/`rep1`) or `pos+2` rep check in `DFast`, and `hash_table` 32-bit base-relative offsets | Ratio / speed | Small ratio lift on L1-L4 (`98.3% -> ~99%`) if speed stays neutral |
| P3 | Frame / CLI | Long-distance matching (`--long` / LDM) for large repetitive inputs (>8 MiB windows) | Ratio (large files) | Orthogonal feature; not needed for Silesia 12-file baseline |

---

## Tried & Rejected Families (Do Not Repeat)

| Idea family | Subsystem | Attempts | Why rejected | Reopen only if |
|---|---|---|---|---|
| Direct-only implied final Huffman weight (128->129) | Cross-cutting | 6 | Sub-visible gain without full FSE weights (superseded by Phase 2 full FSE Huffman weights) | Superseded — already implemented |
| DFast isolated hash-load / slice-conversion micro-tweaks | DFast | 6+ | Below Silesia noise floor (`<2%`) or regressed L4 | Part of broader hot-loop rewrite |
| Blunt `target_length` early-accept cutoff in Lazy/Lazy2 | Lazy/Lazy2 | 3 | Collapses L6 ratio (`target_length=4` disables lookahead; `early_accept = target_length.max(64)` is implemented) | Using a separate `nice_len >= 64` threshold, never raw `target_length` |
| Lazy/Lazy2 miss-skipping on `m0 == None` | Lazy/Lazy2 | 1 | Immediately drops ratio on L6/L8 | Paired with careful speed/ratio target |
| Per-position DFast dual-candidate comparison (always eval both) | DFast | 2 | Costs 3-8% speed for ~0.001 ratio | Superseded by `pos+1` long lookahead |
| Full `bt_find_insert` interior reinsertion in BtLazy2 | BtLazy2 | 1 | Perturbed BT state and cratered L13 speed (superseded by bounded `bt_insert_only`) | True DUBT deferred queue (`ZSTD_updateDUBT`) |
| Storing Huffman decode table inside encoder `HuffmanTable` | Cross-cutting | 3 | Bloated encoder table copies (superseded by separate `HuffmanDecodeTable` cached in decoder) | Superseded — already implemented |
| Per-read branch in `BitReader::read_bits` | Decoder | 1 | Extra branch slower than unconditional reload (superseded by batched `read_bits_fast` + `reload`) | Superseded — already implemented |
| Deferring `Vec::set_len` inside overlapping match replay | Decoder | 1 | Regressed 1-3% vs chunked pointer copy (superseded by wildcopy buffer) | Superseded — already implemented |
| Replacing DFast with Greedy wholesale at L3-4 | DFast | 1 | Cut L3/L4 speed in half | Never |
| Synthetic `weighted`-only micro-optimizations | Cross-cutting | 10+ | Repeatedly false-positived on tiny synthetic buffers while Silesia stayed flat | Never trust `weighted` without Silesia |
