# kernel/mount Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/mount.md` and pre-split D2, D4, D6–D8, D10, D30, D32, D35, D48, D52, D53 in `.agents/decisions/kernel/vfs.md`.
>
> Verified: 2026-12-21 (full refresh: 16 claims independently verified — 11 confirmed, 4 partial patched, 1 refuted patched; 6 confirmed bugs/debt recorded below)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: restored host shared-storage mounts and the sdcard alias)

## Responsibilities

Boot mounts, classic and Linux 6.12 guest mount syscalls, cross-namespace mount graph and unique IDs, superblock/instance state, propagation, mount locks, `fs.mount-max`, namespace cloning and anonymous trees, holder/busy checks, and detached-tree/post-syscall collection.

Owned in `core/kernel/src/`: `syscall/mount.rs` (excl. tmpfs options in `kernel/vfs` and overlay options/sweep in `kernel/overlay`), `syscall/mount/{context,query}.rs`, and `vfs/mod.rs` mount-table/namespace methods (`Mount`, `Mounts`, `MntNs`, `Propagation`, `Index`, `GroupAlloc`, `Vfs` mount APIs). Outside: walks, flag checks, chroot, tmpfs options/storage (`kernel/vfs`); overlay options/layers/sweep (`kernel/overlay`); ns syscalls/ucounts (`kernel/ns`); `/proc/<pid>/{mounts,mountinfo}` formatting (`kernel/procfs`); fd pinning (`kernel/files`); FUSE/inotify/tty/IPC internals.

## Key types

- `Node` / `Dentry` / `MountId` — `Node` (`Store`, `Pseudo`, `Overlay`, `Fuse`) tags a backend object with `MountId` (`u32`, `1..=10` boot, `ANON_MOUNT = 5` pseudo-mount ID, dynamic from `11`, never reused; `in_mount` retags; `Node::ROOT` = `Store(ROOT_MOUNT, ROOT)`); `Dentry` is `(Node, Vec<u8>)`.
- `Mount` / `MountLocation` — `Mount` holds monotonic `unique_id` (from `(1 << 31) + 1`, kept on move/detach, fresh on clone; `ANON_MOUNT_UNIQUE_ID = 1 << 31`), `id`, `ns`, `fs`, `dev`, `source`, `root`, `point` (`parent()` derives parent ID; `None` on ns/anon roots and disconnected mounts), `at`/`root_at`, `root_gone`, `flags` (`ms::PER_MOUNT`), `locks` (`lock::*`), `expiring`, `prop`, `owner: Option<Rc<UserNs>>` (`None` = initial), `pin`, `ns_pin`; `MountLocation` is `Point(Node, Option<Dentry>)` or `Anonymous(u64)`.
- `Mounts` / `MountLoc` — `Mounts` owns attached `list` (mountinfo order), `detached`, `by_id` (`MountLoc::{Attached, Detached}`), `children` (sorted by `loc_key`), `next`, `next_dev`, and `tmpfs`/`proc_ns`/`sys_ns`/`mq_dev`/`devpts`/`sb_flags`; `Drop` subtracts `detached.len()` from `DETACHED_MOUNTS`.
- `MntNs` / `FsContext` — `MntNs` holds `unique_ns_id` (from `1`), nsfs `id` (`INIT_MNT_NS = 4_026_531_841`, dynamic from `4_026_532_160`), `owner`, `anon`, and `sweeps` (`Drop` sets `VFS_DEAD_MNT_NS` on non-initial namespaces); `FsContext` holds `Rc<MntNs>` + `root`/`cwd`/`umask`; `Vfs` owns `init_ns`, weak `namespaces`, `sweep_bits`, and `ns_events`.
- `Fs` / `ms` / `lock` / `attr` / `move_flags` — `Fs`: `Store`, `Tmpfs`, `Proc`, `Pts`, `Sys`, `Cgroup`, `Nsfs`, `Mqueue`, `Overlay`, `Fuse`; `ms`: `PER_MOUNT`, `PER_SB`, `REMOUNT_SB`; `lock`: `MOUNT`/`READONLY`/`NODEV`/`NOSUID`/`NOEXEC`/`ATIME`; `attr`: `MOUNT_ATTR_*` (`attr::to_ms`); `move_flags`: `MOVE_MOUNT_*` (`MASK`).
- `Propagation` / `PropagationType` / `Target` / `Index` / `GroupAlloc` — `Propagation` (`group`, `master`, `unbindable`; `of_bind`, `of_slave_copy`); `Target` (`ns`, `point`, `at`, `group`, nearest-first `masters`); `Index` (attached positions, non-self children, spots, non-anon peer/slave maps); `GroupAlloc` (lowest unused positive ID across `list` and `detached` `group`/`master`).
- `FsContextFile` / `Phase` / `ParamValue` / `LayerPaths` — `FsContextFile` (`FileKind::FsContext`) holds `Phase` (`Create`, `Reconfigure(Box<Mount>)`, `AwaitingMount(Rc<MntNs>, MountId)`, `Failed`), `fs`, `name`, `source`, `sb_flags`/`sb_mask`, `options`, `fuse_fd`, overlay `LayerPaths` (`LayerPath::drop` calls `vfs::released`), and 8-entry `log`; `ParamValue` holds copied `Flag`/`String`/`Binary`/`Path`/`File`.
- `Request` / `StatMount` / `MountLine` — `Request` parses `mnt_id_req` (`REQ_VER0 = 24`, `REQ_VER1 = 32`); `StatMount` packs a 512-byte header + NUL-terminated strings; `MountLine` (`pseudo.rs`) formats `/proc/<pid>/{mounts,mountinfo}`.
- `Cached` / `NsPin` / `tl_sweep::ReleasedInos` — `Cached` is the lockless root snapshot rebuilt by `rebuild_cached()`; `NsPin` is `kernel/inotify`'s stashed nsfs handle; `ReleasedInos` (`None`, `Some { inos: [u64; 16], len }`, `Any`) feeds `collect_released`.

