# Guest System Backup (Export and Import) Design

> **Status**: Implemented (2026-12-07).
>
> **Scope**: Adding guest rootfs export and import actions to the Android Settings screen (`android/settings`) backed by streaming `.tar.gz` archive operations in `kernel/store-host` (on `kernel/store`), `android/native`, `android/setup`, `android/service`, `android/privacy`, `android/documents`, and `android/terminal`.
>
> **Key references**: `core/kernel/src/vfs/{store.rs,import.rs,export.rs}`, `core/kernel/src/lib.rs`, `hosts/android/src/lib.rs`, `hosts/cli/src/main.rs`, `android/app/src/main/java/io/github/mthli/appine/{Native.kt,Rootfs.kt,TerminalService.kt,SettingsActivity.kt,MainActivity.kt,Privacy.kt,Documents.kt}`, and `.agents/maps/{kernel/store,kernel/store-host,android/native,android/setup,android/service,android/settings,android/privacy,android/documents}.md`.

---

## Summary of Design Decisions

| Area | Decision | Rationale |
| --- | --- | --- |
| **Archive format** | Standard Linux rootfs `.tar.gz` (PAX extended headers) | Decouples backups from `kernel/store` SQLite schema versions, avoids parsing untrusted SQLite files, stays inspectable with standard `tar`, and reuses `tar` + `flate2` with zero new crates or license notices. |
| **Compression** | Gzip level 3 or 4 | Balances throughput and size on mobile CPUs while keeping archive tooling universal. |
| **Supported distros** | Appine-supported distros only (Alpine and Debian) | Auto-detects the distro from `/etc/alpine-release` or `/etc/debian_version` after unpack. Rejects other distros and non-aarch64 archives so `Rootfs.Distro`, `login.sh`, mirror presets, `Documents`, and `Diagnostics` keep a bounded surface. |
| **Backup scope** | Guest rootfs only; skip transient and rebuildable caches | Excludes `/run/*`, `/dev/shm/*`, `/tmp/*`, `/etc/appine/browser`, `/var/cache/apk/*`, and `/var/cache/apt/archives/*` while keeping their directory nodes and permissions. Host preferences stay outside the archive; import resets `login` to `auto`. |
| **Export consistency** | Clean guest shutdown before export, automatic restart after | Prevents torn database files, in-flight size changes on host `objects/`, and concurrent `DocumentsProvider` writes. |
| **Import rollback** | Clean guest shutdown, stage into `rootfs.tmp`, validate, atomic swap | Leaves the existing store intact on cancel, corrupt archive, wrong distro/arch, or `ENOSPC`. Restarting the untouched store restores the prior state. |
| **UI and transport** | Two rows in Settings (System group); SAF streaming without cache copies | Avoids doubling storage for multi-GB rootfs backups. Export uses `CreateDocument` only (no Share). Confirmation finishes `SettingsActivity` and hands progress and cancellation to `MainActivity` and foreground notification id 1. |
| **Privacy and security** | Unencrypted `.tar.gz`; fresh auth for export under Privacy mode | Matches standard tar interoperability and warns users that backups hold keys and history in plaintext. Privacy mode requires a fresh biometric or device-credential check before export, matching diagnostic log export. |

---

## Architecture by Module

### 1. `kernel/store-host` (on `kernel/store`): Streaming Export, Cancellable Import, and Validation

Files: `core/kernel/src/vfs/export.rs` (new), `core/kernel/src/vfs/import.rs`, `core/kernel/src/vfs/store.rs`, `core/kernel/src/lib.rs`.

#### Streaming Export (`export_tar_gz`)

`export_tar_gz(store, writer, cancel, progress)` opens the stopped store via `Store::open_short` (no background reaper) and streams a PAX `.tar.gz` archive through `flate2::write::GzEncoder` (compression level 3 or 4) and `tar::Builder`:

