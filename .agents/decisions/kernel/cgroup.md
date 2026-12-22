# Cgroup v2 and device BPF (kernel/cgroup) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/cgroup"`
>
> Last distilled: 2026-12-11 (HEAD = 2c2bd7fe)
>
> Decisions made before kernel/cgroup was split from kernel/procfs retain their `kernel/procfs` tags in `.agents/decisions/kernel/procfs.md`: D4–D6, D9, D24, D26, D37, D41 and the cgroup parts of D1–D3, D13, D25, D31 and D38.

## Active

### D1: Cgroups and device BPF share one policy module

- **What**: kernel/cgroup owns cgroup.rs, bpf.rs and syscall/bpf.rs, with syscall/exit observation callers in kernel/process and timer callers in kernel/time. Installing a device-BPF program descriptor uses the calling process's limit.
- **Why**: The tree and device programs form a coherent subsystem distinct from synthetic file adapters.
- **Tradeoffs**: Node adapters, namespace mechanics, syscall hooks, freezer waits and OOM selection remain in their existing modules.
- **Watch out**: The split inherits verified facts, Linux-version uncertainty and device-filter gaps; preserve every observation caller and do not treat boundary checks as a new full verification.
- **Source**: cf029f9a, 8a17e4a9; d053be24; 39e55b4b, 576501d3

### D2: Observe cgroup transitions at mutation time and deliver at checkpoints

- **What**: Latch exact changes at each mutation and coalesce deliveries, restricting directory notifications to instantiated children.
- **Why**: A value can change and return to its old value before the next checkpoint.
- **Tradeoffs**: The kernel tracks observed and instantiated files.
- **Watch out**: Call task-change hooks outside a mutable thread-group borrow.
- **Source**: affb1e2d, 0f5c5132; b65799c8, e6e88b55

### D3: Existing directory watches follow controller visibility

- **What**: Enabling pids or memory registers newly visible event files for watched child directories, and disabling a controller retires its observation state.
- **Why**: A watch installed before enablement otherwise missed later changes.
- **Tradeoffs**: Controller enablement rechecks visible files in watched child directories.
- **Watch out**: Native directory notifications can differ for a child event file whose dentry has never been instantiated.
- **Source**: b65799c8

### D4: Cgroup file access tracks controller lifetime and delegation

- **What**: Check file visibility and generation for open handles, preserve per-node ownership and modes, and require migration access at the common ancestor.
- **Why**: Controllers can disappear and delegated subtrees need enforceable boundaries.
- **Tradeoffs**: File attributes and generations require bookkeeping.
- **Watch out**: A stale handle must return ENODEV even if a file of the same name reappears.
- **Source**: 2609ab43, 3a90a0ef, 865d24c1

### D5: memory.high reclaims and cpusets constrain effective affinity

- **What**: Count threshold crossings or growth, trim DBT storage without killing on memory.high, and intersect task affinity with hierarchical effective CPUs.
- **Why**: The controllers need observable effects on memory pressure and scheduling.
- **Tradeoffs**: Host allocation cannot be stalled and cpu.max remains storage only.
- **Watch out**: Recompute affinity on migration and cpuset writes.
- **Source**: e6e88b55

### D6: Device BPF follows the Linux 6.12 attribute and verifier-log ABI

- **What**: For the 152-byte `bpf_attr`, reject nonzero load padding with `EINVAL` and nonzero bytes beyond the union with `E2BIG`, retain 232-byte program info and SHA-1 tags, and write `log_true_size` for callers supplying at least 144 bytes.
- **Why**: Linux 6.12 callers use the extended load attributes to size verifier diagnostics and probe token support.
- **Tradeoffs**: `BPF_TOKEN_CREATE` validates flags and trailing bytes before returning `EOPNOTSUPP`, and load checks the token fd only with `BPF_F_TOKEN_FD` (missing fd `EBADF`, open fd `EINVAL`).
- **Watch out**: `BPF_LOG_FIXED` needs another log-level bit, a truncated diagnostic returns `ENOSPC`, and the required size includes the newline and NUL.
- **Source**: 26c46ff5

### D7: Memory peak files accept resets below the delegation root

- **What**: Below both roots, the two mode-0644 files accept resets, with a nonempty `memory.peak` write resetting to current subtree usage and `memory.swap.peak` accepting any payload and reading zero.
- **Why**: Linux 6.12 exposes writable peak files so a caller can start a fresh measurement.
- **Tradeoffs**: Linux tracks resets per open file description, while Appine shares the watermark across the cgroup, so a newly opened fd also observes the reset.
- **Watch out**: Empty writes preserve `memory.peak`, and the real root and the writer's cgroup-namespace root reject resets with `EPERM`.
- **Source**: 26c46ff5, 12dc46be

### D8: PID peaks and limit events follow the cgroup that incurred the charge

- **What**: Track read-only `pids.peak` during charges, membership changes and reads, notify `pids.events.local` at the first rejecting cgroup, and increment `pids.events` there and in its ancestors.
- **Why**: Sampling only on read loses short-lived peaks, and charging the forking cgroup would misidentify the limit that denied the fork.
- **Tradeoffs**: Sampling peak usage on task transitions scans groups for each pids-enabled ancestor.
- **Watch out**: A tentative charge can raise peaks below a rejecting ancestor, and disabling pids clears the child counters before re-enablement seeds the peak from current usage.
- **Source**: 88ce4487

