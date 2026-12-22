# kernel/cred Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/cred.md` for the paired decision history.
>
> Verified: 2026-12-20 (full refresh: 15 claims independently verified — 13 confirmed, 2 partial patched, 0 refuted)

## Responsibilities

`kernel/cred` implements Linux credentials for guest processes:

- the credential structure (four uids, four gids, supplementary groups, five capability sets, securebits, user namespace, and committed `FileCred` opener identity) and the id syscalls (`set*uid`, `set*gid`, `setfs*`, groups);
- capability checks in their different scopes, `capget`/`capset` and the capability prctls;
- Linux Security Module (LSM) enumeration and self-attribute queries and updates for a capability-only stack;
- the execve credential transition (setuid/setgid bits, file capabilities, ambient sets, `no_new_privs` and tracer suppression, `AT_SECURE`, `PER_CLEAR_ON_SETID`, `mm_user_ns`);
- access-decision helpers: DAC `permission` (including POSIX access ACLs), ownership, sticky deletion, new-file ownership, `faccessat` credentials, signal permission, ptrace access;
- guest seccomp: strict mode, cBPF filters, actions, inheritance, `TSYNC`, user notifications (`ReservedFd`, `ADDFD`), `klog` audit logging, and the `always_allowed` fast-path cache.

Root: `core/kernel/src/cred.rs` (except user namespaces), `core/kernel/src/syscall/cred.rs`, `core/kernel/src/seccomp.rs`.

Outside the module: user namespace creation, id maps and namespace entry (`kernel/ns`); the syscalls that call the access helpers and their error ordering, xattr storage of `security.capability` (`kernel/vfs`, `kernel/files`, `kernel/xattr`); signal delivery (`kernel/signal`) and ptrace stops (`kernel/ptrace`); procfs views of credentials (`kernel/procfs`); the cgroup device eBPF (`kernel/cgroup`).

## Key types

- `Cred` — immutable-by-convention credential snapshot holding `ruid`/`euid`/`suid`/`fsuid`, the four gids, sorted `groups: Rc<[u32]>`, `cap_effective`, `cap_permitted`, `cap_inheritable`, `cap_bounding`, `cap_ambient` (`u64`), `securebits`, `user_ns: Rc<UserNs>`, and `identity: Rc<()>` (ignored by `PartialEq` so `Cred == Cred` compares field values while `Rc::ptr_eq` distinguishes committed credential objects). All ids are kernel (initial-namespace) ids. Kept per thread (`Task.cred`); `ThreadGroup.cred` keeps the main thread's copy (outliving the leader). `dumpable`/`dumpable_root` belong to `ThreadGroup`, `umask` to fs context, and sticky `no_new_privs` per task (saved to `ThreadGroup::leader_no_new_privs` on leader exit).
- `FileCred` — `(identity: Rc<()>, user_ns: Rc<UserNs>)` captured into `OpenFile::f_cred` by `Cx::record_opener` when installing an fd, checked by `FileCred::allows_link` (`OpenFile::allows_link`) for `linkat(..., AT_EMPTY_PATH)` (`LOOKUP_LINKAT_EMPTY`).
- `cap` constants (`LAST = 40`, `CAP_FULL`, `CAP_FS_MASK`), `secbit` (`NOROOT`, `NO_SETUID_FIXUP`, `KEEP_CAPS`, `NO_CAP_AMBIENT_RAISE` and locks `ALL_LOCKS`), `MAY_EXEC`/`MAY_WRITE`/`MAY_READ`.
- `FileCaps` — parsed `security.capability` (`permitted`, `inheritable`, `effective`).
- `Seccomp` — per-thread `mode` (`DISABLED`, `STRICT`, `FILTER`, `DEAD`) and `chain`; `Filter` (checked program, `converted_len`, `allow: [u64; 8]` bitmap for syscalls `0..512`, `orig` bytes, `log`, `wait_killable_recv`, `prev`, `users`, `notif`); `Chain` (`Option<Rc<Filter>>`, moved into `ThreadGroup::leader_seccomp` when the group leader exits); `Notif`/`Knotif` (`State::{Init, Sent, Replied}`, `requests`, `arrivals: [u64; 2]`); `Listener` (notify fd backing); `Verdict` (`Run(nr)`, `Skip`, `Restart`, `Exit`). `Task::seccomp_on` (`AtomicBool`) and `Task::seccomp_allow` (`[AtomicU64; 8]`) publish lock-free copies for `syscall::fast`.

## Public entry points

