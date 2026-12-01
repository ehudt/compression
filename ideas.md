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
| Fast / DFast speed campaign | 12B packed `EncodedSequence`, fused sequence counts, `ParseSink::sequence` 16B wildcopy fast path, branchless `xor+ctz` `match_length`, const-generic `MIN_MATCH`, 0-sentinel hash table, `word>>8` rep0 reuse, unchecked tree-reduced `u32` Huffman encoder, zero-alloc stack two-queue `build_lengths`, 4-way literal histogram | L1 `321 -> 479 MB/s` (+49%), L2 `261 -> 397 MB/s` (+52%), L3 `237 -> 324 MB/s` (+37%) with identical ratios |
| Decoder speed campaign | 16B unconditional `u128` literal/match wildcopy + inline 16B match loop + cold-outlined slow paths, exact `content_size+32` pre-reserve (zero last-block `Vec` realloc), adaptive 2-symbol `4X2` + left-aligned branchless `4X1`/`1X` Huffman, zero-alloc stack FSE/Huffman header decoding, single-reload left-aligned sequence bitstream (`bits_consumed <= 38`) | Decomp `682-784 -> 1090-1299 MB/s` (+44-66% across L1-L16; **124-144% of C `zstd 1.5.7`**) with identical ratios |

---

## High-Leverage Untried Directions (Next Frontier for Autoresearch)

| Priority | Target | Idea | Expected axis | Notes |
|---|---|---|---|---|
| P0 | Greedy / Lazy (`5-12`) | Deferred/lazy row updates (`next_to_update` watermark like `ZSTD_row_update`) + prefetch next row/candidate | Compress speed | Ratio is already `99.4-99.8%` of ref; `skip` currently inserts immediately on every match |
| P1 | BtLazy2 (`13-15`) | True DUBT deferred tree insertion (`ZSTD_updateDUBT`: only link into `hash_table`, sort into BT lazily on search) | Compress speed & ratio | Would speed up L13 from `8.6` toward `15+ MB/s` while keeping or improving `3.626` ratio |
| P1 | Optimal BT (`16-19`) | Larger DP chunk (`1024-4096`, `ZSTD_OPT_NUM`), precomputed `ml_price` table (128 entries), and DUBT deferred insertion | Ratio & speed | L16 is `3.762 @ 5.8 MB/s` vs ref `3.833 @ 7.1 MB/s` |
| P2 | Fast / DFast (`1-4`) | `rep1` (`offset_2`) zero-literal chaining after matches + fast treeless Huffman reuse heuristic in `encode_literals_into` | Ratio & speed | L1-L3 now at `324-479 MB/s` (62-81% of C `zstd`); `rep1` chaining can lift ratio (`98.3% -> ~99%`) and skip hash probes |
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
| Direct-to-`out` block writes bypassing `scratch.payload`/`seq_section` | Frame / Encoder | 1 | Regressed L1-L3 (-0.7% to -3.5%): unaligned bitstream writes into cold mmap pages lose to hot L2 scratch + contiguous memcpy | Caller reuses pre-faulted output buffer |
| 5-bit hash tags packed in Fast/DFast `u32` hash tables & 2-step Fast miss unrolling | Fast / DFast | 2 | Extra ALU/branch overhead hurt or stayed `<2%` on Apple Silicon (large L2 already caches 1-2 MiB windows; 2-step wasted speculative hash work on hits) | Smaller-L2 targets or full C-zstd pipeline rewrite |
| Dropping `m_pos + 2` post-match hash inserts in Fast/DFast | Fast / DFast | 1 | Unbudgeted ratio loss (-0.6% L2, -1.3% L3) for `<1%` L2/L3 speed gain | Never without compensating ratio lift |
| Simultaneous 4-stream ILP Huffman encoding with compaction pass | Encoder | 1 | Regressed L1/L2 (-1.5%/-3.5%): 24+ live GPRs spilled and added compaction copy vs sequential tree-reduced `u32` encoder | Architecture with 32+ GPRs or zero-compaction layout |
| Duplicated sequence fast/slow loop with 6-add prefix-sum reload check | Decoder | 1 | Regressed L1-L16 (-1.5% to -2.9%): loop duplication + 6 serial bit-offset adds hurt regalloc/IPC (superseded by single-loop `bits_consumed <= 38` skip-reload) | Superseded — already implemented |
| Unconditional 2-symbol Huffman `4X2` without bits/sym gating | Decoder | 1 | Regressed L3/L9 (-2.0%/-6.8%) on high-entropy blocks (~7 bits/sym) due to 2048-entry table builds and overlapping `u16` stores when `nb_syms==1` (superseded by adaptive `<6 bits/sym` gated `4X2` + left-aligned `4X1`) | Superseded — already implemented |
| Branchless `csel` over `raw_offset > 3` repeat-offset resolution | Decoder | 1 | Regressed L1-L16 (-2.6% to -6.9%): forces a loop-carried data dependency on `rep0/rep1/rep2` for every sequence instead of letting the branch break it on the 75-85% non-repcode path | Only for workloads with ~50/50 repcode/non-repcode split |
| Per-block streaming `XXHash64` inside decompression block loop | Decoder | 1 | Regressed L1-L16 (-3.7% to -9.5%): sweeping 128 KiB per block thrashes Apple Silicon's 128 KiB L1d (evicting tables/history), while end-of-frame `xxhash32` already runs at ~14 GB/s out of L2/SLC | Streaming/multi-hundred-MiB frames exceeding SLC |
