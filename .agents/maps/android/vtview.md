# android/vtview Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/vtview.md` for the paired decision history (pre-split decisions from `android/terminal` are D5, D7, D9, D16, D17, D25, D30–D32, D34, D36, D37, D40, D41, D43 and D46–D48; keeps pre-split decisions for `android/vtrender` and `android/vtgestures`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 2 partial corrected, 1 device-test residual)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: restored frame background callbacks while retaining renderer and resize guards)

## Responsibilities

Owns `VtKeys` and the non-gesture/non-scrolling lifecycle, grid sizing, frame application, height-shrink preview, keyboard/IME/paste/focus handling, search, and OSC 133 prompt jumps of `VtView`, plus `hosts/android/src/vt.c`'s Input, Paste, `appine_vt_focus`, and Search sections. Touch/mouse gestures, pixel scrolling/flings, selection handles/menu, links, and prompt taps belong to `android/vtgestures`; frame encoding/rendering to `android/vtrender`; native handle lifecycle and `vt.rs` to `android/vtcore`.

## Key types

- `VtView` (`VtView.kt`) — terminal `View` holding `VtScreen`, `VtImages`, `VtRenderer`, `session`/`tab`, `fontPx` (default 12 dp, clamped 6–32 dp), `fillWide`, `englishKeyboard`, `full`/`hasFrame`, `ResizePreview.{Hardware,Software}` (`resizePreviewUntil`), timers (`blinkTick`, `passwordCheck`, `animationTick`, `lastBell`), `Connection`/`imeConnection`/`preedit`/`monitorCursor`/`cursorAnchorTick`, `windowFocused`/`focusedSession`, `pasteQuestion`, and search/match-mark state.
- `VtView.Host` — activity bridge: `onGrid`, `onInput`, `onFocus` (defaults to `onInput`), `onZoom`, `ctrl`/`alt`/`shift`, `modifiersUsed`, `onLink` (`android/vtgestures`), `onSearchCount`.
- `VtView.Connection` — `BaseInputConnection` maintaining `sent` (`StringBuilder` mirroring committed `editable` prefix before composing span), `pendingDeletes`, and `batchDepth`.
- `VtKeys` (`VtKeys.kt`) — stateless Android `KeyEvent.KEYCODE_*` -> `GhosttyKey` (`of`, returning 0 unmapped), `ACTION_*`, `MOD_*`, `isModifier`, `mods`.

## Public entry points

- Kotlin: `VtView(context, host)`, `session`, `altScreen`, `attach`, `onStarted`, `setFontSize`, `setFillWide`, `setEnglishKeyboard`, `press`, `type`, `search`, `searchStep`, `endSearch`, `jumpToPrompt`, `bell`, standard `View` overrides (`onSizeChanged`, `onDraw`, `computeVerticalScroll*`, focus/visibility/key/IME overrides), and `VtKeys`.
- C (`hosts/android/src/vt.c` via `vt.rs`/`VtNative`): `appine_vt_key`, `appine_vt_paste`, `appine_vt_focus`, `appine_vt_search`, `appine_vt_search_select`, `appine_vt_search_rows`, `appine_vt_search_end`.

## Data flow / lifecycle

### Attach, sizing, height-shrink preview and draw/apply

- `attach(s)` no-ops if `s === session`; else delivers focus-out if `windowFocused`, dismisses `pasteQuestion`, clears resize preview, ends search, detaches old `session.view`, finishes floating `ActionMode`, ends active native gesture, cancels timers/cursor anchor, resets/restarts IME if switching/detaching/active, clears hover/scroll/selection, calls `dropImages()`, binds `s.view`, resizes/focuses `s`, updates blink, sets `full = true`, and invalidates.
- `onSizeChanged`: on height-only shrink (`!selected`, `!searching`, `atBottom`, `hasFrame`, grid rows drop), captures clipped `ResizePreview.Hardware` (`RenderNode`) or `Software` (`Bitmap`) for 200 ms; else clears preview. `regrid()` resizes `renderer`, clears `hasFrame`, resets `scrollPx`, sets `full = true`, notifies `session.resize` + `host.onGrid`.
- `onDraw` takes `VtNative.frame(tab, full)` (restoring `full` if null) and runs `apply(frame)`. While `resizePreview` is live and draws, returns early after posting invalidation. `apply` rejects dimension mismatches or `outputPending` frames during `resizePreview` (re-setting `full = true`); when `!skipRows`, polls 200 ms `passwordCheck` on `CURSOR_LOCK`, restarts IME when `imePassword` flips, syncs scroll/search/cursor-anchor/blink, and on `skipRows` returns early after re-setting `full = true` (preserving images/cursor/`hasFrame`). Otherwise takes `VtImages`, arms `animationTick`, updates `VtRenderer.takeRows`, and sets `hasFrame = true`.
- Non-visible `onWindowVisibilityChanged` clears preview, timers, and `dropImages()`; `VISIBLE` sets `full = true` and invalidates.

### Hardware keys, extra keys, IME and Connection

