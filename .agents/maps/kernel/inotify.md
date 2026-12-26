# kernel/inotify Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/inotify.md` for the paired decision history.
>
> Verified: 2026-12-20 (full refresh: 3 research concerns, 12 claims independently verified — 12 confirmed, 0 partial, 0 refuted)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: `Opened::drop` notes released inodes via `tl_sweep::note_inode_released` for edge-triggered `evict_unlinked_tmpfs_for_released` sweeps)

## Responsibilities

`kernel/inotify` implements the guest `inotify` subsystem and open-description tracking needed to emit filesystem, overlay, FUSE, cgroup2, namespace, and host Files-app events across `open`/`close`/`unlink`/`rename`/I/O/`FUSE_RETRY` restarts:

- managing per-kernel `Registry` state (`Watches` per inode key and per `euid`, `/proc/sys/fs/inotify/*` sysctls, the intrusive `Opened` open-description slab, ephemeral tmpfs closure tracking, and `NsPin` namespace-file identity pinning);
- implementing `inotify_init1`, `inotify_add_watch` (magic-link unwrapping, `MAY_READ` / key assignment, cgroup observation hooks, `IN_ONLYDIR`, `IN_MASK_ADD` / `IN_MASK_CREATE` / `IN_ONESHOT`), `inotify_rm_watch`, `read`, `FIONREAD`, `/proc/<pid>/fdinfo`, and poll/epoll readiness (`ready`, `queued`);
- resolving path and fd event targets (`watched_at`, `ExecOpens` across `FUSE_RETRY` `execve` restarts), dispatching upper-then-overlay and cgroup2 (`kernfs_modified`) notifications, replaying host Files-app `browse::Change` batches (`host_change`), and exposing live watch keys (`Registry::watched`, `watches`) for overlay/FUSE reclamation and cgroup observation.

Root: `core/kernel/src/syscall/inotify.rs`, plus `/proc/sys/fs/inotify/*` and `fdinfo` hooks in `core/kernel/src/pseudo.rs`, open/I/O/metadata/overlay hooks in `core/kernel/src/syscall/fs.rs` and `core/kernel/src/syscall/xattr.rs`, `ExecOpens` hooks in `core/kernel/src/syscall/proc.rs`, FUSE/mount/nsfs hooks in `core/kernel/src/syscall/{fuse,mount,ns}.rs`, `OpenFile` / `Mount::ns_pin` hooks in `core/kernel/src/fd.rs` and `core/kernel/src/vfs/mod.rs`, cgroup2 hooks in `core/kernel/src/cgroup.rs`, and host replay wiring in `core/kernel/src/machine.rs` and `core/kernel/src/lib.rs`.

Outside the module: VFS stores, tmpfs, overlay, and FUSE node lifetimes (`kernel/vfs`, `kernel/overlay`, `kernel/fuse`, `kernel/fileio`); poll wait queues (`kernel/poll`); `OpenFile`/`FdTable` (`kernel/fd`); cgroup2 counters/controllers (`kernel/cgroup`).

## Key types

