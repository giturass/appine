# kernel/pipe Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/pipe.md` for the paired decision history (decisions from before the split are D31 and D54 in `.agents/decisions/kernel/vfs.md`).
>
> Verified: 2026-12-17 (full refresh: 14 claims independently verified — 13 confirmed, 1 partial patched, 0 refuted; 3 confirmed technical debt items)

## Responsibilities

`kernel/pipe` implements anonymous pipes (`pipe2`), per-inode named pipes (`Kernel::fifos`, `open_fifo`), host external-source pipe bridging (used for `SCM_RIGHTS` clipboard paste), the BKL-free anonymous-pipe I/O and readiness fast path, and `splice`/`tee`/`vmsplice` (`fs/pipe.c`, `fs/splice.c`).

Roots: `core/kernel/src/pipe.rs`; `open_fifo`, `pipe2`, `F_GETPIPE_SZ`/`F_SETPIPE_SZ`, pipe `FIONREAD`, `pipe_read_user`/`pipe_read`/`pipe_write_user`/`pipe_write`/`broken_pipe`, `anon_pipe_target`/`note_pipe_io_time`, and the `splice`/`tee`/`vmsplice`/`wait_splice_done` block of `core/kernel/src/syscall/fs.rs`; fast-pipe hooks in `syscall/fast.rs` (`Fast::pipe_io`, `fd_epoch`, `pipes`, plus pipe handling in `Fast::ppoll`), `fd.rs` (`FAST_PIPE_MAX_FD`, `FastPipeFd`, `FdTable::{pipe_epoch, invalidate_pipe_fds, fast_pipes}`), and `kernel.rs` (`FastPipeSync`, `FastPipeGate`, `pipe_watch_bit`, `Kernel::{has_object_watchers, has_edge_pipe_watchers, pipe_watch_mask}`, `Shared::try_enter_fast_pipe`).

Outside: fd tables/reopens (`kernel/files`), regular-file/sendfile I/O (`kernel/fileio`), BKL/fast dispatch/waits (`kernel/process`), poll/`O_ASYNC` (`kernel/poll`), `/dev/fuse`/FUSE FIFOs (`kernel/fuse`), AF_UNIX clipboard handoff (`kernel/unix`), `pipe-max-size` (`kernel/sysctl`), `AnonAttrs` (`kernel/vfs`).

## Key types

- `Pipe` — BKL-guarded wrapper holding `core: Arc<FastPipe>` (derefs to `PipeCore`), BKL-only `vm_sources: VecDeque<Option<VmSource>>` (aligned with `slots` while `vm_slots != 0`), and BKL-only `external_sources: Vec<OwnedFd>` (non-blocking host pipe read ends attached via `attach_external_source`); `Drop` frees `buf`/`slots`/`external_sources` and stores `FAST_PIPE_DYNAMIC` in `poll_state` under the BKL even if a fast caller retains `Arc<FastPipe>`.
- `FastPipe` — `Sync` bridge holding `kernel_id`, `lock: Mutex<()>` (`try_lock` only), `poll_state: AtomicU32` (low 16 bits read events, bits 16..30 write events, bit 31 `FAST_PIPE_DYNAMIC` for FIFO/external-source/dropped pipes), and `inner: UnsafeCell<PipeCore>`.
- `PipeCore` — `Send` core state: `PipeBytes` (power-of-two `MaybeUninit<u8>` ring buffer with raw-pointer copy support), `slots: VecDeque<CoreSlot>` (`start`, `end`, `mergeable`), `vm_slots`, `reserved`, `capacity`, `readers`, `writers`, `ino`, `fifo: Option<Ino>`, `reader_opens`, `writer_opens`, `writes`/`room` (`EPOLLET` counters), `splicing`, `fast_atime_ns`/`fast_mtime_ns`, and `has_external_source`.
- `PipeUserPage<'a>` (`pub(crate)`) — single-page translated guest slice (`1..=PIPE_BUF`, no page crossing) for raw-pointer copies without constructing `&[u8]`/`&mut [u8]` over guest RAM.
- `VmSource` — live `vmsplice` backing (`Weak<RefCell<Mm>>`, guest `page`, `appine_engine::PageWatch`).
- `PipeEnd` (`FileKind::Pipe`) — open pipe handle (`pipe`, `read`, `write`, `hup_after: Option<u64>`).
- `FastPipeFd` (`fd.rs`) — cached anonymous pipe entry (`SyncWeak<FastPipe>`, `watch_bit`, `read`, `write`) for `fd < FAST_PIPE_MAX_FD` (`1024`).
- `FastPipeSync` / `FastPipeGate` (`kernel.rs`) — cache-line-aligned gate (`BKL_ACTIVE` MSB + admitted fast count) and 64-bit `watch_mask` Bloom filter on `Shared`.
- `Kernel::fifos` (`BTreeMap<Ino, Weak<RefCell<Pipe>>>`) — weak per-inode FIFO registry.

