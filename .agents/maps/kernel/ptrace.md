# kernel/ptrace Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/ptrace.md` for the paired decision history (pre-split decisions D5, D6, D12, the ptrace half of D14, D17, D20 and D26 stay in `.agents/decisions/kernel/signal.md`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 3 partial + 1 dependency correction patched)

## Responsibilities

Implements tracee and tracer sides of `ptrace(2)` plus `process_vm_readv`/`writev`: attachment/seizure, stop/resume states (`Signal`, `Group`, `Syscall`, `Event`), saved `Regs` and AArch64 `regset` codecs (`NT_PRSTATUS`, `NT_PRFPREG`, `NT_ARM_TLS`, `NT_ARM_HW_BREAK`, `NT_ARM_HW_WATCH`, `NT_ARM_SYSTEM_CALL`), hardware debug slot validation/application, `PTRACE_PEEKSIGINFO`, `PTRACE_GET_SYSCALL_INFO`, forced tracee VM peeks/pokes with off-BKL FUSE fills, traced exit deferral, and detach/tracer-exit cleanup. Root: `core/kernel/src/ptrace.rs` and `core/kernel/src/syscall/ptrace.rs`.

## Key types

- `ptrace::Trace` — per-task tracing state (`tracer` tgid, `cred`, `seized`, `options`, `mode::{Cont,Syscall,Step}`, `stop`, `reported`, `resume`, `listening`, `trap`, `group_stop`, saved `Box<Regs>`, `siginfo`, `message`, `syscallno`, `hw: HwDebug`, `hw_changed`).
- `ptrace::Stop` — `Signal(Signal)` | `Group(Signal)` | `Syscall(bool)` | `Event(u32, Signal)`.
- `ptrace::Regs` — AArch64 registers (`x[0..31]`, `sp`, `pc`, `pstate`, `fpcr`, `fpsr`, `tpidr`, `v[0..32]`, read-only `orig_x0`).
- `ptrace::HwDebug` — 16 breakpoint/watchpoint slots (`BRK_SLOTS = 6`, `WATCH_SLOTS = 4` active).
- `ptrace::TraceExit` — queued `Kernel::trace_exits` notification (`tracer`, `pid`, `seen`, `pgid`, `status`, `process`, `cred`).

## Public entry points

- Syscalls: `ptrace` (117), `process_vm_readv` (270), `process_vm_writev` (271).
- Helpers/hooks: `ptrace::{pstate_of, set_pstate, user_pstate, Regs}`, `syscall::encode_regset`, `traced`, `group_stop`, `trap`, `signal_stop`, `handler_entered`, `step_done`, `syscall_{stepped,start,entry,exit,traced}`, `seccomp_stop`, `clone`, `event`, `tracer_pid_of`, `exec_hw_flush`, `exec`, `exit`, `tracee_exited`, `group_finished`, `tracer_exited`, `released`.

## Data flow / lifecycle

### Attachment, stops and single-stepping

- `TRACEME` attaches to `ppid` (`EPERM` on `INIT`, missing parent, or already traced), capturing tracee's own cred as `ptracer_cred`. `ATTACH`/`SEIZE` require `task.tgid != cx.tgid()`, `may_ptrace`, `!exiting`, `!killed`, untraced (`SEIZE` uses `EIO` for bad `addr`/unknown options, validates `SUSPEND_SECCOMP` with `CAP_SYS_ADMIN` and un-seccomped/un-suspended tracer); both preserve `hw`/`hw_changed` and set `group_stop` on `g.stopped` (`ATTACH` also queues `SIGSTOP`).
- `ptrace::stop` saves `Regs`, notifies `participate_group_stop`, wakes `wake::CHILD`, sends `SIGCHLD` (`CLD_STOPPED`/`CLD_TRAPPED`), waits on `wait_alone` (`PTRACE_LISTEN` loops back into `Event::STOP`), and restores `Regs` (`fpcr_write_mask()`, `user_pstate`) plus `HwDebug::apply` (`CpuState::set_hw_debug`) when `hw_changed`.
- `group_stop`/`trap` run pre-dequeue (`SEIZE` uses `Event::STOP` with siginfo; non-seized uses `Group` without siginfo). `signal_stop` skips `SA_IMMUTABLE`, delivers nonzero replacement or suppresses on 0. `syscall_start`/`entry`/`seccomp_stop`/`exit` skip vDSO clock stubs (`syscall_stop` toggles `x[7]` `0`/`1`, not `seccomp_stop`), let `NT_ARM_SYSTEM_CALL` `-1` skip (`forget_syscall` skipped unless `Restart`), and disable `syscall::fast` while `syscall_traced`/`stepping`.
- `clone` propagates tracer/options (`CLONE_UNTRACED`/`CLONE_PTRACE`); `exec_done` calls `exec_hw_flush` (even when doomed) and `PTRACE_EVENT_EXEC` (`old_tid`, or `SIGTRAP` if non-seized); `ptrace::exit` temporarily clears `killed` during `PTRACE_EVENT_EXIT` (notifying `cgroup::task_changed` before/after). Single-step executes `cpu.step()` (`step_again` prevents double step after `svc`), emitting `step_done`/`syscall_stepped`/`handler_entered`.