- `Inotify` (`syscall/inotify.rs`) — per-instance watch table (`watches: BTreeMap<i32, Watch>`), monotonic `last_wd: i32`, FIFO `queue: VecDeque<Event>`, unread `bytes: usize` (`FIONREAD`/`pending`), `overflowed: bool`, monotonic `queued: u64` (`EPOLLET`), creation-snapshotted `max_queued: usize`, creator `uid: u32`, and `registry: Weak<RefCell<Registry>>`.
- `Watch` (`syscall/inotify.rs`) — watched target (`node: Node`, `mask: u32`, `ino: Ino`, encoded `sdev = (major << 20) | minor`, `ns_instance: u64` nonzero only for `NsFile`). `same_inode` matches `Store`/`Overlay`/`Fuse` by ID across bind mounts, `NsFile` by `(ns_id, sdev, ns_instance)`, and other `Pseudo` nodes by `(node, sdev)`.
- `Event` (`syscall/inotify.rs`) — queued `{ wd, mask, cookie, name }` (`PartialEq` across all 4 fields for tail coalescing); encoded as a 16-byte header plus 16-byte-aligned NUL-padded name.
- `Registry` (`syscall/inotify.rs`, on `Kernel::inotify`) — kernel-wide state owning `watches: Watches`, `last_cookie: u32`, `max_queued` (`16384`), `max_instances` (`128`), `max_watches` (`1 << 20`), `opened: InodeMap<u32>` (`InodeHasher` mapping keys to intrusive doubly-linked list heads), `records: Vec<OpenRecord>` slab, `free: u32` (`NO_SLOT = u32::MAX` free list), `ns_stashed: HashMap<u64, Weak<NsPinInner>>` + `next_ns_instance`, and `closed_ephemeral: Vec<Ino>`.
- `Watches` (`syscall/inotify.rs`) — `by_ino: HashMap<Ino, Vec<Watcher>>` (`(Weak<RefCell<Inotify>>, wd)`), `users: HashMap<u32, (usize, usize)>` (per-`euid` instance and watch counts), and `doomed: InodeMap<Vec<u32>>` (open slots deferring `IN_DELETE_SELF`).
- `OpenRecord` / `Opened` (`syscall/inotify.rs`) — ref-counted slab handle `(Weak<RefCell<Registry>>, slot)` storing `ino`, `parent: Option<Ino>`, `name: Vec<u8>` (pre-reserved capacity reused across renames/frees), `close: u32`, `unlinked: bool`, `refs: u32`, and intrusive `prev`/`next`.
- `ExecOpens` (`syscall/inotify.rs`) — scoped helper preserving opened execution/interpreter records (`expect_fuse`, `fuse_opened`, `retry`, `accessed`, `take_last`, `close`) across `FUSE_RETRY` `execve` restarts.
- `NsPin` / `NsPinInner` (`syscall/inotify.rs`) — `Rc<NsPinInner>` holding `(registry, ns_id, instance)`, retained on `OpenFile::ns_pin` and `Mount::ns_pin`.

## Public entry points

- **Syscalls & fd ops (`syscall/inotify.rs`, `syscall/{mod,fs,poll}.rs`, `pseudo.rs`)**: `inotify_init1`, `inotify_add_watch`, `inotify_rm_watch`, `read`, `Inotify::{ready, queued, pending, fdinfo}`, `FIONREAD` (`0x541b` via `pending()`), `/proc/<pid>/fdinfo/<n>`, `/proc/sys/fs/inotify/{max_queued_events,max_user_instances,max_user_watches}`.
- **Open-description & exec tracking (`syscall/inotify.rs`)**: `opened`, `ExecOpens`, `retarget`, `renamed`, `unlinked`, `deleted`, `Registry::{has_open, take_closed_ephemeral}`.
- **Event & query hooks (`syscall/inotify.rs`)**: `active`, `watched_at`, `path_event`, `path_event_unlinked`, `file_event`, `file_io_event`, `dir_event`, `cookie`, `host_change`, `kernfs_modified`, `Registry::{watched, watches}`.
- **Nsfs pinning**: `pin_ns`, `OpenFile::pin_ns` (`fd.rs`), `Mount::ns_pin` (`vfs/mod.rs`).

## Data flow / lifecycle

### Instance lifecycle, watches, and sysctls

