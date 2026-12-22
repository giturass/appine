# android/vtgestures Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/vtgestures.md` for the paired decision history (decisions from before the split are D6, D11 and the gesture/selection/scrolling parts of D1 and D5 in `.agents/decisions/android/vtview.md`, and D25, D30, D31, D34, D40 and the gesture/selection/mouse/prompt-tap/scrolling parts of D7, D16, D17, D43, D46 and D48 in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-17 (full refresh: 14 claims independently verified — 12 confirmed, 2 partial patched, 0 refuted)

## Responsibilities

`android/vtgestures` owns touch and pointer interaction, pixel scrolling, selection, links, and prompt-tap actions on `VtView`:

- touch taps, double/triple taps, long presses, pinch zoom, and finger drags;
- mouse and touchpad button routing, desktop-style pointer selection, hover motion, context menus, and OSC 22 pointer icons;
- viewport pixel scrolling (`scrollPx`), flings (`OverScroller`), whole-row settling, mouse-wheel/alternate-scroll translation, and scroll-bar awakening;
- selection handles, floating `TYPE_FLOATING` action mode, rectangular/linear toggles, Select output, and libghostty-vt selection gestures;
- OSC 8 and plain-text URL detection and prompt-mark cursor-click-to-move.

Root: in `android/app/src/main/java/io/github/mthli/appine/VtView.kt`, the `Selection`, `Touch`, `A mouse or touchpad`, and `Scrolling` sections; and in `hosts/android/src/vt.c`, `appine_vt_mouse` and `appine_vt_mouse_shift_capture` in `Mouse and focus` plus the `Selection`, `Links`, and `Taps on the prompt` sections.

Outside the module: `VtView` lifecycle, grid metrics, frame integration and height-shrink preview, cursor/password timers, keyboard/IME/paste input, focus events, search and `jumpToPrompt`, plus `VtKeys` (`android/vtview`); frame encoding/decoding and grid/cursor/preedit drawing (`android/vtrender`); sessions (`android/vt`); terminal handles, locks, JNI (`VtNative`, `vt.rs`), and prompt-mark parsing (`android/vtcore`); link opening and activity host callbacks (`android/terminal`).

## Key types

