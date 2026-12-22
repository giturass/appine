# Tier 1 DBT Cold-Translation Performance Investigation

> **Date**: 2026-12-16
> **Branch / Revision**: `dbt` baseline `f4140be4` (includes Waves 1–9 from `docs/firefox-gui-perf.md`); Wave 1 (P2 + P5-a) landed in `a8cbed52`; Wave 2 (P1) landed in `6d037eff`; Wave 3 (P3 + P4) landed in `5598d893`; Wave 4a (P5-b) landed in `51707385`; Wave 4b (Phase 2) prototyped, profiled, and rejected on top of `51707385`
> **Workload**: Alpine 3.24 `aarch64`, Mozilla Firefox `160.0-r0` (`MOZ_ENABLE_WAYLAND=1`, warm profile `/tmp/ff-w5-p2`, empty `.dbt` cache vs. warm `.dbt` cache)
> **Goal**: Measure live Tier 1 DBT translation overhead during cold startup of large binaries (`libxul.so`) and identify Pareto-optimal improvements with zero regression to warm startup, steady-state JIT code quality (`FULL_ANIM`, grouping rate, forward-branch folding, `.dbt` cache density), Tier 0 parity, or RSS bounds.
> **Key references**: `core/engine/src/c/{dbt.c,dbt_translate.c,dbt_group.c,dbt_cache.c,dbt_internal.h,internal.h}`, `core/engine/build.rs`, `docs/firefox-gui-perf.md`, and `.agents/maps/engine/{dbt,dbt-cache,dbt-opt}.md`.

---

## Executive Summary

Launching Firefox 160.0 with an empty `.dbt` disk cache takes **2,013.8 ms** to `PHASE:READY` (`window` at **1,639.8 ms**), compared to **1,236.3 ms** (`window` at **995.6 ms**) with a populated `.dbt` cache on the exact same Firefox profile. That **+777.5 ms (+62.9%)** gap on an Apple Silicon VM translates to roughly **2–4+ seconds** on mobile ARM64 big.LITTLE cores.

Unbiased frame-pointer `perf` profiles confirm that live Tier 1 translation, installation, I-cache synchronization, and dispatch (`dbt_run` excluding translated guest execution) consume **813 ms (47.0%)** of Parent main-thread CPU and **1,364 ms (46.5%)** across all threads during empty-cache startup, versus **75 ms (7.8%)** and **167 ms (8.6%)** with a warm `.dbt` cache.

Two orthogonal Pareto tracks address this gap without degrading generated code:

| Track | Scope | Codegen Impact | Estimated Parent Savings | Share of `+777.5 ms` Gap |
|---|---|---|---:|---:|
| **Phase 1 (P1–P5)** | Single-thread live batching, `scan_block`/`try_inline_leaf_bl` fast paths, `dbt_plan_group` deduplication, decode/analysis fusion, and cold table/template/fault optimizations | Bit-identical (zero quality loss) | **~300–450 ms** | **~39%–58%** |
| **Phase 2** | Demand-driven background frontier pre-translation on idle sibling cores (large immutable ELFs without `.dbt`) | Identical templates; reuses `collect_template_batch` | **Evaluated & rejected** (capped at `-20` to `-42 ms` vs. `>= 80–100 ms` gate) | See Wave 4b Closure below |

*Note: Figures labeled **measured** come directly from `perf` profiles or `ff-bench-prof` telemetry; figures labeled **simulated** come from replaying startup-ordered block sequences from the freshly generated `libxul.so.dbt`; figures labeled **estimated** are projections derived from those measurements.*

---

## Testbed and Methodology

- **Host**: Colima ARM64 Linux VM (`aarch64`, 8 vCPUs on Apple Silicon), VM-local ext4 (`/ltp`).
- **Build**: Release `ff-bench-prof` at `f4140be4` compiled with frame pointers and debug symbols (`RUSTFLAGS="-C force-frame-pointers=yes -C debuginfo=2"`, `CFLAGS="-fno-omit-frame-pointer -g"`).
- **Profiling protocol**: Wrapped the full benchmark invocation with `perf record -F 999 -e cpu-clock -g --call-graph fp` and **without** `APPINE_PERF_MAP` to avoid observer overhead. Slicing `perf script` timestamps to `[t_first_guest, t_first_guest + ready_ms]` yielded 2,933 startup samples (empty `.dbt`) and 1,939 startup samples (warm `.dbt`).
- **Line-level attribution**: Resolved every sample PC through `nm -n` and `addr2line -a -f -i` to recover exact inlined C functions and source lines.
- **Structural simulation**: Analyzed the freshly persisted `163.97 MiB` `libxul.so.dbt` (`301,832` blocks, `4,971,736` guest instructions) in startup order to measure exact `BL` callee reuse, batch hit/waste rates, memop distributions, and link-table miss rates.

---

## Baseline Measurements (Empty `.dbt` vs. Warm `.dbt`)

### End-to-End Startup Comparison

Both runs used the same warm Firefox profile (`/tmp/ff-w5-p2`). Pass 1 started from an empty `dbt-cache/`; Pass 2 ran immediately after Pass 1 persisted `.dbt` images.

| Metric (Measured) | Empty `.dbt` | Warm `.dbt` | Delta |
|---|---:|---:|---:|
| `window` (first `xdg_toplevel` map) | 1,639.8 ms | 995.6 ms | **+644.2 ms (+64.7%)** |
| `ready` (`PHASE:READY`) | **2,013.8 ms** | **1,236.3 ms** | **+777.5 ms (+62.9%)** |
| Mid-startup code-cache flushes | 0 | 0 | 0 |
| Total installed blocks / shared templates | 599,839 / 118,599 | 135,149 / 75,076 | +464,690 blocks |
| Live-translated blocks (`blocks - shared`) | **481,240** | 60,073 | **+421,167 live blocks** |
| Guest insns / memops / grouped | 9.31M / 3.30M / 54.0% | - | - |
| `exits_chain` / `exits_lookup` | 521,652 / 40,575 | 121,539 / 12,254 | +400,113 / +28,321 |
| `VmRSS` / `RssAnon` | 939.9 / 550.3 MiB | 953.6 / 371.6 MiB | -13.7 / +178.7 MiB |
| Parent main thread (`guest-2`) total CPU | 1,731 ms | 965 ms | +766 ms |
| Parent translated guest execution (`[unknown]`) | 831 ms (48.0%) | 775 ms (80.3%) | +56 ms |
| **Parent live DBT overhead (`dbt_run` excl. JIT)** | **813 ms (47.0%)** | **75 ms (7.8%)** | **+738 ms** |
| **All-threads live DBT overhead** | **1,364 ms (46.5%)** | **167 ms (8.6%)** | **+1,197 ms** |

### Live DBT CPU Breakdown

Exclusive + callee breakdown of the **813 ms Parent / 1,364 ms All-Threads** live DBT budget during empty-cache startup:

| Stage / Symbol | Parent (ms) | All Threads (ms) | Dominant Sub-Costs (`addr2line` Verified) |
|---|---:|---:|---|
| 1. `dbt_translate_insn` (excl. `dbt_plan_group`) | 166 | 261 | Self `67/101`: `dbt_tier0_base_defined` `26/36`, dispatch `18/31`, `affine_update` `15/21`, `konst_update` `7/11` (`is_flagm` alone `13/19`). Callees: `emit_operands` `25/37`, `translate_branch_sys` `17/25`, `dbt_decode_memop` `12/18`, `emit_memop` `9/16`, `dbt_emit_member` `8/10`, `dbt_dp_operands` `6/8`, `dbt_grp_acquire` `5/14`. |
| 2. `dbt_plan_group` | 129 | 220 | Self `85/138`: `affine_group_scan` `32/45`, `keeps_group_step` `19/35`, `xlate_insn`/`pc` `11/19`, `const_group_scan` `6/12`, `dbt_is_atomic` `5/7`. Callees: `uses_t2` `17/33`, `dbt_dp_operands` `13/22`, `dbt_decode_memop` `10/15`. |
| 3. `sync_written` / `dbt_sync_all` | 123 | 200 | User `88/136`: **79.4%** (`70/107`) stalled on `isb` waiting for `dsb ish` (`internal.h:144`), **15.6%** (`15/22`) at `dsb ishst` (`internal.h:134`), **1.9%** (`3/3`) on `ic ivau`. Kernel `31/56`: first-touch RX page faults on `ic ivau` (`__pi_caches_clean_inval_pou` `20/34`, spinlock `4/8`). |
| 4. `scan_block` (+ `resolve_fwd_branches`, `try_inline_leaf_bl`) | 95 | 155 | `try_inline_leaf_bl` `27/49`, main branch/term loop `26/38`, `dbt_insn_uses_fp` `20/28`, stack zeroing (`targeted[16]` + `cands[1023]`) `8/18`, `resolve_fwd_branches` `6/10`. |
| 5. `dbt_run` dispatch / lookup / locks / RW faults | 79 | 139 | Self dispatch/lookup `40/62`, demand-zero RW faults in `d->cache` `18/33`, lock/table probe overhead. |
| 6. `dbt_template_store` | 53 | 79 | Demand-zero page faults in 512 MiB `templates.arena` `26/38`, `memcpy` `9/12`, `dbt_publish_template` `6/11`, `arena_lock`/self `8/10`. |
| 7. `prepare_block` loop / init / copy | 49 | 87 | Per-instruction translate loop overhead `23/38`, init/resets/`immutable_source_find` `8/14`. |
| 8. `dbt_link_block` | 41–46 | 70–82 | ~80% spent on `dbt_table_find_locked` DRAM misses probing the 16 MiB `d->table`. |
| 9. `dbt_template_fetch` | 23 | 50 | False-positive hash-bucket collisions: 44% of buckets become non-empty after 300k blocks, forcing shard mutex acquisition and DRAM pointer chases into `templates.arena` only to miss. |
| 10. `dbt_table_insert` + `table_rebuild` | 15 | 27 | 8 sequential table doublings ($2^{12} \to 2^{20}$) because `appine_dbt_reserve_table` only runs when loading a `.dbt` disk file. |
| 11. `copy_and_reloc` + `valid_prep` | 11 | 16 | `valid_prep` runs `memcmp` twice under `!alone` even on verified `d->immutable` sources. |
| 12. `dbt_emit_stubs` / `dbt_try_fast_loop` / `dbt_trace_trampoline` | 11 / 8 / 4 | 22 / 13 / 11 | Already well-gated; `dbt_trace_trampoline` is 0.2% of Parent CPU. |

