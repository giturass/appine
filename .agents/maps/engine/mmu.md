# engine/mmu Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/engine/mmu.md` for the paired decision history (pre-split decisions D2, D3, D6, D11, D12, and D23 remain in `.agents/decisions/kernel/mmu.md`, and D1, D13, D39 plus the page-table half of D4 remain in `.agents/decisions/kernel/mm.md`).
>
> Verified: 2026-12-16 (full mapping after split from `kernel/mmu`: 12 claims verified independently — 9 confirmed, 3 partial patched, 0 refuted)

## Responsibilities

`engine/mmu` implements the per-address-space 4-level software radix page table (`appine_mmu` / `Mmu`), page-watch identity tracking (`PageWatch`), and the per-CPU software TLB (`tlb`, `stlb`, `itlb`) lifecycle, lookup, and Tier 0 refill/fast-path primitives. It translates 48-bit guest virtual addresses to host pointers and enforces page permissions and watchpoint exclusion, while leaving VMA policy, fault handling, copy-on-write, shootdowns, code groups, and Tier 1 codegen to `kernel/mmu`, `kernel/mm`, `kernel/cow`, and `engine/dbt`.

Root: `core/engine/src/c/mmu.c`, the TLB/MMU lifecycle, flush, lookup, and refill paths of `core/engine/src/c/cpu.c` and `core/engine/src/c/internal.h`, the Tier 0 scalar TLB fast path (`ldst_access`, `ldst_slow`, `mem_read`, `mem_write`) in `core/engine/src/c/interp.c`, the MMU section of `core/engine/include/appine/engine.h`, the `Page table` section (`Mmu`, `PageWatch`, `MapError`) and `Cpu::{tlb_flush, translate}` / `CpuState::set_hw_debug` of `core/engine/src/lib.rs`, and `core/engine/tests/mmu.rs`.

Outside the module: VMAs, page-table population, shootdowns, quiescing, `CodeLog`, and `CodeGroup` (`kernel/mmu`, `kernel/mm`, `kernel/cow`, `kernel/hostmem`); Tier 0 interpreter/dispatch/faults (`engine`); Tier 1 inline TLB/STLB fast paths and code cache (`engine/dbt`, `engine/dbt-cache`, `engine/dbt-opt`).

## Key types

- `struct appine_mmu` / `Mmu` — 4-level radix tree (`MMU_LEVELS = 4`, `MMU_LEVEL_BITS = 9`, 512 eight-byte entries = 4 KiB/table) covering 48-bit guest VAs (`APPINE_VA_BITS = 48`). Intermediate pointers are >= 16-byte aligned (`calloc` with `posix_memalign(16)` fallback), keeping bits 3..0 zero. L2 slots span `LEAF_SPAN = MMU_SUPER_SIZE = 2 MiB` and hold `0`, an L3 pointer, or a superpage leaf (`4 KiB-aligned host_2m_base | prot | PTE_SUPER`, bit 3; `PTE_PROT_MASK = 0x7`); L3 leaves hold `4 KiB-aligned host_page | prot` (`0` = absent; nonzero host + prot `0` = present, inaccessible). `tables` counts all allocated 4 KiB tables including up to `MAX_RETIRED_L3 = 256` retired empty L3 tables kept until `appine_mmu_free`. `!Send` and `!Sync` (raw pointer + `RefCell<WatchedPages>`).
- `PageWatch` / `WatchedPages` — weak-token (`Weak<()>` / `BTreeMap<u64, Arc<()>>` in `RefCell`) page-identity tracker on `Mmu` used by `kernel/pipe` for `vmsplice`; new registrations sweep dead tokens when `pages.len() >= next_sweep` (doubling with floor 16).
- `MapError` — `InvalidArgument` (unaligned `gva`/`host`/`len`, null host, outside 48-bit VA, invalid prot bits, or overlapping `move_entries`) or `OutOfMemory`.
- `struct appine_tlb_entry` / `TlbEntry` — 32-byte `{ tag_read, addend_read, tag_write, addend_write }` storing inverted page numbers (`~vpn` or `~svpn`) and `addend = host_base - guest_base`, with `TLB_INVALID = 0`.
- `struct appine_itlb_entry` / `ItlbEntry` — 16-byte `{ tag, addend }` Tier 0 instruction-fetch TLB slot.
- `struct appine_cpu` TLB/watch fields — `nwatch` (before `tlb` for 1-instruction Tier 1 checks), `tlb[4096]` (`128 KiB`, direct-mapped 4 KiB), `itlb[512]` (`8 KiB`), `tlb_used[64]`, `watch[16]`, `stlb_used[16]`, `itlb_used[8]` (in pre-`stlb` alignment padding), and `_Alignas(4096) stlb[1024]` (`32 KiB`, direct-mapped 2 MiB covering 2 GiB).

