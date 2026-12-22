# VFS (kernel/vfs) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/vfs"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9). D1–D14 were seeded by hand from the retired design
> doc §8.2–§8.3 and §11.1 and the round records in `docs/rounds/`, so their sources cite rounds;
> later entries cite commits.

## Constraint index (compressed active decisions)

> Full text of D1, D4, D5, D7, D9–D11, D14, D16–D21, D23, D24 and D26–D29: `git show 248d79f637c8f05dadc6ef9fdb0733c568c6a468:.claude/decisions/kernel/vfs.md`
>
> Full text of D25, D30, D31, D33–D35, D37–D38 and D41: `git show 260512d530d136e70f10564e248f7db876f07062:.claude/decisions/kernel/vfs.md`

- **D1** — Nodes carry the mount they were reached through (`Node::Store(mount, ino)` and `Node::Pseudo(mount, node)`, Linux's `struct path`), so one directory mounted twice is two nodes, `..`, getcwd and `/proc/<pid>/{cwd,root,fd}` climb back through their own mount points, and mount ids are never reused (rounds 105, 116)
- **D4** — `/dev` (tmpfs with standard nodes), `/dev/pts`, `/dev/shm` (executable and unlimited for JIT double mappings), `/dev/mqueue` and `/run` are mounted at boot with systemd's options so OpenRC leaves them alone, `/tmp` stays a store directory, and the store's own `/dev` keeps the same nodes underneath (rounds 05, 184)
- **D5** — Opening any character-device node selects its in-process implementation by device number wherever the node is (unknown numbers are `ENXIO`), and nodev mounts and the cgroup BPF device filter must be checked before dispatch (rounds 04, 05, 184; a26c8b4)
- **D7** — open_tree, move_mount and mount_setattr follow 6.1's `fs/namespace.c` for crun's binds, kernel/mount implements the fsopen family, idmapped mounts return `EINVAL` and an unattached clone's anonymous namespace is torn down only at the next collection (round 168; fa4ebff0 (kernel/mount))
- **D9** — openat2's `RESOLVE_*` flags follow 6.1's `fs/namei.c` inside Appine's own walker because Android's app seccomp blocks the host's openat2, `RESOLVE_CACHED` permits plain `O_DIRECTORY` and returns `EAGAIN` for create, truncate or `O_TMPFILE_BIT`, and `exe` counts as a magic link here although it is followed by content elsewhere (round 144, 9123f950)
- **D10** — Mounting over `/proc/<pid>/fd` entries is `ENOENT` as in Linux 6.12, one of the deliberate exceptions to the 6.1 contract to count when deciding on a contract upgrade (round 105)
- **D11** — Regular-file reads and writes release the BKL for host `pread`/`pwrite` behind an `f_pos_lock` emulation (one position-based operation per open file, released between 64 KiB chunks), `O_APPEND` writes stay under the BKL, and position-lock waiters listen on the lock wake channel only (rounds 24, 53, 89)
- **D14** — `protected_symlinks` and `protected_hardlinks` default to 1 and are enforced as 6.1's `may_follow_link` and `may_linkat` do (`protected_regular` and `protected_fifos` are not implemented), and the credential-less no-BKL `Cached` walk must keep handing such links to the normal walk (round 185; 12c4afa)
- **D16** — timerfd parses timespecs through the shared `timespec()` helper (kernel/process D15) and the lease-break deadline clamps at KTIME_MAX, so neither can overflow `Instant` (96cd8bd)
- **D17** — Open keeps `O_DSYNC` and `__O_SYNC` (`KEPT_AT_OPEN`), so `F_GETFL` shows them, `F_SETFL` cannot clear them and `write_sync` syncs after each write (sendfile, copy_file_range and splice still do not), and `CLOSE_RANGE_UNSHARE` copies the fd table only above two references, like `unshare(CLONE_FILES)` (68cafce)
- **D18** — A chown that would clear the set-id bits of a store non-directory needs the owner or `CAP_FOWNER` (`EPERM` otherwise), following 6.2's `setattr_should_drop_sgid` as an exception to the 6.1 contract, while writes still clear setgid only with group exec as 6.1 does (ce7d0d8)
- **D19** — `exe_file` and `open_pseudo` find a pid node's process with `pseudo::group_of`, so `/proc/<tid>` works like its thread group's, and code treating a pid node's id as a thread-group id misses threads (kernel/procfs D12) (173da76, 45be9fae) (20137e4c; d053be24, 39e55b4b)
- **D20** — The VFS's Rust files read in the order their code runs (syscall/fs.rs from opening to its helpers, `impl Vfs` top-down), and code appended at the end of a file drifts from that order (866b1cf)
- **D21** — Loop devices in `Kernel::loops` forward I/O through the backing open file at the device offset with 6.1's loop and block ioctl errors (no page cache, partitions, discard, mmap or mounting), differential cases must wait for native kernels after 6.1 to unbind an autoclear device, and a loop over a loop keeps the lower device open until the upper one is unbound (a26c8b4)
- **D23** — A timerfd keeps an `Expiry` on its clock (kernel/process D19), and with `TFD_TIMER_CANCEL_ON_SET` a later realtime clock jump counts as one expiration and makes the next read return `ECANCELED` once while the timer stays armed (63b9e59)
- **D24** — read_file and readv copy out through `Cx::write_user_partial`, growing a stack below the buffer first, and return the bytes copied (rewinding a regular file's position past the uncopied part) instead of `EFAULT`, though pipe and terminal data past the fault is still consumed (e03c0cc)
- **D25** — F_SETOWN follows Linux's `f_setown` on global numbers (`INT_MIN` `EINVAL`, an unknown number `ESRCH`, 0 removes the owner, the setter's uids kept), owners are translated once by the dispatcher's `pid_args`, and lock ranges use an inclusive last byte in `flock64_to_posix_lock`'s order; syscalls listed in `pid_args` must not translate again (09188ec, 5656ada, f6a82cc)
- **D26** — The vfs ioctl dispatch passes `file.readable()` to `tty::ioctl` so TIOCSCTTY can require read access (kernel/tty D14) (838b5b4)
- **D27** — memfd_create passes the caller's fsuid and fsgid (kernel ids) to the store's `create_anonymous` (kernel/store D14) (907b82b)
- **D28** — Under the 6.1 rules, `linkat` links a deleted file reached through `/proc/<pid>/fd/N` as its store node (memfds return `EXDEV`), `protected_hardlinks` reads the database row, and the store rejects new names for ordinary zero-link inodes (kernel/store D15), with `AT_EMPTY_PATH` opener authorization and error order covered separately (D73) (c108be0, 44857822)
- **D29** — sendfile returns `EINVAL` for an `O_APPEND` output that is not a pipe, after the input checks, as Linux's `do_splice_direct` does (298cadb)
- **D30** — `fs.mount-max` (`Kernel::mount_max`) refuses with `ENOSPC` a mount, a bind with its copies or an attach that would pass it, and whole-table walks index the table once per operation; a loop looking each mount up in the list is quadratic again, and `reach` holds a shared borrow of the table while it calls the store and `Pseudo` (0a4712e)
- **D31** — splice, tee and vmsplice follow 6.1's argument order and nonblocking rules (`SPLICE_F_NONBLOCK` or either end's `O_NONBLOCK`), and a splice into a pipe waits for whole free pages and pushes what it read whole, so a pipe with less than a page free is full to them (5530624)
- **D33** — truncate, ftruncate and `O_TRUNC` unmap a shrinking file's dropped tail in every address space (`Mm::file_truncated`, kernel/mm D5) before the host file shrinks; if the host truncation then fails, accesses past the requested length get `SIGBUS` until remapped (400817d)
- **D34** — Open modes follow `build_open_how` and `OPEN_FMODE`: an `O_PATH` fd keeps only `O_PATH`, access mode 3 neither reads nor writes (a FIFO `EINVAL`), `O_TRUNC` on a directory is `EISDIR` and on an `O_RDONLY` regular file truncates, and a synthetic file opened with `O_TRUNC` needs write permission (5d23297, f6a82cc)
- **D35** — A read-only remount or mount_setattr is `EBUSY` while regular or synthetic files on that mount (without `MS_BIND`, on any mount of the same device) are open for writing or back a loop device; files held only by mappings or in-flight `SCM_RIGHTS` messages do not count (b43ff37)
- **D37** — fallocate, `SEEK_DATA`/`SEEK_HOLE` and `st_blocks` use the host object's holes and allocation (kernel/store D16), falling back to writing zeros where the host lacks a mode, and mode 0 really reserves storage (5d7b936)
- **D38** — `security.capability` changes need `CAP_SETFCAP` over the file's mapped owner and group, setxattr stores the value converted for the writer's namespace and getxattr returns the reader's view (kernel/cred D12); an owner unmapped in the caller's namespace refuses changes with `EPERM` (2aca260)
- **D41** — timerfds and signalfds open `O_RDWR` as `anon_inode_getfd` does, and writes to them are kept out by the write path's `EINVAL`, not by `writable()` (e6bfdf8)

