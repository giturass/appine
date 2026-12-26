# android/tabbar Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/tabbar.md` for the paired decision history (pre-split decisions D4, D18–D24, D27, the drawing half of D39, D51 and D54 stay in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-17 (full refresh: 11 claims independently verified — 11 confirmed, 0 partial, 0 refuted)
>
> Maintained: 2026-12-26 (targeted verification only since the full mapping; latest change: selected session numbers use filled circular badges instead of underlines, with the tab touch targets and number animations retained)

## Responsibilities

`android/tabbar` owns tab-bar/list presentation, number animations, and progress/status drawing in `android/app/src/main/java/io/github/mthli/appine/`: `TabBarView.kt`, `TabListView.kt`, `TabNumber.kt`, `TabMarks.kt`, and `ProgressLine.kt`.

`MainActivity` target adapters, session selection/closing, menu items, focus/Back/accessibility coordination, layout placement, and shared `Ui.kt`/theme/string resources remain `android/terminal`; session state and status descriptions belong to `android/vt`; shared indicator/fade helpers in `ExtraKeysView` belong to `android/keys`.

## Key types

- `TabBarView : FrameLayout` — 48 dp (`BAR_DP`) top bar hosting an optional left vector list control, numbered 48 dp `Tab` touch targets with a 32 dp circular selected badge, and end-aligned vector close/add/conditional display/more controls. Exposes `render`, `refreshStatus`, `setTerminalBackgroundColor`, `setDisplayVisible`, `setListOpen`, and `setListVisible`; manages tab slide/leave animations and 3 s auto-reveal.
- `TabBarView.Target` — callback interface (`listTabs`, `show`, `closeCurrent`, `newTab`, `openDisplay`, `menu`).
- `TabNumber : TextView` — draws its digits individually centered between paddings so unchanged digits never shift sub-pixel when sibling digits roll (`RENUMBER_MS = 300 ms`) with vertical translation, fade, and `BlurMaskFilter`.
- `TabMarks` — shared progress-bar and status-dot drawer (`draw`) and TalkBack status formatter (`describe`) for background tabs in `TabBarView` and all running rows in `TabListView`.
- `TabListView : FrameLayout` — overlay hosting a `RecyclerView` (`DefaultItemAnimator`, stable `session.id`s, immutable `Entry` snapshots, `Unit` payload partial binds) capped at 10 `56 dp` rows (`MAX_VISIBLE_ROWS`); exposes `open`, `render`, `refreshStatus`, and `close`.
- `ProgressLine : View` — `1 dp` (`LINE_DP`) view over the terminal's top row drawing `VtSession.Progress` (`show(p, jump)`), with `Colors` and companion `fractionOf`/`draw` reused by `TabMarks`.

## Public entry points

- `TabBarView`: `render`, `refreshStatus`, `setTerminalBackgroundColor`, `setDisplayVisible`, `setListOpen`, `setListVisible`, `BAR_DP`, `ITEM_DP`, `BAR_LABEL_DP`, `STANDARD`.
- `TabListView`: `open`, `render`, `refreshStatus`, `close`.
- `ProgressLine`: `show`, `Colors`, `TRACK_ALPHA`, `fractionOf`, `draw`.
- `TabBarView.Target` and `TabListView.Target`.

## Data flow / lifecycle

### Tab bar

- Height is fixed to 48 dp (`BAR_DP`); tab numbers use 16 dp and touch widths use 48 dp (`ITEM_DP`), keeping labels independent of system font scaling.
- `listButton` uses a vector icon at `Gravity.START`; `setListVisible` adjusts the scroll start margin to 48 dp or zero and reveals the current tab. Empty sessions disable it at 0.38 alpha; `setListOpen` uses the shared filled selected Material container.
- End close/add/conditional display/more controls are 48 dp squares. Close is `INVISIBLE` with no current session; display is `GONE` until `setDisplayVisible`. End padding is 144 dp without display or 192 dp with it. The 32 dp fade and 12 dp inset into close remain unchanged.