## Public entry points

- Syscalls (`syscall/mod.rs`): `umount2` (39), `mount` (40), `pivot_root` (41), `open_tree` (428), `sys_move_mount` (429), `fsopen` (430), `fsconfig` (431), `fsmount` (432), `fspick` (433), `mount_setattr` (442), `statmount` (457), `listmount` (458).
- Namespace/graph (`Vfs` / `Mounts`): `Vfs::{open, open_with_gpu, open_with_devices, init_ns, find_ns, find_unique_ns, adjacent_ns, pinned_ns, ns_root, ns_root_mount, mounts, mount, mount_ns, unique_mount_id, find_unique_mount, mount_reachable, has_instance, mount_root, any_mount_root, children, subtree, count_in, mounted, any_ns_over}`, `Mounts::{alloc_dev, get, get_attached, get_mut, get_attached_mut, push_attached, set_point, rebuild_index, boot, boot_tmpfs, store_points, cached}`.
- Mutation/propagation (`Vfs`): `add_mount`, `add_mount_unattached`, `clone_mount`, `clone_ns_mount`, `add_copies`, `attach_tree`, `move_mount`, `attached`, `propagation_targets`, `propagate`, `propagated_busy`, `umount_tree`, `set_propagation`, `set_mount_prop`, `update_mount`, `set_mount_attrs`, `set_root_at`, `set_expiring`, `touch_mount`, `mounts_changed_ns`, `copy_ns`, `anon_ns`.
- Consumers (`Vfs` / `FsContextFile`): `Vfs::{mount_flags, accessed, readonly, sb_readonly, sb_readonly_node, sb_flags, set_sb_flags, mount_dev, dev_of, fs_of, mounts_from, root_path, type_of, sb_options, mount_events_of, mount_nodes, is_store_point, is_point_in, roots_removed, detach_store_point}`, `FsContextFile::{read_log, note_mounts}`.
- Lifetime/sweeps: `vfs::released`, `Vfs::{released_detached, has_dead_ns, has_inode_sweep, has_sweep_work, has_mount_or_tmpfs_sweep, defer_collect, collect}`, `syscall::mount::{collect_released, collect_unused}` (`context.rs` tests pass `ReleasedInos::Any`).

- Host attachment: `Vfs::mount_shared_storage` called by `Machine::mount_shared_storage`.

## Data flow / lifecycle

### Boot mounts and mount identity

- `Vfs::open` calls `open_with_devices(dir, false, false, false)` (`open_with_gpu` sets GPU); `Store::open` empties volatile `dev/shm` and `run` on exclusive boot, skipping cleanup when joining an active store.
- `boot_mount_points` only probes `/proc`, `/dev`, `/sys`, `/run`, `dev_nodes_present`, and missing `/etc/resolv.conf` in the store (running `ensure_dev_nodes` + re-probe if missing, and writing `nameserver 127.0.0.53` if `/etc/resolv.conf` absent), while `Vfs::open_with_devices` installs the boot mounts (`/` through `/run`).
- Boot mounts are private, unlocked, init-userns owned, lack `sb_flags`, and use `RELATIME` (missing dirs skipped; `/tmp` stays in store): `/` (`ROOT_MOUNT = 1`, `Store`, `ROOT_DEV = 0x801`, `appine`), `/proc` (`2`, `Proc` `0x17`, `NOSUID|NODEV|NOEXEC`), `/dev` (`7`, `boot_tmpfs` `0755` + `dev::populate` or store fallback; `gpu`/`audio` require `DEV_MOUNT` else `ENODEV`), `/dev/pts` (`3`, `Pts` `0x18`, `NOSUID|NOEXEC`), `/dev/shm` (`8`, `boot_tmpfs` `01777`, `NOSUID|NODEV`), `/dev/mqueue` (`9`, `Mqueue` `0x13`, `NOSUID|NODEV|NOEXEC`), `/sys` (`4`, `Sys` `0x16`, `NOSUID|NODEV|NOEXEC`), `/sys/fs/cgroup` (`6`, `Cgroup` `0x1a` on `CGROUP_POINT` if `SYS_MOUNT`, `NOSUID|NODEV|NOEXEC`), `/run` (`10`, `boot_tmpfs` `0755`, 20% RAM pages, `819200` inodes, `NOSUID|NODEV`; `display` populates socket else `ENODEV`).
- `ANON_MOUNT = 5` (`ANON_MOUNT_UNIQUE_ID = 1 << 31`) is an unmounted pseudo-mount ID for anonymous descriptors rather than an installed mount; dynamic IDs start at `11` and `(1 << 31) + 1`; `Mounts::alloc_dev` allocates from `0x30`, skipping `< 0x30` on `u64::MAX` wrap and `ROOT_DEV`.

