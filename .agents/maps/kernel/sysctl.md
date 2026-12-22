# kernel/sysctl Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/sysctl.md` for the paired decision history (pre-split decisions are D16, D22 and the sysctl parts of D8, D9, D15, D21, D25, D28 and D31 in `.agents/decisions/kernel/procfs.md`).
>
> Verified: 2026-12-21 (full refresh: 14 claims independently verified — 9 confirmed, 5 partial patched, 0 refuted; 2 confirmed bugs recorded below)

## Responsibilities

`kernel/sysctl` (`/proc/sys` portions of `core/kernel/src/pseudo.rs`) exposes the guest's `/proc/sys` tree: fixed and dynamic path classification, lookup/I/O namespace scoping, modes and mapped ownership, `proc_sys_permission` and write capability gates, snapshot formatting, and write handlers.

Outside: shared `Pseudo`/`View`/snapshot plumbing (`kernel/procfs`), `netconf::SYSCTLS` and per-device net configuration (`kernel/netns`), open file/VFS dispatch (`kernel/files`, `kernel/vfs`), rtnetlink notifications (`kernel/netlink`), and backing state (`kernel/{ipc,ns,cred,mm,seccomp,fuse,tty,unix,inotify,aio,locks,pipe,mount}`).

## Key types

- `PseudoNode::Static(&'static [u8])` — fixed `/proc/sys` dirs (20 `sys/*/`), global leaves, `sys/user/max_*_namespaces` (8), `sys/vm/memfd_noexec`, and 42 `RECORDED` leaves (unpinned).
- `PseudoNode::NetStatic(&'static [u8], PinnedNet)` — 6 fixed netns leaves (`bridge/bridge-nf-call-iptables`, `core/somaxconn`, `ipv4/ip_forward`, `ipv4/ip_local_port_range`, `ipv4/ip_unprivileged_port_start`, `ipv4/ping_group_range`) pinned to lookup `NetNs`.
- `PseudoNode::NetSysctl(&'static str, PinnedNet)` — `netconf::SYSCTLS` row pinned to lookup `NetNs` with per-ns strings in `NetConf::sysctls`.
- `PseudoNode::NetConf(bool, ConfDir, &'static [u8], PinnedNet)` — IPv4 (`false`, `NET_CONF4`) or IPv6 (`true`, `NET_CONF6`) `conf/<dir>` dir (`name == b""`) or knob (`name != b""`) pinned to lookup `NetNs`.
- `PseudoNode::IpcSysctl(&'static [u8], PinnedIpc)` — 12 IPC-ns leaves (5 `sys/fs/mqueue/*`, 7 SysV `sys/kernel/*`) pinned to lookup `IpcNs`.
- `PseudoNode::UtsSysctl(&'static [u8], PinnedUts)` — `sys/kernel/{hostname,domainname}` pinned to lookup `UtsNs`, with independent event counters.
- `PseudoNode::PidSysctl(&'static [u8], PinnedPid)` — `sys/kernel/ns_last_pid` pinned to lookup active `PidNs` (`k.pid_ns_of(tgid)`), independent of procfs mount.
- `PinnedNet` / `PinnedIpc` / `PinnedUts` / `PinnedPid` — `Rc<Ns>` wrappers (`pinned_ns!`) comparing/hashing strictly by immutable namespace `id`.
- `SysctlKind<'a>` — permission/ownership tag (`Generic`, `UserLimit`, `Net(Option<&'a UserNs>)`, `Ipc(&'a UserNs)`) implementing `proc_sys_permission`.
- `SysctlWrite<'a>` — write-position classifier (`Advance`, `Unsigned`, `Ipv6Fixup`, `Bitmap(&'a PinnedNet)`).
- `Kernel::sysctls` — `BTreeMap<&'static [u8], i64>` sparse override map backing `RECORDED`.

## Public entry points

- `View` (`impl Pseudo`): `lookup`, `parent`, `name`, `kind`, `missing_path`, `searched`, `readdir`, `stat`, `writable`, `unwritable_error`, `open_unwritable`, `pollable`, `poll_event`, `has_iter`, `unreadable`, `content`, `write`, `is_sysctl_write`.
- Crate-visible helpers: `sysctl_kind(node)`, `SysctlKind::permission(cx, cred, st, mask)`, `RECORDED` (42 rows), `recorded_value(k, path)` (override or default; panics if absent), `NET_CONF4`, `NET_CONF6`, `ns_root_owner(owner)`.

## Data flow / lifecycle

### Fixed tree, lookup, and namespace scoping

