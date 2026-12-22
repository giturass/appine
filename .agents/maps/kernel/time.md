# kernel/time Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/time.md` for the paired decision history (decisions from before the split are D11, D15, D19, D25, D54 and the periodic-check part of D30 in `.agents/decisions/kernel/process.md`; the fast-path and deadline-handover contracts remain D6 and D52 there).
>
> Verified: 2026-12-17 (full refresh: 12 claims independently verified — 11 confirmed, 0 partial, 0 refuted, 1 external_unverifiable)
>
> Maintained: 2026-12-19 (targeted verification only since the full mapping; latest change: wired `dbt_cache::check_quiescent` into `machine::timers`)

## Responsibilities

`kernel/time` supplies guest clock reads, sleeps, interval and POSIX timers, load averages, and
the timer thread that schedules periodic kernel work.

Root: `core/kernel/src/itimer.rs`, `syscall/posix_timer.rs`, `loadavg.rs`; `machine.rs`'s
`timers`; `Shared::stop_checks` and `resume_checks` in `kernel.rs`; `read_timespec`, `timespec`,
and `KTIME_MAX` in `syscall/mod.rs`; and in `syscall/misc.rs` `nanosleep`, `clock_nanosleep`,
`sleep_rest`, `sleep_until`, `getitimer`, `setitimer`, `check_itimer`, `read_itimerval`,
`itimer_value`, `write_itimerval`, `clock_gettime`, `clock_getres`, `cpu_clock`, and `gettimeofday`.

Outside the module: task and thread-group CPU accounting, rlimits, `times`, `getrusage`, `prlimit`,
`sysinfo`, the BKL, wait registration, and the no-BKL fast path (`kernel/process`); starting and
joining the timer thread (`kernel/boot`); time-namespace offsets (`kernel/ns`); vDSO images,
clock-setting policy, `timezone`, restart dispatch, and signal delivery (`kernel/signal`); timerfd
and its readiness (`kernel/poll`). The timer thread calls OOM, store, FUSE, network, cgroup, and
I/O modules without owning their policies.

## Key types

- `itimer::ITimer` (`ITIMER_REAL`, monotonic `Instant` + `interval`), `CpuTimer` (`u64` CPU ns +
  interval), and `PosixTimer` (`clock`, `signal`, `value`, `deadline`, `interval`, `overrun`).
- `itimer::Expiry` — hrtimer deadline base: `Mono(Instant)` (monotonic, converted absolute
  monotonic clocks, relative realtime, and relative clocks other than boottime/TAI) or `On(clock,
  Duration)` (absolute realtime, boottime, TAI, and `_ALARM` counterparts), re-evaluated against
  its host clock on every check; `CLOCK_EPOCH` (`clock_epoch()`) counts process-wide wall-clock
  jumps.
- `itimer::Clock` (`Wall(i32)`, `Process { tgid, serial }`, `Thread { tid, serial }`) and
  `Deadline` (`At(Expiry)`, `Cpu(u64)`), binding CPU timers to target serials across pid reuse.
- `loadavg::LoadAvg` (`avenrun: [u64; 3]`, `due`, `stopped`) — fixed-point (`FSHIFT = 11`,
  `FIXED_1 = 2048`, `LOAD_FREQ = 5 s`) exponential decay over 1, 5, and 15 minutes (`EXP = [1884,
  2014, 2037]`).
- `Shared::timers` (`Arc<Event>`) wakes the timer thread; `Shared::checks_idle` (`AtomicBool`)
  coordinates stopping periodic checks with guest threads resuming.

## Public entry points

- Syscalls: `nanosleep`, `clock_nanosleep`, `clock_gettime`, `clock_getres`, `gettimeofday`,
  `setitimer`, `getitimer`, `timer_create`, `timer_settime`, `timer_gettime`, `timer_getoverrun`,
  and `timer_delete`.
- Deadline and saturation helpers: `Expiry`, `clock_epoch`, `clock_jumped`, `read_timespec`,
  `timespec`, `KTIME_MAX`.
- Periodic work: `itimer::expire`, `loadavg::{sample, proc_loadavg, sysinfo_loads, running}`,
  `Shared::{stop_checks, resume_checks}`, and `machine::timers`.

## Data flow / lifecycle