## Public entry points

- Syscalls: `pipe2`, `splice`, `tee`, `vmsplice`; `read`/`write` (`63`/`64`) fast path (`Fast::pipe_io`) and `ppoll` (`73`) fast readiness (`FastPipe::fast_readiness`); `F_GETPIPE_SZ`/`F_SETPIPE_SZ` (`fcntl`); `FIONREAD` (`ioctl`).
- Kernel-internal: `open_fifo`, `PipeEnd::{pair, open}`, `Pipe::{fifo, attach_external_source, has_external_sources, external_source_raw_fds, probe_external, external_wait_fds, pull_external, set_capacity, sync_poll_state, push_pages, push_vmsplice, copy_out, snapshot, write, write_user_page, transfer, consume_no_wake}`, `pipe_read_user`/`pipe_read`/`pipe_write_user`/`pipe_write`/`broken_pipe`, `splice_reads`/`splice_writes`/`splice_into_pipe`/`wait_splice_done`, `anon_pipe_target`/`note_pipe_io_time`, and `pipe::object`.

## Data flow / lifecycle

### Pipes, FIFOs, and external host sources

`pipe2` accepts only `O_CLOEXEC | O_NONBLOCK | O_DIRECT` (`O_DIRECT` ignored and omitted; others `EINVAL`). Capacity defaults to `PIPE_CAPACITY` (64 KiB), capped at `pipe-max-size` (1 MiB) without `CAP_SYS_RESOURCE`. It allocates a monotonic `ino` (`PIPE_DEV = 0xd`), initializes `AnonAttrs` when VFS is present, installs both descriptors, and closes installed fds on second-fd or `put` failure.

`F_GETPIPE_SZ` / `F_SETPIPE_SZ` (`EBADF` on non-pipes) rounds `arg as u32` (clamped at least `PIPE_BUF`) up to a power of two in `[PIPE_BUF, 1 << 31]` (`EINVAL` otherwise); growing past both `pipe-max-size` and current capacity without `CAP_SYS_RESOURCE` returns `EPERM` (shrinking or keeping current capacity is permitted); shrinking below `used_slots() * PIPE_BUF` (occupied plus reserved slots) returns `EBUSY`. Success calls `set_capacity`, bumps `room`, and wakes object waiters.

`open_fifo` prunes dead weak entries and shares one `Pipe` per inode in `Kernel::fifos`. Access mode 3 returns `EINVAL`; `O_WRONLY | O_NONBLOCK` with `readers == 0` returns `ENXIO`; `O_RDONLY | O_NONBLOCK` succeeds and sets `hup_after = Some(writer_opens)` when `writers == 0` so `POLLHUP` waits until a writer has opened; `O_RDWR` never waits; blocking one-ended opens wait until a peer exists or `peer_opens` advances (`ERESTARTSYS` on signal).

`PipeEnd::open` increments `readers`/`writers` and `*_opens`, syncs `poll_state`, and wakes `pipe::object`; `Drop` decrements counts, clears `external_sources` on anonymous pipes when `readers` reaches 0 (closing host read ends so host writers see `EPIPE` immediately), syncs `poll_state`, and wakes `pipe::object`. Writing with `readers == 0` sends `Signal::PIPE` to the current task and returns `EPIPE` (or short write count if bytes were already committed). Writes `<= PIPE_BUF` (4096) are atomic; larger writes may complete partially.

