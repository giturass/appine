# Mounts (kernel/mount) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/mount"`
>
> Last distilled: 2026-12-17 (HEAD = a60d888f)
>
> Mount decisions made before kernel/mount was split from kernel/vfs keep their `kernel/vfs` tags and live in `.agents/decisions/kernel/vfs.md`: D2, D4, D6–D8, D10, D30, D32, D35, D48, D52 and D53.

## Active

### D1: kernel/mount is split out of kernel/vfs, with the boundary inside two files

- **What**: `kernel/mount` owns the mount table (`Mount`, `Mounts`, `MntNs`, `Propagation`, `Index`, `GroupAlloc` and the `Vfs` mount methods) in `vfs/mod.rs` and the mount syscalls in `syscall/mount.rs` and `syscall/mount/{context,query}.rs`, with tmpfs options in `kernel/vfs`, overlay options and node sweeping in `kernel/overlay`, mount API descriptors subject to the caller's fd limit, and mounted cgroup roots starting at generation zero.
- **Why**: The mount table, mount syscalls, propagation and mount namespaces made up a large part of the vfs map, while most VFS changes never touch them.
- **Tradeoffs**: The boundary runs inside `vfs/mod.rs` and `syscall/mount.rs`, and mount-flag checks stay in kernel/vfs, so read-only or remount changes usually read both maps; cgroup mount adapters remain in kernel/procfs and tree/interface policy in kernel/cgroup.
- **Watch out**: A mount-table method added in the vfs part of `vfs/mod.rs` needs the registry's description updated, or it falls between the two maps.
- **Source**: d2b1dc3; cf029f9a; d053be24; 39e55b4b, 576501d3, 865d24c1, fa4ebff0

### D2: Pre-split mount decisions stay in the vfs snapshot, listed here and in the map

- **What**: Decisions tagged kernel/mount are distilled into this snapshot, while the mount decisions made before the split (vfs D2, D4, D6–D8, D10, D30, D32, D35, D48, D52, D53) keep their kernel/vfs tags and IDs in the vfs snapshot, listed by this snapshot's preamble and the kernel/mount map's See line.
- **Why**: Those decisions are indexed by their kernel/vfs tags, yet readers of the mount map still need to find them, and the map's See line had named a mount snapshot that did not yet exist.
- **Tradeoffs**: The list has to follow later vfs distills that add or rewrite mount entries, and mount history stays split between two snapshots.
- **Watch out**: Low risk; a new mount decision tagged kernel/vfs instead of kernel/mount would land in the wrong snapshot.
- **Source**: a536142, 49bb4f6

### D3: The kernel/mount map is verified on its own

- **What**: The map was independently verified on its own and full-refreshed on `2026-12-12` (16/16 claims confirmed), keeping all Linux 6.12 mount API and query paths inside `kernel/mount`, tracking six confirmed source bugs, and classifying forward `listmount` cursor `u64::MAX` wraparound as intentional Linux 6.12 parity rather than a bug.
- **Why**: Facts inherited through the split needed standalone verification, accumulated 44.3% line drift required a fresh verified baseline, and `5980ca1d` had misclassified intentional `u64::MAX.wrapping_add(1)` Linux 6.12 `mnt_find_id_at` / LTP `listmount04` parity as a bug.
- **Tradeoffs**: Tightly coupled `syscall/mount/{context,query}.rs` code stays in one map rather than splitting, and preserving Linux 6.12's `u64::MAX` cursor wraparound keeps a counterintuitive quirk for LTP and native parity.
- **Watch out**: Six confirmed bugs remain open in `kernel/mount.md` (`fsmount` `EMFILE` phase, `bind` root pins, `Vfs::collect` leaks, `writers`/`sb_busy` gaps, `bind_ns` recipient age check, and `vfs::released(ANY_MOUNT)` past index 0), and targeting a future Linux kernel that changes `listmount` cursor wraparound would require revisiting `query.rs`.
- **Source**: e09877d (bug list since updated by 0e4d261), 5980ca1d, efe5bddb

### D4: A remount without `MS_BIND` needs `CAP_SYS_ADMIN` over the instance's owner