- `STATIC` holds 133 `sys/*` paths (plus 4 `sysvipc/`): 20 dirs (`sys/`, `debug/`, `dev/`, `dev/tty/`, `fs/`, `fs/{inotify,mqueue}/`, `kernel/`, `kernel/{random,seccomp}/`, `net/`, `net/{bridge,core,ipv4,ipv4/conf,ipv6,ipv6/conf,unix}/`, `user/`, `vm/`), 6 `NetStatic`, 12 `IpcSysctl`, 2 `UtsSysctl`, 1 `PidSysctl`, and 92 `Static` leaves (42 `RECORDED` incl. `PROTECTED_{FIFOS,REGULAR}`, 8 `user/max_*_namespaces`, `vm/memfd_noexec`, 41 global leaves).
- Absent entries: `fs/file-nr`, Yama, `kernel/io_uring_{disabled,group}` (`io_uring` returns `ENOSYS`); `kernel/osrelease` reports `6.12.0-appine`; `user/max_*_namespaces` covers `cgroup`, `ipc`, `mnt`, `net`, `pid`, `time`, `user`, `uts`.
- `View::lookup` handles `NET_CONF4`/`NET_CONF6` via `netdev::conf_dir_by_name(&net, name)` without cloning the full interface list (`conf_dirs`), cloning only `Rc<NetNs>` and `Arc<[Interface]>`/`Rc<RefCell<Dev>>` handles for `all`, `default`, or interface index via `host_interfaces()` / `ns.lo` / `devs(ns)` and pinning `NetConf(v6, dir, b"", PinnedNet(net))`.
- Under other `Static` dirs, `lookup` checks `STATIC` via `static_node` (pinning `NetStatic`, `IpcSysctl`, `UtsSysctl`, `PidSysctl` leaves while leaving dirs unpinned `Static`), then under `sys/net/<subdir>/` falls back to `netconf::sysctl(&full, net.host_net.is_none())` -> `NetSysctl` (hiding 5 `only = true` core entries outside init netns).
- Under `NetConf(v6, dir, b"", net)`, `lookup` checks `conf_dir_exists_in(&net.0, *dir)` (`netdev::has_interface` for `ConfDir::Dev(i)`) and `netconf::table(*v6)`; `kind` re-checks `conf_dir_exists_in` (`ENOENT` if vanished).
- `parent` maps `NetConf` knobs to their `NetConf` dir, `NetConf` dirs to unpinned `Static(NET_CONF4 | NET_CONF6)`, and `NetStatic`/`NetSysctl`/`IpcSysctl`/`UtsSysctl`/`PidSysctl` to unpinned `Static` dirs; `name` returns `b"?"` if a pinned `Dev(i)` vanished.
- `missing_path` suppresses missing-path stub counts for unknown interfaces under `NET_CONF{4,6}` and normalizes unknown knobs under `NetConf` dirs to `/proc/sys/net/ipv{4,6}/conf/<interface>/<name>`.
- Unpinned `Static` dirs (`sys/net/*/`, `sys/fs/mqueue/`, `sys/kernel/`, `sys/user/`) resolve children in the caller's current namespace across `unshare`/`setns`; `getdents64` caches entries in `FileKind::Directory::entries` until `lseek(0)`.
- `readdir` lists `NET_CONF{4,6}` via `netdev::conf_dirs(&net)` (cloning sorted interfaces), other `sys/net/` dirs from `STATIC` + `netconf::SYSCTLS` (`init || !only`), and `NetConf` dirs via `netconf::table(*v6)` (defaulting kind to `S_IFREG` via `.unwrap_or` on `ENOENT` without checking `conf_dir_exists_in`).
- `stat`/`node_ino`/`ino_of` hash `PseudoNode`: pinned variants get distinct inodes per namespace ID, whereas `Static` leaves (`user/max_*_namespaces`, `vm/memfd_noexec`) share one inode and resolve `opener.user_ns.id` or active `PidNs` at I/O time.

### Ownership, modes, and open/access permissions

