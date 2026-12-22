# android/terminal Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/terminal.md` for the paired decision history (it still holds the pre-split decisions for `android/vt`, `android/vtcore`, `android/vtview`, `android/vtgestures`, `android/vtrender`, `android/privacy`, `android/licenses`, `android/tabbar`, `android/keys` and `android/file-import`).
>
> Verified: 2026-12-17 (full refresh: 17 claims independently verified — 14 confirmed, 3 partial patched, 0 refuted)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: restored Material controls and frame-colored chrome while retaining themes, GUI and backup flows)

## Responsibilities

`android/terminal` owns the terminal activity UI, layout/insets, permission prompts, search bar, link routing, and shared UI helpers/resources around `TerminalService` sessions.

Owned Kotlin sources under `android/app/src/main/java/io/github/mthli/appine/`: `MainActivity.kt`, `TerminalLayout.kt`, `TerminalLinks.kt`, `NotificationPermission.kt`, `LocalNetworkPermission.kt`, `BatteryOptimization.kt`, `SearchBarView.kt`, and `Ui.kt`. Owned resources under `android/app/src/main/res/`: all files except `android/privacy`'s `layout/privacy_shield.xml`, `drawable/privacy_emblem.xml`, `drawable/ic_lock.xml` and `android/licenses`'s `layout/list_item.xml`, `values/ids.xml`. Manifest declarations belong to `android/build`.

## Key types

| Type | Role |
| --- | --- |
| `MainActivity` | `FragmentActivity`, `TerminalService.Listener`, `Privacy.Listener`. Manages service binding, active `VtSession`, `currentIndex`, `requestedTab`, `shortcutKeys`, Back callbacks, dialogs, and toast replacement. |
| `Host` / `Bar` / `Tabs` / `Find` / `Keys` | Inner target adapters wiring `VtView.Host`, `TabBarView.Target`, `TabListView.Target`, `SearchBarView.Target`, and `ExtraKeysView.Target` to activity state and `Privacy`. |
| `TerminalLayout` | Builds the terminal view tree, permission banners, status/backup progress overlay, and `ProgressLine`; drives root insets and `keysFollowIme` IME translation. |
| `SearchBarView` / `SearchExtraKeys` | Hosts the single-line search bar (`Target`: `search`, `step`, `close`), match counter, and pure code-point-safe extra-key routing/editing (`SearchEditState` -> `SearchExtraKeyResult`). |
| `TerminalLinks` | Dispatches `http`/`https`, `file`, and other schemes for an activity via Custom Tabs, `Documents.fileLink`, or `ACTION_VIEW` with privacy checks and a shared toast callback. |
| `NotificationPermission` / `LocalNetworkPermission` / `BatteryOptimization` | Shared availability checks, one-time runtime request helpers (`MainActivity` prefs), and system settings fallbacks used by terminal banners and `SettingsActivity`. |
| `Ui.kt` extensions | Shared `dp`/`line`, theme color/drawable lookups, `terminalBackground`/`terminalControlColor`/`terminalControlTint`/`terminalControlBackground`/`terminalIconButton`, `openPackageSettings`, `activityPreferences`, `requestPermissionOnce`, `monospaceMessage`, and `showPrivate`. |

## Public entry points

- Exported `MAIN` / `LAUNCHER` `MainActivity` (`singleTask`, `adjustResize`, `Theme.Appine.Terminal`); reads `MainActivity.EXTRA_TAB` (`"tab"`, `VtSession.id`) on fresh non-history creation and `onNewIntent`.
- `TerminalService.Listener` callbacks (main thread): `onProgress`, `onMachineReady`, `onSessionsChanged`, `onTabStatus`, `onBell`, `onClipboardRead`, `onOpenUrl`, `onDisplayWindowsChanged`, `onSettingsChanged`, `onNotice`, and `onRestarting`/`onExitAll`.
- `Privacy.Listener.onPrivacyUnlocked` retries notices and clipboard reads. Activity result contracts handle `RequestPermission`; `dispatchKeyEvent`, `onProvideKeyboardShortcuts`, and `OnBackPressedCallback`s handle key/Back routing.