- `inotify_init1(flags)` accepts only `O_CLOEXEC | O_NONBLOCK` (`EINVAL`), enforces `users[euid].0 < max_instances` (`EMFILE`), snapshots `Registry::max_queued` into `Inotify::max_queued`, wraps `FileKind::Inotify` (`O_RDONLY | (flags & O_NONBLOCK)`), and drops cleanly to return the instance count if `install_fd` fails.
- `inotify_add_watch(fd, path, mask)` rejects empty `mask & IN_ALL_EVENTS` or simultaneous `IN_MASK_ADD | IN_MASK_CREATE` (`EINVAL`), resolves `lookup_at(..., mask & IN_DONTFOLLOW == 0)`, unwraps `PseudoNode::OpenFd` (to `ovl`, `regular_backing()`, or `source.node()`) and `PseudoNode::OpenExe` (to `Node::Fuse` or `exe.backing()`), enforces `IN_ONLYDIR` (`ENOTDIR`), and checks `MAY_READ` on `Store`/`Overlay`/`Fuse` (skipping permission checks on `Pseudo`).
- Device and key encoding: `sdev = (major << 20) | minor` (`NsFile` forces `Fs::Nsfs.dev()`). `key_of` uses disjoint 64-bit namespaces: `Store < 1 << 62` (durable `< 1 << 61`, ephemeral `[1 << 61, 1 << 62)`), cgroup `01` (`1 << 62 | ...`), overlay `10` (`1 << 63 | ...`), FUSE `11` (`3 << 62 | ...`); other `PseudoNode`s return `None` (registered only on `Inotify::watches`, receiving only `IN_IGNORED`). Watching a cgroup triggers `cgroup::observe` / `observe_all`; `NsFile` calls `Registry::ns_instance` (reusing an active stashed `NsPin` instance or allocating a fresh `next_ns_instance` without inserting into `ns_stashed`).
- Matching `same_inode` updates the watch mask (`IN_MASK_CREATE` -> `EEXIST`; `IN_MASK_ADD` ORs into `mask & (IN_ALL_EVENTS | IN_EXCL_UNLINK | IN_ONESHOT)`) and returns existing `wd`. New watches enforce `users[uid].1 < max_watches` and `last_wd.checked_add(1)` (`ENOSPC`, monotonic never wrapping).
- `inotify_rm_watch` removes `wd` (`EINVAL` if missing), emits `(wd, IN_IGNORED, 0, [])`, uncharges user watch count, and prunes `by_ino`/`doomed`. `Inotify::drop` uses `registry.try_borrow_mut()` to uncharge instances/watches and prune dead weak watchers.
- `/proc/sys/fs/inotify/*` reads/writes `Registry::{max_queued, max_instances, max_watches}` (`<= i32::MAX`); `max_queued` affects newly initialized instances only, while instance/watch caps apply immediately. `Inotify::fdinfo` formats watches in `BTreeMap` order with `fhandle` bytes for `Node::Store`.

### `Opened` slab, `NsPin`, ephemeral eviction, and `ExecOpens`

- `Opened` holds `(Weak<RefCell<Registry>>, slot)` indexing `Registry::records` (`assert!(records.len() < u32::MAX)`). `Opened::new` allocates from `free` or appends, prepends `slot` onto `opened[ino]`'s intrusive doubly-linked list (`NO_SLOT = u32::MAX`), pre-reserves `name` capacity (`NAME_MAX.max(len)` / `fuse::NAME_MAX.max(len)` when `parent` is `Some`), and registers `slot` in `doomed[ino]` if `ino` is already doomed.
- `O_PATH` opens set `close = 0`. Non-`O_PATH` `/proc/<pid>/fd/<n>` memfd reopens see `source.pseudo == true` and stay `unlinked = false` on the first reopen.
- On last `Opened::drop`, the record unlinks from `opened[ino]`. When `opened[ino]` becomes empty, it calls `tl_sweep::note_inode_released(ino)` (recording `ino` for edge-triggered eviction when `EVICTABLE_INODES > 0`), and if `store::is_ephemeral_ino(ino)` (`[1 << 61, 1 << 62)`), also pushes `ino` to `Registry::closed_ephemeral` and flags `tl_sweep::EPHEMERAL_CLOSED` so `post_syscall_sweeps` -> `collect_released` -> `evict_unlinked_tmpfs_for_released` reclaims orphaned tmpfs/store files. If `close != 0`, `notify_open` emits the close event; `Watches::closed` pops `slot` from `doomed[ino]` and fires `IN_DELETE_SELF` (+ `IN_IGNORED`) once the last doomed open closes. `record.name.clear()` preserves buffer capacity on `free`.
- `ExecOpens` wraps execution/interpreter opens across `FUSE_RETRY` restarts in `execve`/`execveat` (`expect_fuse`, `fuse_opened`, `retry`, `accessed`, `take_last`, `close`), ensuring FUSE files open once without duplicate `IN_OPEN`/`IN_ACCESS`/`IN_CLOSE` records.
- `NsPin` (`pin_ns`, `OpenFile::pin_ns`, `Mount::ns_pin`) deduplicates active `ns_id` instances in `Registry::ns_stashed`. Dropping the last `NsPin` uses `try_borrow_mut()` to erase `ns_id` from `ns_stashed` without removing existing watches from `by_ino`.