- **What**: Each mount records the user namespace owning its instance (`Mount::owner`, Linux's `s_user_ns`, copied with the mount and set by `new_superblock` or `set_owner`: the mounter's for tmpfs, devpts, overlay and a new FUSE connection, the pid namespace's owner for procfs, the IPC namespace's for mqueue, the initial one for sysfs and cgroup2 as Linux's `fc->global` has it, and a FUSE connection's own when it is mounted again), and a remount without `MS_BIND` needs `CAP_SYS_ADMIN` over it (`EPERM`) after parsing tmpfs options and the locked-flags check and before the writer check, as 6.1's `do_remount` does.
- **Why**: A remount without `MS_BIND` changes the instance for every mount of it (kernel/vfs D53) yet asked only for `CAP_SYS_ADMIN` over the caller's mount namespace owner, so root of a user namespace with its own mount namespace could make the boot root filesystem read-only for every namespace or resize a shared tmpfs.
- **Tradeoffs**: Each mount holds a strong reference to its owner, keeping a user namespace alive and counted against `max_user_namespaces` while a mount of an instance it owns exists, as Linux's superblock does, and the owners of sysfs, cgroup2 and the store follow knowledge of 6.1's fs_context code, observed natively only for sysfs.
- **Watch out**: Missing instance ownership makes full remount require initial-namespace authority, and `umount2` of the caller's own root without `MNT_DETACH` requires `CAP_SYS_ADMIN` over the instance owner before making the shared superblock read-only.
- **Source**: 0e4d261, 843b2111

### D5: Read-only remounts inspect detached writers and deleted holders

- **What**: `sb_busy` checks writers across attached and detached mounts plus deleted store/overlay files held by fds, Unix messages, loops, task roots/cwds or executables, excluding memfds; bind remounts and mount_setattr check writers only. Validate forced FUSE unmount before aborting the connection, and include mapped files, FUSE writers, unlinked nodes and loop backing holders in busy checks.
- **Why**: Remounts missed deleted files and detached writers, while unrelated memfds incorrectly blocked remounting the root.
- **Tradeoffs**: Each remount scans holders, and mapping-only holders and deleted FUSE files still do not count.
- **Watch out**: Shutdown may now need to kill holders of deleted files before remounting read-only, and memfd identification must follow future storage changes.
- **Source**: 01bfd882; 20137e4c; d053be24; 39e55b4b, 1dab8c16, 4e279fa9

### D6: Mount collection and modern mount operations preserve target identity

- **What**: Index mounts and children incrementally, batch propagation updates, distinguish detached roots from attached targets and include transferred descriptors in deferred collection.
- **Why**: Extra mount lifting and incomplete holder scans can act on the wrong tree or collect it early.
- **Tradeoffs**: Indices and detached-root pins must follow attach and move operations.
- **Watch out**: Retry collection when a holder is borrowed, lift the destination in `move_tree`, and propagate `MOVE_MOUNT_BENEATH` to peers before reparenting the covered mount onto the moved root.
- **Source**: 0e02d7cd, 2609ab43, 3a90a0ef, 515ecd7f, f6bb8899, c5be5c77, fa4ebff0

### D7: `Mounts::alloc_dev` skips reserved device numbers and `ROOT_DEV`

- **What**: Centralize dynamic filesystem device allocation in `Mounts::alloc_dev` starting at `FIRST_ALLOC_DEV = 0x30`, skipping `< 0x30` and `ROOT_DEV` (including wraparound from `u64::MAX`), and route `boot_tmpfs`, `add_mount_inner`, `mq_dev`, and `sys_dev` through it.
- **Why**: Sequential `Mounts::next_dev` increments from `0x30` could collide with `ROOT_DEV` (`0x801`) after ~2,001 mounts and corrupt `sb_flags` and `sb_busy`.
- **Tradeoffs**: Device numbers remain sequentially allocated without recycling freed IDs.
- **Watch out**: Any new fixed device number at or above `0x30` must also be excluded in `Mounts::alloc_dev`.
- **Source**: 0160070e

### D8: Mount queries use unique IDs and the Linux 6.12 ABI

- **What**: Assign monotonic 64-bit mount and namespace IDs, reserve an ID for `ANON_MOUNT`, and use mount IDs for `statmount` lookup and forward or reverse `listmount` pagination.
- **Why**: `statmount` and `listmount` need stable identities across topology changes and must respect the caller's view of the target namespace.
- **Tradeoffs**: Unique-ID lookups scan attached mounts, and the query ABI uses the 24- and 32-byte `mnt_id_req` layouts, reserves `spare` as zero and limits `STATMOUNT_*` to bits `0x01..0x80`.
- **Watch out**: Explicit mount IDs and nonzero cursors must exceed `1 << 31`, and an inaccessible foreign namespace gives `ENOENT` while an unreachable mount in the selected namespace requires `CAP_SYS_ADMIN` over its owner or gives `EPERM`.
- **Source**: fa4ebff0, 843b2111