`Pipe::attach_external_source` appends a non-blocking host pipe `OwnedFd` (e.g., from `kernel/unix` `SCM_RIGHTS`), sets `has_external_source = true`, increments `writer_opens`, and forces `FAST_PIPE_DYNAMIC` in `poll_state`. `pipe_wait_readable` drains buffered guest bytes first; when empty, it runs `pull_external` (up to `free_slots() * PIPE_BUF` capped at 64 KiB, pushing non-mergeable slots and incrementing `writes`), returns EOF (`Ok(false)`) only when `writers == 0 && !has_external_sources()`, and otherwise returns `EAGAIN` or waits via `wait_objects` on `pipe::object` plus `external_wait_fds()` (which polls external fds with zero timeout and prunes pure `POLLHUP`/`POLLERR`/`POLLNVAL` fds without `POLLIN`). `FIONREAD` sums `bytes().len()` and host `FIONREAD` across `external_source_raw_fds()`.

`pipe_read_user` waits for `!splicing` and readable data via `pipe_wait_readable`, copies up to `IO_CHUNK` before consuming (`EFAULT` leaves pipe data intact and wakes no writers), using direct `copy_to_page` for a single-page writable translation when `!has_vm_sources()`, else `IoScratch` + `write_user_partial`, then calls `note_read`. `pipe_write_user` fast-paths single-page readable translations via `write_user_page` when non-blocking space exists; otherwise it uses a 256 B stack buffer for `total <= 256` (4 KiB otherwise), merges an initial `total % PIPE_BUF` prefix if `mergeable && end + tail <= PIPE_BUF` and copying succeeds, then commits `PIPE_BUF` slots one by one. Copy faults discard the uncommitted page and return committed bytes (`EFAULT` if zero), flushing `pipe_arrivals` once per contiguous write burst before returning or blocking.

Prefix reads retain a slot until its last byte is consumed. Freeing a slot increments `room` when `!writable` or `splice_move`, and wakes waiters when `free_slots() == 0` or `splice_move`. `pipe_arrivals` wakes `pipe::object` on empty-to-nonempty transitions when `has_object_watchers()` holds (`EpollWatches::has_object`, `!ex_gates.is_empty()`, or matching `waiters`), triggers `poll::arrived` when appending to a non-empty pipe or committing multiple chunks with `has_edge_pipe_watchers()` (`edge_waiters`, `ex_gates`, `fasync`, or `EpollWatches::has_et_pipes`), calls `note_pipe_io_time`, and advances `writes`.

### BKL-free anonymous pipe fast path

`FdTable::pipe_epoch` increments in `invalidate_pipe_fds` whenever a fast descriptor (`Pipe`, `Pty`, or `Socket::Inet`) is installed, replaced, or closed (`replace_slot`, `close`, `close_on_exec`, `close_range`), and `clone_capped`/`copy_slots` assign a fresh `Arc<AtomicU64>`. `fast_pipes()` snapshots `FastPipeFd` entries for non-FIFO readable/writable pipes without `hup_after` at `fd < FAST_PIPE_MAX_FD` (`1024`). `Fast::refresh` rebuilds `pipes`, `ttys`, and `inets` under the BKL when `fast_epoch`, `pipe_epoch`, or the `pipe_epoch` `Arc` pointer changes.

`Shared::try_enter_fast_pipe` increments `fast_pipe.gate` via CAS while `BKL_ACTIVE` is clear (`count < BKL_ACTIVE - 1`); `FastPipeGate::drop` decrements (`Release`). `Bkl::new` sets `BKL_ACTIVE` and spins up to 64 iterations before yielding until `gate == BKL_ACTIVE`. `Bkl::drop` updates `fast_pipe.watch_mask` from `Kernel::pipe_watch_mask()` — `u64::MAX` when `edge_waiters`, `ex_gates`, `fasync`, `aio_polls`, any wildcard `wake::FILE` waiter, or `epoll_watches` borrow contention exists, else cached `pipe_watch_cache` (recomputed when `pipe_watch_dirty` from `EpollWatches::watch_mask()` OR `pipe_watch_bit(obj)` over object-specific `wake::FILE` waiters) — then clears `BKL_ACTIVE` (`Release`).

`Fast::pipe_io` runs scalar `read`/`write` (`63`/`64`) in `FastOutcome::InGuest`: verifies `FastPipeFd` direction, `PipeUserPage::fits`, `FastPipeGate`, `!gate.pipe_watched(entry.watch_bit)`, matching `fd_epoch`, live `Arc<FastPipe>`, and `cpu.translate` (`READ` for write, `WRITE` for read — unmapped or CoW read-only destinations fall back). `FastPipe::with_core` checks `kernel_id`, takes `lock.try_lock()`, rejects `fifo.is_some() || splicing || vm_slots != 0 || has_external_source`, and runs `try_fast_read` (`readers > 0 && !buf.is_empty()`) or `try_fast_write` (`writers > 0 && readers > 0` and room to merge or take a slot), updating `poll_state` on commit. `Fast::ppoll` calls `FastPipe::fast_readiness(read, write)` lock-free directly from `poll_state` without taking `FastPipeGate` (falling back to BKL on `FAST_PIPE_DYNAMIC`).

