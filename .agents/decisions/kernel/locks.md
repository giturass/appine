# Advisory locks and leases (kernel/locks) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/locks"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Lock and lease decisions made before kernel/locks was split from kernel/vfs keep their `kernel/vfs` tags and live in `.agents/decisions/kernel/vfs.md`: D12, D43 and the lock-range half of D25.

## Active

### D1: kernel/locks is split out of kernel/vfs
- **What**: kernel/locks owns `locks.rs`, `syscall/lease.rs`, `flock` and the fcntl lock commands (`record_lock`): flock, POSIX and OFD locks, leases and their breaks, and the `/proc/locks` and fdinfo listings, independently source-verified in `.agents/maps/kernel/locks.md` (`5980ca1d`).
- **Why**: Locks and leases are their own files and Linux's `fs/locks.c`, with their own listings, and the vfs map could no longer be read in one Read.
- **Tradeoffs**: Close paths and lease breaks are called from kernel/vfs, and lock keys of overlay and FUSE nodes come from there.
- **Watch out**: Watch lease-break and `overlay::Hold` pin ordering on future VFS changes; earlier map items on copy-up leases and listing behavior were updated by D2–D3 and the `2026-12-12` full refresh (`5980ca1d`).
- **Source**: 5f327de, 5980ca1d

### D2: Overlay leases use the overlay node identity

- **What**: Use the same overlay key across set, get, breaks and copy-up while consulting the backing inode for metadata.
- **Why**: Copy-up replaces the layer inode beneath an existing lease.
- **Tradeoffs**: Lease lookup and attribute lookup use different identities.
- **Watch out**: Open and truncate must break leases before copy-up.
- **Source**: ab694aab

### D3: Lock conflicts and proc listings use stable file identities and ordered waiters

- **What**: Key locks by filesystem or anonymous object, track blocked flock requests and lease acquisition order, and resolve displayed device and inode from the live object.
- **Why**: Aliases, dup and conversion must agree in flock, record locks, fdinfo and proc locks.
- **Tradeoffs**: A conversion drops the previous mode before attempting the new one.
- **Watch out**: Remove wait records on every exit and report the daemon inode for FUSE.
- **Source**: 021c7fc2, d10f2973, ef8afe48, fcf3989d, ab417943

### D4: `Locks::closed` short-circuits when no POSIX record locks exist

- **What**: Return early in `Locks::closed` when `self.by_key.is_empty()` and stop batch close loops as soon as `by_key` becomes empty.
- **Why**: Every `close(fd)` previously built `LockKey::of(...)` (borrowing pipes, sockets, or PTYs) even when zero POSIX locks were held.
- **Tradeoffs**: None.
- **Watch out**: None; an empty `by_key` table guarantees no POSIX record locks exist for any closed descriptor.
- **Source**: b38371ff

### D5: `Locks::deadlock` traverses only live POSIX owners across all conflicting holders

- **What**: Replace `conflict_ref` with a `posix_blockers` iterator so `Locks::deadlock` walks every live conflicting `Owner::Posix` holder for the initial request and each matching live POSIX waiter while ignoring OFD locks and waiters throughout.
- **Why**: Inspecting only the first conflicting lock and traversing OFD locks/waiters diverged from Linux `posix_locks_deadlock` and missed multi-holder POSIX deadlock cycles.
- **Tradeoffs**: Explores every overlapping conflicting POSIX holder instead of stopping at the first conflict, bounded by visited-owner deduplication over live `FdTable` owners.
- **Watch out**: Minimal risk since `Locks::deadlock` runs only on BKL-held `F_SETLKW` paths.
- **Source**: efe5bddb
