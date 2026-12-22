# android/vtcore Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/vtcore.md` for the paired decision history (pre-split `android/vtview` and `android/vt` decisions remain in `.agents/decisions/android/vtview.md` and `.agents/decisions/android/vt.md`; older terminal decisions remain in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-16 (full mapping, 15 claims independently verified; 3 confirmed bugs + technical debt, 2 runtime/device residuals)

## Responsibilities

`android/vtcore` owns the native per-tab `libghostty-vt` 1.1.0 terminal emulator: handle/lock management, the `vt-pump` console-output loop, protocol callbacks/effects, OSC 133 shell marks and ash line-feed/command-timing tracking, `tmux -CC` detachment, Wuffs PNG decoding, terminal options/themes, app messages, clear/reset, transcripts, binary snapshots/restore settling, incremental scrollback compression, Kitty image trimming, and all 52 `VtNative` JNI entry points.

Root: `VtNative.kt` (`android/app/src/main/java/io/github/mthli/appine/`), `hosts/android/src/vt.rs`, and `hosts/android/src/vt.c` (excluding `android/vtrender`'s frame-format spec & `Frames` section, `android/vtview`'s `Input`/`Paste`/`appine_vt_focus`/`Search` sections, and `android/vtgestures`'s `appine_vt_mouse*`/Selection/Links/Taps sections). `android/vt` owns Kotlin `VtSession`/`ConsolePty` lifecycle; `android/vtrender` owns frame rendering; `android/vtview`/`android/vtgestures` own view/input/gestures.

## Key types

- `VtNative` — Kotlin `object` loading `appine` via `Native.hashCode()`, declaring 52 `@JvmStatic external` methods and 15 `const val`s (`CURSOR_*`, `GESTURE_*`, `ADJUST_*`).
- `TABS` / `Tab` — `Mutex<BTreeMap<jlong, Arc<Tab>>>` (`NEXT_TAB` from 1); `Tab` holds `id`, `machine`, `console`, `term: Mutex<Term>`, `render: Mutex<Render>`, `dirty`, `frame_dirty`, `frame_waiting`, `frame_gate` (`Condvar`), `last_output_ms`, and `title_reset_epoch`.
- `Term` / `TermGuard` — `Term(*mut AppineVt, Option<String>)` holding C terminal + Rust fallback title; `Tab::term()` returns `TermGuard` which checks `appine_vt_compress_wanted` on `Drop` under `Tab.term`.
- `Render` / `AppineVtRender` — owns `GhosttyRenderState`, row/cell/image iterators, `frame`/`extras`/`grapheme` scratch, search highlight `marks`/`marks_sent`, `placed` image list, and `FrameSnap`.
- `AppineVt` — owns `GhosttyTerminal`, dimensions, `light`/`fg`/`bg`, key/mouse encoders & events, `replies`/`text` buffers, effects (`bells`, `clipboard`/`clip`, `notified`/`note_*`, `progress*`, `statuses`, `reported_since_prompt`, `clipboard_*`), prompt/scanner state (`command_*`, `was_at_prompt`, `osc_*`, `dcs_*`, `tmux_*`, `prompt_click`, `prompt_mode`, `lf_*`), tracked gestures/mouse, `held`/`held_since`, `resize_pending`/`resize_output_at`, `password_input`, search scratch, compression flags (`compress_scheduled`/`seen`/`touched`), and `transcribed`/`snapshot`/`snapshot_seq`.
- `AppineVtEffects` / `Effects` / `StatusReport` — C/Rust effect struct (copied to owned Rust `Effects` under `Tab.term`; 7 B-header `StatusReport`s).
- `PromptState`, `FallbackTracker`, `FgCache`, `TitleSync` — prompt/alternate/mode sample, unmarked/ash fallback command tracker (`FG_PROBE_DELAYS` 15/35/75 ms), `ConsoleForegroundKey`-keyed BKL-skipping foreground cache, and epoch-gated fallback-title cache.
- `COMPRESS` / `Due` — `BTreeMap<jlong, Due>` + `Condvar` + retryable `COMPRESSOR` guard for the lazy `"vt-compress"` thread.

## Public entry points

### JNI surface and callers

All 52 `@JvmStatic external` methods in `VtNative.kt` map 1:1 to `Java_io_github_mthli_appine_VtNative_…` in `hosts/android/src/vt.rs`:

- `VtSession`: `create`, `restore`, `setTheme`, `setCursor`, `print`, `pump` (on `"vt-pump"`), `title`, `busy`, `resize`, `clear`, `reset`, `message`, `transcript`, `snapshot`, `destroy`.
- `VtView`: `frame`, `passwordInput`, `key`, `paste`, `mouse`, `mouseShiftCapture`, `focus`, `scroll`, `jumpPrompt`, `gesturePress`/`Drag`/`End`, `mousePress`/`Drag`/`Release`, `selectContext`/`Grab`/`To`/`Adjust`/`Rectangle`/`All`, `outputAt`, `selectOutput`, `selectClear`, `copy`, `link`, `promptClick`, `search`/`searchSelect`/`searchRows`/`searchEnd`.
- `VtImages`: `image`. `TerminalService`: `recentlyActive`, `dropImages`, `compressAll`. `Tabs`: `version`. `androidTest`: `atPrompt`.

### Constants

`CURSOR_BAR = 0`, `CURSOR_BLOCK = 1`, `CURSOR_UNDERLINE = 2`, `CURSOR_HOLLOW = 3`, `CURSOR_LOCK = 4`; `GESTURE_WORD = 1`, `GESTURE_LINE = 2`; `ADJUST_LEFT = 0`..`ADJUST_PAGE_DOWN = 7` (`ADJUST_RIGHT`, `ADJUST_WORD_LEFT`, `ADJUST_WORD_RIGHT`, `ADJUST_UP`, `ADJUST_DOWN`, `ADJUST_PAGE_UP`).

## Data flow / lifecycle

### Opening, restoring and destroying a tab

`create` and `restore` resolve `machine(handle)` (`IOException` if stopped), clamp `cols`/`rows` to `1..=65535` and `cellWidth`/`cellHeight` to `>= 1`. `register` wraps `raw` in `Term` before `appine_vt_render_new()`, sets `dirty = false`, `frame_dirty = true`, and inserts into `TABS`. Lookups clone `Arc<Tab>` under `TABS`; kernel calls resolve `Arc<Machine>` per call so stale tabs never pin old stores. `destroy` removes from `TABS` and drops outside `TABS`.

### Terminal options, themes, PNG decoding and callbacks

`wrap()` runs `pthread_once(&sys_once, install_sys)`, resizes, enables `TRACK_LAST_CELL`, and sets callbacks/options: `10,000` lines / `10 MiB` scrollback, dark defaults (`#ffffff`/`#000000`; `setTheme` switches light Catppuccin Latte `#4c4f69`/`#eff1f5` + 16 `LIGHT_ANSI` + generated cube via `pthread_once` `init_light_palette` with `harmonious = false`, returning any mode 2031 report), mode 2027 grapheme clustering on, blinking cursor on (`setCursor` updates defaults), `32 MiB`/screen Kitty storage (direct data only; file/shm disabled), Glyph Protocol off, `TERMINFO_NAME = "xterm-256color"`, DA1 VT220, DA2 1/1/0, DA3 0, XTVERSION `"appine"`, `64 KiB` continuation cap, `1 MiB` Kitty clipboard write cap, `16 B` unknown OSC/APC cap. `install_sys` installs Wuffs `decode_png` (rejecting 0 dims or `> 32 MiB` RGBA) and `on_log` / `on_unknown_sequence` (shared 20 lines/s cap; unknown logs only OSC decimal prefix, APC first alpha byte, or `"(unnamed)"`). `Render` sets `overscan = {above = 0, below = 1}`.

### Console output, frame pacing and effects

- `pump` loops on a 64 KiB buffer calling `Machine::read_console_run_state` (`FG_PROBE_DELAYS` `[15, 35, 75] ms` when `probe_step < 3`, else blocking). Non-empty runs update `last_output_ms` and feed in `Tab::feed_run`: bg runs feed in one hold; fg runs feed in 8 KiB `PUMP_FEED_CHUNK` slices, draining `vt->replies` pre-unlock and yielding up to `8 ms` (`FRAME_YIELD_TIMEOUT`) on `frame_gate` when `frame_waiting` is set (`FrameWait`).
- `VtNative.frame` swaps `frame_dirty` false lock-free (`null` if `!full && !was_dirty`), clears `dirty`, locks `render` then `FrameWait` + `term`, clears `frame_waiting` and signals `frame_gate` before `appine_vt_frame_begin`, runs `appine_vt_frame_end` under `render` alone, and re-arms `frame_dirty` on `FLAG_SEARCH_PENDING | FLAG_OUTPUT_PENDING` (`0xc0`) or `animation_ms > 0`. On mode 2026, `on_render_hold` sets `held`/`held_since`; `frame_begin` forces holds `> 1 s` off and freezes `render->state` while held (`FLAG_SKIP_ROWS` only on dimension mismatch). `resize_pending` clears in `frame_begin` after a feed, `>= 32 ms` quiet, `VT_GROUND`, and `!held`.
- After `feed_run`, `pump` writes all replies via `Tab::write`, skips `console_foreground_process` when `at_prompt || mode == PROMPT_FULL`, else resolves via `FgCache` (`ConsoleForegroundKey` match or timeout), drops `Machine`, updates `FallbackTracker` + `TitleSync` (`Tab::title_reset_epoch`), and delivers callbacks in order: `onOutput` (on `dirty` `false->true`), `onTitle`, `Effects::deliver` (`onBell`, `onClipboard`, `onNotification`, `onProgress`, `onStatus*`, `onClipboardReset`, `onClipboardRead`, `onCommandFinished`, `onTmuxDetached`), fallback `onCommandFinished(false, 0, ms)`, `onForeground` (report-free data run with changed/missing `fg_pgrp`). `VtNative.print` feeds as fg and drains effects (keeping `title_changed` for next data run).

### Shell marks, tmux detachment and report expiry

- `appine_vt_feed` calls `ghostty_terminal_vt_write_until` on OSC/DCS starts/ends (bulk fallback clears `osc_open`/`dcs_open`/`tmux_control`). `osc_ended` (`<= 64` B, uncancelled) handles `52;<cp>;?` (`p`/`s` else `c`; RIS in `on_reset` bumps `clipboard_generation`, clears `clipboard_reads`, sets `clipboard_reset`) and primary-screen `133;A` / `133;P` (`click_events=1/2`, `cl=line/m/v/w`, `appine_lf=output`).
- On armed ash prompts (`APPINE_PROMPT_ASH`), fg LFs outside OSC/DCS after `< 2` fg CRs disarm and emit `\x1b]133;C\x1b\\` when `appine_vt_at_prompt(vt)` holds (suppressing duplicate `command_start` via `lf_marking`, leaving `was_at_prompt -> !at_prompt` to start timing); bg output when `lf_armed && !osc_open && !dcs_open && appine_vt_at_prompt(vt)` brackets output with `OUTPUT_START` and (if still outside OSC/DCS) `INPUT_RESUMED_SAME_ROW`/`INPUT_RESUMED`. The chunk first completing 5-byte DCS header `"1000p"` reserves 1 B in `replies`, arms `tmux_control`, and sends `\r`; ST sets `tmux_detached` (CAN/SUB suppresses). `expire_reports` clears progress + emits `STATUS_EXPIRE_TRANSIENT` (`255`) at `COMMAND_END` or primary `PROMPT_START` when `reported_since_prompt`. `atPrompt` checks primary prompt/input; `busy` returns false there, true on alternate/`PROMPT_FULL`, else checks `console_foreground_process` outside `Tab.term`.

### App messages, clear and reset

`write_own` calls `cancel_sequence` (`CAN` if off `VT_GROUND`, clearing `osc_open`/`dcs_open`/`tmux_control`), preserves `replies.len`, and calls `changed`. `message` returns false on alternate; on primary inserts 1..`height - 1` yellow lines above cursor row. `clear` returns `-1` on alternate/missing; `1` at prompt (ED 2 + ED 3 + scroll bottom); `0` otherwise (ED 3 + DL + Kitty screen/unplaced delete + scroll bottom). `reset` cancels sequence, calls `ghostty_terminal_reset`, clears `held` + prompt state + `Term.1` (bumping `title_reset_epoch`), increments `clipboard_generation`, and returns signed 63-bit generation (`> 0` iff previously at prompt).

### Transcripts, snapshots, compression and image trimming

- `changed` invalidates `transcribed`, sets `SNAPSHOT_STALE`, and bumps `snapshot_seq`. `transcript` (primary only; `null` on alternate/unchanged/error, `""` empty) tries `format_transcript_tail` (`256 Ki` UTF-16 tail) before full `format_plain`, setting `compress_touched`.
- `snapshot` sets `compress_touched`, encodes `STALE` up to `16 MiB`, copies to JNI `byte[]`, frees native buffer, and calls `appine_vt_snapshot_committed` (`STALE -> TAKEN` iff `snapshot_seq == seq`). `restore` enables `COMPRESS_HISTORY` + `32 MiB` Kitty limit, decodes, then `settle` sends CAN, DECRST 1049, DECSTR, mode resets, `?1007h`, `>0s`, `<99u`, OSC 8/0/22 resets, OSC `133;C`, conditional `\r\n`, ED 0, clears selection, scrolls bottom.
- Incremental compression schedules via `TermGuard::drop` -> `appine_vt_compress_wanted` -> `compress_later` (`250 ms` idle, max `5 s` wait, `1 ms` idle / `25 ms` active step; skips locking if `frame_waiting`; shrinks `vt->text > 64 KiB` on finish). `compressAll(exclude)` locks `tab.term` directly; `dropImages` temporarily sets Kitty storage to `4 MiB` then `32 MiB`.

## Dependencies (inbound / outbound)

### Inbound

- `android/vt` (`VtSession`, `ConsolePty`), `android/vtview` (`VtView`), `android/vtgestures` (`VtView` gestures/selection/links/taps), `android/vtrender` (`VtImages`), `android/service` (`TerminalService`, `Tabs`), `android/tests`.

### Outbound

- `android/native` (`machine()`, `string()`, `throw()`, `guarded!`, stderr-to-logcat); `kernel/tty` via `Machine`; `android/build` (`libghostty-vt` 1.1.0 + Wuffs `wuffs-v0.4.c`); NDK `libjnigraphics` (`AndroidBitmap_*`); `android/setup` (guest OSC 133 hooks); `VtSession.on*` JNI callbacks on `vt-pump`.

## Invariants and gotchas

- **Lock order**: `Tab.render` -> `Tab.term` -> `COMPRESS` / `frame_gate`. `FrameWait::drop` clears `frame_waiting` and signals `frame_gate` once `frame` holds `Tab.term`; `vt-pump` waits unheld; `compress_step` returns 1 ms early if `frame_waiting`; `vt-compress` / `compressAll` lock `tab.term` directly (avoiding `TermGuard::drop` self-scheduling); `busy` / `passwordInput` drop `Tab.term` before calling `Machine` (BKL); `image` locks `AndroidBitmap_lockPixels` outside `Tab.term`.
- Every terminal/viewport mutator (`feed_run`, `setCursor`, `setTheme`, `print`, `passwordInput`, `resize`, `scroll`, `jumpPrompt`, `gesture*`, `mouse*`, `select*`, `search*`, `clear`, `reset`, successful `message`, `dropImages`) must call `tab.mark_frame_dirty()`.
- Any mutation of `Term.1` outside `TitleSync::sync` must bump `Tab::title_reset_epoch` under `Tab.term`.
- `RawEffects`/`AppineVtEffects` layout, `STATUS_HEADER_BYTES` (7 B), and 63-bit `clipboard_generation` masking must match between C and Rust; text pointers are copied under `Tab.term`.
- Any path reading cold scrollback must set `vt->compress_touched = true`; any text mutation bypassing `appine_vt_feed` must sync OSC/DCS/tmux scanners and `changed()`. Non-serialized options/callbacks must be reinstalled in `wrap()` after restore.

## Confirmed bugs / technical debt

- Unmarked shells (`dash`, `mksh`, `tcsh`, `elvish`, `ash` with overwritten `PS1`) lack prompt jumps/output selection/taps; fallback sampling can miss short commands and lacks exit codes/remote `ssh` boundaries.
- ENQ, CSI 21 t, CSI 8 t, DECRQCRA unanswered; XTCHECKSUM ignored; OSC 5522 reads refused and Kitty paste events unavailable.
- Unused Ghostty features & unset hooks/limits (VT/HTML formatting, memory/error queries, OSC 133 command/error text, KAM, standalone parsers/encoders, WASM/JSON, X11 colors, stepped decode, Option-as-Alt, manual title/dir setters; unset OSC 7, resize pull scrollback, APC limits, `getrandom`); missing embedding features (mode 2033, native password flag, OSC 72 DnD, OSC 66/99/hierarchical contexts, full tmux control mode).
- `appine_vt_snapshot_committed` marks `SNAPSHOT_TAKEN` after JNI `byte[]` copy succeeds, before `Tabs.writeSnapshot` writes disk (disk failure blocks retry until next terminal change).
- `appine_vt_message` returns `true` on primary even on a 1-row grid (where `\n` scrolls) or outside scrolling margins where Ghostty ignores `IL`.
- Ash's bg-output wrapper (`aside`) checks only `!vt->osc_open && !vt->dcs_open`, so unfinished CSI, APC, or UTF-8 can be split by synthetic OSC 133 marks.

## Open questions

None.

## To verify

- On-device interactive zsh / Debian bash / fish 4.6 / nushell 0.104 marks and `sudo`/`passwd`/`ssh`/`doas` password prompts on 4 KiB and 16 KiB-page devices.
- Idle mode 2031 program receiving live `setTheme` report, light Catppuccin Latte readability on device, heavy continuous output frame pacing (`PUMP_FEED_CHUNK`/`frame_gate`), Android 14+ `dropImages` under Kitty streams, tmux > 3.7c, Glyph Protocol fallback, and snapshot restore across 1.0.0 -> 1.1.0.