### Tracer requests, process_vm and teardown

- Requests except `TRACEME`, `ATTACH`, `SEIZE`, `KILL`, `INTERRUPT` require `tracer == cx.tgid() && stopped() && !killed` (`ESRCH`). `PEEK*/POKE*` drop `Task`/`Mm` borrows around off-BKL `fuse::fill`, re-checking `Weak<Task>`, `tracer`, `stopped()`, `!killed`, and `may_access_vm`.
- `GETREGSET`/`SETREGSET` share `encode_regset`/`decode_regset` (`coredump.rs` passes `syscallno = -1`); `hw_slot` normalizes BAS/alignment (`ENOSPC` past `BRK_SLOTS`/`WATCH_SLOTS`). `PEEKSIGINFO` reads up to `nr` 128 B siginfos (`task`/`group.pending`, `retry_user_pages`). `GETSIGMASK`/`SETSIGMASK` require 8 B (`!UNBLOCKABLE`). `GET_SYSCALL_INFO` formats common (24 B), `OP_ENTRY` (80 B, `orig_x0`), `OP_EXIT` (33 B), or `OP_SECCOMP` (84 B).
- `process_vm_readv`/`writev` check `flags == 0`, `local_count <= 1024`, return `0` on all-zero local/remote lengths before task/perm checks (`may_ptrace`), and copy pages via `retry_user_pages`.
- `tracee_exited` / `group_finished` queue `TraceExit` (deferring leader zombie from parent when `leader_tracer != ppid` until `ptrace::released`). `detach` and `tracer_exited` (`EXITKILL` first) preserve `hw`/`hw_changed`, resume stopped tracees (`sig.or(reported.then_some(0))`), clear `syscall_traced`/`stepping`, wake tracee, and release deferred zombies.

## Dependencies (inbound / outbound)

### Inbound

- `syscall/mod.rs`, `kernel/signal` (stops, sigframe, `coredump.rs`), `kernel/process`, `kernel/cred` (`seccomp.rs`), `kernel/procfs` (`pseudo.rs`).

### Outbound

- `kernel/signal`, `kernel/process`, `kernel/cred`, `kernel/mm`, `kernel/fuse`, `kernel/vdso`, `kernel/cgroup`, `engine` (`Cpu`, `CpuState`, `PAGE_SIZE`, `fpcr_write_mask`, `guest_hwcap`), `engine/mmu` (`CpuState::set_hw_debug`).

## Invariants and gotchas

- Never retain `Task`/`Mm` borrows across `fuse::fill` in `access_tracee_vm`; re-validate weak task + `stopped()` (`resume.is_none()`) + `!killed` + `may_access_vm` after wait.
- `ptrace::exit` temporarily clears `task.killed` during `PTRACE_EVENT_EXIT` so `wait_alone` and attach checks work, calling `cgroup::task_changed` on clear and restore.
- `Regs` is restored on leaving `stop()`, overwriting direct `CpuState` edits during the stop.
- Doc comment on `HwDebug` in `ptrace.rs` still claims `detach` clears `t.hw`; actual `detach`/`attach` preserve `hw`/`hw_changed`, and only `exec_hw_flush` clears them.

## Open questions

None.
