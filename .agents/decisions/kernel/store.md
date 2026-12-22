# Inode store (kernel/store) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/store"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9). D1–D9 were seeded by hand from the retired design doc
> §8.1 and the round records in `docs/rounds/`, so their sources cite rounds; later entries cite
> commits.

## Constraint index (compressed active decisions)

> Full text of D1–D9, D11–D22: `git show 408a94cd4ca8d1c91fe5bcf3b07b1cec5f7253f2:.agents/decisions/kernel/store.md`

- **D1** — Directories, names, inodes, symlinks, device nodes, xattrs and hardlinks live in bundled SQLite while each regular file's data is `objects/<ino>`, always addressed by inode number and never by guest path (design review 2026-10-24 §8.1, §15)
- **D2** — Guest atime stays in SQLite with verified relatime freshness caching (excluding writable shared mappings and memfds), regular-file size and modification times come from the host object, and metadata updates that advance regular-file ctime touch the host object (design review 2026-10-24 §8.1, round 73; aeaffd4b, 30e5002e, 7a039c93, df6ee707, 1f99a1c4)
- **D3** — Write transactions defer up to 5 ms with one savepoint per operation rolled back alone on error or panic, guest fsync/host sync/shared connections force immediate commits, and the timer thread must commit overdue transactions when idle (rounds 06, 32)
- **D4** — Dentries (including negative ones), rows, symlink targets and listings are cached in memory with exact own-write invalidation and a shared `lock`-file commit counter bumped only after `COMMIT` to invalidate foreign readers (rounds 13, 25)
- **D5** — A background reaper thread with its own connection runs PASSIVE WAL checkpoints while keeping the inline fallback when the WAL grows very large (round 111; lazy spawn refined in D28)
- **D6** — Power-loss ordering mimics ext4 `data=ordered` with `auto_da_alloc`: normal commits do not sync, fsync/sync reach disk, rename-over flushes file data under the BKL before committing, and unlinked objects are deleted only after the unlinking commit is durable (round 198)
- **D7** — Multiple connections share one store via shared `flock`s, a shared-mapped `lock` header (commit counter, users, uncommitted inode range) and `BEGIN IMMEDIATE`, disabling commit deferral while another connection is open (a crashed connection leaves `users` high until the next exclusive open) (rounds 32, 196, 197, 201)
- **D8** — tmpfs mounts are detached directory trees backed by store objects rather than guest RAM, cleaned up on last unmount and at boot (round 117; ephemeral in-memory layer in D28)
- **D9** — DocumentsProvider mutations decode only hexadecimal escapes, validate permitted interactive non-protected homes inside the mutation transaction, sync staged files, publish without replacing competing entries, and notify guest watchers only after commit (rounds 196, 197, 201; d5dbe29, 6e9bd7a7, f6a9510b, 4afada09)
- **D11** — Exclusive boot cleanup locks before create or recovery using independent mapping and store lock descriptors, cleans in one transaction, clears the boot token, commits and syncs the WAL before unlinking orphans (retaining doomed objects on sync failure and restoring recovery state on error), and joins before downgrading (b8bf44c, 68b70897, 11c74fa5, 5772f924, be442caa, 2173fed5, 66bcd1b0, e3e6cb18; clean-open WAL sync skip in D28)
- **D12** — `set_owner` takes `keep_sgid` from the syscall layer, clearing setgid when false or when the file is group-executable and clearing setuid for every caller (ce7d0d8, ab694aab)
- **D13** — Store files read in execution order (`SCHEMA`, `struct Store`, sectioned `impl Store`, `Drop`, operations, shared state, cache, lock counters, reaper, errors/names in `store.rs`; path resolution last in `browse.rs`; `import_tar_gz` first in `import.rs`; host wrappers in JNI order in `lib.rs`) (27365c6)
- **D14** — `create_anonymous` takes explicit uid and gid in the same creation transaction so memfds belong to their creator's fsuid/fsgid (kernel/vfs D27) (907b82b)
- **D15** — `Store::link` returns `ENOENT` for ordinary link-count-0 rows after the directory check (kernel/vfs D28), with a transactional in-memory exception only for non-`O_EXCL` `O_TMPFILE` unnamed inodes rolled back alongside SQLite (c108be0, 65e10e36)
- **D16** — `Stat::blocks` is an `Option<u64>` populated from host object `st_blocks` by `fill_from_host`/`fill_from_object` (falling back to size elsewhere) so `st_blocks` and tmpfs accounting follow host storage allocation (kernel/vfs D37) (5d7b936)
- **D17** — Clone sharing and mappings select and lock the backing object in one write transaction, probe both clone endpoints, split before private mmap or provider writes, and release unused held objects only after scanning mappings, open descriptions, unsharing and inotify holders (df6ee70, 1f99a1c, 523ae8a9, f495f2cc, 68130f74, 11816722, d96f5d63)
- **D18** — `appine_kernel::write_file` requires explicit new-file `uid` and `gid` parameters and delegates to `vfs::write_file_owned` (125f3d00)
- **D19** — Savepoint rollback tracks and removes newly created host objects while clearing creation and replacement bookkeeping, and import and device-node setup each run in one transaction (0e02d7cd)
- **D20** — Store handle lookup walks the acyclic parent chain to the fixed-point filesystem root and rejects unlinked inodes so handles against another tmpfs instance return stale (6fcaff37)
- **D21** — Rootfs import validates capability versions and POSIX ACL encodings before storing supported security, trusted, user and ACL PAX extended attributes, skipping unsupported or malformed ones (6fcaff37)
- **D22** — Removing a published object pins its host identity without following symlinks, reads `(dev, ino)` from the pin, and forgets writable-sharing state only after successful unlink while holding the pin until registry update completes (9163f493, 4768d932, 9951951a)

