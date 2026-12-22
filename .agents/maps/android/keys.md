# android/keys Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/keys.md` for the paired decision history (pre-split decisions D4, D12, D14, D15 and D19–D23 stay in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-17 (full refresh: 11 claims independently verified — 11 confirmed, 0 partial, 0 refuted)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: restored 40 dp tonal key rows and ripple press state)

## Responsibilities

`android/keys` owns `ExtraKeysView.kt` in `android/app/src/main/java/io/github/mthli/appine/`: adaptive single/two-row layouts, `KEYS`/`SYMBOLS`/`FUNCTIONS` pages, touch/repeat/long-press handling, one-shot/locked modifiers, and shared indicator/fade helpers. `MainActivity` routing (to `VtView` or focused `SearchBarView`), privacy gating, insets/IME translation, and shared `Ui.kt`/theme resources remain `android/terminal`; terminal key encoding remains `android/vtview`; graphical-display extra keys (`DisplayExtraKeysView`) belong to `android/display`.

## Key types

- `ExtraKeysView : FrameLayout` — hosts a `HorizontalScrollView` (`scroll`) over the active page's `LinearLayout` (`grid`) and an end-aligned `LinearLayout` (`fixed`) of non-scrolling keys; tracks `ctrl`/`alt`/`shift` (`Modifier`), `shown` page (`KEYS`, `SYMBOLS`, `FUNCTIONS`), `singleRow` mode, active `Press` listeners, and measured `column` width.
- `ExtraKeysView.Target` — callback interface (`key(keyCode)`, `text(text)`, `notice(text)`).
- `Modifier` / `Key` / `Page` / `Press` — private holders for one-shot/locked modifier state, key action/repeat/long-press metadata, two-row vs `singleRowKeys` orderings with `upperKey`, and per-key touch/slop/repeat timers.
- Shared companion helpers — `FADE_DP` (`32`), `indicatorPaint`, `drawIndicator`, and `indicatorBounds`, consumed by `android/tabbar` and `android/display`.

## Public entry points

- `ExtraKeysView.Target` (`key`, `text`, `notice`), `ctrl`, `alt`, `shift`, `modifiersUsed()`, and `cancelPresses()`.
- Companion `FADE_DP`, `indicatorPaint(color)`, `drawIndicator(canvas, container, label, paint, dx)`, and `indicatorBounds(container, label, dx, out)`.

## Data flow / lifecycle

### Pages and adaptive layout

- Three pages exist: `KEYS` (two rows of 7 scrolling + 1 fixed: `ESC / - HOME ↑ END |` + `SHIFT`, `TAB CTRL ALT ← ↓ → ~` + `SYM`; single-row: `ESC TAB / - ↑ ↓ ← → HOME END | ~` + fixed `CTRL ALT SHIFT SYM`), `SYMBOLS` (two rows: `` ` $ * = ^ \ & `` + `%`, `[ ] { } < > ;` + `SYM`; single-row: `` ` $ * = ^ \ & % [ ] { } < > ; `` + fixed `SYM`), and `FUNCTIONS` (two rows: `F1..F6 PGUP` + shared `SHIFT`, `F7..F12 PGDN` + `SYM`; single-row: `F1..F12 PGUP PGDN` + fixed `SYM`).
- Rows are `40 dp` tall (`ROW_DP`) with `12 dp` labels (`LABEL_DP`, in dp so system font scale leaves key labels fixed) and no borders or dividers.
- `onConfigurationChanged` calls `requestLayout()` so `onMeasure` chooses layout mode from post-inset width rather than stale bounds. `updateLayoutMode` uses single-row when `width >= round(600 * density)` or (`orientation == ORIENTATION_LANDSCAPE && screenHeightDp <= 480`), and two rows otherwise.
- Mode switches cancel all `Press`es, reparent existing key views (`arrangePages`) while keeping `shown` page and modifier states, reset `scroll.scrollTo(0, 0)`, and call `refresh()`.
- `onMeasure` divides width across 8 columns (two-row) or 16 columns (single-row), clamping column width `c` to at least `round(45 * density)` (`MIN_COLUMN_DP`) and assigning any remainder to `last` (`SYM`) so key widths and `SYM` bounds stay aligned across single-row pages (leaving one column blank before `SYM` on the 15-key `FUNCTIONS` page when all 16 fit). Changes to `c` call `forceLayout()` on every page's grid and rows.
- When `c` hits the 45 dp floor and the grid exceeds `scroll.width - paddingLeft - paddingRight` (`scrolls()`), `scroll` scrolls sideways under `fixed` (`endPadding = fixedWidth`, `clipToPadding = false`) with a `32 dp` (`FADE_DP`) right fading edge offset `6 dp` (`FADE_INTO_LAST_DP`) into the blank before `fixed`. `scroll.onInterceptTouchEvent` intercepts only while `scrolls()`, and `scroll.onLayout` excludes `[0, 0, width - paddingRight, height]` from `systemGestureExclusionRects` only while `scrolls()`. `fixed` uses `InsetDrawable(terminalBackground, fadeIntoLast, 0, 0, 0)` with zero padding so the fade shows into `fixed`'s leading strip while `fixed` still intercepts touches there.

### Touch, repeats, modifiers, and page switching