- Id syscalls: `getuid`..`getresgid`, `setuid`, `setreuid`, `setresuid`, `setfsuid` and gid forms, `getgroups`, `setgroups`; `capget`, `capset`; prctl `PR_*KEEPCAPS`, `PR_*SECUREBITS`, `PR_CAPBSET_READ/DROP`, `PR_CAP_AMBIENT`, `PR_*NO_NEW_PRIVS`, `PR_*DUMPABLE`, `PR_*PDEATHSIG`.
- LSM syscalls: `lsm_get_self_attr` (459), `lsm_set_self_attr` (460), `lsm_list_modules` (461).
- Checks & helpers: `Cred::in_init_user_ns`, `Cred::capable` (init user ns), `capable_here` (own ns), `ns_capable`, `capable_wrt` (owner + group mapped), `root_owns`, `caps_subset_of`, `permission`, `owns`, `may_delete`, `new_owner`, `for_access`, `searches_all`, `in_group`, `may_signal`, `may_ptrace`, `FileCred::allows_link`, `uid_in`/`uid_out`/`gid_in`/`gid_out`.
- Exec: `Cred::exec`, `FileCaps::{parse, parse_in, valid_xattr, xattr_to_store, xattr_for_reader}`.
- Seccomp: `seccomp(2)` (277), prctl `PR_SET/GET_SECCOMP`, `seccomp::{check, exited, always_allowed, ioctl, get_filter, get_metadata, actions_avail, actions_logged, set_actions_logged}`.

## Data flow / lifecycle

### Credentials, `FileCred`, and id syscalls

