# Terminal view (android/vtview) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/vtview"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Decisions on the terminal view made before android/vtview was split from android/terminal keep their `android/terminal` tags and live in `.agents/decisions/android/terminal.md`: D5, D7, D9, D16, D17, D25, D30–D32, D34, D36, D37, D40, D41, D43 and D46–D48.

## Active

### D1: android/vtview owns view lifecycle, frames, input, IME, paste, focus and search
- **What**: android/vtview owns `VtKeys.kt`, `VtView.kt`'s lifecycle, grid sizing, frame orchestration, height-shrink preview, cursor/password timers, input/IME, paste, focus, search and `jumpToPrompt`, and `vt.c`'s `Input`, `Paste`, `appine_vt_focus` and `Search` sections, while touch/mouse gestures, scrolling, selection, links and prompt taps belong to `android/vtgestures` and rendering to `android/vtrender`.
- **Why**: `android/vtview.md` reached 44,516 B (overflowing one read with line numbers), with gestures and selection alone taking 15.6 KB.
- **Tradeoffs**: `VtView.kt` is shared across `android/vtview` and `android/vtgestures`, pre-split gesture/rendering decisions stay here, sessions stay in `android/vt`, and native terminal state/JNI stay in `android/vtcore`.
- **Watch out**: Keep frame-header mode/scroll/selection fields, full-frame requests, image lifetimes, search coordination and resize-preview dismissal aligned across `android/vtview`, `android/vtgestures` and `android/vtrender`; the `2026-12-16` full refresh (`f4140be4`) verified 10 claims (2 partial corrected) with one device-test residual under `To verify`.
- **Source**: d42013d (files since added by 49e8b08, D3); 9015b244, 81f60bef; d053be24; 39e55b4b; 02dfe2ec; f4140be4

### D2: The view drops its image bitmaps while its window is hidden
- **What**: `onWindowVisibilityChanged` calls `dropImages` when the window is not visible, and the next frame finds the placements' pictures missing, copies them from libghostty-vt and asks for a full frame, while `dropImages` now discards row display lists (D13).
- **Why**: The view's copies of the shown tab's images stayed in memory while the app was in the background, where nothing draws them and libghostty-vt still holds the pixels.
- **Tradeoffs**: Coming back from Settings, another app or the background copies every placed image again (one memcpy each) and repaints the screen once.
- **Watch out**: libghostty-vt's own images are cut only under memory pressure before Android 14 (android/vt D3), so on newer versions they stay until their tab closes.
- **Source**: e9caf75; e98ff62c