- `stat` sets `0o555` on dirs, `netconf::SYSCTLS` mode on `NetSysctl` (`0o600` `tcp_fastopen_key`, `0o444` read-only, else `0o644`), `RECORDED` mode on recorded `Static` (`0o200` `drop_caches`, `0o600` `mmap_rnd*_bits`, else `0o644`), `0o644` on other `writable` leaves, `0o444` on read-only leaves (`size = 0`, `Fs::Proc`).
- `stat` owner: `Net(Some(owner)) | Ipc(owner)` use `ns_root_owner(owner)` (mapping UID 0 and GID 0 independently via `owner`, fallback `0`), `Net(None)` (unpinned `sys/net/*` dirs) uses `ns_root_owner(&ps.ns().net.owner)`, and `Generic`/`UserLimit` use `owner_of` -> `(0, 0)`.
- `searched` returns `None` for `/proc/sys` dirs (unrestricted traversal); `O_PATH` skips `open_pseudo`.
- `open_pseudo` (`mask = open_mask(flags) | (O_TRUNC -> MAY_WRITE)`) and `faccessat`/`faccessat2` (`Vfs::access` returns `None` for `Pseudo`; `amode == 0` succeeds post-lookup) share `sysctl_kind` and `SysctlKind::permission` (`proc_sys_permission`).
- Without `AT_EACCESS`, `faccessat` passes `cred.for_access()`, setting `fsuid`/`fsgid` to `ruid`/`rgid` and `cap_effective` to `cap_permitted` (if `ruid == root_uid()`) or `0` without changing `euid`/`egid`/`groups`; `SysctlKind::permission` inspects `euid`/`egid`/`groups` and adjusted capabilities.
- `SysctlKind::permission` denies `MAY_EXEC` (`EACCES` even for root) on regular files (`S_IFREG`) — not on sysctl directories (`S_IFDIR`, mode `0o555`) — gives `UserLimit` `MAY_READ | MAY_WRITE` if `cred.capable_here(cap::SYS_RESOURCE)` else `MAY_READ`, checks `Ipc` against `(st.uid, st.gid)` and `Net`/`Generic` against `(0, 0)` (`euid == uid` or `Net` `ns_capable(owner, CAP_NET_ADMIN)` -> owner; `egid == gid` or `groups` -> group; else other), with no `CAP_DAC_OVERRIDE`/`CAP_DAC_READ_SEARCH` bypass.
- `open_pseudo` also checks `EROFS` on read-only mounts and `open_unwritable` (`EACCES` for non-`writable` sysctls; `unwritable_error` returns `None`); `drop_caches` (`0o200`) denies read opens (`EACCES`), and reading a write-only fd fails `EBADF` before `local_read`'s `unreadable` (`EINVAL`).

### Descriptor I/O, write gating, and notifications

- `open_pseudo` saves `opener` and takes one `fresh` `content()` snapshot; `drop_caches` opens empty, `vm/memfd_noexec` opens `fresh = false`, and failed `NetConf` `content()` (unset `stable_secret` `EIO` or removed `Dev(i)` `ENODEV`) opens `fresh = false` with empty data, deferring errors to reads at 0.
- Zero-byte reads leave snapshots untouched (succeeding on unset `stable_secret`); nonempty reads at 0 consume `fresh` once (else regenerate via current task + `opener`, or active `PidNs` for `memfd_noexec`), while nonzero offsets slice cached bytes (`memfd_noexec` returns `0` EOF at `pos != 0`).
- All sysctl leaves return `true` from `pollable`, `has_iter` (native AIO `read_iter`/`write_iter`, checking `EBADF` before `has_iter`), and `is_sysctl_write` (routing to `write_sysctl_iov`).
- `write_sysctl_iov` checks `f.writable()` (`EBADF`), checks `euid != 0` -> `EPERM` for `vm/memfd_noexec` pre-copy, and gathers up to `0x7ffff000` B retaining `<= PAGE_SIZE - 1` (`4095`) B (tail fault fails whole write); all-empty `writev` returns `0` in `vectored_inner`.
- Successful `write_proc` clears `fresh`; `write_proc` wraps `NetConf(true, _, b"disable_ipv6", net)` with `rtnl_snapshot_ns` before and `rtnl_notify_ns` after `pseudo::write` when a `NETLINK_ROUTE` socket in `net` subscribes (calling `rtnl_notify_ns` even on error).
- `pseudo::write` checks capabilities pre-offset: `vm/memfd_noexec` needs `euid == 0 && ns_capable(&pid_ns.owner, CAP_SYS_ADMIN)`, `vm/mmap_min_addr` needs initial `CAP_SYS_RAWIO`, `kernel/{dmesg_restrict,kptr_restrict,tainted,unprivileged_bpf_disabled}` need initial `CAP_SYS_ADMIN` (`EPERM`); `actions_logged` checks initial `CAP_SYS_ADMIN` inside `set_actions_logged` at `pos == 0 && !data.is_empty()`.
- `SysctlWrite`: `Static(MEMFD_NOEXEC)` handles writes early before the `SysctlWrite::Advance` branch (advancing `pos` by `written` rather than unconditionally by `count`); `Bitmap` (`ip_local_reserved_ports`) applies at any offset and advances `pos` by `written`; `Ipv6Fixup` (IPv6 non-`Default` `forwarding`, `ignore_routes_with_linkdown`) applies at 0, returns `min(count, 1)`, preserves `pos`; `Unsigned` (IPv4 outside `Advance`/`Bitmap`, core `txrehash`/2 `xfrm_aevent_*`, IPv6 `addr_gen_mode`/`ra_defrtr_metric`/`ioam6_*`/`ndisc_evict_nocarrier`, `pipe-max-size`, etc.) preserves `pos` when `pos == 0` and advances by `count` at nonzero offsets; `Advance` (rest, `NetStatic`, `IpcSysctl`, `UtsSysctl`, `PidSysctl`) applies nonempty at 0 and always advances `pos` by `count`.
- `UtsSysctl` attaches `ProcEvent::mounts` (`{hostname,domainname}_event`); ordinary sysctls poll ready for read/write, while UTS sysctls report `POLLIN|POLLRDNORM` plus `POLLPRI|POLLERR` when `seen != counter` (bumped by nonempty writes at 0 or `sethostname`/`setdomainname` even if unchanged, cleared on poll ack).