### Cross-Function Inlined Hot Helpers

Aggregating `addr2line` inline frames across all callers highlights helpers whose cost spreads across multiple translation stages:

| Helper | Parent (ms) | All Threads (ms) | Primary Callers |
|---|---:|---:|---|
| `sync_code_ranges` | 88 | 134 | `sync_written` |
| `dbt_table_find_locked` | 31 | 48 | `dbt_link_block`, `dbt_run` |
| `dbt_decode_memop` | 27 | 38 | `dbt_translate_insn`, `dbt_plan_group`, `try_inline_leaf_bl` |
| `dbt_insn_uses_fp` | 25 | 34 | `scan_block` |
| `dbt_tier0_base_defined` | 25 | 34 | `dbt_translate_insn` |
| `dbt_dp_operands` | 18 | 29 | `dbt_plan_group`, `dbt_translate_insn` |
| `stolen_in` | 14 | 26 | `emit_operands`, `uses_t2` |
| `uses_t2` | 12 | 22 | `keeps_group_step` |
| `is_flagm` | 13 | 19 | `translate_insn_body`, `konst_update`, `affine_update` |

### Structural Metrics from `libxul.so.dbt`

Inspecting the freshly generated `163.97 MiB` `libxul.so.dbt` (`301,832` blocks, `4,971,736` guest instructions) provides exact workload parameters:

- **Block geometry**: mean `nguest = 16.5`, mean `nhost = 87.1` (5.29x), mean `nlinks = 3.12`, mean `nrelocs = 7.76`.
- **Feature incidence**: forward-branch folding in `56,622` blocks (18.8%), `.rodata` constant folding in `8,107` blocks (2.7%), fast loops in `3,115` blocks (1.0%).
- **`BL` callee concentration**: **60.2%** of all blocks (`181,555`) end in `BL`, targeting only `25,239` unique callees (mean **7.19 callers per callee**).
- **Memop counts per block**: `0` memops: 60,995; `1`: 41,111; `2`: 43,093; `3–4`: 46,412; `5+`: 110,221. The final memop in each block accounts for `240,837 / 1,758,471` (**13.7%**) of all memops.
- **Cold link-table miss rate**: sequential replay of `dbt_link_block` target lookups yields **75.9% misses** (`714,191` misses vs. `226,581` hits).
- **Multi-core timeline**: throughout the 2,014 ms cold startup, Parent saturates 1 core while the remaining 7 cores average only `0.5–0.7` active cores combined (**85%–90% idle capacity**).

---

## Pareto Optimization Proposals

### Phase 1: Single-Thread, Bit-Identical Codegen (P1–P5)

Every proposal in Phase 1 produces identical translated machine code and `.dbt` caches. Gains apply across all workloads, single-core or multi-core, with no warm-cache or steady-state tradeoff.

#### P1. Live Unconditional Batch Translation and Immutable `valid_prep` Fast Path *(Implemented in Wave 2)*

- **Status**: Implemented and verified on top of Wave 1 (`e2b65f51`) with empirical refinements: strictly unconditional chains including pure folded `if/else` diamonds (`PREP_FOLLOW_UNCOND`, zero-scan precomputed in `prepare_block`, `K = 8`, `16 MiB` headroom), Bloom-filtered `filter_batch_candidates` with hoisted source/memop/shared/parked checks and 64 B `batch_pcs`, and `verified_immutable` enabled for both live immutable blocks and shared anonymous template hits. Live linear fallthrough (both recursive `K = 8` and 1-hop `64 MiB`-capped) was empirically rejected because wasted live translations cost more CPU than saved barriers and triggered mid-startup 128 MiB flushes.

- **Targets**: `sync_written` (`123/200 ms`), `dbt_run` dispatch and locking (`79/139 ms`), `valid_prep` (`11/16 ms`).
- **Locations**: `core/engine/src/c/dbt.c` (`valid_prep` L968, `collect_template_batch` L2650, `dbt_run` L3074), `core/engine/src/c/dbt_cache.c` (`sync_written` L84), `core/engine/src/c/internal.h` (`sync_code_ranges` L115).
- **Problem**: Warm template materialization (`collect_template_batch`) and disk `.dbt` loading (`install_mapped_direct`) amortize locking, linking, and I-cache barriers over multi-block batches. Cold live translation runs strictly 1 block per JIT exit, paying a full `dsb ish` + `ic ivau` + `dsb ish` + `isb` barrier (`79.4%` of `sync_written` user time) on every single translated block. Meanwhile, `valid_prep` runs two `memcmp` passes under `!alone` even for blocks verified from `d->immutable` file mappings.
- **Simulated batching impact** (startup-ordered replay on `libxul.so.dbt`):

| Batch Policy | Target Hit Rate | Batch Cap `K` | Mean Batch Size | Sync / Exit Reduction | Extra (Wasted) Blocks |
|---|---:|---:|---:|---:|---:|
| Unconditional only (`B`, `BL`, ret-pad) | **99.9%** | `K = 4` | 1.48 | **-32.2%** | **0.07%** |
| Unconditional only (`B`, `BL`, ret-pad) | **99.9%** | `K = 8` | 1.54 | **-35.0%** | **0.08%** |
| Unconditional + same-page linear fallthrough | **84.2%** (ft) | `K = 4` | 2.20 | **-52.2%** | 4.97% |
| Unconditional + same-page linear fallthrough | **84.2%** (ft) | `K = 8` | 2.57 | **-58.9%** | 5.53% |

- **Design**:
  1. Add `collect_live_batch` on the live-translation path in `dbt_run` when translating from `d->immutable` sources with sufficient code-cache headroom (for example, `>= 16 MiB` free). After `prepare_block` finishes the demanded PC, follow up to `K = 4..8` untranslated unconditional targets (optionally extending to same-page linear fallthroughs, matching `collect_template_batch`), stage all prepared blocks under one `d->lock`, cross-link intra-batch edges, and issue a single `dbt_sync_all` barrier.
  2. Mark single- and two-page live blocks prepared from `d->immutable` regions as `p->verified_immutable = true` so `valid_prep` skips both redundant `memcmp` calls.
- **Estimated savings**: **~90–140 ms Parent** (**~150–230 ms All Threads**).
- **Constraints and risks**: Gate linear fallthrough behind code-cache headroom so speculative blocks cannot trigger a mid-startup 128 MiB flush. Stop batch expansion immediately at syscalls, traps, indirect branches, or unmapped/non-immutable pages to preserve precise exceptions.

#### P2. `scan_block` and `try_inline_leaf_bl` Fast Paths *(Landed in `a8cbed52`)*

- **Status**: Implemented and verified in `a8cbed52` (standalone P2 4x empty-`.dbt` A/B: `ready` median `2,023.6 -> 1,964.4 ms`, `-59.2 ms`, `4/4` wins; all-threads `scan_block` `150 -> 72 ms`, `-52%`).
- **Targets**: `scan_block` + `try_inline_leaf_bl` (`95/155 ms`).
- **Locations**: `core/engine/src/c/dbt.c` (`resolve_fwd_branches` L178, `try_inline_leaf_bl` L372, `scan_block` L482).
- **Problem**: `try_inline_leaf_bl` runs on 60.2% of blocks, performs an MMU lookup and a full `callee_writes_x30` memop scan even when the callee fails the basic leaf or bloat check immediately, and repeatedly rejects the same non-leaf callees (7.19 callers per callee on average). Inside `scan_block`, every instruction runs multi-branch `dbt_insn_uses_fp` checks and branch/terminator decoding even though ~75% of instructions are ordinary ALU or load/store operations.
- **Simulated `leaf_reject` direct-mapped cache hit rate** (startup-ordered `libxul.so.dbt`):

| Cache Size | Memory Footprint | Non-Leaf `BL` Reject Hit Rate |
|---:|---:|---:|
| 256 entries | 2 KiB | 65.1% |
| 512 entries | 4 KiB | 69.0% |
| **1,024 entries** | **8 KiB** | **72.3%** |
| 2,048 entries | 16 KiB | 75.2% |
| 4,096 entries | 32 KiB | 78.3% |

- **Design**:
  1. In `try_inline_leaf_bl`: defer `callee_writes_x30()` until *after* the callee passes both leaf and bloat-budget checks (eliminates >98% of `callee_writes_x30` + `dbt_decode_memop` calls); reuse the caller's `exec_span_view` instead of calling `appine_mmu_translate`; add a per-thread 8 KiB (1,024-entry, `inval_seq`-tagged) direct-mapped `leaf_reject` cache to reject 72.3% of repeated non-leaf callees in O(1).
  2. In `scan_block`:
     - Replace `dbt_insn_uses_fp` with the exact ARM64 encoding identity `(insn & 0x0c000000u) == 0x0c000000u` (covers all SIMD/FP data-processing and SIMD/FP load/store instructions in one mask-compare), handling `MRS`/`MSR FPSR`/`FPCR` only inside the system-instruction arm (`top == 0xa/0xb`).
     - Gate all branch, terminator, and system checks behind a single `if (UNLIKELY((insn & 0x1c000000u) == 0x14000000u))` test so 75% of instructions skip the entire branch classifier in 2 host instructions.
     - Move `block_bit_test(targeted, i + 1)` inside the `B`/`RET`/`BR` arms only; lazy-zero `targeted[16]` on the first forward branch; zero only `(block_len + 63) / 64` words of `x->grouped_bits`.
- **Estimated savings**: **~60–75 ms Parent** (**~100–125 ms All Threads**).
- **Constraints and risks**: Very low risk; verify bit-identical machine code against the existing scanner across the full test suite and Firefox block corpus.

#### P3. Eliminate `dbt_plan_group` Redundancy and `stolen_in` / `uses_t2` Overhead *(Implemented in Wave 3)*