1. **Progress denominator**: Queries `SELECT COUNT(*) FROM dentries` inside a read transaction so callers receive deterministic entry-based progress alongside compressed output bytes.
2. **Traversal**: Walks reachable persistent `dentries` depth-first from `ROOT` (`ino = 1`) in deterministic order (`ORDER BY name`). Unreachable `nlink = 0` rows, `detached_roots`, `dbt-cache/`, `lock`, and SQLite WAL files stay out of the archive.
3. **Exclusion rules**:

   | Guest path | Behavior |
   | --- | --- |
   | `/run`, `/dev/shm`, `/tmp` | Emit directory entry (preserving mode such as `01777` on `/tmp`, uid, gid, mtime); skip children. |
   | `/var/cache/apk`, `/var/cache/apt/archives` | Emit directory entry (plus empty `/var/cache/apt/archives/partial` if present); skip cached packages and subentries. Keep `/var/cache/appine/` intact so unstaged offline packages survive pre-first-login backups. |
   | `/etc/appine/browser` | Skip regular file (regenerated with a fresh loopback port and UUID token on every start). |

4. **Metadata and file kinds**:
   - **Regular files**: Read from `objects/<ino>` or `objects/<shared.object>`. Copy in 64 KiB chunks, checking `cancel: &AtomicBool` on every chunk and returning `Errno::ECANCELED` on interruption. CoW `shared` files serialize as ordinary regular files.
   - **Hardlinks**: Track `HashMap<Ino, Vec<u8>>` for inodes with `nlink > 1`. Emit the first visited path as a regular/special entry and later links to the same inode as `tar::EntryType::Link` targeting the first path.
   - **Symlinks, FIFOs, and device nodes**: Emit `Symlink`, `Fifo`, `Char`, and `Block` entries with link targets and major/minor numbers. Skip `S_IFSOCK` entries because standard tar has no socket representation.
   - **Permissions, ownership, timestamps, and xattrs**: Preserve `mode & 0o7777` (including setuid/setgid/sticky), `uid`, `gid`, and `mtime`. Emit all store `xattrs` (`user.*`, `trusted.*`, `security.capability`, `system.posix_acl_access`, `system.posix_acl_default`) as PAX `SCHILY.xattr.<name>` headers.
5. **Progress throttling**: Wrap the underlying `Write` in a byte counter and report `(done_entries, total_entries, compressed_bytes_written)` at most every 50 entries or 256 KiB written.

#### Cancellable Import (`import_tar_gz`)

Extend `import_tar_gz` to accept a cancellation flag and a compressed-byte progress callback:

- Wrap the input `Read` in a counting reader before `GzDecoder` so progress tracks `(compressed_bytes_read, total_compressed_bytes)` smoothly without scanning the archive twice.
- Check `cancel` in the entry loop and inside the 64 KiB file-copy loop, returning `Errno::ECANCELED` and rolling back the transaction plus unlinking created objects.
- **Bug fix in `import_tar_gz`**: Reject tar directory entries whose path already resolves to a non-directory inode with `Errno::ENOTDIR` or `Errno::EEXIST` instead of mutating that inode's attributes (originally recorded in `.agents/maps/kernel/store.md`, now owned by `.agents/maps/kernel/store-host.md`).

#### Store Validation (`validate_imported_store`)

After `import_tar_gz` populates `rootfs.tmp`, validate the store before syncing or swapping:

1. **Distro detection**:
   - Regular file `/etc/alpine-release` -> `Alpine`.
   - Else regular file `/etc/debian_version` -> `Debian`.
   - Neither present -> reject with a dedicated validation error (`UnsupportedDistro`).
2. **Basic integrity and architecture**:
   - `/etc/passwd` exists and resolves (following at most 40 symlinks) to a regular file.
   - `/bin/sh` exists and resolves (following at most 40 symlinks, confined inside the store) to a regular executable file.
   - Read the target header:
     - ELF binary: verify `\x7fELF`, `EI_CLASS == ELFCLASS64 (2)`, `EI_DATA == ELFDATA2LSB (1)`, and `e_machine == EM_AARCH64 (183)`.
     - Shebang (`#!`) script: resolve the interpreter path inside the store and run the same ELF check.
   - Mismatches return a structured validation error (`InvalidArchive` or `WrongArchitecture`) so Android shows an actionable localized message.

---

### 2. `android/native`: Zero-Copy SAF File Descriptor Bridge