### Global and namespace value handlers

- Numeric parsers trim ASCII whitespace and return `EINVAL` on invalid syntax, arity, or out-of-range inputs (`netconf::parse_int` accepts optional `+`/`-` signs).
- `fs/{aio-max-nr,aio-nr,lease-break-time}`: `aio-max-nr` (`65536`) and `lease-break-time` (`45`) accept full `u64`; read-only `aio-nr` reports live charge (`0` initially).
- `fs/inotify/{max_queued_events,max_user_instances,max_user_watches}`: initial `16384`, `128`, `1048576`; accept `0..=INT_MAX` (`max_queued_events` captured by new instances).
- `fs/{mount-max,nr_open,pipe-max-size}`: `mount-max` (`100000`) accepts `1..=INT_MAX` into `k.mount_max` (`ENOSPC` in `plan_attach`); `nr_open` (`1048576`) accepts `64..=1048576`; `pipe-max-size` (`1 MiB`) accepts `0..=2^31` rounded up to a power of two (minimum `4096`).
- `fs/{protected_symlinks,protected_hardlinks}`: both start at `1` and accept `0..=1`.
- `kernel/threads-max` and `kernel/pid_max`: `threads-max` initializes to `max(20, min(physical_MiB_or_4096, host_fd_limit / 2))` and accepts `20..=0x3fffffff` (existing rlimits keep their values); `pid_max` (`4194304`) accepts `max(301, 8 * min(host_cpus().len(), 64))..=4194304` (first sample caps at 64 host CPUs) as exclusive PID/TID upper bound.
- `kernel/ns_last_pid`: reads allocator cursor minus one; writes accept `0..=pid_max` (initial namespace clamps next candidate to `2..=pid_max`; child sets it to `input + 1`).
- `user/max_*_namespaces`: unwritten limit defaults to `min(threads_max / 2, INT_MAX)` in init user ns and `INT_MAX` in children; accepts `0..=INT_MAX` targeting `opener.user_ns.id` in `Kernel::ucounts`.
- `vm/{max_map_count,mmap_min_addr,overcommit_memory}`: process-wide atomics (`65530`, `32768`, `0`) accepting `0..=INT_MAX`, full `u64`, and `0..=2` (`overcommit_memory == 1` skips fork commit check).
- `vm/memfd_noexec`: global-root `0o644` leaf whose effective scope is `max(local, ancestors)` (initially `0`, inherited by children); at `0` with nonempty input `memfd_scope_input` skips leading/trailing whitespace/`0xa0` padding around a `' '`/`'\t'`/`'\n'`-terminated base-zero token (rejecting `+`, immediate non-space/tab/newline whitespace `0xa0`/`\r`/`\x0b`/`\x0c` right after the token, and tokens `>= 21` B) and `PidNs::set_memfd_noexec_scope` enforces `parent_scope..=2` (`EINVAL`), while nonzero-offset or empty scalar writes store current effective scope locally; scope `1` adds exec seal by default, scope `2` rejects executable creation with `EACCES`.
- `dev/tty/legacy_tiocsti`: starts `0`, parses signed `i32` (nonzero reads back as `1`); `TIOCSTI` returns `EIO` on hung-up tty, `EIO` without initial `CAP_SYS_ADMIN` when disabled, and `EPERM` on master or non-controlling tty when enabled.
- `kernel/{hostname,domainname}`: defaults `localhost` and `(none)`, strips one trailing LF, stores up to 64 raw bytes (rejecting longer inputs); child UTS namespaces copy names with fresh event counters.
- `kernel/{core_pattern,core_uses_pid,modprobe}`: defaults `core`, `0`, `/sbin/modprobe`; `core_pattern` strips one trailing LF and truncates to 127 bytes, `core_uses_pid` converts `i64` to Boolean, and `modprobe` stores up to 255 bytes before LF or NUL.
- `kernel/{tainted,panic,dmesg_restrict,unprivileged_bpf_disabled}`: defaults `0, 0, 0, 2`; `tainted` ORs bits `0..=18` of `u64`, `panic` stores `i32`, `dmesg_restrict` accepts `0..=1`, and `unprivileged_bpf_disabled` accepts `0..=2` (changing away from `1` returns `EPERM`).
- `kernel/printk` and `kernel/printk_devkmsg`: `printk` (`7 4 1 7`) requires valid UTF-8 across the prefix and replaces up to 4 leading `i32`s on ASCII whitespace (failing on bad first token, stopping on later bad token); `printk_devkmsg` (`ratelimit`) matches `on`/`off`/`ratelimit` within 9 bytes before LF/NUL requiring `total_len == kw_len + 1`.
- `kernel/seccomp/actions_logged` and `actions_avail`: `actions_logged` starts with all available actions except `allow`, splits before LF/NUL on literal spaces stopping at the first empty token, rejects unknown names or `allow`, and replaces the mask; `actions_avail` is read-only.
- IPC (`IpcSysctl`): SysV `kernel/{msgmax,msgmnb,msgmni,sem,shmmax,shmall,shmmni}` (`8192`, `16384`, `32000`, `[32000, 1024000000, 500, 32000]`, `U64_MAX - 2^24`, `U64_MAX - 2^24`, `4096`) take 1 `u64` (4 for `sem`, `0` allowed, `msgmax`/`msgmnb`/`sem[0..3] <= INT_MAX`, `msgmni`/`shmmni`/`sem[3] <= 32768`); POSIX `fs/mqueue/{queues_max,msg_default,msg_max,msgsize_default,msgsize_max}` (`256, 10, 10, 8192, 8192` per new IPC ns) route through `mqueue::Limits::set` (`msg_*` `1..=65536`, `msgsize_*` `128..=16777216`, `queues_max` `i32::MIN..=i32::MAX` using unsigned 32-bit count on queue creation; new queue defaults capped by maxima).
- Read-only global leaves: `fs/file-max` (`I64_MAX`), `fs/pipe-user-pages-{hard,soft}` (`0`, `16384`), `kernel/cap_last_cap` (`40`), `kernel/ngroups_max` (`65536`), `kernel/sched_rr_timeslice_ms` (`100`), `kernel/ostype` (`Linux`), `kernel/version` (`#1 SMP PREEMPT appine`), `kernel/random/{entropy_avail,poolsize}` (`256`), `kernel/random/boot_id` (fixed per boot), `kernel/random/uuid` (generated per content snapshot).