Fast I/O records `tty::wall_ns()` in `fast_atime_ns`/`fast_mtime_ns`. BKL I/O (`note_pipe_io_time`) clears the corresponding fast stamp and updates `Vfs::pipe_io_time`; anonymous `stat`/`chmod`/`chown`/`utimensat` (`anon_pipe_target`) drain `take_fast_io_time()` into `AnonAttrs` (`mtime_ns` updates both `mtime_ns` and `ctime_ns`).

### splice, tee, and vmsplice

`splice` validates in Linux order: `len == 0` -> `0`; unknown flags (`!SPLICE_F_ALL`) -> `EINVAL`; fd lookup or `O_PATH` -> `EBADF`; non-zero offset on a pipe -> `ESPIPE`; user offset read fault -> `EFAULT`; access modes -> `EBADF`; neither end a pipe, `O_APPEND` on output (including FIFOs), or `!splice_reads`/`!splice_writes` -> `EINVAL`; explicit offset on unseekable fd or negative offset -> `EINVAL`.

`splice_reads`/`splice_writes` (shared with `sendfile`) accept regular files, pipes, sockets, PTYs, host fds, FUSE files/snapshots, and `/dev/fuse`, and reject directories and other anonymous fds. Devices exclude `/dev/null` (no read), `/dev/full` (no write), and `/dev/kmsg` and `/dev/loop-control` (neither). `FileKind::Proc` reads allow entries except per-process entries other than `mounts`/`mountinfo`, `fdinfo`, `ns/*`, and `/proc/kmsg`; writes allow only `pseudo::has_iter(node, true)` (kernfs `sysfs`/`cgroup2` and `/proc/sys`).

Pipe-to-pipe (`splice` `take = true`, `tee` `take = false`; same pipe `EINVAL`) waits via `pipe_wait_data` then `wait_room` (honoring `SPLICE_F_NONBLOCK` or either `O_NONBLOCK`); `splice` also calls `wait_splice_done` on `src` and retries on empty/full race (`EAGAIN` when non-blocking), whereas `tee` returns `0`. `Pipe::transfer` copies up to `dst.free_slots()` slots (allocating a 4 KiB scratch via `LazyCell` only if a live `VmSource` is read); whole moved slots preserve `mergeable`, while `tee` and partial moves clear it.

Pipe-to-file waits for data (`SPLICE_F_NONBLOCK` or input `O_NONBLOCK`) and `!splicing`, holds `Splicing` (`splicing = true`) across `snapshot(len)`, optional `PosGuard`, and `write_bytes_inner` (looping for positioned regular/FUSE files so `RLIMIT_FSIZE` short writes raise `SIGXFSZ` on the next slice while returning written bytes), then calls `pipe_consume` and `write_sync`.

File-to-pipe reads one request from `/dev/fuse` (`dev_read_with`) using device `O_NONBLOCK` (`EIO` if `message.len().div_ceil(PIPE_BUF) > free_slots`). Other inputs (`splice_into_pipe`) wait for room (`SPLICE_F_NONBLOCK` or output `O_NONBLOCK`), acquire `PosGuard` and recheck room/readers, align regular-file slot offsets to `pos % PIPE_BUF`, hold `PipeSlots` reservation across `splice_read` (`ENOTCONN` -> `EINVAL`), and push non-mergeable slots. `splice_read` uses input `O_NONBLOCK` except `AF_UNIX` `SOCK_STREAM` also honors `SPLICE_F_NONBLOCK` and output `O_NONBLOCK`.