Files: `hosts/android/src/lib.rs`, `android/app/src/main/java/io/github/mthli/appine/Native.kt`.

Add JNI methods under the existing `guarded!` panic boundary and `@Throws(IOException::class)` contract:

| Native signature | Behavior |
| --- | --- |
| `newCancelFlag(): Long` / `cancelFlag(flag: Long)` / `freeCancelFlag(flag: Long)` | Allocates, sets, and frees a small `Arc<AtomicBool>` handle so cancellation avoids JNI upcalls on the hot I/O loop. |
| `exportRootfs(store: String, fd: Int, cancel: Long, onProgress: BackupProgress)` | Duplicates `fd` (`libc::dup` with `O_CLOEXEC`), wraps it in `std::fs::File`, and calls `export_tar_gz`. |
| `importRootfsFd(store: String, fd: Int, cancel: Long, onProgress: BackupProgress)` | Duplicates `fd`, calls `Store::create` + `import_tar_gz` + `ensure_dev_nodes`, and returns `ImportReport` or throws on error/cancel. |
| `validateBackupStore(store: String): String` | Runs `validate_imported_store`; returns `"alpine"` or `"debian"`, or throws typed `IOException` messages mapped by `Rootfs`. |

Ownership contract: Kotlin opens the SAF `Uri` via `ContentResolver.openFileDescriptor(uri, "w")` (export) or `"r"` (import) inside `use {}`, passes `pfd.fd` to JNI, and closes `pfd` after JNI returns. Rust works on its own `dup`ed descriptor so neither side double-closes an fd. No temporary archive touches `cacheDir`.

---

### 3. `android/setup`: Store Operations, Atomic Swap, and Crash Recovery

File: `android/app/src/main/java/io/github/mthli/appine/Rootfs.kt`.

#### Export (`Rootfs.exportBackup`)

Acquires `Rootfs.access.write` (excluding `DocumentsProvider` opens while the stopped store is read), runs `Native.exportRootfs`, flushes the output file descriptor (`pfd.fileDescriptor.sync()` where supported), and releases the write lock.

#### Import (`Rootfs.importBackup`)

1. Delete any stale `rootfs.tmp` under `filesDir`.
2. Stream from the SAF `ParcelFileDescriptor` into `rootfs.tmp` via `Native.importRootfsFd`, reporting progress.
3. Run `Native.validateBackupStore(tmp.path)` to determine `Distro.ALPINE` or `Distro.DEBIAN`.
4. Run `Native.syncRootfs(tmp.path)` so `meta.db` and `objects/` are durable before publication.
5. Under `Rootfs.access.write`:
   - Delete any stale `rootfs.old`.
   - Rename `rootfs` -> `rootfs.old` (if `rootfs` exists).
   - Rename `rootfs.tmp` -> `rootfs`. On rename failure, move `rootfs.old` back to `rootfs` before propagating the error.
   - `fsync` `filesDir` (log on failure, matching `prepare`).
   - Persist the detected distro in the `rootfs` preference file (`commitDistro`).
   - Advance the in-process `rootfsGeneration` so pending terminal file imports (`android/file-import`) abort instead of publishing into the replaced store.
   - Delete `rootfs.old` recursively (log failure; next startup cleans it up).
6. On any failure or cancellation before step 5, delete `rootfs.tmp` and leave `rootfs` untouched.

#### Swap Crash Recovery (`Rootfs.recoverSwap`)

Run before `isReady` / `startOrImport`:

- If `rootfs/meta.db` is missing while `rootfs.old/meta.db` exists (process killed right between the two renames), rename `rootfs.old` back to `rootfs` and `fsync` `filesDir`.
- If `rootfs/meta.db` exists, remove leftover `rootfs.tmp` and `rootfs.old` directories.

#### Post-Restore Startup

The restored system boots through the existing `Rootfs.prepareStart(importing = false)` path:

- Refreshes `/etc/appine/browser` and `/usr/local/libexec/appine-open-url`, and installs `/usr/local/bin/appine-gpu` or `/usr/local/bin/xdg-open` only when missing.
- Keeps the backup's `/etc/apk/repositories` or `/etc/apt/sources.list.d/debian.sources`, custom `/etc/profile.d/appine.sh`, and `/var/lib/appine/*` markers untouched. If an older Alpine branch backup restores onto a newer Appine release, Settings' package-source picker recognizes the mismatch via SHA-256 and displays it as a custom source rather than overwriting it.

---

### 4. `android/service`: Backup Lifecycle in `TerminalService`

Files: `android/app/src/main/java/io/github/mthli/appine/TerminalService.kt`, `Settings.kt`, `Tabs.kt`.

#### State and Eligibility

Add a single active `backup: BackupJob?` slot (kind `EXPORT` or `IMPORT`, target `Uri`, cancel flag, volatile progress snapshot). Backups are mutually exclusive with `switching`, `starting`, `transitioning`, and `exiting`:

- `canExport`: `Rootfs.isReady(this) && switching == null && backup == null && !starting && !transitioning && !exiting`. Allowing export while `startError != null` lets users rescue files from an unbootable store before resetting.
- `canImport`: `canSwitch && backup == null`. Also works on `startError != null` for direct recovery.

#### Execution Flow

```text
SettingsActivity (confirm + SAF picker)
  │
  ▼  service.startExport(uri) / service.startImport(uri)
TerminalService (main thread)
  ├─ transitioning = true, backup = BackupJob(...)
  ├─ updateWakeLock() (hold PARTIAL_WAKE_LOCK during active backup)
  ├─ detach(): close BrowserBridge, unregister network callback, release tabs, Tabs.clear()
  ├─ if IMPORT: Settings.clearLogin(), Documents.revokeAccess(), Documents.rootsChanged()
  ├─ notify listeners: onRestarting() + onProgress(...)  ──► SettingsActivity finishes
  └─ launch worker thread `appine-backup`
        │
        ├─ if oldHandle != 0L: Native.shutdown(oldHandle)
        ├─ open SAF ParcelFileDescriptor ("w" / "r")
        ├─ run Rootfs.exportBackup(...) or Rootfs.importBackup(...)
        │     └─ throttled updates ──► main thread onProgress + Notification id 1 (with Cancel)
        ├─ if EXPORT failed or cancelled:
        │     └─ close fd, best-effort DocumentsContract.deleteDocument(contentResolver, uri)
        └─ if IMPORT succeeded:
              └─ Documents.revokeAccess(), Documents.rootsChanged()
  │
  ▼  back on main thread
TerminalService
  ├─ clear backup and transitioning
  ├─ tell(resultNotice)  (success / cancelled / localized error reason)
  └─ if !exiting && !destroyed: start(null)  (restarts original or restored system)
```

#### Notification, Wake Lock, and `Exit all`

- **Foreground notification id 1**: Shows determinate progress (`setProgress(100, pct, false)`) and a `Cancel` action button (`ACTION_CANCEL_BACKUP`). Under Privacy mode, title and body continue using the redacted `"Privacy mode"` strings with no filenames or distro details.
- **Wake lock**: Hold `PARTIAL_WAKE_LOCK` (`appine:keep-awake`) while `backup != null` regardless of `RunPolicy` so a multi-minute backup does not stall when the screen turns off; release under normal `updateWakeLock()` rules once the job finishes.
- **`Exit all` during backup**: Triggers `cancelBackup()` and sets `exiting = true`. The `appine-backup` thread cleans up `rootfs.tmp` or deletes the partial export document before `finishExit(0)` stops the service.

---

### 5. `android/privacy`: Fresh Authorization for Backup Export

File: `android/app/src/main/java/io/github/mthli/appine/Privacy.kt`.

A rootfs archive contains SSH private keys, shell history, credentials, and home files in plaintext. Under Privacy mode:

- Add `Purpose.EXPORT_BACKUP` (alongside `EXPORT_LOGS`), or generalize `ExportAuthorization` with a `Purpose` tag so log-export and backup-export grants cannot substitute for each other.
- `Privacy.requestBackupExport(activity)` always requires a fresh biometric or device-credential confirmation when Privacy mode is enabled, even if `SettingsActivity` is already unlocked.
- Once authorized, `SettingsFragment` stores a single-use token in a fragment-scoped ViewModel (`PendingBackupExport`, mirroring `PendingLogSave`) and launches SAF `CreateDocument`.
- Returning from the SAF picker while the page is background-locked consumes the token once, calls `Privacy.deferNextUnlock` to suppress a redundant prompt during the handoff, starts `service.startExport(uri)`, and finishes `SettingsActivity`. Cancellation or permanent fragment destruction clears the token so ordinary unlock can never replay an export.
- **Import** runs from an unlocked Settings screen behind a destructive confirmation dialog (`showPrivate()` keeps `FLAG_SECURE` on the dialog window) without requiring a second biometric prompt.

---

### 6. `android/settings` and `android/terminal`: Settings UI and Progress View

Files: `android/app/src/main/java/io/github/mthli/appine/SettingsActivity.kt`, `MainActivity.kt`, `TerminalLayout.kt`.

#### Settings Placement and Dialogs

Place two non-persistent action preferences in the **System** group:

```text
System
  ├─ Distribution
  ├─ Package source
  ├─ Login account
  ├─ Export backup      <-- new
  ├─ Import backup      <-- new
  └─ Reset system
```

- **Export backup**:
  - Enabled when `service?.canExport == true`.
  - Tap opens a `showPrivate()` confirmation dialog explaining two points: (1) all running sessions and background services will stop during export and restart afterward; (2) the exported `.tar.gz` file is unencrypted and contains sensitive data such as keys and command history.
  - Confirm triggers fresh auth (if Privacy mode is enabled), then launches `CreateDocument("application/gzip")` with default filename `appine-<alpine|debian>-<yyyyMMdd-HHmm>.tar.gz`.
- **Import backup**:
  - Enabled when `service?.canImport == true`.
  - Tap opens a `showPrivate()` confirmation dialog warning that the current Linux system and all its files will be replaced, and active sessions will stop (with reassurance that the current system stays intact if import fails or is cancelled).
  - Confirm launches `OpenDocument()` with MIME filter `arrayOf("application/gzip", "application/x-gzip", "application/x-compressed-tar", "application/octet-stream")` (broadened so Android file managers do not grey out `.tar.gz` files).

#### Progress Display in `MainActivity`

- Extend `MainActivity`'s status view (`layout.showStatus`) to support an optional determinate progress bar and a `Cancel` button while `service.backup != null`.
- Export text example: `Exporting backup… 42% (186 MB)` (entry-count percentage plus compressed bytes written).
- Import text example: `Importing backup… 68%` (compressed bytes read divided by `OpenableColumns.SIZE`, falling back to indeterminate bytes read if the document provider reports unknown size).
- Completion and errors flow through `service.tell(...)` -> `MainActivity.onNotice()`, respecting `Privacy.locked(this)` until unlocked.

---

## Optional CLI Companion (`harness/cli`)

File: `hosts/cli/src/main.rs`.

`appine-run` already provides `--rootfs <dir> --import <rootfs.tar.gz>`. Adding `--rootfs <dir> --export <rootfs.tar.gz>` takes minimal glue over `kernel/store-host`'s `export_tar_gz`, benefits desktop users, and enables fast host-side end-to-end export/import round-trip tests in `harness/cli`.

---

## Edge Cases and Failure Modes

