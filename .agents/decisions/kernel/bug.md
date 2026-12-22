# Bug containment, kill reports and BKL watchdog (kernel/bug) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/bug"`
>
> Last distilled: 2026-12-11 (HEAD = 2c2bd7fe)
>
> Decisions on kernel/bug made before it was split from kernel/process keep their `kernel/process` tags and live in `.agents/decisions/kernel/process.md`: D29, D38, D56, and the bug-containment, watchdog and test-hook parts of D14, D18 and D53.

## Active

### D1: Bug containment, kill reports, test hooks and the BKL watchdog have a dedicated module

- **What**: kernel/bug owns `bug.rs`, `watchdog.rs`, `Hold`/`HoldSample`/`Entry`/`Doing`/`doing`/`done` in `kernel.rs`, `Machine::take_kills`/`stall` in `machine.rs` and `TEST_SYSCALL` (`0xa991`) in `syscall/mod.rs`.
- **Why**: Panic containment, kill-report queuing, debug test hooks and the lock-free BKL watchdog needed a focused map separate from general task and scheduling internals.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/kernel/process.md`, and watchdog start/stop stays in `kernel/boot`.
- **Watch out**: Changes to BKL acquisition cache-line layout or exit-stage panic salvage require consulting both `kernel/process` and `kernel/bug`.
- **Source**: e4d7bbe5

### D2: `bug::host_call_armed()` and `wake_all_consoles()` wake lock-free console readers when `HOOK_PANIC_IN_HOST` arms

- **What**: Expose `#[inline] bug::host_call_armed()` (returning constant `false` outside debug/`test-hooks`) and call `cx.kr().wake_all_consoles()` in `test_hook` case 6 after arming `Trap::HostCall`.
- **Why**: `TEST_SYSCALL` case 6 (`HOOK_PANIC_IN_HOST`) previously only signaled BKL waiters via `request_wake()`, leaving lock-free `TtyOutput::read_blocking` callers parked forever.
- **Tradeoffs**: Keeps `request_wake()` untouched on production paths at the cost of coupling `test_hook` case 6 to `Kernel::wake_all_consoles`.
- **Watch out**: Any future lock-free host wait channel outside `Kernel::waiters` and `consoles_out` will also need a wake call in `test_hook` case 6.
- **Source**: 9e8077b7
