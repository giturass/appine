# Memory accounting and the OOM killer (kernel/oom) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/oom"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Decisions on memory accounting and the OOM killer made before kernel/oom was split from kernel/mm keep their `kernel/mm` tags and live in `.agents/decisions/kernel/mm.md`: D26, D29, D32, D35 and D44.

## Active

### D1: kernel/oom is split out of kernel/mm
- **What**: kernel/oom owns `oom.rs`, the resident-memory measures and `Usage` in `mm.rs`, `Mm::release`, and process_mrelease in `syscall/mem.rs`: resident memory for procfs, rusage and child cgroups, the app-wide and cgroup limits, victim choice and kills, `oom_score` and the release of written code views.
- **Why**: `oom.rs` is the most independent part of mm (only 9 of its 17 commits touched `mm.rs` too), and its consumers are procfs, cgroups and rusage rather than mmap.
- **Tradeoffs**: Measures depend on mm internals, procfs owns views, kernel/cgroup owns cgroup policy, kernel/files triggers immediate memory.max rechecks, and kernel/time owns periodic checks and the idle handshake called from the process run loop.
- **Watch out**: A new kind of mapping that the measures do not classify, now that the classification lives apart from the mapping code.
- **Source**: 44a21b7; cf029f9a; 8a17e4a9; d053be24; 39e55b4b

### D2: OOM scoring accounts for accessible residents, page tables and swap

- **What**: Bound scans by backed ranges, exclude lent pages from exclusive counts, and include table bytes and attributed swap in victim estimates and proc statistics.
- **Why**: RSS alone misranks address spaces with very different page-table and swap costs.
- **Tradeoffs**: Exact attribution requires reading host page state.
- **Watch out**: Avoid double-counting borrowed or unbacked ranges.
- **Source**: 0e02d7cd, 74584914, e6e88b55

### D3: Reap a dying address space only when all remaining users can release it

- **What**: Check every live group sharing the Mm, distinguish thread-only exits and core dumps, and preserve loaned pages whose remap fails.
- **Why**: A dying task can share live memory with another process.
- **Tradeoffs**: Memory release may wait or reclaim only part of the address space.
- **Watch out**: Invalidate page watches for every discarded span.
- **Source**: 2609ab43, 3a90a0ef, 98225432, 3de64361, bb31dbda

### D4: Root and memory.high pressure share DBT reclaim

- **What**: Trim pooled translations and written code views, then resample usage while preserving active code groups.
- **Why**: Reclaiming unused code may relieve pressure without a kill.
- **Tradeoffs**: A failed resample must fall back to the earlier measurement.
- **Watch out**: Keep translations needed by live group members.
- **Source**: 567ff786, ab417943

### D5: OOM swap walks skip `Vma::present_run`, cache shared `Mm` stats, and bound-check `proc_score`

- **What**: Skip per-page `mmu.next_present` FFI probes across contiguous `Vma::present_run` spans in `swappable_nonresident_pages`, cache shared `Mm` stats and `SwapContext::Fallback` candidates in `select_with`, use `was_written()` for resident accounting, and short-circuit `proc_score` when swap bounds cannot alter the rounded score.
- **Why**: Per-4 KiB FFI probes under the BKL and repeated scoring and fallback-swap scans for shared address spaces made OOM scoring and `/proc/<pid>/oom_score` reads unnecessarily expensive.
- **Tradeoffs**: Maintains a monotonic `Vma::present_run` hint (reset on unmap, discard, or split) and a per-pass cache in `select_with`.
- **Watch out**: Failing to shrink or clear `present_run` when unmapping soft PTEs would cause `swappable_nonresident_pages` to skip over unmapped holes.
- **Source**: b38371ff

### D6: Reset root `memory.peak` to the current app footprint

- **What**: `Oom::reset_peak` replaces the root high-water mark with a fresh whole-app measurement, using zero if the sample fails.
- **Why**: A reset must be able to lower the peak that ordinary measurements raise.
- **Tradeoffs**: The cgroup reset path needs a separate OOM operation even though `nsdelegate` denies writes to root `memory.peak`.
- **Watch out**: Periodic checks and `Oom::measure` must continue to grow the peak monotonically from the new baseline.
- **Source**: 26c46ff5