## Active (full detail)

### D10: The inode store is a module of its own, below the VFS
- **What**: `kernel/store` is narrowed to `core/kernel/src/vfs/store.rs` below `kernel/vfs` (with `kernel/dbt-cache` cross-referenced on `dbt-cache/`), after splitting `vfs/import.rs`, `vfs/export.rs`, `vfs/browse.rs`, and the `lib.rs` host wrappers into `kernel/store-host` while retaining pre-split host-store decisions here.
- **Why**: `kernel/store.md` grew past the 80% single-read budget to 39,386 B (85.5%) across backup export/import and schema v2 metadata caching commits, so extracting host-side transfer, backup, browse, and `lib.rs` wrappers keeps `kernel/store.md` well under budget.
- **Tradeoffs**: Changes spanning both `vfs/store.rs` and host transfer/browse APIs now consult both `kernel/store` and `kernel/store-host`, while historical rounds retain retired §8.1 references and pre-split `kernel/store-host` decisions live here.
- **Watch out**: Continued growth in `vfs/store.rs` could push `kernel/store.md` toward 80% again; current object-pinning, relatime, and last-reference cleanup contracts live in D2 and D17, a clone can still require a whole-file copy, and `kernel/store-host`'s pre-split ID list includes D10.
- **Source**: c5236a1 (bug list since updated by 907b82b, c108be0, df6ee70 and 1f99a1c), 68130f74, 30e5002e, d96f5d63, f89d75eb, 5980ca1d

### D23: Sole-user `mapping_object`, `remove_object`, and unlink/atime updates take cached fast paths

- **What**: Serve sole-joined-user `mapping_object` from `Store::Cache` with post-flock `Commits::users_state` revalidation and `changed_backings`-gated reconciliation, gate `remove_object`'s `O_PATH` pin on `mm::try_enter_fast_unlink()`, update queued `Fill::Row` atime in place while skipping no-op `UPDATE`s, consolidate `remove_link` with `remove_checked` and `UPDATE ... RETURNING nlink`, and drop the duplicate `lookup` in `add_dentry`.
- **Why**: Every regular-file `mmap`, `unlink`, `new_object`, and reaped deletion previously paid avoidable SQLite transactions, multi-table JOINs, cache evictions, or host pin syscalls.
- **Tradeoffs**: Tracking `changed_backings` degrades to full reconciliation on rollback or cap, and sole-user `mmap` still keeps an `openat`+`flock` pin for cross-connection provider safety.
- **Watch out**: Missing a shared-backing mutation in `changed_backings` or skipping invalidation when `!defers()` could serve a stale object after a DocumentsProvider edit.
- **Source**: b38371ff