### Classic mount(2) dispatch and instance creation

- `mount(2)` reads `fstype`/`source`, probes `data` (1 B `EFAULT`, then C str <= 4096 B or empty), walks `target` (`follow = true`), saves `resolved`, and lifts `top = vfs.mounted(node)` (dropping `at`).
- Strips `MS_MGC_VAL`, rejects `MS_NOUSER` (`EINVAL`), checks `may_mount` (`CAP_SYS_ADMIN` in caller's mount-ns owner, `EPERM`), defaults `RELATIME` unless `NOATIME` (`MS_STRICTATIME` clears both), and dispatches `MS_REMOUNT` (on unlifted `resolved`), `MS_BIND`, propagation type (`MS_SHARED`/`SLAVE`/`PRIVATE`/`UNBINDABLE`), `MS_MOVE`, or new mount (`FsContextFile::new` + `create_mount` on `top`).
- `create_mount` checks null/unknown type (`EINVAL`/`ENODEV`), `CAP_SYS_ADMIN` over caller IPC/PID/net/cgroup ns owner for mqueue/proc/sysfs/cgroup2 (`EPERM`), and `visible_locks` for `Point`; attached `Point` checks `may_mount_on` (rejecting `OpenFd`/`OpenExe`/`Fd`/`FdInfo` -> `ENOENT`), `check_mnt` (`EINVAL`), root conflict (`EBUSY`: mqueue IPC ID, sysfs netns ID, or cgroup2 kind alone), dir type (`ENOTDIR`), and `plan_attach` (`exclusive` singleton reuse -> `EBUSY`).
- Options run after quota planning; fresh instances call `new_superblock` (`sb_flags` + `owner`), singleton reuse calls `set_owner` keeping sb flags; store (`ext4`) and `nsfs` cannot mount by name:
- `proc` allocates fresh dev, maps non-init PID ns in `proc_pid_ns`, `owner = PID ns owner`; `devpts` allocates `PtsRoot(dev)` mapping UID/GID in caller ns, `owner = mounter`; `tmpfs` allocates detached store dir with limits/`noswap`, `owner = mounter`; `overlay` allocates instance + layer pins, `owner = mounter`.
- `sysfs` reuses `0x16` in init netns or creates one dev per non-init netns (`owner = initial`); `cgroup2` reuses `0x1a` rooted at caller cgroup ns root ID, empty name, gen 0 (`owner = initial`); `mqueue` uses `0x13` (init IPC) or lazy `mq_dev`, pinning IPC ns (`owner = IPC ns owner`).
- `fuse`/`fuse.subtype` parses options before fd lookup (`EINVAL` on `fuse.`, dual subtype, bad fd): attached `FuseDev` reuses connection (`ENOTCONN` if collected, `EBUSY` if `exclusive`, keeping conn owner); fresh FUSE needs `rootmode`/`user_id`/`group_id` and `FuseDev` in caller userns (`EINVAL`), sets `sb_flags`/`owner = mounter`, attaches dev, queues `FUSE_INIT`, and calls `fast_changed`.

### Visibility, locks, and bind trees

- `visible_locks` returns `Ok(0)` unconditionally when `!matches!(fs, Fs::Proc | Fs::Sys)` (before the init-userns bypass or witness check), bypasses when init userns owns caller's mount ns, else checks attached mounts (`vfs.mounts()`) for a same-`fs` full-root witness in caller's ns (`EPERM`) with no direct `lock::MOUNT` child except empty sysfs `CGROUP_POINT`, enforces `RDONLY` on locked `READONLY`/`sb_readonly` and matching atime on locked `ATIME`, and transfers `lock::READONLY`/`ATIME`.
- `bind` requires nonempty source, follows final symlinks, checks `may_mount_on`, dir equality (`ENOTDIR`), not unbindable, `check_mnt` (`EINVAL`), and `!has_locked_children` if non-recursive (`lock::MOUNT` child on `src` or `at`/`point` under `src`, `EINVAL`); `MS_REC` runs `plan_copies` (DFS pruning unbindable, `EPERM` if pruned has `lock::MOUNT`).
- After `plan_attach`, `add_mount_unattached` adds bind root (keeps `fs`/`dev`/`flags`/`source`, file `root_at`, `locks & !lock::MOUNT`, `of_bind()`, empty `owner`/`pin`/`ns_pin`), `add_copies` clones descendants (keeps `locks`/`owner`/`pin`/`ns_pin`/`root_at`/`root_gone`, clears `expiring`), then `attached` and `propagate`.
- `bind_ns` accepts `NsFile` on foreign source mounts (`ENOENT` if gone), requires `cx.mnt_ns() < pinned.id` (`EINVAL`), checks target `check_mnt`/`may_mount_on`/non-dir (`ENOTDIR`), plans quota, adds zero-flag nsfs mount with `pin`/`ns_pin`, and propagates.

### Remounts and read-only transitions

- `remount` requires an exact attached root in caller ns (`EINVAL`), keeps omitted atime bits, and enforces `Mount::keeps_locked` (`EPERM` clearing locked `RDONLY`/`NODEV`/`NOSUID`/`NOEXEC` or changing locked atime).
- Full remount (`reconfigure_super`) parses tmpfs options first, checks `CAP_SYS_ADMIN` over `m.owner` (default initial, `EPERM`), rejects mask outside `ms::REMOUNT_SB` (`EINVAL`), checks `sb_busy` on rw->ro (`EBUSY`), rejects rw lower-only overlay (`EROFS`), calls `evict_unlinked_tmpfs_refresh(cx.k(), vfs)` before `remount_tmpfs` on `Fs::Tmpfs` (forbids enabling `noswap` when off, nonzero cap on unlimited, or cap < usage -> `EINVAL`; `0` = unlimited; `inode32`/`64` changeable; mode/uid/gid fixed), and updates `sb_flags`; bind remount checks `writers` when setting per-mount `RDONLY` (`EBUSY`). Both update `m.flags` + `fast_changed`.
- `writers` scans writable handles in `Rc::as_ptr`-deduplicated fd tables (`fds.files()`) and loop backings: non-memfd (`!seals`) `Regular`, `Proc`, `Fuse` (excl. `O_PATH`, specials, mappings alone). `sb_busy` checks `writers` on `dev` then deleted holders (non-memfd store `nlink == 0`, unlinked overlay, cached FUSE `unlinked`) across open/Unix/loop files, task roots/cwds, `Mm::mapped_file_inos`, and group store/overlay exes.

### Propagation changes, planning, and attachment

- `change_type` uses `any_mount_root` on lifted target (attached or detached, no `check_mnt`) for `MS_SHARED`/`SLAVE`/`PRIVATE`/`UNBINDABLE` (+ `MS_REC`/`MS_SILENT`) via `set_propagation`; `attached` promotes subtrees attached under `group != 0` parents to `Shared`.
- `Shared` keeps existing `group`/`master` and assigns lowest free positive groups via `GroupAlloc::of` to ungrouped mounts, clearing `unbindable`; `Slave` moves departing `group` to `master` (leaving ungrouped/`unbindable` untouched); `Private` clears all; `Unbindable` clears `group`/`master` and sets `unbindable`. `Mounts::leave_groups` scans `list` + `detached` and memoizes master chains to redirect surviving slaves to nearest surviving master or `0`.
- `plan_attach` calls `propagation_targets` (`Index` excl. live anon ns; walks peers then slaves DFS with nearest-first `masters`, keeping targets where translated `point == root` or `root.in_mount(0)` in `fs_ancestors` of `at` dir/`point`) and enforces `Kernel::mount_max` via `any_ns_over` (`1` new, `1 + plan.len()` bind, `count_in` anon move, `0` local ordinary move, subtree per target -> `ENOSPC`; equality/0 pass; anon clones, `copy_ns`, boot skip).
- `propagate` snapshots subtree and indexes occupants: peers get `of_bind`, slaves take `master` from nearest receiving group (shared slaves share one new group vector per `t.group`), cross-owner copies apply `locked_tree` (copy roots clear `lock::MOUNT`), `Index::at_place` tucks occupants onto copy roots, and affected namespaces emit `mounts_changed_ns`.

### Modern mount API and fd lifetime

- `walk_at` enforces per-call empty-path (`ENOENT`) and final-symlink flags, returning `cwd` on empty `AT_FDCWD`, fd node (`EBADF`) + `current_dentry` on live non-dir fds, or `Vfs::walk` (named lookups and `..` lift; `.`, `/`, empty-path fds, magic links do not).
- `open_tree` validates flags (`AT_RECURSIVE` requires `OPEN_TREE_CLONE`, `EINVAL`; `may_mount` before clone walk): non-clone returns `O_PATH` fd (synthetic nsfs path for unattached `NsFile`); clone returns `O_PATH` fd with `OpenFile::tree = Some(anon_ns)` via `clone_ns_mount` (unattached `NsFile`) or `clone_mount` + `add_copies` (rejects unbindable, checks `check_mnt` except attached nsfs roots, `has_locked_children` if `!AT_RECURSIVE`), pinning FUSE/nsfs before `install_fd` (`EMFILE`) + `fast_changed`.
- `alloc_anon_ns` charges `Counted::Mnt` to mount-ns owner + caller euid (`ENOSPC`) before `vfs.anon_ns`; `anon_root_ns` exempts parentless `anon` mounts from `check_mnt` in `mount_setattr`/`move_tree` and shared-parent checks in `move_tree`.
- `sys_move_mount` checks `may_mount`, rejects `SET_GROUP | BENEATH` (`EINVAL`), and walks `from` then `to`: `SET_GROUP` needs attached live non-anon roots, `CAP_SYS_ADMIN` in both owners (`EPERM`), same `fs`/`dev`, `to.root` under `from.root`, `from` grouped, `to` ungrouped (`unbindable` ok), setting `of_bind`/`of_slave_copy` via `set_mount_prop` + `fast_changed`.
- `move_tree` (`sys_move_mount` / `MS_MOVE`) lifts `target`, requires attached source root (`check_mnt` unless `anon_root_ns`) and in-ns `target`, rejects `lock::MOUNT` on source, dir mismatch, shared source parent, or unbindable subtree onto shared target (`EINVAL`), `target` under `src` (`ELOOP`), and `mnt_ns_loop` (`caller_ns < min_pinned`, target `ns < min_pinned`, `EINVAL`); `BENEATH` requires lifted `top != caller root`, unlocked `top`, attached in-ns `top` parent, unovermounted `src`, `src` not under `top.root`, and no propagation onto `top`/`src`. Attaches via `attach_tree` + `release_anon_ns` (clears `OpenFile::tree` on borrowable open/Unix-in-flight files) or `move_mount`, runs `attached` + `propagate`, and for `BENEATH` tucks `top` onto `src`.
- `fsopen` (`CLOEXEC`, `may_mount`, name <= 255 B, rejects `fuse.`/`ENODEV`) installs `O_RDWR` `FsContextFile` (`Phase::Create`); `fspick` requires attached in-ns root (`EINVAL`) and installs `Phase::Reconfigure(Box<Mount>)` with `sb_flags`; context fds implement `read_log` (`ENODATA`/`EMSGSIZE`), `lseek -> ESPIPE`, `write -> EINVAL`, `fstat -> 0o600`, procfs `anon_inode:[fscontext]`.
- `fsconfig` checks `fd < 0` (`EINVAL`), unknown cmd (`EOPNOTSUPP`), and arg shape (`EINVAL`) before fd lookup, copies values (`<= 255` B strings with `ENAMETOOLONG -> EINVAL`, `1..=1 MiB` binary, nonempty `SET_PATH` else `ENOENT`, `SET_FD`) before phase check (`Create | Reconfigure`, else `EBUSY`), matches common sb flags by key regardless of variant, pins overlay `LayerPaths` (no `lowerdir=` + `lowerdir+`/`datadir+`) and `FuseDev`, validates per-fs options (8-entry `EINVAL` log), runs `CMD_CREATE`/`EXCL` (`alloc_anon_ns` + `create_mount`; `FUSE_RETRY` keeps `Create`, errors set `Failed`, success sets `AwaitingMount` and clears pins), and runs `CMD_RECONFIGURE` (`reconfigure_super`; `dirsync -> EINVAL`; refreshes `sb_flags` + `fast_changed`).
- `fsmount` checks `may_mount`, `CLOEXEC`, 32-bit `MOUNT_ATTR_*` (no `IDMAP`), valid atime, rejects `Create | Failed` (`EINVAL`), calls `visible_locks` before `AwaitingMount` (`EBUSY` if `Reconfigure`), installs `O_PATH` fd (`pin_fuse_path` + `tree`), updates `flags`/`locks`, clears params, and sets `Phase::Reconfigure`.

### Mount queries and procfs output

- `statmount` / `listmount` (`query.rs`) read `mnt_id_req` (`size` in `24..=4096`, nonzero `spare -> EINVAL`, nonzero >32 -> `E2BIG`, `id <= 1 << 31 -> EINVAL`), require output below `TASK_SIZE_MAX = 1 << 48` (`EFAULT`), resolve scope (`ns == 0`/own -> caller root; foreign `unique_ns_id` -> live non-anon `ns` + `CAP_SYS_ADMIN` over owner else `ENOENT` -> `ns_root_mount`), and require `mount_reachable` or `CAP_SYS_ADMIN` over target ns owner (`EPERM`).
- `statmount` rejects nonzero `flags` (`EINVAL`), masks `param` to `0x01..=0x80`, early-returns `EOVERFLOW` if `size == 512` with string bits, encodes `SB_BASIC` (64-bit `huge_decode_dev`-style major `(dev >> 8 & 0xfff) | (dev >> 32 & !0xfff)` and minor `(dev & 0xff) | (dev >> 12 & !0xff)`, `fs_magic`, `sb_flags & (RDONLY|SYNCHRONOUS|DIRSYNC|LAZYTIME)`), `MNT_BASIC` (root parent -> self), `PROPAGATE_FROM` (nearest reachable peer via `master`), `FS_TYPE`, `MNT_ROOT`, `MNT_POINT` (empty if unreachable), `MNT_NS_ID`, `MNT_OPTS`, returns `EOVERFLOW` if strings exceed `size`, else truncates fixed header to `min(size, 512)` with full length in `SIZE`.
- `listmount` allows `LISTMOUNT_REVERSE` (`1`), rejects `count > 1_000_000` (`EOVERFLOW`) and `0 < cursor <= 1 << 31` (`EINVAL`), collects direct attached children under `origin` (`LSMT_ROOT = u64::MAX` -> scope root + `mount_root(&origin)`, else target mount root) + attached subtrees in `ns`, filters by cursor (`< cursor` reverse, `>= cursor.wrapping_add(1)` forward), sorts by `unique_id`, and truncates to `count`.
- `pseudo::mounts` runs one `Store::snapshot` via `Vfs::mounts_from`, skipping unreachable mounts and formatting `MountLine` via `root_path` (`m.root_at` or `fs_path` + `//deleted` when `root_gone`, parent `0` on roots), `type_of` (`fuse.<subtype>`), `sb_options`, and `sb_flags`; `pseudo::poll_event` binds `/proc/<pid>/{mounts,mountinfo}` to `Vfs::mount_events_of(ns_id)`.

### Attribute updates and pivot_root

- `mount_setattr` checks `flags`, `size` (`32..=4096`), `may_mount`, nonzero tail (`E2BIG`), returning `0` if `set | clr | propagation == 0`; validates propagation, 32-bit attrs, atime (`clr` needs `0x70`, `NODIRATIME` independent, `set` beats `clr`), and `IDMAP` (clear/`> i32::MAX` `EINVAL`, missing `EBADF`, non-userns `EINVAL`, init userns `EPERM`, other `EINVAL`), walks target (`anon_root_ns` exempt), validates `keeps_locked` + `writers` across all targets in `set_mount_attrs` (`mounts_changed_ns` only if flags changed), and calls `fast_changed`.
- `pivot_root` checks `may_mount`, walks `new_root` then `put_old` as dirs (`ENOTDIR`), lifts `put_old` only, checks `check_mnt` on all three, rejects shared `put_old`/parents or `lock::MOUNT` on `new_root` (`EINVAL`), unlinked store dirs (`ENOENT`), and paths in current root mount (`EBUSY`), requires exact roots with `put_old` under `new_root` under old root (`EINVAL`), runs three `move_mount`s (keeping `point: None` when replacing a parentless root or keeping `root_mnt.point` on chrooted sub-mount roots, and emitting `mounts_changed_ns` 3 times or 5 times when `root_mnt.locks & lock::MOUNT != 0` transfers `lock::MOUNT`), updates task `root`/`cwd` independently, and calls `fast_changed`.

### Unmount, expiry, and holder accounting

- `umount2` validates flags (`MNT_FORCE | MNT_DETACH | MNT_EXPIRE | UMOUNT_NOFOLLOW`), walks via `resolve_mountpoint` (preserving expiry), checks `may_mount` and init-userns `CAP_SYS_ADMIN` for `MNT_FORCE` (`EPERM`), lifts target, requires attached in-ns root without `lock::MOUNT` (`EINVAL`).
- `MNT_EXPIRE` rejects `FORCE | DETACH | own_root` (`EINVAL`) and `busy` (`EBUSY`), sets `expiring` (`EAGAIN`) on first call (`touch_mount` clears on access), and proceeds on second; `MNT_FORCE` on `Node::Fuse` aborts connection before own-root/busy checks; own root without `DETACH` checks `check_super_admin` if ro else remounts superblock `RDONLY` + `fast_changed`; `point.is_none()` gives `EINVAL` (`DETACH`) or `EBUSY`.
- Without `MNT_DETACH`, `busy` (children or `in_use`) or `propagated_busy` gives `EBUSY`; `umount2` runs `umount_tree`, `collect_now`, and `fast_changed`.
- `try_in_use` scans task roots/cwds, distinct-mm `mapped_mounts`, fd/Unix/loop files via `note_file_mount` (`file.node()`, `MessageQueue`, `FsContext` layers + `Reconfigure` mount when `collecting`, `Pty`), and live-group `ExeFile::mnt`.
- `propagated_busy` rejects `EBUSY` if any counterpart with `0` children or `1` root-covering child is in `in_use` (even if `lock::MOUNT`); `umount_tree` gathers counterparts per `(parent_group, normalized_place)`, marks bottom-up, detaches unlocked marked candidates + non-covering descendants, reparents surviving covering children up, and calls `detach` (moves to `detached`, increments `DETACHED_MOUNTS`, runs `make_private`, keeps `point`/`at` only on `lock::MOUNT` mounts whose distinct parent leaves together).

### Copying and entering namespaces

- `clone` rejects `CLONE_NEWNS | CLONE_FS`; `unshare(CLONE_NEWNS)` implies `CLONE_FS`; both check `Counted::Mnt` and call `new_mnt_ns` (`Vfs::copy_ns`, or `MntNs::standalone` without VFS).
- `Vfs::copy_ns` snapshots attached mounts in `from`, skips `NsRef::Mnt` mounts and recursive `children`, preallocates IDs, clones with fresh `unique_id`s, retagged nodes/dentries, cleared `expiring`, preserved `dev`/`owner`/`pin`/`ns_pin`/`root_gone`, and cross-userns `locked_tree` + `of_slave_copy`, registers `Weak<MntNs>`, and calls `rebuild_cached()` without bumping `ns_events`.
- `Vfs::adjacent_ns` walks `init_ns` and live non-anon `namespaces` by `unique_ns_id` for `NS_MNT_GET_NEXT`/`PREV`; `setns` validates all kinds first, checks `set.mnt` creds (`CAP_SYS_ADMIN` over target owner and `CAP_SYS_CHROOT | CAP_SYS_ADMIN` in current/target userns on original creds) before shared-fs `EINVAL` unless `CLONE_NEWUSER` is also passed via pidfd (where `userns_install` checks `fs_shared` first), and sets `root`/`cwd` to `vfs.ns_root(ns.id)`.

### Removed mount points, sweeps, and deferred collection

- Store unlink/rmdir/overwrite checks `is_store_point` (`EBUSY`) and calls `detach_store_point` + `roots_removed`; overlay remove/rename checks `is_point_in` (`OvlId`) and calls `detach_overlay_point`; both detaches set `VFS_COLLECT_PENDING` and emit `mounts_changed_ns`, while `roots_removed` marks matching `root_at` entries `root_gone` (recording `root_at` on linkless removals) without notifications.
- `OpenFile::drop`, `FsContext`, `ExeFile::drop`, `MountPin::drop`, `LayerPath::drop`, and `FsContextFile::drop` (`Reconfigure`) call `vfs::released`, short-circuiting if `DETACHED_MOUNTS == 0` and else deduplicating `<= 16` IDs in `RELEASED` (17th -> `ANY_MOUNT`) + setting `VFS_RELEASED`.
- At syscall end (`run_post_syscall_sweeps`), `post_syscall_sweeps` gates on `has_local_sweeps` (`tl_sweep::any()`, `vfs.has_sweep_work()`, `ipc_dead`, `cgroups`), `fuse::SWEEP`, or `mm::has_unmapped_fills`, consumes `check_ephemeral` + `released_inos: ReleasedInos`, and calls `collect_released(k, vfs, check_ephemeral, released_inos)` when `check_ephemeral || !released_inos.is_empty() || tl_sweep::has(VFS_RELEASED) || vfs.has_mount_or_tmpfs_sweep()`.
- `collect_released` gates `evict_unlinked_tmpfs_for_released(k, vfs, check_ephemeral, released_inos)` on `check_ephemeral || !released_inos.is_empty() || vfs.has_inode_sweep()`, then calls `collect_now` if `released_detached() || has_dead_ns()` (`context.rs` tests pass `ReleasedInos::Any`); `collect_unused` on exit runs `evict_unlinked_tmpfs(k, vfs, true)` then `collect_now`.
- `collect_now` runs `try_in_use(k, true)` (`defer_collect()` on borrow conflict) and `Vfs::collect`: clears `VFS_COLLECT_PENDING`/`VFS_DEAD_MNT_NS`, prunes dead `namespaces`/`ns_events`, locally detaches dead-ns mounts, runs `keep_used` on `detached` (retaining held mounts + descendants, disconnecting orphans, decrementing `DETACHED_MOUNTS`), drops unmounted `overlays`/`fuse`, prunes `proc_ns`/`sys_ns`/`devpts`/`tmpfs_file_ranges`/`tmpfs`, removes detached tmpfs dirs outside the borrow, and recurses if `has_dead_ns()` re-armed.

### Host shared-storage mounts

`Vfs::mount_shared_storage` creates missing `/storage/emulated/0` store directories and mounts
one init-owned `fuse.shared_storage` instance there with source `shared_storage` and
`NOSUID | NODEV | NOEXEC | RELATIME`. A missing `/sdcard` becomes a symlink to the canonical
path; an existing directory receives an alias mount of the same instance. Existing symlinks
must resolve to the canonical directory; unrelated entries fail. Covered store contents remain
intact, host root opening is lazy, and a duplicate attachment returns `EBUSY`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process` / `kernel/exec`: `syscall/mod.rs` (syscalls `39..=41`, `428..=433`, `442`, `457..=458`, `collect_released`), `task.rs` (`FsContext`, `collect_unused`), `process.rs`/`syscall/proc.rs` (`mount_flags`, `accessed`).
- `kernel/vfs` / `kernel/files` / `kernel/fileio`: `mount_flags`, `readonly`, `sb_readonly_node`, `sb_flags`, `dev_of`, `fs_of`, `mounted`, `mount_root`, `unique_mount_id`, `store_sb_root`, `mq_dev`, `accessed`, `is_store_point`, `is_point_in`, `detach_store_point`, `roots_removed`, `FsContext` fops, `OpenFile::drop` (`vfs::released`).
- `kernel/overlay` / `kernel/fuse`: `mount_flags`, `readonly`, `dev_of`, `fs_of`, `is_point_in`, `mounted`, `mount_nodes`, `detach_overlay_point`.
- `kernel/ns` / `kernel/procfs` / `kernel/sysctl` / `kernel/inotify` / `kernel/locks` / `kernel/poll` / `kernel/mm` / `kernel/xattr`: `ns` (`init_ns`, `find_ns`, `pinned_ns`, `ns_root`, `copy_ns`, `anon_ns`, `adjacent_ns`, `count_in`, `MntNs::standalone`), `procfs` (`mounts_from`, `root_path`, `type_of`, `sb_options`, `sb_flags`, `mount_events_of`, `proc_pid_ns`, `mount_root`), `sysctl` (`Kernel::mount_max`), `dev_of`/`mount_flags`/`readonly`/`MountPin`.

### Outbound

- `kernel/store` / `kernel/vfs`: `Store::{open, snapshot, transaction, attrs, parent, name_of, accessed, create_ephemeral_dir, remove_detached_dir}`, `dev::*`, `Vfs::{walk, resolve_mountpoint, is_dir, is_under}`, `lookup_at`, `start_dir`, `evict_unlinked_tmpfs*`, `tmpfs_options`/`remount_tmpfs`.
- `kernel/overlay` / `kernel/fuse` / `kernel/tty` / `kernel/procfs`: `Overlays::{instance, node, linked, remove_instance, pinned}`, `Fuses::{conn, conn_of, get, devs, remove}`, `PtsOptions`, `Pseudo`, `pseudo::fs_of`.
- `kernel/cred` / `kernel/ns` / `kernel/inotify` / `kernel/process` / `kernel/unix` / `kernel/loop` / `kernel/mm`: `UserNs`/`Cred::ns_capable`, `ns::{find, check_counts, count}`, `inotify::pin_ns`, `Cx::install_fd`, `Shared::fast_changed`, `tl_sweep`, `request_wake_object`, `unix::try_inflight_files`, `Loop::try_backing_files`, `Mm::{mapped_mounts, mapped_file_inos}`, `ExeFile`.

## Invariants and gotchas

- `Mounts::by_id` and `Mounts::children` must stay synced with `list`/`detached` via `push_attached`, `set_point`, and `rebuild_index`; `update_mount` masks `ms::PER_MOUNT` and debug-asserts unchanged `id`/`parent()`.
- `point.is_none()` (not `list[0]`/`ROOT_MOUNT`) identifies a namespace root since `pivot_root` preserves `list` order; `Vfs::mounted` scans `Mounts::children` (reverse attached then reverse detached via `partition_point`, map fallback after 8 hops).
- `mount_flags`, `readonly`, `sb_readonly_node`, `mount_dev`, `dev_of`, `fs_of`, and `accessed` read `with_mount` across attached/detached mounts; `accessed` merges `m.flags | (sb_flags(m) & ms::RDONLY)`, and `sb_flags` dynamically ORs `ms::RDONLY` for lower-only overlays.
- `mounts_changed_ns` rebuilds `Cached`/`expiring` and bumps/wakes `mount_events_of(ns)` (from `1`) once per live non-anon ns (`pivot_root` emits 3 times, or 5 if `lock::MOUNT` transfers); `set_propagation`, `set_mount_prop`, `set_expiring`, and `roots_removed` emit no poll event.
- `Index::of` excludes live `anon` namespaces from `members`/`slaves`, while `GroupAlloc::of` and `leave_groups` scan `mounts.all()` including `m.prop.master`.
- `propagated_busy` checks counterparts with `0` children or `1` root-covering child even when `lock::MOUNT` is set, while `umount_tree` skips `lock::MOUNT` candidates.
- `Vfs::collect` clears `VFS_DEAD_MNT_NS` before pruning `namespaces`/`detached` so dropping the last `MntNs` ref re-arms `VFS_DEAD_MNT_NS` for tail recursion, and drops `mounts` borrow before `remove_detached_dir`.
- `VFS_PRESENCE_BITS` (`VFS_UNLINKED_TMPFS | VFS_MEMFD_SIZES`) stays separate from edge-triggered `VFS_INODE_SWEEP` so open unlinked tmpfs files avoid per-syscall sweeps; `reconfigure_super` calls `evict_unlinked_tmpfs_refresh` before `remount_tmpfs`.
- `remount` acts on the unlifted target while bind/propagation/move/create act on `vfs.mounted(node)`; `fsconfig` validates/copies args before `Phase`; `fsmount` checks `visible_locks` before `AwaitingMount`.
- Forward `listmount` uses `id >= req.param.wrapping_add(1)` so `LSMT_ROOT` wraps to `0` (Linux 6.12 parity); `statmount` encodes root parent as self and splits 64-bit `dev` into `(dev >> 8 & 0xfff) | (dev >> 32 & !0xfff)` / `(dev & 0xff) | (dev >> 12 & !0xff)`, while `MountLine` writes parent `0` and `(dev >> 8, dev & 0xff)`.
- `Mounts::boot_tmpfs` leaves `Tmpfs::used = None` while `Vfs::new_tmpfs` sets `Some((0, 1))`; `fd.rs` doc comment mentions `Vfs::mount_events` instead of `Vfs::mount_events_of`.

## Confirmed bugs / technical debt

- `EMFILE` installing `fsmount` fd leaves `FsContextFile` in `Phase::AwaitingMount` instead of entering `Phase::Reconfigure` before fd allocation (unlike Linux 6.12).
- Ordinary `bind` roots (`add_mount_unattached`) drop `owner`, `pin`, and `ns_pin`, so full remount on a foreign-owned bind root requires init-userns authority and mqueue binds lack source IPC ns pin.
- `Vfs::collect` never prunes `Mounts::sb_flags` or `Mounts::mq_dev` after instance/ns teardown.
- `writers` omits writable files held only in `unix::inflight_files` or FUSE `Fill` mappings; `sb_busy` omits `ExeFile::fuse`, checks mapping-only overlay holders by backing `nlink == 0`, and passes `FuseSnapshot` VMA `fuse::key` to `Store::attrs`.
- `bind_ns` checks `cx.mnt_ns() < pinned.id` only against caller's ns, not propagation recipients (unlike `move_tree`).
- `vfs::released(ANY_MOUNT)` after ordinary IDs appends past index 0, so `released_detached` (`released[0] == ANY_MOUNT`) misses wildcard rescan unless `VFS_COLLECT_PENDING` or `has_dead_ns()` fires.

## Open questions

- Should the cgroup2 kind-only same-instance check at mount roots distinguish different cgroup namespaces?

## To verify

- Linux 6.12 source parity remains unverified for superblock ownership and read-only holder accounting, namespace-file ordering, propagation copy/group order, and mount walk/lock/unmount error precedence.