## Data flow / lifecycle

### Launch, configuration, and binding

- `attachBaseContext` calls `super` and, when `Settings.terminalTheme` forces dark or light, calls `applyOverrideConfiguration` with an empty `Configuration` setting only `uiMode` (`Settings.terminalNightOverride`), keeping orientation and screen dimensions dynamic; `THEME_SYSTEM` leaves the configuration unoverridden. Manifest `configChanges` handles orientation, screen/layout sizes, keyboard/navigation, and `uiMode` in place.
- `onConfigurationChanged`, `onStart`, `onResume`, and `onSettingsChanged` check `Settings.needsThemeRecreation` (recreating only when the stored theme choice changes or `THEME_SYSTEM` observes a flipped night bit). Locale, density, and font scale use normal recreation.
- `onCreate` applies `DynamicColors.applyToActivityIfAvailable` before `super.onCreate`, records `appliedTheme` and `appliedLight`, registers the Back callbacks, initializes notification permission and `keepScreenOn`, migrates integer `font_size` pixels to float `font_size_dp` at current density (default `12f`), and builds `TerminalLayout`. After `setContentView`, `updateTerminalBackground(terminalBackground())` initializes the root and control backgrounds and status/navigation icon contrast; `VtView.Host.onBackgroundColor` follows accepted frame background changes. Transparent system bars show that root background. Theme/configuration guards and service binding remain independent.
- `EXTRA_TAB` is read only when `savedInstanceState == null` and `FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY` is clear; `onNewIntent` replaces the intent, updates `requestedTab`, and calls `showRequestedTab()`.
- `onStart` checks theme recreation first (returning before binding so `bound` guards `unbindService`), runs `onSettingsChanged()` (`fillWide`, `englishKeyboard` on both `VtView` and `SearchBarView`, `showTabList`), calls `startForegroundService`, and binds `TerminalService` with `BIND_AUTO_CREATE`.
- `onServiceConnected` records `service`, registers the listener, replays `onMachineReady` (if `machine != 0` or `startError != null`) or `onProgress`, sets `tabBar.setDisplayVisible(s.displayWindowCount > 0)`, and runs `onNotice()`. Progress and start errors hide `VtView` and show `statusBox`; readiness shows `VtView` and selects a session. Unlocked `onNotice` displays a long toast when `notice.toast` is true or a `showPrivate` alert dialog otherwise.
- `onResume` refreshes prompts and posts `deliverClipboardRead()`. `onPause` clears `shortcutKeys`, closes the tab list, and in privacy mode cancels `toast` and denies any open clipboard question. `onStop` dismisses `portMappingsDialog` and any clipboard question, unregisters, unbinds if `bound`, and clears `service`. `onDestroy` detaches `layout.screen.attach(null)`.

### Sessions, tab list, display switcher, and closing