- **Status**: Implemented and verified on top of Wave 2 (`6d037eff`) (standalone P3 4x empty-`.dbt` A/B: `window` med `-40.8 ms`, `ready` med `-38.9 ms`, `4/4` wins; steady iters 2–4 mean `-51.9 ms`; combined with P4 in Wave 3: group-planning + decoder symbols dropped `222 / 139 ms -> 128 / 80 ms`, `-42% / -42%`). Includes `struct regs::stolen_mask`, `need_t2`-gated branchless `uses_t2` + `simd_uses_t2`, `last_mem_idx` O(1) final-memop bypass and `scan_limit` clamping, `dbt_member_fits` stolen-pair-only fast path, `always_inline` `keeps_group_step_insn` with inline DP-imm/`MOV` fast paths, `plan_affine_uimm_step` direct unsigned-imm `LDR`/`STR` scanner, `has_fwd`-guarded `jst` zeroing, early-out before `jst` zeroing on `overwritten`/`!alias_mask`, memop-before-`dbt_is_atomic` disjointness, and dedicated straight-line `!has_fwd && fast_stream` affine scan loop.

- **Targets**: `dbt_plan_group` (`129/220 ms`) and `stolen_in` (`14/26 ms`).
- **Locations**: `core/engine/src/c/dbt_group.c` (`uses_t2` L81, `keeps_group_step` L102, `update_memop_aliases` L378, `dbt_plan_group` L555), `core/engine/src/c/dbt_internal.h` (`stolen_in` L1708).
- **Problem**: `stolen_in` performs 5 struct loads and 6 comparisons on every call across `emit_operands` and `uses_t2`. `keeps_group_step` calls `uses_t2` (`17/33 ms`) unconditionally, even when `clobbered` is already `true` or `o->n < 3` (where 3 temporary registers cannot be required). Long multi-memop blocks re-scan and re-decode the same trailing instructions (`dbt_dp_operands` `13/22 ms`, `dbt_decode_memop` `10/15 ms`) for every ungrouped lead memop, including the final memop of every block (`13.7%` of all memops), which can never form a 2+ member group.
- **Design**:
  1. Precompute `uint32_t stolen_mask` in `struct regs` so `stolen_in(regs, r)` reduces to `(regs->stolen_mask >> r) & 1u`.
  2. Pass `bool need_t2` (`!clobbered`) into `keeps_group_step` and skip `uses_t2` unless `need_t2 && o->n >= 3` (~95% call elimination); inline the remaining 3-operand check via bitmask popcount.
  3. Record `last_mem_idx` during `scan_block` so `dbt_translate_insn` skips `dbt_plan_group` in O(1) for blocks with `<= 1` memop and for the final memop (`i >= last_mem_idx`) of every block.
  4. Inside `dbt_plan_group`, bail out before zeroing `alias_jst` or starting the scan whenever `update_memop_aliases(lead)` leaves `alias_mask == 0` (for example, `ldr x0, [x0, #off]` overwriting its own base register with no active aliases).
  5. Optional follow-on inside P3: cache a compact 1-byte per-instruction tag during `scan_block` (or memoize decoded `memop` entries for multi-memop blocks) to remove quadratic $O(N \cdot M)$ re-decoding in long blocks (`33–1023` instructions).
- **Estimated savings**: **~60–90 ms Parent** (**~100–150 ms All Threads**).
- **Constraints and risks**: Pure refactoring; bit-identical output verifiable block-by-block.

#### P4. Fuse `dbt_tier0_base_defined`, Decode, `konst_update`, and `affine_update` + Cross-TU Inlining *(Implemented in Wave 3)*

- **Status**: Implemented and verified on top of Wave 2 (`6d037eff`) with empirical refinements: single-pass frequency-ordered `dbt_translate_insn` fusing Tier 0 base-whitelist checks (`dbt_tier0_probe` fallback only on rare/extended opcodes), decode, emission, and `konst`/`affine` updates (with `noinline` cold arms `translate_dp_reg_d`, `translate_simd_memop`, `translate_simd_dp`), inline verbatim-copy fast path in `emit_operands` (`noinline` `emit_operands_slow`), `<= 32 B` compacted `struct memop`, `static inline` hot decoders (`dbt_dp_operands`, `dbt_decode_memop`, `dbt_structure_bytes`, `dbt_decode_simd_memop`) in `dbt_internal.h`, and `prepare_block` hoisted `inline_st` + straight-line fast loop. A 4-file C unity build (`dbt_unity.c`) was empirically rejected in favor of keeping flat sibling translation units (preserving D8) plus `static inline` decoders, which beat unity build in 3/4 alternating A/B/C pairs.

- **Targets**: `dbt_translate_insn` (`166/261 ms`).
- **Locations**: `core/engine/src/c/dbt_translate.c` (`emit_operands` L128, `is_flagm` L1411, `konst_update` L1862, `affine_update` L2025, `dbt_translate_insn` L2147, `translate_insn_body` L2155), `core/engine/src/c/dbt_internal.h` (`dbt_tier0_base_defined` L2351), `core/engine/build.rs`.
- **Problem**: Every translated instruction undergoes four separate decode passes: `dbt_tier0_base_defined` (`25/34 ms`), `translate_insn_body`, `konst_update`, and `affine_update`. `is_flagm` runs three times per instruction (`13/19 ms` alone). Because `dbt.c`, `dbt_translate.c`, `dbt_group.c`, and `dbt_cache.c` compile as separate C translation units in `core/engine/build.rs`, hot decoders (`dbt_decode_memop` `38 ms`, `dbt_dp_operands` `29 ms`) and `dbt_translate_insn` incur cross-TU call overhead and register spills on every instruction.
- **Design**:
  1. Fuse `konst_update` and `affine_update` directly into `translate_insn_body`, reusing the already-decoded `rd`, `memop`, and immediates. This removes two redundant decode passes and all out-of-band `is_flagm` checks; uncommon instructions fall through to a shared `clear_rd` helper.
  2. Fold common ARMv8.0 encodings (`ADD/SUB imm`, `ADR/ADRP`, `MOVZ/MOVK`, `B/BL/B.cond/CBZ/TBZ/RET`, `LDR/STR/LDP/STP`) into `translate_insn_body`'s primary `FIELD(insn, 28, 25)` switch, calling the full `dbt_tier0_base_defined` whitelist only on rare/extended opcodes.
  3. Build the core DBT C files as a single unity unit (or enable ThinLTO / move hot inline decoders to `dbt_internal.h`) in `core/engine/build.rs`.
- **Estimated savings**: **~55–85 ms Parent** (**~90–140 ms All Threads**).
- **Constraints and risks**: Preserve exact Tier 0/Tier 1 whitelist parity and `konst`/`affine` invalidation semantics (especially for `SP`/`XZR` and writeback memops). Validate with existing 32-bit opcode parity tests and full block-output comparison.

#### P5. Cold Table, Template Store/Fetch, and Page-Fault Optimizations *(P5-a landed in `a8cbed52`; P5-b implemented in Wave 4a)*

