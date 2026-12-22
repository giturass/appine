# Namespaces (kernel/ns) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/ns"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Namespace decisions made before kernel/ns was split from kernel/process keep their `kernel/process` tags and live in `.agents/decisions/kernel/process.md`: D12, D13, D28, D40 and the id-map half of D32.

## Active

### D1: kernel/ns is split out of kernel/process
- **What**: kernel/ns owns `nsproxy.rs`, `pidns.rs`, `syscall/ns.rs`, the unshare section of `syscall/proc.rs`, the time-namespace offsets in `syscall/misc.rs` and `UserNs` in `cred.rs` (kinds, creation, limits, setns, user/pid/time namespaces, namespace files, and outward ID translation, with `PidNs::sees` retained for unit tests), independently full-refreshed in `.agents/maps/kernel/ns.md` on `2026-12-16` (6,260 B / 13.6%, 10 claims verified with 4 drifted claims patched).
- **Why**: The namespace mechanism has its own files and serves as the hub for mount, netns and ipc maps, and 10 commits of drift (including Linux 6.12 namespace ioctls) past the `2026-11-11` split-only baseline required independent verification.
- **Tradeoffs**: Per-namespace contents remain in kernel/mount, kernel/netns, kernel/ipc and kernel/cgroup with synthetic views in kernel/procfs, and the full refresh condensed namespace table and ioctl prose from 12,771 B to 6,260 B.
- **Watch out**: Guard against any new outward boundary showing untranslated pids or IDs now that the translation invariant lives in this map.
- **Source**: b320f8e; cf029f9a; d053be24; 39e55b4b, 849bf98a; f4140be4

### D2: Namespace operations validate resources before publication

- **What**: Perform fallible unshare checks and allocations first, include reserved fds, inherit the creator's soft limit in new user namespaces and bound returned namespace fds.
- **Why**: An error must leave the caller's namespaces and descriptor table coherent.
- **Tradeoffs**: Staging temporarily owns new namespace objects.
- **Watch out**: Outstanding reservations count toward the limit.
- **Source**: b51818cf, f495f2cc, 4309ef58, 576501d3

### D3: Namespace lifetime and visible identifiers carry explicit state

- **What**: Signal IPC namespace destruction at last drop, allocate PIDs within pid_max, and increment a separate generation on hostname and domain-name updates.
- **Why**: Collection and observers need the owning namespace's actual lifetime or change event.
- **Tradeoffs**: The namespace retains small counters and a death flag.
- **Watch out**: Persistent namespace fds can outlive process membership.
- **Source**: 124c9c21, 4e279fa9

### D4: Mount namespace fds expose the unique mount namespace ID

- **What**: `NS_GET_MNTNS_ID` writes the 64-bit `MntNs::unique_ns_id` for a mount namespace fd and returns `EINVAL` for other namespace kinds.
- **Why**: Callers need the same mount namespace identifier that `statmount` and `listmount` use.
- **Tradeoffs**: Each mount namespace carries both an nsfs inode number and a unique mount namespace ID.
- **Watch out**: The separate `NS_GET_ID` request returns `ENOTTY` under the Linux 6.12 ABI.
- **Source**: fa4ebff0

### D5: Pidfd namespace lookup follows the target thread

- **What**: Pidfd-based `setns` reads the target thread's namespaces and credentials, and all ten `PIDFD_GET_*_NAMESPACE` requests use the shared read-only, close-on-exec namespace fd helper.
- **Why**: A worker's namespaces can differ from its leader's, and the child PID namespace is available even before its first fork.
- **Tradeoffs**: Request decoding precedes argument validation so an unknown request such as `PIDFD_GET_INFO` returns `ENOTTY` for any argument.
- **Watch out**: A recognized request returns `EINVAL` for a nonzero argument, `ESRCH` for an exited thread and `EACCES` if the filesystem-credential ptrace check fails.
- **Source**: b184f51c

### D6: PID namespace ancestors set the floor for memfd execution policy

- **What**: Each PID namespace inherits its parent's effective `vm.memfd_noexec` at creation and accepts local values from the current parent floor through 2.
- **Why**: Taking the maximum along the ancestor chain lets a parent tighten policy for existing descendants while each retains its local choice.
- **Tradeoffs**: Each `memfd_create` and sysctl access walks the hierarchy up to the PID namespace depth limit of 32.
- **Watch out**: Lowering an ancestor's setting can expose a descendant's retained local value, and a local write outside the permitted range returns `EINVAL`.
- **Source**: c3903020

### D7: Namespace fds translate process IDs and gate mount namespace walks

- **What**: PID namespace ioctls translate live worker TIDs and unreaped leaders' IDs by value, while mount namespace ioctls return metadata or open an adjacent namespace.
- **Why**: The Linux 6.12 ABI lets callers translate PIDs and TGIDs in either direction and inspect or enumerate mount namespaces.
- **Tradeoffs**: A mount namespace without a rootfs reports zero mounts, and walks require the initial PID namespace and initial-user-namespace `CAP_SYS_ADMIN` before fd-kind or size checks.
- **Watch out**: The mount ioctls require at least 16 encoded bytes and preserve the buffer tail, while only walks accept a null output pointer and must reserve the fd before copying to prevent leaks on `EFAULT`.
- **Source**: 12dc46be
