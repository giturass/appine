# Tier 1 DBT Next-Generation Cold-Start Optimization Directions

> **Date**: 2026-12-19
> **Baseline / Revision**: `develop` (`31d9e0b2`), following Waves 1–4a (`a8cbed52`, `6d037eff`, `5598d893`, `51707385`) and Wave 4b closure (`a60d888f`) in `docs/dbt-cold-translation-perf.md`, plus GUI Waves 1–9 (`1e4bc467`) in `docs/firefox-gui-perf.md`
> **Scope**: Architectural survey of cross-layer and paradigm-breaking levers to close the remaining Tier 1 DBT cold-startup gap on large binaries (Mozilla Firefox `160.0-r0`, toolchains, language runtimes) without degrading steady-state code quality, Tier 0 whitelist parity, or Android memory budgets
> **Key references**: `docs/dbt-cold-translation-perf.md`, `docs/firefox-gui-perf.md`, `docs/dbt-memop-extensions.md`, `core/engine/src/c/{dbt.c,dbt_cache.c,dbt_disk.c,dbt_group.c,dbt_routines.c,dbt_translate.c,dbt_internal.h,internal.h}`, `core/engine/build.rs`, `core/kernel/src/{dbt_cache.rs,loader.rs,machine.rs,mm.rs}`, `android/app/src/main/java/io/github/mthli/appine/TerminalService.kt`, and `.agents/maps/{engine,engine/dbt,engine/dbt-cache,kernel/dbt-cache,kernel/mmu,kernel/mm}.md`

---

## 1. Post-Wave 4a Baseline and Structural Walls

Waves 1–4a cut empty-`.dbt` Firefox 160.0 startup (`PHASE:READY` on Colima ARM64 Linux VM-local ext4) from `2,045.5 ms` down to **`1,779.6 ms`** median (`window` at **`1,440.8 ms`**) with bit-identical machine code, zero mid-startup cache flushes, and zero RSS growth. Over the same profile, warm-`.dbt` startup runs in **`1,233.7 ms`** (`window` at **`1,007.8 ms`**), while native ARM64 Alpine runs in **`560 ms`** (warm profile) and **`780 ms`** (fresh profile).

*Measurement note: figures labeled **measured** come from `docs/dbt-cold-translation-perf.md` and `docs/firefox-gui-perf.md`; figures labeled **projected** or **analytical** represent cost-model estimates requiring A/B verification.*

| Startup Regime (Firefox 160.0, Warm Profile) | `window` (ms) | `ready` (ms) | Gap vs. Next Tier | Dominant Bottleneck (Measured) |
|---|---:|---:|---:|---|
| **Empty `.dbt` (Post-Wave 4a)** | 1,440.8 | 1,779.6 | **+545.9 ms** vs. warm `.dbt` | Live Tier 1 compilation, `dbt_plan_group`, `dsb ish` + `isb` I-cache sync, `R_CHAIN` exits |
| **Warm `libxul.so.dbt` only (Oracle)** | 1,060.0 | 1,317.8 | **+87.7 ms** vs. warm all | Cold translation of remaining 38 `.so` libraries |
| **Warm `.dbt` (All 39+ images)** | 1,007.8 | 1,233.7 | **+673.7 ms** vs. native | Translated guest code (~86% of Parent CPU, incl. GTK3/GLib init & ~19–22 ms `ld-musl` `dynlink.c`), `121.5k` `R_CHAIN` exits, off-CPU child wait |
| **Native ARM64 Alpine (ext4)** | 470.0 | 560.0 | Baseline | Guest user code and host kernel I/O |

After Wave 4a, the remaining non-JIT CPU profile across all threads (and Parent `guest-2`) is flat across nine stages:

| Post-Wave 4a Non-JIT Hotspot | All Threads (ms) | Parent (ms) | Root Mechanism |
|---|---:|---:|---|
| `dbt_plan_group` (+ `keeps_group_step`) | 106 | 67 | Repeated forward lookahead scans across multi-memop blocks |
| `sync_written` (`sync_code_ranges`) | 106 | 56 | Inner-shareable `ic ivau` + `dsb ish` broadcast and `isb` stall per live batch |
| `dbt_translate_insn` | 81 | 47 | Single-pass lowering and soft-TLB sequence emission (`5.29x` host/guest word ratio) |
| `scan_block` (+ `try_inline_leaf_bl`) | 74 | 52 | Scalar 1-word-at-a-time instruction classification across `~9.3M` compiled guest words |
| `prepare_block` | 65 | 34 | Per-block setup, guest-page snapshotting, and loop orchestration |
| `__pi_caches_clean_inval_pou` | 34 | 14 | Host kernel Point-of-Unification cache maintenance |
| `publish_template_at` | 32 | 20 | Copying and hashing clean records into the 512 MiB `templates.arena` |
| `dbt_link_block` | 31 | 13 | Table probes (`75.9%` cold birth miss rate) and relocation patching |
| `dbt_emit_stubs` | 27 | 17 | Emitting trailing `R_CHAIN` link stubs (`mean 3.12/block`) and `STUB_REFILL` stubs |

Scalar micro-tuning inside individual C functions now faces diminishing returns. Meanwhile, Wave 4b proved that blind multi-core CFG speculation fails for two physical reasons: publishing into `templates.arena` leaves foreground `sync_written` untouched while adding shared-L2 contention (`+23 ms` JIT slowdown, capping net gains at `-20` to `-42 ms`), whereas writing straight into `d->cache` hits ARM64's **`±128 MiB` `B imm26` limit** because cold Firefox Parent fills **`115–122 MiB`** of its `128 MiB` cache.

Breaking past `1,779.6 ms` requires overturning five architectural invariants that the current engine treats as fixed:

1. **Eager Tier 1 compilation on first execution** *(narrowed / refuted for Tier 0.5 by D1 probe)*: on Firefox 160.0 (`PHASE:READY`), only `29.1%` of Parent blocks (`23.5%` of host bytes, `20.7%` of static guest insns) execute once and `43.1%` execute `<= 3` times (far below the `70%–80%` assumption), and `48.9%` of 1-shot blocks already ride zero-barrier `collect_prep_batch` peers.
2. **Full context exit on every `R_CHAIN` link hit** *(refuted by D3 probe)*: `dbt_link_block` already links callers to existing callees at block-install time, so runtime `R_CHAIN` exits are `94.4%` true table misses during cold startup (`9,352` eligible hits on Parent, `< 1 ms`) and only `23,915` eligible hits on warm Parent (`~2–4 ms`).
3. **The `128 MiB` monolithic `d->cache` ceiling**: anchoring routines at offset `0` and mixing one-shot link stubs with hot code wastes half of signed `B imm26` reach and starves background pre-installation of cache headroom.
4. **Teardown-only, VA-pinned `.dbt` persistence**: `.dbt` export previously ran only on `Mm::drop` (lost whenever Android's `trimWhenHidden` or LMK fired first — **now resolved by D7**) and hashes per-process load address `start` plus `(dev, ino, ctime_ns, mtime_ns)`, preventing cross-program and pre-seeded cache hits (tracked in **D9**).
5. **Mandatory software TLB checks for every process**: translating inside a single 39-bit host address space forces `5.29x` code expansion and `dbt_plan_group` overhead even for the primary foreground workload.

---

## 2. Overview of Optimization Directions

| ID | Direction | Broken Assumption / Target Wall | Modules Touched | Regime Helped | Complexity / Risk |
|---|---|---|---|---|---|
| **D1** *(Closed)* | Register-pinned zero-sync Tier 0.5 + 2-hit promotion + idle-core exact-oracle `.dbt` | Eager Tier 1 compile & `dsb ish` on 1-shot startup blocks; `120 MiB` cold `d->cache` fill *(refuted: only `29.1%` `hits == 1` / `43.1%` `hits <= 3`, `20.0 MiB` cache saved, `~35–70 ms` net ceiling vs. Tier 0.5 + bg-oracle complexity)* | `engine/dbt`, `engine/dbt-cache` | Empty `.dbt` (and Run 1 -> Run 2 persistence) | High / Medium |
| **D2** *(Closed)* | Concolic trace-burst super-batching (`K = 16..32`) | Static `PREP_FOLLOW_UNCOND` stopping at `B.cond`, `BLR`, `RET` (`K = 1.54`) *(refuted: `96.5%` of concolic bursts hit `d->table` immediately [`66.9%` `HIT_BL`], capping `mean_K` at `1.77` pure / `2.24` hybrid vs. `1.58` static; fixed barrier budget is only `~48 ms` Parent while stepping `2.13M–2.80M` insns costs `55–68 ms`, regressing `ready` by `+42.9` to `+54.7 ms` med)* | `engine/dbt`, `engine` | Empty `.dbt` | Medium / Medium |
| **D3** *(Closed)* | In-cache assembly self-linker (`TO_CHAIN` in free slot `14/16`) | `R_CHAIN` saving 25 GPRs + 512 B `V0..V31` to C when target is already in `d->table` *(refuted: 5.6% cold hit rate, `< 1 ms` cold / `~2–4 ms` warm ceiling)* | `engine/dbt`, `engine/dbt-cache` | **Both** empty & warm `.dbt` | Low–Med / Low |
| **D4** *(Implemented)* | Center-anchored `256 MiB` W^X cache + center veneers *(D4-a)* + separated cold `R_CHAIN` stub zones *(D4-b)* | `CODE_CACHE_BYTES <= 128 MiB` `B imm26` cliff *(D4-a)* & ~14.4% dead `R_CHAIN` tail pollution *(D4-b)* | `engine/dbt`, `engine/dbt-cache`, `engine/dbt-opt` | **Both** empty & warm `.dbt` + unlocks bg install | Medium / Medium |
| **D5** *(Closed; D5-lite Implemented)* | NEON `vtbl4_u8` 16-wide scanner + single-pass `O(N)` symbolic-root grouping | Scalar 1-word scan & quadratic `O(N * G)` lookahead re-decoding (`180 ms`) *(refuted: NEON `0.94x–0.97x` slower as `75.3%` of blocks are `< 16` insns; straight-line `dbt_plan_group` is only `1.01x` / `12 ms` Par while `has_fwd` holds `65.7%` of steps / `37 ms` Par, capping straight-line `O(N)` at `~0–8 ms` and full-DAG `O(N)` at `~25–35 ms`; bit-identical D5-lite fast paths landed alongside D4-b)* | `engine/dbt` | Empty `.dbt` & JIT bursts | Medium / Low |
| **D6** *(Closed)* | ELF `.init_array` + `.eh_frame_hdr` pre-compile on little/mid cores during early `dlopen`/GTK init | Blind CFG speculation & P-cluster L2 contention during Wave 4b *(refuted: `libxul.so` `first_exec_hit` fires after only `16.6 ms`; `DT_INIT_ARRAY` + `.dynsym` reaches only `0.15%–0.27%` of `libxul.so` and `0.02%` of `libgtk-3.so`; even PGO `0–32 MiB` FDE chains cap at `14.2%` recall while full CFG collapses to `8.9%–9.2%` precision)* | `kernel/exec`, `kernel/mmu`, `engine/dbt-cache` | Empty `.dbt` | Medium / Medium |
| **D7** *(Implemented)* | Quiescent live `.dbt` export + `MAP_PRIVATE` hot-swap before `trim_memory()` | Teardown-only `Mm::drop` persistence wiped by Android `trimWhenHidden` / LMK | `engine/dbt-cache`, `kernel/dbt-cache`, `kernel/mmu`, `kernel/process`, `kernel/time` | Android Day-1 retention & `-150+ MiB` live `RssAnon` | Low–Med / Low |
| **D8** *(D8-a Closed; D8-b Deprioritized; D8-c Deferred)* | Dynamic-linker (`ld-musl`) host intrinsics, post-RELRO snapshots & CoW Zygotes | Guest `ld-musl` relocation & symbol resolution *(D8-a refuted: Parent `dlopen` is only `39–46 ms` total / `19–22 ms` `dynlink.c` JIT; D8-b deprioritized; D8-c Zygote deferred)* | `kernel/exec`, `kernel/mm`, `kernel/cow`, `engine/dbt` | **Both** empty & warm `.dbt` | Med–High / Medium |
| **D9** *(D9-a Implemented; D9-b Deferred)* | System-wide canonical `.so` VA slots *(implemented)* + `NT_GNU_BUILD_ID` portable `.dbt.zst` *(deferred)* | Per-process `start` VA mismatch *(resolved by D9-a)*; `ino`/`mtime` churn & whole-engine `build.rs` hash *(D9-b, deferred)* | `kernel/mm`, `kernel/exec`, `kernel/dbt-cache`, `engine/dbt-cache` | Eliminates cold start across binaries, resets & devices | Medium / Low–Med |
| **D10** *(Deferred)* | `32 GiB` hardware-sandboxed direct arena inside 39-bit host VA (Zero-Soft-TLB) | Mandatory soft-TLB checks (`5.29x` bloat, `106 ms` group planning, ~20% runtime tax) | `engine`, `engine/dbt`, `engine/mmu`, `kernel/mm`, `kernel/mmu` | **All** regimes (cold, warm, steady-state compute) | Very High / High |

---

## 3. Track I: Execution-Tier Redesign for One-Shot Startup Code

### D1. Register-Pinned Zero-Sync Tier 0.5 + 2-Hit Promotion + Idle-Core Exact-Oracle Persistence *(Closed — Probe Refuted)*

#### Bottleneck and Break-Even Physics

Post-Wave 4a live translation, table insertion, template publication, and `dsb ish` + `isb` synchronization cost **`1,500–1,850 ns` per 16.5-instruction block** (~5,000–6,500 host cycles). Executing that same 16.5-instruction block once in Tier 1 takes ~15 ns, whereas executing it once in a threaded interpreter takes ~100–250 ns. The single-thread CPU break-even execution count $H^*$ before Tier 1 compilation pays back its own compile-and-sync cost is:

$$H^* = \frac{T_{\text{compile+sync}}}{T_{\text{interp}} - T_{\text{tier1}}} \approx \frac{1650\text{ ns}}{(130\text{ to }280)\text{ ns} - 15\text{ ns}} \approx \mathbf{6\text{ to }14\text{ executions}}$$

In large C++ and Rust GUI binaries (`libxul.so`, Chromium, Clang), static constructors, XPCOM/DOM registration tables, preference parsers, and `dlopen` initialization dominate cold startup: **70%–80%** of the `481,240` blocks translated during Firefox cold startup execute **1 to 3 times**. Compiling them on first touch burns ~75% of foreground Tier 1 translation CPU and packs ~85 MiB of dead one-shot machine code into Parent's `128 MiB` `d->cache`.

Earlier investigation (`docs/dbt-cold-translation-perf.md`, Ruled-Out #1) rejected an "unoptimized Tier 1 mode" (dropping grouping and forward-branch folding) because unoptimized codegen still paid W^X emission and `dsb ish` barriers, inflated `d->cache` by `+28.4%`, slowed hot loops by `250–400 ms`, and polluted persisted `.dbt` files. A zero-sync execution tier with threshold promotion avoids all four failure modes.

#### Mechanism

1. **Shared-ABI Pre-Compiled Gadget Table (Tier 0.5)**:
   - At engine build time (or once inside `dbt_emit_routines`), emit ~256 compact native AArch64 handler gadgets that obey **`DbtRegs::Default` / `DbtRegs::Go` register pinning**: non-stolen guest GPRs, `NZCV`, `SP_HOST`, `CTX`, and loaded `V0..V31` stay in hardware registers.
   - Transitions between a hot Tier 1 caller (such as `malloc`) and a cold Tier 0.5 callee require **zero register spill or reload** (`0 ns` marshaling), preserving shadow return stack (`t->rs`) alignment and `dbt_fp_loaded`.
2. **Emit Data, Never Code, on Hit 1**:
   - Maintain a compact per-space 2-bit saturating hit counter table (or cuckoo/Bloom counting filter) indexed by guest PC.
   - On `count == 0 -> 1` (provided the block contains no internal backward self-loop edge), decode up to one basic block into a thread-local L1-resident ring buffer of `(gadget_ptr, operand_pack)` data records and dispatch via `ldr x16, [x17], #16; br x16`.
   - This path performs ordinary D-cache stores: **zero W^X alias writes, zero `ic ivau`, zero `dsb ish`, zero `isb`, zero `d->lock` acquisitions, and zero `d->cache` bytes consumed**.
3. **Full-Optimization Promotion on Hit 2**:
   - Any block reaching `count == 2` (or containing an intra-block backward branch) compiles at once through the full Tier 1 pipeline (`scan_block`, forward-DAG folding, `dbt_plan_group`, `.rodata` folding, `dbt_try_fast_loop`, leaf-`BL` inlining). Hot startup loops (`count >= 2`) run at 100% Tier 1 quality while cold `d->cache` usage drops from `~120 MiB` to `~30–40 MiB`.
4. **Idle-Core Exact-Oracle `.dbt` Compilation**:
   - Every `count == 1` block pushes its `(source_id, guest_pc)` onto a lock-free executed-PC ring.
   - Sibling cores (85%–90% idle during cold startup) drain this ring off the critical path using immutable `HostRegion` snapshots (`FileMaps`) and publish full-optimization records into `templates.arena`.
   - Unlike Wave 4b's speculative frontier (45%–65% wasted blocks), every queued PC was **executed in reality** (**100.0% oracle precision, 0% wasted templates**). Child processes (`forkserver`, `Content`) spawning 200–900 ms later hit warm `templates.arena` entries on Pass 1, and teardown `.dbt` export writes a complete warm cache for Pass 2.

```text
Guest PC Miss
     |
     v
[Hit Counter / Self-Loop Check]
     |
     +---> count == 0 (no self-loop): count = 1
     |         |-- Decode to L1 data tuples -> Direct-threaded Tier 0.5 (0 icache sync, 0 d->cache)
     |         `-- Push exact PC to lock-free log -> Idle cores compile full Tier 1 -> templates.arena / .dbt
     |
     `---> count >= 1 (or self-loop):
               `-- Foreground full Tier 1 compile -> d->cache (hot blocks only: ~30-40 MiB vs. 120 MiB)
```

#### Projected Impact and Risks

- **Projected gain (pre-probe)**: Cuts foreground cold block compilations and `dsb ish` barriers by **65%–75%**, projecting **`~220–320 ms` Parent savings** while eliminating 128 MiB `d->cache` pressure.
- **Watch out**: Stolen-register operands and inline soft-TLB checks inside Tier 0.5 gadgets must match Tier 0 fault precision (`sp_aligned`, watchpoints `nwatch != 0`, TBI untagging) before mutating guest registers. Background workers compiling `count == 1` blocks must throttle or pin off the foreground P-cluster (`sched_setaffinity`) so template writes do not contend with Parent's L2 cache.

#### Empirical Probe & Closure (2026-12-19)

Temporarily instrumented `dbt.c` / `dbt_routines.c` on `develop` (`3a33a3cd`, uninstrumented empty `.dbt` `window=1,553.2 ms / ready=1,892.5 ms`, warm `.dbt` `987.1 / 1,227.0 ms`, `flushes = 0`) with a 3-word inline entry probe (`adr T0, .+12; b TO_PROBE; .word probe_id`) invoking an NZCV-free shared routine (`TO_PROBE` in routine slot 14) that atomically incremented `hits_all` via LSE `stadd` and incremented `hits_parent` when `CTX == parent_cpu` (`guest-2`). Captured two repeatable Firefox 160.0 empty-`.dbt` `PHASE:READY` snapshots (`flushes = 0` at `READY`; Run 1 interactive + `INTERACTIVE_END` transition matrix, Run 2 `warm` mode) plus a standalone `d1_calib` microbenchmark on 16,000 shuffled 16-instruction Firefox-mix blocks to calibrate real Tier 0 speed:

1. **Exact Per-Block Dynamic Execution Histogram (`PHASE:READY`, Parent `guest-2`, Run 2: `283,101` blocks, `89.13 MiB` baseline host code, `4.33M` static guest insns)**:

| `hits_parent` | Blocks | % Blocks | Host Code (MiB) | Static Insns | Mean Insns/Blk | `collect_prep_batch` Peers |
|---|---:|---:|---:|---:|---:|---:|
| `0` (unentered peer) | 409 | 0.1% | 0.07 | 2,834 | 6.9 | 409 (100%) |
| **`1`** | **82,244** | **29.1%** | **20.92 (23.5%)** | **895,409 (20.7%)** | **10.9** | **40,251 (48.9%)** |
| `2` | 26,081 | 9.2% | 7.35 (8.2%) | 327,048 (7.6%) | 12.5 | 9,548 |
| `3` | 13,414 | 4.7% | 4.03 (4.5%) | 182,465 (4.2%) | 13.6 | 4,485 |
| `4..5` | 17,818 | 6.3% | 5.17 (5.8%) | 236,254 (5.5%) | 13.3 | 6,199 |
| `6..15` | 37,840 | 13.4% | 11.87 (13.3%) | 576,330 (13.3%) | 15.2 | 11,803 |
| `16..63` | 48,238 | 17.0% | 16.02 (18.0%) | 794,308 (18.3%) | 16.5 | 14,689 |
| `64..4095` | 53,290 | 18.8% | 22.03 (24.7%) | 1,220,242 (28.2%) | 22.9 | 13,574 |
| `4096+` | 3,767 | 1.3% | 1.67 (1.9%) | 96,716 (2.2%) | 25.7 | 998 |

*(Run 1 matched within `< 0.2%`: `275,626` Parent blocks, `hits == 1` = `29.2%`, `hits <= 3` = `43.0%`. Across `PARENT_SPACE_ALL_THREADS` [`338,335` blocks, `107.15 MiB`], `hits == 1` = `26.8%` / `23.18 MiB`; across `ALL_SPACES_ALL_THREADS` [`511,695` blocks, `161.32 MiB`], `hits == 1` = `29.5%` / `40.54 MiB` [`25.1%`] and `hits <= 3` = `46.6%` / `66.19 MiB` [`41.0%`]. In Run 1's `READY -> INTERACTIVE_END` transition matrix, `68,687 / 80,559` [`85.3%`] of `hits_parent == 1` startup blocks stayed at `1`, while `11,872` [`14.7%`] ran again [`845` reached `64..4095`, `0` reached `4096+`].)*

2. **Hit-1 Instruction-Class Mix & Tier 0 Calibration**:
   - Parent live non-self-back Hit-1 instructions (`270,554` Parent-compiled blocks, `7,197` self-back): **`96.7%`** basic scalar integer + branches (`ldst_int` `33.3%`, `dp_imm` `26.3%`, `branch` `20.5%`, `dp_reg` `16.6%`), plus `ldst_simd` `1.7%`, `dp_simd` `1.2%`, `atomic` `0.3%`, `sys_other` `0.2%`.
   - `d1_calib` on 16,000 shuffled 16-instruction blocks matching that exact mix measured existing C Tier 0 (`appine_cpu_run`) at **`15.7–17.6 ns/insn`** (**`251–282 ns/16-insn block`**).

3. **Threshold Sweep & Net Parent Cost Model** (`270,554` Parent-compiled blocks, `84.80 MiB` host code, `~540 ms` baseline empty-vs-warm Parent DBT budget; `t05_ins_adj = UB - 0.45 * fwd_ins` accounts for `has_fwd` folded diamonds executing ~55% of static insns per entry):

| Threshold `T` | Avoided Blks / Host | Kept Host | Gross Compile Saved | Tier 0.5 Work (Entries / Adj. Insns) | Reuse Tier 0 (`17 ns`) Net | Ideal Asm Tier 0.5 (`8–12 ns`, No BG L2) | With BG Oracle (`+15–23 ms` L2) |
|---|---|---:|---:|---|---:|---:|---:|
| **`T = 1`** | `29.5%` / `20.0 MiB` | `64.8 MiB` | `~115–125 ms` | `263k` / `~3.02M` | `~+20–30 ms` | **`~+60–73 ms`** | **`~+35–55 ms`** |
| **`T = 2`** | `38.6%` / `26.7 MiB` | `58.1 MiB` | `~160–170 ms` | `446k` / `~5.30M` | `~+10–20 ms` | **`~+70–95 ms`** | **`~+50–70 ms`** |
| **`T = 3`** | `43.2%` / `30.3 MiB` | `54.5 MiB` | `~185–195 ms` | `605k` / `~7.33M` | `~0 ms` | `~+65–95 ms` | `~+45–70 ms` |
| **`T = 5`** | `49.3%` / `35.0 MiB` | `49.8 MiB` | `~215–225 ms` | `888k` / `~11.03M` | `-55 ms` | `~+50–95 ms` | `~+30–70 ms` |
| **`T = 10`** | `57.8%` / `41.8 MiB` | `43.0 MiB` | `~260–270 ms` | `1.48M` / `~19.08M` | Regression | `~0 to -20 ms` | Regression |

**Why the hypothesis failed**:
1. **Far fewer one-shot blocks than assumed**: only **`29.1%`** of Parent startup blocks execute once and **`43.1%`** execute `<= 3` times (not `70%–80%`), because Wave 5b forward-branch folding + Wave 9 leaf-`BL` inlining already merge short init branches into super-blocks and Firefox startup heavily reuses shared XPCOM/JS/GTK/GLib/allocator infrastructure (`56.9%` run `4+` times; `37.1%` run `16+` times).
2. **Block-size and batching skew**: `hits == 1` blocks are 37% shorter than hot blocks (`10.9` vs. `17.2` insns, `20.7%` of static insns / `23.5%` of host bytes), and **`48.9%`** already ride `collect_prep_batch` unconditional peers without paying their own `dsb ish` + `isb` barrier. Gross `T = 1` compile savings drop to `~115–125 ms` and `d->cache` drops by only `20.0 MiB` (`84.8 -> 64.8 MiB`, `107 -> 84 MiB` across Parent space — far from the claimed `120 -> 30–40 MiB`).
3. **Pass 1 -> Pass 2 `.dbt` vs. Wave 4b L2 contention trap**: skipping `30%–38%` of startup blocks without background oracle compilation degrades Pass 2 warm `.dbt` startup, while enabling idle-core background oracle compilation reintroduces Wave 4b's `SnapshotMmu` + worker-pool complexity and `+15–23 ms` shared-L2 JIT contention, capping realistic net Parent gains at **`~35–70 ms`**. Building and maintaining a 256-gadget AArch64 assembly tier across `Default`/`Go` register sets with full Tier 0 fault/TBI/watchpoint parity plus a background oracle for `~35–70 ms` is strictly dominated by **D5** (`~50–75 ms`, pure C, low risk) and **D9** (`-545 ms` pre-baked/shared `.dbt`, zero codegen change). **Closed as Pareto-negative.**

---

### D2. Concolic Trace-Burst Super-Batching *(Closed — Probe Refuted)*

#### Bottleneck

Wave 2 (`6d037eff`) unified template and live batching along unconditional chains (`PREP_FOLLOW_UNCOND`), cutting `exits_chain` by `-31.7%` and `sync_written` by `-28%`. Mean live batch size still stops at **`K = 1.54`** because static block inspection cannot resolve `B.cond`, `CBZ`/`CBNZ`, `TBZ`/`TBNZ`, C++ vtable calls (`BLR x8`), switch tables (`BR`), or `RET`. Extending static live batching to 1-hop linear fallthroughs (`v3` / `ft1` in Wave 2) wasted 2–3x more translation CPU than saved barriers and pushed `d->cache` past 128 MiB (`flushes = 1`).

#### Mechanism

When `dbt_run` misses on a cold immutable PC, the caller holds `struct appine_cpu *c` with **exact live register values and live guest memory**. Rather than terminating batch collection at the first dynamic branch and paying `d->lock` + `dsb ish` + `isb` + `d->enter` + `d->exit` for 1.54 blocks:

1. Prepare `prep[0]` for `c->pc`, then step `c` forward through `prep[0]`'s guest instructions (either via a fast register-array evaluator fused into `prepare_block` or `appine_interp_step` over those `~16` instructions).
2. At `prep[0]`'s terminating `B.cond`, `BLR x8`, or `RET`, read the **exact next `c->pc`** produced by live execution (**0% speculation, 0 wasted `d->cache` bytes**).
3. Repeat while the next PC misses `d->table` and lies in `d->immutable`, up to **`K = 16..32` blocks** (or `<= 4096` host words), stopping on any `SVC`, fault, `R_INTERP` memop, watchpoint, or backward edge to an already-seen PC (so hot loops enter native Tier 1 on iteration 2).
4. Acquire `d->lock` once, install and cross-link all `16..32` blocks, issue **one `dbt_sync_all` (`dsb ish` + `isb`)**, and enter `d->enter` at `c->pc`.

#### Tradeoffs and Risks

- **Tradeoff**: Pays 1x interpretation of the burst's `~250–500` guest instructions (~2–5 us) to eliminate `15–30` `dsb ish` + `isb` broadcasts, `15–30` `d->lock` acquisitions, and `15–30` `d->enter`/`d->exit` register round-trips.
- **Watch out**: Any fault or syscall encountered mid-burst at block `m` (`0 < m < K`) must publish or discard `prep[0..m-1]` without desynchronizing `t->rs` (the shadow return stack must mirror `BL`/`BLR`/`RET` steps executed during the burst). With **D1** closed by probe, note that D2's own barrier-amortization budget on Parent (`sync_written` `56 ms` + `__pi_caches_clean_inval_pou` `14 ms` ≈ `70 ms` gross across all `~270k` blocks) must also beat the cost of interpreting `~3.0M` burst instructions (`~50 ms` at Tier 0's measured `17 ns/insn`) unless the concolic stepper runs materially faster than Tier 0.

#### Empirical Probe & Closure (2026-12-20)

Evaluated D2 on `develop` (`e67c9515`, Colima ARM64 Linux VM-local ext4, `CTR_EL0 = 0x9444c004` [`IDC = 1, DIC = 0, Dline = 64 B, Iline = 64 B`]) via (a) a standalone W^X double-mapped `sync_code_ranges` microbenchmark (`320 B`/block, `65,536` blocks), and (b) temporary `dbt.c` / `dbt_cache.c` / `dbt_internal.h` instrumentation and a working `appine_interp_step` concolic super-batching prototype (`MAX_K = 32`, `MAX_HOST_WORDS = 16,384`, with post-`install_batch` `t->rs` landing-pad push/pop synchronization so shadow return predictions stay aligned) across empty-`.dbt` warm-profile Firefox 160.0 startups (`flushes = 0` across all runs):

1. **Hardware Barrier vs. Per-Line `ic ivau` Floor**:
   - Standalone W^X `sync_code_ranges` microbenchmark (`320 B`/block): `K = 1`: `236.9 ns/blk`, `K = 2`: `133.7`, `K = 4`: `94.5`, `K = 8`: `62.0`, `K = 16`: `51.0`, `K = 32`: `42.7 ns/blk` -> **`~194 ns` fixed barrier (`dsb ishst + dsb ish + isb`)** plus **`~43 ns/blk` (`~8.6 ns/64 B` line) irreducible per-byte `ic ivau`**.
   - Live empty-`.dbt` Firefox Parent (`guest-2`, Mode 0 baseline): `178,522` live batches (`282,034` blocks, `mean_K = 1.58`, `90.17 MiB` total synced) spend **`60.65 ms`** in `sync_live_ns` (`340 ns/call`), of which `~12.5 ms` is irreducible `ic ivau` and only **`~48 ms`** is the entire fixed barrier budget.

2. **Diagnostic Comparison Across 4 Modes (`APPINE_D2_TIMING = 1`, Firefox 160.0 Parent `guest-2` & ALL)**:

| Mode (`K <= 32`, `16,384` words, `t->rs` synced) | Par `live_batches` / `mean_K` | Par `sync_live_ns` | Par `install_incl_sync` | Par Stepped Insns / Time | ALL `exits_chain` / `exits_lookup` |
|---|---:|---:|---:|---:|---:|
| **Mode 0: Baseline** (static `K <= 8`, `4,096` w) | `178,522` / **`1.58`** | `60.65 ms` | `190.04 ms` | `0` / `0 ms` | `279.3k` / `31.8k` |
| **Mode 1: Pure Concolic** (`K <= 32`) | `164,832` / **`1.71`** (burst `1.77`) | `57.04 ms` (`-3.61 ms`) | `184.52 ms` (`-5.52 ms`) | `2.80M` / **`+68.47 ms`** (`24.5 ns/insn`) | `286.6k` / `25.7k` |
| **Mode 2: Smart-Gated Hybrid** (static on hot `BL` + cold return-pad tail) | `125,777` / **`2.24`** (`-29.5%`) | `44.37 ms` (**`-16.28 ms`**) | `169.72 ms` (**`-20.32 ms`**) | `2.13M` / **`+55.28 ms`** (`26.0 ns/insn`) | `216.1k` / `26.9k` |
| **Mode 3: Static `K <= 32` Control** (`0` stepping) | `172,310` / `1.62` | `59.20 ms` (`-1.45 ms`) | `182.78 ms` | `0` / `0 ms` | `269.2k` / `31.0k` |

   - **Exact Parent `conc_K_hist` & `conc_stop` (Mode 1, `152,730` bursts / `270,443` blocks)**:
     - Burst length distribution: **`K = 1`: `95,582` (`62.6%`)**, `K = 2`: `32,177` (`21.1%`), `K = 3..4`: `17,644` (`11.6%`), `K = 5..8`: `5,926` (`3.9%`), `K = 9..15`: `1,175` (`0.77%`), **`K >= 16`: `226` (`0.15%`)**, **`K = 32` (`K_CAP`): `7` (`0.005%`)**.
     - Stop reasons: **`HIT_TABLE = 147,435` (`96.5%`)** — **`HIT_BL = 102,178` (`66.9%`)**, `HIT_BLR = 13,741` (`9.0%`), `HIT_B = 12,325` (`8.1%`), `HIT_RET = 9,761` (`6.4%`), `HIT_BCOND = 6,637` (`4.3%`), `HIT_BR = 2,422` (`1.6%`), `HIT_OTH = 371` (`0.2%`). All non-table stops combined are only `3.5%` (`LOOP = 2,902`, `FL = 1,712`, `MEMOP = 213`, `NON_IMM = 188`, `PEND = 172`, `SVC = 81`, `FAULT = 16`, `K_CAP = 7`, `CODE = 4`).
     - *(Without post-install `t->rs` landing-pad fixups, stepping across `BL`/`BLR` caused `exits_lookup` to spike `6.5x` [`30.8k -> 199.8k`].)*

3. **Zero-Overhead Alternating Wall-Clock A/B (`3x` reps, `APPINE_D2_STATS = 0`, `APPINE_D2_TIMING = 0`, `t->rs` synced)**:

| Mode | `window` (ms, 3 reps) | `window` Med / Mean | `ready` (ms, 3 reps) | `ready` Med / Mean | Delta vs. Mode 0 (`ready`) |
|---|---|---|---|---|---|
| **Mode 0 (Baseline)** | `1471.4, 1498.3, 1473.4` | **`1,473.4` / `1,481.0`** | `1739.4, 1818.2, 1787.0` | **`1,787.0` / `1,781.5`** | Baseline (`3/3` wins) |
| **Mode 1 (Pure Concolic)** | `1533.8, 1548.8, 1534.0` | `1,534.0` / `1,538.9` | `1818.9, 1879.5, 1841.7` | `1,841.7` / `1,846.7` | **`+54.7 ms` med / `+65.2 ms` mean** |
| **Mode 2 (Smart-Gated Hybrid)** | `1496.2, 1506.1, 1522.5` | `1,506.1` / `1,508.3` | `1816.6, 1829.9, 1832.3` | `1,829.9` / `1,826.3` | **`+42.9 ms` med / `+44.8 ms` mean** |

**Why D2 is closed as Pareto-negative**:
1. **Uninterrupted cold-miss streaks are `1–2` blocks, not `16–32`**: **`96.5%`** of concolic bursts terminate immediately upon branching into an already-translated block in `d->table` (dominated by `66.9%` `HIT_BL` calls into hot allocator/XPCOM/GLib/PLT helpers), leaving pure concolic `mean_K = 1.77` (`62.6%` `K = 1`, `0.15%` `K >= 16`) vs. existing zero-stepping static `collect_prep_batch` (`mean_K = 1.58`, which already collects cold `BL` return pads for free on `PREP_FOLLOW_UNCOND`).
2. **Concolic stepping cost overwhelms the entire barrier-amortization ceiling**: Even Mode 2's hybrid gating (`mean_K = 2.24`, cutting Parent live batches `-29.5%`) saves only **`16.28 ms`** in `sync_live_ns` (`309 ns/batch`), **`20.32 ms`** in `install_incl_sync` (`385 ns/batch`), and `~5–8 ms` in `enter/exit` (`-42.8k` calls), while paying **`55.28 ms`** to step `2.13M` instructions at `26.0 ns/insn`. Even a hypothetical `2x`-faster custom register-array stepper (`12 ns/insn`) would burn `25.6 ms` for `~0 ms` net gain, and a physically impossible `0 ns/insn` oracle at `K = 2.24` still caps at `~25–28 ms` Parent while adding post-install `t->rs` fixup complexity. **Closed as Pareto-negative.**

---

## 4. Track II: Breaking Hardware Barrier, Branch-Range, and Frontend Walls

### D3. In-Cache Assembly Self-Linker (`TO_CHAIN`) *(Closed — Probe Refuted)*

#### Source-Verified Bottleneck

In `core/engine/src/c/dbt_internal.h` (`emit_to_routine`), block relocations pack a 4-bit routine index (`0..15`), and `TO_COUNT` uses **`14` of the `16` available slots** (slots `14` and `15` are free).

Today, every unlinked direct branch stub (`R_CHAIN` / `R_CHAIN_FWD`) jumps to `TO_EXIT` (`d->exit_stub` in `core/engine/src/c/dbt_routines.c`), which falls straight into `d->exit`:

1. Saves all 25 non-stolen GPRs, `SP_HOST`, and `NZCV` to `struct appine_cpu`.
2. **Whenever `dbt_fp_loaded != 0`, spills all 32 128-bit SIMD registers `V0..V31` (512 bytes), reads `MRS FPSR`, restores host `FPCR` and `d8–d15`, and clears `dbt_fp_loaded = 0`** (forcing the next FP block to re-execute `STUB_LOAD_FP` and reload 512 bytes of `V0..V31`).
3. Restores host `x19–x30` (`176 B` stack frame) and returns to C `dbt_run` (`core/engine/src/c/dbt.c`).
4. When the target block **already exists in `d->table`**, `dbt_run` patches `*patch_site = enc_b(target - patch_site)` lock-free via `patch_stub` + `publish_code_lazily` (`dc cvau` + `ic ivau` **without** `dsb` or `isb`) and calls `d->enter(c, code)` all over again.

During cold Firefox startup, `exits_chain` fires **`345,200` times**; during **warm-`.dbt`** startup, `exits_chain` still fires **`121,539` times**. Structural replay of `libxul.so.dbt` shows `60.2%` of blocks end in `BL` with a mean of **`7.19` callers per unique callee** (meaning `6.19 / 7.19 = 86.1%` of `BL` call sites hit a callee that was already translated by an earlier caller), alongside diamond joins, call return pads, and cross-batch prewarm edges.

#### Mechanism

Allocate slot `14` (`TO_CHAIN` -> `d->chain_stub`) in `dbt_routines.c` (~75–90 host words, well within the `4096`-word routine ceiling):

```asm
// Entry from link stub: [b +4] ; adr T1, . ; b chain_stub ; .quad (reason << 48) | target_pc
chain_stub:
  // 1. Fast bailout to d->exit_stub on pending kick or short prof-eligible backward edge
  ldr   wT0, [CTX, #pending_off]
  cbnz  wT0, exit_stub
  ldur  xT0, [T1, #8]                 // reason << 48 | (target_pc | fp_live_bit0)
  ubfx  xT2, xT0, #48, #16            // reason
  // If (reason & REASON_MASK) == R_CHAIN && delta != LINK_NO_PROF_DELTA -> b exit_stub (trace prof)

  // 2. Borrow x0..x4 into cpu->x[0..4] and save NZCV; keep V0..V31 & dbt_fp_loaded LIVE!
  stp   x0, x1, [CTX, #x0_off]
  stp   x2, x3, [CTX, #x0_off + 16]
  str   x4, [CTX, #x0_off + 32]
  mrs   x4, nzcv

  // 3. Lock-free d->table probe under odd/even dbt_lookup_seq (same protocol as emit_lookup)
  //    On miss: prefetch &table->slots[idx], restore x0..x4 + nzcv, branch to d->exit
  //    On hit (T2 = target code):
  //      Compute entry_target (code+0 / code+2 / code+4 from R_CHAIN_FWD, fp_live, code[1]==cbz)
  //      If unconditional stub (delta == 0 || delta == LINK_AT_ENTRY || delta == LINK_NO_PROF_DELTA):
  //        CAS / STLR enc_b(entry_target - site) at [site + rw_delta]
  //        dc cvau (if IDC==0) + ic ivau (if DIC==0)   // lazy publish: no dsb, no isb
  //      Restore nzcv + x0..x4 and `br entry_target` in assembly!
```

#### Impact and Invariants

- **Impact**: Eliminates full GPR + 512 B SIMD context switches on ~60%–85% of cold `exits_chain` and ~90% of warm `exits_chain`, speeding up **both empty-`.dbt` and warm-`.dbt` startup**.
- **Invariants**:
  - `guard.c` (`recover()`) already advances odd `cpu->dbt_lookup_seq` on host faults during lock-free table probes.
  - Conditional branch relinking (`0 < delta < LINK_NO_PROF_DELTA`) requires `can_relink_branch` under `d->lock` with icache sync for ARM64 CMODX compliance; `chain_stub` can patch `site[0]` (`b .+4` -> `b entry_target`, an unconditional `B -> B` CMODX-safe rewrite) on the spot and push `(branch_site, entry_target)` into `t->pending_relinks[29]`, or let conditional stubs take `d->exit` when `pending_relinks` is full.
  - Short backward loop edges (`R_CHAIN` without `LINK_NO_PROF_DELTA`) continue routing to `d->exit` so `dbt_trace_maybe_trampoline` instruments hot loops unchanged.

#### Empirical Probe & Closure (2026-12-19)

Instrumented `d->exit` (`dbt_routines.c`, tagging `dbt_fp_loaded == 1` in bit 48 of `T2`) and `dbt_run` (`dbt.c`, per-exit classification across all threads and Parent `guest-2`) on `develop` (`21881b15`) against Firefox 160.0 (`PHASE:READY` on Colima ARM64 ext4; empty `.dbt` `1,459.2 ms / 1,780.0 ms`, warm `.dbt` `983.8 ms / 1,183.1 ms`, plus warm interactive `SMALL_ANIM` + `FULL_ANIM_1/2` + `SCROLL`):

| Workload / Thread | `R_CHAIN` Total | `d->table` Hit | `d->table` Miss | Hit w/ `fp_loaded=1` | `chain_stub`-Eligible (incl. cond) | Projected VM Ceiling |
|---|---:|---:|---:|---:|---:|---:|
| **Empty `.dbt` `READY` / ALL** | 444,451 | **25,145 (5.7%)** | **419,300 (94.3%)** | 14,526 (57.8%) | 15,982 (**3.6%**, fp=9,091) | — |
| **Empty `.dbt` `READY` / `guest-2`** | 257,412 | **14,435 (5.6%)** | **242,977 (94.4%)** | 8,747 (60.6%) | 9,352 (**3.6%**, fp=5,624) | **`< 1 ms`** |
| **Warm `.dbt` `READY` / ALL** | 63,968 | **34,292 (53.6%)** | 29,674 (46.4%) | 16,981 (49.5%) | 33,644 (52.6%, fp=16,671) | — |
| **Warm `.dbt` `READY` / `guest-2`** | 40,173 | **24,215 (60.3%)** | 15,957 (39.7%) | 12,610 (52.1%) | 23,915 (59.5%, fp=12,472) | **`~2–4 ms`** |
| **Interactive (`EXIT - READY`) / `guest-2`** | 123,481 | 12,180 (9.9%) | 111,299 (90.1%) | 7,378 (60.6%) | 7,677 (6.2%, fp=4,643) | **`< 1 ms`** |

*(Additional findings: `cond_relinked` on `guest-2` was only `31` cold / `2` warm because `> 99%` of hits occurred multithreaded; `self_site = 0` and `shared_priv = 0` across all runs.)*

**Why the hypothesis failed**:
1. `dbt_link_block` already resolves and patches links to previously translated callees **at block-install time**, so the `86.1%` `BL` callee reuse observed in static `libxul.so.dbt` replay never causes runtime `R_CHAIN` exits. Runtime cold `R_CHAIN` exits are **`94.3%` true table misses**, where an assembly `chain_stub` would add extra probe/restore overhead before falling through to `d->exit`.
2. Post-Wave 8 background prewarming already reduced warm Parent `R_CHAIN` exits to `40.2k` total (`23.9k` eligible hits, `12.5k` with `dbt_fp_loaded == 1`). Because `chain_stub` still pays the lock-free `d->table` probe and `dc cvau`/`ic ivau`, eliding only the GPR/SIMD context save/restore (~40 ns non-FP, ~130 ns FP) yields **~2 ms** on warm startup and **`< 1 ms`** on cold startup — well below the maintenance cost of a new assembly routine. **Closed as Pareto-negative.**

---

### D4. Breaking the ARM64 `±128 MiB` `B imm26` Ceiling *(D4-a Implemented)* & Hot/Cold Stub Split *(D4-b Implemented)*

#### Bottleneck

`core/engine/src/c/dbt_internal.h` enforces `_Static_assert(CODE_CACHE_BYTES <= (UINT64_C(128) << 20))` because every routine call and block-to-block direct link emits a single A64 `B imm26` (`±128 MiB` signed offset). Three structural inefficiencies live inside that layout:

1. **Half of `B imm26` is unused for routines**: `dbt_emit_routines` sits at offset `0` (the bottom of `d->cache`), discarding the entire **`[-128 MiB, 0)` negative reach** of signed `imm26`.
2. **In-block link stubs already reserve 5–6 words**: every direct link allocates a 5-word stub at block tail (`MAX_STUB_WORDS = 6`), enough to hold a 3-word `±4 GiB` `ADRP + ADD + BR` veneer without allocating extra space.
3. **Dead one-shot link stubs pollute hot code**: `libxul.so` blocks average `87.1` host words with `3.12` link stubs (`~15.6` words = `62.4 B`, almost one full 64-byte I-cache line per block, or **~18%–22% of the entire 128 MiB cache**). Once patched to `b target`, those 5-word link stubs never execute again yet occupy `d->cache` capacity and L1-I lines for the life of the cache.

#### Mechanism

```text
256 MiB Demand-Paged Virtual W^X Code Cache (extendable to 512 MiB via 16 KiB routine mirrors):

  0 MiB                    112 MiB   128 MiB (Center)   144 MiB                   256 MiB
  +-------------------------+---------+------------------+-------------------------+
  |   Hot Arena A (112M)    | Cold    |  Shared Routines |   Hot Arena B (112M)    |
  |  (compact block bodies  | Stub    |  (<16 KiB) +     |  (compact block bodies  |
  |   + cold refill stubs)  | Ring A  |  Veneer Island   |   + cold refill stubs)  |
  +-------------------------+---------+------------------+-------------------------+
  |<------- -128 MiB signed B imm26 reach ------>|<------ +128 MiB B reach ------->|
```

1. **Center-Anchored Routine Island (`256 MiB` at Zero Instruction Cost)**:
   - Reserve `256 MiB` of demand-paged W^X virtual space (`0 B` extra physical RSS until touched) and emit `d->routines` at the midpoint (`+128 MiB`).
   - Every block anywhere in `[0, 256 MiB)` reaches `d->routines` in a **single `B imm26` instruction** (`[-128 MiB, +128 MiB)`). Duplicating the `< 16 KiB` routine island at `128 MiB` and `384 MiB` scales virtual capacity to **`512 MiB`** at `0.006%` virtual overhead.
2. **Zero-Space / Center-Island Cross-Arena Veneers (`±4 GiB`)**:
   - Allocate blocks from the same `DbtSource` into the same `128 MiB` half so `> 98%` of direct branches stay within `±128 MiB` and patch as 1-word `b -> b`.
   - For the `< 2%` cross-half branches (`|target - site| >= 128 MiB`):
     - Pre-publication links (`dbt_link_block`, before any peer thread can execute `site`) overwrite words `0..2` of the **already-allocated 5-word link stub** in place (`0` extra words):
       ```asm
       adrp  T0, target_page          // NZCV-free; T0 is dead at every block entry offset (+0/+2/+4)
       add   T0, T0, #target_page_off
       br    T0
       ```
     - Live runtime patches (`R_CHAIN`) preserve ARM64 CMODX rules by emitting that 3-word `adrp + add + br` sequence into the **Center Veneer Island at `+128 MiB`** (within `±128 MiB` of every byte in `[0, 256 MiB)`), syncing the 3 words, and rewriting `site[0]` (`b +4` -> `b center_veneer`) as a standard 1-word `B -> B` atomic store.
3. **Separated Cold `R_CHAIN` Stub Zone** *(D4-b, open)*:
   - Corpus census of `/ltp/ff-prof-w9d/store/dbt-cache` (`68` files, `562,695` blocks, `168.13 MiB` host code; `libxul.so` = `380,338` blocks / `123.67 MiB`, startup-tagged = `350,609` blocks / `115.50 MiB`) measured `1,581,404` `R_CHAIN` links (`2.81`/blk; `59.5%` inline `NO_BRANCH` incl. `380,790` `BL` call pads, `40.5%` cond branch): total 5-word `R_CHAIN` stubs = **`17.9%`** (`30.16 MiB`), of which the 4-word dead unlinked tails account for **`14.4%`** (`24.13 MiB`, plus `6.03 MiB` of redundant `TO_EXIT` relocs). Because `64.6%` of `libxul.so` startup links resolve intra-batch during `bg_prewarm`, keeping the 1-word `b` patch site in-block and allocating 5-word cold tails only for unresolved links (via free routine slot 14 `TO_EXIT_COLD`) shrinks `libxul.so` startup hot code from `115.50 -> 98.96 MiB` (`-14.3%`) and total prewarmed cache bytes to `106.29 MiB` (`-8.0%`).

#### D4-a Implementation & Verification (2026-12-19)

Implemented **D4-a** across `core/engine/src/c/{emit.h,dbt_internal.h,dbt_routines.c,dbt_cache.c,dbt.c,dbt_trace.c,dbt_disk.c}` (zero `.dbt` format changes, zero `kernel/` policy changes):

- **Exact 256 MiB Center-Anchored Layout (`252 MiB` usable block space)**:
  - `[0, 126 MiB)` Arena A (`ARENA_A_START_WORDS .. ARENA_A_END_WORDS`); `[126 MiB, 126 MiB + 16 KiB)` shared routines (`ROUTINE_BASE_WORDS`); `[126 MiB + 16 KiB, 128 MiB)` center veneer island (`VENEER_BASE_WORDS .. VENEER_END_WORDS`, up to `173,397` 3-word NZCV-free `adrp T0; add T0; br T0` veneers); `[128 MiB, 254 MiB)` Arena B (`ARENA_B_START_WORDS .. ARENA_B_END_WORDS`); `[254 MiB, 256 MiB)` unused virtual guard tail.
  - All arena/island boundaries are `_Static_assert`-verified 4 KiB & 16 KiB page-aligned and within signed `B imm26` `[-128 MiB, +128 MiB - 4]` reach of the entire center island. Processes using `<= 126 MiB` stay strictly in Arena A with `0` veneers and `0` extra physical RSS.
- **Unified CMODX-Safe Center Veneers**:
  - Rather than overwriting 3 words in place (which would break atomic CAS repatching in `prof_repatch_sites` and single-word sites in `dbt_retire_flush`, `disarm_tramp_locked`, and `bg_prewarm_forward_collisions_locked`), all cross-half branches route through the center veneer island (`dbt_branch_target_locked` / `dbt_veneer_for_locked`), deduplicated per target in lazily `dbt_zalloc`'d `d->veneer_map` (`262,144` slots, `0 B` until Arena B is entered) and I-cache synced via `dbt_sync_range` before publication so every live patch site stays 1-word CMODX-safe `B -> B`.
  - `dbt_retire_add`/`dbt_retire_flush` emit untracked retirement forwarding veneers synced in Phase 1; `dbt_prefault_cache_unlocked` tracks per-arena `prefault_a_words`/`prefault_b_words`; `appine_dbt_free` reclaims Arena A, veneer island, and Arena B separately while preserving center-island routines; `appine_dbt_prewarm_mapped` fills Arena A up to `ARENA_A_END_WORDS` with no holdback while Arena B is empty, else reserves in Arena B with `16 MiB` headroom.
- **Verification**:
  - Added 3 cross-half test suites (`d4a_center_anchored_256m_cross_half_veneers_retire_and_reclaim` + Arena B prefault pass in `core/engine/tests/dbt.rs`, `d4a_cross_half_trace_trampoline_compile_and_disarm` in `core/engine/tests/dbt_trace.rs`, and `d4a_cross_half_prewarm_and_bg_prewarm_collision_forwarding` in `core/engine/tests/dbt/disk.rs`) covering `DbtRegs::Default` and `DbtRegs::Go`, veneer deduplication, NZCV/FP preservation, unlocked multithreaded `R_CHAIN`, cross-half retirement, trace trampoline compile/disarm, and prewarm.
  - Full `cargo test --workspace` (all suites pass), `appine-lockstep --iterations 200000` (Default & Go, 0 mismatches), `appine-bench` (`1.41x` geomean), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check`, and macOS `cargo check -p appine-engine` all pass.
- **Firefox 160.0 Alternating A/B (`56b0c450` 128 MiB vs. D4-a 256 MiB, both `BG_PREWARM_MAX_HOST_BYTES = 80 MiB`, VM-local ext4)**:
  - **`WARM` (4x alternating)**: `flushes` **`4/4 -> 0/4`** (`1 -> 0` every run), on-demand `blocks` `120k–136k -> 105.6k–108.3k` (`-15.9%`), `exits_chain` `92k–97.6k -> 84.8k–86.0k` (`-10.8%`), `POST_TRIM VmRSS` `47.2 -> 47.0 MiB` (parity).
  - **`INTERACTIVE` (3x alternating)**: `flushes` **`3/3 (2 flushes/run) -> 0/3 (0 flushes/run)`**, compiled `blocks` **`652k–658k -> 244k–251k` (`-62%`)**, `exits_chain` **`360k–366k -> 162k–165k` (`-55%`)**, `SMALL_ANIM` `max` **`31.8–34.5 -> 20.2–20.5 ms`** (`j33` `1 -> 0`), `FULL_ANIM_2` mean **`28.50 -> 28.87 fps`** (`+0.37 fps`), `SCROLL` `60.0–60.1 fps`, `POST_TRIM VmRSS` `67.5–71.5 -> 69.1–69.4 MiB`.
  - **`COLD EMPTY .dbt` (2x alternating)**: `flushes` **`2/2 (1/run) -> 0/2 (0/run)`**, `blocks` `474k–509k -> 466k`, `exits_chain` `301k–321k -> 285k–286k`, `window` `1,489.8–1,514.3 -> 1,484.3–1,505.1 ms`, `POST_TRIM` `59.3–60.8 -> 60.6–61.1 MiB`.
  - **Follow-up knob sweep (`BG_PREWARM_MAX_HOST_BYTES = 80 MiB` vs. `116 MiB` on D4-a, kept at `80 MiB` to preserve zero RSS growth)**: raising to `116 MiB` cut `WARM` on-demand blocks `-55%` (`108k -> 49k`), `exits_lookup` `-43%`, and `WARM` `ready` `-17.7 ms` med / `-24.6 ms` mean (`1,253.7 -> 1,236.0 ms`, `3/4` wins, `window` `-13.8 ms`, `0/6` flushes), at the cost of `+16–22 MiB` live `VmRSS` (`RssShmem` + `RssAnon`, `POST_TRIM` unchanged).

#### D4-b Implementation & Verification (2026-12-19)

Implemented **D4-b** (two-ended hot-up / cold-down per-arena `R_CHAIN` stub separation + `TO_EXIT_COLD`) alongside the three bit-identical **D5-lite** fast paths across `core/engine/src/c/{emit.h,dbt_internal.h,dbt_routines.c,dbt_cache.c,dbt.c,dbt_disk.c,dbt_trace.c,dbt_group.c}`:

- **1-Word In-Block Link Sites + Top-Down Per-Arena Cold Stub Zones**:
  - `emit_link_stub_flags` emits a single `enc_b(0)` patch-site word in hot block code for 48-bit `R_CHAIN`/`R_CHAIN_FWD` links (0 `TO_EXIT` relocs in templates and `.dbt` images; 1-word `BL` call landing pads tighten hot `emit_call` streams by 16 B per call site; >48-bit targets remain on `TO_EXIT_FULL`).
  - Arena A `[0, 126 MiB)` and Arena B `[128 MiB, 254 MiB)` are two-ended: hot blocks grow upward from `ARENA_{A,B}_START_WORDS` while 5-word (`COLD_STUB_WORDS`) cold tails (`adr T1, .; b d->exit_cold; .word rel_bytes; .quad packed`) grow downward from `ARENA_{A,B}_END_WORDS` (`cold_a_words`/`cold_b_words`), keeping every cold stub within single `B imm26` reach of both its hot patch site and `d->exit_cold` (`TO_EXIT_COLD`, routine slot 14, recovering `patch_site` via `ldrsw + add` with 0 register spills and NZCV preserved).
  - Pre-resolved links in `dbt_link_block*`, `link_batch`, and `link_bg_batch` allocate **0 cold stub words**; unresolved links allocate 5-word cold tails under worst-case `cold_reserve` headroom checks (blocking trace trampolines from encroaching on a batch's cold budget) and sync in the same `dbt_sync_all` batch (`dbt_sync_cold_span`). `dbt_patch_stub` guards `LINK_AT_ENTRY` CAS against `dbt_in_cold_stub_zone` so concurrent retirements (`b -8`) or peer links are never overwritten.
  - `appine_dbt_prewarm_mapped` counts exact intra-batch unresolved links in Phase 1 (unlocked), reserves exact cold slices in Phase 2 (with safe `kept_links * 5` fallback if filtered), emits cold stubs downward in Phase 3, and rewinds unused cold tails in Phase 4 (`bg_prewarm_rewind_cold_locked`), packing more startup blocks inside the same `80 MiB` budget.
- **Bit-Identical D5-lite Fast Paths**:
  - `resolve_fwd_branches` returns early when all in-range candidates are out-of-range `FWD_COND`; `scan_block` tracks `last_const_gen` so `dbt_plan_group` skips `plan_const_group` when `konst == 0` after `lead` with no later `ADR`/`ADRP`/`LDR literal`; `dbt_plan_group` routes join-free `has_fwd` spans (`!block_bits_any_in_range(x->is_join, ...)`) through the straight-line affine loop and force-inlines `update_memop_aliases`.
- **Verification & Firefox 160.0 Alternating A/B (`8d81f738` D4-a vs. D4-b + D5-lite, VM-local ext4)**:
  - Added `d4b_cold_r_chain_stubs_arena_ab_at_entry_cas_and_reclaim` (Default & Go, `core/engine/tests/dbt.rs`) and `d4b_disk_compact_links_validation_and_bg_prewarm_cold_rewind` (`core/engine/tests/dbt/disk.rs`), updated synthetic block padding in `core/kernel/src/dbt_cache.rs` tests and `256 << 20` smaps assertions in `hosts/cli/tests/rootfs.rs`. Full `cargo test --workspace`, `appine-lockstep --iterations 200000` (0 mismatches), `appine-bench` (`1.41x` geomean), `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and macOS `cargo check -p appine-engine` all pass.
  - **`.dbt` corpus size (40 files)**: `209.97 MB (200.2 MiB) -> 189.73 MB (180.9 MiB)` (`-20.24 MB` / **`-9.6%`** on D4-b; `189.21 MB` on D4-b + D5-lite).
  - **`WARM` (4x alternating)**: live `VmRSS` **`851.1 -> 822.2 MiB` median (`-28.9 MiB`, 4/4 wins: `RssFile -15.4 MiB`, `RssShmem -8.1 MiB`)**, `ready` **`1,282.4 -> 1,248.1 ms` median (`-34.3 ms`, mean `-19.9 ms`)**, `window` `1,037.6 -> 1,026.9 ms` med (`-10.7 ms`), on-demand blocks `107.7k -> 103.3k`, `POST_TRIM VmRSS` `49.1 -> 47.8 MiB` (`4/4` wins), `0/4` flushes.
  - **`INTERACTIVE` (2x alternating)**: live `VmRSS` **`874.8 -> 834.2 MiB` mean (`-40.6 MiB`: `RssFile -13.4 MiB`, `RssShmem -20.3 MiB`, `RssAnon -7.0 MiB`)**, `FULL_ANIM_1` `27.7 -> 29.6 fps` (`+1.9 fps`, `j50` `11/10 -> 7/6`), `SMALL_ANIM` `max 41.6/23.9 -> 23.9/24.0 ms` (`j33` `1/0 -> 0/0`), `SCROLL` `60.2 -> 60.0 fps` (`j33 = 0`), `0/2` flushes.
  - **`COLD EMPTY .dbt` (3x alternating)**: `0/3` flushes on D4-b / D4-b+D5-lite; on matched-block-count Run #2 (`454k–457k` blocks), `ready` `1,966.1 -> 1,942.5 / 1,946.0 ms` and live `VmRSS` `992.9 -> 939.2 / 954.2 MiB` (`-39 to -54 MiB`).
  - **Follow-up `BG_PREWARM_MAX_HOST_BYTES` re-evaluation on D4-b + D9-a (2026-12-20, kept at `80 MiB`)**: on a freshly warmed D4-b + D9-a Firefox 160.0 corpus (`171.4 MiB` `libxul.so.dbt`, `382,030` startup blocks = `106.28 MiB` hot + `7.71 MiB` exact cold; Arena A `arena_avail ≈ 104.3 MiB` after eager small libs), sweeping `80..120 MiB` showed Arena A saturating at `104 MiB` (`~300k` blocks; `112/120 MiB` add only Phase 1 scan waste). Clean ABBA alternating A/B (`80` vs. `104 MiB`, `6x WARM` + `3x INTERACTIVE` + `4x FULL_ONLY`) cut `WARM` on-demand blocks `-58.3%` (`113.0k -> 47.1k`), `exits_lookup` `-42.5%`, and `ready` `-36.3 ms` med on `WARM` (`1,202.4 -> 1,166.1 ms`, `6/6` wins; `-14.9 ms` med / `-18.0 ms` mean across all `13` runs), at `+12.5 MiB` med live `VmRSS` (`POST_TRIM` unchanged, `0` flushes), **but** regressed `FULL_ANIM_1/2` by **`-0.40 fps` med / `-0.53 to -0.56 fps` mean** (`n = 7`, `29.10 -> 28.70 fps`) as promoted `traces` dropped (`10–11 -> 9` warm, `14.5 -> 13.0` interactive); `96 MiB` (`4x WARM` + `2x FULL_ONLY`) likewise lost `-0.45 fps` on `FULL_ANIM_2` while regressing `WARM` `ready` (`+9.1 ms`) and `VmRSS` (`+12.6 MiB`). Root causes identified: (a) early unhinted small `.so`s exhausted the shared 512-slot `d->prewarm_next_slot` bank (plus global `!d->reject_dirty` and unreserved `rem_words` clamping) starving hinted `libxul.so` and small-lib prewarm trampolines, and (b) Phase 2's `need_slot_rebuild` fallback (`kept != b.n`) over-reserved worst-case `kept_links * COLD_STUB_WORDS` (`13.8–18.0 MiB` vs. `6.3–7.9 MiB` actual before Phase 4 rewind).
  - **`appine_dbt_prewarm_mapped` trampoline-bank & exact cold-recount fixes (2026-12-20, landed; `BG_PREWARM_MAX_HOST_BYTES` kept at `80 MiB`)**: partitioned `TRACE_PREWARM_SLOTS` (`512`) into dedicated `256`-slot unhinted (`prewarm_next_slot`) and `256`-slot hinted (`prewarm_hint_slot`) banks, replaced the global `!d->reject_dirty` kill-switch with per-PC `dbt_trace_is_rejected_locked`, enabled best-effort unhinted `link_bg_batch` trampolines for `!has_trace_hints` mapped images, added `bg_prewarm_est_avail_words` Phase 1 clamping, and added unlocked up-to-2-pass `bg_prewarm_trim_unlocked` exact cold-stub recount preserving hinted trampoline headroom. Clean ABBA alternating A/B on Firefox 160.0 (`c5092c20` vs. fixed at `80 MiB`, `4x WARM` + `4x FULL_ONLY` + `2x INTERACTIVE`): `WARM` `window` **`1,049.6 -> 1,021.1 ms` med (`-28.5 ms`, `4/4` wins)**, `ready` **`1,313.2 -> 1,286.4 ms` med (`-26.8 ms`; `9/10` wins across all modes)**, live `VmRSS` **`909.3 -> 894.0 MiB` med (`-15.3 MiB`)**, on-demand `blocks` **`134.9k -> 112.4k` (`-16.7%`)**, `exits_lookup` `-16.5%`, promoted `traces` **`13.5 -> 39.5` warm (`17.5 -> 47.0` interactive, ~3x)**, `FULL_ANIM_2` median exact parity (`28.30 -> 28.30 fps`), `0/10` flushes. Re-checking fixed `80` vs. `104 MiB` (`4x WARM` + `4x FULL_ONLY` + `2x INTERACTIVE`) confirmed `80 MiB` stays Pareto-optimal: `104 MiB` cuts `WARM` `ready` another `-36.1 ms` med (`-37.4%` blocks) at `+25.6 MiB` live `VmRSS` and `-0.15 fps` med / `-0.29 to -0.40 fps` mean `FULL_ANIM` due to code-layout scattering of late `FULL_ANIM` blocks across Arena A.

---

### D5. NEON `vtbl4_u8` 16-Wide Block Classification & Single-Pass `O(N)` Symbolic Grouping *(Closed — Probe Refuted)*

#### Bottleneck

After Wave 4a, `dbt_plan_group` (`106 ms` All / `67 ms` Parent in `core/engine/src/c/dbt_group.c`) and `scan_block` (`74 ms` All / `52 ms` Parent in `core/engine/src/c/dbt.c`) remain the largest pure-CPU translation hotspots (`180 ms` combined).

Two algorithmic limits keep them expensive:
1. `scan_block` inspects fixed-width 32-bit A64 instructions one scalar word at a time across `~9.3M` guest instructions.
2. `libxul.so.dbt` contains **`110,221` blocks with `5+` memory operations** (up to `MAX_BLOCK_INSNS = 1023`). Whenever a block interleaves accesses off distinct base registers (`[sp, #16]`, `[x19, #8]`, `[x20, #24]`, `[x0, #0]`), `dbt_plan_group` launches an independent forward scan from each ungrouped lead memop, re-scanning and re-decoding the same trailing instructions up to **8 times** ($O(N \cdot G)$).

#### Mechanism

1. **ARM NEON `vtbl4_u8` 16-Instruction Parallel Pre-Classifier**:
   - Load 16 guest instructions (`64 B` = 1 cache line) in four `vld1q_u32` ops, extract top opcode bits (`insn >> 24`), and feed all 16 bytes into **one `vtbl4_u8` hardware 64-byte register LUT** (1-cycle latency on Apple Silicon and Cortex-X) mapping opcodes to 1-byte bitmask tags (`TAG_BRANCH_SYS | TAG_SIMD_FP | TAG_MEM_UIMM | TAG_MEM_OTHER | TAG_DP_AFFINE | TAG_DP_OTHER`).
   - When `vmaxvq_u8(v_and(tags, TAG_BRANCH_SYS)) == 0`, 16 instructions contain zero branches or terminators: accumulate `uses_fp` via bitwise OR, compute `last_mem_idx` via vector compare + `clz`, and store `uint8_t tags[i..i+16]` for downstream passes without scalar branching.
2. **Single-Pass Forward Symbolic-Root Grouping ($O(N)$ Exact)**:
   - Replace per-leader forward lookahead scans in straight-line segments (and within single `dom_end` intervals) with **one forward symbolic value-numbering pass**:
     - Track `sym_reg[32] = { root_id, affine_delta }` (`ADD`/`SUB` imm and `MOV` update `sym_reg[rd]` in two scalar writes; clobbers allocate a fresh `root_id`).
     - Maintain an 8-entry active group table `active[8]` holding `root_id` bytes in a single `uint8x8_t` NEON vector alongside `[lo, hi]`, `leader_idx`, `tail_idx`, and `clobbered/t2` flags.
     - Each memop computes `(root_id, off = sym_reg[rn].delta + access_off)` and matches all 8 active windows in parallel via **`vceqq_u8` (2 cycles)**. Hits with `max(hi, off + size) - min(lo, off) <= GROUP_SPAN (2048)` link `next_member[tail_idx] = idx` in O(1); misses claim a free slot.
   - One linear pass over `0..block_len` constructs every `2+`-member group with **zero forward lookahead and zero duplicate instruction decoding**.

#### Tradeoffs and Risks

- **Projected gain (pre-probe)**: Cuts `scan_block` + `dbt_plan_group` (`180 ms` All / `119 ms` Parent) by **45%–65%** (**`~50–75 ms` Parent**) with bit-identical or near-identical grouping coverage.
- **Watch out**: Folded forward-branch diamonds (`x->has_fwd`) require intersecting or flushing `active[8]` slots across `dom_end` boundaries and join edges so arm-local accesses never hoist a check into a non-dominating path; keep the existing lookahead fallback for `x->has_fwd` blocks (`18.8%` of blocks) or intersect `active[8]` at `join_slot[]` points.

#### Empirical Probe & Closure (2026-12-19)

Evaluated both halves of D5 using (a) a live `perf record -F 999 -e cpu-clock -g --call-graph fp` + `addr2line` line-level profile of empty-`.dbt` Firefox 160.0 startup on `develop` (`6c3bb156`, `window = 1,448.8 ms`, `ready = 1,767.4 ms`, `flushes = 0`, `568,064` blocks / `8.77M` insns), and (b) standalone C microbenchmarks and an exact grouping census (`cc -O3 -std=c17`, linked against real `dbt_group.c`/`simd.c`/`features.c`, `0` parity diffs) across all 49 real Firefox `.dbt` images (`344,955` blocks, `5,114,407` guest instructions, mean `14.83` insns/block):

1. **Part A — NEON `vtbl4_u8` 16-Wide Scanner (`scan_block` + `resolve_fwd_branches`, Live `79 ms` All / `56 ms` Parent)**:
   - **Live `perf` breakdown**: `scan_block` main loop / branch-classify `40 ms` All / `25 ms` Parent (`44.6%`, dominated by loop/fetch at `dbt.c:567` `10 ms` Par and branch decoding `is_uncond_b` `5 ms` Par), `try_inline_leaf_bl` `17 / 14 ms` (`25.0%`), `resolve_fwd_branches` `15 / 13 ms` (`23.2%`), and `fetch_guest` `memcpy` `7 / 4 ms` (`7.1%`).
   - **Block geometry defeats 16-wide SIMD**: **`75.3%`** of blocks are `< 16` instructions (`1..3`: `19.9%`, `4..7`: `29.6%`, `8..15`: `25.8%`; `32.5%` of insns), and **`46.3%`** contain internal forward conditional branches (`nfwd > 0`), so 16-wide chunks rarely complete branch-free.
   - **Compiled corpus benchmark (`344,955` blocks / `5.11M` insns, 5-rep average, `0` diffs)**:

| `scan_block` Loop Variant | 1x Corpus Time | ns/insn | Speedup vs. Scalar |
|---|---:|---:|---:|
| Current scalar (`dbt.c`) | **22.76 ms** | 4.45 | 1.00x |
| NEON 4-wide bitmask (`uint32x4_t`) | 23.35 ms | 4.57 | **0.97x** |
| NEON 16-wide `vqtbl4q_u8` (64 B LUT on `bits[29:24]`) | 23.52 ms | 4.60 | **0.97x** |
| NEON 16-wide `vqtbl4q_u8` + `tags[]` store | 24.09 ms | 4.71 | **0.94x** |

2. **Part B — Single-Pass `O(N)` Symbolic-Root Grouping (`dbt_plan_group` + helpers, Live `117 ms` All / `71 ms` Parent)**:
   - **Live `perf` region split**:

| `dbt_plan_group` Region (`dbt_group.c`) | All (ms) | Parent (ms) | Share (Parent) |
|---|---:|---:|---:|
| **`has_fwd` / trace affine loop (`L1006–1068`)** | **59** | **37** | **52.1%** |
| Straight-line affine loop (`L983–1005`) | 21 | 12 | 16.9% |
| `plan_const_group` | 13 | 10 | 14.1% |
| Entry / setup / `dbt_is_nogroup` / `affine_valid` seed (`L892–982`) | 10 | 6 | 8.5% |
| `update_memop_aliases` (compiled out-of-line by GCC) | 10 | 4 | 5.6% |
| `plan_reg_group` | 4 | 2 | 2.8% |

   - **Exact affine scan blowup across `344,955` Firefox blocks (`7,942,393` total affine scan steps = `1.55x` total insns)**:
     - **Straight-line (`!has_fwd`)**: `82.8%` of blocks (`285,751`, `2.70M` insns), `2,721,341` affine scan steps (**`1.01x` blowup** — effectively already linear!) and only **`12 ms` Parent**. A compiled straight-line single-pass `O(N)` prototype (`plan_block_single_pass`, `98.89%` exact per-block parity; the `1.1%` delta came from skipped `const`/`M_REG` groups and `>16`-root singleton eviction) ran in `28.21 ms` across all `285,751` straight-line blocks, leaving only **`~0–8 ms` net Parent gain** when `has_fwd` remains on lookahead.
     - **Folded (`has_fwd`)**: only `17.2%` of blocks (`59,204`), yet **`47.2%` of all insns (`2.41M`)**, **`65.7%` of all affine scan steps (`5,221,052` steps, `2.16x` blowup)**, and **`52.1%` of Parent `dbt_plan_group` CPU (`37 ms`)** (`14,318` `has_fwd` `mem 16+` blocks alone generate `167,518` `plan_calls`). Even extending single-pass `O(N)` grouping to handle the full `has_fwd` DAG (join-point `sym_root`/`sym_off` intersection, `dom_end`, `GROUP_SLOTS = 8`, `SP` alignment, `.rodata` folding, `nogroup`, and `dbt_trace`) still pays `~24–31 ms` Parent to scan `~3.8M` instructions + join meets against a `59 ms` Parent affine budget, capping realistic net savings at **`~25–35 ms` Parent** at high correctness risk.
   - **Incidental bit-identical micro-waste findings ("D5-lite" ceiling `~15–25 ms` Parent / `~25–40 ms` All, deferred)**:
     1. In `has_fwd` blocks (`303,768` scanning `plan_calls`), **`57.6%`** have zero joins in `[idx + 1, scan_limit)` and **`31.2%`** have neither joins nor forward branches, yet still `memset(jst)` and run the slow `has_fwd` loop; `update_memop_aliases` (`10 / 4 ms`) is not force-inlined.
     2. `plan_const_group` (`13 / 10 ms`) misses **`86.4%`** of calls (`50,638 / 58,610`; `65.2%` of misses leave `konst == 0` after the leader and `53.8%` occur in blocks with `<= 1` `ADR`/`ADRP`).
     3. `resolve_fwd_branches` (`15 / 13 ms`) sees **`62.9%`** (`100,562 / 159,825`) purely out-of-range calls with zero in-range `FWD_COND` targets and no `FWD_DEAD_TERM`/`FWD_UNCOND_B`.

**Why D5 is closed as Pareto-negative**: NEON `vtbl4_u8` scanning is net slower (`0.94x–0.97x`), straight-line-only single-pass `O(N)` grouping yields only `~0–8 ms` Parent (`1.01x` baseline blowup), and a full-DAG single-pass rewrite caps at `~25–35 ms` Parent with high `has_fwd` parity risk. Remaining frontend gains are strictly dominated by cross-binary/pre-baked `.dbt` sharing (**D9**) and breaking the `128 MiB` cache / soft-TLB ceilings (**D4**, **D10**). **Closed as Pareto-negative** *(optional ~100-LOC bit-identical D5-lite cleanups remain documented above if ever worth harvesting `~15–25 ms` Parent)*.

---

## 5. Track III: Kernel, ELF, and Dynamic-Linker Co-Design

### D6. ELF `.init_array` + `.eh_frame_hdr` Pre-Compilation on Little/Mid Cores During Early Startup Window *(Closed — Probe Refuted)*

#### Why Wave 8 Succeeded Where Wave 4b Failed

Wave 8 (`809b9d41`) cut warm startup by **`-167 ms`** because `appine_dbt_prewarm_mapped` runs during the **`~200 ms` early startup window** (`~39–46 ms` of `ld-musl` `dlopen`/relocations plus `~160+ ms` of GTK3/GLib and early initialization — see D8 probe below): after `libxul.so` is `mmap`ped into host memory, **before `guest-2` enters `libxul.so`'s main execution burst**. Wave 4b failed (`-20` to `-42 ms`) because workers started *after* `guest-2` entered `libxul.so`, racing 1–2 hops ahead on the same P-core cluster (`+23 ms` L2 contention) with 45%–65% speculative CFG waste.

Even when `dbt-cache/` is empty, an ELF shared library carries an explicit, non-speculative startup schedule in its headers:

1. **`DT_INIT` and `DT_INIT_ARRAY` (`.init_array`)**: an array of function pointers that `ld-musl` calls **in deterministic sequential order (`0..N`)** the instant relocations finish. Every entry has a **100.0% architectural execution probability**.
2. **`e_entry` / `main` and `.eh_frame_hdr`**: C++ and Rust binaries ship a sorted binary-searchable `.eh_frame_hdr` FDE table giving exact `[fn_start, fn_end)` bounds for every function in `.text`.

#### Mechanism

1. When `Mm::map` maps an immutable executable segment `> 8 MiB` with no `.dbt` file on disk, parse `PT_DYNAMIC` (`DT_INIT`, `DT_INIT_ARRAY`, `DT_INIT_ARRAYSZ`) and `PT_GNU_EH_FRAME` off-BKL from the shared `FileMap` `HostRegion`.
2. Pin 2–3 background pre-compiler threads via `sched_setaffinity` to **non-foreground CPU cores** (mid/little cores on mobile big.LITTLE SoCs, or upper vCPUs on SMP hosts) to isolate Parent's L2 cache.
3. During the early pre-burst startup window (`~150–200 ms` on Firefox Parent; note that `libxul.so` `dlopen` itself completes in `~15–16 ms`, so pre-compilation targeting `.init_array` alone has only a short `~15 ms` head start before `guest-2` touches `libxul.so`, whereas GTK3/GLib init leaves ~150+ ms before `libxul.so`'s main body executes), traverse `init_array[0..N]` and `e_entry` down direct `BL` call trees (depth `<= 2`, bounded by `.eh_frame_hdr` function ranges), publishing into `templates.arena` (or prewarming the first `24–32 MiB` straight into an expanded **D4** `d->cache`).
4. Stop or yield workers as soon as `guest-2` enters `libxul.so` (`first_exec_hit`), eliminating steady-state JIT L2 contention.

#### Empirical Probe & Closure (2026-12-20)

Evaluated D6 on `develop` (`a8f91710`) with two independent measurements: (a) a live `CLOCK_MONOTONIC` timeline probe in `appine_dbt_set_immutable_sources` and `publish` during empty-`.dbt` Firefox 160.0 startup (`flushes = 0`, Parent `libxul.so` compiled `322,301` blocks), and (b) exact static AArch64 CFG/call-graph reachability and `.eh_frame_hdr` coverage censuses against real Firefox `.dbt` corpora (`ff-prof-w4b` single cold startup `209,791` `libxul.so` blocks; `ff-prof-w9d` multi-process `350,609` startup blocks) across `libxul.so`, `libgtk-3.so.0`, `libgallium-26.1.6.so`, and `libLLVM.so.22.1`:

1. **Live Empty-`.dbt` Pre-Execution Window (`libxul.so` on Firefox Parent)**:
   - `t = 10.92 ms`: `libgtk-3.so.0` (`7.00 MiB`) mapped.
   - `t = 40.64 ms`: **`libxul.so` (`102.48 MiB`) mapped**.
   - **`t = 57.24 ms` (`+16.60 ms` after map)**: **`guest-2` first executes `libxul.so`** (`DT_INIT_ARRAY[0]` at `va = 0x471b540`, `[1]` `0x728b154`, `[2]` `0x46996cc`); reaches `1,000` `libxul.so` blocks by `t = 62.46 ms` (`+21.81 ms`) and `13,465` `libxul.so` blocks by `t = 140 ms`.
   - `t = 140..320 ms` (`180 ms`): `libxul.so` pauses (`676` blocks across `180 ms`) **after** `first_exec_hit` has already fired, while Parent compiles `19,616` GTK3/GLib/other-`.so` blocks (`t = 160..220 ms`), async `glxtest` compiles `28,134` `libgallium`/`libLLVM` blocks (`t = 122..260 ms`), and Parent waits on I/O/IPC (`t = 260..320 ms`).
   - `t = 320 ms` (`+280 ms` after map): `libxul.so`'s main compilation burst starts (`5,706 -> 7,688 -> 6,053` blocks/20 ms, climbing from `14k` to `200k+` blocks).

2. **Exact Static Reachability & `.eh_frame_hdr` Census on `libxul.so`** (`102.48 MiB` `.text`, `e_entry = 0x0`, only **2** defined `.dynsym` functions [`uprofiler_get`, `XRE_GetBootstrap`], `116` `DT_INIT_ARRAY` entries, `288,851` `.eh_frame_hdr` FDEs):

| Static Seed / Traversal Policy | Reachable Blks | Hit Startup Blks (`w4b` / `w9d`) | Recall (`w4b` / `w9d`) | Block Prec (`w4b` / `w9d`) | Est. Host Code |
|---|---:|---:|---:|---:|---:|
| **D6 Spec: `DT_INIT` + `DT_INIT_ARRAY` (`uncond+BL`, `d=∞`)** | `310` | `308` / `309` | **`0.15%` / `0.09%`** | `99.4%` / `99.7%` | `0.1 MiB` |
| **D6 Spec: `DT_INIT` + `DT_INIT_ARRAY` (`full-CFG+BL`, `d=2`)** | `1,386` | `481` / `582` | **`0.23%` / `0.17%`** | `34.7%` / `42.0%` | `0.5 MiB` |
| `DT_INIT_ARRAY` + `XRE_GetBootstrap` (`full-CFG+BL`, `d=∞`) | `2,131` | `569` / `726` | **`0.27%` / `0.20%`** | `26.7%` / `34.1%` | `0.7 MiB` |
| *Oracle vtable deref*: `BootstrapImpl` vtable (`XRE_main`) `full-CFG+BL`, `d=6` | `94,473` | `10,154` (`w4b`) | `4.84%` | **`10.75%`** | `~31 MiB` |
| *Oracle vtable deref*: `BootstrapImpl` vtable (`XRE_main`) `full-CFG+BL`, `d=∞` | `911,958` | `65,808` (`w4b`) | `31.37%` | **`7.22%`** | `~296 MiB` |
| *PGO-prefix test*: `0–32 MiB` FDE entry + intra-fn `uncond`/`BL`-pad chain | `71,239` | `29,707` / `48,668` | **`14.16%` / `13.88%`** | `41.7%` / `68.3%` | `23.1 MiB` |
| *PGO-prefix test*: `0–16 MiB` / `0–32 MiB` FDE + `full-CFG` | `954k` / `1.95M` | `87.8k` / `173.0k` (`w4b`) | `41.9%` / `82.5%` | **`9.2%` / `8.9%`** | **`309` / `633 MiB`** |

3. **Other Large Libraries in Store**:
   - `libgtk-3.so.0` (`6.94 MiB` `.text`, `17,051` startup blocks): `DT_INIT_ARRAY` has **1 entry** -> `full-CFG+BL` `d=∞` hits **`4` blocks (`0.02%` recall)**; startup blocks are spread across slices `1..9` (slice 0 holds only `1.5%`).
   - `libgallium-26.1.6.so` (`34.10 MiB` `.text`, `6,527` blocks, async `glxtest`): `18` entries -> `d=2` hits `321` blocks (`4.92%`); slice 0 holds `13.7%` (slices `2..3` hold `69.3%`).
   - `libLLVM.so.22.1` (`165.56 MiB` `.text`, `17,316` blocks, async `glxtest` only): `726` entries (`llvm::cl::opt` static constructors) -> `d=2` hits `12,868` blocks (`74.3%`), *only* because `glxtest` exits right after `dlopen` without running LLVM passes, and its load overlaps Parent's GTK3/GLib init (`t = 122..220 ms`) off the critical path.

**Why D6 is closed as Pareto-negative**:
1. **No viable pre-`first_exec_hit` window**: `guest-2` enters `libxul.so` only **`16.60 ms`** after `Mm::map` (the moment `ld-musl` invokes `DT_INIT_ARRAY`), while the `180 ms` `libxul.so` pause (`t = 140..320 ms`) happens *after* `first_exec_hit` and overlaps Parent's `19.6k`-block GTK3/GLib compilation burst.
2. **`DT_INIT_ARRAY` + `.dynsym` coverage is negligible (`< 0.3%`)**: `libxul.so`'s 116 static constructors total only `310–2,119` blocks (`< 1 ms` of compile work), `libgtk-3.so` has `4` blocks (`0.02%`), and `XRE_GetBootstrap` dispatches `XRE_main` through a C++ vtable (`BLR`).
3. **Static CFG / PGO-prefix heuristics hit the precision-vs-bloat wall**: Even dereferencing `BootstrapImpl`'s vtable (`7.2%–10.8%` block precision) or scanning Mozilla's PGO-ordered `0–32 MiB` `.text` prefix (which packs `89.0%` of `libxul.so` startup blocks, unlike non-PGO `libgtk-3`/`libgallium`) either caps at `14.2%` recall via FDE entry + `uncond` chains (`~35–50 ms` gross before L2 contention and `SnapshotMmu` overhead) or collapses to **`8.9%–9.2%` precision** (`309–633 MiB` host code, overflowing both the `256 MiB` cache and `512 MiB` template arena) under `full-CFG` because Tier 1 forward-branch folding and leaf-`BL` inlining merge interior basic blocks and static CFG cannot distinguish hot startup paths from cold arms. **Closed as Pareto-negative.**

---

### D7. Closing Android's Perpetual Day-1 Cold-Start Trap via Quiescent Live Persistence and `MAP_PRIVATE` Hot-Swap *(Implemented)*

#### Source-Verified Production Trap

Inspection of the persistence and Android memory-trim lifecycle reveals a critical real-device failure mode:

1. `DbtDiskCache::enqueue_persist` runs **only inside `Drop for Mm`** (`core/kernel/src/mm.rs`, lines `8749–8757`), meaning a running long-lived GUI app or daemon writes **zero `.dbt` files to disk** until the process exits without a signal kill.
2. When the user switches away from Appine or turns off the screen on Android, `TerminalService.trimWhenHidden` (`android/app/src/main/java/io/github/mthli/appine/TerminalService.kt`, line `557`) invokes `Machine::trim_memory()` (`core/kernel/src/machine.rs`, line `748`) -> `appine_engine::trim_dbt_pool()` -> `dbt_template_trim()` (`core/engine/src/c/dbt_cache.c`, line `2168`). Memory pressure inside `oom::check()` (`core/kernel/src/oom.rs`, line `240`) calls the exact same `trim_dbt_pool()`.
3. `dbt_template_trim()` resets `templates.arena` via `MADV_DONTNEED` **while Firefox's `Mm` is still alive**.
4. Because `d->cache` holds linked/patched machine code rather than clean relocatable templates, `export_source_stream` (`core/engine/src/c/dbt_disk.c`, line `1392`) opens with:
   ```c
   if (dbt_templates_empty())
       return APPINE_OK;
   ```
   Even if the user later returns and quits Firefox through the UI, **`export_source_stream` exports 0 bytes**. Worse, if Android's Low Memory Killer (`SIGKILL`) reclaims the backgrounded service, `Drop for Mm` never runs at all. On a physical phone, heavy apps can stay trapped in **perpetual Day-1 cold startups**.

#### Mechanism (Two Wins in One Change)

1. **Quiescent & Pre-Trim Live Export**:
   - Trigger background live `.dbt` export for eligible live `Mm`s in two places: (a) **before** `Machine::trim_memory()` calls `trim_dbt_pool()`, and (b) on a settling timer **3–5 seconds after cold startup settles** (when new block translation rate drops below `< 500 blocks/s` and `space.source_persist_counts` exceeds the standalone/delta threshold).
   - `export_source_stream` already holds `d->lock` only for short intervals and streams single template shards without mutating `DbtSpace`.
2. **Live `RssAnon -> RssFile` Hot-Swap**:
   - Right after `flush_pending()` publishes `<hash>.dbt` via atomic `renameat` into `dbt-cache/`, `mmap(PROT_READ, MAP_PRIVATE)` the fresh `.dbt` file into `templates.mapped[]` (`import_dbt_mapped_templates`), mark exported live blocks `from_disk = 1`, and **`MADV_DONTNEED` `templates.arena` at once**!
   - On a cold Firefox launch, this converts **`~150–180 MiB` of unswappable `RssAnon`** in `templates.arena` into OS-pageable file-backed `RssFile` within seconds of window map, slashes Android LMK kill probability, and guarantees Launch #2 is 100% warm even after `SIGKILL`.

#### Implementation Status

Implemented across `engine/dbt-cache`, `kernel/dbt-cache`, `kernel/mmu`, `kernel/process`, and `kernel/time`:

- **Engine primitives (`core/engine`)**:
  - `appine_dbt_trim_anon_templates()` / `trim_anon_templates()` reclaims `templates.arena`, `buckets`, and `bucket_tags` via `MADV_DONTNEED` while leaving `templates.mapped[]` and `dbt_template_generation()` intact.
  - Per-shard 64 B-aligned monotonic `stores` counters exposed via `appine_dbt_template_stats()` / `dbt_template_stats() -> (anon_bytes, stores)` report live anonymous template occupancy and creation rate without hot-path contention.
  - `appine_dbt_mark_source_from_disk()` / `DbtSpace::mark_source_from_disk()` retains the active `mapped_template_image` and marks only exact matching live tag-0 blocks (including promoted trace heads) and `flushed_items` as `from_disk = 1` / `FLUSHED_FLAG_FROM_DISK`, leaving concurrently compiled blocks unmarked for subsequent delta merges.
- **Pre-trim & quiescent live persistence (`core/kernel`)**:
  - `Machine::trim_memory()` snapshots live `DbtSpace`s via `Mm::live_disk_persist_snapshot` (holding only `Weak<DbtSpace>`) under BKL and synchronously runs `DbtDiskCache::persist_live_spaces_for_trim` off-BKL (serializing behind any in-flight quiescent drain via `writer`) before calling `trim_dbt_pool()`.
  - `machine::timers` polls `dbt_cache::check_quiescent` (`QuiescentTracker` on `Kernel`): once `>= 256` (`GROWTH_BLOCKS`) new anonymous templates accumulate and the global store rate stays `< 500 blocks/s` for `4 s` (`QUIESCENT_SETTLE_DURATION`, ticking even while guest threads sleep), spawns a single `"appine-dbt-persist"` worker tracked in `bg_loads` (capturing `CacheHandle`, never `Arc<DbtDiskCache>`), then stops via `stop_checks` once settled/idle.
  - `flush_pending_with_options` opens and `mmap`s newly published `> 16 MiB` (`PREWARM_MAX_IMAGE_BYTES`) images while holding `flock`, imports them zero-copy into `templates.mapped[]` and `ImportedTemplates::Ready` outside `flock`, updates live `Attempt` records, calls `mark_source_from_disk`, and invokes `trim_anon_templates()` when either a large image was hot-swapped or `templates.arena >= 4 MiB` and `< 512` new anonymous templates arrived during the flush.
- **Verification & Physical Android Device Measurement (Samsung Galaxy S23 `SM-S9110`, Android 16 / API 36, 4 KiB pages, 7.1 GiB RAM, `io.github.mthli.appine.debug` + Firefox 160.0)**:
  - Covered by `disk::trim_anon_templates_stats_and_mark_source_from_disk` in `core/engine/tests/dbt/disk.rs` and 6 unit/integration tests in `core/kernel/src/dbt_cache.rs` (including live `Machine::trim_memory` + `SIGKILL`, automatic quiescent timer persistence + `SIGKILL`, `MAP_PRIVATE` hot-swap + `RssAnon` reclaim + delta merge, small-image handling, concurrent burst protection, and multi-space largest-first streaming with sibling `from_disk` marking).
  - **S23 live quiescent hot-swap + `SIGKILL` survival**: On empty `.dbt` cold startup (`window=3,951 ms / ready=4,792 ms`), keeping Firefox alive without exiting triggered `appine-dbt-persist` once post-load activity settled, persisting `41–46` `.dbt` files (`203–205 MiB`, `libxul.so.dbt = 155–159 MiB`) and hot-swapping `libxul.so.dbt` into `RssFile`: `templates.arena` (`512 MiB` VMA) plunged **`-252 to -256 MiB`** (`284.5 -> 28.2 MiB` / `268.8 -> 16.8 MiB`), total **`RssAnon` dropped `-291 to -294 MiB`** (`980.9 -> 686.8 MiB` / `989.1 -> 698.1 MiB`), and total **`VmRSS` dropped `-135 MiB`** (`1,538.1 -> 1,403.1 MiB`). After abrupt `Process.killProcess(myPid())` (`SIGKILL`, `Mm::drop` never ran), Launch #2 hit the persisted cache: **`window` `3,951 -> 2,867 ms` (`-1,084 ms` / `-27.4%`)**, **`ready` `4,792 -> 3,526 ms` (`-1,266 ms` / `-26.4%`)**, `T+00s RssAnon` `601.9 -> 430.1 MiB` (`-171.8 MiB`), `T+05s RssAnon` `1,056.1 -> 809.0 MiB` (`-247.1 MiB`), and warm `Native.trimMemory()` completed in `30 ms` (`VmRSS 1,496.3 -> 1,263.3 MiB`, `-233.0 MiB`).
  - **S23 live-export peak fix (`mmap`/`mremap` disk buffers + 1-source-at-a-time streaming)**: Initial S23 measurement exposed a **`+361.6 MiB` transient `[anon:libc_malloc]` spike** (`115.2 -> 476.8 MiB`, `peakVmRSS = 1,930.5 MiB`) during quiescent export and `+40.9 MiB` `VmSwap` thrash during immediate `T+00s` `Native.trimMemory()` (`713 ms`), caused by `persist_live_spaces` buffering all live spaces' `.dbt` exports in `pending.items` simultaneously and `export_source_stream` doubling via `realloc(128M -> 256M)` in Android Scudo. Switching `dbt_disk.c` export/merge buffers to Linux anonymous `mmap`/`mremap(MREMAP_MAYMOVE)` (`+16 MiB` steps, tail `munmap`, `appine_dbt_buf_free(buf, len)`) and streaming `persist_live_spaces` largest-space-first one source at a time under `writer` eliminated the Scudo spike (**`476.8 -> 107.5 MiB`**, `0.0 MiB` spike), cut quiescent 50 ms `peakVmRSS` by **`-228.1 MiB`** (`1,930.5 -> 1,702.4 MiB`, exact 1x `libxul.so.dbt` size), sped up immediate `T+00s` pre-trim `Native.trimMemory()` **`713 -> 556 ms` (`-22.0%`)** while persisting `46` files (`171.1 MiB`, `libxul = 122.9 MiB`), dropped `POST_TRIM VmRSS` **`1,103.2 -> 947.9 MiB` (`-155.3 MiB`)** and `RssAnon` **`626.3 -> 461.0 MiB` (`-165.3 MiB`)**, and reduced trim `VmSwap` growth from **`+40.9 MiB` to `0.0 MiB`**.

---

### D8. Dynamic-Linker (`ld-musl` / `ld-linux`) Intrinsic Acceleration *(D8-a Closed)*, Post-RELRO Snapshots *(D8-b Deprioritized)*, and CoW Guest Zygotes *(D8-c Deferred)*

#### Bottleneck *(Corrected by 2026-12-19 Empirical Probe)*

Earlier analysis of symbol-less `warm_nomap.data` (`docs/firefox-gui-perf.md`, #10) attributed the `~265 ms` interval between `libxul.so` mapping and its main execution burst to guest `ld-musl` relocations. Direct `LD_PRELOAD` `dlopen()` instrumentation and `perf.map` symbol resolution on Firefox 160.0 (below) refuted that attribution: **all 90 shared-library `dlopen()`s on Firefox Parent up through `libxul.so` take only `38.9–42.4 ms` wall time on warm `.dbt` (`45.7 ms` on empty `.dbt`) vs. `14.0–14.3 ms` native**, of which only **`~19–22 ms`** is `ld-musl` `dynlink.c` JIT execution. The remaining `~160+ ms` of the early startup window is **GTK3 / GLib initialization** and early `libxul.so` startup.

Because Appine assigns deterministic virtual addresses (`ET_DYN_BASE = 0x5555_5555_0000` in `core/kernel/src/loader.rs` and deterministic top-down `find_free` in `core/kernel/src/mm.rs`), every launch of the same binary still maps all `DT_NEEDED` libraries at identical 48-bit virtual addresses and computes byte-for-byte identical `.got` and `.data.rel.ro` pages — but the dynamic-linker-only savings ceiling is an order of magnitude smaller than initially estimated.

#### Three Escalating Levers

1. **D8-a: Paravirtualized `DbtMemop` Relocation & Hash-Lookup Intrinsics** *(Closed — Probe Refuted)*:
   - `loader.rs` (`BundledLibc`) verifies bundled `ld-musl` by SHA-256 and intercepts public `.dynsym` `memcpy`/`strcmp` entry PCs via `DbtMemop`.
   - Extending this to `ld-musl` relocation/lookup loops (`do_relr`, `do_relocs`, `find_sym`, `gnu_lookup`) fails both on payoff (`~15–20 ms` Parent ceiling) and on ABI stability (all four are stripped `static` internals with private `struct dso` offsets). See probe results below.
2. **D8-b: Post-`RELRO` Data-Page Snapshot Cache** *(Deprioritized — Narrowed Ceiling)*:
   - When `ld-musl` seals `.data.rel.ro` via `mprotect(addr, len, PROT_READ)` (`GNU_RELRO`), fingerprint the ordered `(dev, ino, ctime_ns, mtime_ns, base_va)` tuple of all loaded ELF images and map a persisted page-diff image `MAP_PRIVATE`.
   - With total Parent `dlopen` cost measured at `~39–42 ms` (`~25–28 ms` above native), net payoff after snapshot validation/mapping overhead is capped at **`~15–25 ms`** while introducing complex TLS and `struct dso` graph consistency hazards.
3. **D8-c: Opt-In CoW Guest Zygote** *(Deferred — Product-Level Lever)*:
   - Appine's `Mm::fork` (`core/kernel/src/mm.rs`) clones a 100 MiB dirty address space in **`2.3 ms`** via lazy extent lending (`kernel/cow`) while sharing `CodeGroup` `DbtSpace` translations (`kernel/mmu`).
   - Unlike D8-a/D8-b, a Zygote skips **full runtime/toolkit initialization** (Python interpreter, Node V8, GTK3/GLib, `libxul` init), not just `ld-musl`, so it retains its `< 20 ms` opt-in spawn speedup.

#### Empirical Probe & D8-a Closure (2026-12-19)

Measured on Colima ARM64 Linux VM-local ext4 using the SHA-256-verified Alpine 3.24.3 `ld-musl-aarch64.so.1` (`723,480 B`, matching `BUNDLED_LIBC_SHA256`) and Firefox 160.0 (`90` executable mappings loaded through `libxul.so`):

1. **ELF relocation inventory across all 267 store `.so` binaries**: Alpine 3.24 enables `-z pack-relative-relocs` (`DT_RELR`). `libxul.so` (`151.5 MiB`, `5.4 MiB` `.data.rel.ro`) has **`0`** `.rela.dyn` `R_AARCH64_RELATIVE` entries, **`460,069`** expanded `DT_RELR` relative relocations (`11,934` qwords), and **`3,296`** symbol relocations (`3,022` `JUMP_SLOT`, `106` `GLOB_DAT`, `72` `ABS64`, `96` `TLSDESC`). `libLLVM.so.22.1` (`176.0 MiB`, loaded only by the async `glxtest` helper) has `25,444` symbol relocations and `162,979` `DT_RELR` relocations.
2. **Direct `LD_PRELOAD` `dlopen()` wall-clock comparison on real `/usr/lib/firefox/firefox`**:

| `dlopen()` Stage (Firefox Parent) | Native ARM64 Alpine (warm) | Appine Tier 1 (warm `.dbt`) | Appine Tier 1 (empty `.dbt`) | Excess vs. Native |
|---|---:|---:|---:|---:|
| `libmozsandbox` + `gkcodecs` + `lgpllibs` + `sqlite3` + `wayland` | 0.41 ms | 2.47 ms | 2.10 ms | +2.06 ms |
| `dlopen(libmozgtk.so)` (GTK3, GDK, GLib, Pango, Cairo, X11, etc.) | 5.07–5.31 ms | 21.44–24.19 ms | 27.17 ms | +16.4–18.9 ms |
| `dlopen(libxul.so)` (460,069 `DT_RELR` + 3,296 `RELA`) | 8.50–8.52 ms | 14.83–15.12 ms | 16.15 ms | +6.3–6.6 ms |
| **Total Parent `dlopen` through `libxul.so`** | **14.0–14.3 ms** | **38.9–42.4 ms** | **45.7 ms** | **+25–28 ms** |

3. **`perf` + `ld-musl` disassembly attribution** (`dlopen` trace up through `libxul.so` + full Wayland startup `prof-w7-head-out/warm_map.data` resolved via `warm_map.perf.map`, `ld-musl` base `0x7fffbf73d000`):
   - During Parent `dlopen` (`41` `guest-2` samples ≈ `41 ms`): pure `ld-musl` JIT execution is only **`22` samples (`~22 ms`)** — `gnu_lookup` (`0x6a05c` bloom/bucket + `0x6a0d0` chain + `0x6a11c` inlined byte-by-byte `strcmp`) = **`11 ms`**, `find_sym` (`0x6a700`/`0x6a7e4` `dso->syms_next` walk + `0x6a72c` `gnu_hash`) = **`6 ms`**, `do_relr` (`0x6b8ac` applying all `460,069` `DT_RELR` entries) = **`2 ms`**, `do_relocs` (`0x6a840`) / other `dynlink.c` = **`3 ms`**. The other **`~18 ms`** is host/kernel `open`/`mmap`/`mprotect`/CoW faults and cold DBT setup.
   - Across the entire Firefox Wayland startup (`warm_map.data`, `2,512` total samples): `ld-musl` `dynlink.c` (`0x69c00..0x6e208`) totals **`74` samples** across all threads combined — **`19 ms` (`1.3%`) on Parent `guest-2`** (`1,415` samples), `27 ms` on async `glxtest` (`guest-11`, loading `libgallium`/`libLLVM`), `20 ms` on `forkserver` (`guest-91`), `4 ms` on `RDD` (`guest-219`), and `0 ms` on `file:// Content` (`guest-212`). During `t = 135..350 ms`, `guest-2` was executing **GTK3 (`0x7fff9de00000`) / GLib (`0x7fff9e6ab000`) initialization** (`103` samples in `0..350 ms`, `213` total) and early `libxul.so` startup (`37` samples), not `ld-musl`.
4. **Why D8-a is closed as Pareto-negative**:
   - Tier 1 already runs `do_relr` across `460,069` entries in **`~2–3 ms`**, and `R_AARCH64_RELATIVE` in `.rela.dyn` is `0`.
   - The real `ld-musl` CPU (`~16–17 ms` on Parent) is `find_sym` + `gnu_lookup`. All four dynlink routines (`0x6a05c`, `0x6a700`, `0x6a840`, `0x6b8ac`) are stripped `static` internal functions absent from `.dynsym`/`.symtab`; intercepting them would require hardcoding raw byte offsets and mirroring musl's private `struct dso` layout and compiler register allocation for at most **`~15–20 ms`** on Parent (`~1.2%` of warm startup, and `~1–3 ms` on smaller binaries like `python3`/`gcc`/`git`). **Closed as Pareto-negative.**
   - *(Incidental D9 confirmation: inspecting `/ltp/ff-prof-w8/store/dbt-cache` showed one `0xee000`-byte shared library already duplicated **7 times** [`~10 MiB`] at 7 distinct VAs `0x7fff8360b000..0x7fff8520b000`.)*

---

## 6. Track IV: Eliminating Cold Start & Hardware-Boundary Moonshots

### D9. System-Wide Canonical `.so` Virtual-Address Slots *(D9-a Implemented)* & `NT_GNU_BUILD_ID` Portable Pre-Baked `.dbt.zst` *(D9-b Deferred)*

#### Source-Verified Fragmentation Bugs in `.dbt` Addressing

Today, two design choices in `core/kernel/src/dbt_cache.rs` and `core/engine/build.rs` prevent `.dbt` reuse across different programs, container resets, engine patches, and devices:

1. **Per-Process `start` VA Fragmentation**: `DiskSource::name` (`dbt_cache.rs`, lines `129–151`) hashes `(dev, ino, offset, start, len, ctime_ns, mtime_ns, size, regs)`, and Tier 1 bakes absolute 48-bit guest VAs into `ADR`/`ADRP` constants, exit stubs, shadow-RS pushes, and `dbt_emit_tlb_check_known_reg` slot offsets. When `git`, `curl`, `python3`, `node`, and `firefox` load `libc.musl-aarch64.so.1`, `libcrypto.so.3`, `libstdc++.so.6`, or `libz.so.1`, preceding libraries have different sizes, so top-down `find_free` places the same `.so` at **different `start` VAs in every program**. Cross-program `.dbt` and `templates.arena` reuse drops to **0%**, and late-`dlopen` order differences trigger `CodeGroup` range conflicts.
2. **Inode/Timestamp & Whole-Engine Fingerprint Fragility**:
   - Re-importing a rootfs, restoring a backup, or reinstalling an identical Alpine `.apk` package assigns new `(ino, ctime_ns, mtime_ns)` values, invalidating every `.dbt` file for identical ELF binaries.
   - `build_fingerprint` (`core/engine/build.rs`, lines `48–66`) hashes raw source text of all 16 C files (including comments in `interp.c` or `guard.c`), and `appine_dbt_cache_fingerprint` (`dbt_disk.c`, lines `208–238`) hashes exact host `hwcap`/`hwcap2`/`fpcr_write_mask`, preventing portable `.dbt` distribution.

#### Mechanism

```text
47-Bit NaN-Box-Safe Guest User Address Space (STACK_TOP = 1 << 47 = 128 TiB):

  0x0000_0000_8000     0x5555_5555_0000      0x6000_0000_0000          0x7e00_0000_0000   0x8000_0000_0000
  +--------------------+---------------------+-------------------------+------------------+
  | ET_EXEC / low mmap | PIE exe + brk heap  | 30 TiB Canonical Shared | Top-down anon    |
  |                    |                     | Library Slot Window     | mmap & main stack|
  |                    |                     | (2 MiB Build-ID slots)  |                  |
  +--------------------+---------------------+-------------------------+------------------+
```

1. **Deterministic Canonical `.so` Placement in `Mm::map` (Zero Codegen Changes)**:
   - Between `0x6000_0000_0000` (`96 TiB`) and `0x7e00_0000_0000` (`126 TiB`) lies **`30 TiB` (`15,728,640` 2 MiB superpage slots)** below `STACK_TOP = 1 << 47`, preserving 47-bit pointer tagging for SpiderMonkey, LuaJIT GC64, and JavaScriptCore.
   - Dynamic linkers map every `.so` by first calling `mmap(NULL, total_span, prot, MAP_PRIVATE, fd, 0)` before `MAP_FIXED`-carving sub-segments. When `Mm::map` sees `addr == 0 && offset == 0` on a regular ELF file containing an executable `PT_LOAD`, hash the file's **20-byte `NT_GNU_BUILD_ID`** (sitting in the first 4 KiB page's `PT_NOTE` header, which `loader.rs` already reads for `NT_GO_BUILDID`; fallback to `(size, header_xxh64)` for stripped Build-ID-less ELFs) to pick a deterministic 2 MiB-aligned slot `base` in `[0x6000_0000_0000, 0x7e00_0000_0000)`. If `[base, base + len)` is vacant (`range_fits`), place it there; on rare collision, probe sequential slots or fall back to `find_free`.
   - **Result**: Every shared library in the distribution lands at the **exact same 48-bit virtual address in every process on every machine**, requiring **zero position-independent codegen changes** while enabling **100% cross-binary `.dbt` and `templates.arena` sharing** and eliminating late-`dlopen` `CodeGroup` VA collisions.
2. **Build-ID Keying & Portable Pre-Baked `.dbt.zst` Bundles**:
   - Key `DiskSource::name` by `(gnu_build_id, file_offset, start, len, regs)` whenever `NT_GNU_BUILD_ID` is present (retaining live VMA `Vma::invalidate_file_version` checks on truncation/write).
   - Scope `APPINE_DBT_BUILD_FP` to Tier 1 codegen/ABI headers (`dbt*.c`, `emit.h`, `struct appine_cpu` layout) and quantize `hwcap` into 3 canonical feature profiles (`v8.0-base`, `v8.2-dotprod-fp16`, `v8.5-flagm2-lrcpc2`) so `.dbt` images generated for a profile run without modification on any superset ARM64 SoC.
   - Because emitted soft-TLB sequences (`ubfx + add + ldp + eon + cbnz`) repeat across every block, Zstd compresses `.dbt` images by **`3.5–5x`** (`193.6 MiB` `libxul.so.dbt` -> **`54.1 MiB`** at `zstd -9`, decompressing in **`200 ms` / `966 MiB/s`** on ARM64; `libgtk` `5.5 MiB -> 1.14 MiB` `4.85x`). Shipping pre-baked `.dbt.zst` sidecars alongside rootfs images or popular packages turns Day-1 first launch into an instant **warm-`.dbt` launch (`-545 ms` on VM, `-2 to -3 s` on mobile)**.

#### D9-a Implementation & Empirical Survey (2026-12-19)

Implemented **D9-a** (canonical `.so` and `PT_INTERP` virtual-address placement) across `core/kernel/src/loader.rs` and `core/kernel/src/mm.rs`:

- **Pre-implementation Alpine ELF & `dbt-cache` survey**:
  - Across **627** AArch64 `ET_DYN` shared libraries / dynamic linkers (`264` in `ff-prof-w8`, `363` in `difftest`), **`100.0%` (`627/627`)** carry a 20-byte `NT_GNU_BUILD_ID` completely inside the first 4 KiB page (`max bid_end = 752 B`), and `100.0%` have `load0.p_offset == 0` and `lo == 0`.
  - **`15` libraries in `ff-prof-w8` (including `145.3 MiB` `libxul.so` and all Firefox-built `.so`s)** are linked with `-z separate-code` (`PT_LOAD[0]` is `PF_R`-only), so `ld-musl` maps their full span via `mmap(NULL, span, PROT_READ, MAP_PRIVATE, fd, 0)` **without `PROT_EXEC`**.
  - Before D9-a, `/ltp/ff-prof-w8/store/dbt-cache` contained **`80` files (`273.36 MiB`)** for only `40` unique libraries: **`40` files (`50%`, `27.50 MiB`, `70,322` blocks)** were VA-mismatch duplicates (`libsoftokn3.so` x22, `libfreeblpriv3.so` x9, `libgobject` x4, `libexpat` x3, `libglib`/`libcairo`/`libfreetype`/`libfontconfig`/`libharfbuzz`/`libnss3` x2), and `node` vs. `python3` shared `0%` of `.so` VAs (`libcrypto`, `libssl`, `libsqlite3`, `libz`).
- **Implemented mechanism (`kernel/exec`, `kernel/mm`)**:
  - `loader::canonical_library_key` parses AArch64 executable `ET_DYN` headers via a single 4 KiB `pread` fast path (cached in a 1024-entry `(dev, ino, ctime, mtime, size)` map) and hashes `NT_GNU_BUILD_ID` (fallback: `(file_size, header_prefix)`) through FNV-1a + SplitMix64.
  - `Mm::find_canonical_free` maps `(key, len)` onto deterministic 2 MiB-aligned slots inside `[0x6000_0000_0000, 0x7e00_0000_0000)` (`30 TiB`, 47-bit-safe) using fixed-window slot counts so varying `RLIMIT_STACK` leaves canonical VAs unchanged, probing up to 16 non-overlapping slots on collision and falling back to `Mm::find_free` when `mmap_top` or occupancy blocks the window.
  - `Mm::map` applies canonical placement for unhinted `MAP_PRIVATE` offset-0 `PROT_READ` mappings of regular non-ephemeral/non-FUSE/non-tmpfs files whose `len == elf_span` (handling both `PF_R|PF_X` and `-z separate-code` `PF_R`-only `PT_LOAD[0]`); `loader::map_programs` applies the same placement to `ET_DYN` `PT_INTERP` (`ld-musl`, `ld-linux`) whenever `addr >= lo`.
- **Verification & measured results**:
  - **Unit & integration tests**: Added `gnu_build_id_extracts_note_and_rejects_malformed`, `interpreter_places_at_canonical_slot_across_stack_limits` (`loader.rs`), and `canonical_shared_library_placement_and_collision_fallback` (`mm.rs`), updated `rlimit_stack_at_execve_sets_the_stack_and_layout` (`hosts/cli/tests/rootfs.rs`); full workspace tests and `cargo clippy --workspace --all-targets -- -D warnings` pass.
  - **Cross-app sharing (`node` -> `python3`)**: `libcrypto.so.3` (`0x69b2ee200000`), `ld-musl-aarch64.so.1` (`0x6c8d99400000`), `libz.so.1.3.2` (`0x70fde1400000`), `libsqlite3.so.3.53.4` (`0x72cb93a00000`), and `libssl.so.3` (`0x742b2e600000`) all landed at bit-identical VAs across `node`, `python3`, and `ulimit -s 4096`. Warming `dbt-cache` with `node` cut first-ever `python3` cold translations from `28,656` to **`22,399` blocks (`-21.8%`)** and `exits_chain` from `20,706` to `17,098` (`-17.4%`) with **`0` duplicate `.dbt` files**.
  - **Firefox 160.0 (`ff-bench`, cold + 3 warm/interactive runs)**: **`36/36` (`100%`)** of shared libraries and `ld-musl` landed in `[0x6000_0000_0000, 0x7e00_0000_0000)` (the only `4` non-canonical `.dbt` files were PIE executables at `ET_DYN_BASE`), eliminating **all `40` duplicate `.dbt` files (`80 -> 40` files, `dup_groups = 0`, `extra_files = 0`)** with cold `window=1,475.4 ms / ready=1,833.5 ms` (`flushes=0`) and warm `window=993.3 ms / ready=1,214.4 ms` (`SCROLL 60.2 fps, j33=0`).
- **Design constraints discovered for D9-b (Portable `.dbt.zst`, deferred)**:
  1. **Anti-spoofing**: `template_fetch_mapped` and `stage_mapped_from_image` skip `memcmp` on `immutable_source_matches`, and `/usr/lib/debug/lib/ld-musl-aarch64.so.1.debug` shares `ld-musl`'s `NT_GNU_BUILD_ID` at a different size. Runtime `DbtSource.id` must keep local `(dev, ino, offset, ctime^mtime, size)` (or a verified `.text` content digest cached per inode version), never raw untrusted header `NT_GNU_BUILD_ID`.
  2. **Cross-SoC portability traps**: `GUEST_MIDR` is already constant (`0x000f0000`), but `dbt_translate.c` folds `MRS ID_AA64*_EL1` constants and bakes `fpcr_write_mask()` (`FPHP` bit 19); portable builds must fall back `MRS ID_AA64*` to `R_INTERP` and align profiles on `FPHP`. Also `dbt_tier0_probe` depends on `interp.c`/`atomic.c`/`simd.c`/`features.c`, so only `guard.c`/`mmu.c`/`cpu.c`/`native.c` are truly outside Tier 1 codegen.
  3. **Compression**: Plain `zstd -9` (`54.09 MiB`, `3.58x` on `193.6 MiB` `libxul.dbt`; `200 ms` decompress) beats 64 KiB dictionary-trained `zstd -9` (`54.39 MiB`), so no dictionary is needed; full deduplicated Firefox `.dbt` (`245.86 MiB`, `94.3%` startup-tagged) compresses to `~68–72 MiB`.

---

### D10. 32 GiB Hardware-Sandboxed Direct Arena Inside the 39-Bit Host Address Space (Zero-Soft-TLB Mode) *(Deferred)*

#### Breaking the Software-MMU Axiom

Even at peak optimization, Appine's software MMU imposes three coupled costs on cold startup and steady-state execution:
- **`106 ms`** in `dbt_plan_group` planning coalesced soft-TLB checks;
- **`5.29x` code size expansion** (`16.5` guest words -> `87.1` host words), quadrupling `copy_and_reloc` bandwidth, `ic ivau` line broadcasts, and host L1-I cache misses while capping capacity at ~300k–450k blocks per 128 MiB cache;
- **`~20%–32%` steady-state JIT execution overhead** (`19.6%` inline soft-TLB probes in Firefox SWGL `Renderer`, `32%` in `gcc`, `56%` in `python`).

Appine uses a software MMU because multiple emulated guest processes coexist inside a single unprivileged Android app process (no KVM, no `ptrace`/seccomp child processes under SELinux) within Android's **`39-bit` (`512 GiB`) host virtual address space** (Round 199). Yet nothing forbids giving **one primary heavy guest address space** (or 1–4 slots of `32 GiB` each = `128 GiB` out of `512 GiB` host VA) a **direct hardware-MMU-backed sandbox window**!

#### Mechanism

```text
Android 39-Bit (512 GiB) Host Virtual Address Space:

  0x00_0000_0000                      0x40_0000_0000                  0x48_0000_0000      0x7f_ffff_ffff
  +-----------------------------------+-------------------------------+-------------------+
  | Host ART, Bionic, Appine Kernel,  | 32 GiB Hardware Direct Arena  | Guard + Remaining |
  | FileMaps, W^X Caches (256 GiB)    | [H_BASE, H_BASE + 32 GiB)     | Host Mappings     |
  |                                   | 1:1 MAP_FIXED mirror of guest |                   |
  +-----------------------------------+-------------------------------+-------------------+
```

1. **Contiguous `32 GiB` (`2^35`) Host `PROT_NONE` Reservation**:
   - Reserve `[H_BASE, H_BASE + 32 GiB)` (+ trailing `64 KiB` `PROT_NONE` overrun guard) via `mmap(PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE)` (`0 B` physical RAM).
   - For an eligible guest process (`STACK_TOP_DIRECT = 32 GiB`, sufficient for Firefox/SpiderMonkey, GCC/Clang, Python, Go, and OpenJDK with 32 GiB compressed OOPs), mirror every active guest VMA `[gva, gva + len)` into `[H_BASE + gva, H_BASE + gva + len)` via host `mmap(MAP_FIXED)` / `mprotect` backed by the existing `HostRegion` `memfd` / store fd.
2. **NZCV-Free Hardware-TLB Memory Lowering**:
   - Align `H_BASE` to `64 GiB` (e.g., `H_BASE = 0x40_0000_0000`, a single bit at bit 38) or pin `H_BASE` in a reserved register.
   - Rejecting out-of-range guest VAs (`>= 32 GiB` or kernel-half `bit 55 == 1`) without modulo-wrapping into `[0, 32 GiB)`, stripping ARM64 TBI0 top-byte tags (`bits 63:56` when `bit 55 == 0`), and loading through the hardware MMU takes **4 NZCV-free ALU/branch ops + 1 native `ldr`/`str`** (and **1 instruction** `[SP_HOST, #imm]` for pre-validated stack accesses where `SP_HOST` is offset by `H_BASE`):
     ```asm
     ubfx  T0, Xn, #35, #21            // check bits 55:35 == 0 (ignores TBI0 bits 63:56; catches bit 55 == 1)
     cbnz  T0, block_oob_fault         // NZCV-free; 1 shared trampoline word per block, 100% not-taken
     and   T0, Xn, #0x7ffffffff        // strip TBI0 top byte (omit when TBI0 is known clear)
     orr   T0, T0, #0x4000000000       // add 64 GiB-aligned H_BASE (1-cycle logical imm)
     ldr   Xd, [T0, #imm]              // hardware MMU + hardware L1-D TLB (64 KiB guard catches #imm overrun)
     ```
   - **Cascading cold-start elimination**:
     - `dbt_plan_group` (`106 ms`) -> **`0 ms`** (bypassed).
     - `STUB_REFILL` emission and `d->refill` routines -> **`0 words`**.
     - Code expansion drops from **`5.29x` to `~1.35x`**, cutting W^X bytes written and `ic ivau` cache lines by **~74%** and quadrupling effective `d->cache` block capacity.
3. **Precise Guest Fault Recovery Under `guard.c` (`libsigchain`-Safe)**:
   - Demand-paging, CoW write breaks (`PROT_READ` -> CoW copy -> `PROT_READ | PROT_WRITE`), and guest `SIGSEGV` faults trap into `guard.c`'s existing `SIGSEGV`/`SIGBUS` handler (verified compatible with Android ART's `libsigchain` in Round 21).
   - Because `DbtRegs` maps non-stolen guest GPRs 1:1 to host `ucontext_t::uc_mcontext.regs[]` and `T0` holds the computed address before any base-register writeback (`ldr x0, [x0, #8]!` writes back `x0` *after* the load from `[T0]`), **every faulting load/store is 100% restartable and fault-precise**: a compact PC table maps faulting host `pc` to `(guest_pc, access_kind)`, `dbt_run` exits with `APPINE_EXIT_FAULT` (`fault_addr = si_addr - H_BASE`), `kernel/mm` runs `fault_in` + updates `[H_BASE + page, ...)` via `mmap`/`mprotect`, and execution resumes at `guest_pc`.

#### Constraints and Fallback Boundaries

- **16 KiB Host Page Android Devices**: On 16 KiB-page Android 15+ kernels (`hal::page_size() == 16384`), 4 KiB-granularity guest mappings whose adjacent 4 KiB sub-pages have incompatible permissions (`PROT_READ | PROT_EXEC` next to `PROT_READ | PROT_WRITE` inside the same 16 KiB frame) cannot map 1:1 with distinct hardware protections. Processes on 16 KiB hosts (or processes enabling `nwatch != 0` watchpoints, `fork`ing without `exec`, or reserving `> 32 GiB` virtual cages like Chromium's 4.8 TB V8/PartitionAlloc reservation) fall back to the existing soft-TLB Tier 1 engine.
- **Signal Frequency During Cold Demand Paging**: Host `SIGSEGV` delivery costs ~3–6 us per trap, so eager 2 MiB/16 MiB VMA mirroring (`fill_eager` / `FILE_FAULT_SPAN = 16 MiB` host `mmap` windows) is essential to keep cold demand-fault counts in the dozens rather than thousands.

---

## 7. Prioritized Exploration Roadmap

Grouping the ten directions by **engineering leverage vs. blast radius** yields four staged validation waves:

| Stage | Recommended Pairings | Target Payoff | Falsifiable First Probe (< 1 Day Each) |
|---|---|---|---|
| **Stage 1: Low-Risk Production & Both-Regime Wins** | **D7** *(done)* + **D3** *(closed by probe)* + **D4-a** *(done: center-anchored `256 MiB` cache + veneers)* + **D4-b** *(done: separated cold `R_CHAIN` stub zones + D5-lite)* | Eliminates Android background-trim cache loss + cuts **`-291 to -294 MiB`** live `RssAnon` (`-135 MiB` `VmRSS`, `-1,266 ms` post-`SIGKILL` warm launch on Galaxy S23) *(D7 landed + verified on S23)*; eliminates Firefox capacity flushes (`0/9` vs. `9/9`) and cuts interactive recompiles `-62%` *(D4-a landed)*; shrinks `.dbt` corpus `-9.6%`, cuts live `VmRSS` `-28.9 MiB` warm / `-40.6 MiB` interactive, and trims warm `ready` `-34.3 ms` med *(D4-b + D5-lite landed; D3 refuted)* | Stage 1 complete (D3 closed; D4-a, D4-b, D5-lite, and D7 + live-export peak fix implemented & verified on VM + Galaxy S23) |
| **Stage 2: Core Empty-`.dbt` Translation Cuts** | **D1** *(closed by probe)* + **D2** *(closed by probe)* + **D5** *(closed by probe; D5-lite done)* | Closed *(D1 refuted: only `29.1%` `hits == 1` / `43.1%` `hits <= 3`, `~35–70 ms` ceiling; D2 refuted: `96.5%` `HIT_TABLE` [`66.9%` `HIT_BL`] caps `mean_K` at `1.77` pure / `2.24` hybrid vs. `~48 ms` fixed barrier budget and `55–68 ms` stepping cost, regressing `ready` `+42.9–54.7 ms`; D5 refuted: NEON `0.94x–0.97x`, straight-line `O(N)` `~0–8 ms` / full-DAG `~25–35 ms` ceiling; bit-identical D5-lite fast paths landed alongside D4-b)* | D1, D2 & D5 probes done (all closed); D5-lite implemented & verified |
| **Stage 3: Zero-Cold-Start Ecosystem Co-Design** | **D9-a** *(done: canonical `30 TiB` Build-ID `.so` + `PT_INTERP` VA slots)* + **D9-b** *(deferred: content-verified portable `.dbt.zst`)* + **D6** *(closed by probe)* + **D8-a** *(closed by probe)* + **D8-c** *(deferred: opt-in CoW guest zygote)* | 100% cross-binary `.so` cache sharing and `0` Firefox `.dbt` duplicates *(D9-a landed)*; pre-baked Day-1 `.dbt.zst` bundles (`-545 ms`, D9-b deferred); `< 20 ms` opt-in runtime/toolkit spawn via CoW Zygote *(D8-c deferred)* *(D8-a refuted: Parent `ld-musl` `dynlink.c` is only `19–22 ms`; D6 refuted: `16.6 ms` pre-exec window, `0.15%–0.27%` `DT_INIT_ARRAY` recall on `libxul.so`)* | D8-a & D6 probes done (both closed); D9-a implemented & verified (`100%` Build-ID coverage, `40 -> 0` Firefox `.dbt` duplicates, `-21.8%` `node -> python3` cold blocks); D9-b & D8-c deferred |
| **Stage 4: Hardware-Boundary Moonshot** | **D10** *(deferred: `32 GiB` hardware-sandboxed direct arena on 4K-page hosts)* | Eliminates `dbt_plan_group`, shrinks code `5.29x -> ~1.35x`, and lifts both startup and compute toward native speed | Deferred; first probe when resumed: build a standalone `core/engine` microbenchmark comparing `H_BASE` masked hardware loads + `guard.c` `ucontext_t` fault recovery against soft-TLB Tier 1 |
