# android/vt Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/vt.md` for the paired decision history (still holds pre-split decisions for `android/vtcore`; earlier decisions remain D2, D5, D6, D8, D16, D17, D32, D33, D35–D39 and D42–D49 in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 9 confirmed, 1 on-device execution residual)

## Responsibilities

Manages each terminal tab's Kotlin session (`VtSession`), kernel console and `/bin/sh` login launcher (`ConsolePty`), and main-thread OSC 52 clipboard read queue (`ClipboardReads`). Lazily opens the kernel PTY and creates/restores the native terminal on first grid sizing, runs `vt-writer`/`vt-pump`/`vt-waiter`, bridges pump callbacks onto `VtSession.Events` on main, tracks OSC 9;4 progress and OSC 7501 status records, serves primary transcripts and three-way snapshots, and enforces once-only console hangup and cross-reset clipboard generation fencing. Native terminal logic and JNI live in `android/vtcore`.

## Key types

- `VtSession` (`VtSession.kt`) — per-tab session holding `id`, `pty`, `machine`, `events`, optional `resolveAutoLogin`, `@Volatile tab`/`view`/`resolvedLogin`/`savedSnapshot`/`lastTranscript`, `clipboardReads`, `hungUp` (`AtomicBoolean`), `writer` (`ExecutorService`), `progress`, `status`, `records` (`LinkedHashMap`, max 64), and `reports` buffer.
- `VtSession.Events` — main-thread interface: `onStarted` (default no-op), `onTitleChanged`, `onBell`, `onClipboard`, `onNotification`, `onClipboardRead`, `onStatusChanged`, `onCommandFinished`, `onTmuxDetached`, `onFinished`.
- `VtSession.Progress(state, percent)` / `VtSession.Status(id, state, kind, percent, title, message)` — protocol values (`PROGRESS_*`, `STATUS_*`, `KIND_*`) and `VtSession.describe`.
- `ClipboardReads` (`ClipboardReads.kt`) — main-thread OSC 52 read queue (max 64 targets, 60 s prompt timeout) fencing local `generation` + `latestNativeGeneration`/`appliedNativeGeneration` via `Token`.
- `ConsolePty` (`ConsolePty.kt`) — kernel PTY handle (`machine`, `script`, `login`, `cwd`, optional `ConsoleTracker`, `@Volatile console`, `openedEpoch`/`closedEpoch`, `pid`).

## Public entry points

- `VtSession`: `start`, `resize`, `write`, `clear`, `reset`, `finishIfRunning`, `release`, `ownedConsoleAt`, `setCursor`, `setTheme`, `setRestored`, `showMessage`, `takeTranscript`, `takeSnapshot`, `answerClipboardRead`, `statusSeen`, `cwd`, `title`, `isRunning`, `busy`, `console`, `consoleOpen`, `login`, `resolvedLogin`, `savedSnapshot`, `tab`, `view`, `progress`, `status`, `clipboardReads`, `describe`.
- Native pump callbacks (from `vt.rs` on `vt-pump`): `onOutput`, `onTitle`, `onBell`, `onClipboard`, `onNotification`, `onClipboardReset`, `onClipboardRead` (3-arg JNI + 2-arg helper), `onProgress`, `onStatus`, `onForeground`, `onCommandFinished`, `onTmuxDetached`.
- `ConsolePty`: `start`, `waitFor`, `close`, `LOGIN_AUTO`, `LOGIN_ROOT`, `script`, `argv`, `ENVIRONMENT`.
- `ClipboardReads`: `observeNativeGeneration`, `isStale`, `isCurrent`, `resetTo`, `enqueue`, `beginPrompt`, `answer`, `denyPrompt`, `clear`.

## Data flow / lifecycle

### Construction and lazy startup

- `TerminalService.createSession` constructs `ConsolePty` and `VtSession`, applies cursor/theme, and calls `setRestored(text, snapshot, notice)`. Pre-start: `tab == 0L`, `isRunning == true`, `busy == false`, `console == -1`, `takeTranscript()`/`takeSnapshot()` return `null`, and `showMessage()` queues yellow ANSI text in `pending`.
- `VtSession.start` runs once (`started || released || hungUp`): eagerly resolves `resolvedLogin` if `LOGIN_AUTO`, calls `pty.start(cols, rows)` -> `Native.openConsole(machine, rows, columns)` (recording `openedEpoch`) + `Native.spawn(machine, console, "/bin/sh", argv, ENVIRONMENT)`, then `createTerminal` (`VtNative.restore` consuming `restoredSnapshot`, falling back on `0L` to `VtNative.create` + `VtNative.print(restoredText)`).
- If `t == 0L`, calls `hangUp()` and `exited(127)` (silent; no threads or `view?.onStarted()`). Otherwise publishes `tab = t`, fires `events.onStarted(this)`, sets native theme/cursor, prints `pending`. On `pty.start` `error != null`, prints `[$error]`, calls `hangUp()`, sets `exit = 127` directly (skipping `exited()` banner/`clearStatus`), calls `view?.onStarted()` and `events.onFinished`. Normal startup launches single-thread `vt-writer`, non-daemon `vt-pump` (`VtNative.pump`), and non-daemon `vt-waiter` (`pty.waitFor()` -> `pump.join(500)` -> `exited(code)` on main), then calls `view?.onStarted()`.

