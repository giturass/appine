# Host store operations (kernel/store-host) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/store-host"`
>
> Last distilled: 2026-12-16 (HEAD = 43a73da4)
>
> Decisions on kernel/store-host made before it was split from kernel/store keep their `kernel/store` tags and live in `.agents/decisions/kernel/store.md`: D9, D18, D21, D33, and the host-wrapper/import/browse parts of D10, D13, D17, D19, D25 and D32.

## Active

### D1: Host-side store operations have a dedicated `kernel/store-host` module

- **What**: `kernel/store-host` owns `core/kernel/src/vfs/{import,export,browse}.rs` and the 12 host wrappers in `core/kernel/src/lib.rs`, with an independently verified map citing inherited pre-split decisions in `.agents/decisions/kernel/store.md`.
- **Why**: Rootfs import, backup export/validation, the SAF browse API, and the `lib.rs` host wrappers formed a 3,197-line boundary over `Store` with only 44% co-change against `vfs/store.rs`.
- **Tradeoffs**: Changes spanning both `Store` internals (`vfs/store.rs`) and host operations (`vfs/{import,export,browse}.rs` or `lib.rs` wrappers) must consult both `kernel/store` and `kernel/store-host`.
- **Watch out**: Keep pre-split import, browse, backup, and wrapper contracts in `.agents/decisions/kernel/store.md` aligned with `kernel/store-host` (the `ExportReport::entries` overcount identified during the split was resolved in D2).
- **Source**: 5980ca1d

### D2: `ExportReport::entries` counts written archive entries separately from `progress.done`

- **What**: `Exporter` tracks a dedicated `written_entries` counter incremented only in `append_regular_file`, `append_non_file_entry`, and `append_hardlink` and returned as `ExportReport::entries`, while `progress.done` continues advancing on skipped `/etc/appine/browser` and `S_IFSOCK` entries.
- **Why**: Returning `exporter.progress.done` caused `ExportReport::entries` to overcount skipped entries relative to its documented contract of written archive entries, whereas halting `progress.done` would prevent progress callbacks from reaching `total_entries`.
- **Tradeoffs**: Adds one `u64` counter field on `Exporter`.
- **Watch out**: Any future entry-emitting method added to `Exporter` must also increment `written_entries` (guarded by `count_tar_entries` assertions in `export.rs` tests).
- **Source**: efe5bddb

### D3: Backup export prefetches `xattr_inos()` once per snapshot to skip per-inode xattr queries

- **What**: `export_tar_gz` prefetches `store.xattr_inos()` (`SELECT DISTINCT ino FROM xattrs`) once inside its read-only snapshot and skips `collect_xattrs` for every inode absent from that set.
- **Why**: Full rootfs backup export previously ran one SQLite `list_xattr` query per inode even though nearly all inodes carry no extended attributes.
- **Tradeoffs**: Allocates one `HashSet<Ino>` sized proportionally to inodes that actually have extended attributes.
- **Watch out**: Keep the `xattr_inos()` prefetch inside the same read-only SQLite snapshot transaction as the export tree walk so concurrent modifications cannot drift between the set and traversed inodes.
- **Source**: 0dbe5b03
