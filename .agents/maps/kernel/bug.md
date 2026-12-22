# kernel/bug Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/bug.md` for the paired decision history (decisions from before the split are D29, D38, D56, and the bug-containment, watchdog and test-hook parts of D14, D18 and D53 in `.agents/decisions/kernel/process.md`).
>
> Verified: 2026-12-17 (full refresh: 12 claims independently verified — 11 confirmed, 1 partial patched, 0 refuted)

## Responsibilities

`kernel/bug` isolates kernel-layer and engine faults to the offending guest process and monitors
long holds of the big kernel lock:

- panic containment (`bug::catch`, `bug::host_call`, panic hook) so a kernel-layer panic or engine
  `Exit::HostFault` ends only the affected guest process with `SIGSEGV` (or returns a host error)
  when containment is enabled;
- kill reports (`Kernel::kills`, `Machine::take_kills`, `Machine::restore_kills`) recording both
  internal bugs (with panic location, recent kernel log lines, and top unimplemented paths) and OOM
  kills for the host app;
- the BKL watchdog (`Watchdog`, `Hold`, `HoldInfo`, `HoldSample`, `Entry`, `Doing`,
  `Machine::stall`) that samples BKL holds without taking the BKL, reports stalls to stderr and the
  host, and drains end-of-hold records into the kernel log in FIFO order;
- debug / `test-hooks` fault-injection syscall (`0xa991`) and test switches (`trap`, `fails`,
  `host_call_armed`, `host_refuses_tcp_filters`).

Root: `core/kernel/src/bug.rs`, `watchdog.rs`, `Hold`/`HoldInfo`/`HoldSample`/`Entry`/`Doing`/
`doing`/`done` in `kernel.rs`, `Machine::take_kills`, `Machine::restore_kills`, and
`Machine::stall` in `machine.rs`, and the `TEST_SYSCALL` (`0xa991`) dispatch arm in
`syscall/mod.rs`.

Outside the module: BKL acquisition/release, task/group exit, syscall dispatch, and the run loop
(`kernel/process`); `Machine` lifecycle starting and stopping the watchdog (`kernel/boot`);
engine fault guard producing `Exit::HostFault` (`engine`, `engine/dbt`); OOM victim selection
calling `bug::record_kill` (`kernel/oom`); kernel log storage and `stub::top` (`kernel/signal`);
lock-free console panic checks (`kernel/tty`); host polling, in-tab messages, and notifications
(`android/service`, `android/reports`, `android/native`).

## Key types

- `KillReport` / `KillReason` (`Bug`, `OutOfMemory`) — queued on `Kernel::kills` (at most
  `MAX_KILLS = 32`, oldest dropped), carrying `pid`, `comm`, optional `console`, and reason payload.
- `Hold` (`#[repr(C, align(64))]`) & `HoldInfo` (`#[repr(C, align(64))]`) — `Hold::held:
  AtomicBool` sits on its own 64-byte cache line away from `HoldInfo` (`count`, `host_tid`, `tid`,
  `tgid`, `comm: [AtomicU64; 2]`, `doing: AtomicU64`, `pc: AtomicU64`) so BKL spinners polling
  `held` do not false-share with `Hold::record` stores; `HoldSample` — one lock-free read of `Hold`.
- `Entry` / `Doing` (`Nothing`, `Start`, `Syscall(u64)`, `Fault`, `Kick`, `Exception`, `Exit`) —
  thread-local record of what a guest thread entered the kernel for, updated by `kernel::doing` /
  `kernel::done`.
- `watchdog::Watchdog` — owns the `bkl-watchdog` thread for one kernel, stopped and joined last in
  `Drop for Machine`.
- `watchdog::Stall` — reported stall: monotonic `id` per kernel, elapsed `secs`, `report`, and
  `ended: Option<String>` once finished.