### Event delivery, `watched_at`, overlay/cgroup hooks, and host replay

- **Idle gating & `watched_at`**: `active(k)` checks `!k.inotify.borrow().watches.by_ino.is_empty()`. When `!idle(k)` and path is non-empty, `watched_at` re-walks `vfs.walk(..., follow)`, translating `Node::Overlay` -> `overlay::key` and `Node::Fuse` -> `fuse::key`, and falls back to FUSE `(fuse::key(n.parent), n.name)` when stale cached attributes fail the re-walk.
- **Delivery (`Watches::notify`, `deliver`, `Inotify::push`, `read`)**: `notify` notifies parent `(dir, name)` first (unless `SELF_EVENTS = IN_DELETE_SELF | IN_MOVE_SELF`), then `ino` itself (`b""`). `file_event` (`exclude_unlinked = false`, metadata changes) and `file_io_event` (`exclude_unlinked = true`, I/O/getdents/fallocate/copy/splice) read `OpenRecord` `(parent, name, unlinked)` via `file_key` (adding `IN_ISDIR` on `FileKind::Directory`). `deliver` skips `try_borrow_mut` conflicts, suppresses `IN_EXCL_UNLINK` when `unlinked && !cgroup::is_key(ino)`, and auto-removes watches + queues `IN_IGNORED` on `IN_DELETE_SELF` or `IN_ONESHOT`. `push` checks `queue.len() >= max_queued` (queuing a single `IN_Q_OVERFLOW` with `wd: -1`) *before* tail-merging identical `(wd, mask, cookie, name)` events, updates `bytes` and `queued`, and wakes `wake::of_value(self)`. `read` returns `EINVAL` if the front event exceeds `buf.len()`, clears `overflowed` when draining `IN_Q_OVERFLOW`, else blocks on `wake::of(inotify)`.
- **Open/create/truncate ordering**: `open_events`/`open_notify` emit `IN_CREATE` before `IN_OPEN`, and on `!created && O_TRUNC` (including `O_RDONLY | O_TRUNC`) emit `IN_OPEN` (honoring `IN_EXCL_UNLINK`) before `IN_MODIFY` (`path_event`, bypassing `IN_EXCL_UNLINK`). `O_CREAT | O_TRUNC` on missing files strips `O_TRUNC` (`was_created`), emitting only `IN_CREATE` then `IN_OPEN`.
- **Overlay notifications**:
  - `copy_up`, `unlink_overlay`, and `rename_overlay` snapshot `overlay_uncopied_chain` and emit `IN_CREATE` directly in each copied node's `parent_up`. Creation (`open_events`, `created_events`), `link_overlay`, `unlink_overlay`, `rename_overlay`, and `event_dentry`/`event_fd` emit upper-inode/upper-dir events *before* `overlay::key` events, using post-op upper `nlink == 0` (`upper_gone.unwrap_or(st.nlink <= 1)`) for `deleted` (`IN_DELETE_SELF`).
  - Intentionally omitted on upper: `IN_OPEN`, file I/O (`file_key` uses `overlay::key`), path `truncate`/`ftruncate`, and uncopied parent directories copied up via `create_dir`.
- **Host replay (`host_change`) & cgroup2 (`kernfs_modified`)**: After `browse_changing` commits/drops `Store`, `machine::store_changed` locks each matching kernel's BKL and calls `host_change`, which always updates `renamed`/`unlinked`/`host_unshared` (`rehome`) even when `idle(k)` is true, and replays store `Created`/`Removed`/`Moved`/`Opened`/`Written` events when active. `cgroup::flush_changes` refreshes observed counters and emits `kernfs_modified` (passing parent dir only when `g.is_instantiated(name)`). `Registry::watches` gates `deleted` and cgroup observation checks; `sweep_overlays` and `fuse::in_use` read `Registry::watched` under `k.inotify.try_borrow()`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/fileio` (open, close/drop via `OpenFile`, read/write/getdents/fallocate/truncate/chmod/chown/utimensat/mkdir/mknod/symlink/link/unlink/rename, `evict_unlinked_tmpfs{,_for_released}`, `host_unshared`), `kernel/overlay` (`overlay_copy_up_events`, `unlink_overlay`, `link_overlay`, `rename_overlay`, `sweep_overlays`), `kernel/xattr` (`attrib`), `kernel/unix` (`created_events` on `bind`), `kernel/fuse` (`make`/`remove`/`rename_locked`, `in_use`), `kernel/process` (`ExecOpens` in `execve`/`execveat`), `kernel/ns` (`pin_ns` / `OpenFile::pin_ns` / `Mount::ns_pin`), `kernel/poll` (`ready`, `queued`, `wake::of`), `kernel/procfs` (`fdinfo`, `describe`, `/proc/sys/fs/inotify/*`), `kernel/cgroup` (`flush_changes`, `Observed::is_watched`, controller enablement), `kernel/boot` (`machine::store_changed` from `lib::browse_changing`).