- `setTerminalBackgroundColor` updates the opaque surface, muted tab text and all five icon tints. Session numbers use local circular `GradientDrawable` content and ripple masks inset 8 dp into the 48 dp touch targets; selected circles use `colorPrimaryContainer` with `colorOnPrimaryContainer` digits, while unselected circles are transparent. List controls retain the shared filled Material shape/ripple helpers. Ended tabs keep 0.38 alpha. Fixed controls retain vector tooltips, accessibility labels and haptic clicks; `Tab.update` describes the program or stopped shell.
- `render(sessions, current)` snapshots pre-layout screen positions into `slideFrom` on `row.viewTreeObserver` (`OnPreDrawListener`), detaches removed tabs into `row.overlay` to shrink/fade (`LEAVE_MS = 150 ms`, `LEAVE_SCALE = 0.6f`, `ACCELERATE`), adds new tabs at the end, slides remaining tabs (`SLIDE_MS = 200 ms`, `STANDARD`) then rolls changed numbers (`TabNumber`), updates each tab's selected circle, and posts `revealCurrentTab()`. The selected badge moves with its tab view; there is no separate selection underline or indicator animation.
- `revealCurrentTab()` scrolls `currentTab` clear of the right fade (or to the row end if less than a fade width remains beyond the padding). Touching `scroll` cancels `returnToCurrentTab`; lifting or non-touch scrolling (`onScrollChanged`) schedules it `3000 ms` later (`RETURN_TO_CURRENT_TAB_MS`). `onLayout` excludes `[scroll.left, 0, width - scroll.paddingRight, height]` from `systemGestureExclusionRects`.
- `drawMarks` draws progress bars and status dots (`TabMarks`) over non-current running tabs in `row.dispatchDraw`, calling `postInvalidateOnAnimation()` while any sweep animates. `refreshStatus()` updates tab TalkBack descriptions (`R.string.tab_description` / `tab_description_status`) and invalidates `row`.

### Tab list

- `TabListView` starts `GONE` with `IMPORTANT_FOR_ACCESSIBILITY_NO` and `tab_list` pane title; tapping outside the `RecyclerView` invokes `target.dismiss()`.
- `open(sessions, current)` renders immutable `Entry` snapshots (`title` falling back to `"sh"`, `tab_ended` when stopped), makes the view `VISIBLE`, and scrolls `LinearLayoutManager` to the selected row at offset `0` without calling `requestFocus()`.
- `onMeasure` caps `RecyclerView` height to `min(itemCount.coerceAtMost(10) * dp(56), availableHeight)`, scrolling internally when overflowing and drawing the theme `scrollbarThumbVertical`.
- Each 56 dp row has a focusable select group (16 dp number, ellipsized title, 0.38 ended alpha and existing status marks) and an independent vector close control. The raised `colorSurfaceContainer` list uses 20 dp bottom corners, 8 dp horizontal inset/elevation and an alpha-96 scrim. Clicks dispatch the bound session rather than adapter position.
- `Rows` enables `hasStableIds`, diffs `Entry` lists by `session === next` and value equality, and supplies `Unit` payloads so content updates rebind partially without `DefaultItemAnimator` cross-fades while additions/removals/moves keep default animations. `refreshStatus()` updates `progress`/`status` snapshots only while `VISIBLE`. `close()` hides, detaches and reattaches `adapter`, clears `rows`, and clears `recycledViewPool`.

### Progress line and shared marks

- `ProgressLine` is non-clickable and `IMPORTANT_FOR_ACCESSIBILITY_NO`, showing `VtSession.Progress` with `Colors` (`colorPrimary`, `colorError`, `colorOnSurfaceVariant` for pause).
- `show(p, jump)` skips only if `p == progress && (!jump || p == null)`. Null `p` fades out (`150 ms`) and clears `drawn` on end. Non-null `p` sets `fraction` (`fractionOf`: `-1` for `PROGRESS_INDETERMINATE` or negative percent except `PROGRESS_PAUSE` which fills `1f`) and animates from a prior visible percentage (`200 ms`, `EASE_IN_OUT`) unless `jump` is true. Negative fraction sweeps `25%` width over a `30%` alpha track (`TRACK_ALPHA = 77`) synced to `SystemClock.uptimeMillis()` (`1200 ms` half-period).
- `TabMarks` reuses `ExtraKeysView.indicatorBounds` and `ProgressLine.draw(..., rounded = true)` for progress (falling back to `STATUS_WORKING`, or `STATUS_BLOCKED` with `percent >= 0`, in primary color) and draws a `1.5 dp` radius dot `2 dp` right of the number's text (`STATUS_BLOCKED` primary, `STATUS_ERROR` error, `STATUS_DONE` muted), fading with `view.alpha`. `describe` formats non-idle status or progress into TalkBack strings.