- **Status**: P5-a (items 1–3 below) implemented and verified in `a8cbed52` with three `perf`-driven refinements: 1-word blocked 256 KiB `d->table_bloom` (single cache line per query/insert) + write prefetch inside `dbt_lookup_seq` on Bloom miss, separate L2-resident 1 MiB `templates.bucket_tags` (4-bit Bloom signature) + write prefetch on cold miss, and ELF pre-sizing capped at `2^16` slots (`1 MiB` / `49,152` blocks; `2^19` regressed L2 locality and page faults). P5-b (item 4) implemented and verified in Wave 4a on top of `5598d893` with empirical refinements: 2 MiB `MADV_HUGEPAGE` on `templates.arena` (`+20.2 ms` regression under order-9 fragmentation/compaction and concurrent `destroy_large_folio`) and locked 512 KiB RX-only `MADV_POPULATE_READ` (`+28.7 ms`) were empirically rejected in favor of 4K-page chunked `MADV_POPULATE_WRITE`/`READ` (`templates.arena` 128 KiB past 512 KiB under shard lock, unlocked atomic-CAS 128 KiB RW+RX `dbt_prefault_cache_unlocked` past 512 KiB with `note_written`, chunked 512 KiB `table_rebuild` `MADV_POPULATE_WRITE` when `table_count > 0`, and 128 KiB `d->blocks`/`d->words`/`d->table_used` past 256 KiB), with `EINVAL` kernel-fallback caching and strict tail reclamation on pool return/trim.
- **Targets**: `dbt_template_store` (`53/79 ms`), `dbt_link_block` (`41–46/70–82 ms`), `dbt_template_fetch` (`23/50 ms`), `table_rebuild` (`15/27 ms`), and kernel page faults (`104/208 ms` total across `templates.arena`, `sync_written` RX pages, and `d->cache` RW pages).
- **Locations**: `core/engine/src/c/dbt_cache.c` (`dbt_link_block` L257, `table_rebuild` L306, `dbt_table_insert` L329, `dbt_template_fetch` L1795, `template_alloc` L1858, `dbt_publish_template` L2176, `dbt_template_store` L2194), `core/engine/src/c/dbt.c` (`appine_dbt_reserve_table` L3535).
- **Design**:
  1. **L2-resident PC Bloom filter for `d->table` (128–256 KiB)**: With 75.9% of `dbt_link_block` target probes missing during cold startup, a 2-hash Bloom filter (`~7%` false-positive rate at 300k blocks, cleared on flush) rejects ~93% of misses in L2 cache instead of chasing random 16 MiB `d->table` DRAM lines. Also accelerates cold misses in `dbt_run`.
  2. **16-bit bucket tag filter on `templates.buckets` + lock-free `template_alloc` + fused store**:
     - Maintain `uint16_t bucket_tags[1 << 19]` (1 MiB demand-paged, OR'd with a 16-bit PC hash on publish, cleared on arena reset). `dbt_template_fetch` checks `bucket_tags[idx]` before acquiring a shard mutex or walking `templates.arena`, rejecting >99.9% of cold hash-bucket collisions.
     - Replace `templates.arena_lock` mutex (`481k` acquisitions) in `template_alloc` with an atomic CAS on `templates.used` (callers already hold a shard lock that excludes `dbt_template_lock_all`).
     - In `dbt_template_store`, skip `template_find` whenever the bucket is empty or misses `bucket_tags`.
  3. **ELF-size-based `d->table` pre-sizing on cold start**: When mapping a large `PROT_EXEC` ELF text segment (`> 16 MiB`, e.g., `libxul.so`) with no `.dbt` cache, call `appine_dbt_reserve_table` with a capped estimate (e.g., `text_bytes / 300`, capped at `2^19` slots) to eliminate 6–8 mid-startup `table_rebuild` doublings.
  4. **Page-fault amortization (evaluate with strict RSS gate)**: Benchmark `MADV_HUGEPAGE` on 2 MiB chunks of `templates.arena` (`26/38 ms` demand-zero faults) and chunked `MADV_POPULATE_READ` on newly written RX code-cache regions (`31/56 ms` first-touch RX faults inside `sync_written`'s `ic ivau`). Keep only sub-changes that preserve Android `RssAnon` budgets.
- **Estimated savings**: **~60–90 ms Parent** (**~100–150 ms All Threads**).
- **Constraints and risks**: Keep Bloom filter and `bucket_tags` memory ordering consistent with shard locks and flush resets; verify `RssAnon` and `POST_TRIM VmRSS` on both Linux and Android before adopting THP/prefault hints.

#### Combined Phase 1 Projection

Because P1–P5 target largely disjoint stages (barrier/dispatch, scanning, group planning, instruction decode/emit, and table/template/fault overhead), combining all five proposals is **estimated to save ~300–450 ms on Parent** (`2,014 ms -> ~1.55–1.70 s` on Colima ARM64, closing **~39%–58%** of the empty-`.dbt` gap, or roughly **1.5–2.5 seconds** on mobile ARM64 hardware) with bit-identical generated code.

---

### Phase 2: Multi-Core Architectural Lever (Demand-Driven Frontier Pre-Translation)

- **Rationale**: Even after Phase 1, live translation remains a substantial fraction of empty-cache startup while 85%–90% of sibling cores sit idle.
- **Trigger scope**: Only activate for large immutable ELF mappings (`> 8–16 MiB` `.text`) when no `.dbt` disk cache exists.
- **Mechanism**:
  1. During live translation/batch installation, the main thread pushes newly discovered untranslated high-confidence frontier targets (`BL` callees, return pads, unconditional `B` targets, which empirically hit at **99.9%**, and optionally linear fallthroughs at **84.2%**) into a bounded lock-free ring buffer (e.g., 2,048 entries; drop on full).
  2. 1–2 background worker threads translate directly from immutable `Arc<HostRegion>` (`FileMap` backing, touching neither guest `Mmu` nor `shootdown_users`) and publish into `templates.arena` using P5's lock-free allocator.
  3. Milliseconds later, when the main thread reaches those PCs, it hits `templates.arena` and installs them via the existing `collect_template_batch` fast path.
- **Engineering constraints**:
  - Snapshot `ro_immutable` mappings so `.rodata` constant folding stays consistent with foreground translation, and avoid contention on `d->lock`, `d->shared`, and `d->memops`.
  - Add mobile big.LITTLE backpressure: bound queue depth, pause workers when main-thread miss rate drops below threshold or memory pressure rises, and shut workers down once startup settles.
- **Sequencing**: Higher implementation and lifecycle complexity than Phase 1. Re-profile empty-cache startup after Phase 1 lands to confirm the remaining translation budget justifies Phase 2.

---

## Evaluated and Ruled-Out (Anti-Pareto) Directions

The following candidates were tested against empirical measurements and rejected as non-Pareto:

1. **Fast "unoptimized" Tier 1 mode (disabling memop grouping or forward-branch folding on cold start)**:
   - *Why rejected*: Grouping eliminates **54.0%** of memory checks (`1.78M / 3.30M`), and Wave 5b in `docs/firefox-gui-perf.md` proved forward-branch folding cuts guest startup execution by `-179 ms` while cutting code bloat by `-28.4%` (preventing 4/5 mid-startup 128 MiB flushes). Dropping these passes saves ~130–160 ms of translation at the cost of ~250–400 ms slower execution, mid-startup flushes, and degraded persisted `.dbt` caches.
2. **Speculative pre-translation of taken conditional branch targets**:
   - *Why rejected*: Replay of `libxul.so.dbt` in startup order shows only a **34.9%** hit rate (`146k` hits vs. `273k` wasted blocks). This confirms Wave 3 #7's budget caps (`4 MiB` / `8,192` blocks) and restricts Pareto-safe batching/prefetching to unconditional targets (`99.9%`) and bounded linear fallthroughs (`84.2%`).
3. **Blind linear AOT sweep of the full 105 MiB `libxul.so` `.text` section on cold start**:
   - *Why rejected*: Firefox startup touches only ~20% of `.text`. Blind linear translation wastes ~80% CPU/battery and overflows the 512 MiB `templates.arena`.
4. **Disabling trace-profiling trampolines during cold start**:
   - *Why rejected*: `dbt_trace_trampoline` measured only **4 ms Parent (0.2%) / 11 ms All Threads** during empty-cache startup. Disabling it saves negligible time while forfeiting first-run hot-trace promotion.
5. **Eliminating `goto retry_prepare` on `.rodata`-folded blocks**:
   - *Why rejected as a headline item*: Only **2.7%** of blocks (`8,107 / 301,832`) fold `.rodata`, capping the total potential gain at ~10–14 ms. Worth keeping only as a minor cleanup if `prepare_block` is touched anyway.

---

## Recommended Implementation Roadmap

| Wave | Status | Proposals | Parent Gain (Est. / Measured) | Risk & Scope |
|---|---|---|---|---|
| **Wave 1** | **Landed (`a8cbed52`)** | **P2** (`scan_block` / `try_inline_leaf_bl` fast paths) + **P5-a** (`d->table` Bloom filter, ELF pre-sizing, `templates.buckets` 16-bit tags, lock-free `template_alloc`) | Est. ~110–150 ms; **measured `-70.0 ms` `window`, `-90.2 ms` med / `-111.1 ms` mean `ready` (`6/6` wins)** | Localized changes, bit-identical codegen, lowest risk |
| **Wave 2** | **Landed (`6d037eff`)** | **P1** (`collect_prep_batch` live unconditional + pure-diamond batching + `verified_immutable` `valid_prep` bypass) | Est. ~90–140 ms (incl. fallthrough); **measured `-8.0 ms` med / `-12.3 ms` mean `window`, `-22.2 ms` med / `-16.3 ms` mean `ready` (`5/6` wins; `-21` to `-42 ms` across 16 alternating pairs), `exits_chain -31.7%`** | Reuses `install_batch` and `dbt_sync_all`; zero flushes, zero block bloat, bit-identical codegen |
| **Wave 3** | **Landed (`5598d893`)** | **P3** (`stolen_mask`, `uses_t2` pruning, `last_mem_idx`, `dbt_member_fits`, `plan_affine_uimm_step`, `keeps_group_step_insn`) + **P4** (fused `dbt_translate_insn`, `emit_operands` fast path, `static inline` decoders, `32 B` `memop`, `prepare_block` fast loop) | Est. ~100–160 ms; **measured `-82.1 ms` med / `-105.5 ms` mean `window`, `-91.6 ms` med / `-115.7 ms` mean `ready` (`6/6` wins); targeted `perf` `-166 ms all / -104 ms parent`** | Bit-identical across `415,571` Firefox blocks (`0` diffs); keeps flat sibling C TUs (unity build rejected) |
| **Wave 4a** | **Landed (`51707385`)** | **P5-b** (chunked `MADV_POPULATE_WRITE`/`READ` across `templates.arena`, unlocked RW+RX `d->cache`, `table_rebuild`, and `blocks`/`words`/`table_used` with strict tail reclamation and `EINVAL` fallback; 2 MiB THP and locked 512 KiB RX-only rejected) | **Measured `-40.6 ms` med `window`, `-42.5 ms` med `ready` (`5/6` wins; `9/10` across all 10 alternating pairs), warm `-48.7 ms` med (`4/4` wins); `-48.2%` minor faults (`-92.5%` Parent DBT faults), startup kernel CPU `-51 ms all / -28 ms parent`** | Bit-identical across `412,575` Firefox blocks (`0` diffs); zero RSS bloat, 4 KiB & 16 KiB host-page safe |
| **Wave 4b** | **Evaluated & Rejected** | **Phase 2** (demand-driven background frontier pre-translation across 9 iterations and 2 architectures: `templates.arena`-only and 4-phase direct `d->cache` install) | **Rejected**: `templates.arena`-only capped at `-20` to `-42 ms` (`+15–45 MiB` `RssAnon`, failing the `>= 80–100 ms` bar); direct `d->cache` hit the ARM64 `±128 MiB` `B`-offset flush cliff (`flushes=1` at `>= 28 MiB`) | Prototype reverted cleanly; see Wave 4b Investigation & Closure below |

---

## Wave 1 Results (`a8cbed52`: P2 + P5-a)

### End-to-End A/B and Verification

Alternating uninstrumented A/B runs on VM-local ext4 (`/ltp`, Firefox `160.0-r0`, warm profile `/tmp/ff-w5-p2`):

| Scenario | Baseline (`f4140be4`) | Wave 1 (`a8cbed52`) | Delta |
|---|---:|---:|---:|
| **Empty `.dbt` `window`** (6x alternating) | med `1,657.4 ms` (mean `1,662.1 ms`) | med **`1,587.5 ms`** (mean **`1,588.7 ms`**) | **-70.0 ms med / -73.4 ms mean (`6/6` wins)** |
| **Empty `.dbt` `ready`** (6x alternating) | med `2,045.5 ms` (mean `2,066.5 ms`) | med **`1,955.4 ms`** (mean **`1,955.4 ms`**) | **-90.2 ms med / -111.1 ms mean (`6/6` wins)** |
| **Standalone P2 empty `.dbt` `ready`** (4x alternating) | med `2,023.6 ms` | med **`1,964.4 ms`** | **-59.2 ms (`4/4` wins)** |
| **Warm `.dbt` `window` / `ready`** (4x separate-cache alternating) | `1,015.1 ms` / `1,240.7 ms` (mean `1,252.4`) | **`1,011.2 ms`** / `1,245.3 ms` (mean **`1,245.5`**) | Zero regression (`0/4` flushes, `POST_TRIM` `38.7–41.2 MiB`) |
| **Interactive** (2x alternating) | `SMALL 59.9`, `FULL 29.75`, `SCROLL 59.8 fps` | `SMALL 59.9`, `FULL 29.78`, `SCROLL 59.75 fps` | Zero regression |
| **`appine-bench` Tier 1 geomean** | `~1.39–1.41x` | **`1.41x`** (`sha256 1.07x`, `crc32 1.01x`) | Zero regression |

- **Bit-identical codegen**: Comparing all 49 `.dbt` images generated by baseline vs. Wave 1 confirmed **417,372 / 417,372 common blocks byte-identical (0 diffs)** after masking ASLR-relative `t->scratch` offsets at relocation sites.
- **Correctness**: `appine-engine` (219 tests, incl. new `leaf_reject_cache_invalidation_and_unmapped_page_safety` and `table_bloom_elf_reserve_park_revive_and_lockfree_templates`), `appine-kernel dbt_cache` (26 tests), and `appine-lockstep --iterations 1000000` (50M+ iterations, 0 diffs) all passed.

### Unbiased `perf` Profile After Wave 1 (Empty `.dbt`, All Threads)

Targeted symbols dropped by **-165 ms (-39.6%)** across all threads while startup `RssAnon` dropped from `560.9 MiB` to `541.8 MiB`:

| Symbol (All Threads Self CPU) | Baseline (ms) | Wave 1 (ms) | Delta |
|---|---:|---:|---:|
| `scan_block` | 150 | **72** | **-78 ms (-52%)** |
| `dbt_link_block` | 75 | **34** | **-41 ms (-55%)** |
| `dbt_template_fetch` | 58 | **15** | **-43 ms (-74%)** |
| `dbt_run` | 65 | **55** | **-10 ms (-15%)** |
| `el0_da` (page faults) | 43 | **35** | **-8 ms (-19%)** |
| **Combined targeted symbols** | **417** | **252** | **-165 ms (-39.6%)** |

Remaining top non-JIT hotspots after Wave 1 (all threads self CPU): `dbt_plan_group` (`167 ms`), `sync_written` (`155 ms`) + `__pi_caches_clean_inval_pou` (`40 ms`), `dbt_translate_insn` (`110 ms`), `prepare_block` (`76 ms`), `scan_block` (`72 ms`), `dbt_run` (`55 ms`), `dbt_decode_memop` (`41 ms`) — confirming Wave 2 (P1) and Wave 3 (P3+P4) as the dominant remaining levers.

### Empirical Refinements and Rejected Sub-Variants in Wave 1

1. **ELF pre-sizing capped at `2^16` slots (`1 MiB`), not `2^19` (`8 MiB`)**: Pre-sizing `d->table` directly to `2^19` slots regressed `dbt_table_insert` by `+21 ms` and `el0_da` by `+16 ms` by evicting early inserts from L2 and spraying demand-zero page faults across smaller child processes. Capping at `2^16` (`49,152` blocks) immediately activates `d->table_bloom` (`>= 2^14`), skips 4 early doublings, and preserves L2 locality.
2. **Separate 1 MiB `templates.bucket_tags` outperformed pointer-tag packing by `40 ms`**: Packing the 16-bit Bloom tag into the unused top 16 bits of the 4 MiB `templates.buckets[]` pointer array saved 1 MiB of demand-paged memory but caused L2 misses (`dbt_template_fetch` `15 -> 35 ms`, `dbt_template_store` `11 -> 31 ms`, `+40 ms` regression). Keeping `bucket_tags` as a compact L2-resident 1 MiB array reclaimed via `MADV_DONTNEED` on reset/trim proved strictly faster.
3. **Cold-miss write prefetches are required alongside Bloom/tag filters**: Skipping `d->table` on a `table_bloom` miss without prefetching merely deferred the DRAM miss into `dbt_table_insert` under `d->lock` (`9 -> 30–40 ms`). Issuing `__builtin_prefetch(&table->slots[...], 1, 1)` inside `dbt_lookup_seq` (and `&buckets[idx]` on `bucket_tags` cold miss) overlaps the DRAM fetch with `prepare_block`.
4. **Never cache unmapped/non-exec page misses in `leaf_reject`**: Demand-paged `fault_in` maps pages without bumping `d->inval_seq`, so caching `!cur` rejections in `try_inline_leaf_bl` would break bit-identical codegen after the callee page faults in.

---

## Wave 2 Results (P1: Live Batching + `verified_immutable`)

### End-to-End A/B and Verification

Alternating uninstrumented A/B runs on VM-local ext4 (`/ltp`, Firefox `160.0-r0`, warm profile `/tmp/ff-w5-p2`), comparing Wave 1 (`e2b65f51`) vs. Wave 2 (P1):

| Scenario | Wave 1 (`e2b65f51`) | Wave 2 (P1) | Delta |
|---|---:|---:|---:|
| **Empty `.dbt` `window`** (6x alternating) | med `1,573.1 ms` (mean `1,578.4 ms`) | med **`1,565.1 ms`** (mean **`1,566.1 ms`**) | **-8.0 ms med / -12.3 ms mean (`5/6` wins)** |
| **Empty `.dbt` `ready`** (6x alternating) | med `1,955.4 ms` (mean `1,952.4 ms`) | med **`1,933.2 ms`** (mean **`1,936.1 ms`**) | **-22.2 ms med / -16.3 ms mean (`5/6` wins)** |
| **Empty `.dbt` `exits_chain` / `traces` / `flushes`** | `~505.7k` / `48–53` / `0/6` | **`~345.2k`** / **`63–69`** / **`0/6`** | **`-160.5k` (`-31.7%`) chain exits, +32% traces, 0 bloat** |
| **Warm `.dbt` `window` / `ready`** (4x separate-cache alternating) | `1,018.6 ms` / `1,247.1 ms` (mean `1,252.3`) | `1,019.1 ms` / `1,255.9 ms` (mean `1,254.0`) | Zero regression (`0/4` flushes, `exits_chain -5.2%`, `POST_TRIM` `38.0–39.7 MiB`) |
| **Interactive** (2x alternating) | `SMALL 60.15`, `FULL 29.10`, `SCROLL 59.75 fps` | `SMALL 60.15`, `FULL 29.08`, `SCROLL 59.60 fps` | Zero regression |
| **`appine-bench` Tier 1 geomean** | `1.41x` | **`1.41x`** (`sha256 1.07x`, `crc32 1.02x`) | Zero regression |

*(Across all 16 empty-`.dbt` alternating pairs collected during Wave 2 evaluation — 6x `v2` + 4x `v2` + 6x `final` — P1 won `14/16` pairs by `-21` to `-42 ms` median `ready` with `0/16` flushes and zero block-count bloat, bringing cumulative empty-`.dbt` startup from `2,045.5 ms` down to `~1,933 ms`.)*

- **Bit-identical codegen**: Comparing all 35 common `.dbt` images generated by Wave 1 vs. Wave 2 confirmed **384,654 / 384,654 common blocks byte-identical (0 diffs)** after masking ASLR-relative routine branch offsets at relocation sites.
- **Correctness**: `appine-engine` (220 tests, incl. new `live_batch_translation_and_verified_immutable_safety` covering pure folded diamonds, `B`/`BL` batching with 0 chain exits, folded early-terminator non-speculation, precise unmapped faults, non-immutable boundaries, cross-page invalidation, oversized `> 4096`-word batch chains, anonymous template `verified_immutable` reuse/revocation, and 4-thread `!alone` flush/invalidate races across Default and Go register sets), `appine-kernel dbt_cache` (26 tests), and `appine-lockstep --iterations 1000000` (50M+ iterations, 0 diffs) all passed.

### Unbiased `perf` Profile After Wave 2 (Empty `.dbt`, Startup Window)

Startup-sliced (`[t_first_guest, t_first_guest + ready_ms]`, `flushes = 0` on both, `575.7k` vs `575.5k` blocks):

| Symbol (Self CPU) | Wave 1 All / Parent (ms) | Wave 2 All / Parent (ms) | Delta All / Parent (ms) |
|---|---:|---:|---:|
| `sync_written` | 147 / 84 | **106 / 65** | **-41 / -19 (-28% / -23%)** |
| `valid_prep` | 24 / 17 | **12 / 6** | **-12 / -11 (-50% / -65%)** |
| `memcmp` | 22 / 11 | **8 / 2** | **-14 / -9 (-64% / -82%)** |
| `dbt_run` | 43 / 23 | **40 / 18** | **-3 / -5 (-7% / -22%)** |
| `filter_batch_candidates` (new) | 0 / 0 | 19 / 13 | +19 / +13 |
| **Combined targeted user symbols** | **236 / 135** | **185 / 104** | **-51 / -31 (-21.6% / -23.0%)** |

Remaining top non-JIT hotspots after Wave 2 (all threads self CPU): `dbt_plan_group` (`126 ms`), `sync_written` (`106 ms`), `dbt_translate_insn` (`97 ms`), `prepare_block` (`69 ms`), `scan_block` (`45 ms`), `el0_da` (`41 ms`), `__pi_caches_clean_inval_pou` (`41 ms`), `dbt_run` (`40 ms`), `dbt_decode_memop` (`36 ms`) — confirming Wave 3 (P3+P4) and Wave 4 (P5-b RX/THP faults + Phase 2) as the dominant remaining levers.

### Empirical Refinements and Rejected Sub-Variants in Wave 2

1. **Live linear fallthrough (`ft1` recursive `K=8` and `v3` 1-hop `64 MiB`-capped) rejected as anti-Pareto**: Unlike template materialization (where a wasted block costs only `memcpy`), live-translating wasted fallthrough blocks (`~15.8%` miss per hop, compounding to `~70%` waste at depth 7) costs 2–3x more CPU than the single saved barrier and pushes Parent's ~120 MiB cold code cache over the 128 MiB cliff (`ft1`: `4/4` runs hit `flushes=1`, `+74k–110k` blocks, `+10 MiB` `.dbt`, `+20–40 ms` regression; `v3`: `1/4` runs hit `flushes=1`, `+14k` blocks, slower than `v2`). Restricting live batching (`collect_prep_batch(..., false)`) to strictly unconditional chains (including pure folded `if/else` diamonds with `!has_early_term` and zero stub links) achieves `-31.7%` `exits_chain` with `0/16` flushes and zero block bloat.
2. **`perf annotate`-driven removal of 48 ms batch-filter/follow overhead**: Initial `ft0` added `35 ms` in `filter_batch_candidates` (per-candidate binary searches in `immutable_source_contains`, `find_memop`, `in_shared` plus 10 KiB striding across `t->prep[0..7].pc`) and `13 ms` in `prep_follow_targets` (re-scanning `p->words` in `dbt_block_has_cond_branch`). Precomputing `follow_kind` (`PREP_FOLLOW_UNCOND`) in 1 cycle inside `prepare_block`, caching the validated `text_source` range `[hint_lo, hint_hi)` and `[m->ops[0].pc, m->ops[n-1].pc]` memop bounds, hoisting `shared`/`bloom`/`nparked`, and checking a 64 B stack `batch_pcs[]` cut `prep_follow_targets` to `0 ms` and `filter_batch_candidates` by `-57%`.
3. **Why live batching saved ~22–42 ms rather than the ~90–140 ms upper projection**: The upper projection assumed recursive linear fallthrough (`-59%` syncs) and proportional scaling of kernel RX page faults (`__pi_caches_clean_inval_pou`). In practice, first-touch RX faults occur once per newly written 4 KiB page regardless of batching (addressed by Wave 4 P5-b), and only unconditional chains (~32% sync/exit reduction) are flush-safe for live translation.

---

## Wave 3 Results (P3 + P4: Group Planning & Fused Translation)

### End-to-End A/B and Verification

Alternating uninstrumented A/B runs on VM-local ext4 (`/ltp`, Firefox `160.0-r0`, warm profile `/tmp/ff-w5-p2`), comparing Wave 2 (`6d037eff`) vs. Wave 3 (P3 + P4):

| Scenario | Wave 2 (`6d037eff`) | Wave 3 (P3 + P4) | Delta |
|---|---:|---:|---:|
| **Empty `.dbt` `window`** (6x alternating) | med `1,559.3 ms` (mean `1,584.3 ms`) | med **`1,477.2 ms`** (mean **`1,478.8 ms`**) | **-82.1 ms med / -105.5 ms mean (`6/6` wins)** |
| **Empty `.dbt` `ready`** (6x alternating) | med `1,913.0 ms` (mean `1,935.6 ms`) | med **`1,821.4 ms`** (mean **`1,819.9 ms`**) | **-91.6 ms med / -115.7 ms mean (`6/6` wins)** |
| **Empty `.dbt` `flushes` / `POST_TRIM VmRSS`** | `0/6` / `235.2–244.7 MiB` | **`0/6`** / **`232.2–238.4 MiB`** | Zero flushes, zero RSS bloat |
| **Standalone P3 empty `.dbt` `window` / `ready`** (4x alternating) | med `1,568.5 ms` / `1,923.3 ms` | med **`1,527.7 ms`** / **`1,884.4 ms`** | **-40.8 ms / -38.9 ms (`4/4` wins; iters 2–4 mean `-51.9 ms`)** |
| **Warm `.dbt` `window` / `ready`** (4x separate-cache alternating) | med `1,005.2 ms` / `1,218.7 ms` (mean `1,005.5` / `1,219.5`) | med **`1,001.5 ms`** / `1,228.0 ms` (mean **`999.6`** / `1,225.7`) | Zero regression (`0/4` flushes, steady `POST_TRIM` `38.6–45.2 MiB`) |
| **Interactive** (2x alternating) | `SMALL 60.10`, `FULL 29.20`, `SCROLL 59.65 fps` | `SMALL 60.00`, `FULL 28.88`, `SCROLL 59.80 fps` | Zero regression |
| **`appine-bench` Tier 1 geomean** | `1.41x` | **`1.42x`** (`sha256 1.07x`, `crc32 1.03x`, `lz 1.90x`, `sort 1.50x`, `vm 1.85x`) | Zero regression |

*(Cumulative across Waves 1–3, empty-`.dbt` Firefox `ready` dropped from `2,045.5 ms` baseline to **`1,821.4 ms`** median — fastest runs `1,792.8 ms` and `1,798.2 ms` — saving **~224 ms** with 100% bit-identical codegen and zero flushes.)*

- **Bit-identical codegen**: Comparing all `.dbt` images generated on the same store confirmed:
  - Standalone P3 vs. Wave 2: **47 common files, 430,453 / 430,453 common blocks byte-identical (0 diffs)**.
  - Final Wave 3 (P3 + P4) vs. Wave 2: **48 common files, 415,571 / 415,571 common blocks byte-identical (0 diffs)** after masking ASLR-relative routine branch offsets at relocation sites.
- **Correctness**: `appine-engine` (221 tests, incl. new `wave3_group_plan_fast_paths_and_fused_translate_parity` covering both `DbtRegs::Default` and `DbtRegs::Go`, 3-stolen `ADD` and 4-operand `MADD` T2 spill/reload, `last_mem_idx` & self-overwrite early-out vs. affine alias grouping, `has_fwd` folded diamond + straight-line `plan_affine_uimm_step`, fused `konst`/`affine` updates, and Tier 0/1 parity across 20 invalid encodings in every fused arm), `appine-kernel dbt_cache` (26 tests), `appine-lockstep --iterations 1000000` (50M+ iterations across all instruction classes, 0 diffs), and macOS host `!DBT_SUPPORTED` `cargo check -p appine-engine --tests` all passed.

### Unbiased `perf` Profile After Wave 3 (Empty `.dbt`, Startup Window)

Startup-sliced (`[t_first_guest, t_first_guest + ready_ms]`, `flushes = 0` on both, `568.9k` vs `572.8k` blocks; `1,955.2 ms` / `2,812 all, 1,677 parent` vs `1,829.8 ms` / `2,635 all, 1,569 parent`):

| Stage / Symbols (Self CPU) | Wave 2 All / Parent (ms) | Wave 3 All / Parent (ms) | Delta All / Parent (ms) |
|---|---:|---:|---:|
| Group planning + decoders (`dbt_plan_group`, `keeps_group_step`, `uses_t2`, `dbt_dp_operands`, `dbt_decode{_simd}_memop`, `member_insn`) | 222 / 139 | **128 / 80** | **-94 / -59 (-42% / -42%)** |
| Translation + operands (`dbt_translate_insn`, `translate_{dp_reg_d,simd_memop}`, `emit_operands*`) | 164 / 112 | **115 / 81** | **-49 / -31 (-30% / -28%)** |
| Branch/sys & memop emit (`translate_branch_sys`, `emit_memop`) | 22 / 14 | 26 / 20 | +4 / +6 |
| `prepare_block` | 79 / 48 | **52 / 28** | **-27 / -20 (-34% / -42%)** |
| **Combined targeted symbols** | **487 / 313** | **321 / 209** | **-166 / -104 (-34.1% / -33.2%)** |

Remaining top non-JIT hotspots after Wave 3 (All / Parent self CPU): `sync_written` (`102 / 59`), `dbt_plan_group` (`99 / 65`) + `keeps_group_step` (`26 / 13`), `dbt_translate_insn` (`97 / 69`), `scan_block` (`69 / 42`), `prepare_block` (`52 / 28`), `el0_da` (`49 / 24`), `dbt_run` (`48 / 28`), `__pi_caches_clean_inval_pou` (`40 / 25`), `publish_template_at` (`31 / 24`), `dbt_emit_stubs` (`30 / 23`). Live translation + sync + kernel page faults now sit in a flat profile where Wave 4 (P5-b RX/THP page-fault amortization and Phase 2 demand-driven background frontier pre-translation on idle cores) is the next structural lever.

### Empirical Refinements and Rejected Sub-Variants in Wave 3

1. **4-file C unity build (`dbt_unity.c`) rejected in favor of `static inline` decoders**: A 4x alternating 3-way A/B/C comparing Wave 2 vs. `P4a` (flat sibling TUs + `static inline` decoders in `dbt_internal.h`) vs. `P4b` (4-file `dbt_unity.c`) showed `P4a` beating `P4b` in `3/4` pairs (`-67.1 ms` med / `-70.6 ms` mean vs. `-54.1 ms` med / `-50.2 ms` mean). Full unity compilation caused GCC to over-inline large translators into `prepare_block`/`dbt_run`, inflating stack frames and I-cache footprint. Keeping flat sibling TUs (preserving D8) while moving the compact hot decoders (`dbt_dp_operands`, `dbt_decode_memop`, `dbt_structure_bytes`, `dbt_decode_simd_memop`) to `static inline` in `dbt_internal.h` and marking cold arms (`emit_operands_slow`, `translate_dp_reg_d`, `translate_simd_memop`, `translate_simd_dp`, `keeps_group_step_simd`) `noinline` was strictly faster.
2. **Hidden 144 B per-instruction stack zeroing in `prepare_block`**: `perf` inspection revealed `struct appine_dbt_stats inline_st = {0};` inside the per-instruction loop in `prepare_block` was zeroing 144 bytes on the stack ~9M times per cold startup even when `!x->inline_len`. Hoisting `inline_st` out of the loop and adding a dedicated straight-line `!x->has_fwd && !x->inline_len` loop cut `prepare_block` from `79 / 48 ms` to `52 / 28 ms` (`-34% / -42%`).
3. **`dbt_member_fits` tautology and `plan_affine_uimm_step` fast path**: Checking `dbt_member_fits` algebraically proved it returns `true` unconditionally unless `m->pair && !m->simd && is_stolen(m->rt) && is_stolen(m->rt2)`, removing ~99.9% of `member_insn()` calls during group planning. Pairing this with `plan_affine_uimm_step()` (handling integer unsigned-immediate `LDR`/`STR` directly without populating `struct memop`) and `always_inline` `keeps_group_step_insn()` with inline DP-imm/`MOV` fast paths drove the final jump from `-67 ms` to `-91.6 ms` med / `-115.7 ms` mean.
4. **Verbatim-copy fast path in `emit_operands`**: Roughly 75% of DP instructions touch neither stolen GPRs nor `SP` and fit in a 2-register check (`stolen_mask` + `SP`), skipping the 144 B `emit_operands_slow` stack frame entirely (`emit_operands*` dropped `28 / 18 -> 12 / 8 ms`).
5. **Memop-before-`dbt_is_atomic` disjointness**: Every encoding accepted by `dbt_decode_memop`/`dbt_decode_simd_memop` is disjoint from `dbt_is_atomic(insn)`, allowing memop decoding to run first and skipping `dbt_is_atomic` on ~99.5% of load/stores.

---

## Wave 4a Results (P5-b: Chunked `MADV_POPULATE` Page-Fault Amortization)

### End-to-End A/B and Verification

Alternating uninstrumented A/B runs on VM-local ext4 (`/ltp`, Firefox `160.0-r0`, warm profile `/tmp/ff-w5-p2`), comparing Wave 3 (`5598d893`) vs. Wave 4a (P5-b):

| Scenario | Wave 3 (`5598d893`) | Wave 4a (P5-b) | Delta |
|---|---:|---:|---:|
| **Empty `.dbt` `window`** (6x alternating) | med `1,481.4 ms` (mean `1,483.0 ms`) | med **`1,440.8 ms`** (mean `1,468.9 ms`; 5 clean pairs mean `1,446.1 ms`) | **-40.6 ms med (`5/6` wins)** |
| **Empty `.dbt` `ready`** (6x alternating) | med `1,822.1 ms` (mean `1,824.1 ms`) | med **`1,779.6 ms`** (mean `1,808.5 ms`; 5 clean pairs mean **`1,784.0 ms`**) | **-42.5 ms med (`5/6` wins; `-40.9 ms` clean mean)** |
| **Empty `.dbt` `flushes` / `VmRSS` / `POST_TRIM VmRSS`** | `0/6` / `1,030–1,066 MiB` / `224.2–238.4 MiB` | **`0/6`** / **`1,027–1,067 MiB`** / **`227.6–237.8 MiB`** | Zero flushes, zero RSS bloat |
| **3-way A/B/C empty `.dbt` `ready`** (4x alternating) | `BASE` med `1,839.2 ms` | `C1` (`anon`-only) med `1,816.4 ms` (`-22.8 ms`, `4/4` wins); `C2` (`+RW/RX cache`) med **`1,799.7 ms`** (`-39.5 ms`, `4/4` wins) | `C2` beat `C1` in `3/4` pairs (`-16.7 ms` med) |
| **Warm `.dbt` `window` / `ready`** (4x separate-cache steady alternating) | med `1,046.2 ms` / `1,282.4 ms` (mean `1,043.6` / `1,274.9`) | med **`1,007.8 ms`** / **`1,233.7 ms`** (mean **`1,003.6`** / **`1,233.3`**) | **-38.4 ms / -48.7 ms med (`4/4` wins)**, `0/4` flushes, `POST_TRIM` `38.7–39.1 MiB` |
| **Interactive** (2x alternating) | `SMALL 60.10`, `FULL 30.35`, `SCROLL 59.70 fps` | `SMALL 59.95`, **`FULL 31.10`**, `SCROLL 59.65 fps` | Zero regression |
| **`appine-bench` Tier 1 geomean** | `1.42x` | **`1.42x`** (`sha256 1.07x`, `crc32 1.03x`, `lz 1.90x`, `sort 1.51x`, `vm 1.85x`) | Zero regression |

*(Across all 10 alternating empty-`.dbt` pairs comparing final `C2` vs. Wave 3 — 4x 3-way A/B/C + 6x final A/B — Wave 4a won `9/10` pairs by `-40` to `-42.5 ms` median `ready`, pushing empty-`.dbt` Firefox startup down to **`1,779.6 ms`** median and **`1,761.5 ms`** fastest — cumulative **~`-266 ms`** vs. the `2,045.5 ms` baseline with 100% bit-identical codegen and zero flushes.)*

- **Bit-identical codegen**: Comparing all 48 common `.dbt` images generated by Wave 3 vs. Wave 4a confirmed **412,575 / 412,575 common blocks byte-identical (0 diffs)** after masking ASLR-relative routine branch offsets at relocation sites.
- **Correctness**: `appine-engine` (222 tests, incl. new `wave4a_prefault_accounting_pool_trim_and_flush_safety` verifying prefault thresholds across 16,384 blocks, `written_code_bytes()` / `unmap_written_code()` accounting, explicit `flush()`, warm-pool `keep` tail trimming, `!keep` full release, `trim_dbt_pool()` arena reclamation, and Default/Go register sets), `appine-kernel dbt_cache` (26 tests), `appine-kernel oom` (23 tests), `appine-lockstep --iterations 1000000` (50M+ iterations, 0 diffs), and macOS host `!DBT_SUPPORTED` `cargo check -p appine-engine --tests` all passed.

### Unbiased `perf` Profile After Wave 4a (Empty `.dbt`, Startup Window)

Startup-sliced (`[t_first_guest, t_first_guest + ready_ms]`, `flushes = 0` on both, `569.7k` vs `566.0k` blocks; `1,822.1 ms` / `2,647 all, 1,563 parent` vs `1,816.4 ms` / `2,597 all, 1,547 parent`), plus full-run `minor-faults` (`-c 25`):

| Metric / Stage (All / Parent) | Wave 3 (`5598d893`) | Wave 4a (P5-b) | Delta |
|---|---:|---:|---:|
| **Total `minor-faults` (whole run)** | `417,775 / 161,725` | **`216,350 / 57,500`** | **-201,425 / -104,225 (`-48.2%` / `-64.4%`)** |
| **Parent DBT `minor-faults`** (`template_store` + `sync_written` + `link_block` + `table_rebuild` + `table_insert` + `dbt_run`) | `~106,000` | **`~8,000`** (`sync_written=0`, `link_block=0`, `table_rebuild=0`, `template_store=200`) | **`-92.5%` Parent DBT faults** |
| **Startup total kernel CPU** | `325 / 134 ms` | **`274 / 106 ms`** | **-51 / -28 ms (`-15.7%` / `-20.9%`)** |
| **Startup DBT fault kernel CPU** (`d->cache` + `templates.arena` + `table`/`blocks`/`words`) | `129 / 71 ms` | **`98 / 48 ms`** | **-31 / -23 ms (`-24%` / `-32%`)** |
| `el0_da` / `mas_walk` / `folio_add_file_rmap_ptes` | `36 / 10 / 8 ms` (All) | **`18 / 2 / 1 ms`** (All) | **`-50%` / `-80%` / `-88%`** |
| User `dbt_run` + `dbt_table_insert` | `68 / 37 ms` | **`43 / 21 ms`** | **-25 / -16 ms (`-37%` / `-43%`)** |

Remaining top non-JIT hotspots after Wave 4a (All / Parent self CPU): `dbt_plan_group` (`106 / 67`), `sync_written` (`106 / 56`), `dbt_translate_insn` (`81 / 47`), `scan_block` (`74 / 52`), `prepare_block` (`65 / 34`), `__pi_caches_clean_inval_pou` (`34 / 14`), `publish_template_at` (`32 / 20`), `dbt_link_block` (`31 / 13`), `dbt_emit_stubs` (`27 / 17`). All single-thread Phase 1 (P1–P5) levers are now exhausted; Wave 4b (Phase 2) was evaluated next against the remaining `~545 ms` empty-vs-warm gap (`1,779.6 ms` vs. `1,233.7 ms`) and rejected as non-Pareto (below).

### Empirical Refinements and Rejected Sub-Variants in Wave 4a

1. **2 MiB `MADV_HUGEPAGE` on `templates.arena` rejected (`+20.2 ms` med / `+23.1 ms` mean regression, `1/4` wins)**: Although a standalone 128 MiB microbenchmark sped up `4.05x` (`20.61 -> 5.09 ms`) and exposed a critical tail-reclamation trap (unaligned `MADV_DONTNEED` left `1,020 KiB` resident after splitting the tail hugepage), real Firefox cold startup under Linux `defrag=[madvise]` and fragmented `Normal`-zone order-9 free lists (`buddyinfo`: 1 free order-9 block) suffered concurrent 2 MiB allocation races (`destroy_large_folio`), synchronous 2 MiB zeroing L2 cache wipes, and compaction stalls. Replacing THP with 4K-page 128 KiB `MADV_POPULATE_WRITE` past 512 KiB (under one of 64 shard locks, avoiding races with `dbt_template_trim`) won `3/4` standalone pairs by **`-26.6 ms` med / `-26.9 ms` mean** (`window -19.7 ms`) with zero fragmentation risk, zero tail RSS leak, and full 4 KiB/16 KiB host-page portability.
2. **Locked 512 KiB RX-only `MADV_POPULATE_READ` rejected (`+28.7 ms` med regression, `0/4` wins)**: Calling `MADV_POPULATE_READ` on 512 KiB of the RX alias while holding `d->lock` serialized sibling threads across long `mmap_read_lock` + 512 KiB cache-maintenance windows while leaving every RW `copy_and_reloc` page faulting individually. Switching to **unlocked** atomic-CAS `128 KiB` RW+RX `dbt_prefault_cache_unlocked` (`MADV_POPULATE_WRITE` + `note_written` + `MADV_POPULATE_READ`, triggered past `512 KiB` with `32 KiB` lookahead before `lock_dbt`) eliminated 100% of `sync_written` and `dbt_link_block` minor faults and beat anon-only `C1` by `-16.7 ms` med (`3/4` pairs) while keeping `written_code_bytes()` / `unmap_written_code()` / `MADV_REMOVE` pool-tail trimming exact.
3. **`table_rebuild` `do_wp_page` double-faults eliminated (`4/4` standalone wins, `-14.7 ms` med / `-32.3 ms` mean)**: Profiling revealed that reading `table->slots[i].code` before writing on a freshly `mmap`'d `d->table` triggered a read-only zero-page fault followed immediately by a `do_wp_page` + `ptep_clear_flush` write fault on every page. Chunked `512 KiB` `MADV_POPULATE_WRITE` in `table_rebuild` (only when `d->table_count > 0 && TABLE_BYTES(bits) >= 256 KiB`, leaving empty pre-sized tables untouched) plus `128 KiB` linear `MADV_POPULATE_WRITE` on `d->blocks`, `d->words`, and `d->table_used` past `256 KiB` eliminated those faults with zero extra RSS.
4. **`templates.buckets` / `bucket_tags` prefault past 512 KiB dropped**: `minor-faults` profiling showed ~80% of `publish_template_at` faults already occurred before `templates.used` reached `512 KiB`, so prefaulting the 5 MiB index tables saved negligible faults while risking transient RSS on medium processes; removing it kept the final patch simpler and strictly faster.
5. **Android / older-kernel safety**: `MADV_POPULATE_READ` (`22`) and `MADV_POPULATE_WRITE` (`23`) require Linux `>= 5.14` (Android 13+ / GKI 5.15+); explicit fallback macro definitions ensure compilation on older bionic/musl headers, and a relaxed-atomic `dbt_populate_unsupported` flag caches `EINVAL` so older host kernels pay at most one failed syscall and fall back cleanly to demand paging.

---

## Wave 4b Investigation & Closure (Phase 2: Demand-Driven Background Frontier Pre-Translation — Rejected)

### Acceptance Gate and Experimental Scope

Wave 4b was evaluated against a strict Pareto acceptance gate on top of Wave 4a (`51707385`):
- Empty-`.dbt` Firefox `ready` speedup **`>= 80–100 ms`** (`>= 5/6` alternating wins),
- **`0`** mid-startup `d->cache` flushes,
- **100% bit-identical** `.dbt` blocks across all common blocks,
- Peak `RssAnon` and `POST_TRIM VmRSS` increase **`<= +20–30 MiB`**,
- Zero regression on warm `.dbt`, interactive (`SMALL`/`FULL`/`SCROLL`), `appine-bench`, and tests.

We first established two ground-truth baselines on the clean VM-local ext4 store (`flushes = 0`):

1. **Offline CFG reachability on real `libxul.so.dbt`** (`283,378 / 403,430` total blocks; `102.48 MiB` `.text`):
   - `NO_BRANCH` (unconditional `B`/`BL`/ret-pad + bounded fallthrough, `sb=48, ft=4`): **69.8%** oracle reachability (`197,846` blocks, `>= 39.2k` wasted 1-hop blocks / `~18.3 MiB`).
   - Adding short forward taken conditional branches (`0 < d <= 256`): **78.7%** reachability, `>= 86k` wasted blocks (`~40.3 MiB`).
2. **Oracle upper bound (`warm-libxul-only`)**: deleting all 38 other `.dbt` files and keeping only `libxul.so.dbt` (`143 MiB`, `bg_prewarm` + `install_mapped_direct`):
   - `cold-all`: `window = 1,433.6 ms`, `ready = 1,765.8 ms`
   - `warm-libxul-only`: `window = 1,060.0 ms`, `ready = 1,317.8 ms` (**`-448.0 ms`**, **83.6%** of the `535.7 ms` cold-vs-warm gap)
   - `warm-all`: `window = 996.8 ms`, `ready = 1,230.1 ms` (**`-535.7 ms`**)

### Two Architectures Evaluated Across 9 Prototype Iterations (v1–v9)

We implemented a full cross-layer prototype (`SnapshotMmu` backed by cloned `FileMaps` `Arc<HostRegion>`s for immutable `.text` + same-inode `.rodata`, `DbtFrontierWake` futex handle, `FrontierPool` lazy worker pool, lock-free newest-first seed ring + `frontier_claimed` dedup, `frontier_ro_miss` abort guard, and `verified_imm` memcmp-free template fetch) and evaluated two publication architectures across 9 iterations:

#### Architecture A: `templates.arena`-Only Publication (v1–v7, v9)

- **Key engineering fixes discovered during tuning**:
  - Filtering snapshot `.rodata` to same-inode mappings cut BKL snapshot refreshes from `103 -> 5` (eliminating `+19 ms` `__madvise` contention).
  - Restricting `set_memops`, `set_immutable_sources`, and `unshare` frontier cancellation to ranges actually overlapping `[frontier_lo, frontier_hi)` prevented unrelated `.so` loads from killing Parent's `libxul.so` frontier mid-startup.
  - Replacing main-thread `dbt_template_might_contain` probes with a 64-entry (512 B) L1 per-thread `frontier_recent` filter cut `frontier_push_batch` on Parent from `19 ms -> 3–5 ms`.
  - Adding `verified_imm` to `struct template`'s padding byte cut `dbt_template_fetch` from `+24 ms -> +10–13 ms`.
  - Lowering `FRONTIER_MIN_SOURCE_BYTES` from `8 MiB -> 2 MiB` (v5) regressed (`52` activations, `204 MiB` bounding box, `13,200` `guest` prep misses, `RssAnon +60–79 MiB`).
  - Adding `install_anon_direct` in `dbt_run` (v7) regressed even `frontier=0` by `+35 ms` because 4-bit `templates.bucket_tags` false positives (~25% of cold misses) acquired `d->lock` + shard lock before falling back to `prepare_block`.
- **Empirical ceiling (`perf` + per-`DbtSpace` telemetry)**:
  - On Parent (`guest-2`), Architecture A reached **43.5% hit rate** (`1` worker, `64 MiB` budget, `66,522` hits / `86,414` misses in `libxul.so`, plus `72,422` misses in other `.so`s) and **54.1% hit rate** (`2` workers, `96 MiB` budget, `81,280` hits / `69,041` misses).
  - Unbiased `perf` of clean `flushes=0` `f0` vs `f1` (`v6`, `64 MiB`, `ft=4`, `ready 1,813.6 -> 1,775.2 ms`, `-38.4 ms`) explained why net `ready` speedup plateaued at **`-20` to `-42 ms`** despite 43–54% Parent hit rate:

| Parent (`guest-2`) Stage | `frontier=0` | `frontier=1` (`v6`) | Delta | Explanation |
|---|---:|---:|---:|---|
| Live `prepare_block_mmu` | `372 ms` | `307 ms` | **`-65 ms`** | `libxul.so` is `~240 ms` of `372 ms`; true executed hit rate after subtracting `collect_prep_batch` fallthrough peers is `~31–35%` |
| `dbt_template_fetch` | `7 ms` | `17 ms` | **`+10 ms`** | Shard lock + copy into `t->scratch`/`t->prep` + double-copy in `install_batch` |
| `frontier_push_batch` | `0 ms` | `5 ms` | **`+5 ms`** | Per-miss seed extraction + ring push |
| `sync_written` / `install_batch` | `60 / 46 ms` | `63 / 45 ms` | **`+2 ms`** | `templates.arena` cannot remove foreground I-cache sync or `d->cache` installation |
| `JIT` (translated guest code) | `845 ms` | `868 ms` | **`+23 ms`** | Shared P-cluster L2/memory-bandwidth contention from concurrent worker writes (`64–113 MiB`) + active polling |
| Other (`dbt_run` / kernel) | `208 ms` | `185 ms` | **`-23 ms`** | Reduced dispatch/fault overhead |
| **Total Parent CPU / `ready`** | `1,538 / 1,813.6 ms` | `1,490 / 1,775.2 ms` | **`-48 / -38.4 ms`** | Hard ceiling `~-20` to `-42 ms` (`+15–45 MiB` `RssAnon`) |

  - Eliminating the worker spin loop entirely via 8-seed coalesced `FUTEX_WAIT` (v9, 4x alternating, `0/4` flushes) still showed `~9,800` futex wakes and L2 write contention, netting **`+3.6 ms` med `ready` (`1/4` wins)** and **`+42.0 ms` med `window` (`0/4` wins)** with `+25.1 MiB` `RssAnon`.

#### Architecture B: 4-Phase Direct `d->cache` Installation (v8)

- To test whether eliminating `dbt_template_fetch`, foreground `sync_written`, `install_batch`, and `R_CHAIN` exits could approach the `-448.0 ms` `warm-libxul-only` oracle, we implemented a 4-phase direct `d->cache` micro-batch installer (mirroring `appine_dbt_prewarm_mapped` with `d->bg_prewarm_active` flush pinning, intra-batch linking, collision forwarding, and `32 MiB` headroom).
- **Hard architectural wall (ARM64 ISA `±128 MiB` `B`-offset limit)**:
  - `CODE_CACHE_BYTES` is hardware-bounded at `128 MiB` (`_Static_assert(CODE_CACHE_BYTES <= (128 << 20))` for ARM64 `B imm26`).
  - Firefox Parent already consumes **`~115–122 MiB`** of its `128 MiB` `d->cache` during a single cold startup, leaving only `~6–13 MiB` of slack.
  - Installing even `28–32 MiB` of frontier blocks directly into `d->cache` (`ft=0` at `28 MiB` or `ft=1` at `32 MiB`) reliably triggered **`flushes=1`** mid-startup, wiping 60k+ blocks (`exits_chain +61k`).
  - Capping direct install to `ft=0, 20 MiB` kept `flushes=0` but left too few pre-linked blocks and increased `exits_chain` by `+14k` (`ready 1,769.1 ms` vs `f0` `1,748.8–1,796.6 ms`, zero net speedup).

### Why Warm `.dbt` (`-448 ms`) Succeeds Where Cold Speculation Fails

Warm `libxul.so.dbt` has **exact execution-profile knowledge** (0% wasted `d->cache` bytes, fitting inside `128 MiB` with `flushes=0`) and runs `bg_prewarm` once during dynamic-linker relocation **before** `guest-2` enters its `850 ms` JIT workload (zero L2/bandwidth contention during JIT, full 150k-block intra-batch linking, and zero anonymous `templates.arena` duplication). Cold speculative frontier pre-translation lacks that oracle: speculating into `d->cache` trips the `128 MiB` flush cliff, while speculating into `templates.arena` only attacks `~240 ms` of Parent `live_prepare` and loses half of the gross `-65 ms` savings to `tfetch`, `fpush`, and shared-L2 `JIT` contention.

**Decision**: Wave 4b prototype code (`~1,950` LOC across `engine/dbt`, `kernel/dbt-cache`, and `kernel/mmu`) was **reverted** rather than shipping a high-complexity cross-layer subsystem that fails the `>= 80–100 ms` Pareto gate. Phase 1 (`Waves 1–4a`, cumulative **`~-266 ms`** empty-`.dbt` `ready` speedup with 100% bit-identical codegen, `0` flushes, and `0` RSS bloat) concludes the cold-translation optimization series. Future cold-start gains beyond Wave 4a should focus on **pre-seeded / shared `.dbt` distribution** (capturing the `-448` to `-536 ms` warm-cache win directly without speculation) rather than live speculative background translation.

---

### Verification Criteria (Per Wave)

1. **Correctness**: Full `engine` unit tests, Tier 0/Tier 1 opcode parity tests, and `appine-lockstep` pass with zero regressions. Waves 1 and 3 must produce byte-identical translated blocks on the existing corpus.
2. **Performance**: Controlled alternating A/B runs of `ff-bench-prof` on VM-local ext4 covering both empty `.dbt` startup (`window`, `ready`, `flushes`, `VmRSS`/`RssAnon`) and warm `.dbt` startup + `INTERACTIVE` (`FULL_ANIM`, `SMALL_ANIM`, `SCROLL`), plus unbiased `perf` re-profiling after each wave.
3. **General workloads**: `appine-bench` geomean and process-spawn microbenchmarks show zero regression (and ideally measurable improvement on cold-compile/cold-script workloads).