### D24: Store caches regular-file host stats and rotates two-generation metadata tables

- **What**: Cache regular-file host stats in `Cache` (with relatime-matching invalidation and `held_sizes` for immutable held files), drop `Meta::lock.read()` before uncached `fstatat` in `Reader::stat`, and split `Cache` into two 65,536-entry positive generations plus two 8,192-entry negative-dentry generations whose evicted maps drop outside `Meta::lock.write()`.
- **Why**: Regular-file stats called host `fstatat` under `Meta::lock.read()` on every call, stalling BKL writers, and exceeding 131,072 entries wiped the entire cache under `Meta::lock.write()`.
- **Tradeoffs**: Lookups probe up to two maps (hot then cold), and `Reader::stat` misses after `object_modified` do not repopulate `Cache` until a BKL `Store::stat` runs.
- **Watch out**: Any new host-object mutation bypassing `object_modified` or `touch_ino` will serve stale cached size, mtime, or ctime until invalidated.
- **Source**: cb0f3059

### D25: Short-lived host store wrappers skip the reaper thread and support batched sessions

- **What**: Add `Store::open_short` (reusing inline reaping and SQLite auto-checkpointing without spawning `objects-reaper`), switch `write_file`/`read_file`/`browse`/`browse_changing` to it, and add `with_store`, `write_file_in` (per-write `store.commit()` without extra WAL `fdatasync`s), and `read_file_in`.
- **Why**: Each short-lived host open previously spawned and joined a reaper OS thread, and batched startup writes needed one exclusive open and WAL sync with per-step failure isolation.
- **Tradeoffs**: Short-lived host connections that delete objects reap them inline after WAL sync and rely on SQLite's 1,000-page auto-checkpoint if their WAL grows.
- **Watch out**: Exclusive recovery still runs `sync_metadata()` once per `with_store` session per D11, and callers must drop the store before `Native.start` so the kernel obtains an exclusive boot open.
- **Source**: 641769ab

### D26: Handle opens and tmpfs ACL removal use store helpers

- **What**: `Store::linked_name` returns one live parent and name if available, and `Store::touch_ctime` lets the xattr caller update inode ctime.
- **Why**: A handle open needs a dentry for inotify delivery, and removing an absent tmpfs ACL still advances ctime.
- **Tradeoffs**: Both helpers become part of the crate-internal store API.
- **Watch out**: Call `touch_ctime` inside the write transaction that removes the ACL.
- **Source**: 0483e1a0

### D27: Inode birth time is fixed at creation

- **What**: Use the inode clock for directories and special files and the new host object's initial atime for regular files, then preserve that value through stat and the cache.
- **Why**: Adding a nullable column in the existing immediate transaction records birth times for new inodes without a table rewrite.
- **Tradeoffs**: Legacy inodes retain a null birth time and omit `STATX_BTIME`.
- **Watch out**: Every inode creation path must initialize `btime_ns`, and later writes, metadata changes and backing-object replacements must preserve it.
- **Source**: ef32d35f

### D28: Ephemeral tmpfs trees, clean-shutdown WAL marks, lazy reaper, and per-inode fsync skip cut cold startup and flush cost

- **What**: Store boot and user tmpfs trees in an in-memory ephemeral `Store` layer (`EPHEMERAL_INO_BASE = 1<<61`) with lazy host backing directories, migrate to `PRAGMA user_version = 1` under `LOCK_EX`, record clean-shutdown WAL durability marks in `lock[68..84]`, spawn `objects-reaper` lazily, and skip WAL commits/syncs on `fsync`/`fdatasync` via per-inode `is_metadata_durable()` (conservative when `active_users() > 1`) and `(dev, ino)`-validated cached WAL fd coalescing.
- **Why**: Clean process restarts previously wrote boot tmpfs trees to SQLite, ran DDL/pragma probes, spawned the reaper thread, and synced `meta.db-wal`, while data-only `fsync`/`fdatasync` calls on durable files still paid full WAL syncs and WAL reopens.
- **Tradeoffs**: Ephemeral tmpfs inodes occupy the `1<<61..` range separate from persistent SQLite rowids (requiring cross-layer consumers such as overlay origin validation to recognize ephemeral lowers), and removed ephemeral directories wait for unmount subtree purge until `used_store_dirs` covers all handle types.
- **Watch out**: Keep schema migration behind the store flock, track per-transaction created objects, and invalidate `boot_token` on discard failure so concurrent openers or autocommit rollbacks never unlink a peer's live objects or skip recovery.
- **Source**: db56ac02