- `onKeyDown` updates hover mods, skips `systemKey` (except `KEYCODE_MENU`), handles lone modifiers (`VtKeys.isModifier`) without extra mods, checks shortcuts (`PASTE`/`Ctrl+Shift+V`, `COPY`/`Ctrl+Shift+C`, Shift+nav selection via `selectAdjust`), sends unmapped printable text (no Ctrl/Alt) via UTF-8 `input()`, and encodes mapped/Ctrl/Alt keys via `appine_vt_key` (`ghostty_key_encoder_set_from_terminal`, 128 B cap); `KEYCODE_DEL` notifies `onExternalBackspace()` when unmodded with empty preedit. `onKeyUp` emits `ACTION_RELEASE` with hardware mods only via `send()` (keeps selection). `type` routes single-codepoint chars with active extra mods via `KeyCharacterMap.VIRTUAL_KEYBOARD`, else resets IME and writes UTF-8 (`\n -> \r`).
- `onCreateInputConnection` configures `NO_SUGGESTIONS`/password + `NO_PERSONALIZED_LEARNING`, disables fullscreen extract UI, optionally sets `hintLocales` to `Locale.ENGLISH`, and starts with 0 selection and empty preedit.
- `Connection` batches edits, intercepts `Privacy.locked`, lone `"\n"`, embedded `\n`/`\r`/ESC (`paste`), and armed extra mods in `handleSpecialCommit` before editing `editable`; tracks `deleteSurroundingText*` excess in `pendingDeletes`; `sync()` diffs surrogate-safe prefix vs `sent`, guards multi-line/control input via `needsPasteCheck`, trims `sent`/`editable` past `MAX_IME_BUFFER = 512`, updates `preedit`, calls `updateSelection`, and pushes/throttles `CursorAnchorInfo` (100 ms idle, immediate composing).

### Paste, focus, search and prompt jumps

- Clipboard ops check `Privacy.locked`. `VtNative.paste(tab, text, false)` runs `appine_vt_paste`; `null` opens `showPrivate()` `confirmPaste` dialog (`truncatePreview(text, 300)`, "Paste as is", optional "Drop trailing newlines" when trimmed text succeeds cleanly).
- `appine_vt_focus` checks `GHOSTTY_MODE_FOCUS_EVENT` and encodes focus transitions into a 16 B stack buffer sent via `host.onFocus` on attach/focus/detach.
- `search(needle)` sets `searching = true` and calls `appine_vt_search` (skips alloc when null + empty needle). `apply` animates `searchPending`, notifies `onSearchCount`, and refreshes `searchRows` (`appine_vt_search_rows` reads page headers without decompressing cold pages) for `drawMatchMarks` along the scrollbar. `jumpToPrompt(delta)` stops flings, clears `scrollPx`, sets `stepFrom`, and invokes `VtNative.jumpPrompt` (owned by `android/vtcore`).

### Accepted frame backgrounds

`VtView.Host.onBackgroundColor(color)` is a default callback. An accepted frame background
change invokes it after renderer row invalidation; `onDraw` applies the frame before clearing
its margins with the accepted background. Dimension/output-pending rejection and software/
hardware resize previews remain in force, so rejected frames do not recolor activity chrome.

## Dependencies (inbound / outbound)

### Inbound

- `android/terminal` (`TerminalLayout`, `MainActivity`), `android/vt` (`VtSession.view`), `android/vtgestures` (shared `VtView` scroll/selection/link methods), `android/vtcore` (`vt.rs` locking, `vt.c` resize/free `search_reselect`), `android/vtrender` (`appine_vt_frame`).

### Outbound

- `android/vtgestures` (`drawHandles`, `showMenu`, `scrollWay`, `updatePointer`, `settle`, `hoverModifiers`, `clearSelection`), `android/vtrender` (`VtScreen`, `VtImages`, `VtRenderer`, `VtFrame`), `android/vt` (`VtSession`), `android/vtcore` (`VtNative`, `vt.c` helpers), `android/terminal` (`VtView.Host`, `Ui.kt`), `android/privacy` (`Privacy.locked`, `FLAG_SECURE`), `libghostty-vt`, Android framework (`InputMethodManager`, `ClipboardManager`, `OverScroller`, `RenderNode`, `CursorAnchorInfo`).

## Invariants and gotchas

- `hasFrame` is decoupled from `full` so full repaints do not disable shrink previews; rejected frames (`outputPending`, `skipRows`, size mismatch) re-set `full = true` because native dirty flags were consumed.
- `appine_vt_key` validates `ghostty_key_event_set_action` and `ghostty_key_event_set_key` before encoding so invalid inputs never re-emit the previous reused event; `appine_vt_paste` relies on `vt.rs` draining `vt->replies` before every unlock so `take_replies()` returns only paste output.
- `Connection` intercepts special input pre-mutation and uses `updateSelection` rather than `restartInput` on ordinary resets so floating keyboards remain open.
- `onDetachedFromWindow` clears blink state directly (`isAttachedToWindow` is still true inside the callback) and omits `dropImages()`; `search("")` sets `searching = true` without native allocation.
- `VtKeys.kt` hardcodes Ghostty 1.0+ key constants (`2026-11-23`).

## Open questions

None.

## To verify

- On-device behavior of shrink previews with third-party IMEs, `hintLocales` outside Gboard, CJK floating candidates, bell haptics, hardware keyboards, and paste dialog accessibility scaling.