### D9: Filesystem contexts carry mounts from creation through reconfiguration

- **What**: `fsopen` and `fsconfig` share instance creation with `mount(2)`, `fsmount` transfers the pending anonymous tree to an `O_PATH` fd after checking procfs/sysfs visibility, and the original context or one opened by `fspick` can reconfigure the instance.
- **Why**: Checking requested attributes against inherited locks (including a read-only superblock) lets callers retry after `EPERM` and then reuse the context to change only explicitly selected flags.
- **Tradeoffs**: The context pins the mount for reconfiguration after `fsmount`, and fd exhaustion (`EMFILE`) currently leaves the tree awaiting mount.
- **Watch out**: `fsconfig` checks negative fds and argument shape before context lookup, acquires typed values before matching flags by key, and accepts `dirsync` at parse time but returns `EINVAL` at reconfiguration.
- **Source**: fa4ebff0, 843b2111, 44857822

### D10: nsfs walks live mount namespaces in unique-ID order

- **What**: For `NS_MNT_GET_NEXT` and `NS_MNT_GET_PREV`, `Vfs::adjacent_ns` selects the nearest live non-anonymous namespace strictly above or below the supplied unique ID.
- **Why**: Each ioctl must return the adjacent namespace even when intervening IDs belonged to namespaces that have exited.
- **Tradeoffs**: Each step scans the initial namespace and the weak registry, avoiding a second index to maintain at teardown.
- **Watch out**: Anonymous namespaces created for `open_tree` clones and `fsmount` must stay out of both directions of the walk.
- **Source**: 12dc46be

### D11: Filesystem contexts share overlay layer parsing with legacy mounts

- **What**: Track `lowerdir=` separately from incremental `lowerdir+` and `datadir+` options, use the overlay helpers for splitting and appending layers, and pass pinned paths through the common resolver.
- **Why**: Both mount APIs need the same layer ordering, escaping and metacopy validation, including literal colons in incremental layer names.
- **Tradeoffs**: The context supports string parameters alongside paths and file descriptors whose layers it must keep pinned.
- **Watch out**: Each new overlay option must also parse in isolation when `FsContextFile::option` validates it.
- **Source**: ef32d35f

### D12: Mount crossings index `Mounts::children` and `writers` deduplicates shared fd tables

- **What**: Look up `mounts.children.get(&node.mnt())` in `Vfs::mounted` (O(1) on childless mounts, scanning reverse attached then reverse detached via `partition_point`) and deduplicate `res.fds` by `Rc::as_ptr` iterating `fds.files()` in `writers`.
- **Why**: Linearly scanning every attached and detached mount on each path component and re-scanning shared `FdTable`s per thread via `open_fds()` wasted CPU and allocations.
- **Tradeoffs**: `Vfs::mounted` depends on `Mounts::children` preserving attached-before-detached ordering as checked by `verify_index()`.
- **Watch out**: Any future mount-table mutation that bypasses `Mounts::children` maintenance will break mount-crossing resolution.
- **Source**: 0dbe5b03

### D13: Mount sweep helpers forward `&mut Kernel` and `check_ephemeral` to tmpfs eviction

- **What**: Pass `&mut Kernel` or `&mut Cx` and `check_ephemeral` (`true` on exit, flag-gated on syscall end, `false` on tmpfs remount) through `collect_released`, `collect_unused`, and `reconfigure_super` into `evict_unlinked_tmpfs`.
- **Why**: Mount sweep entry points bridge syscall and exit sweeps into ephemeral memfd eviction so `evict_unlinked_tmpfs` (`kernel/vfs` D78) can clean `Kernel::seals` uniformly.
- **Tradeoffs**: Widens internal mount sweep helper signatures from `&Kernel` to `&mut Kernel`.
- **Watch out**: Keep all callers holding `&mut Kernel` or `&mut Cx` under the BKL when invoking these sweep helpers.
- **Source**: 3a3fe189

## Superseded

- ~~The `fsopen` family returns `ENOSYS` (`kernel/vfs` D7, round 168)~~ → replaced by **D9** in fa4ebff0 (2026-11-29)
- ~~Classifying forward `listmount` cursor `u64::MAX` wraparound as a confirmed bug in `kernel/mount.md` (5980ca1d)~~ → replaced by **D3** in efe5bddb (2026-12-12)