## Public entry points

- `Mmu`: `new`, `map`, `prepare_unmap`, `unmap`, `unmap_noalloc`, `protect`, `move_entries`, `fill_shared`, `map_shared`, `protect_shared`, `next_present`, `translate`, `table_bytes`, `table_pages`, `watch_readable_page`, `invalidate_page_watches`.
- `Cpu` / `CpuState`: `Cpu::tlb_flush`, `Cpu::translate`, `CpuState::set_hw_debug`.
- C ABI (`engine.h` & internal): `appine_mmu_*`, `appine_cpu_{new,free,init,tlb_flush}`, `appine_mmu_lookup_super`, `appine_mmu_lookup_pte`, `appine_tlb_fill`, `appine_tlb_fill_from_pte`, `tlb_probe`, `tlb_lookup`, `watch_hit`, `mem_read`, `mem_write`, `ldst_access`, `ldst_slow`.

## Data flow / lifecycle

### Page-table operations, superpages, and watches

- `store_range` (`map`/`fill`) promotes 2 MiB-aligned full leaf spans to L2 `PTE_SUPER` when the L2 slot is empty, already `PTE_SUPER` (on `map`), or an all-zero L3 (`l3_is_empty`) retired into `mmu->retired` by `retire_l3` (falling back to filling L3 if `MAX_RETIRED_L3 = 256` or `realloc` fails). With `only_empty` (`fill`), an existing `PTE_SUPER` skips without demoting even on partial spans; otherwise `ensure_l3` allocates or calls `demote_l2` (filling all 512 L3 entries before release publication) and fills 4 KiB slots after one `__ATOMIC_RELEASE` fence.
- `prepare_unmap` checks `range_ok` before demoting boundary superpages via `demote_l2`; `unmap` runs `prepare_unmap` then `unmap_noalloc` (leaving translations and watches intact on `OutOfMemory`). `unmap_noalloc` never allocates or returns `OutOfMemory`: partial or full L2 `PTE_SUPER` slots clear whole (widening `[out_start, out_end)` to 2 MiB boundaries where any partial superpage was cleared), while L3 tables clear strictly over `[gva, gva + len)`.
- `protect` / `protect_shared` updates full 2 MiB superpages in place (including prot 0), demotes partial superpages, and skips absent slots. `move_entries` rejects overlaps (`InvalidArgument`), fast-paths full 2 MiB superpages to 2 MiB-aligned empty or `PTE_SUPER` destination L2 slots, and otherwise demotes/moves 4 KiB entries via `ensure_l3` (caching `(dst_leaf_base, target)` across consecutive destination pages in the same 2 MiB span). `next_present` skips absent subtrees whole and counts prot-0 entries (incl. prot-0 superpages); `translate` requires nonzero permissions matching all `required_prot` bits.
- `watch_readable_page` requires `translate(addr, prot::READ)`. `unmap` expires watches over `[gva, gva + len)` on `Ok`; `unmap_noalloc` expires its returned widened range on `Ok`; `map`, `map_shared`, and `move_entries` expire requested ranges (both `from` and `to`) on any non-`InvalidArgument` result. `fill_shared`, `prepare_unmap`, and `protect`/`protect_shared` preserve watches; `invalidate_page_watches` expires watches explicitly on in-place discard.

### Software TLB and Tier 0 refill