> Full text of D44, D46, D54, D55, D57, D58: `git show 3ad68857ee83ca9bb227d4d55db8611416ae226b:.agents/decisions/kernel/vfs.md`

- **D44** — FIONREAD checks stat on regular file kinds before ioctl dispatch (including procfs and queues), host fds delegate, unhandled paths are counted, and FIOQSIZE remains unsupported (99b4216)
- **D46** — Use overlay keys for overlay notifications and visible fdinfo identity, with upper creation events and a known extra IN_DELETE_SELF on last unlink after an overlay hard link (d7076fc)
- **D54** — Every pipe consumer must await a splice-out that can release the BKL, including nonblocking readers, and a FUSE daemon consuming that same source can deadlock (9b99931)
- **D55** — Fd reservations hide uninstalled slots, make explicit replacement return EBUSY via install_at, disappear on table copy and can be filled after a limit is lowered, so musl dup2 can keep retrying (now kernel/files) (4e01f78b; 20137e4c; d053be24; 39e55b4b)
- **D57** — Create mode-0666 character node /dev/dri/renderD128 (226:128) only at GPU-enabled boot and keep its number aligned with kernel/procfs D42 (87c7d9db)
- **D58** — write_file_owned sets new-file uid/gid while write_file passes 0/0, and callers creating user-owned files must provide existing parents or newly created directories will belong to root (0755) (125f3d00)

> Full text of D2, D6, D12, D13, D22, D42, D43, D47, D49, D51, D53 and D56: `git show 1ea0c1ef9d686d7126bec2029fc928d4f6fdfc6b:.agents/decisions/kernel/vfs.md`

