# kernel/aio Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/aio.md` for the paired decision history (decisions from before the split are D42 in `.agents/decisions/kernel/vfs.md`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 10 confirmed)

## Responsibilities

Implements Linux native AIO (`io_setup`, `io_destroy`, `io_submit`, `io_cancel`, `io_getevents`, `io_pgetevents`) over `core/kernel/src/syscall/aio.rs`: per-`ThreadGroup` `AioContext` tables accounted against `fs.aio-nr`/`fs.aio-max-nr`, synchronous read/write/fsync `iocb` submission via `kernel/fileio` with cold FUSE buffer prefaulting, asynchronous `IOCB_CMD_POLL` completion from `io_getevents`/`io_cancel`/timer-thread `check_polls`, eventfd (`aio_resfd`) signaling, and teardown on `io_destroy`, `execve`, and exit.

## Key types

- `aio::AioContext` — per-`ThreadGroup::aio` entry keyed by mapped ring address: `max`, `events: VecDeque<[u8; 32]>`, `polls: Vec<PendingPoll>`, `dead: bool`.
- `aio::PendingPoll` — queued `IOCB_CMD_POLL`: `data`, `obj` (`iocb` user ptr), `file: FileRef`, `events: i16`, optional `resfd: Option<Rc<RefCell<EventFd>>>` captured at submission.
- `Kernel::aio_nr` / `Kernel::aio_max_nr` (default `65536`) / `Kernel::aio_polls` — global slot charge/cap and weak pending-poll contexts watched by the timer thread.

## Public entry points

- Syscalls: `io_setup` (0), `io_destroy` (1), `io_submit` (2), `io_cancel` (3), `io_getevents` (4), `io_pgetevents` (292, reads `sigmask_arg` first).
- Kernel hooks (re-exported in `syscall/mod.rs`): `aio::released` (`io_destroy`, `execve`, `process::finish_group`), `aio::check_polls` (`machine.rs` timer thread), `/proc/sys/fs/aio-{nr,max-nr}` (`pseudo.rs`).

## Data flow / lifecycle

### Setup and submission

- `io_setup`: requires `*ctxp == 0`, `1 <= nr <= 0x1000_0000 / 32`, `aio_nr + nr <= aio_max_nr` (`EAGAIN`), maps one 4096 B `PROT_READ` anonymous page (zeroed so libaio falls back to syscalls), writes ctx pointer, charges `aio_nr`, inserts `AioContext`.
- `io_submit`: reads `iocb` pointers via `retry_user_pages`; `submit_one` validates `aio_reserved2 == 0`, `(len as i64) >= 0`, `room()` (`events.len() + polls.len() < max` -> `EAGAIN`), non-`O_PATH` `fd`, captures `EventFd` if `IOCB_FLAG_RESFD`, writes `aio_key = 0`.
- `PREAD`/`PWRITE`/`PREADV`/`PWRITEV`: reject flags outside `RWF_{HIPRI,DSYNC,SYNC,NOWAIT,APPEND}` (`EOPNOTSUPP`), check readability/writability, `has_iter` (updated for Linux 6.12 + ALSA: rejects `Directory`/`Epoll`/`Inotify`/`Pidfd`/`MessageQueue`/`SeccompNotify`/`FsContext`/`Bpf`/`Alsa*`, read-only for `EventFd`/`TimerFd`/`SignalFd`, `Device::Kmsg` write-only/`Full` read-only/`LoopControl` rejected, delegates `Proc` to `pseudo::has_iter`), and `offset >= 0` (`EINVAL`). Prefaults FUSE user buffers, executes `fs::{read_file_with, write_file_with, vectored_with, append_offset, write_sync}` inside `retry_user_pages` (restart -> `-EINTR`), queues `[u8; 32]` event, notifies `resfd`.
- `FSYNC`/`FDSYNC` require zero buf/offset/len/rw_flags and `has_fsync`; run `fs::fsync` synchronously. `IOCB_CMD_POLL` checks `buf <= u16::MAX` + zero args, polls immediately (`poll_once`) or appends `PendingPoll` and registers weak context in `Kernel::aio_polls` (waking timers) when `resfd.is_some()`.

### Completion, waiting, cancellation and release

- `complete_polls` scans `polls` with `poll::poll_once(..., true)`, queues ready events, defers `unix::collect_deferred`, wakes `wake::of(c)`, and increments each `resfd`. `check_polls` (timer thread) compacts `Kernel::aio_polls`, runs `complete_polls`, collects host fds / timerfd deadlines via `watch_aio_poll`, retains contexts with remaining `resfd` polls, runs `unix::collect_deferred` (clears `aio_polls` on panic).
- `io_getevents`/`io_pgetevents` check `0 <= min_nr <= nr`, loop `complete_polls` + `wait_aio_polls` until satisfied, deadline, `c.dead` (`have > 0` -> `Ok`, else `EINVAL`), or `interrupted` (`EINTR`), restore sigmask, and copy up to `nr` events via `copy_result` (pushing back on fault).
- `io_cancel` checks `aio_key == 0`, runs `complete_polls`, removes matching `p.obj == iocb`, queues `res = 0` event, wakes/notifies `resfd`, calls `unix::released`, returns `EINPROGRESS`.
- `io_destroy` removes context, calls `released` (marks `dead`, drops `polls` while notifying their `resfd`s, wakes `c`, saturating-subtracts `c.max` from `aio_nr`, calls `unix::released`), and unmaps the 4096 B page.

## Dependencies (inbound / outbound)

### Inbound

- `syscall/mod.rs`, `kernel/exec` (`execve`), `kernel/process` (`finish_group`), `kernel/time` (`machine.rs` timer thread), `kernel/procfs` (`/proc/sys/fs/aio-*`).

### Outbound

- `kernel/{files,fileio,procfs,vfs,poll,fuse,unix,mm,process}`.

## Invariants and gotchas

- Contexts live on `ThreadGroup::aio`, not `Mm`, so non-thread `CLONE_VM` processes cannot share AIO contexts.
- `room()` is checked before BKL-releasing I/O, allowing concurrent submitters to exceed `max`.
- Eventfd-signaling `IOCB_CMD_POLL`s complete asynchronously on the timer thread (`check_polls`), not inline at readiness production.
- `aio::has_iter` and `pseudo::has_iter` must track new `FileKind`/`Device`/`PseudoNode` variants (`Render` and `GpuFence` currently hit `_ => true`).
- `io_destroy`/`released` discard pending polls without queuing cancellation events, while signaling `resfd` and calling `unix::released`.

## Open questions

None.