| Scenario | Handling |
| --- | --- |
| **SAF provider reports unknown file size on import** | Fall back to indeterminate progress showing compressed MB read (`Importing backup… 142 MB`). |
| **SAF `CreateDocument` cancelled or export fails midway** | Close `ParcelFileDescriptor`, invoke `DocumentsContract.deleteDocument` on best effort to remove the truncated file, restart the original kernel, and display a notice. |
| **Insufficient storage (`ENOSPC`) during import** | `import_tar_gz` rolls back and fails; `Rootfs.importBackup` deletes `rootfs.tmp`; original `rootfs` restarts cleanly with a clear insufficient-storage error. |
| **Process killed during atomic swap** | `Rootfs.recoverSwap` runs on next start: restores `rootfs.old` if `rootfs/meta.db` is missing, or deletes stale `rootfs.tmp` / `rootfs.old` if `rootfs/meta.db` is present. |
| **Malicious or malformed tar archive** | Reject `..`, absolute paths, directory-over-non-directory collisions, symlink chains > 40 hops during validation, missing `/etc/passwd` or `/bin/sh`, non-aarch64 ELF targets, and non-Alpine/Debian roots before touching `rootfs`. |
| **Concurrent `DocumentsProvider` access** | `Rootfs.access.write` blocks provider opens during export and during the import swap. `Documents.revokeAccess` and `Documents.rootsChanged` run before and after import replacement so external apps cannot keep stale grants. |
| **Cross-branch Alpine backup** | `prepareStart(importing = false)` leaves `/etc/apk/repositories` and `/var/lib/appine/*` intact. Settings treats non-matching repository files as custom sources without clobbering them. |
| **Terminal file import racing a system restore** | `Rootfs.importBackup` increments `rootfsGeneration` under `Rootfs.access.write`, causing any in-flight `android/file-import` job to abort before publishing. |

---

## Verification Plan

### Rust Unit and Integration Tests (`kernel/store-host`, `harness/cli`)

- **Export/import round-trip**: Verify regular files, empty directories, permissions (setuid, setgid, `/tmp` `01777`), `uid`/`gid`, `mtime`, hardlinks (shared inode, single payload copy), symlinks, FIFOs, character/block devices, PAX xattrs (`user.*`, POSIX ACLs, `security.capability`), and CoW `shared` files.
- **Exclusion rules**: Confirm `/run/*`, `/dev/shm/*`, `/tmp/*`, `/etc/appine/browser`, `/var/cache/apk/*`, and `/var/cache/apt/archives/*` contents are omitted while their directory entries and permissions survive, and `/var/cache/appine/*` is preserved.
- **Validation and error paths**: Confirm `ECANCELED` on mid-stream cancellation, rejection of tar directory-over-non-directory collisions, Alpine vs Debian detection, and rejection of x86_64 binaries, symlink loops on `/bin/sh`, and unknown distros.
- **CLI round-trip** (if `--export` is added): Export a populated store with `appine-run --export`, re-import into a fresh store with `--import`, and run guest verification checks.

### Android Unit and Instrumentation Tests (`android/tests`)

- **Store swap and recovery**: Verify atomic replacement, rollback on corrupt/cancelled/unsupported archives, `rootfs.old` crash recovery, `rootfsGeneration` invalidation, and `login` reset to `auto`.
- **Service lifecycle**: Verify clean kernel shutdown before export/import, automatic restart on success/failure/cancel, `startError` export/import recovery, notification id 1 progress/redaction, and `Exit all` cancellation cleanup.
- **Privacy mode and SAF**: Verify fresh export authentication under Privacy mode, single-use ViewModel token consumption across SAF return, no replay after picker cancellation or ordinary unlock, and partial export document cleanup on cancel/error.
- **DocumentsProvider**: Verify `Rootfs.access.write` exclusion during export/swap and grant revocation after import.

---

## Suggested Implementation Order

1. **`kernel/store-host`**: Fix `import_tar_gz` directory-over-non-directory bug, add cancellation/progress hooks, implement `export_tar_gz` and `validate_imported_store`, and add unit tests (plus optional `appine-run --export`).
2. **`android/native`**: Expose `newCancelFlag` / `cancelFlag` / `freeCancelFlag`, `exportRootfs`, `importRootfsFd`, and `validateBackupStore` over JNI.
3. **`android/setup`**: Implement `Rootfs.exportBackup`, `Rootfs.importBackup`, and `Rootfs.recoverSwap` with JVM/instrumentation tests.
4. **`android/service` and `android/privacy`**: Add `BackupJob` lifecycle, wake lock, notification id 1 progress/Cancel action, and `Purpose.EXPORT_BACKUP` fresh auth.
5. **`android/settings` and `android/terminal`**: Wire Settings rows, confirmation dialogs, SAF pickers, `PendingBackupExport` handoff, `MainActivity` progress/cancel UI, and localized strings across all supported locales.
6. **Knowledge loop**: Update affected `.agents/maps/` files after implementation lands.
