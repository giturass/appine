# kernel/ns Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/ns.md` for the paired decision history (decisions from before the split are D12, D13, D28, D40 and the id-map half of D32 in `.agents/decisions/kernel/process.md`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 6 confirmed, 3 partial + 1 refuted patched)

## Responsibilities

Implements all eight Linux namespaces (`mnt`, `user`, `pid`, `uts`, `ipc`, `net`, `cgroup`, `time`): `NsProxy` (`uts`, `ipc`, `net`, `cgroup`, `time`, `time_for_children`), `FsContext`-scoped `MntNs` (`unique_ns_id`), `ThreadGroup`-scoped `PidNs` (`pid_ns_children`, `memfd_noexec` scope), and `Cred`-scoped `UserNs`; per-(user_ns, euid) `Ucounts` limits; `clone`/`unshare`/`setns` validation and commit; `PidNs` global<->local PID tables; `UserNs` ID maps, `setgroups`, `mq_max`, and capability scoping; `TimeNs` clock offsets and vDSO stub patching; and nsfs/`PIDFD_GET_*_NAMESPACE` ioctls. Root: `core/kernel/src/{nsproxy,pidns}.rs`, `UserNs`/`IdMap` + caps in `cred.rs`, `syscall/ns.rs`, `unshare`/clone hooks in `syscall/proc.rs`, `TimeNs` offset helpers in `syscall/misc.rs`, and `/proc` sysctls in `pseudo.rs`.

## Key types

- `nsproxy::NsProxy` — task `Rc` bundle (`UtsNs`, `IpcNs`, `NetNs`, `CgroupNs`, `TimeNs` `time`, `TimeNs` `time_for_children`).
- `UtsNs` (`hostname`/`domainname` + poll counters), `IpcNs` (`dead: Rc<Cell<bool>>` set on `Drop` so `Kernel::ipcs` reaps orphaned namespaces), `CgroupNs`, `TimeNs` (monotonic/boottime offsets, `frozen`), `NetNs`, `NsRef`.
- `nsproxy::{Counted, Ucounts}` — live weak-ref namespace counts per `(user_ns_id, euid)` chain + `max_*_namespaces`.
- `pidns::PidNs` — `parent`, `level` (`0..=32`), `owner`, `memfd_noexec` (`0..=2`), global<->local `Tid` maps, `next` (`RESERVED_PIDS = 300`), `reaper`, `dead`.
- `cred::{UserNs, IdMap}` — `parent`, `level` (`0..=33`), `owner`, `uid_map`/`gid_map` (max 340 extents), `setgroups`, `parent_could_setfcap`, `mq_max`.
- `syscall::ns::NsSet` — validated target set for multi-namespace `setns`.

## Public entry points

- Syscalls: `unshare` (97), `setns` (268), `ns::ioctl` & `ns::pidfd_ioctl` (via `fs::ioctl`), `do_clone` `CLONE_NEW*`.
- Internal: `syscall::ns::{find, new_user_ns, new_pid_ns, new_mnt_ns, new_cgroup_ns, check_counts, count, chrooted}`, `PidNs::{init, child, memfd_noexec_scope, set_memfd_noexec_scope, register_with_max, unregister, vnr, find, members, is_ancestor_of, levels_from, set_last_pid, last_pid}`, `TimeNs::{offset, offsets_ns}` / `misc::{expiry_in_ns, to_host_clock, add_offset}`, `Cred`/`UserNs` id/cap methods.
- Procfs/sysctl (`pseudo.rs`): `/proc/<pid>/ns/*`, `uid_map`, `gid_map`, `setgroups`, `timens_offsets`, `ns_last_pid`, `max_*_namespaces`, `memfd_noexec`.

## Data flow / lifecycle

### `clone`, `unshare`, `Ucounts` and `setns`