### D9: Cgroup statistics expose Linux 6.12 controller counts and field order

- **What**: In `cgroup.stat`, `nr_subsys_*` counts enabled instances including the current cgroup, `cpu.stat` places `core_sched.force_idle_usec` after `system_usec`, and `memory.stat` places `zswap` and `zswapped` after `shmem`.
- **Why**: Readers of these files can observe which controllers are available and the names and order of their counters.
- **Tradeoffs**: Subsystem rows cover only cpuset, cpu, memory and pids, and force-idle and zswap counters read zero (while `nr_dying_*` now reflects retained removed descendants per D11).
- **Watch out**: Preserve the THP rows after `swapcached` and `oom_group_kill` after `oom_kill` in both hierarchical and local memory events.
- **Source**: 88ce4487, 12dc46be

### D10: Exclusive CPU lists reserve CPUs among siblings

- **What**: Store `cpuset.cpus.exclusive` as a canonical CPU list, reject malformed or overlapping sibling lists with `EINVAL` and out-of-range CPUs with `ERANGE`, and release reservations on an empty write or controller disable.
- **Why**: Linux 6.12 exposes exclusive reservations separately from the effective affinity mask in D5.
- **Tradeoffs**: The reservation constrains sibling lists without partitioning host scheduler domains.
- **Watch out**: CPU parsing must respect the 64-CPU guest mask, and the controller file table must fit the separate 64-bit instantiated-file mask.
- **Source**: 12dc46be

### D11: Removed zombie-pinned cgroups retain lineage in `Cgroups::removed` until reaped

- **What**: Store `RemovedCgroup { parent, name, controllers }` in `Cgroups::removed` whenever a removed cgroup is still referenced by an unreaped `ThreadGroup` or removed descendant, walk `lineage` for `pids_current`, `cgroup.stat` (`nr_dying_*`), and `/proc/<pid>/cgroup` (` (deleted)` suffix) while keeping live-tree operations live-only, and call `cgroup::prune_removed` on consuming `wait_child` exits and last-thread `task::exit`.
- **Why**: Deleting a childless zombie-only cgroup from `k.cgroups.map` previously broke the parent link needed to charge unreaped leaders against surviving ancestors' `pids.current` and `pids.max`.
- **Tradeoffs**: Maintains a secondary dead-cgroup map that must be pruned on every path where a zombie `ThreadGroup` is reaped or discarded.
- **Watch out**: Any future exit or reap path that removes a `ThreadGroup` without calling `cgroup::prune_removed` leaks a `RemovedCgroup` entry until the next prune.
- **Source**: 380ff224

### D12: `BPF_PROG_LOAD` accepts context-free `BPF_PROG_TYPE_CGROUP_SKB` probes as load-only programs

- **What**: Store `prog_type` on `bpf::Prog`, allow `BPF_PROG_TYPE_CGROUP_SKB` in `BPF_PROG_LOAD` when `expected_attach_type` is `BPF_CGROUP_INET_INGRESS` or `BPF_CGROUP_INET_EGRESS`, report `prog.prog_type` in `BPF_OBJ_GET_INFO_BY_FD`, and reject `Ty::Ctx` loads as well as `BPF_PROG_ATTACH`/`BPF_PROG_DETACH` (including `replace_bpf_fd`) for non-`BPF_PROG_TYPE_CGROUP_DEVICE` programs.
- **Why**: Older `cilium/ebpf` releases (such as `v0.11.0` in Debian 13's `runc 1.1.15`) probe `BPF_PROG_ATTACH` support by loading a two-instruction `BPF_PROG_TYPE_CGROUP_SKB` program before attaching cgroup device filters.
- **Tradeoffs**: `struct __sk_buff` context access and cgroup-skb attachment or packet filtering remain unimplemented so BPF stays scoped to cgroup device enforcement.
- **Watch out**: Real `BPF_PROG_TYPE_CGROUP_SKB` programs that read `__sk_buff` fields receive `EACCES` from the verifier, and attempts to attach `BPF_CGROUP_INET_INGRESS` or `BPF_CGROUP_INET_EGRESS` continue returning `EINVAL`.
- **Source**: b277501e

## Superseded

- ~~Unconditional content comparisons for observed cgroup files in affb1e2d (pre-split kernel/procfs D38)~~ → replaced by **D2** in 0f5c5132 (2026-11-17).
- ~~Disallowing chmod/chown delegation on cgroup nodes (kernel/procfs D4)~~ → replaced by **D4** in 865d24c1 (2026-11-25)
- ~~Hardcoding `nr_dying_subsys_*` counters to zero in `cgroup.stat` (D9's tradeoff, 88ce4487)~~ → replaced by **D11** in 380ff224 (2026-12-02, no SUPERSEDES declared)
- ~~Rejecting all non-`BPF_PROG_TYPE_CGROUP_DEVICE` program types on `BPF_PROG_LOAD` (pre-split kernel/procfs D6, 5d7b936)~~ → replaced by **D12** in b277501e (2026-12-04, no SUPERSEDES declared)
