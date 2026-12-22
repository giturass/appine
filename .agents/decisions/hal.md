# Host abstraction layer (hal) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: hal"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9). D1–D7 were seeded by hand from the design doc §3 and
> the round records in `docs/rounds/`, so their sources cite rounds; later entries cite commits.

## Active

### D1: One implementation for Android and Linux hosts, passing host errnos through
- **What**: The hal has a single implementation for bionic and glibc, with `cfg` branches only where the hosts differ and a `compile_error!` pointing to `scripts/dev` on any other target; functions return the host's errno, which the kernel hands to the guest unchanged; the core crates depend on no Android component.
- **Why**: Development runs on Linux arm64 and production on Android, both Linux kernels whose errno numbering matches the guest's, so keeping Android-specific code in the hal and the Kotlin shell lets 90% of the work happen in a Linux VM; the fallbacks meant to keep other hosts compiling had been broken for two weeks unnoticed, and even a macOS build that compiled could not run a guest.
- **Tradeoffs**: `appine-run` no longer builds natively on macOS and IDE analysis on a Mac must target Linux or Android or run in `scripts/dev`; an iOS port would need a Darwin hal written from scratch.
- **Watch out**: A host-only behaviour (Android's app seccomp, missing `/proc` files) must be handled in the hal or its caller, not assumed from the Linux development host.
- **Source**: design doc §3, §13.3; round 07 (`07-m5`); 7c5e636

### D2: DNS goes to the host's resolver: multiplexed on-demand `android_res_nsend` on Android
- **What**: On Android, `dns_query` multiplexes queries on one lazily started worker thread using cached `libandroid.so` `android_res_nsend` symbols (with private function-pointer type aliases shared with preload), polls to the nearest 30 s deadline, consumes `POLLIN | POLLHUP | POLLERR` via `android_res_nresult`, and cancels only `POLLNVAL`/poll-error/unconsumed fds; non-Android hosts query `/etc/resolv.conf` directly.
- **Why**: The system resolver applies Android's Private DNS, VPNs, and per-network routing (see `kernel/net` D5), deferring `libandroid.so` avoids startup load cost, multiplexing avoids one waiting thread per fd during bursts, and consuming `POLLHUP`/`POLLERR` preserves the resolver's errno.
- **Tradeoffs**: Scans up to 128 descriptors per wake, retains one idle worker thread, relies on `android_res_nresult` closing fds promptly on hangup or socket error, and blocks on initial dynamic load.
- **Watch out**: Missing Android resolver symbols return `ENOSYS`, a slow single-thread `android_res_nsend` can delay the batch, and real device testing under network transitions remains needed.
- **Source**: round 07 (`07-m5`); 86d7523c, 7b8838c8, f14ba567, c2cc3357

### D3: Edge-triggered readiness of a host socket comes from a per-fd host epoll
- **What**: `Edges` is a host epoll registered edge-triggered on one fd; `take()` reports whether read or write edges arrived since the last call.
- **Why**: Host socket data never passes through the kernel layer, and a host poll only shows current readiness; guest `EPOLLET` and `EPOLLEXCLUSIVE` need to know that new data arrived.
- **Tradeoffs**: One extra host fd per such open file; several arrivals between two calls fold into one edge; fds the host epoll rejects (regular files as stdio) fall back to level checks in the caller.
- **Source**: round 42 (`42-epoll-edges`)

### D4: Thread policy and statistics act on host threads, best effort
- **What**: Affinity, nice and ioprio are applied to the host thread running the guest thread, ignoring failures (the kernel applies its own floors first); context switches and CPU time come from the host thread (`getrusage(RUSAGE_THREAD)` for the calling thread, `/proc/self/task/<tid>` for others).
- **Why**: Guest threads are host threads scheduled by the host, so the host's scheduler and I/O queues should see the guest's priorities; reading the counters with one `getrusage` replaced parsing the host status file under the BKL (about ten microseconds a call).
- **Tradeoffs**: A host refusal is invisible to the guest; values from pooled host threads need a base taken when a guest thread starts.
- **Source**: rounds 48 (`48-exclusive-wakeup`), 109 (`109-spawn-mmap-bkl`), 140 (`140-ioprio-syslog-adjtimex`)

### D5: Host routes and source addresses come from the host kernel
- **What**: `routes()` parses the host's `/proc/net/route` and `/proc/net/ipv6_route` (unicast main-table routes; `None` where unreadable, as on Android); `source_for` connects a UDP socket to the destination and reads its local address.
- **Why**: `ip route` and `ip route get` should show what the host would actually use, and the host picks the source address itself.
- **Tradeoffs**: On Android, the routes come from the app side instead (`kernel/net`).
- **Source**: round 98 (`98-routes`)

### D6: `adjtimex` is a read-only host query, synthesized on Android
- **What**: `adjtimex_query` makes the real read-only call on Linux hosts and returns a synthesized unsynchronized state on Android.
- **Why**: Android's app seccomp forbids `adjtimex`, and Android sets the time with settimeofday instead of the kernel's NTP discipline, so the synthesized state matches what the Android kernel actually holds.
- **Source**: round 140 (`140-ioprio-syslog-adjtimex`)

### D7: Host file copies use `sendfile`, not `copy_file_range`
- **What**: `copy_file` seeks the output fd and calls the host's `sendfile`; the kernel uses it for `sendfile` and `copy_file_range` between regular files, falling back to chunked copies when the host refuses.
- **Why**: Before Android 14 the app seccomp does not allow `copy_file_range` (the call gets `SIGSYS`).
- **Tradeoffs**: `sendfile` writes at the output fd's host position, so the caller must hold the output file position while copying.
- **Source**: round 33 (`33-file-ops-host-cost`)

### D8: The host abstraction layer is a module of its own
- **What**: hal covers `core/hal` (`lib.rs`, `net.rs`, and `net/android_dns.rs`), described in one source-verified map (full-refreshed on `2026-12-16` with 10 claims checked, keeping bionic/glibc differences and raw-errno contracts explicit) rather than inside each kernel map or left to design §3.
- **Why**: Apart from the design doc's §3, nothing documented the host layer, and 30.2% line drift across interface caching, `MFD_NOEXEC_SEAL`, and multiplexed Android DNS later required a full refresh.
- **Tradeoffs**: Its DNS entry (D2) overlaps `kernel/net` D5 and refers to it, and the refreshed map trims verbose per-wrapper prose.
- **Watch out**: The map records no open source bugs, while runtime and Android-device behaviors remain noted under `To verify`.
- **Source**: 12c4afa (bug list since updated by 5d23297 and 7c5e636), f4140be4

### D9: Random bytes come from getrandom(2), not `/dev/urandom`
- **What**: `fill_random` calls getrandom(2) in a loop that retries `EINTR` and short results.
- **Why**: Opening `/dev/urandom` per call needs a free fd in the table the guest shares with the app, so randomness failed exactly when the guest exhausted fds.
- **Tradeoffs**: A held fd would also have worked but occupies a slot and must survive fd-closing code.
- **Watch out**: getrandom blocks until the host's entropy pool is initialised, which a booted Android or Linux system already is.
- **Source**: 9e72dbb, 7c5e636

### D10: hal files read in the order of the map's responsibilities
- **What**: lib.rs runs memory, files and storage, host statistics, waiting, threads, CPUs and time, the CLI's terminal helpers and errors (`last_errno` last), and net.rs runs host sockets, interfaces and routes and DNS with `sockaddr` last; cfg alternatives of one function stay adjacent.
- **Why**: The user wanted each Rust file to read in the order its code runs, as the Kotlin code does since a546fea; lib.rs had no sections and mixed memory, file, thread and terminal calls.
- **Tradeoffs**: git blame on the moved lines points at this commit unless read with -M or an ignore-revs file; `sockaddr`, used by the kernel too, sits under the DNS header.
- **Watch out**: Code appended at the end of a file drifts from this order, and the Android cfg branches that moved with their Linux twins were only compiled by CI.
- **Source**: 9e7bfd5

### D11: Host clock jumps are watched with a cancel-on-set timerfd
- **What**: `ClockWatch` arms a timerfd at 2^40 s with `ABSTIME` and `CANCEL_ON_SET`, and `take()` reads `ECANCELED` and re-arms it, for the timer thread (kernel/process D19).
- **Why**: The kernel needs to know when the host's wall clock jumps against the monotonic clock.
- **Tradeoffs**: It costs one host fd per kernel.
- **Watch out**: An Android kernel whose seccomp policy forbids timerfd_create silently disables it (`ClockWatch::new` returns None).
- **Source**: 63b9e59

### D12: pagemap tells whether a private file mapping holds written pages
- **What**: `has_private_pages` reads pagemap for pages present without the file bit or swapped, sharing one pagemap fd with `touched_pages`. Decode presence and private status per host page, then propagate that result to its constituent guest pages.
- **Why**: fork needs to know whether a private file mapping has pages written since it was mapped (kernel/mm D22).
- **Tradeoffs**: One pread per call.
- **Watch out**: Hosts that hide pagemap fall back to "has private pages".
- **Source**: e03c0cc, 11816722

### D13: The host's `/proc/vmstat` and `/proc/swaps` are read through hal
- **What**: `host_vmstat` and `host_swaps` return the host's text, or None when it is unreadable or empty, for the guest's `/proc/vmstat` (kernel/procfs D18) and `/proc/swaps` (kernel/procfs D30).
- **Why**: The kernel layer reads host files through hal, and the guest's `/proc/swaps` copies the host's.
- **Tradeoffs**: None.
- **Watch out**: Android probably refuses `/proc/swaps` to apps, so phones show only its header.
- **Source**: 60921b2, 39ea702

### D14: Host waits retry interrupts, and the hal's signal handlers keep errno
- **What**: `poll_until` retries `EINTR` up to a deadline set once per server (once in all on Android), the SIGWINCH handler saves and restores errno, and `stop_notifier` catches SIGINT, SIGTERM and SIGHUP into a pipe for the CLI, undoing itself when a sigaction fails.
- **Why**: An interrupted poll failed a DNS lookup and mismatched answer IDs restarted the wait, the SIGWINCH handler could clobber errno and a failing sigaction leaked its pipe, and the CLI needed a stop-signal pipe.
- **Tradeoffs**: None.
- **Watch out**: None known.
- **Source**: 5d23297

### D15: Sparse files and MADV_REMOVE go to the host's fallocate and madvise
- **What**: `fallocate(fd, mode, offset, len)` passes Linux's `FALLOC_FL_*` modes to the host and retries `EINTR`, and `remove(ptr, len)` applies the host's `MADV_REMOVE` to host-page-aligned shared memory (kernel/vfs D37, kernel/mm D33).
- **Why**: Sparse files and `MADV_REMOVE` need the host to allocate, punch and free storage.
- **Tradeoffs**: A host filesystem without a mode answers `EOPNOTSUPP` and the callers fall back.
- **Watch out**: Android's app seccomp is assumed to allow fallocate and `MADV_REMOVE`; bionic exposes both, but this was checked only by building for the target.
- **Source**: 5d7b936

### D16: Stall reports ask the host what a stuck thread is doing
- **What**: `thread_activity(tid)` returns a host thread's comm and whether it is running, in a host syscall (from `/proc/self/task/<tid>/syscall`) or in the state its `stat` shows, for the BKL watchdog's reports (kernel/process D38).
- **Why**: A report of a stuck BKL holder needs to say whether its host thread spins or blocks in a host syscall, which the kernel's own records cannot show.
- **Tradeoffs**: It gives no host backtrace, and the syscall file is readable only by the process itself.
- **Watch out**: A host policy that refuses the syscall file silently falls back to the state letter.
- **Source**: 64a6107

### D17: A shared file mapping is re-pointed with one fixed host mapping
- **What**: `map_file_over(base, len, fd, offset, writable)` maps a host file over an existing range with `MAP_FIXED`, so threads touching the range see the old file or the new one but never a hole, for shared mappings that follow a file to its own store object (kernel/mm D37). Provider updates preserve backing-object identity for live mappings.
- **Why**: Re-pointing a shared file mapping at another host file in place needs a fixed mapping.
- **Tradeoffs**: None known.
- **Watch out**: The function is unsafe: a wrong range replaces unrelated memory.
- **Source**: df6ee70, f495f2cc

### D18: The host's vDSO, vvar pages and timezone are found through hal
- **What**: `host_vdso` takes the vDSO from `AT_SYSINFO_EHDR` and its length and the contiguous `[vvar*]` mappings below it from `/proc/self/maps`, and `timezone` makes the raw gettimeofday syscall, since glibc's wrapper zeroes the timezone (kernel/signal D4, kernel/mm D38).
- **Why**: Guests run the host's vDSO for clock reads, which needs where the host mapped it and its data pages, and gettimeofday reports the host kernel's timezone.
- **Tradeoffs**: Each kernel reads `/proc/self/maps` once.
- **Watch out**: None known.
- **Source**: 16364c0

### D19: Host memfds request a non-executable seal
- **What**: On Linux and Android API 30+, `memfd(name)` tries `MFD_CLOEXEC | MFD_NOEXEC_SEAL` and retries with `MFD_CLOEXEC` alone only on `EINVAL`.
- **Why**: FUSE guest mappings and execve copies need host storage (kernel/mm D40, kernel/fuse D1), and hosts with `vm.memfd_noexec=2` require an explicit execution policy.
- **Tradeoffs**: Copied pages consume app memory, and hosts predating the seal pay for one failed syscall per creation.
- **Watch out**: Callers must use these memfds as data, and names longer than 249 bytes return `EINVAL` after both attempts.
- **Source**: c008749, d2a4e202

### D20: Socket options whose optlen is not a byte count get calls of their own
- **What**: `net::get_filter(fd, count)` allocates count × 8 bytes, passes count as optlen and returns the program's count with the instructions copied (none when count is 0), while `getsockopt` keeps reading optlen as bytes (kernel/net D27).
- **Why**: `getsockopt` sized its buffer by optlen read as bytes, which `SO_GET_FILTER`'s count of instructions broke.
- **Tradeoffs**: One function per such option.
- **Watch out**: The Android build takes `SO_GET_FILTER` from bionic's libc and is checked only by CI.
- **Source**: c65da9d

### D21: Non-destructive `madvise` hints go through `appine_hal::advise`

- **What**: `core/hal/src/lib.rs` exposes an `unsafe appine_hal::advise(ptr, len, advice)` wrapper returning raw host errnos for non-destructive host-page-aligned `madvise(2)` hints (kernel/mm D49).
- **Why**: Forwarding guest readahead and access-pattern hints needed a single HAL boundary distinct from the destructive `discard` and `remove` helpers.
- **Tradeoffs**: Callers enforce host-page alignment and non-destructive advice values rather than relying on per-hint enum wrappers.
- **Watch out**: Passing destructive advice through `advise` would bypass `discard`/`remove` edge-zeroing and copy-on-write invariants.
- **Source**: d0945a96

### D22: `Event` uses a hybrid atomic-state futex wait with lazy eventfd fallback

- **What**: `Event` pairs an `AtomicU32` state word (`SIGNALED`, `FUTEX_WAIT`, `FD_WAIT`, `FD_PINNED`, `FD_DIRTY`) with the existing eventfd so `Event::wait` parks via `SYS_futex(FUTEX_WAIT_PRIVATE/WAKE_PRIVATE)`, `Event::poll_with` arms `FD_WAIT` on stack-allocated `pollfd`s, `Event::is_signaled` avoids `ppoll`, `Event::clear` does at most one eventfd read, and `Event::fd` pins `FD_PINNED` for external pollers.
- **Why**: Looping `read()` until `EAGAIN` in `Event::clear`, calling `ppoll()` in `is_signaled`, and using eventfd plus `ppoll` for no-fd futex/sleep waits wasted host syscalls.
- **Tradeoffs**: State-bit and eventfd synchronization is more complex, and calling `Event::fd` keeps eventfd writes active for that `Event`.
- **Watch out**: Preserve `SeqCst` ordering between `Event::signal` and `wait`/`poll_with`/`fd` arming so wakeups cannot be missed across wait modes.
- **Source**: 8c591916

### D23: Socket I/O avoids unneeded `recvmsg` allocations and exposes vectored stream helpers

- **What**: `appine_hal::net` keeps `recvmsg` as a wrapper over `recvmsg_opt(..., true, ...)`, skips address and control setup when `!need_addr && control_len == 0`, uses a 512-byte stack buffer for `0 < control_len <= 512`, and adds `unsafe sendmsg_iov`/`recvmsg_iov` for direct vectored I/O.
- **Why**: `recvmsg` previously allocated peer-address and control `Vec`s even when callers needed neither, and stream I/O lacked vectored helpers for direct guest-page transfers.
- **Tradeoffs**: Expands the public `appine_hal::net` surface by three functions, and control buffers larger than 512 bytes still heap-allocate.
- **Watch out**: Callers of `sendmsg_iov` and `recvmsg_iov` must guarantee buffer pointer validity for the duration of the nonblocking host syscall.
- **Source**: 4dd64f02

### D24: `Event::wait` preserves remaining timeout on retries and `poll`/`Event::poll_with` zero caller `revents`

- **What**: `Event::wait` (D22) lazily captures a checked `Instant` deadline before parking on a non-zero timed wait to recompute remaining duration across retries, and both `Event::poll_with` and `poll` zero each caller slot's `revents` while building `pollfd`s before `poll_raw`.
- **Why**: Re-passing the full relative timeout on `rc == 0`/`EAGAIN` retries extended waits on spurious wakes, and `Event::poll_with` left stale `revents` when `ppoll` returned an error such as `EINTR`.
- **Tradeoffs**: Timed `Event::wait` calls that park pay one vDSO `Instant::now()` read (none for pre-signaled or infinite waits).
- **Watch out**: Keep `checked_add` deadline arithmetic so `Duration::MAX` timeouts cannot overflow.
- **Source**: 2a4010d6

### D25: TCP-AO key queries preserve selectors and use the caller’s record stride

- **What**: `net::get_ao_keys` passes the caller’s selectors and key capacity to `TCP_AO_GET_KEYS` and returns packed records, the host record size and the total match count, including for count-only requests.
- **Why**: This socket option takes the record stride in `optlen` and the key count in `optval`, so the generic byte-length wrapper in D20 loses query information.
- **Tradeoffs**: The wrapper caps aggregate key storage at 1 MiB and returns `ENOBUFS` if the requested results exceed it.
- **Watch out**: Revisit the kernel caller’s 512-byte `TCP_AO_OPT_MAX` if Linux extends its key record beyond that size.
- **Source**: 390d1d60

### D26: `net::interfaces` deduplicates names and reads indices from `AF_PACKET` `sll_ifindex`

- **What**: `appine_hal::net::interfaces` deduplicates `ifaddrs` entries by borrowed interface name, populates `index` from `AF_PACKET` `sockaddr_ll::sll_ifindex`, and falls back to `if_nametoindex` once after `freeifaddrs` only for interfaces lacking an `AF_PACKET` entry.
- **Why**: Calling `libc::if_nametoindex` (socket, ioctl, and close) on every `ifaddrs` node without deduplicating names multiplied host syscalls across multi-address interfaces.
- **Tradeoffs**: Depends on `AF_PACKET` entries appearing for standard Linux and Android links, with a small post-loop fallback scan when absent.
- **Watch out**: An unusual host reporting a stale `sll_ifindex` would diverge from `if_nametoindex`, which the unit test checks against `if_nametoindex`.
- **Source**: b0e174f1

### D27: Host CPU sysfs presence probes check readability without reading files to EOF

- **What**: `appine_hal::cpu_sysfs_readable(cpu, path)` returns `true` for directories via `metadata` and verifies regular-file readability with `File::open` plus a 1-byte stack `read`.
- **Why**: Probing host CPU sysfs presence through `cpu_sysfs` allocated a `Vec<u8>` and read the full file to EOF on every directory entry check.
- **Tradeoffs**: Adds one small public helper to `appine-hal` alongside `cpu_sysfs`.
- **Watch out**: Matches `cpu_sysfs().is_some()` on standard Linux and Android sysfs attributes, though a hypothetical attribute failing only after byte 1 would still fail on full read.
- **Source**: 870c9810

### D28: Asynchronous file readahead hints go through `appine_hal::fadvise`

- **What**: `core/hal/src/lib.rs` exposes `pub fn fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> Result<(), i32>` forwarding `libc::posix_fadvise` across Android bionic and Linux glibc hosts and returning raw positive host errnos on non-zero return.
- **Why**: `kernel/store` needed a cross-target wrapper to hint asynchronous `meta.db` readahead without duplicating unsafe `libc` calls.
- **Tradeoffs**: Relies on host kernel best-effort handling of `POSIX_FADV_WILLNEED` rather than guaranteeing pages are resident before the first query.
- **Watch out**: Host filesystems or kernels that ignore `posix_fadvise` turn warmup into a harmless no-op without affecting correctness.
- **Source**: 3fb3c170

### D29: Host-bridged `SCM_RIGHTS` and raw poll wakeups use `OwnedFd` helpers instead of `Event`

- **What**: Add `dup_owned`, `pipe_nonblock`, and `eventfd_nonblock` returning `OwnedFd` in `core/hal/src/lib.rs` to match the raw non-blocking `eventfd` pattern used by ALSA PCM streams.
- **Why**: Host-bridged `SCM_RIGHTS` and display connection wakeups need leak-safe owned host descriptors and kernel-atomic non-blocking `eventfd` wakeups that draining a raw fd cannot lose the way `appine_hal::Event`'s hybrid atomic state bit (D22) would.
- **Tradeoffs**: Expands `core/hal`'s public surface by three thin Linux/Android wrappers alongside `dup` and `Event`.
- **Watch out**: Future display or host backends exposing a raw wakeup fd for direct kernel polling must use `eventfd_nonblock()` rather than `appine_hal::Event`.
- **Source**: 7ed6797e

### D30: Residency/swap scans use 4 KiB stack buffers and `host_swap_bytes` reads `/proc/self/status`

- **What**: `core/hal/src/lib.rs` adds `status_file`, `read_status`, `status_kb_field`, and `host_swap_bytes() -> Option<u64>` (returning `None` if `VmSwap:` is missing or unreadable), and adds 4 KiB stack buffers to `resident_pages` (up to 4096 host pages) and `swapped_pages` (up to 512 host pages) with bounded 64K-page heap chunks above.
- **Why**: Frequent `/proc/<pid>/status` polling allocated a heap `Vec` on every `resident_pages`/`swapped_pages` span under the BKL and lacked a way to query host `VmSwap` without scanning every VMA in `/proc/self/pagemap`.
- **Tradeoffs**: Uses 4 KiB of host stack during `mincore`/`pagemap` calls and caps the `/proc/self/status` read buffer at 4096 bytes.
- **Watch out**: If a future host kernel expands `/proc/self/status` past 4096 bytes before `VmSwap:`, `host_swap_bytes()` returns `None` and falls back to `pagemap`, losing the fast path rather than misreporting zero swap.
- **Source**: 363206a6

## Superseded

- ~~Other hosts keep fallbacks so that they at least compile (design doc §3, round 07)~~ → replaced by **D1** in 7c5e636 (2026-11-08)
- ~~Other hosts read random bytes from `/dev/urandom` (D9, 9e72dbb)~~ → replaced by **D1** in 7c5e636 (2026-11-08)
- ~~Linking `libandroid` at startup for Android DNS under D2 (round 07)~~ → replaced by **D2** in 86d7523c (2026-11-21, implicit refinement).
- ~~D19 always created host memfds with plain `MFD_CLOEXEC` (c008749)~~ → replaced by **D19** in d2a4e202 (2026-11-29).
- ~~Blocking per-query Android DNS wait in D2 (86d7523c)~~ → replaced by **D2** in f14ba567 (2026-12-13)
- ~~Cancelling Android DNS descriptors on `POLLHUP`/`POLLERR` instead of calling `android_res_nresult` (f14ba567)~~ → replaced by **D2** in c2cc3357 (2026-12-16, no SUPERSEDES declared)