### D29: `Cache::lookup` falls back to binary-searching cached sorted `readdir` listings

- **What**: Binary-search `self.listing(parent)` in `Cache::lookup` for both positive and negative hits on `Store::lookup` and no-BKL `Reader::lookup`, guarded by a `debug_assert!` verifying sorted order in `insert_listing`.
- **Why**: Cold directory traversals such as `tree` and `ls -l` issued a SQLite dentry query per entry immediately after `Store::readdir` had already cached the directory's full sorted listing.
- **Tradeoffs**: Serves lookups from cached listings in `O(log N)` instead of `O(1)` hash probes, avoiding duplicate dentry memory, extra `hot.entries` eviction pressure, and slower plain `readdir`.
- **Watch out**: Relies on SQLite's `ORDER BY d.name` on the `BLOB` column matching `[u8]::cmp` and on every dentry mutation invalidating cached `listings` through `touch_name`.
- **Source**: b0e174f1

### D30: `Store::readdir` prefills plain child rows and `with_row` uses rotation-safe ACL/shared skip-sets

- **What**: Maintain rotation-safe `Cache::acl_inos` and `Cache::shared_inos` skip-sets so `with_row` serves plain inodes via single-table `query_plain_row` while caching symlink targets, and pre-populate up to `READDIR_PREFILL_MAX` (8,192) plain child rows and symlink targets in `Store::readdir` (`insert_listing_with_rows`).
- **Why**: Cold directory traversals still paid a 4-table SQLite `LEFT JOIN` per file for `Store::stat`, a second query per symlink for `readlink`, and BKL fallbacks on cold `lstat`.
- **Tradeoffs**: Adds one-time `xattrs` ACL and `shared` scans per store open and allocates plain child `Stat` rows up to 8,192 entries per listed directory even when callers do not stat every entry.
- **Watch out**: Any mutation to `shared` or POSIX ACL `xattrs` bypassing `touch_shared_inos` or `touch_acl_inos` leaves stale skip-sets until the next commit-counter change.
- **Source**: 870c9810

### D31: `Store::readdir` prefills subdirectory parent/name links and `store_atime` applies `Fill::Atime` in place

- **What**: Prefill up to `READDIR_PREFILL_MAX` `S_IFDIR` children into `hot.parents` and `hot.names` inside `Cache::insert_listing_with_rows` (`prefill_dir_links`), and record `Fill::Atime(ino, time)` in `store_atime` so `Op::drop` updates cached atime in place, clears `relatime_fresh`, and bumps `Meta::mutations` without evicting the row.
- **Why**: Cold directory traversals missed SQLite on `Store::parent`/`Store::name_of` for listed subdirectories, and `Store::accessed` evicted cached directory rows via `invalidate_ino` only to re-query them immediately.
- **Tradeoffs**: Directories with many subdirectories use extra `hot.entries` budget up to `READDIR_PREFILL_MAX` and allocate `hot.names[dir]`.
- **Watch out**: `invalidate_ino` must keep stripping pending `Fill::Atime` entries when the same operation mutates the inode structurally, and `Op::drop` must call `Meta::note_mutation()` so unlocked `Reader::stat` misses cannot observe torn timestamps.
- **Source**: 52f254c5

### D32: Schema v2 persists clean regular-file stats with write-before-exposure clearing and background `meta.db` warmup