### Pump callbacks and OSC 52

- `onOutput()` runs on `vt-pump` calling `view?.postInvalidateOnAnimation()`. `onTitle`/`onBell`/`onClipboard`/`onNotification`/`onCommandFinished`/`onTmuxDetached` post to main guarded by `!released`.
- `onClipboardReset(generation)` updates `observeNativeGeneration(generation)` synchronously on `vt-pump` before posting `resetTo(generation)` to main; `onClipboardRead` drops `isStale(generation)` on `vt-pump`, checks `!released && isRunning` on main, and enqueues into `ClipboardReads` (`onClipboardRead` fired on batch start).
- `ClipboardReads` queues `<= 64` targets, starts a 60 s deadline on first entry, denies overflow immediately, pauses the deadline while `beginPrompt` dialog is open, and emits `Token`-checked OSC 52 ST replies (`vt-writer` rechecks `isCurrent(token)` and `!hungUp` before `Native.write`).

### Progress, status, actions, exit and release

- `onProgress` clears on `PROGRESS_REMOVE` and refreshes a 15 s `dropProgress` timer. `onStatus` strips Unicode bidi controls on `vt-pump` into `synchronized(reports)`, drained on main (`STATUS_EXPIRE_TRANSIENT` drops transient records, `STATUS_CLEAR` clears all or `id`/`id/*`, others LRU-evict past 64 and select urgency `blocked > error > done > working > idle`, newest wins ties); `onForeground` clears progress and queues transient expiry; `statusSeen()` clears `DONE`/`ERROR`.
- `resize` skips unchanged metrics or `tab == 0L` and writes non-empty replies; `clear()` writes `^L` on `1` and invalidates on `0`/`1`. `reset()` calls `clipboardReads.clear()` pre-lock, `VtNative.reset` (`abs` = new native generation, sign `> 0` = at prompt -> `^L`), `clipboardReads.resetTo`, `clearStatus()`, `invalidate()`, `onTitleChanged`.
- `takeTranscript()` caches `lastTranscript` (`takeLast(Tabs.MAX_TRANSCRIPT)`); `takeSnapshot()` wraps `VtNative.snapshot`. `exited(code)` idempotently clears `clipboardReads`, calls `hangUp()`, stops `writer`, clears status, prints completion prompt banner, invalidates `view`, and fires `onFinished`. `release()` clears `clipboardReads`, runs `finishIfRunning()` -> `hangUp()` (`writer.shutdownNow()` before `pty.close()`), cancels `dropProgress`, and calls `VtNative.destroy(tab)` (leaving `tab` nonzero).

## Dependencies (inbound / outbound)

### Inbound

- `android/service` (`TerminalService`, `Notifications`), `android/terminal` (`MainActivity`), `android/tabbar` (`TabBarView`, `TabListView`, `TabMarks`, `ProgressLine`), `android/vtview` (`VtView`), `android/vtcore` (`vt.rs` pump callbacks), `android/setup`/`android/settings` (`ConsolePty` constants).

### Outbound

- `android/vtcore` (`VtNative`), `android/native` (`Native` console/spawn/write/waitFor/cwd), `android/service` (`Tabs.MAX_TRANSCRIPT`, `ConsoleTracker`), `android/vtview` (`VtView`), `android/setup` (`assets/login.sh`), Android framework (`Handler`, `Looper`, `Base64`, string resources).

## Invariants and gotchas

- `ConsolePty.start(columns, rows)` swaps args for `Native.openConsole(machine, rows, columns)`.
- `ConsolePty.console` keeps its integer ID after `close()` so `ownedConsoleAt(console, epoch)` attributes late kills via disjoint `[openedEpoch, closedEpoch]`; active sends use `consoleOpen`, and `hangUp()` stops `vt-writer` before closing the console so reused IDs never receive late writes or double closes.
- `openConsole`, `spawn`, `closeConsole`, `VtNative.resize`, and `VtSession.cwd()` acquire the kernel BKL on the calling thread; `vt-writer` isolates blocked PTY writes.
- `ClipboardReads.clear()` before `VtNative.reset()` and `resetTo(abs)` after fence queued replies across local and native generations.

## Open questions

None.

## To verify

- On-device execution of `VtSession` end-to-end (real OSC 9;4/7501 output, `libghostty-vt` 1.1.0 snapshot restore, Android 12 clipboard toast; unit suite covers `ClipboardReadsTest`).
