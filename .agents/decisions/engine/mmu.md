# Engine soft-MMU (engine/mmu) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: engine/mmu"`
>
> Last distilled: 2026-12-17 (HEAD = a60d888f)
>
> Decisions on engine/mmu made before it was split from kernel/mmu keep their `kernel/mmu` tags and live in `.agents/decisions/kernel/mmu.md`: D2, D3, D6, D11, D12, and D23; earlier decisions made before kernel/mmu was split from kernel/mm keep their `kernel/mm` tags and live in `.agents/decisions/kernel/mm.md`: D1, D13, D39, and the page-table half of D4.

## Active

### D1: Engine soft-MMU radix page table and per-CPU software TLB have a dedicated `engine/mmu` module

- **What**: `engine/mmu` owns `core/engine/src/c/mmu.c`, the TLB/STLB/itlb lifecycle, flush, lookup, and refill paths of `cpu.c` and `internal.h`, the Tier 0 scalar TLB fast path in `interp.c`, the MMU C/Rust bindings (`Mmu`, `PageWatch`, `MapError`, `Cpu::{tlb_flush, translate}`, `CpuState::set_hw_debug`), and `core/engine/tests/mmu.rs`, with an independently verified map (`11,209 B` / `24.3%`) citing pre-split decisions in `.agents/decisions/kernel/mmu.md` and `.agents/decisions/kernel/mm.md`.
- **Why**: The 4-level 48-bit radix page table, per-CPU software TLB/STLB/itlb, `Mmu`/`PageWatch` Rust wrapper, and `tests/mmu.rs` form an engine-layer subsystem with only 5.6% co-change against `kernel/mmu`'s `mm.rs` consistency layer.
- **Tradeoffs**: Narrowing `engine` to exclude `interp.c`'s scalar TLB fast path and `cpu.c`'s TLB/STLB/itlb fill/flush means edits touching both interpreter execution and TLB fill must consult both `engine` and `engine/mmu`.
- **Watch out**: Keep `engine/mmu`'s `PageWatch` and 2 MiB superpage invariants aligned with `kernel/mmu`'s shootdown and quiescing rules.
- **Source**: f4140be4