- **D2** — Mount records live in one global table keyed by id with a task's mount namespace in `FsContext`, unused namespaces and detached mounts are collected by scanning tasks (D48), and mount operations must verify the mount belongs to the caller's namespace (`check_mnt`) (round 118; 922e015)
- **D6** — Mount propagation follows `fs/pnode.c` peer/master/unbindable groups with `plan_attach` and locked-mount checks; bulk mount operations must use `Index` and `GroupAlloc`, and a mount placed on another mount's root has its `at` in the parent mount (970cf6a, 66b765c)
- **D12** — Advisory locks and leases are in-process (nothing reaches host locks), keyed by store inode or by overlay/FUSE node (`OpenFile::lock_ino`) for locks and store inode for leases, and closing a file with locks or leases must wake the dedicated lock channel (rounds 08, 19, 53; 2a244d2, c008749)
- **D13** — inotify runs entirely in the kernel after store mutations in Linux's fsnotify hook order (plus Files app replay under the BKL and cgroup2 watches, D46/D47/D51), keeping the no-watch cost to one emptiness check per event (rounds 11, 19, 201; d7076fc, affb1e2)
- **D22** — Vectored I/O matches Linux's `read_iter`/`write_iter` split (sockets via kernel/net `rw`, pipes/PTYs/eventfds and non-regular host stdio in 64 KiB stream operations, positional/regular host files per-iovec), and open-file borrows must end before any blocking socket or pipe wait (b295644, a36860b)
- **D42** — Pending `IOCB_CMD_POLL`s complete in io_getevents, io_cancel and the timer thread (`Kernel::aio_polls`) with `io_submit` matching 6.1 checks, `append_offset`/`write_sync` on writes and `has_iter`/`has_fsync` tables that must track new file kinds; queuing an event must wake the context wait object (fffe1c1)
- **D43** — `/proc/locks` and fdinfo `lock:` lines are formatted from the lock tables in `locks.rs` using `FlockHolder`/`Lease` tgids, fstat dev/ino and inclusive ranges, scanning fd tables for POSIX locks (39ea702)
- **D47** — FUSE mounts use a fourth node kind (`Node::Fuse`/`Fs::Fuse`), syscall `FUSE_RETRY` walks, whole-message `/dev/fuse` I/O, top-two-bit lock/inotify keys and `Vfs::mount_nodes`/`Registry::watched` sweeps; handlers must not mutate state or swallow errors before a walk, and new long-lived `Node` holders must join the sweep (c008749, 3957a03)
- **D49** — Removed overlay nodes become timestamped orphans swept in batches once unreferenced by roots, cwds, mounts, watches, `Hold`s or pre-removal syscalls (except `waits_on_files_only`); every new overlay-node holder must take a `Hold` or join the sweep to prevent use-after-sweep panics (0d82807, 9590431)
- **D51** — inotify keys reserve top bits per node kind (store `< 2^62`, cgroup2 `01`, overlay `10`, FUSE `11`), every `of_key` check must test both top bits, cgroup2 nodes are never treated as unlinked, and `mounts_changed` bumps and wakes mount pollers (affb1e2)
- **D53** — `Mounts::sb_flags` tracks per-instance superblock flags (`ro`, `sync`, `dirsync`, `mand`, `lazytime`) by device number; every new filesystem instance must call `new_superblock`, and write checks must consult `Vfs::readonly` rather than a single mount's flags (f52bde6, 9b99931)
- **D56** — `dotdot` returns `ENOENT` outside a bind root by walking the store's parent chain, and tmpfs mount/remount maps `uid`/`gid` options through the caller's user namespace, rejecting unmapped IDs with `EINVAL` (01bfd882; 20137e4c; d053be24; 39e55b4b)

> Full text of D59–D68: `git show 7d5944a3fc6525b64094b83529fe0a48b340a51e:.agents/decisions/kernel/vfs.md`

- **D59** — Timestamp updates treat two `OMIT` values as a no-op, allow write permission for `NULL` or two `NOW` values, require ownership or capability for mixed updates, and emit notifications only after a successful change (3a90a0ef, 515ecd7f)
- **D60** — File creation atomically intersects the parent's default ACL with the requested mode, preserves the unmodified default ACL on new directories, and uses the same helper for overlay-backed store paths (68b70897)
- **D61** — File metadata resolves PTY/overlay device-inode values and per-instance store roots, reports fdinfo's legacy mount ID in `statx` unless `STATX_MNT_ID_UNIQUE` selects the never-reused 64-bit ID (taking the BKL, using the opened mount after rename and the reserved unique ID for `ANON_MOUNT`), and leaves `STATX_SUBVOL`/`STATX_WRITE_ATOMIC` clear (d10f2973, f985c1f8, 6fcaff37, 65e10e36, fa4ebff0)
- **D62** — Cgroup chmod, chown, and timestamp updates route through shared attributes and reject stale controller generations so old handles never mutate recreated files (865d24c1)
- **D63** — Create and link share parent admission helpers that check existing names before read-only or write-permission errors where Linux requires, distinguish read-only superblocks from bind flags, and enforce `protected_regular`/`protected_fifos` on sticky-directory targets (d96f5d63, e6495409, ab417943)
- **D64** — Immutable and append inode flags persist across store migrations and are enforced before overlay mutation, xattrs, and writable shared mmap, while socket and pipe ownership live in shared attributes (initializing both socket owner IDs) (ba194fea, 977989d5)
- **D65** — Restricted proc and mqueue directories use shared live-group rules in `faccessat` and path traversal (allowing nonwrite access to own `fd` and search-only access to own `ns`), so new non-world-searchable synthetic directories must join this policy (36005e07, 3ad68857)
- **D66** — Non-FUSE `faccessat` resolves full backing ACLs, immutable flags, and unlinked `O_PATH` tmpfs fallbacks via `access_attrs` (must handle new `PseudoNode` magic links), and `FileKind::GpuFence(_)` joins `file_stat_attrs`'s `ANON_DEV` arm (0160070e)
- **D67** — Tmpfs faults batch across `SEEK_HOLE` extents via `TmpfsMapping::fault_range`/`fit_fault_range` (falling back to single-page allocation on exhaustion), and `unlink` runs from one `resolve_parent` via `Store::remove_checked`, `removed_dir`, and `LazyCell` `store.attrs` keeping Linux 6.1 error precedence (b38371ff)
- **D68** — `Vfs::walk_in` uses a 32-slot stack-backed `WalkPending` queue with indexed symlink buffers, and `Cached::readlink`/`access` run without the BKL using `CachedCred` and snapshotted `ROOT_MOUNT` flags (falling back for non-root group/ACL checks; keep `rebuild_cached` synchronized with root mount flags) (cb0f3059)