### Recorded limits (RECORDED)

- All 42 `RECORDED` entries use signed decimal `i64` parsing (`netconf::parse_int`) stored in `Kernel::sysctls`; modes are `0o644` except `vm/drop_caches` (`0o200`) and `vm/mmap_rnd{,_compat}_bits` (`0o600`), where `I = INT_MAX`, `L = I64_MAX`, `H = floor(L / 250)`.
- `I32_MIN..=I`: `debug/exception-trace` (`0`), `kernel/core_pipe_limit` (`0`), `kernel/panic_on_oops` (`0`), `kernel/perf_event_mlock_kb` (`516`), `kernel/perf_event_paranoid` (`2`), `kernel/randomize_va_space` (`0`), `kernel/sysrq` (`1`), `vm/dirty_writeback_centisecs` (`500`), `vm/overcommit_ratio` (`50`).
- `0..=65535` and `0..=2`: `fs/overflowgid` (`65534`), `fs/overflowuid` (`65534`), `kernel/overflowgid` (`65534`), `kernel/overflowuid` (`65534`), `kernel/perf_event_max_contexts_per_stack` (`8`); `fs/protected_fifos` (`1`), `fs/protected_regular` (`2`), `fs/suid_dumpable` (`0`), `kernel/kptr_restrict` (`0`).
- Small Booleans and scheduling/hung-task limits: `0..=1` `kernel/{hung_task_all_cpu_backtrace,hung_task_panic,sched_schedstats}` (`0`); `0..=4194304` `kernel/hung_task_check_count` (`4194304`); `0..=H` `kernel/{hung_task_check_interval_secs,hung_task_timeout_secs}` (`0, 120`); `-1..=I` `kernel/{hung_task_warnings,sched_rt_runtime_us}` (`10, 950000`); `1..=1` `kernel/modules_disabled` (`0`).
- Perf, VM, and cache controls: `0..=100` `kernel/perf_cpu_time_max_percent` (`25`), `vm/{dirty_background_ratio,dirty_ratio}` (`10, 20`); `1..=I` `kernel/{perf_event_max_sample_rate,sched_rt_period_us}` (`100000, 1000000`); `0..=655360` `kernel/perf_event_max_stack` (`127`); `1..=L` `vm/dirty_background_bytes` (`0`); `8192..=L` `vm/dirty_bytes` (`0`); `0..=I` `vm/dirty_expire_centisecs` (`3000`); `1..=4` `vm/drop_caches` (`0`); `18..=33` `vm/mmap_rnd_bits` (`18`); `11..=16` `vm/mmap_rnd_compat_bits` (`11`); `0..=31` `vm/page-cluster` (`3`); `0..=200` `vm/swappiness` (`60`); `1..=3000` `vm/watermark_scale_factor` (`10`).
- Six recorded controls have active consumers: nonzero `debug/exception-trace` enables unhandled-exception reports (Android seeds `1` at boot), `fs/suid_dumpable` governs cred/userns/exec transitions, `fs/protected_{fifos,regular}` govern sticky-directory `O_CREAT` (`1` world-writable, `2` also group-writable), `vm/dirty_writeback_centisecs` disables FUSE periodic writeback when nonpositive, and `vm/drop_caches` (`1..=4`, specifically sweeping unused FUSE nodes on `2` or `3`) triggers `vfs::fuse::drop_caches` before inserting into `k.sysctls`.