### D3: Frames, the screen mirror, drawing and images are classes of their own beside `VtView`
- **What**: `VtFrame` (an inline class over the frame buffer with named header fields, placements and row copying, named by vt.c as the frame's reader), `VtScreen` (the cells, selected columns, default colours and cursor), `VtRenderer` (the paints, cell metrics, backing bitmap and all drawing, with the cell constants) and `VtImages` (the placements and bitmaps) own their state, while `VtView` keeps the interaction code (selection, gestures, scrolling), reads cols, rows and cell sizes through getters and writes the cursor and default colours from the frame header into `VtScreen`.
- **Why**: `VtView.kt` held the frame format's offsets, the screen mirror, the paints and every draw call next to the input and gesture code, so neither side could be read on its own.
- **Tradeoffs**: `VtView` is still about 2100 lines, the interaction half, which stays coupled to its own state, and the frame header is read through accessors instead of inline offsets.
- **Watch out**: A frame format change now touches `VtFrame` and vt.c (android/terminal D5), and the drawing path moved with its locals hoisted (screen arrays read once per row), so a slowdown would show in the appine-vt frame statistics.
- **Source**: 49e8b08

### D4: Each search change forces a count notification

- **What**: VtView.search resets searchTotal to -1 so the next frame reports even an unchanged zero-match count.
- **Why**: A first unmatched query otherwise left the count blank.
- **Tradeoffs**: There is one extra count callback per query change, with the old count visible until the frame.
- **Watch out**: A frame preceding library search progress can briefly report the prior count before correcting it.
- **Source**: 5e1f851d; 20137e4c; d053be24; 39e55b4b

### D5: View members follow their event flows and frame logging is removed

- **What**: VtView groups metrics, frames, cursor, focus, input/IME, clipboard, selection, touch, mouse and scrolling, shares an inputMethod getter and removes frame statistics while renderer helpers follow drawing order.
- **Why**: Following an event required jumps between unrelated sections.
- **Tradeoffs**: The large file and gesture properties remain, and frame timing now needs a profiler or temporary logging.
- **Watch out**: Kotlin gesture/scaler initializers must remain after the state they read.
- **Source**: aaa1e7d5; 20137e4c; d053be24; 39e55b4b

### D6: Prompt taps cross rows broken by ash

- **What**: With the ash option enabled, non-soft-wrapped continuation rows without prompt cells count as the same input line in either direction.
- **Why**: Taps on later rows of long ash commands previously did nothing.
- **Tradeoffs**: PS2 prompts remain separate lines and other shells need their own declared behavior.
- **Watch out**: Arrow counts were tested with the host program rather than touch input; background-output limitations remain in android/vt D6.
- **Source**: a809c5a8; 20137e4c; d053be24; 39e55b4b

### D7: Clipboard and delayed input obey the shared privacy gate

- **What**: Copy and paste reject locked access, preview dialogs use protected windows and MainActivity checks authorization again at the final input sink. Both paste actions recheck dialog identity, session, terminal and privacy, and detach dismisses the preview.
- **Why**: A visible shield alone cannot prevent queued IME or dialog callbacks from sending input.
- **Tradeoffs**: Operations while locked or without a resumed page are discarded instead of replayed.
- **Watch out**: Every new clipboard/input path and delayed callback must retain the final checks.
- **Source**: f61072f3; d053be24; 39e55b4b, d10f2973

### D8: IME replacement and completed composition use the checked commit path

- **What**: `replaceText` (now shadow-buffer diffed under D14), finished composition and IME paste actions run unsafe-paste checks, treating LF/CR/ESC as paste risks except lone LF as Enter and offering trailing-CR/LF removal only for a nonempty safely encoded remainder.
- **Why**: Replacement and composition paths could delay clipboard delivery or bypass unsafe-paste confirmation.
- **Tradeoffs**: Safe pastes stay immediate and optional-action validation encodes without sending, while committed-text replacement now diffs through the shadow buffer (D14).
- **Watch out**: Recheck privacy and terminal modes when the user acts; real Gboard suggestions/history, other IMEs and older Android versions still need end-to-end device coverage.
- **Source**: 6f5be4da; d053be24; 39e55b4b; 9de434e3

### D9: Paste previews style only the inserted command as monospace

- **What**: The bounded preview uses shared monospaceMessage with span-preserving localized ^1 substitution.
- **Why**: Commands should remain visually distinct from explanatory text, as imported paths do.
- **Tradeoffs**: Templates must use TextUtils placeholders and long lines still wrap.
- **Watch out**: Preserve the placeholder and spans in future translations without changing paste authorization or encoding.
- **Source**: 165b5f99; d053be24; 39e55b4b

### D10: Height shrink briefly preserves the last painted frame

- **What**: Same-width row shrink at the bottom without selection/search preserves a clipped preview (hardware `RenderNode` or software bitmap fallback under D13) until settled output or 200 ms, retaining subrow previews, requesting full rows after skipped frames and clearing on interaction or lifecycle changes.
- **Why**: Old rows can shift visibly before a CLI redraw arrives.
- **Tradeoffs**: A temporary preview delays resized display briefly, while width changes, growth and interactive history render immediately.
- **Watch out**: Track painted state independently of full-frame requests; slow redraws can exceed the deadline and vendor IME interruption coverage remains limited.
- **Source**: 2e73a06a; 39e55b4b; e98ff62c

### D11: The system selection menu inherits the terminal night override

- **What**: The existing TYPE_FLOATING selection menu uses MainActivity's pinned night configuration for its surface, text and ripple colors.
- **Why**: Selection needs consistent colors without replacing system interaction.
- **Tradeoffs**: The OS still determines layout and appearance.
- **Watch out**: Verify OEM/version differences and menu reopening after system dark-mode changes.
- **Source**: 4c639565; 39e55b4b

### D12: Attach and focus transitions target the correct terminal and IME

- **What**: Reset transient composition on detach or switch, gate blinking on a live tab, and track window focus and the focused session to route paired mode-1004 events.
- **Why**: A newly current session could receive the preceding session's focus or input state.
- **Tradeoffs**: The view retains session-specific focus bookkeeping.
- **Watch out**: Handle window detach as well as tab switches.
- **Source**: 6f2776f3, 3a90a0ef, ae1e05e0

### D13: Height-shrink previews, image drops, and in-place repaints target `RenderNode` display lists

- **What**: `VtView` encapsulates height-shrink snapshots in `ResizePreview` (`Hardware(RenderNode)` referencing prior row nodes when hardware-accelerated or `Software(Bitmap)` otherwise, guarding `c.isHardwareAccelerated` on draw), discards row display lists in `dropImages()` on tab switch and window hide, and invalidates cached rows in place via `renderer.invalidateRows()` on default-color changes and `images.take()` arrivals.
- **Why**: Backing-bitmap assumptions in height-shrink previews, window-hide image drops, and late-image or color repaints would break on software canvases or retain stale image bitmaps under `RenderNode` rendering.
- **Tradeoffs**: Adds a dual-mode `ResizePreview` wrapper for off-window software tests and allocates fresh row nodes on `resize()` so an active hardware preview's child references remain valid until cleared.
- **Watch out**: Hardware height-shrink previews during real IME inset animations and mixed hardware/software draw transitions still need verification on a device or emulator.
- **Source**: e98ff62c

### D14: IME input keeps a bounded shadow buffer to diff replacements cleanly

- **What**: `VtView` retains the unbroken IME input run in `editable` (capped at `MAX_IME_BUFFER = 512` chars on whitespace when not composing) mirrored by `sent`, defers syncing across batch edits, diffs the committed prefix into `KEYCODE_DEL` plus UTF-8 bytes in one `input()` write, reports selection and composing offsets, and resets the buffer without `restartInput` on non-IME keys, Enter, paste, prompt clicks, and `altScreen` changes while still guarding `Privacy.locked`, lone `\n`, unsafe pastes, and armed extra-key modifiers first.
- **Why**: Clearing `editable` after every commit and ignoring `replaceText` offsets caused Gboard suggestion taps, Backspace undo-commit re-compositions, and selection deletions to append onto already-sent terminal text instead of replacing it.
- **Tradeoffs**: `getTextBeforeCursor` now exposes the current unbroken IME run, and omitting `restartInput` on Enter preserves Gboard's cross-Enter Undo history so floating keyboards on foldables and tablets do not collapse.
- **Watch out**: Third-party keyboards, physical devices, and Gboard clipboard-history chips remain unverified end to end, and terminal programs that ignore or reinterpret `KEYCODE_DEL` cannot undo already-sent bytes.
- **Source**: 9de434e3

### D15: Default English keyboard hints `Locale.ENGLISH` without forcing ASCII

- **What**: `VtView` adds `englishKeyboard` (default `false`) and `setEnglishKeyboard(on)` that ignores unchanged values, resets `imeConnection` and restarts input on change, and sets `outAttrs.hintLocales` to `LocaleList(Locale.ENGLISH)` without `IME_FLAG_FORCE_ASCII` while preserving `imePassword` flags.
- **Why**: Multilingual users want the keyboard to open in English for terminal commands without blocking manual switching to CJK or other scripts.
- **Tradeoffs**: Third-party IMEs that ignore `EditorInfo.hintLocales` do not switch automatically, and Gboard requires an enabled English language pack.
- **Watch out**: Real-device behavior across Gboard, Samsung Keyboard, and third-party CJK IMEs (including split-screen toggling mid-composition) still needs verification.
- **Source**: 30970360

### D16: Cursor-anchor IME updates are deferred out of `onDraw` and coalesced when idle

- **What**: `VtView.apply(frame)` schedules `updateCursorAnchor()` via `scheduleCursorAnchor()`, posting immediately while `preedit` is non-empty, coalescing to 100 ms (`CURSOR_ANCHOR_MS`) when not composing while reusing `anchorLocation` and `anchorMatrix`, and cancelling pending callbacks on attach, detach, hide, or monitor disable.
- **Why**: Synchronous `updateCursorAnchor()` calls inside `VtView.onDraw()` triggered per-frame Binder IPC and matrix/array allocations whenever an IME enabled `CURSOR_UPDATE_MONITOR` during scrolling output.
- **Tradeoffs**: Non-composing cursor-anchor updates lag cursor movement by up to 100 ms during rapid output, while `CURSOR_UPDATE_IMMEDIATE` requests and `setPreedit` remain synchronous.
- **Watch out**: Third-party CJK IMEs with floating candidate windows under rapid output still need physical-device verification.
- **Source**: 870c9810

### D17: Visibility restore forces a full frame, `skipRows` preserves cached state, `drawHandles` exits early, and paste previews avoid surrogate splits

- **What**: `VtView` sets `full = true` in `onWindowVisibilityChanged(VISIBLE)`, preserves images, cursor, and `hasFrame` when `frame.skipRows` is set, returns early in `drawHandles` before allocating when no handles are active, and truncates paste previews with surrogate-safe `truncatePreview`.
- **Why**: Returning to visibility needed a full frame to reload dropped `VtImages`, `skip_rows` frames cleared cached images and broke `resizePreview`, `drawHandles` allocated an empty list every draw, and naive paste-preview truncation could split surrogate pairs.
- **Tradeoffs**: None beyond keeping the `skipRows` guard aligned with `VtFrame` and `vt.c`.
- **Watch out**: Minimal risk; note `drawHandles` lives in `android/vtgestures`'s selection section of `VtView.kt`.
- **Source**: 0dbe5b03

## Superseded
- ~~D1 ownership of frame encoding, mirrors, drawing, images, glyphs and fonts~~ → replaced by **D1** in 9015b244 (2026-11-14)
- ~~D1 ownership of touch/mouse gestures, scrolling, selection, links and prompt taps (d42013d, 9015b244)~~ → replaced by **D1** and android/vtgestures **D1** in 02dfe2ec (2026-11-22)
- ~~Backing-bitmap retention on hidden-window image drop (D2 in e9caf75) and bitmap-only height-shrink snapshot (D10 in 2e73a06a)~~ → replaced by **D13** in e98ff62c (2026-11-27)
- ~~Handling `replaceText` solely via `commitText` with an always-empty non-composing `editable` (D8 in 6f5be4da)~~ → replaced by **D14** in 9de434e3 (2026-12-04)