- `appine_cpu_new` pops from `SPARE_CPUS = 8` or `mmap`s `APPINE_CPU_ALLOC_SIZE` (zero RSS for untouched TLB/STLB/ITLB pages), calling `appine_cpu_init` (zeroes state before `tlb`, zeroes `v`, clears `nbrk`/`nwatch`/`dit`, binds `mmu`, flushes TLBs, manages `dbt_jump_cache`). `appine_cpu_tlb_flush` clears only indices marked in `tlb_used`, `stlb_used`, and `itlb_used` and zeroes all three bitmaps. `CpuState::set_hw_debug` flushes only when `nwatch` or `watch[..nwatch]` changes.
- `tlb_probe` computes `*host = va + addend` alongside `tag == ~vpn`. `ldst_access` (`interp.c`) fast-paths unwatched single-page scalar loads/stores hitting `tlb_probe`; misses, watched CPUs, and cross-page accesses call `noinline` `ldst_slow` -> `mem_read`/`mem_write`, which strip TBI0 (`untag`), translate both pages before copying on cross-page accesses (reporting `va + first` on second-page fault), and check `watch_hit` after translation and before copying. `appine_cpu_run_unguarded` caches the last fetched instruction page's `addend` across sequential instructions.
- `appine_tlb_fill` walks `appine_mmu_lookup_super`, checks `(prot & need)`, and calls `appine_tlb_fill_from_pte` (also called directly by `engine/dbt`'s `exec_memop`). `APPINE_ACCESS_EXEC` fills only `itlb` + `itlb_used`. Data accesses fill `tlb` + `tlb_used`: read half valid iff `PROT_READ` and no `APPINE_WATCH_LOAD` on that page; write half valid iff `PROT_READ | PROT_WRITE` and zero watchpoints on that page. On data accesses, when `is_super && !cpu->nwatch`, it also populates `stlb` + `stlb_used` under the same rule.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/mmu`: `Mmu::{map_shared, fill_shared, protect, protect_shared, prepare_unmap, unmap, unmap_noalloc, move_entries, next_present, translate, invalidate_page_watches, table_bytes, table_pages}`, `Cpu::tlb_flush`.
- `kernel/mm`: VMA map/unmap/protect/move/discard/fault/uaccess calls to `Mmu`.
- `kernel/cow` & `kernel/hostmem`: CoW `Mmu` operations and deferred `Unmapped::mmus` drop.
- `kernel/oom`: `Mmu::{table_bytes, table_pages, next_present, unmap_noalloc}` and `resident_in` / `reclaim_droppable`.
- `kernel/pipe`: `Mmu::watch_readable_page`, `PageWatch::is_current`, `Mmu::translate`.
- `kernel/process`, `kernel/ptrace`, `kernel/vdso`, `kernel/dbt-cache`, `kernel/bug`: `Cpu::{tlb_flush, translate}`, `CpuState::set_hw_debug`, `Mmu` test/prewarm forwarding.
- `engine`, `engine/dbt`, `engine/dbt-cache`, `engine/dbt-opt`: `tlb_lookup`, `mem_read`, `mem_write`, `appine_mmu_translate`, `appine_mmu_lookup_super`, `appine_tlb_fill_from_pte`, `tlb`/`stlb` layout and bitmaps, `nwatch`.
- `core/engine/tests/mmu.rs`.

### Outbound

- `engine`: `Cpu` lifecycle (`SPARE_CPUS`, `APPINE_CPU_ALLOC_SIZE`, `dbt_jump_cache` tail hooks `dbt_clear_jump_cache`/`dbt_trim_spare_cpus`), `interp.c` scalar/fault/register helpers (`raise_fault`, `rx`, `rx_sp`, `wx`, `untag`, `load_scalar`, `store_scalar`, `extend_load`).
- `engine/dbt-cache`: `dbt_host_page_size`.

## Invariants and gotchas

- Only the kernel layer mutates `Mmu` page tables under the BKL while other threads walk concurrently (`__ATOMIC_ACQUIRE` in Tier 0; address-dependency-ordered loads in Tier 1). Mutators use relaxed loads, publish new intermediate tables and L2 superpages with `__ATOMIC_RELEASE`, issue one `__ATOMIC_RELEASE` fence before relaxed L3 leaf-write loops, use relaxed zero stores in `unmap_noalloc`/`move_entries`, and defer freeing active/retired L3 tables (`MAX_RETIRED_L3 = 256`) until `appine_mmu_free`.
- Intermediate table pointers must stay >= 16-byte aligned so bits 3..0 (`PTE_SUPER | PTE_PROT_MASK`) are zero; `table_bytes` grows monotonically until `Mmu::drop`.
- Never use `unmap_noalloc` over private anonymous VMAs: widening a 2 MiB `PTE_SUPER` whole breaks `touched_windows` and swap attribution.
- Watched pages never enter `stlb` (`!cpu->nwatch`), and `tlb` write halves require `PROT_READ | PROT_WRITE` with zero watchpoints on that page; `CpuState::set_hw_debug` flushes whenever `nwatch` or `watch[..nwatch]` changes.
- Tier 1 keeps the guest pointer's top byte in `tlb`/`stlb` tags and addends; Tier 0 (`untag` before `tlb_probe` / `tlb_lookup`) uses untagged tags, so tagged pointers miss in Tier 0 and refill untagged.
- `appine_cpu_tlb_flush` clears only entries marked in `tlb_used`, `stlb_used`, and `itlb_used`; any JIT or Tier 0 path filling TLB entries must set the matching bitmap bit.
- `appine_cpu_init` preserves `dbt_jump_cache` tail ownership across `memset` and flushes TLBs.

## Open questions

None.