### Network tables and handlers

- `netconf::SYSCTLS` defines 159 rows (`11` core, `123` IPv4, `24` IPv6, `1` unix); host total memory sizes defaults for `tcp_ehash_entries`, `tcp_max_tw_buckets`, and `tcp_max_syn_backlog`, and modes are `0o600` (`tcp_fastopen_key`), `0o444` (both congestion-control lists, `tcp_ehash_entries`, `udp_hash_entries`), and `0o644` otherwise.
- Non-bitmap `netconf::sysctl_write` rejects invalid UTF-8 (`EINVAL`), strips trailing LF/NUL, trims text, and replaces leading `i64` slots atomically (preserving missing slots, ignoring surplus words); `sysctl_bounds` narrows `tcp_rmem` (`4096..=INT_MAX`), `tcp_rto_min_us` (`1..=INT_MAX`), `icmp_msgs_{burst,per_sec}` (`0..=INT_MAX`), `fib_multipath_hash_seed` (`u32`), `tcp_{backlog_ack_defer,shrink_window,plb_enabled}` (`0..=1`), PLB `{idle,rehash}_rounds` (`0..=31`), `cong_thresh` (`0..=256`), `suspend_rto_sec` (`0..=255`), `tcp_syn_linear_timeouts` (`0..=127`), and `udp_child_hash_entries` (`0..=65536`).
- Special `NetSysctl` handlers: `tcp_congestion_control` accepts `reno` or `cubic` (`ENOENT` otherwise); `tcp_fastopen_key` takes comma-separated keys of 4 hyphen-separated hex integers (optional `+`, `<= 8` bytes each); `ipv4/ip_local_reserved_ports` (`Bitmap`) parses base-zero ports/ranges in `0..=65535` (comma/newline-separated, trailing comma ok, newline-only clears at `0` and preserves at `> 0`, offset `0` replaces and `> 0` ORs into existing `RESERVED_PORTS`, page-truncated trailing item is excluded from `written` for retry, readback lists sorted coalesced ranges).
- `NetStatic` leaves: `bridge/bridge-nf-call-iptables` (`1`, any `i32` -> Boolean), `core/somaxconn` (`4096`, `0..=INT_MAX`), `ipv4/ip_forward` (aliases IPv4 `all/forwarding`, `0`), `ipv4/ip_local_port_range` & `ip_unprivileged_port_start` (`32768..=60999` & `1024`, ordered `1..=65535` with `low >= start` and `start` in `0..=65535`), `ipv4/ping_group_range` (init `(0, 2147483647)`, new netns `(1, 0)`; two IDs in `0..=U32_MAX - 1` mapped via writer `cred.gid_in`, reversed order stores `(1, 0)`, readback uses opener `gid_out` with `65534` for unmapped).
- New net namespaces inherit the initial netns's current IPv4 `all`/`default` settings; IPv4 `all/accept_source_route` and IPv6 `all/accept_dad` start at `0`.
- `netconf::V4` defaults (33 entries): `0` (`accept_local`, `arp_accept`, `arp_announce`, `arp_filter`, `arp_ignore`, `arp_notify`, `bc_forwarding`, `bootp_relay`, `disable_policy`, `disable_xfrm`, `drop_gratuitous_arp`, `drop_unicast_in_l2_multicast`, `force_igmp_version`, `forwarding`, `ignore_routes_with_linkdown`, `log_martians`, `mc_forwarding`, `medium_id`, `promote_secondaries`, `proxy_arp`, `proxy_arp_pvlan`, `route_localnet`, `rp_filter`, `src_valid_mark`, `tag`), `1` (`accept_redirects`, `accept_source_route`, `arp_evict_nocarrier`, `secure_redirects`, `send_redirects`, `shared_media`), `10000` (`igmpv2_unsolicited_report_interval`), `1000` (`igmpv3_unsolicited_report_interval`).
- `netconf::V6` defaults (62 entries): `1` (`accept_dad`, `accept_ra`, `accept_ra_defrtr`, `accept_ra_min_hop_limit`, `accept_ra_mtu`, `accept_ra_pinfo`, `accept_ra_rtr_pref`, `accept_redirects`, `autoconf`, `dad_transmits`, `enhanced_dad`, `ndisc_evict_nocarrier`, `router_solicitation_delay`, `suppress_frag_ndisc`), `0` (`accept_ra_from_local`, `accept_ra_min_lft`, `accept_ra_rt_info_max_plen`, `accept_ra_rt_info_min_plen`, `accept_source_route`, `accept_untracked_na`, `addr_gen_mode`, `disable_ipv6`, `disable_policy`, `drop_unicast_in_l2_multicast`, `drop_unsolicited_na`, `force_mld_version`, `force_tllao`, `forwarding`, `ignore_routes_with_linkdown`, `ioam6_enabled`, `keep_addr_on_down`, `mc_forwarding`, `ndisc_notify`, `ndisc_tclass`, `optimistic_dad`, `proxy_ndp`, `ra_honor_pio_life`, `ra_honor_pio_pflag`, `rpl_seg_enabled`, `seg6_enabled`, `seg6_require_hmac`, `use_oif_addrs_only`, `use_optimistic`, `use_tempaddr`), `64` `hop_limit`, `65535` `ioam6_id`, `4294967295` `ioam6_id_wide`, `16` `max_addresses`, `600` `max_desync_factor`, `10000` `mldv1_unsolicited_report_interval`, `1000` `mldv2_unsolicited_report_interval`, `1280` `mtu`, `1024` `ra_defrtr_metric`, `3` `regen_max_retry`, `2` `regen_min_advance`, `60` `router_probe_interval`, `4` `router_solicitation_interval`, `3600` `router_solicitation_max_interval`, `-1` `router_solicitations`, unset IPv6 address `stable_secret`, `86400` `temp_prefered_lft`, `604800` `temp_valid_lft`.
- `mc_forwarding` is read-only in both families; `netconf::check` narrows/widens `i32` writes (IPv6: `ra_honor_pio_*` `0..=1`, `addr_gen_mode` `0..=3`, `ioam6_id` `0..=65535`, `ioam6_id_wide` `0..=U32_MAX`, `accept_untracked_na` `0..=2`, `ndisc_tclass` `0..=255`, `ra_defrtr_metric` `1..=U32_MAX`, `mtu` `1280..=INT_MAX` capped by interface MTU with unset fallback to interface MTU, `stable_secret` trimmed IPv6 address).
- New devices inherit `default` values with override bits clear; IPv4 `default` writes propagate to devices lacking an individual override, while `all/forwarding` (both families) and IPv6 `all/disable_ipv6` also update `default` and all devices (`disable_ipv6` reconciles IPv6 addresses).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/procfs`, `kernel/files`, `kernel/vfs`, `kernel/poll`, `kernel/aio`, `kernel/mount`: `Pseudo` trait dispatch (`View`, `open_pseudo`, `faccessat`, `write_sysctl_iov`, `write_proc`, `getdents64`, `lseek`, `epoll_ctl`, `has_iter`, `plan_attach`), plus VFS mount maps hashing `PseudoNode` keys.
- `kernel/process`, `kernel/ns`, `kernel/exec`, `kernel/cred`, `kernel/signal`, `kernel/mm`, `kernel/cow`, `kernel/tty`: `threads-max`, `pid_max`, `ns_last_pid`, `user/max_*_namespaces`, `nr_open`, `vm/{max_map_count,mmap_min_addr,overcommit_memory}`, `vm/memfd_noexec`, `dev/tty/legacy_tiocsti`, `fs/suid_dumpable`, `debug/exception-trace`, `kernel/{tainted,dmesg_restrict,kptr_restrict,core_pattern,core_uses_pid,hostname,domainname}`.
- `kernel/pipe`, `kernel/inotify`, `kernel/locks`, `kernel/ipc`, `kernel/bpf`, `kernel/seccomp`, `kernel/fuse`: `pipe-max-size`, `inotify/max_*`, `lease-break-time`, SysV/mqueue tunables, `unprivileged_bpf_disabled`, `seccomp/actions_*`, `protected_{symlinks,hardlinks,fifos,regular}`, `dirty_writeback_centisecs`, `drop_caches`.
- `kernel/net`, `kernel/netns`, `kernel/unix`, `kernel/route`: `ip_unprivileged_port_start`, `ip_local_port_range`, `ping_group_range`, `bridge-nf-call-iptables`, `forwarding`, `route_localnet`, `disable_ipv6`, `keep_addr_on_down`, `addr_gen_mode`, `unix/max_dgram_qlen` (sampled at AF_UNIX socket/socketpair creation, default `10`).

### Outbound

- `kernel/netns` (`netconf`, `netdev`, `NetNs`): table definitions, validation, storage, and interface lookups without cloning the full interface list (`conf_dir_by_name`, `has_interface`).
- `kernel/netlink`: `rtnl_snapshot_ns` and `rtnl_notify_ns` on `NetConf` IPv6 `disable_ipv6` writes.
- `kernel/procfs`, `kernel/cred`, `kernel/ns`, `kernel/ipc`, `kernel/mm`, `kernel/seccomp`, `kernel/fuse`, `hal`: `Cred` (`for_access`, `capable`, `capable_here`, `ns_capable`, `gid_in`/`gid_out`, `UserNs` maps), `NetNs`/`IpcNs`/`UtsNs`/`PidNs`/`Ucounts`, `Ipc::{tunables,mq_limits}`, MM atomics, `seccomp`, `vfs::fuse::drop_caches`, and host CPU/memory/fd defaults.

## Invariants and gotchas

- `PinnedNet`/`PinnedIpc`/`PinnedUts`/`PinnedPid` compare and hash strictly by immutable namespace ID, relied upon by `node_ino`/`ino_of` and VFS mount maps.
- Fixed `/proc/sys/net/*/` and `/proc/sys/fs/mqueue/` directories must stay unpinned `Static` so lookups/readdir track `unshare`/`setns` (clearing cached `FileKind::Directory::entries` on `lseek(0)`).
- `SysctlKind::Net` mismatch: `stat` maps UID/GID `0` via `ns_root_owner`, whereas `SysctlKind::permission` tests `(0, 0)` plus `CAP_NET_ADMIN` in `net.owner`; by contrast `SysctlKind::Ipc` tests `(st.uid, st.gid)` (mapped `0` in `ipc.owner`), which denies global root if `0` maps non-zero.
- `SysctlKind::permission` checks `cred.euid`/`cred.egid`/`cred.groups` (not `fsuid`/`fsgid`) while `faccessat` without `AT_EACCESS` uses `Cred::for_access()`'s real-ID-adjusted `cap_effective`.
- Note on D9 naming: `.agents/decisions/kernel/sysctl.md` D9 names `pseudo::sysctl_access`, whereas current source shares `pseudo::sysctl_kind` + `SysctlKind::permission` across `open_pseudo` and `faccessat`.
- `UserLimit` (`sys/user/max_*_namespaces`) and `vm/memfd_noexec` stay `Static` (single shared inode across namespaces) and resolve `opener.user_ns.id` or active `PidNs` at I/O time.
- Scalar `write(..., 0)` enters `write_sysctl_iov`/`pseudo::write` (triggering `memfd_noexec` and `SYS_RAWIO`/`SYS_ADMIN` checks), whereas all-empty `writev` returns `0` early in `vectored_inner`; `actions_logged` checks `CAP_SYS_ADMIN` inside `write_value`, skipping `EPERM` on nonzero-offset or empty scalar writes.
- `recorded_value` panics on unknown keys; `vfs/fuse.rs` (`flush_dirty`) bypasses `recorded_value` and reads `k.sysctls` directly, duplicating the `500` default.
- `drop_caches` checks `(1..=4)` twice in `write_value` (`.trim().parse::<i64>()` for `fuse::drop_caches`, then `recorded(p)` + `netconf::parse_int` for `k.sysctls`).
- `NetStatic`/`NetSysctl` visibility (`init || !only`) applies only at `lookup`/`readdir` time; `readdir` on `NetConf` dirs does not check `conf_dir_exists_in` and falls back to `S_IFREG` if the interface vanished.

## Confirmed bugs / technical debt

- `kernel/hostname` and `kernel/domainname` store arbitrary raw bytes on write and return raw bytes via `uname`, but `pseudo::content` converts them with `String::from_utf8_lossy` (replacing non-UTF-8 bytes with `U+FFFD` replacement sequences), causing `/proc/sys` readback to diverge from `uname` on non-UTF-8 names.
- `kernel/core_pattern` and `kernel/modprobe` store raw bytes and convert with `String::from_utf8_lossy` on `/proc/sys` readback (replacing non-UTF-8 bytes with `U+FFFD` replacement sequences), while `coredump::core_name` iterates raw stored bytes so expanded core filenames can differ from sysctl readback.

## Open questions

None.

## To verify

- Exact upstream Linux 6.12 acceptance limits for `fs/aio-max-nr` and `fs/lease-break-time` remain an external parity check.