### Outbound

- `kernel/vfs` (`Vfs`, `Store::is_ephemeral_ino`), `kernel/overlay` (`overlay::key`, `of_key`), `kernel/fuse` (`fuse::key`, `id_of`, `NAME_MAX`, `cached_attr`), `kernel/cgroup` (`key`, `is_key`, `observe`, `observe_all`), `kernel/procfs` (`PseudoNode`, `node_ino`), `kernel/fileio` (`lookup_at`, `exe_file`, `host_unshared`), `kernel/syscall` (`tl_sweep::{EPHEMERAL_CLOSED, note_inode_released}`), `kernel/process` (`request_wake_object`, `wake`).

## Invariants and gotchas

- Key namespaces (`Store < 2^62`, cgroup `01`, overlay `10`, FUSE `11`) must remain disjoint; `Watch::same_inode` treats `Store`/`Overlay`/`Fuse` IDs as mount-independent while keying `NsFile` by `(ns_id, sdev, ns_instance)` and other `Pseudo` nodes by `(node, sdev)`.
- `Inotify::max_queued` snapshots `Registry::max_queued` at `inotify_init1`; `last_wd` increases strictly via `checked_add(1)` without reuse.
- `Inotify::push` checks `queue.len() >= max_queued` before tail-merging identical events.
- `IN_EXCL_UNLINK` filters `path_event_unlinked` (`IN_OPEN`), `file_io_event`, and `Opened::drop` close events, but not `file_event` / `path_event` metadata/truncate `IN_MODIFY` or cgroup keys (`!cgroup::is_key(ino)`).
- `Watches::deliver`, `kernfs_modified`, `Inotify::drop`, `NsPinInner::drop`, `sweep_overlays`, and `fuse::in_use` use `try_borrow_mut()` / `try_borrow()` on `Inotify`/`Registry`; sweeps defer and conflicting drops/deliveries skip if borrowed.
- `Opened::new` asserts `records.len() < u32::MAX` and `Opened::clone` panics on `refs` `u32` overflow.

## Confirmed bugs / technical debt

- **Missing `MAY_READ` check on `Node::Pseudo` (`syscall/inotify.rs` `inotify_add_watch`)**: Synthetic files without read permissions (e.g. write-only sysctls/cgroups or restricted `/proc/<pid>/mem`) can still be watched.
- **Pre-validation side effects in `inotify_add_watch`**: `cgroup::observe` / `observe_all` and `Registry::ns_instance` mutate cgroup observation state and `next_ns_instance` before `IN_MASK_CREATE` (`EEXIST`), `max_watches` (`ENOSPC`), and `last_wd` overflow checks.
- **Borrow-conflict leak in `Inotify::drop` / `NsPinInner::drop`**: If `try_borrow_mut()` on `Registry` ever fails during `drop`, per-user counts and dead weak entries in `by_ino` leak (or stale `Weak` remains in `ns_stashed` until the next `pin_ns`).
- **Second-order memfd `/proc/<pid>/fd/<n>` reopen flips `unlinked`**: First non-`O_PATH` reopen of a `memfd_create` fd preserves `unlinked = false` via `source.pseudo == true`, but the resulting `OpenFile` sets `pseudo = false`, so a second `/proc/<pid>/fd/<m>` reopen marks `unlinked = true`.
- **Stale doc comment in `syscall/inotify.rs`**: Module header still claims only creations are reported to the overlay upper directory.

## Open questions

None.