`tee` checks flags, `len == 0`, access modes, and distinct pipes before delegating to `pipe_to_pipe`. `vmsplice` validates flags, modes (`EBADF`), `iovecs` (`0` if total 0), and pipe (`EBADF`); writable fds (including `O_RDWR` FIFOs) push `VmSource` + snapshot at guest page boundaries (`base % PIPE_BUF`), while read-only fds call `pipe_read_user`, ignoring pipe `O_NONBLOCK` and skipping waits only on `SPLICE_F_NONBLOCK`. `copy_out`/`transfer` read live bytes while `VmSource::read` succeeds (live unborrowed `Mm`, current `PageWatch`, readable PTE, `mm.read` ok), falling back to the snapshot otherwise.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/files` and `kernel/fileio`: FIFO opens, `PipeEnd::open`, `F_GETPIPE_SZ`/`F_SETPIPE_SZ`, `FIONREAD`, `FdTable` pipe epochs/snapshots, read/write, and `sendfile`.
- `kernel/process` and `kernel/poll`: `Fast::dispatch` (`63`/`64`/`73`), `Fast::refresh`, `Bkl::new`/`drop`, `poll::readiness`, `EPOLLET`, `hup_after`, and `external_sources` polling.
- `kernel/fuse` and `kernel/vfs`: FUSE FIFOs, `/dev/fuse` splice, and `anon_pipe_target`.
- `kernel/unix`: `Pipe::attach_external_source` for `SCM_RIGHTS` host-pipe clipboard bridging.

### Outbound

- `kernel/fileio` and `kernel/files`: `read_bytes_inner`, `write_bytes_inner`, `write_sync`, `PosGuard`, `IoScratch`, `IovCursor`, `iovecs`, `seekable`, `needs_pos_lock`, `note_read`, `FdTable`, `OpenFile`, and `FileKind::Pipe`.
- `kernel/process`, `kernel/poll`, and `kernel/signal`: `Cx::{wait_object, wait_objects}`, `request_wake_object`, `wake`, `bkl_holder`, `FastPipeGate`, `poll::arrived`, and `Signal::PIPE`.
- `kernel/sysctl`, `kernel/cred`, `kernel/tty`, `kernel/vfs`, `kernel/procfs`, `kernel/fuse`, `kernel/net`, `kernel/mm`, and `engine/mmu`: `pipe_max_size`, `CAP_SYS_RESOURCE`, `wall_ns`, `Vfs::{anon_attrs, pipe_io_time}`, `pseudo::has_iter`, `fuse::dev_read_with`, `net::recv`, `Mm::read`, `Mmu::{translate, watch_readable_page}`, and `Cpu::translate`.
- `hal`: `appine_hal::{poll, read, ioctl}` for attached host `external_sources` (`ioctl` for `FIONREAD`).

## Invariants and gotchas

- `PipeSlots` reserves `reserved` across unlocked `splice_read`: `free_slots()` subtracts `slots.len() + reserved`, whereas `writable()` (poll) checks only `slots.len()`.
- `Splicing` holds `splicing = true` across pipe-out writes so BKL readers wait in `wait_splice_done` regardless of `O_NONBLOCK` and fast-path callers fall back; writers do not wait.
- Off-BKL `PipeCore` access requires matching `FastPipeGate` + `lock.try_lock()` and must never block while holding the gate (which stalls `Bkl::new`); `vm_sources` and `external_sources` stay BKL-only (`with_core` rejects `vm_slots != 0 || has_external_source`).
- BKL metadata paths touching anonymous-pipe `AnonAttrs` must use `anon_pipe_target` to flush `take_fast_io_time()` (`fast_atime_ns`/`fast_mtime_ns`), and BKL I/O must clear superseded fast stamps via `note_pipe_io_time`.
- `watch_mask` 64-bit Bloom collisions (~1/64 per unrelated `wake::FILE` or epoll object) safely fall back to BKL; global watchers (`edge_waiters`, `ex_gates`, `fasync`, `aio_polls`, wildcard `FILE` waiters) force `u64::MAX`.
- `PipeUserPage` copies through raw pointers without creating `&[u8]`/`&mut [u8]` over guest RAM, and `Fast::pipe_io` stays in `FastOutcome::InGuest` (`in_guest = true`) so `Mm::sync`/`shootdown` waits before unmapping backing memory.

## Confirmed bugs / technical debt

- `pipe2` rejects `O_NOTIFICATION_PIPE` with `EINVAL` (no watch-queue notification pipes / `ENOPKG`).
- `vmsplice` does not pin guest pages: if source `Mm` exited or is mutably borrowed, the page is unreadable, or its `PageWatch` expired, readers fall back to the `vmsplice`-time snapshot and miss later writes.
- Closing a pipe end while pipe-out `splice` holds `splicing` does not wait for the in-flight splice to finish (Linux `pipe_release` takes the pipe lock).

## Open questions

None.