- `VtView` interaction state (owned on `VtView` alongside `android/vtview`'s frame/input fields): `scrollPx` and sub-pixel drag remainder; `OverScroller` for flings and whole-row settling (`settling`, `stoppedFling`); gesture and drag state (sequential `taps`, `pointerButton`, `lastPointerPress`, `pointerRectangle`, `pointerSelection`); mouse pointer state (`pointerShape`, `hoverCell`, `hoverLink`, `hoverCtrl`, `pointerSet`); selection bounds, shape, `AUTOSCROLL_MS` timer, handles (`handleStart`, `handleEnd`, `handleExclusion`), and floating `ActionMode` (`menu`, `menuPending`, `menuLink`, `menuOutput`).

## Public entry points

- Android `View` callbacks on `VtView`: `onTouchEvent`, `onGenericMotionEvent`, `onResolvePointerIcon`, `computeScroll`.
- Internal `VtView` hooks called by `android/vtview`: `drawHandles` (from `onDraw`), `clearSelection` (from `input`), `updatePointer` and `hoverModifiers` (from `apply` and key events), `settle` (from window focus loss), and `VtView.pointerType`.
- Native helpers in `vt.c`'s `Selection` section (`viewport_ref` and `screen_point`) called by `android/vtrender`'s `Frames` section (`mark_match`, `mark_matches`) and `android/vtview`'s `Search` section (`appine_vt_search_rows`).

## Data flow / lifecycle

### Touch, mouse, and selection

- A finger or stylus tap ends an existing selection or action menu; a mouse or touchpad press takes the pointer paths below. Otherwise, when mouse tracking is off and the tap hits a link accepted by `linkAt`, it opens the link without focusing or opening the IME. When mouse tracking is on, the tap sends a left click (press + release at tap pixel coordinates) and opens the IME only if `linkAt` finds no link (link opening stays with the program or the long-press menu). Otherwise it calls `requestFocus()`, sends `sendPromptClick` when mouse tracking is off, and opens the IME. A tap that stopped a fling does nothing else (a tap during whole-row `settling` is not a fling stop and acts).
- `VtView` counts sequential finger taps itself (each within `doubleTapTimeout` and `doubleTapSlop` of the previous tap's lift). With mouse tracking on, every tap is a click for the program's own multi-click detection. Without mouse tracking, `tapPress` intercepts the press of a second tap (`GESTURE_WORD`) or third tap (`GESTURE_LINE`) before `GestureDetector`: moving past `touchSlop` drags the selection by whole words or lines via libghostty-vt's selection gesture, lifting brings up the menu (`endDrag`), and a non-dragged release counts as a tap (`endTaps`). A fourth tap or a tap after opening a link resets the count to a first tap. Triple-click lines are Ghostty's soft-wrapped lines retaining leading and trailing whitespace and bounded by OSC 133 prompt marks; a second tap on blanks selects nothing and continues as a single tap, whereas a third tap selects the blank line (libghostty-vt 1.1.0).
- Word and line selections and their drags run through libghostty-vt's selection gesture (`VtNative.gesturePress`, `gestureDrag`, `gestureEnd`; `vt.c` maintains one gesture per terminal). The press selects the word or line and tracks its anchor through output; dragging extends to the pointer's word or line (word drags stay on the last word reached over blanks/punctuation, while line drags include blank lines; switching to the alternate screen leaves selection unchanged). Finger presses go untimed (making libghostty-vt treat each as a first click with the requested behavior), whereas mouse left presses go timed. Lifting a finger, clearing selection, a right-click word selection, or attaching another tab during a drag ends the gesture.
- A long press (skipped during pinch, with `LONG_PRESS` haptic) runs `gesturePress(..., GESTURE_WORD)` and probes `linkAt` and `VtNative.outputAt`. Without mouse tracking, non-blank cells enter `DRAG_WORD` (extending by whole words until release, then showing the menu), while blank cells select nothing and show a pinned menu (`Paste`, `Select all`, plus `Open link` if over a link). Under mouse tracking, `DRAG_PRESS` holds the word selection until lift (`endPress` keeps the word menu, or pinned menu if blank) or movement past `touchSlop`, which clears selection/menu state and starts a program left-button drag (`DRAG_MOUSE`: press at `pressX`/`pressY`, motion, release).
- Mouse or touchpad presses (`SOURCE_MOUSE` excluding Android 14+ `CLASSIFICATION_TWO_FINGER_SWIPE` and `CLASSIFICATION_PINCH`, which take finger gestures) go directly to a mouse-tracking program (`mouseButtons`) unless Shift is held at `ACTION_DOWN` and `VtNative.mouseShiftCapture(tab)` (`XTSHIFTESCAPE`, Ghostty's default `mouse-shift-capture = false`) is false. The first button pressed (left, right, middle; touchpad tap maps to left) owns the stream with modifiers, clears any selection/menu, and takes focus without opening the IME. Hover (`ACTION_HOVER_MOVE` with no button held) encodes motion when mouse tracking is active. `appine_vt_mouse` configures `ghostty_mouse_encoder_set_from_terminal`, `OPT_SIZE`, and `OPT_ANY_BUTTON_PRESSED`; libghostty-vt filters by mode (`1000` none, `1002` button held, `1003` all) and `GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL` (enabled in `wrap()`, deduplicating same-cell motion except in SGR-Pixels format).
- Without mouse tracking (or with Shift when `mouseShiftCapture` is false), mouse/touchpad presses enter desktop pointer selection (`pointer`, first button owning the stream and taking focus):
  - Left button (or touchpad tap) uses timed `VtNative.mousePress`, `mouseDrag`, and `mouseRelease` (interval `doubleTapTimeout`, distance `cell_width`). Click 1 clears selection and drags by cells (past Ghostty's 60% cell threshold; rectangular while Ctrl/Meta + Alt are held, checked per move). Click 2 selects word (no-op on empty cells); click 3 selects line (or `GHOSTTY_SELECTION_GESTURE_BEHAVIOR_OUTPUT` when Ctrl/Meta is held, marking `compress_touched`), including blank lines. Dragging past top/bottom edges autoscrolls.
  - Shift + left press with an existing selection after `doubleTapTimeout` extends from the last press (`mouseDrag`) if the gesture still holds an anchor; otherwise it starts a fresh press.
  - A non-dragged left click 1 opens a link on Ctrl/Meta + click, or runs `sendPromptClick` and shows the IME. Left clicks never open the floating menu, and mouse selections (`pointerSelection = true`) hide handles until a finger/stylus/touchpad-gesture touch clears `pointerSelection`; copying uses `Ctrl+Shift+C` or right-click menu.
  - Right click (`selectContext`) keeps a selection covering the clicked cell, otherwise selects the word (or run of spaces on written blanks, leaving selection unchanged on empty cells), and pins the floating menu after the frame captures the selection (offering `Open link` without Ctrl and `Select output` when `outputAt` holds). Middle button only takes focus.
  - Unlike Ghostty, double-click on a URL or right-click on a link selects the word rather than the whole link, and Ctrl/Meta checks allow additional modifiers.
- `updatePointer` sets `View.pointerIcon` to `TYPE_HAND` when hovering a link with hardware Ctrl/Meta and no mouse tracking, or the closest Android `PointerIcon` to OSC 22's `GhosttyMouseShape` (`POINTER_TEXT` I-beam default; progress -> wait, move -> all-scroll, not-allowed -> no-drop, edge resizes by axis). `hoverAt` and `hoverModifiers` re-evaluate on cell or hardware Ctrl/Meta changes (extra-key `CTRL` does not participate).
- Touch/handle selections draw `handleStart`/`handleEnd` below the first/last viewport cells (top-left/bottom-right for rectangles). Handles overhanging the left (`start`) or right (`end`) view edge mirror using the opposite drawable on the other side of the point, and `drawHandles` updates `systemGestureExclusionRects` with handle bounds expanded by `8 dp` (`handleSlop`) only when `excluded != handleExclusion` (clearing when `!selected || pointerSelection` only if non-empty). Dragging a handle (`selectGrab` / `selectTo`) keeps the opposite end as a tracked screen-coordinate anchor; dragging any selection above or below the grid runs `AUTOSCROLL_MS` (`50 ms`) row-by-row scrolling via `VtNative.scroll` and extends selection to the edge row.
- `TYPE_FLOATING` `ActionMode` opens after the next frame once a touch/handle selection drag, long-press word, double/triple tap lift, `Select all`, or right-click completes, and immediately at the press point for blank long-presses or unmoved mouse-mode long presses on blank cells (`selected == false`; over a word with `selected == true`, `endPress()` calls `endDrag()` so `menuPending = true` opens after the next frame), never after a mouse left button. Offers `Open link`, `Copy`, `Paste` (when `clipboard.hasPrimaryClip()`), `Select output`, `Select all`, and `Rectangle`/`Lines` toggle, tracking `screen.selFrom`/`selTo` bounds in `onGetContentRect` and finishing if a frame clears selection while `menuX < 0`. `Copy` formats unwrapped plain text with trailing blanks trimmed (`VtNative.copy`), writes clipboard, and clears selection.
- Pinch zoom (`ScaleGestureDetector`) steps font size by `1 dp` whenever `scaleRemainder` crosses `0.9`–`1.1` within `6`–`32 dp`, triggering `regrid()`, `SIGWINCH`, and `Host.onZoom`.

### Scrolling and flings

- Vertical finger drags and mouse wheel / touchpad scrolls (`WHEEL_ROWS = 3` rows per scroll event) route via `scrollWay()`: `WAY_WHEEL` (mouse buttons 4/5 when `mouseTracking`), `WAY_ARROWS` (Up/Down key presses on alternate screen with mode `1007` `altScroll`, enabled by default), or `WAY_VIEWPORT` (pixel scrolling).
- `scrollPixels` shifts `scrollPx` within a row (revealing the frame's overscan row below the viewport) and steps rows via `VtNative.scroll`, clamped to `[0, max(0, scrollTotal - scrollLen)]` from the last frame's scrollbar state. Wheel vertical scrolling moves whole rows and preserves `scrollPx`. Sideways scroll (`AXIS_HSCROLL`) sends mouse buttons `6` (left) and `7` (right) only when `mouseTracking` is active.
- Flings (`OverScroller`) continue in `computeScroll()` using `flingWay` up to `[0, scrollTotal]` rows (viewport) or `rows` rows (wheel/arrows). Flings stop when `tab == 0`, `scrollWay() != flingWay`, a `WAY_VIEWPORT` step cannot move, on `ACTION_DOWN`, on any non-scrolling `send()`, on window focus loss, or on tab switch.
- `settle()` animates `scrollPx` to the nearest whole row over `150 ms` (`SETTLE_MS`) when a viewport fling stops mid-row, when touch ends mid-row without a fling, or on window focus loss (separate from mode-1004 focus reports, which do not jump the viewport to the bottom). Prompt jumps, search steps, `selectAdjust`, autoscroll, `send()`, `regrid()`, `attach()`, and frames without overscan (`!frame.overscan || scrollWay() != WAY_VIEWPORT`) snap `scrollPx = 0`. Touch hit-testing (`cellY`), handle placement, menu content rects, and drag offsets account for `scrollPx` (touches on the visible overscan slice map to `rows - 1`).
- Viewport scrolling awakens the view's right-edge fading scrollbar (`awakenScrollBars()`); programs without scrollback (alternate screen) never show it.

### Links and prompt taps

- `VtNative.link` returns the cell's OSC 8 hyperlink URI (any scheme) or scans the soft-wrapped line (bounded to `LINK_ROWS = 64` rows above and below, marking `compress_touched`) for the first `http://` or `https://` scheme at or before the cell across ASCII RFC 3986 URL chars (excluding `'`), balancing `()`/`[]` and stripping trailing `.,;:!?`. `linkAt` filters to `http`, `https`, `mailto`, and `file` before forwarding to `Host.onLink` (`android/terminal`).
- `VtNative.outputAt` tests whether a cell lies in command output (between a command's OSC 133 marks or above the first prompt) and tracks a screen ref; `VtNative.selectOutput` installs and anchors the current output selection, trimming trailing blanks.
- `vt.c` records cursor-click mode from OSC 133;A options (up to `OSC_HEAD = 64` bytes, primary screen only, ignored if cancelled): `click_events=1` (screen-relative SGR press) or `click_events=2` (prompt-relative SGR press) first, else `cl=line`/`m`/`v`/`w` (`PROMPT_CLICK_ARROWS`); unknown options leave the prior mode intact until reset or a new prompt declaration.
- `VtNative.promptClick` acts when the cursor is at the primary prompt and the tapped cell is at or below `prompt_top` (searched up to `PROMPT_ROWS = 64` rows above the cursor) and, for busybox ash after background output (`resumed_row`), not above the resumed input row. Arrow mode counts `input_stop` cells (one arrow per wide character; second half maps to its character) across soft wraps and ash shell-broken continuation rows (`shell_broken`, stopping at `resumed_row` or secondary prompts), moving to input start/end for taps before/after input and emitting DECCKM-matching `CSI C/D` or `SS3 C/D`. `sendPromptClick` resets `imeConnection` before calling `send()`.

## Dependencies (inbound / outbound)

### Inbound

- `android/vtview`: `onDraw` calls `drawHandles`; `apply` updates selection/scroll/pointer state and calls `updatePointer`; `input` calls `clearSelection`; `onKeyDown`/`onKeyUp` call `hoverModifiers`; `shortcut` calls `VtNative.selectAdjust`, `copySelection`, and `pasteClipboard`; `onWindowFocusChanged` calls `settle`.
- `android/vtrender` (`Frames` section: `mark_match`, `mark_matches`) and `android/vtview` (`Search` section: `appine_vt_search_rows`) call `viewport_ref` and `screen_point` from `vt.c`'s `Selection` section.
- `android/tests`: `VtShellIntegrationTest` exercises `promptClick` with zsh right/multiline prompts and busybox ash background-output `resumed_row` boundaries.

### Outbound

- `android/vtview`: `send`/`input`, `pasteClipboard`, `zoom`, `clearResizePreview`, `imeConnection?.reset()`, `computeVerticalScroll*` / `awakenScrollBars`, and frame-header state (`altScreen`, `mouseTracking`, `altScroll`, `scrollTotal`/`scrollOffset`/`scrollLen`, `atBottom`, selection bounds).
- `android/vtcore`: `VtNative` calls (`mouse`, `mouseShiftCapture`, `scroll`, `gesturePress`/`Drag`/`End`, `mousePress`/`Drag`/`Release`, `selectContext`/`Grab`/`To`/`Adjust`/`Rectangle`/`All`/`Output`/`Clear`, `outputAt`, `copy`, `link`, `promptClick`) under the tab lock.
- `android/terminal`: `Host.onLink`, `Host.onZoom` (via `zoom`), and `MainActivity`'s pinned night configuration for `TYPE_FLOATING` `ActionMode` theming.
- `libghostty-vt` via `vt.c`: mouse encoder, selection gestures, word/output/all selection, keyboard selection adjust, and plain-text copy formatting.
- Android `GestureDetector`, `ScaleGestureDetector`, `OverScroller`, `ActionMode`, `PointerIcon`, and `HapticFeedbackConstants`.

## Invariants and gotchas

- On inspected S23 Android 16 / One UI 8.5, `TYPE_FLOATING` toolbar surfaces/text follow configuration night mode (`materialColorSurfaceContainerHighest` / `materialColorOnSurface`) while ripples follow theme; `MainActivity` (`android/terminal`) pins its night configuration before window creation, so retain the system `TYPE_FLOATING` menu.
- `GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL` is enabled in `wrap()` and persists across unchanged `set_from_terminal` and `OPT_SIZE` calls, resetting automatically on tracking mode, format, or cell/screen size changes (reporting every pixel motion in SGR-Pixels format).
- `GestureDetector.SimpleOnGestureListener` defers `onSingleTapUp` until double-tap timeout; `VtView` uses a plain `OnGestureListener` and intercepts double/triple-tap selections in `tapPress` before `GestureDetector` or `ScaleGestureDetector` so taps act immediately and quick tap-drags select instead of scrolling.
- `computeScroll()` runs before `onDraw()` reads a new frame, so `scrollPixels` tracks bounds from the prior frame's `scrollTotal`/`scrollOffset`/`scrollLen`; concurrent output can temporarily shift bounds until the next frame, and viewport flings stop on the first unmovable step.
- `scrollPx` is non-zero only in `WAY_VIEWPORT` while an overscan row exists (`!frame.overscan` or mode switch resets it to `0`, preventing stale overscan display). Mouse tracking resets `scrollPx` to `0`, keeping mouse coordinates exact.
- Setting `pointerIcon` while the mouse is stationary triggers re-resolution via a non-mouse event, where `View.onResolvePointerIcon` falls back to the default arrow on mouse-only checks (seen on API 34); `VtView.onResolvePointerIcon` returns its `pointerIcon` when superclass returns null for non-stylus events, while pointer changes during hover appear on the next hover event.
- One libghostty-vt `gesture` is shared per terminal across touch and mouse: `appine_vt_select_clear` (including typing, Clear screen, Reset), finger word/line presses, `gestureEnd`, word-selecting right clicks, failed mouse presses, and tab switches during drags reset it; `selectAll`, `selectRectangle`, `selectOutput`, and `selectGrab` do not, so a later Shift + left press after `doubleTapTimeout` extends from the last mouse press.
- `appine_vt_select_output` and `appine_vt_select_context` free `output_at` / `anchor` only after installing the new selection because untracking can alter libghostty-vt's page list underneath grid references.
- `select_line` defaults `semantic_prompt_boundary` off in libghostty-vt; `vt.c` relies on `gesture`'s `GESTURE_LINE` (which respects prompt marks) and does not call `select_line`.
- Keep `android/vtrender`'s overscan contract aligned when changing `scrollPx` or selection overlays; changed selection or viewport scrolling forces a full frame redraw in libghostty-vt's render state.

## Confirmed bugs / technical debt

- libghostty-vt selection gesture features left unused: native finger click counting, its autoscroll ticks and data (`VtView` runs its own `50 ms` timer), deep presses, behavior data, and custom word-boundary characters.

## Open questions

- Should mouse wheel or touchpad viewport scrolling advance by pixels and event axis magnitude (for high-resolution wheels/touchpads) instead of 3 rows per scroll event?
- Should middle-click paste the clipboard (since Android lacks a primary selection), and should left-button mouse selection copy on release (`copy-on-select`) or open the menu?
- Should double-clicking a URL or right-clicking a link select the full link like Ghostty, and should extra-key `CTRL` drive `Ctrl+click` links and the hover hand pointer?

## To verify

- System `TYPE_FLOATING` menu colors and press contrast under `MainActivity`'s night override, including opening a new menu after an in-place system dark-mode change on physical devices.
- Physical fingers, styluses, mice, and touchpads (Android 11–13 swipe/pinch classification, DeX/ChromeOS/desktop windowing, `XTSHIFTESCAPE` `CSI > 1 s` Shift+click/drag routing, sideways scrolling, and wheel events to mouse-tracking programs).
- Link taps under mouse tracking (IME suppression and browser handoff), selection-drag autoscroll past grid edges, and prompt taps with `fish` or wide-character multi-row commands on physical or 16 KB-page devices.