### D7: Reclaim droppable pages in the pressured scope before selecting a victim

- **What**: Reclaim after root DBT trimming or on child `memory.max` pressure, including direct limit reductions, and remeasure after discard before selecting a victim.
- **Why**: Droppable pages can bring usage under the limit and also relieve `memory.high` pressure, where reclaim runs without selecting a victim.
- **Tradeoffs**: Clearing soft PTEs, resetting `present_run`, invalidating executable ranges and flushing guest translations before host discard makes later reads fault back to zero.
- **Watch out**: Reclaim includes sealed mappings, PID 1 and OOM-protected processes, skips backing pinned for I/O writes, and relies on wipe-on-fork to keep droppable pages free of CoW loans.
- **Source**: 6ee31f08

### D8: Memory accounting and `Mm::release` consume coalesced CoW extents directly

- **What**: Track `Cow::borrowed_pages` incrementally for O(1) `resident_split` and `rss_plan`, compute `cow_shared` over `LoanTable::shared_stats` extent spans with normalized page-start bounds, exclude borrowed extents via `own_runs` in `resident_split` and `plan`, and remap leaf chunks in `Mm::release` with per-page fallback on OOM.
- **Why**: Resident-memory, `smaps`, `pagemap`, swap, and `Mm::release` paths read `Cow` and `Loans` directly and needed to stay exact without materializing per-page iterators after CoW switched to coalesced extents.
- **Tradeoffs**: `resident_split` and `plan` consult `touched_windows` plus `own_runs` for small anonymous VMAs that contain borrowed extents.
- **Watch out**: Keep `Cow::borrowed_pages` updated strictly through `Cow::insert_borrowed` and `Cow::remove_borrowed` because any drift from borrowed extents skews RSS and `smaps`.
- **Source**: bfd0c20a

### D9: `process_mrelease` samples peak RSS for all sharing `ThreadGroup`s before releasing `Mm`

- **What**: Collect all `CLONE_VM` `ThreadGroup`s sharing the target `Mm` during `process_mrelease`'s `k.groups` scan and call `sample_rss(&m)` for the target group and every sharer inside `mm.try_borrow_mut()` before `m.release()`.
- **Why**: Sampling `maxrss_kb` only on the pidfd target group caused other `CLONE_VM` `ThreadGroup`s sharing the released address space to underreport `ru_maxrss`.
- **Tradeoffs**: Keeps `process_mrelease` separate from `oom::reap` to preserve distinct `will_free_mem` predicates and `Errno` vs best-effort borrow semantics while avoiding heap allocation when no sharers exist.
- **Watch out**: If `mm.try_borrow_mut()` ever fails during `process_mrelease`, both `sample_rss` and `m.release()` are skipped under the invariant that no thread holds `Mm` borrowed across syscall entry.
- **Source**: 31d9e0b2

### D10: `exact_swap_pages` short-circuits on zero host swap and `resident_split` merges spans with batched `FileResidency`

- **What**: Short-circuit `Mm::exact_swap_pages` when `appine_hal::host_swap_bytes() == Some(0)`, share `sum_merged_spans()` between `exact_swap_pages` and `RssPlan::measure()`, merge contiguous host spans per `(anon, file, shmem)` bucket in `Mm::resident_split()`, and batch `FileResidency` lookups under one `FileResidency::with(now, ...)` session (`MAX = 4096`) across `resident_split()` and `plan()`.
- **Why**: Per-VMA `/proc/self/pagemap` reads on zero-swap hosts, per-VMA `mincore` calls, and per-VMA `FileResidency` mutex locks made `pseudo::pid_status` consume ~5% of BKL samples in Chromium workloads.
- **Tradeoffs**: Enlarges `FileResidency`'s 1 s cache from 1024 to 4096 spans and holds its mutex across the BKL-serialized VMA walk.
- **Watch out**: Non-zero host swap immediately disables the `exact_swap_pages` short-circuit on the next `host_swap_bytes()` read, and the 1 s `FileResidency` TTL can lag newly faulted or evicted file pages in `resident_split`/`resident_pages`.
- **Source**: 363206a6