### Clock reads and sleeps

- Host clock reads use `appine_hal::clock_gettime`/`clock_getres`; monotonic and boottime readings
  add the caller's time-namespace offset (`kernel/ns`). Negative CPU-clock ids (`(~pid << 3) |
  type`, bit 2 = thread, type 3 rejected as `EINVAL`) decode PIDs in the caller's pid namespace and
  read CPU accounting from `kernel/process`'s `tasks` and `groups` (falling back to
  `ThreadGroup::leader_exit` for an exited zombie main thread).
- The no-BKL fast sleep path lives in `kernel/process`. An interrupted fast sleep hands its
  validated `Expiry` to `nanosleep` or `clock_nanosleep` via `TaskState::fast_sleep` before `req` is
  read again; `task::handle` clears any unconsumed `fast_sleep` after dispatch.
- `clock_nanosleep` rejects `CLOCK_THREAD_CPUTIME_ID` and clocks `4..=6` (`MONOTONIC_RAW`,
  `REALTIME_COARSE`, `MONOTONIC_COARSE`) with `EOPNOTSUPP`, and negative thread CPU clocks with
  `EINVAL`. Process CPU-clock sleeps poll every 10 ms via `sleep_until` (`ERESTARTNOHAND` on
  interruption). Relative non-CPU sleeps validate the clock via `appine_hal::clock_gettime`, build
  `Expiry::new(clock, t, false)`, and call `sleep_rest` (writing remaining time to non-zero `rem`
  and setting `Restart::Sleep` -> `ERESTART_RESTARTBLOCK`). Absolute sleeps use `expiry_in_ns`
  (subtracting time-ns offset) and return `ERESTARTNOHAND`. `sleep_until` recomputes
  `deadline.instant()` on every wake so clock jumps shift active waits.
- `timespec` and `read_itimerval` validate non-negative seconds / sub-second fractions and saturate
  durations at `KTIME_MAX` (`i64::MAX` ns, ~292 years), preventing `Instant::now() + d` overflow.

### Timer thread and periodic work

- `machine::timers` loops under the BKL until `k.shutting_down`:
  1. Checks `ClockWatch::take()` -> `itimer::clock_jumped(&k)` (bumps `CLOCK_EPOCH`, signals every
     task's `event`).
  2. `itimer::expire(&k)` — wraps each `expire_group` in `bug::catch` (on panic, disarms that
     group's timers and calls `bug::kill_process`).
  3. `oom::check(&mut k, &shared)` (on panic, sets `k.oom.limit = u64::MAX`), followed by
     `cgroup::notify_changes(&mut k)`.
  4. `oom::unmap_code_views(&mut k, &shared)`, `dbt_cache::check_quiescent(&mut k, &shared)`, and
     `loadavg::sample(&mut k, &shared)`.
  5. `vfs.store().commit_due()` (if `k.vfs` is present) and `vfs::fuse::flush_dirty(&k)` (periodic
     shared FUSE writeback).
  6. `syscall::check_fasync(&mut k)` (on panic, clears `k.fasync`), `syscall::check_exclusive` (on
     panic, drains and wakes `k.ex_gates`), `syscall::check_aio_polls` (on panic, clears
     `k.aio_polls`), `syscall::deliver_dns`, `rawicmp::check_taps`, and `ClockWatch::fd()`.
  7. Blocks (BKL released) on `wake::OTHER` (or `wake::ALL` while `fasync`, `ex_gates`, or
     `aio_polls` is non-empty) until the earliest deadline or host fd readiness.
- `ITimer` (`ITIMER_REAL` monotonic `Instant`; `ITIMER_VIRTUAL`/`PROF` process total CPU ns
  checked every `CPU_TICK = 10 ms`) skips missed periods on re-arm; `write_itimerval` and
  `encode_itimerspec` report at least `1 us` / `1 ns` while armed. Armed CPU timers or a finite
  `RLIMIT_CPU` keep a `10 ms` tick; crossing soft `RLIMIT_CPU` (whole seconds) sends `SIGXCPU` and
  raises the soft limit by 1 s, and crossing hard sends `SIGKILL`.
- POSIX timers: `timer_create` allows up to `MAX_TIMERS = 4096` per process (lowest free id),
  requires `CAP_WAKE_ALARM` for `_ALARM` clocks, rejects `4..=6` (`EOPNOTSUPP`), defaults to
  `SIGEV_SIGNAL` + `SIGALRM` + `sigev_value = id`, validates `SIGEV_THREAD_ID` targets inside the
  same process, and treats `SIGEV_THREAD` as signal delivery. Expirations fold into `add_overrun`
  (capped at `i32::MAX`) when the previous `SI_TIMER` signal is still pending.
- `PosixTimer::target` matches `ThreadGroup::serial` or `Task::serial` / `ThreadGroup::leader_serial`
  + `leader_exit`: once a non-leader thread exits, a process is reaped, or a non-leader `execve`
  clears `leader_serial`, the timer is `Target::Gone` (disarms on fire, `timer_gettime` returns all
  zeros, `timer_settime` returns `ESRCH`, `timer_delete` still succeeds). A zombie main thread's
  stopped clock keeps `Target::Cpu(total_ns, false)` so clock/timer reads and sets work without
  firing or ticking.
- `loadavg::sample` counts runnable tasks (`!t.sleeping.load(SeqCst)`) every 5 s (`LOAD_FREQ`),
  folds missed idle periods as 0 in `LoadAvg::current` on read, and calls `shared.stop_checks` when
  all threads sleep. `stop_checks` stores `checks_idle = true` (`SeqCst`) then re-checks `idle()`;
  `resume_checks` runs after clearing `task.sleeping = false` (`SeqCst`) and signals `shared.timers`
  if `checks_idle` was true. Changing `RLIMIT_CPU` via `prlimit` does not wake the timer thread.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process`: syscall dispatch, fast path, run-loop `resume_checks`, `sysinfo`, and shared
  deadline helpers.