- `unshare` expands `CLONE_NEWUSER -> THREAD|FS`, `VM -> SIGHAND`, `SIGHAND -> THREAD`, `NEWNS -> FS`, rejecting shared `THREAD|SIGHAND|VM` (`EINVAL`). `new_user_ns` checks `parent.level <= 32` (`ENOSPC`), `Ucounts`, `!chrooted` (`EPERM`), mapped `euid`/`egid`, captures `setfcap`/`mq_max`, enters `UserNs`. Other `CLONE_NEW_*` require resulting `CAP_SYS_ADMIN` + `Ucounts`. `unshare` runs all fallible allocations (`new_pid_ns`, `nr_open` `CLONE_FILES`, `new_net_ns`) before atomic commit (`leave_undo`, `fast_changed`). `CLONE_NEWTIME` updates `time_for_children` (entered on non-`CLONE_VM` `clone` or `execve`).
- `Ucounts::check` purges dropped weak refs (cleaning dead `UserNs` limits) and checks every `(owner, euid)` ancestor (`threads_max/2` in `INIT_USER_NS`, `i32::MAX` elsewhere).
- `setns` accepts nsfs fd (`nstype == 0 || match`) or `Pidfd` (`nstype != 0`, `CLONE_NEW_MASK`, live task, `may_ptrace`), validates all targets in Linux order (allowing shared `FsContext` only on multi-flag pidfd `setns`), then commits (`user` sets `dumpable` to `fs.suid_dumpable` and clears `pdeathsig` when `!cred.caps_subset_of(&old)` on privilege gain; `mnt` copies `FsContext` if shared + `fast_changed`; `time` freezes `TimeNs`, calls `vdso_syscalls`, `fast_changed`).

### `UserNs`, `PidNs`, `TimeNs` and ioctls

- Internal PIDs/UIDs/GIDs are global; `uid_out`/`gid_out` map via `UserNs` (`OVERFLOW_ID = 65534` unmapped). `uid_map`/`gid_map` accept one `< 4096` B write at offset 0 (requiring `opener` `CAP_SETUID`/`CAP_SETGID` in parent + `CAP_SYS_ADMIN` in `ns` + `opener` in `ns` or parent, or single self-mapping—requiring `setgroups == "deny"` for `gid_map`—plus `CAP_SETFCAP` for parent UID 0; calls `fast_changed()`).
- `PidNs::register_with_max` allocates local PIDs in `ns` and non-init ancestors (`RESERVED_PIDS = 300`, `dead -> ENOMEM`); `memfd_noexec_scope` takes ancestor `max` (`set_memfd_noexec_scope >= parent`). `TimeNs` offsets monotonic clocks (`1,4,6`) and boottime clocks (`7,9`) via `add_offset`/`to_host_clock`.
- `ns::ioctl`: `NS_GET_{USERNS,PARENT,NSTYPE,OWNER_UID}`, `NS_GET_MNTNS_ID`, `NS_GET_{PID,TGID}_{FROM,IN}_PIDNS`, `NS_MNT_GET_{INFO,NEXT,PREV}` (`MNT_NEXT`/`MNT_PREV` check init `pid_ns` + `CAP_SYS_ADMIN` before fd/size check, extensible `_IOC_SIZE >= 16`), `NS_GET_ID -> ENOTTY`. `pidfd_ioctl`: 10 `PIDFD_GET_*_NAMESPACE` (`arg == 0`, live + `may_ptrace_fs`, O_RDONLY CLOEXEC), unknown -> `ENOTTY`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process` (clone/dispatch/`fast`), `kernel/exec`, `kernel/time`, `kernel/files` (`memfd_create`), `kernel/{procfs,sysctl}`, `kernel/{mount,cred,signal,unix}`.

### Outbound

- `kernel/{mount,vfs,netns,nft,ipc,cgroup,cred,mm,files,process,signal}` (`vdso_syscalls` in `kernel/mm`).

## Invariants and gotchas

- Kernel PIDs and IDs are always global internally; translation happens only at syscall, procfs, and signal boundaries.
- Mutations to `MntNs`, active `TimeNs`, `uid_map`, or `gid_map` MUST call `fast_changed()`.
- `unshare` must finish all fallible checks/allocations before committing any task/group/fs/cred mutation.
- Pidfd `setns` with `CLONE_NEWNS` + other flags supports shared `FsContext` by cloning a private `FsContext` in `commit`.
- `IpcNs::drop` sets `dead` so nsfs/mount-pinned IPC namespaces still reap on final drop.

## Open questions

None.
