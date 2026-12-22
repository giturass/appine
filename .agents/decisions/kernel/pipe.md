# Pipes and splicing (kernel/pipe) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/pipe"`
>
> Last distilled: 2026-12-20 (HEAD = 3870be97)
>
> Pipe and splice decisions made before kernel/pipe was split from kernel/vfs keep their `kernel/vfs` tags and live in `.agents/decisions/kernel/vfs.md`: D31 and D54.

## Active

### D1: kernel/pipe is split out of kernel/vfs
- **What**: kernel/pipe owns `pipe.rs`, the BKL-free anonymous pipe fast path across `syscall/fast.rs` (`Fast::pipe_io`, `fd_epoch`, `pipes`), `fd.rs` (`FAST_PIPE_MAX_FD`, `FastPipeFd`, `FdTable` pipe-epoch helpers), and `kernel.rs` (`FastPipeSync`, `FastPipeGate`, `pipe_watch_mask` and watcher checks), plus `pipe2`, `open_fifo`, the pipe-size fcntl commands, the pipe `FIONREAD` ioctl arm, `pipe_read`, `pipe_write`, `anon_pipe_target`/`note_pipe_io_time`, and the splice block of `syscall/fs.rs` from `splice` to `wait_splice_done`, with the pipe and splice rules and the two splice invariants (fully refreshed in `kernel/pipe.md`). An anonymous pipe is identified by its pipe inode and PIPE_DEV. Pipe creation uses the bounded fd installer and rolls back the first end if installing the second fails.
- **Why**: Pipes and splice are Linux's `fs/pipe.c` and `fs/splice.c` and are changed on their own (the vfs map was still 54.3 KB after overlay and locks left), and the later fast-pipe path across `syscall/fast.rs`, `fd.rs`, and `kernel.rs` needed a source-verified full refresh and explicit cross-file ownership in `.agents/MODULES.md`.
- **Tradeoffs**: A splice into or out of a file or socket uses kernel/files's read and write paths, and fast-pipe gate and fd-table epoch fields cross `kernel.rs`, `fd.rs`, and `syscall/fast.rs` with matching exclusions in `kernel/process` and `kernel/files`, so such changes read those maps too.
- **Watch out**: Code that takes data out of a pipe without waiting for `wait_splice_done`, now that the rule lives here; documented technical debt remains in `kernel/pipe.md` (`O_NOTIFICATION_PIPE` returns `EINVAL`, `vmsplice` falls back to snapshot instead of pinning guest pages, and `close` does not wait for an in-flight pipe-out `splice` holding `splicing`).
- **Source**: 5f327de; ce193253 (module boundary); 20137e4c; d053be24; 39e55b4b, 021c7fc2, 576501d3; f89d75eb

### D2: splice and sendfile share directional support predicates

- **What**: `splice_reads` and `splice_writes` distinguish device directions, exclude `/dev/kmsg` and `/dev/loop-control` entirely, and serve both splice and sendfile. Validate offset pointers and splice direction in Linux order, reserve output capacity before reading, and consume only bytes successfully copied to userspace.
- **Why**: One kind list incorrectly permitted reading `/dev/null` and writing `/dev/full` through splice.
- **Tradeoffs**: Procfs and sysfs remain broadly treated as splice-capable, including per-process files Linux rejects.
- **Watch out**: The `/dev/zero` and `/dev/full` read behavior follows native 6.8 and may differ from the 6.1 contract.
- **Source**: 01bfd882; 20137e4c; d053be24; 39e55b4b, ab694aab, 3a90a0ef, 30e5002e, d96f5d63, e6495409

### D3: Pipe capacity and writer wakeups follow buffer slots

- **What**: Track occupied and reserved slots alongside byte counts, preserving slot boundaries through splice and tee.
- **Why**: Free bytes do not guarantee room for an additional pipe buffer.
- **Tradeoffs**: An unlocked splice must reserve a slot across the read.
- **Watch out**: Wake writers when a slot becomes usable.
- **Source**: 25b0f2a0

### D4: vmsplice observes live source bytes while the page watch remains valid

- **What**: Retain a per-page watch and a snapshot, read live bytes only while the page remains readable, and fall back to the snapshot after replacement or reclaim.
- **Why**: Unrelated mappings must not freeze a live vmsplice source or expose a reused page.
- **Tradeoffs**: Each retained source has a snapshot and weak watch.
- **Watch out**: Reclaim that discards in-place data must expire the watch.
- **Source**: 4905fcba, ab417943, 6eb822d7, bb31dbda

### D5: Pipe writes fast-path small buffers, batch arrival notifications, and initialize transfer scratch lazily

- **What**: Use a 256-byte stack buffer in `pipe_write_user` for writes `<= 256` bytes, flush `pipe_arrivals` once per contiguous write burst before blocking or returning, and wrap `Pipe::transfer`'s 4 KiB scratch buffer in `LazyCell`.
- **Why**: `pipe_write_user` previously zeroed 4 KiB on every write and updated timestamps and wakeups on every chunk, while `Pipe::transfer` zeroed 4 KiB even without `vmsplice` slots.
- **Tradeoffs**: Adds slight branching between small (`<= 256` B) and page-sized pipe writes.
- **Watch out**: Any early return from `pipe_write_user` after writing chunks must still flush pending `pipe_arrivals` so timestamps and edge wakeups are not lost.
- **Source**: b38371ff