> Full text of D69–D73: `git show 89ba8a770027e4ed9a8ee508d3a42604139b5add:.agents/decisions/kernel/vfs.md`

- **D69** — `fchmodat2` validates `AT_SYMLINK_NOFOLLOW`/`AT_EMPTY_PATH` before path copy, checks mount writability before returning `EOPNOTSUPP` on an unfollowed symlink, and emits `IN_ATTRIB` on successful empty-path chmod including `AT_FDCWD`/`O_PATH` (9123f950)
- **D70** — tmpfs accepts bare `noswap` only at initial mount with initial-user-ns `CAP_SYS_ADMIN`, retains and reports it across remounts, rejects `quota`/`usrquota`/`grpquota` with `EINVAL`, and rejects non-initial-ns `noswap` before remount capability/busy checks (9123f950)
- **D71** — `statx` carries optional store/tmpfs/overlay/FUSE birth times through `StatxExtra` or cached stat, sets `STATX_BTIME` only when supplied, and routes FUSE `STATX_BTIME`/`AT_STATX_FORCE_SYNC` requests through `fuse::cached_statx` (ef32d35f)
- **D72** — FUSE file-handle stat and retained executable snapshots share `with_blksize`, replacing `st_blksize` at bytes 56–59 only when the daemon reports a nonzero value (3caca004)
- **D73** — `linkat` checks `OpenFile::allows_link` for fd-relative `AT_EMPTY_PATH` lookups after reading `oldpath` and before `lookup_at_or_fd` (`EBADF` -> `ENOENT` -> `ENOTDIR`), requiring initial-ns `CAP_DAC_READ_SEARCH` when `record_opener` was omitted (44857822)

## Active (full detail)

### D3: tmpfs is a detached tree in the store, accounted by the pages its objects take
- **What**: Each tmpfs mount is a new instance backed by a store directory outside the root tree, with its own device number; usage is counted per instance in inodes and in the pages its host objects take, a write or reservation checks room only for the pages it would newly allocate, recounting the instance once first when its usage changed since the last count (`Tmpfs::changed`, `Vfs::tmpfs_recount`), and space is freed at the last unlink. Keep unlinked tmpfs inode charges and track reserved versus instantiated ranges until the last guest reference disappears.
- **Why**: bubblewrap builds its new root on a tmpfs. A separate in-memory filesystem would need every path and fd syscall, mmap, file locks, inotify and AF_UNIX paths to handle another node kind, and its contents would consume the app's memory (the reason `/tmp` was put in the store); counting file sizes as if files had no holes made sparse files reach `ENOSPC` early, and charges for writes to deleted open files, never given back, made an instance refuse writes it had room for.
- **Tradeoffs**: tmpfs is as slow as the store and writes flash; room checks near a full instance cost host lseeks and count reserved-page slack per file rather than per range; concurrent unlocked writes, writes through shared mappings and truncating a deleted open file can miscount until the next recount, the last letting writes pass the limit.
- **Watch out**: statfs, remount and a refusal after any charge recount the whole tree, which also corrects drift from shared mappings, so a full tmpfs walks the instance once after each successful charge; a host whose `SEEK_DATA` treats reserved space differently could let a write past a full tmpfs or refuse one.
- **Source**: rounds 117 (`117-tmpfs`), 131 (`131-tmpfs-usage`); 5d7b936, 9b99931, 0e02d7cd, 71790fde