- `kernel/boot`: spawns `machine::timers` and joins it after setting `shutting_down`.
- `kernel/exec`: clears `posix_timers` on `execve`.
- `kernel/poll`, `kernel/futex`, `kernel/ipc`: `Expiry`, `clock_epoch`, `clock_jumped`;
  `kernel/procfs`: `proc_loadavg`; `kernel/oom`: `Shared::stop_checks`.
- `kernel/store`, `kernel/net`, `kernel/rawicmp`, `kernel/aio`, `kernel/poll`, `kernel/cgroup`:
  wake `shared.timers` for deferred commits, DNS, ICMP taps, AIO/exclusive timers, or memory limits.

### Outbound

- `kernel/process`: BKL, `tasks`/`groups`, `cpu_ns`, `block`, wake channels, events, `bug::catch`/
  `kill_process`.
- `kernel/signal`: `send_to_task`, `send_to_group`, `send_cpu_timer`, `Pending::infos_mut`.
- `kernel/ns`: `time_offset`, `pid_in`, `to_host_clock`, `add_offset`, `expiry_in_ns`.
- `kernel/oom`, `kernel/dbt-cache`, `kernel/cgroup`, `kernel/store`, `kernel/fuse`, `kernel/poll`,
  `kernel/aio`, `kernel/net`, `kernel/rawicmp`: periodic callbacks in `machine::timers`.
- `hal`: `clock_gettime`, `clock_getres`, `ClockWatch`, `Event`, polling.

## Invariants and gotchas

- A finite soft `RLIMIT_CPU` alone forces a `10 ms` timer-thread tick even when no timers are armed.
- Guest durations must saturate via `syscall::timespec` / `KTIME_MAX` so `Instant::now() + d`
  cannot overflow and panic.
- Waiters must re-evaluate `Expiry::instant()` after every wake to track host wall-clock/boottime
  jumps (`CLOCK_EPOCH` is process-global across all `Machine`s).
- Idle-check stopping relies on `SeqCst` ordering between `Task::sleeping` and `Shared::checks_idle`;
  the run loop must call `resume_checks` before entering guest code.
- CPU-clock timers bind to `serial` (including `leader_serial` for exited leaders) so reused PIDs
  never inherit old timers.

## Open questions

None.

## To verify

- The inherited Linux 6.1 comparison for `send_sigqueue` on dead threads was checked from kernel
  knowledge rather than an upstream Linux source tree (cases covered by Starnix syscall tests were
  also observed on a native 6.8 kernel).