- `Trap` — 8 one-shot fault/failure points (`Start`, `Exit`, `Timers`, `HostCall`, `Finish`,
  `Fast`, `FutexWait`, `ThreadStart`); `Trap` and `trap`/`trap_finish`/`fails`/`host_call_armed`/
  `host_refuses_tcp_filters` compile unconditionally (no-op / `false` outside `debug_assertions` or
  `feature = "test-hooks"`, where the backing statics and `test_hook` syscall handler are gated),
  with `Trap::ThreadStart` acting as an `EAGAIN` error-injection point via `fails()` rather than a
  panic fault point.

## Public entry points

- Containment and kills: `bug::{contain, catch, host_call, kill, kill_process, record_kill,
  report, install_panic_hook}`.
- BKL holder tracking and watchdog: `kernel::{doing, done}`, `Hold::sample`, `Watchdog::start`
  (called by `Machine::start_kernel`).
- Host-facing (`Machine`): `take_kills`, `restore_kills`, `poll` (drains `kills` under BKL), and
  `stall` (reads `Shared::stall` without the BKL).
- Test hooks (debug and `test-hooks` builds; `false`/no-op otherwise): syscall `0xa991`
  (`bug::TEST_SYSCALL` -> `bug::test_hook`), `bug::{trap, trap_finish, fails, host_call_armed,
  host_refuses_tcp_filters}`.

## Data flow / lifecycle

### Kernel bugs and kill reports

- `bug::contain` is enabled by `APPINE_ON_BUG=kill`, disabled by `abort`, and defaults to `!cfg!
  (debug_assertions)`. `bug::catch` runs closures under `catch_unwind`; when containment is off, a
  panic calls `std::process::abort()` (`appine: internal error, aborting`).
- Panic isolation by caller: guest kernel entries, thread start, and each `task::exit` stage end
  the offending process (in `task::exit`'s first stage, a nested `bug::catch` salvages `vfork`
  completion and `remove_user` before killing); `process::finish_group` stages and `Bkl::drop`
  hooks (hangup, IPC collect, wakeup flush) report only and continue; `machine::timers` kills only
  the owning process on per-group timer panics while disabling `oom.limit`, `fasync`, `ex_gates`,
  or `aio_polls` on global-step panics; `bug::host_call` around `Machine` methods and store-host
  APIs returns `None`/error (`on_console` and `on_console_unlocked` also close the console on panic,
  sending `SIGHUP`). `Shared::lock` ignores mutex poisoning (`PoisonError::into_inner`). Engine
  `Exit::HostFault` ends the process via `bug::kill`.
- `kill` (on-thread, sets `task.killed`) and `kill_process` (off-thread, e.g. timers) format one
  report line (with `LAST_PANIC` truncated to `PANIC_MESSAGE_MAX = 1000` plus `file:line` from
  `install_panic_hook`), print to stderr, write each line at `KERN_ERR` into `k.klog`, collect
  `LOG_BEFORE = 10` preceding klog lines + the report and `stub::top(k)`, record a `KillReason::Bug`
  in `k.kills` (using `try_borrow`/`try_borrow_mut` on `group`, `klog`, and `kills`), and end the
  process via `signal::group_exit` with `SIGSEGV` (`core_dumped: false`).
- `Machine::take_kills` and `Machine::poll` drain `k.kills`; `Machine::restore_kills` prepends
  drained reports back to `k.kills` if JNI marshalling fails.
- Test hooks (`debug` or `test-hooks` feature; `ENOSYS` unless `APPINE_TEST_HOOKS=1`): `what` 1–14
  injects immediate panic (1), inaccessible page mapping (`mm.break_page` + `tlb_flush`, 2),
  one-shot `Trap::{Exit, Start, Timers, HostCall, Finish(addr != 0), Fast, FutexWait, ThreadStart}`
  (3–7, 9–10, 13; case 6 also calls `request_wake()` and `wake_all_consoles()` so lock-free
  `TtyOutput::read_blocking` callers observe `host_call_armed()`), panic inside `Cx::unlocked`
  with a `MustHoldBkl` abort check on unwind (8), synthetic `clock_jumped` (11), BKL sleep for
  `addr` ms (12), and persistent `REFUSE_TCP_FILTERS` toggle (14). Other `what` values (including
  `what == 7 && addr == 0`) return `EINVAL`.

### BKL watchdog