### D6: Ready anonymous pipe I/O runs BKL-free behind `FastPipeSync` and `PipeBytes`

- **What**: A cache-line-isolated `FastPipeSync` gate on `Shared` with per-pipe `try_lock`, a power-of-two `PipeBytes` ring buffer supporting direct single-page raw copies, watcher-gated BKL wakeups, and exact `wall_ns()` fast timestamps (flushed on `stat`/`utimensat` and cleared on BKL reads) let ready single-page anonymous pipe reads and writes bypass the BKL.
- **Why**: Uncontested anonymous pipe I/O previously paid full BKL lock/unlock, `KernelEntry`/`in_guest` transitions, double copies, and unconditional wakeup overhead, lagging native Linux and PRoot on `sys-pipe-rw`.
- **Tradeoffs**: `Bkl::new` adds one uncontended atomic `fetch_or` (spinning up to 64 iterations before yielding while a fast copy is in flight), and `watch_mask` uses a 64-bit Bloom filter (~1/64 false-positive fallback rate for unrelated `wake::FILE` waiters).
- **Watch out**: Reading `PipeCore` outside the BKL without holding `FastPipeGate` and `FastPipe::lock` violates `Sync` safety, and any new path reading or mutating anonymous pipe `AnonAttrs` without flushing `fast_io_time` can observe stale timestamps.
- **Source**: 24b01bad

### D7: Fast-pipe watcher checks query targeted `EpollWatches` sets behind a dirty-gated mask cache

- **What**: Replace coarse `Rc::weak_count(&self.epoll_watches) != 0` checks in `has_object_watchers`, `has_edge_pipe_watchers`, and `pipe_watch_mask()` with targeted `EpollWatches::{has_object, has_et_pipes, watch_mask}` queries that OR watched `by_object` and `exclusive_objects` Bloom bits into a dirty-gated `pipe_watch_cache`.
- **Why**: Any live epoll fd anywhere in the guest previously saturated `pipe_watch_mask` to `u64::MAX`, globally disabling BKL-free pipe and TTY fast paths, while `Bkl::drop` rescanned `k.waiters` on every release.
- **Tradeoffs**: Waiter and epoll interest mutations must maintain the `pipe_watch_dirty` flag.
- **Watch out**: Any new path adding or removing a `FILE`-channel waiter or epoll watch must mark `pipe_watch_dirty` to avoid missed wakeups.
- **Source**: 0dbe5b03

### D8: Host-bridged `SCM_RIGHTS` clipboard pipes attach as BKL-only `Pipe::external_sources`

- **What**: Add BKL-only `Pipe::external_sources: Vec<OwnedFd>` and `PipeCore::has_external_source` in `pipe.rs`, disabling `FastPipe::with_core` while external sources are attached, draining buffered guest bytes before pulling from external sources in `pipe_wait_readable`, summing host `FIONREAD` counts, and clearing `external_sources` on last anonymous-pipe reader close so host writers get `EPIPE` immediately.
- **Why**: Wayland clipboard paste (`wl_data_offer.receive`) passes a guest pipe write end over `SCM_RIGHTS`, and off-BKL host threads cannot safely mutate `PipeCore` while `FastPipeGate` is active.
- **Tradeoffs**: Any guest pipe passed to the host display backend leaves the BKL-free `FastPipe` read/write fast path until its external sources reach EOF, and `pull_external` copies through a bounded buffer into the guest pipe ring.
- **Watch out**: Multiple simultaneous external sources on one pipe rely on zero-timeout host `poll()` to prune pure-EOF descriptors before reporting guest EOF, and any missed wake on attach or EOF would stall readers.
- **Source**: 7ed6797e

### D9: `FastPipe::poll_state` mirrors anonymous pipe readiness atomically for lock-free `Fast::ppoll`

- **What**: Add `FastPipe::poll_state: AtomicU32` encoding read readiness (bits 0..16), write readiness (bits 16..31), and `FAST_PIPE_DYNAMIC` (bit 31 for FIFO, `has_external_source`, or dropped pipes), exposed via `FastPipe::fast_readiness(read, write)` and refreshed via `Pipe::sync_poll_state`/`Pipe::set_capacity` on every buffer, endpoint, capacity, and external-source mutation.
- **Why**: `Fast::ppoll` must poll anonymous wakeup pipes alongside TCP sockets without taking the BKL or contending with `FastPipeGate`.
- **Tradeoffs**: Every pipe state mutation performs one atomic release store in exchange for lock-free, gate-free `ppoll` readiness reads.
- **Watch out**: Any future pipe mutation that omits `sync_poll_state()` will serve stale readiness to `Fast::ppoll` (checked by `debug_assert_eq!` in `poll::readiness`).
- **Source**: a956e6b7

## Superseded

- ~~Using a global TLB generation and host address as vmsplice source identity~~ → replaced by **D4** in 6eb822d7 (2026-11-26)