## Dependencies (inbound / outbound)

### Inbound

- `android/terminal`: `TerminalLayout` builds the tab bar/list and progress line; `MainActivity` drives render/status/background/display/list APIs, open/close and progress, and coordinates Back, focus and covered-column accessibility.
- `android/tests`: `TabListTest` tests stable session identity across removal, 50-tab bounded measurement, and IME/editor focus preservation.

### Outbound

- `TabBarView.Target` and `TabListView.Target` -> `android/terminal`.
- `android/vt`: `VtSession` (`id`, `title`, `isRunning`, `progress`, `status`, `describe`).
- `android/keys`: `ExtraKeysView.FADE_DP` for the tab bar; `indicatorBounds` for progress through `TabMarks`.
- `android/terminal`: `Ui.kt` (`dp`, `themeColor`, `terminalBackground`, `terminalControlColor`, `themeDrawable`, `touchFeedback`) and `R.string.*`.
- AndroidX `RecyclerView` (`DefaultItemAnimator`, `DiffUtil`, `LinearLayoutManager`).

## Invariants and gotchas

- `buttons` is clickable with `InsetDrawable(buttonsBackground, dp(FADE_INTO_CLOSE_DP), 0, 0, 0)` and zeroed padding, plus `IMPORTANT_FOR_ACCESSIBILITY_NO`, so hidden (`INVISIBLE`) `×` space still blocks taps from reaching tabs underneath while TalkBack reads each button individually.
- `render()` posts `revealCurrentTab()` directly rather than via `returnToCurrentTab`: layout of a shorter row triggers `onScrollChanged` without a touch, which resets the 3 s delayed callback.
- `TabBarView` assumes sessions are only appended at the end and captures pre-draw bounds at the first `render()` before layout (double renders during current-tab close keep initial positions). `row.overlay` lets closed tabs finish shrinking/fading past the shortened row's bounds.
- `TabNumber` draws digits manually and manages `BlurMaskFilter` in `ValueAnimator` listeners (clearing `paint.maskFilter` after `onDraw`, skipping blur below `0.5 px`) so `onDraw` never allocates and static digits never shift sub-pixel relative to `TextView` layout rounding.
- Fixed controls use vector icons; showing the graphical display action contributes another 48 dp to scroll end padding.
- The selected circle is 32 dp, while its number view and clickable target stay 48 dp. Keep the badge palette paired with selected digit colors and leave `TabNumber`'s centered rolling digits intact.
- Programmatic `TabListView` must assign `verticalScrollbarThumbDrawable = themeDrawable(android.R.attr.scrollbarThumbVertical)` explicitly; enabling the scrollbar alone leaves the thumb unset.
- `TabListView.close()` clears `adapter`, `rows`, and `recycledViewPool` before reattaching `rows` so closed `VtSession` references cannot linger in pooled `Row` holders.

## Open questions

None.

## To verify

- Physical-device ergonomics for 48 dp controls and 56 dp list rows, the display action in narrow windows, and device touch feedback.
- `TabNumber` `BlurMaskFilter` rendering on real GPUs and older Android releases, OEM fallback font spacing in the `12 dp` fade into `×`, and control/ended-tab contrast under device wallpaper palettes.
- Native tooltip wrapping, edge placement, release behavior without clicking, and coexistence with IME, tab list, and privacy transitions on physical devices.
- Tab-list `DefaultItemAnimator` behavior during rapid closes or bottom-row removal as the viewport shrinks, live progress marks from real programs (`cargo`, `systemd`, coding CLIs), and TalkBack traversal/speech (including covered-banner exclusion and status descriptions).