### D8: Mount flags and cross-mount rules follow Linux 6.1's check order
- **What**: ro is checked per mount and per filesystem instance (`Vfs::readonly`, D53), and noexec, nosuid, nodev and nosymfollow per mount, at the same points and in the same order as Linux; rename and link across mounts are `EXDEV` even between binds of one filesystem; removing or renaming a mount point is `EBUSY` only in the caller's namespace, and mounts on it elsewhere are detached. Apply current mount atime flags to guest store access, including directory reads and O_NOATIME.
- **Why**: Sandboxes (bubblewrap's `--ro-bind`, `--remount-ro`) and LTP's read-only filesystem tests depend on exact errors and ordering (for example `mkdir -p` must still see `EEXIST` on a read-only mount). Treating mount points in other namespaces as busy broke `podman run --rm`.
- **Tradeoffs**: Guest atime policy must be evaluated using the mount through which the file was accessed.
- **Watch out**: New syscalls that create or modify files must call the read-only check (`Vfs::readonly`, not the mount's own flags) at the matching point.
- **Source**: rounds 116 (`116-store-binds`), 168 (`168-open-tree`); f52bde6, 9b99931, 30e5002e

### D15: kernel/vfs owns resolution, metadata and tmpfs; open files belong to kernel/files
- **What**: kernel/vfs keeps path resolution, mount-flag checks, tmpfs instances and accounting, metadata and namespace calls, getdents64, `/dev` device nodes, and boot `/run/appine/wayland-0` creation (kept in place via a `2026-12-16` full map refresh at 38.3% of one read rather than splitting out `vfs/dev.rs` or tmpfs), while kernel/files owns fd tables, opening, data I/O, truncation and syncing alongside the already separate filesystem modules.
- **Why**: The fully refreshed VFS map reached 61.5 KB (beyond one read) when open files split out, crossed 80% with 41.4% line drift in `f89d75eb`, and reached 80.0% again after ALSA, display-socket, and host-memfd additions where trimming in place preserved locality.
- **Tradeoffs**: Boundaries run inside shared files, opens and writes need both maps for mount flags and tmpfs duties, pre-split decisions retain their original tags and IDs here, and `/dev` population and tmpfs accounting stay inside `kernel/vfs`; device checks and cgroup mkdir/rmdir policy belong to kernel/cgroup while synthetic node adapters stay in kernel/procfs.
- **Watch out**: The confirmed reopen and file-position bugs moved to kernel/files (where 01bfd882 fixes reopens and write-position checks but leaves the lseek race), while seven confirmed open bugs remain recorded in `kernel/vfs.md` (including `Attrs::of_fd` order on devpts/mqueue, `file_in_use`/`used_store_dirs`/`live_store_inodes` gaps, `RESOLVE_CACHED`/`STATX_DIOALIGN`, hard-linked file-mount traversal, punch fallback/loop tmpfs accounting, and VFS-less anon metadata).
- **Source**: c5236a1, a536142, cc160c1, 5f327de (scope since extended by 3f3db11 and 2a244d2 and narrowed by d2b1dc3; bug list since updated by 3f3db11, 4e64e74, 70c1bc6, ce8a9ce, 2aca260, d9e1f0c, 9b99931 and a36860b); ce193253; 01bfd882; 20137e4c; cf029f9a; d053be24; 39e55b4b; f89d75eb; f4140be4

### D32: Inherited mounts are locked, and proc, sysfs and cgroup2 check their namespace's owner
- **What**: Copying a mount namespace into one owned by another user namespace locks every copy (`Mount::locks`: the mount itself and its ro, nodev, nosuid, noexec and atime flags), so umount2, moves and pivot_root refuse a locked mount (`EINVAL`), remount and mount_setattr refuse to clear a locked flag (`EPERM`), and a non-recursive bind or clone of a tree with locked mounts below is `EINVAL`; lazy unmounts and namespace collection keep a locked mount on a parent detached with it, as 6.1's `disconnect_mount` does; proc, sysfs and cgroup2 need `CAP_SYS_ADMIN` over the owner of their pid, network or cgroup namespace, and outside the initial user namespace proc and sysfs also need a fully visible instance, whose locked flags the new mount takes over.
- **Why**: Root of a nested user namespace inside a sandbox could unmount the mounts hiding paths, clear ro/nosuid/nodev/noexec with a bind remount, bind a tree without its submounts or mount a fresh unmasked proc or sysfs, and once mounts were locked a lazy unmount still dropped them from their parent, so an fd kept in the detached tree reached the covered directories.
- **Tradeoffs**: Mounts detached because their mount point was deleted in another namespace still disconnect unlocked children (Linux keeps them connected), every lookup also scans the detached list, and `/sys/fs/cgroup` is the only directory counted as an empty mount point.
- **Watch out**: A detached mount may still have a mount point; rootless container setups that mount sysfs depend on `/sys/fs/cgroup` counting as empty, and `unshare -Urm mount -t proc` without a new pid namespace is `EPERM`, as on Linux.
- **Source**: 6d05aa9, 135cb1e

### D39: overlayfs is a third node kind with instances of its own
- **What**: `Node::Overlay(MountId, OvlId)` and `Fs::Overlay` in `vfs/overlay.rs` keep overlay instances and one node per directory and name (Linux's overlay dentry); reads go to the topmost store inode, open files record their overlay node in `OpenFile::ovl` so `node()`, fd-based changes and `/proc/<pid>/fd` never reach a layer's inode, and an overlay without an upper layer is read-only as a superblock (`sb_readonly`).
- **Why**: Container engines on Appine ran on the vfs driver and native snapshotter, which copy every layer and every container's tree, while on Linux they use overlayfs, whose base is read-only multi-layer mounts.
- **Tradeoffs**: Every exhaustive match on `Node` handles a third variant (a fourth since D47), and overlays cannot be layers.
- **Watch out**: `let Node::Store(..) = .. else` sites treat overlay nodes like synthetic ones and may return another errno than Linux; overlay lock keys set the top bit and must never collide with store inode numbers; code that turns an open file's store inode back into a `Node::Store` writes into a layer behind the overlay's back.
- **Source**: 2a244d2 (tradeoffs since changed by d7076fc, 0d82807 and 9590431)

### D40: Overlay copy-up runs in one store transaction per node
- **What**: A change copies its node up in one store transaction (`Overlays::upper_of`), parents first, keeping mode, owner, attributes, times and holes; creations replace a whiteout in the same transaction and make a directory there opaque; `unlink_overlay` and `rename_overlay` follow Linux's check order (merged-directory renames are `EXDEV`); permission is checked on what the overlay shows before copying up; `store_dir` refuses overlay directories so no store path can change a layer; read-only fds move to the upper object on their next read; an instance pins the tmpfs instances its layers are in; origins are kept in memory only.
- **Why**: Container engines need writable overlays (copy-up on change, whiteouts on removal, opaque directories, `EXDEV` for merged-directory renames), and podman's probe (a premade whiteout, then `rm -rf` through the overlay) must pass.
- **Tradeoffs**: The work directory is created but never used; a copied-up file shares the lower one's object only when no host writer or writable mapping requires an immediate copy (kernel/overlay D2); copied-up files change inode number at the next mount, and links made through the overlay show the upper inode's number; writes through an overlay are not counted against a tmpfs upper layer's limits; parents are copied up before a creation's permission check.
- **Watch out**: Code that builds a `Node::Store` from an overlay file's store inode or calls store mutations on a layer bypasses copy-up and whiteouts.
- **Source**: 4b4af75 (since changed by df6ee70 and 0d82807); 01bfd882 (kernel/overlay D2); 20137e4c; d053be24; 39e55b4b

### D45: Clones share store objects until a file is written
- **What**: FICLONE, FICLONERANGE and whole-file copy_file_range share the store's object through `try_share` (copying instead for memfds, overlay and tmpfs files, deleted sources, sources with a writer not marked `cow` or a writable shared mapping, mapped, sealed or unsharing destinations, and objects out for host writing by the Files app); every change calls `prepare_write` or `make_private` first, copying with the BKL released, and `rehome` moves every description to the new object, also when a Files app open makes a held file private (`host_unshared`).
- **Why**: The guest's clone calls must share, every change must unshare first, every description must follow its file, and `try_share` had checked only the kernel's own writers.
- **Tradeoffs**: Private mappings, and after a Files app unshare shared mappings too, stay on the old object; FICLONE succeeds on a filesystem reporting ext4's magic, FIDEDUPERANGE stays `EOPNOTSUPP`, copy_file_range can return more than `MAX_RW_COUNT`, and a source with a writer is copied.
- **Watch out**: Any new path that changes a regular file must call `prepare_write` first with no borrow of the file held, and a description borrowed during `rehome` keeps its old handle (logged).
- **Source**: df6ee70, 1f99a1c

### D48: Detached mounts go when their last use does
- **What**: Each thread records the mounts of the open files, cwds and roots it lets go of (`vfs::released`, up to 16 and then "any", from an open file's drop and `FsContext`'s `set_cwd`, `set_root` and drop), and the dispatcher's `collect_released` and thread exit's `collect_unused` collect when one of them is detached, scanning in-use mounts with `try_borrow` and retrying later.
- **Why**: Detached mounts were collected only by `umount2` and dying namespaces, so a lazily unmounted FUSE mount kept its daemon, and unused open_tree clones and tmpfs trees lingered.
- **Tradeoffs**: With no reference counts each collection scans every task's directories and fd table, a syscall closing a file in a still-used detached mount pays that scan, and releases on non-guest threads wait for another collection.
- **Watch out**: A new holder counted by `in_use` that does not report its release leaves its mount behind until the next collection, as holders that release `ROOT_MOUNT` instead of their node's mount, never-attached open_tree clones and mounts detached by removing their mount point already do (kernel/mount's map), and the per-syscall check must stay a thread-local test when nothing was released.
- **Source**: 922e015 (Watch out since corrected after 49bb4f6's kernel/mount Decision)

### D50: `system.*` xattrs follow Linux's POSIX ACL rules
- **What**: Setting `system.posix_acl_*` follows `posix_acl_xattr_set` and `set_posix_acl` (other `system.*` names `EOPNOTSUPP`, owner or `CAP_FOWNER`, validated, default ACLs only on directories), a base-entries access ACL becomes a chmod, other ACLs are stored with kernel IDs and shown in the reader's namespace, and the walker asks a synthetic view for its search check (`Pseudo::searched`).
- **Why**: `system.*` was stored raw with no permission check, so anyone who could resolve a file could set or remove its ACLs or invent other `system.*` names.
- **Tradeoffs**: Access and default ACLs have different effects at creation, and the enforcement and migration details are recorded in kernel/xattr.
- **Watch out**: Preserve named entries when recovering class permissions from older stores and use the same ACL rules for overlay creation.
- **Source**: f5c09f7, 68b70897

### D52: Exec seals, pivot_root lookups and deleted mount roots follow Linux
- **What**: chmod refuses a change of execute bits on a memfd sealed with `F_SEAL_EXEC` as 6.3 does (memfd_create refuses the MFD exec flags, and the exec seal on an executable memfd adds the write seals), pivot_root looks each path up as a directory in turn, and removing the name a mount's root is marks the mount (`roots_removed`) so mountinfo shows that root with `//deleted`.
- **Why**: A sealed memfd could be made executable again, pivot_root answered `ENOENT` for a file new_root with a missing put_old, and mountinfo showed `/` as the root of a bind whose source was removed.
- **Tradeoffs**: The exec seal stays a 6.3 feature on a 6.1 contract, a deleted root's path comes from its former parent, and a root reached without a recorded name is marked only once it has no links left.
- **Watch out**: A new way of removing a name that skips `detach_points` leaves its mounts' roots looking alive in mountinfo.
- **Source**: 5760479

### D36: File syscalls follow 6.1's argument checks and error order
- **What**: getdents64 checks `O_PATH`, removed directories and an int count and copies out entry by entry; copy_file_range follows `generic_copy_file_checks` and `rw_verify_area` (`EXDEV` between devices); fcntl and flock refuse `O_PATH`; truncate checks the type before the mount and permission, and synthetic regular files succeed unchanged; `O_DIRECT` is accepted on store and tmpfs regular files (including tmpfs `O_TMPFILE`) and on loop devices; openat validates `O_TMPFILE`; alarm-clock timerfds need `CAP_WAKE_ALARM`; AIO maps restart codes to `EINTR`; renameat2 `NOREPLACE` onto `.` or `..` is `EEXIST` and synthetic filesystems follow `vfs_rename`'s order; directory `SEEK_END`, `SEEK_DATA` and `SEEK_HOLE` answer per filesystem (the store as ext4's hashed directories, procfs, sysfs and cgroup2 at 0, others `EINVAL`); utimensat reports an event for one time alone; procfs and devpts report an `st_blksize` of 1024. Share validation of known flags while keeping statx-specific combined-sync and reserved-mask checks.
- **Why**: These calls answered with other errors or in another order than 6.1, which Starnix's, gVisor's and LTP's tests check.
- **Tradeoffs**: `O_DIRECT` is checked before the file's own open, where Linux opens first (a FIFO waits for its peer before `EINVAL`).
- **Watch out**: Opens of character devices with `O_DIRECT` fail, and copies between tmpfs and the store are `EXDEV`, which callers handle by falling back.
- **Source**: dcacfb6, 5d7b936, 37051c60, 9123f950 (kernel/files)

### D74: Cold `getdents64` and `reach_in` reads batch under `Store::snapshot`, and `Cached::walk` enforces directory search checks

- **What**: Wrap `getdents64`'s `entries.is_none()` fill (leaving `Vfs::accessed` outside so 5 ms deferred commits stay intact) and `Vfs::{found_path,path_of,reach,mounts_from}` in `Store::snapshot`, and enforce `CachedCred::can_search` via `Cached::search_dir` in `Cached::walk` for `Cached::{stat,readlink}`.
- **Why**: Cold `getdents64` and `reach_in` climbs opened separate SQLite read transactions per miss, and `Cached::walk` previously could not serve non-root `stat`/`readlink` without checking directory search permissions.
- **Tradeoffs**: Adds one cached `Stat` check per traversed directory in `Cached::walk` (short-circuited for `searches_all`) and still falls back to the BKL for group-dependent (`0750`) or non-owner POSIX ACL directories.
- **Watch out**: `CachedCred::can_search` and `Cached::search_dir` must preserve strict error precedence (`ENAMETOOLONG` -> `ENOTDIR` -> `EACCES`) matching `Cred::permission` and `Vfs::walk_in`.
- **Source**: 52f254c5

### D75: VFS hot paths avoid redundant ancestor walks, BKL fallbacks, and directory clones

- **What**: Propagate `links == 0` from `Vfs::walk_in` to fast-path canonical `display_path` under `ROOT`, fuse store/overlay directory-search checks via `check_dir_search`, handle non-root owner and group-independent modes in `Cached::access`/`CachedCred::check_dac`, read `OpenFile::store_dir` into `IoScratch` with `d_reclen` fault recovery, and deduplicate `FdTable` scans by `Rc::as_ptr` in `live_store_inodes`.
- **Why**: Ancestor climbs on every `openat`, BKL fallbacks on non-root `faccessat`, split `is_dir`/`may_search` queries, directory listing clones, and repeated per-thread fd-table scans added avoidable per-syscall overhead.
- **Tradeoffs**: Non-root `CachedCred::check_dac` still falls back to the BKL for non-owner extended ACLs or group-dependent mode bits.
- **Watch out**: Canonical `display_path` must stay gated on `links == 0 && found.is_some() && matches!(root, Node::Store(_, ROOT))` so chroot and symlink path semantics are preserved.
- **Source**: 0dbe5b03

### D76: Boot `/dev/snd/*` ALSA nodes are populated conditionally through `Vfs::open_with_devices`

- **What**: Generalize `Vfs::open_with_gpu` into `Vfs::open_with_devices` and run `dev::populate_audio` to create `/dev/snd` (`0755`) and `controlC0`/`pcmC0D0p`/`timer` (`116:{0,16,33}`, `0666`, `0:0`) on `DEV_MOUNT` only when audio is enabled.
- **Why**: Virtual ALSA device nodes must appear automatically when an audio backend is attached and stay absent when audio is disabled.
- **Tradeoffs**: Audio-enabled startup requires a fresh `DEV_MOUNT` tmpfs just like GPU-enabled startup.
- **Watch out**: Keep `DEV_MOUNT` failure fatal when audio is enabled, matching the `/dev/dri/renderD128` contract in D57.
- **Source**: becaa503

### D77: Boot `/run/appine/wayland-0` display socket is populated conditionally in `RUN_MOUNT`

- **What**: Extend `Vfs::open_with_devices(dir, gpu, audio, display)` with `dev::populate_display` to create `/run/appine` (`0755`) and `/run/appine/wayland-0` (`S_IFSOCK | 0666`) in boot `RUN_MOUNT` tmpfs only when display is enabled, exposing `Vfs::display_socket_ino()` and failing startup if `/run` cannot mount.
- **Why**: The host-bridged Wayland endpoint must be resolvable by UID 1000, root, symlinks, and bind-mounted namespaces when enabled and completely absent otherwise.
- **Tradeoffs**: Starting with a display backend requires `/run` to exist and mount as tmpfs during `Machine::start_with_devices`.
- **Watch out**: If guest root unlinks `/run/appine/wayland-0`, the path disappears while `Kernel::display_listener` remains pinned by inode until shutdown, matching standard `AF_UNIX` semantics.
- **Source**: 7ed6797e

### D78: Unlinked ephemeral memfds reclaim and clear seals through `evict_unlinked_tmpfs`

- **What**: Pass `&mut Kernel` and `check_ephemeral` to `evict_unlinked_tmpfs` so it drains `inotify::Registry::take_closed_ephemeral` and `Store::mapped_ephemeral_releases`, releases unreferenced ephemeral inodes while clearing `Kernel::seals`, and defers still-mapped candidates via `Store::defer_ephemeral_release`.
- **Why**: Unlinked host-backed ephemeral memfds must be reclaimed once their last open file description and mapping drop without running `live_store_inodes` on every syscall while still mapped.
- **Tradeoffs**: Callers (`statfs_of`, `reconfigure_super`, `exec`, `collect_released`, `collect_unused`) must now pass `&mut Kernel` instead of `&Kernel`.
- **Watch out**: On `live_store_inodes` or `inotify` borrow conflicts, candidates must be re-deferred into `mapped_ephemeral` so the next ephemeral close, unmap, or exit sweep reclaims them.
- **Source**: 3a3fe189

### D79: `Vfs` separates presence bits from `VFS_INODE_SWEEP` and replaces `live_store_inodes` with candidate-driven `dead_store_inodes`

- **What**: Split `VFS_PRESENCE_BITS` (`VFS_UNLINKED_TMPFS | VFS_MEMFD_SIZES`, mirrored to `EVICTABLE_INODES` and released in `Drop for Vfs`) from edge bit `VFS_INODE_SWEEP`, add `tmpfs_unlinked_live` for verified-live unlinks and `O_TMPFILE`, replace `live_store_inodes` with sorted-`Vec` `CandidateInos` plus `dead_store_inodes` using O(1) `ReleasedInos::Some` intersection and bounded `Mm::visit_mapped_inos`, and restrict live tmpfs host block-charge refreshes to `evict_unlinked_tmpfs_refresh` on `statfs` and remount.
- **Why**: Level-triggered `VFS_UNLINKED_TMPFS`/`VFS_MEMFD_SIZES` sweeps rebuilt a `HashSet` of every open fd and VMA across all processes on every syscall, and even edge sweeps wasted work on verified-live unlinks and unrelated VMAs.
- **Tradeoffs**: Live unlinked tmpfs block counts refresh lazily on `statfs` or remount rather than on every syscall sweep, and `dead_store_inodes` still walks task tables when a syscall overflows 16 releases or matches a candidate.
- **Watch out**: Borrow conflicts inside `evict_unlinked_tmpfs_inner` must keep re-arming `VFS_INODE_SWEEP`/`SWEEP_INODE_DIRTY` and `EPHEMERAL_CLOSED`, and `Vfs::clear_sweep_bit` plus `Drop for Vfs` must keep `EVICTABLE_INODES` balanced.
- **Source**: 363206a6

## Superseded

- ~~There are no block devices or loop devices (D5's tradeoff, rounds 04, 05, 184)~~ → replaced by **D21** in a26c8b4 (2026-11-06)
- ~~F_SETOWN/F_GETOWN owners translated by the owner helpers (09188ec)~~ → replaced by **D25** in 5656ada (2026-11-07)
- ~~An unknown F_SETOWN pid is accepted where Linux returns `ESRCH` (D25's tradeoff, 09188ec, 5656ada)~~ → replaced by **D25** in f6a82cc (2026-11-08)
- ~~tmpfs counts usage by file size, treating files as having no holes (D3's What and tradeoff, rounds 117, 131)~~ → replaced by **D3** in 5d7b936 (2026-11-08)
- ~~Mount propagation types are validated and then ignored, so every mount behaves as private (no `shared:N`, `MOVE_MOUNT_SET_GROUP` is `EINVAL`), and remount changes only the one mount's flags except tmpfs size options (D6, rounds 105, 116, 168)~~ → replaced by **D6** in 970cf6a and 66b765c (2026-11-09); the remount clause by **D53** in f52bde6 (2026-11-10, no SUPERSEDES declared)
- ~~Propagation types are recorded but mount events do not propagate (970cf6a)~~ → replaced by **D6** in 66b765c (2026-11-09)
- ~~Unused namespaces and detached mounts are collected only at `umount2` and task exit (D2's tradeoff, round 118)~~ → replaced by **D48** in 922e015 (2026-11-09, no SUPERSEDES declared)
- ~~Synthetic filesystems never report inotify events (D13's tradeoff, rounds 11, 19, 201)~~ → narrowed by **D51** in affb1e2 (2026-11-09, no SUPERSEDES declared): cgroup2 files report
- ~~Overlay nodes are kept until the instance's last mount is collected (D39's tradeoff, 2a244d2), and memory grows with the overlay nodes looked up while mounted (D40's watch-out, 4b4af75)~~ → replaced by **D49** in 0d82807 (2026-11-09)
- ~~inotify on overlay nodes never reports (D39's tradeoff, 2a244d2)~~ → replaced by **D46** in d7076fc (2026-11-09, no SUPERSEDES declared)
- ~~`/proc/<pid>/exe` of a program in an overlay is followed by path with no `ETXTBSY` for its writers (D39's tradeoff, 2a244d2)~~ → changed by 9590431's kernel/procfs and kernel/process Decisions (2026-11-09, no SUPERSEDES declared)
- ~~Copy-up copies data with the BKL held, so large copy-ups stall every process (D40, 4b4af75)~~ → replaced by **D45** in df6ee70 (2026-11-08, no SUPERSEDES declared)
- ~~Mounts, fds, file syscalls, pipes, locks, devices and inotify are one kernel/vfs module (D15, c5236a1)~~ → replaced by **D15** in d2b1dc3 (2026-11-10)
- ~~Host stdio fds stay per-iovec (D22's tradeoff, b295644)~~ → replaced by **D22** in a36860b (2026-11-10, no SUPERSEDES declared)
- ~~kernel/vfs also covers inotify, native AIO, loop devices and timerfd (D15, c5236a1, a536142)~~ → replaced by **D15** in cc160c1 (2026-11-11)
- ~~kernel/vfs also covers overlayfs, locks and leases, pipes and xattrs, overlayfs having stayed when inotify, AIO and loop devices left (D15; cc160c1)~~ → replaced by **D15** in 5f327de (2026-11-11)
- ~~D15’s ownership of fd tables, open files and file I/O~~ → replaced by **D15** in ce193253 (2026-11-12)
- ~~D40’s unconditional sharing of a regular file’s lower object after copy-up (df6ee70)~~ → replaced by **kernel/overlay D2** in 01bfd882 (2026-11-12, cross-module SUPERSEDES)
- ~~Reporting mount atime flags without applying them~~ → replaced by **D8** in 30e5002e (2026-11-24)
- ~~Plain `O_DIRECTORY` with `RESOLVE_CACHED` returns `EAGAIN` (D9, round 144)~~ → replaced by **D9** in 9123f950 (2026-11-29)
- ~~tmpfs rejects `O_DIRECT` on regular files and tmpfiles (D36)~~ → replaced by **kernel/files** in 9123f950 (2026-11-29, cross-module SUPERSEDES)
- ~~The fsopen family returns `ENOSYS` (D7, round 168)~~ → replaced by **kernel/mount** in fa4ebff0 (2026-11-29, cross-module SUPERSEDES)
- ~~`statx` always reports the legacy mount ID (D61, 65e10e36)~~ → narrowed by **D61** in fa4ebff0 (2026-11-29, no SUPERSEDES declared)
- ~~`linkat` with `AT_EMPTY_PATH` always requires `CAP_DAC_READ_SEARCH` (D28, c108be0)~~ → replaced by **D73** in 44857822 (2026-12-02, no SUPERSEDES declared)
- ~~Scanning every open fd and VMA into `live_store_inodes` on every syscall sweep (D75 in part, 0dbe5b03)~~ → replaced by **D79** in 363206a6 (2026-12-21, no SUPERSEDES declared)
