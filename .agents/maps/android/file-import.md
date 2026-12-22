# android/file-import Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/file-import.md` for the paired decision history (pre-split decisions D4 and D62 stay in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-17 (full refresh: 9 claims independently verified — 9 confirmed, 0 partial, 0 refuted)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: retired the picker, worker, controls and tests in favor of host storage)

## Responsibilities

Retired component. `TerminalFiles.kt`, its picker/result UI, import/cancel tab control,
localized importer strings and `TerminalFilesTest` are removed. Linux programs access
host-backed `/sdcard` and `/storage/emulated/0`; Settings manages Android authorization.
Historical decisions remain in `.agents/decisions/android/file-import.md`.

## Key types

None active.

## Public entry points

None active.

## Data flow / lifecycle

File commands use `kernel/fuse`'s host server and `android/native`'s startup attachment.
Backup and diagnostic file pickers remain independent.

## Dependencies (inbound / outbound)

### Inbound

None active.

### Outbound

None active.

## Invariants and gotchas

The DocumentsProvider remains separate and browses the guest store rather than host mounts.
The registry retains this historical module ID for its decision records.

## Open questions

None.