- `showRequestedTab` holds nonnegative `requestedTab` until `machine != 0`, then resolves and consumes it (even on miss). Otherwise `onMachineReady` selects the first live match among: activity `current`, `service.current`, `service.focus`, or `sessions.last()`, calling `newSession()` if empty.
- `newSession()` requires `machine != 0` and passes `current?.cwd()` (null selects login home) to `service.createSession`. `Host.onGrid` starts the current shell once grid dimensions exist.
- `show(session, keepTabList)` closes the tab list unless `keepTabList`, always closes search, updates `current` (dismissing any prior session's clipboard question on identity change), jumps `progressLine`, sets `service.current`, attaches and focuses `VtView`, calls `renderTabs()`, and calls `deliverClipboardRead()`.
- `renderTabs()` snapshots `service.sessions`, updates `currentIndex`, renders `tabBar` and an open `tabList` (closing `tabList` if empty). `onDisplayWindowsChanged(count, activeId, openedFirst)` updates `tabBar.setDisplayVisible(count > 0)` and launches `DisplayActivity` (`FLAG_ACTIVITY_REORDER_TO_FRONT`) when `openedFirst` is true while resumed and unlocked; `Bar.openDisplay` also launches `DisplayActivity` when unlocked and `guiAvailable && displayWindowCount > 0`.
- `onTabStatus()` refreshes `tabBar`, `tabList`, and `progressLine` (`jump = false`). `onBell()` forwards to `VtView.bell()`. `onRestarting()` dismisses `portMappingsDialog`, closes list and search, clears `current`, hides `□`, resets `progressLine`, detaches `VtView`, and shows "Restarting…". `onExitAll()` calls `finish()`.
- `confirmClose` closes idle targets immediately and prompts once (singular title or quantity plural) if any target has `VtSession.busy`, filtering out sessions removed while open and refocusing `VtView` on dismissal. `close(targets)` sorts `current` last so closing multiple tabs does not attach/start intermediate tabs; when `current` disappears, `onSessionsChanged` selects `sessions.getOrNull(currentIndex.coerceAtMost(lastIndex))` with `keepTabList = true`, or finishes the activity when `sessions` becomes empty with `machine != 0`.
- `toggleTabList` requires unlocked state and nonempty sessions; opening updates `updateTabListControls` (setting `IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS` on `content` and highlighting `⧉`) and enables `closeTabListOnBack`. Closing restores `IMPORTANT_FOR_ACCESSIBILITY_AUTO`, disables Back callback, and refocuses `VtView` only if the list held focus.
- Overflow `⋮` opens `PopupMenu` (`Gravity.END`, `ThemeOverlay.Appine.CheckPopup`, `Widget.Appine.MorePopup`): Find (requires `current != null`), Clear screen (requires native `tab != 0 && !altScreen`), Reset terminal (requires `tab != 0`), Close other/all tabs (snapshotted at menu open), Keep screen on (`keep_screen_on` pref, toggling `FLAG_KEEP_SCREEN_ON`), Port mappings, and Settings (`SettingsActivity`). `showPortMappings` opens a `showPrivate` dialog fetching a snapshot (`port_mapping_row`: protocol, Linux port -> phone port), displays `phone_lan_ip` and Copy IP when nonempty with a LAN IP (rechecking privacy on copy, showing `address_copied` toast on API < 33, and dismissing), and guards callbacks against dismissal or service replacement.

### Permission banners

- `TerminalLayout` stacks three `48 dp` (`14 dp` text, `16 dp` horizontal padding, `KEYBOARD_TAP` haptics) banners above the terminal: notification, battery, and local network. Each banner shows when `!granted()` and its `MainActivity` pref flag (`dismissed_notification_prompt`, `dismissed_battery_prompt`, `dismissed_local_network_prompt`) is false; unlocked dismissal persists the flag independently of request history (`requested_notifications`, `requested_local_network`).
- `NotificationPermission.initialize` seeds `requested_notifications` (`lastUpdateTime > firstInstallTime` on upgrades if unset). Unlocked `enable` requests `POST_NOTIFICATIONS` once on Android 13+ (when not granted, not attempted, and `!shouldShowRequestPermissionRationale`) via `requestPermissionOnce`, else opens `ACTION_APP_NOTIFICATION_SETTINGS` (falling back to `ACTION_APPLICATION_DETAILS_SETTINGS`).
- `BatteryOptimization` checks `isIgnoringBatteryOptimizations` and launches `ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS` (falling back to `ACTION_APPLICATION_DETAILS_SETTINGS`).
- `LocalNetworkPermission.granted` returns true below Android 17 (API 37); on API 37+ `enable` calls `requestPermissionOnce` for `ACCESS_LOCAL_NETWORK` (same `NEARBY_DEVICES` group; one grant covers all guest sockets) before falling back to `ACTION_APPLICATION_DETAILS_SETTINGS`.

### Search and extra-key focus

- `openSearch` (Find or `Ctrl+Shift+F` with `current != null`) closes the tab list, cancels held extra keys, swaps `tabBar` for equal-height `searchBar` (preserving terminal row count), focuses and selects all retained query text, posts `showSoftInput`, triggers `VtView.search`, and enables `closeSearchOnBack`.
- `SearchBarView` disables suggestions, extract UI, and fullscreen IME; `setEnglishKeyboard` sets `imeHintLocales` (`Locale.ENGLISH` or null) and restarts input on change. Counts display `selected/total` (`0/0` on miss, empty when needle is empty). Field hardware Enter / numpad Enter / IME Search step older (Shift reverses); buttons request `KEYBOARD_TAP`.
- `Keys.key` and `Keys.text` route through `SearchExtraKeys`: returns if locked, closes the tab list, and when `SearchBarView.hasInputFocus` is true routes into `SearchBarView.extraKey`/`extraText` and always calls `modifiersUsed()` (clearing one-shots, keeping locked modifiers) without leaking to `VtView`.
- In focused search, extra Escape closes even with Ctrl/Alt; other Ctrl/Alt combos and terminal-only keys are consumed; Up/Down step; Left/Right collapse selection or step by Unicode code point (`Character.offsetByCodePoints`); Home/End move to ends (Shift extends from anchor); Del removes selection or preceding code point; text strips CR/LF and replaces selection or inserts at caret.
- Closing search (`×`, Escape, `closeSearchOnBack`, tab switch, or `onRestarting`) cancels repeats, clears `VtView` search marks, restores `tabBar`, refocuses `VtView`, and retains the field's text.

### Hardware shortcuts, volume keys, layout, and IME animation

- `dispatchKeyEvent` consumes everything while locked. While `tabList.isVisible`, `searchBar.isVisible`, or `KEYCODE_ESCAPE in shortcutKeys`, it intercepts Escape (closing list first, else search) and tracks it in `shortcutKeys`. First key-downs for shortcuts (`!Alt && !Meta && Ctrl`) or active volume switches add the key code to `shortcutKeys` (cleared in `onPause`); matching `ACTION_UP`s are removed and swallowed before `VtView` can emit Kitty key releases.
- Shortcuts (`onProvideKeyboardShortcuts`): `Ctrl+Shift+T` (new tab, first press), `Ctrl+Shift+W` (`confirmClose`, first press), `Ctrl+Shift+F` (`openSearch`, first press), `Ctrl+Tab` / `Ctrl+Shift+Tab` (wraparound `switchBy`, repeats allowed), `Ctrl+Shift+Up`/`Down` (`jumpToPrompt`, repeats allowed; passes through on alternate screen or `tab == 0`). Volume Up/Down cycles tabs when `Settings.volumeKeysSwitchTabs` is on and `sessions.size >= 2` (emitting `KEYBOARD_TAP`, consuming repeats while in `shortcutKeys`, falling through to system volume otherwise).
- `TerminalLayout` stacks `bars` (`tabBar` / `searchBar`) above `overlay`, which layers `content` (banners, weighted `body` containing `VtView`, centered `statusBox` with `status`, `statusProgress` `LinearProgressIndicator`, and `statusCancel` outlined `MaterialButton`, and top `1 dp` `ProgressLine`) beneath full-size `TabListView`.
- With decor fitting off, root insets apply `(systemBars | displayCutout | ime)` padding with `maxOf(room.bottom, mandatorySystemGestures().bottom)` so extra keys clear landscape cutouts and gesture strips without shifting `tabBar` downward; `clipToPadding = false` on `root`, and `clipChildren = false` on `overlay` and `content`, allow `keysFollowIme` (`DISPATCH_MODE_STOP`) to translate extra keys smoothly from their drawn bottom (`keys.bottom + keys.translationY`) to their end layout across interruptions without regridding every frame.

### Input, clipboard, links, imports, and shared UI

- `Host.onInput` rechecks `Privacy.locked`; writes to running `current` or closes an ended `current` on CR/LF. `Host.onFocus(session, data)` writes mode-1004 focus bytes to the supplied running session when unlocked. `Host.onZoom(fontPx)` persists `fontPx / density`.
- `onClipboardRead(sessionId)` verifies `current?.id == sessionId` and `service?.current === session`; if `clipboardQuestion` is already open it returns `promptActive`, otherwise claims `session.clipboardReads.beginPrompt` (requiring `RESUMED`, `hasWindowFocus()`, unlocked, cancelling session deadline). Empty/missing item 0 replies `""`; nonempty `coerceToText` opens one `showPrivate` dialog previewing `truncatePreview(text, 300)` (surrogate-safe). Dismissal checks `clipboardQuestion === dialog`, answers full text only if Allow succeeded and `RESUMED && !locked` (else null -> empty reply), refocuses `VtView`, and retries `deliverClipboardRead()`. `dismissClipboardQuestion` denies only an open prompt on session switch, stop, or privacy pause.
- `Host.onLink` -> `TerminalLinks.open`: case-insensitive `http`/`https` opens an unpinned `CustomTabsIntent` (`CATEGORY_BROWSABLE`); `file:` spawns `appine-link` to call `Documents.fileLink` and opens via `ACTION_VIEW` with read grant (checking `!isDestroyed && !locked` on UI thread, toasting remote/hidden/missing); other schemes launch browsable `ACTION_VIEW`. `onOpenUrl` (guest browser bridge) requires `!locked && hasWindowFocus()`.
- Linux file commands access host shared storage through the native `/sdcard` and `/storage/emulated/0` mounts. The terminal file picker, import/cancel tab control, retained copy worker, result dialog, and copy-path action are retired; backup and diagnostic pickers remain separate.
- `Ui.kt` & shared `res/`: `terminalBackground()` keeps the light/dark terminal defaults. Muted `terminalControlColor(false, backgroundColor)` uses `colorOnSurfaceVariant` at contrast >= 4.5:1, otherwise the higher-contrast black/white; selected text pairs `colorOnPrimaryContainer` with a filled `colorPrimaryContainer`. `terminalControlBackground` draws 12 dp Material corners inset 4 dp with a ripple; `terminalIconButton` uses vector icons, 12 dp padding, haptics and accessible tooltips. `Theme.Appine` supplies green Material role colors and night aliases; `Theme.Appine.Terminal` inherits its DayNight behavior with terminal window background, transparent system bars and contrast enforcement disabled. The shared page toolbar has minimum height 72 dp and title/subtitle roles; settings layouts, `MaterialSwitch`, locales and diagnostic/backup resource contracts remain shared.

## Dependencies (inbound / outbound)

### Inbound

- `android/build`: `AndroidManifest.xml` declares `MainActivity`, themes, and XML configs (`DisplayActivity` and `NotificationActivity` also use `Theme.Appine.Terminal`).
- `android/service`: calls `TerminalService.Listener`; foreground notification launches `MainActivity` (without `EXTRA_TAB`). `android/reports`: tab notifications supply `EXTRA_TAB`. `android/privacy`: triggers `onPrivacyUnlocked`.
- `android/vtview` / `android/vtgestures`: call `VtView.Host` and `Ui.kt` (`themeDrawable`, `monospaceMessage`, `showPrivate`).
- `android/tabbar` / `android/keys`: call `MainActivity` adapters and `Ui.kt` (`dp`, `line`, `themeColor`, `themeDrawable`, `terminalBackground`, `terminalControlColor`, `touchFeedback`) plus shared `strings.xml`.
- `android/display`: uses `Ui.kt` (`dp`, `line`, `themeColor`, `touchFeedback`, `showPrivate`), `Theme.Appine.Terminal`, and shared `strings.xml`.
- `android/settings` / `android/licenses`: use `layout/page.xml`, `Ui.kt` helpers, and shared `strings.xml`; `android/settings` also uses `layout/preference_switch.xml` and the three permission helpers; `android/reports`, `android/documents`, `android/service`, `android/setup` also use shared `strings.xml`.
- `android/tests`: `SearchExtraKeysInstrumentedTest`, `TerminalInputTest`, `MainActivityTest`, and `DisplayTest` exercise `SearchBarView`/`SearchExtraKeys` and `MainActivity`.

### Outbound

- `android/service`: `TerminalService` (machine, sessions, `current`/`focus`, notices, backup state/cancel, port mappings, `guiAvailable`, `displayWindowCount`).
- `android/display`: `MainActivity.openDisplay` launches `DisplayActivity`.
- `android/vt` / `android/vtview` / `android/vtgestures` / `android/vtcore`: `VtSession`, `VtView` (attach, grid, input/focus, bell, search, prompt jumps, zoom), and `truncatePreview`.
- `android/tabbar` / `android/keys`: `TabBarView`, `TabListView`, `ProgressLine`, and `ExtraKeysView`.
- `android/documents` / `android/privacy` / `android/settings`: `Documents.fileLink`, `Privacy.locked`/`protect`, and `SettingsActivity` / `Settings`.
- AndroidX / Material / Platform: `FragmentActivity`, `DynamicColors`, `OnBackPressedCallback`, `ActivityResultContracts`, `WindowInsetsCompat`/`WindowInsetsAnimationCompat`, `CustomTabsIntent`, `ClipboardManager`, `InputMethodManager`, `PowerManager`, `NotificationManager`.

`Host.onBackgroundColor` updates the layout and fixed controls only after an accepted frame;
resize-rejected frames cannot recolor chrome. The tab-list overlay retains its raised Material surface.

## Invariants and gotchas

- Apply `DynamicColors.applyToActivityIfAvailable` before building `TerminalLayout`, and assign `layout` before attaching `root` so `onGrid`/input/search callbacks see initialized views.
- Keep `applyOverrideConfiguration` limited to `uiMode` on forced themes so manifest `configChanges` handles rotation/resize without pinning screen dimensions, and guard `onStart` service binding with `bound` when recreating early for theme changes.
- Intents carry `VtSession.id`, while list/focus actions pass `VtSession` identity; `currentIndex` is solely for choosing a replacement when `current` closes.
- Window focus gates `onClipboardRead` claims while an open preview dialog holds focus itself; settling a batch depends on `clipboardQuestion === dialog` identity and `RESUMED && !locked` at dismissal.
- `showPrivate` protects the dialog window, while `MainActivity` separately checks `Privacy.locked` at every final input, focus, clipboard, link, import, port-copy, and display-launch action; new activity toasts cancel the previous toast and are suppressed while locked.

- Completed `file:` link lookups check `isDestroyed` and `Privacy.locked` on the UI thread regardless of intervening tab switches.
- Keep placeholder order (`%1$s`, `%2$d`, `^1`, positional port args) and all five `values*/strings.xml` locales synchronized because `lintDebug` treats missing/mismatched translations as errors.

## Open questions

- Should a single-target "Close other tabs" confirmation identify the affected tab?
- Should a clipboard read answer ever be remembered for a session?
- Should entering a search query select its newest match before the first step?

## To verify

- Physical-device layout and gesture checks: interrupted `keysFollowIme` animations, landscape side cutouts, gesture-pill clearance (visible and hidden), Back with active search, multi-window/split-screen `DisplayActivity` auto-open, and `TabListView` TalkBack traversal.
- Hardware keyboards and audio/feedback: chord and volume-key delivery, held repeats, and physical haptic behavior across vendor keyboards and OEM settings.
- System integrations: vendor notification/battery/API 37 `ACCESS_LOCAL_NETWORK` dialogs and settings fallbacks, external link viewers / Custom Tabs, and OAuth/browser callback flows.
- Multi-window and lifecycle races: clipboard focus timing and import-result delivery across focus changes, privacy unlock, and recreation.
- Localization and theming: language switching, tab restoration, translated label wrapping at large font scales (including `backup_finalizing` and display labels in `zh-Hant`/`ja`/`ko`), and `statusCancel` / control / selection-menu contrast under device wallpaper palettes.