- `Press` sets the drawable hotspot and `isPressed = true` on `ACTION_DOWN`, cancels outside touch slop, and clears pressed state without replacing the Material shape/ripple background. An unheld `ACTION_UP` retains `KEYBOARD_TAP` and `performClick()`.
- Keys with `repeats = true` (`↑`, `↓`, `←`, `→`, `PGUP`, `PGDN`) or `longPress != null` (`CTRL`, `ALT`, `SHIFT`, `SYM`) schedule `Press.run()` after `ViewConfiguration.getLongPressTimeout()`. Once `held` triggers, `keepTouch()` calls `requestDisallowInterceptTouchEvent(true)`. Repeating keys send every `80 ms` (`REPEAT_MS`) without acting on release; `longPress` keys play `LONG_PRESS` haptic and run once (and expose `setOnLongClickListener` for accessibility services).
- `tap` on a modifier toggles `m.on` and clears `m.locked`; `hold` toggles `m.locked`, sets `m.on = m.locked`, and emits `target.notice(R.string.modifier_locked)` when locked.
- `shift` getter returns `shiftKey.on && !waits(shiftKey)`, where `waits` is true for `shiftKey` when `shown == SYMBOLS`. `modifiersUsed()` clears `m.on` for unlocked, non-waiting modifiers and posts `refresh()`. Thus `CTRL`/`ALT` apply on `SYMBOLS` and `FUNCTIONS`, while `SHIFT` waits on `SYMBOLS` without being consumed and applies again on `KEYS` or `FUNCTIONS`.
- `SYM` tap toggles `KEYS <-> SYMBOLS` (and `FUNCTIONS -> KEYS`); `SYM` long press toggles `FUNCTIONS <-> KEYS` (and `SYMBOLS -> FUNCTIONS`).
- Ordinary labels use `terminalControlColor(selected = false)`, active labels (`m.on` or `shown != KEYS` on `symView`) and `indicatorPaint` use `terminalControlColor(selected = true)`. `dispatchDraw` of the active page's `grid` and `fixed` draws the `16 x line()` rounded indicator `4 dp` below the label baseline for locked modifiers and non-`KEYS` `symView`.

`setTerminalBackgroundColor` updates the surface and fixed-key background; labels, SYM and
modifiers use shared tonal/selected containers, with `refresh` setting `isSelected` as well as
text. Repeat, locked-modifier, indicator and page rules remain unchanged.

## Dependencies (inbound / outbound)

### Inbound

- `android/terminal`: `TerminalLayout` builds `ExtraKeysView`; `MainActivity.Keys` and `MainActivity.Host` route input and report `modifiersUsed()`.
- `android/tabbar`: `TabBarView` and `TabMarks` use `FADE_DP`, `indicatorPaint`, `drawIndicator`, and `indicatorBounds`.
- `android/display`: `DisplayExtraKeysView` uses `indicatorPaint` and `drawIndicator`.
- `android/tests`: `SearchExtraKeysInstrumentedTest` exercises `ExtraKeysView` key/text/modifier routing against `SearchBarView`.

### Outbound

- `ExtraKeysView.Target` callbacks -> `android/terminal`.
- `android/terminal`: `Ui.kt` (`dp`, `line`, `themeColor`, `terminalBackground`, `terminalControlColor`), `R.string.modifier_locked`.
- Android framework: `HorizontalScrollView`, `ViewConfiguration`, `HapticFeedbackConstants`.

## Invariants and gotchas

- `HorizontalScrollView` normally steals sideways drags past touch slop even when unscrollable; `scroll.onInterceptTouchEvent` gates on `scrolls()`, and `Press.keepTouch()` blocks parent interception once a key hold/repeat begins.
- `onMeasure` sets key widths on `layoutParams`, and grids/rows inside `HorizontalScrollView` measure unconstrained; changing `column` must `forceLayout()` all pages, including detached ones whose layout flag persists until reattached.
- Two-row `KEYS` and `FUNCTIONS` share `SHIFT`'s view as `upperKey`, whereas single-row `SYMBOLS` and `FUNCTIONS` detach modifier views while preserving their state. `show()` diffs `fixed` children so `SYM` stays attached across its own long-press transition; `arrangePages()` detaches all rows and `fixed` children before reparenting and cancels presses without clearing modifier state.
- `scroll` draws into its right padding (`clipToPadding = false`) and uses `getRightPaddingOffset() = fadeIntoLast` so the fade enters the blank strip before `SHIFT`/`SYM`; `scrolls()` compares child width against `width - paddingLeft - paddingRight` because `canScrollHorizontally` counts padding as visible.
- `indicatorBounds` sums `left`/`top` up to `container` rather than using `offsetDescendantRectToMyCoords` because single-line `TextView` labels scroll internally to center text, which would shift or clip a foreground drawable. Containers (`grid`, `fixed`, `TabBarView.row`) own `invalidate()` for indicators drawn in `dispatchDraw`.
- Shared indicator/fade helpers are consumed by `android/tabbar` and `android/display`; geometry or paint changes must check all consumers.

## Open questions

None.

## To verify

- Physical-device touch/repeat feel, rotation mid-repeat, and `%`/`;` placement on narrow single-row symbol pages.
- TalkBack navigation and accessibility long-press actions on extra keys, and control contrast across OEM/wallpaper palettes.
- Function keys (`F1`–`F12`, `PGUP`/`PGDN`) in interactive terminal programs (`mc`, `htop`) on device.