- **What**: Bump `SCHEMA_VERSION` to 2 with nullable `obj_size`/`obj_blocks` columns served when `sole_users_state()` and non-null `atime_ns` hold, clear and immediately commit them to `NULL` before exposing any writable/provider/mmap handle (tracking `dirty_objects`/`dirty_all` and clearing all on unclean-reboot exclusive opens), populate eagerly on import/`write_file_owned` and lazily via `Meta::pending_obj_stats`, and issue best-effort `POSIX_FADV_WILLNEED` readahead on `meta.db` (`64 KiB..=32 MiB`) from a `store-warmup` thread on long-lived opens.
- **Why**: Cold traversals issued tens of thousands of synchronous host `fstatat` calls and 4 KiB SQLite B-tree reads, causing multi-hundred-millisecond D-state disk stalls and terminal pump pauses.
- **Tradeoffs**: Adds two nullable columns to `inodes`, a synchronous WAL commit on the first writable transition of a cached clean file, and one-time best-effort backfill writes on migrated v1 stores.
- **Watch out**: Any host regular-file object or metadata mutation bypassing `clear_persisted_object_stat`/`clear_persisted_object_stat_in_tx` will serve stale size, blocks, mtime or ctime until reboot.
- **Source**: 3fb3c170

### D33: Guest backup export streams PAX `.tar.gz` archives and cancellable import validates Alpine/Debian `aarch64` roots

- **What**: Stream POSIX.1-2001 PAX `.tar.gz` (gzip level 3) rootfs backups in `export_tar_gz` over `Store::open_short`, `snapshot`, and write-free `open_object_readonly` with deterministic DFS, hardlink dedup, CoW materialization, and transient/socket exclusions; add `import_tar_gz_cancellable` rejecting directory-over-non-directory collisions with `ENOTDIR` and draining the gzip trailer; and validate restored stores in `validate_imported_store` for Alpine/Debian, `/etc/passwd`, and `/bin/sh` resolving to an executable 64-bit LE `EM_AARCH64` ELF.
- **Why**: Backups must stream standard Linux rootfs archives without coupling to SQLite schema versions, mutating the stopped store, or staging temporary copies, while rejecting malformed, wrong-architecture, or unsupported-distro archives before activation.
- **Tradeoffs**: CoW shared files expand into independent archive payloads, gzip trades CPU for smaller portable archives, and unsupported distros or non-aarch64 roots are rejected even if well-formed tarballs.
- **Watch out**: Non-POSIX tar variants or non-cyclic `/bin/sh` symlink chains deeper than 40 hops fail as `InvalidArchive`, and large-rootfs export throughput and memory overhead should be monitored on lower-end devices.
- **Source**: 7c8c57c9

### D34: `DirListing` shares `Arc<[DirEntry]>` slices while clean `stat_open`/`inode_times` and queries reuse cached metadata

- **What**: Store cached directory listings as `Arc<[DirEntry]>` behind `DirListing`, serve `persisted_object_stat` in `Store::stat_open` and `Store::inode_times` for clean sole-user live unheld private files, select `inodes.parent` in `query_plain_row`/`query_row_with_target` to prefill `Cache::parents`, and expose `Store::with_stat`, `Store::xattr_inos`, and `Store::set_track_changed_dirs`.
- **Why**: `Store::readdir` previously deep-cloned `Vec<DirEntry>` on hits and misses, `stat_open`/`inode_times` issued host `fstat` despite persisted `obj_stat`, cold walks missed directory `parent` prefill, backup export queried xattrs per inode, and `changed_dirs` tracking stayed enabled once polled.
- **Tradeoffs**: `DirListing` wraps a shared `Arc<[DirEntry]>` rather than returning an owned `Vec<DirEntry>`.
- **Watch out**: Any new path mutating a regular file's host object without calling `clear_persisted_object_stat` will expose stale persisted `stat_open` sizes.
- **Source**: 0dbe5b03

### D35: `Store::create_memfd` backs guest memfds with host RAM memfds and ephemeral inodes