- Guest threads record `Entry { tid, tgid, comm, doing, pc }` in TLS `DOING` via `kernel::doing`
  before BKL entries (and fast-path panic kills) and clear it via `kernel::done` on thread exit.
  `Hold::record` caches `HOST_TID` in TLS and stores `HoldInfo` fields followed by wrapping `count`
  with `Ordering::Relaxed` on each BKL acquisition. Non-guest threads record `Entry::NONE`.
- `Watchdog::start` spawns `bkl-watchdog` (threshold `10 s`, or `APPINE_BKL_WATCHDOG` seconds; `0`
  disables), polling every `threshold / 5` (`park_timeout`): if `Hold::sample()` returns the same
  `(count, host_tid, entry)` for `>= threshold`, it formats a stall line using
  `appine_hal::thread_activity(host_tid)` without taking the BKL, prints to stderr, and stores
  `Stall` (`id` starting at 1) in `Shared::stall`. Torn samples across holder changes differ and
  reset tracking.
- When `Hold::sample()` later sees the lock free or a different hold, `Watchdog` prints the total
  duration, updates `Stall::{secs, ended}`, and enqueues the line onto `PendingLog`, spawning an
  on-demand `bkl-watchdog-log` thread (if none is running) to drain lines into `k.klog` at
  `KERN_ERR` in FIFO order under the BKL (`bug::catch`ed; clears queue if thread spawn fails).
- `Machine::stall` reads `Shared::stall` without taking the BKL; `Drop for Machine` stops and joins
  the watchdog last (`Watchdog::stop`).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process`: BKL acquisition calls `Hold::record`; run loop, exit, and `finish_group` call
  `doing`/`done` and `bug::{catch, kill, fails, trap_finish}`; syscall dispatch routes `0xa991`.
- `kernel/boot`: `Machine::start_kernel` installs panic hook and starts `Watchdog`; `Drop for
  Machine` stops it last; `bug::host_call` wraps host calls.
- `kernel/time`: `machine::timers` uses `bug::{catch, kill_process, report, trap}`.
- `kernel/oom`: `bug::record_kill`; `kernel/store-host`: `bug::host_call`; `kernel/tty`:
  `bug::host_call_armed` and `trap(Trap::HostCall, HOST)`; `kernel/net`: `host_refuses_tcp_filters`.
- Hosts (`android/native`, `android/service`, `android/reports`, `harness/cli`): `take_kills`,
  `restore_kills`, `poll`, `stall`.

### Outbound

- `kernel/process`: `Shared::{lock, hold, stall, wake_all_consoles}`, `Kernel`, `ThreadGroup`,
  `Task`, `bkl_held`, `request_wake`.
- `kernel/signal`: `klog::printk`, `stub::top`, `signal::group_exit`.
- `kernel/time`: `itimer::clock_jumped` (test hook 11); `kernel/procfs`: `pseudo::comm_str`.
- `hal` / `std`: `appine_hal::{gettid, thread_activity}`, `std::panic`, `std::thread`.

## Invariants and gotchas

- `Hold::held` must remain on a separate 64-byte cache line from `HoldInfo` (`offset_of!(Hold, info)
  >= 64`, `size_of::<HoldInfo>() <= 64`), and `Hold::record` must use plain relaxed stores so BKL
  acquisition and spinning stay fast. A BKL taken outside an entry after guest execution (e.g.
  run-loop translator re-attach) retains the thread's previous `DOING` entry.
- `Machine::stall` and `bkl-watchdog` must never acquire the BKL; end-of-hold klog writes run
  asynchronously on `bkl-watchdog-log`.
- `test_hook` case 14 (`REFUSE_TCP_FILTERS`) persists process-wide until cleared (`addr = 0`), and
  case 8 (`Cx::unlocked` panic) aborts the host process if unwinding exits `unlocked` without
  re-acquiring the BKL.
- `Machine::kill_all` / `Machine::on_console_unlocked` and `kernel/tty`'s `TtyOutput::read_blocking`
  rely on `test_hook` case 6 calling `wake_all_consoles()` so parked lock-free console readers wake
  to observe `host_call_armed()`.

## Open questions

None.