- The initial process gets root credentials in `UserNs::init()`. Readers take `Cx::cred` (calling thread); `clone` copies caller credentials (minting a fresh `identity` for new processes while `CLONE_THREAD` shares the caller's `identity`, moving into a new `UserNs` on `CLONE_NEWUSER`, inheriting `no_new_privs` and `Seccomp` + `publish`). Every commit via `Cx::set_cred` unconditionally mints a new `identity`, updates `ThreadGroup.cred` when `tid == tgid`, updates `Task.cred`, and calls `shared.fast_changed()`. `Kernel::cred_of` returns a live task's cred or falls back to `ThreadGroup.cred` after exit.
- Credential selection: caller's own thread for DAC, `new_owner`, `SO_PEERCRED`/`SCM_CREDENTIALS`, procfs reader, `Fast::paths` (`CachedCred` built only when `cred.in_init_user_ns()`), and core file name; `Kernel::cred_of` for `tgkill`, `F_SETOWN` to a thread, ptrace access (`task/<tid>`), `capget`, `prlimit`, `get_robust_list`, sched/priority/`IOPRIO_WHO_USER`, `RLIMIT_NPROC`, and `/proc/<pid>` vs `task/<tid>` status/owners; `ThreadGroup.cred` for process-wide `kill`, `wait`'s `si_uid`, OOM reports, and core dump process info.
- Set syscalls map guest ids via `uid_in`/`gid_in` (`-1` unchanged; unmapped `EINVAL`), authorize via `capable_here(SETUID|SETGID)`, and commit via `syscall::cred::apply`: on value changes (`cred != old`, ignoring `identity`) when `euid`/`egid`/`fsuid`/`fsgid` changed or `cap_permitted` gained bits, sets `dumpable_mode(suid_dumpable)` and clears caller's `pdeathsig`, then calls `Cx::set_cred`. `setresuid`/`setresgid`/`setfsuid`/`setfsgid` use `update_if_changed` (`commit_noop = false`) so no-op calls preserve `fsuid`/`fsgid`, `FileCred` identity, `dumpable`, and `pdeathsig`; `setuid`/`setgid`/`setreuid`/`setregid`/`setgroups`/`capset` use `update` (`commit_noop = true`), and `setre*` always sync `fs*id = e*id`. Capability prctls use `cx.set_cred` directly without dumpable/`pdeathsig` side effects; `unshare(CLONE_NEWUSER)` replaces credentials without them; `setns(CLONE_NEWUSER)` resets `dumpable`/`pdeathsig` when `!cred.caps_subset_of(&old)`. `ThreadGroup::dumpable` is `true` only for `SUID_DUMP_USER` (`1`), leaving `0` and `SUID_DUMP_ROOT` (`2`) non-user-dumpable.
- `FileCred::allows_link` (for `linkat(..., AT_EMPTY_PATH)` on non-`AT_FDCWD`, non-`/` fds) accepts callers matching `Rc::ptr_eq(&f_cred.identity, &caller.identity)` or `caller.ns_capable(&f_cred.user_ns, CAP_DAC_READ_SEARCH)`.
- Capability fixups (`fix_caps` / `cap_emulate_setxuid`, `fix_fs_caps`): skipped under `SECBIT_NO_SETUID_FIXUP`. Losing the last root (own ns uid 0) among `ruid`/`euid`/`suid` clears `cap_ambient` and (unless `KEEP_CAPS`) `cap_permitted`/`cap_effective`; `euid` leaving root clears `cap_effective`; `euid` gaining root sets `cap_effective = cap_permitted`; `fsuid` transitions drop/restore `CAP_FS_MASK` in `cap_effective`.
- `setfsuid`/`setfsgid` ignore invalid/unmapped IDs and return the old value. `getgroups` returns count on `size == 0`, `EINVAL` on negative/undersized; `setgroups` checks `Cred::may_setgroups` (`EPERM`) before `0..=65536` (`EINVAL`), user read (`EFAULT`), gid mapping (`EINVAL`), and `sort_unstable()`.

### Capabilities and LSM syscalls

- Scopes: `capable` (`in_init_user_ns() && capable_here`), `capable_here`, `ns_capable` (target ns or creator/owner ancestor step), `capable_wrt` (own ns + both inode uid and gid mapped), `root_owns` (current or ancestor ns maps `root` to `0`).
- `capget` with `data == 0` probes header version (writing v3 on unknown); with `data != 0` requires valid v1/v2/v3 and `pid >= 0`. `capset` requires `pid == 0 || tid`, masks inputs with `& CAP_FULL` (`cap::LAST = 40`), checks `permitted <= old`, `effective <= new_permitted`, `inheritable <= old_inh | (SETPCAP ? CAP_FULL : old_perm)` and `<= old_inh | bounding`, and masks `cap_ambient &= permitted & inheritable`.
- `prctl`: `PR_CAPBSET_DROP` checks `capable_here(SETPCAP)` (`EPERM`) before `arg <= 40` (`EINVAL`); `PR_CAP_AMBIENT_RAISE` requires `permitted & inheritable` and `!NO_CAP_AMBIENT_RAISE`; `PR_SET_SECUREBITS` enforces `SETPCAP` and lock bits; `PR_SET_KEEPCAPS` fails when `KEEP_CAPS_LOCKED`.
- Linux 6.12 LSM syscalls expose capability-only (`LSM_ID_CAPABILITY = 100`): `lsm_list_modules` (461) rejects `flags != 0` (`EINVAL`), writes required size `8` (`E2BIG` if short), else writes `[100]` and returns `1`. `lsm_get_self_attr` (459) rejects `attr == 0` or null `size` pointer (`EINVAL`), reads `size` (`EFAULT`) before checking `flags`, reads the 32-byte `lsm_ctx` header when `LSM_FLAG_SINGLE` is set even when `*size == 0`, writes `0` to `size`, and returns `EOPNOTSUPP`. `lsm_set_self_attr` (460) rejects `flags != 0`, `size > PAGE_SIZE` (`E2BIG`), `size < 32` (`EINVAL`), reads the full buffer (`EFAULT`), validates `32 + ctx_len <= len <= size` (`EINVAL`), and returns `EOPNOTSUPP`.

### `execve` transition and access helpers

- Inputs: final interpreter's `Stat` and `nosuid` (FUSE also forces `nosuid` if `!conn.user_ns().is_ancestor_of(&cred.user_ns)`). Setuid/setgid apply with mode bits, `!no_new_privs`, `!nosuid`, and mapped owner/group; file caps (`FileCaps::parse`/`parse_in`) are read unless `nosuid` (v1–v3, checked via `root_owns`, failing exec with `EINVAL` on bad xattr). `unsafe_exec` holds when traced without `Trace::tracer_capable` or when another `tgid` shares `cx.t.fs` (`CLONE_FS` without `CLONE_THREAD`).
- `Cred::exec` computes `cap_permitted = (bounding & f.perm) | (inheritable & f.inh)` (`EPERM` if `f.effective` and not all `f.perm` granted), applies root emulation (unless `NOROOT` or non-root running a setuid-root binary with `fcaps`), suppresses gains under `no_new_privs || unsafe_exec`, sets `suid`/`fsuid` and `sgid`/`fsgid`, clears `cap_ambient` on `fcaps` or `setid`, updates `cap_effective`, clears `SECBIT_KEEP_CAPS`, and returns `secure` (`AT_SECURE`, clamping stack rlimit).
- Post-exec: clears `PER_CLEAR_ON_SETID` if `setid` or an un-suppressed `Cred::exec` would gain `cap_permitted` bits; sets `dumpable` to `fs.suid_dumpable` on id/cap gain or unreadable main binary/interpreter (else `1`), clears `pdeathsig`, raises `ThreadGroup::mm_user_ns` via `UserNs::holding` for unreadable main binary/interpreter, mints `identity`, writes `ThreadGroup.cred` and `Task.cred`, clears `leader_no_new_privs`/`leader_seccomp` on non-leader exec, and calls `fast_changed()`.
- `FileCaps::valid_xattr` rejects v1 on non-empty `security.capability` `setxattr` writes (empty writes skip conversion, require `CAP_SETFCAP` over the inode, and store `b""` which reads back as `EINVAL`); `xattr_to_store` preserves v2 for initial-ns `CAP_SETFCAP` else converts to v3 via `uid_in(root)`; `xattr_for_reader` returns v3 for nonzero `uid_map.up(root)`, else v2 if `root_owns(root)`, else `EOVERFLOW`.
- Access helpers: `permission` checks `fsuid == st.uid`, else `st.access_acl` via `vfs::acl::allows`, else `in_group(st.gid)`, else other bits, before `capable_wrt(st, DAC_READ_SEARCH / DAC_OVERRIDE)`; `owns` checks `fsuid == st.uid || (capable_here(FOWNER) && uid_map.up(st.uid).is_some())` (group need not be mapped); `may_delete` adds sticky dir checks; `new_owner` strips `S_ISGID` on non-dir group-exec for non-members without `CAP_FSETID` before `!umask` (applied only when `default_acl.is_none()`); `for_access` sets `fs*id = r*id` and updates `cap_effective` unless `NO_SETUID_FIXUP`; `searches_all` delegates to `capable(DAC_READ_SEARCH) || capable(DAC_OVERRIDE)` (always false outside init ns); `may_signal` checks `[euid, ruid]` vs target `[suid, ruid]` or `ns_capable(KILL)`; `may_ptrace` compares `(fsuid, fsgid, cap_effective)` (`PTRACE_MODE_FSCREDS` for `/proc/<pid>` views/mem/pidfd getters) or `(ruid, rgid, cap_permitted)` (`REALCREDS` for `ptrace`, `process_vm_*`, `pidfd_getfd`, `kcmp`, `setns`), checking target ids, `dumpable || ns_capable(mm_ns, SYS_PTRACE)`, and same `user_ns` + `target.cap_permitted <= selected_caps` (or `ns_capable(SYS_PTRACE)`).

### Guest `seccomp` and fast-path cache

- `set_filter` validates flags (`TSYNC | NEW_LISTENER` requires `TSYNC_ESRCH`; `WAIT_KILLABLE_RECV` requires `NEW_LISTENER`), reads `sock_fprog` (`1..=4096`), checks `no_new_privs` or `ns_capable(SYS_ADMIN)`, runs `check_classic`/`check_seccomp` (forbidding packet loads and `ALU|MOD`, verifying scratch init), wraps `Cx::reserve_fd()` in `ReservedFd` before checking `mode`, existing listener (`EBUSY`), path limit (`MAX_INSNS_PER_PATH = 32768`, `ENOMEM`), and `TSYNC` (ancestor chain check; returns caller-pidns tid or `ESRCH` on `TSYNC_ESRCH`/invisible; copies `no_new_privs` on success), computes the `[u64; 8]` `always_allowed` bitmap (`0..512`, ANDed with `prev`), pushes `Filter`, calls `publish(task)`, and installs `Listener` via `ReservedFd::fill(..., O_CLOEXEC)`.
- `task::exit` moves a group leader's `Chain` into `ThreadGroup::leader_seccomp` (cleared on `de_thread` execve or group reap) so zombie leaders keep `Listener`s alive without `POLLHUP`.
- `seccomp::check` (after `ptrace::syscall_entry`) skips when `PTRACE_O_SUSPEND_SECCOMP` or `vdso::clock_stub`; `STRICT` allows `[read, write, exit, rt_sigreturn]`; `FILTER` short-circuits on `top.always_allows(nr)` else runs `run_filters` newest-first picking the strictest signed action. `ERRNO` caps at `4095`; `TRAP` forces `SIGSYS`; `TRACE` (with `PTRACE_O_TRACESECCOMP`, else `-ENOSYS`) stops via `ptrace::seccomp_stop` and recurses `filter(..., true)` if `new_nr >= 0`; `KILL_PROCESS` / last-thread `KILL_THREAD` sets `mode = DEAD`, restores `orig_x0`, and calls `signal::force_fatal(Signal::SYS, sigsys(...))`. Logged actions (`KILL_*`/`LOG` always; others with `SECCOMP_FILTER_FLAG_LOG`, gated by `Kernel::seccomp_logged`) write both `debug::log` and `klog::printk(NOTICE, "audit: type=1326 ...")`.
- User notifications: `notify` waits in `State::Init` (`WAIT_KILLABLE_RECV` ignores signals once `State::Sent`, returning at most a spurious wakeup); `NOTIF_RECV` ignores `O_NONBLOCK`, translates `pid` via `cx.pid_out`, and on `EFAULT` writeback restores `State::Init`, increments `requests`/`arrivals[0]`, wakes `object()`, and signals `wait_killable_recv` waiters; `NOTIF_ADDFD` installs directly into target `FdTable` using target `nofile()`/`Kernel::nr_open` and closes replaced fds via `syscall::close_replaced`; `Listener::drop` fails pending notifications with `-ENOSYS`.
- `Fast::syscall` checks `!self.seccomp_allows(task, cpu)` (`!task.seccomp_on`, `vdso::clock_stub_at`, or `always_allowed(task, nr)` in `Task::seccomp_allow`).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/vfs`, `kernel/files`, `kernel/fileio` (`permission`, `owns`, `may_delete`, `new_owner`, `for_access`, `searches_all`, `may_ptrace_fs`, `FileCred::allows_link`), `kernel/xattr` (`FileCaps::{valid_xattr, xattr_to_store, xattr_for_reader}`), `kernel/process` (`clone`, `cred_of`, `set_cred`, `PRIO_USER`, `RLIMIT_NPROC`), `kernel/exec` (`Cred::exec`, `FileCaps::parse`), `kernel/ns` (`setns`, `unshare`, `caps_subset_of`, `pidfd_ioctl`), `kernel/signal` (`may_signal`), `kernel/ptrace` (`may_ptrace`, `get_filter`, `get_metadata`), `kernel/procfs` (`View::may_read_as`, status, owners, `actions_avail`/`actions_logged`), `kernel/unix` (`SO_PEERCRED`/`SCM_CREDENTIALS`), `kernel/net`/`kernel/netns`/`kernel/nft` (capability checks), `syscall/mod.rs` and `syscall/fast.rs` (seccomp & cached IDs).

### Outbound

- `kernel/ns` (`UserNs`, `IdMap`, `UserNs::holding`), `kernel/store` (`Stat`, `mode`, `remove_privs`), `kernel/xattr` (`vfs::acl::allows`), `kernel/ptrace` (`Trace::tracer_capable`, `seccomp_stop`), `kernel/signal` (`force`, `force_fatal`, `suid_dumpable`), `kernel/vdso` (`clock_stub`, `clock_stub_at`), `kernel/files` (`FdTable::{reserve, fill, unreserve, install_at_capped}`, `close_replaced`), `kernel/process` (`ThreadGroup`, `Cx`, `Kernel`), `kernel/poll` (`readiness`, `arrivals`, `wake_objects`), `hal` (`fill_random`), `klog` & `debug::log`.

## Invariants and gotchas

- Stored ids are kernel ids; translation happens at syscall/procfs boundaries (unmapped reads as `65534`; unmapped inputs give `EINVAL` except `setfsuid`/`setfsgid`).
- `Cred::PartialEq` ignores `identity: Rc<()>` so `apply` detects value changes only, while `Cx::set_cred` unconditionally mints a new `identity`; `setres*` and `setfs*` must stay on `update_if_changed` so no-ops preserve `FileCred` identity, `dumpable`, and `pdeathsig`.
- `Cred::searches_all` is always false outside the initial user namespace (`capable` checks `in_init_user_ns()`); `Fast::paths` constructs `CachedCred` only when `cred.in_init_user_ns()`.
- Capability checks must use the matching scope (`capable` vs `capable_here` vs `ns_capable` vs `capable_wrt`); `owns` requires only owner uid mapped, whereas `capable_wrt` requires both uid and gid mapped.
- `Seccomp` is mutated only under the BKL; `Task::seccomp_on`/`seccomp_allow` publish `Relaxed` copies (a concurrent thread during `TSYNC` observes at most the older, looser chain).
- `in_group` binary-searches `Cred.groups`, relying on `setgroups` calling `sort_unstable()`.
- Credentials change only through `Cx::set_cred` (or `execve` updating both `Task.cred` and `ThreadGroup.cred` + `fast_changed()`).

## Confirmed bugs / technical debt

- `/proc/<pid>/status` reads `task.as_ref()` for `Seccomp` and `Seccomp_filters` without consulting `ThreadGroup::leader_seccomp`, reporting `0` for zombie group leaders that exited with active seccomp filters (unlike `NoNewPrivs`, which falls back to `ThreadGroup::leader_no_new_privs`).

## Open questions

None.