- **What**: Implement `Store::create_memfd` using `appine_hal::memfd` and `EphemeralStore::alloc_ino` (`[1 << 61, 1 << 62)` via `store::is_ephemeral_ino`) with a `create_anonymous` fallback, short-circuit `mapping_object` and `object_changed` on `nlink == 0` ephemeral inodes, and track closed-while-mapped ephemeral inodes in `Store::mapped_ephemeral` without arming `sweep_bits`.
- **Why**: Backing guest `memfd_create` via SQLite `Store::create_anonymous` and unlinked disk files under `<store>/objects/` caused multi-millisecond write-fault stalls during Firefox IPC `memcpy` that amplified BKL `shootdown_users` latency.
- **Tradeoffs**: Ephemeral memfds live in host RAM instead of store disk space, rely on explicit kernel-side `Store::release` reclamation after the last fd and mapping drop, and return `EXDEV` if linked into persistent `ROOT`.
- **Watch out**: Keep closed-while-mapped ephemeral inodes strictly in `mapped_ephemeral` rather than `pending_release` so they never arm `sweep_bits` and trigger `live_store_inodes` scans on every BKL syscall.
- **Source**: 3a3fe189

### D36: `Store::sweep_bits` separates presence bits from edge-triggered `SWEEP_INODE_DIRTY`

- **What**: Split `SWEEP_PRESENCE_BITS` (`SWEEP_PENDING_RELEASE | SWEEP_LINKABLE_TMPFILES`, mirrored into `tl_sweep::EVICTABLE_INODES` on `set_sweep_bit` transitions and released in `Drop for Store`) from edge bit `SWEEP_INODE_DIRTY`, add `take_inode_sweep`, `mark_inode_sweep`, and `has_pending_release_ino`, and auto-clear `SWEEP_INODE_DIRTY` once all presence bits clear.
- **Why**: Treating `SWEEP_PENDING_RELEASE` and `SWEEP_LINKABLE_TMPFILES` as level-triggered sweep triggers kept `Vfs::has_sweep_work()` hot on every syscall whenever a deleted held shared file or linkable `O_TMPFILE` stayed open.
- **Tradeoffs**: Adds a third sweep bit and `EVICTABLE_INODES` counter maintenance across `Store::set_sweep_bit` transitions and `Drop for Store`.
- **Watch out**: Every new mutation inserting into `pending_release` or `linkable_tmpfiles` must go through `set_sweep_bit` and arm `SWEEP_INODE_DIRTY` to keep `EVICTABLE_INODES` and edge sweeps synchronized.
- **Source**: 363206a6

## Superseded

- ~~Leaving mapped readers on the old backing object after a provider write~~ → replaced by **D17** in 523ae8a9 (2026-11-24)
- ~~Selecting mapped backing separately from opening and locking it~~ → replaced by **D17** in f495f2cc (2026-11-24)
- ~~Exposing host atime directly and skipping guest atime updates on held files~~ → replaced by **D2** and **D17** in 30e5002e (2026-11-24)
- ~~Unlinking boot-cleanup objects inside the transaction after syncing only the preceding WAL~~ → replaced by **D11** in be442caa (2026-11-26)
- ~~Taking the shared lock first and syncing the new WAL only when objects await deletion~~ → replaced by **D11** in 2173fed5 (2026-11-26)
- ~~Mapping the commit header through the live store lock descriptor and locking only after connecting during create~~ → replaced by **D11** in 66bcd1b0 (2026-11-26)
- ~~Unconditional transactional `mapping_object` (D17 in part, f495f2cc) and always-pinned `remove_object` (D22 in part, 9163f493, 4768d932)~~ → replaced by **D23** in b38371ff (2026-11-27)
- ~~SQLite-backed tmpfs trees (D8 in part, round 117), eager background reaper spawn (D5 in part, round 111), and unconditional WAL sync on clean exclusive opens (D11 in part, 2173fed5)~~ → replaced by **D28** in db56ac02 (2026-12-02, no SUPERSEDES declared)
- ~~Leaving `Store::readdir` to cache only `listings` without pre-populating plain child rows (D29 in part, b0e174f1)~~ → replaced by **D30** in 870c9810 (2026-12-05)
- ~~SQLite `PRAGMA user_version = 1` without persisted clean regular-file stats (D28 in part, db56ac02)~~ → replaced by **D32** in 3fb3c170 (2026-12-05, no SUPERSEDES declared)
- ~~Keeping `vfs/import.rs`, `vfs/export.rs`, `vfs/browse.rs` and the `lib.rs` host wrappers inside `kernel/store` (D10 in part, c5236a1, f89d75eb)~~ → replaced by **D10** in 5980ca1d (2026-12-12)
