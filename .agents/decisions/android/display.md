# Wayland graphical display UI and input (android/display) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/display"`
>
> Last distilled: 2026-12-16 (HEAD = 43a73da4)

## Active

### D1: Dedicated `DisplayActivity` hosts the Wayland `SurfaceView` with `setSecure`, insets, and on-demand VSync

- **What**: `DisplayActivity` (`FragmentActivity`) hosts the fullscreen Wayland `SurfaceView` separately from `MainActivity` so `Privacy` enforces `FLAG_SECURE` and lock shielding automatically, applies `SurfaceView.setSecure` (recreating the `SurfaceView` on privacy toggle), pads via `WindowInsetsCompat` (system bars, cutout, IME), paces VSync on demand with `Choreographer` only while resumed and unlocked, auto-finishes at zero windows, and shows a collapsible auto-fading floating toolbar.
- **Why**: Graphical Wayland output needs fullscreen hosting isolated from the terminal view while strictly honoring Privacy Mode, Android system/IME insets, and background power constraints.
- **Tradeoffs**: Switching between Terminal and GUI uses activity transitions (`FLAG_ACTIVITY_REORDER_TO_FRONT`) and detaches the native `Surface` while hidden.
- **Watch out**: Split-screen multi-window focus transitions and hardware display rotation on physical devices still require real-device verification.
- **Source**: de5bb148

### D2: Input splits into JVM-testable `DisplayKeys`/`DisplayTouchpad`, single-row `DisplayExtraKeysView`, and `DisplayInputView`

- **What**: Display input separates pure-logic `DisplayKeys` (Android-to-evdev and XKB bitmasks) and `DisplayTouchpad` (1-finger accelerated move/tap, double-tap-drag, 2-finger tap/scroll, 3-finger tap with reusable move buffers) from the compact single-row `DisplayExtraKeysView` (`ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`, arrows with one-shot/long-press lock) and the `DisplayInputView` overlay hosting `InputConnection`, hardware pointer/keyboard routing, a `resetting` guard for Privacy-lock button releases, toolbar mode/keyboard toggles, and recent-tap auto-IME summoning.
- **Why**: Touchscreen desktop control, hardware peripherals, IME composition, and modifier keys need Privacy-safe input routing while keeping gesture and scancode logic testable on the JVM.
- **Tradeoffs**: `DisplayExtraKeysView` duplicates a small amount of touch-repeat boilerplate from `ExtraKeysView` to stay decoupled from terminal-specific pages and VT key encoding.
- **Watch out**: Physical Bluetooth keyboards/mice and vendor soft keyboards (such as Gboard CJK composing) may expose edge cases not covered by emulator tests.
- **Source**: 9de424ff

### D3: Toolbar dialogs, foreground-only bidirectional clipboard sync, and full lock teardown extend `DisplayActivity`

- **What**: `DisplayActivity` adds a toolbar window-count badge with switcher/closer dialog and manual HiDPI scale picker (`Auto`, `100%`, `125%`, `150%`, `200%`, both using `showPrivate()`), foreground-only unlocked bidirectional `ClipboardManager` sync bounded by `truncateUtf8` (1 MiB) with host/guest echo deduplication, and Privacy Mode lock teardown (`onPrivacyLocked()`, `SurfaceView.setSecure` recheck/recreation, dialog dismissal, host-offer revocation, surface detach) backed by `DisplayInputUnitTest`.
- **Why**: Users need dynamic multi-window switching, HiDPI scale overrides, and copy/paste with Android without leaking clipboard data or dialogs while backgrounded or locked under Privacy Mode.
- **Tradeoffs**: Clipboard sync pauses whenever `DisplayActivity` is backgrounded or locked, and non-text Android clipboard items are coerced to plain text or ignored when empty.
- **Watch out**: OEM clipboard toast behavior or focus transitions may trigger extra `OnPrimaryClipChangedListener` callbacks, relying on identical-text deduplication to prevent echo loops.
- **Source**: 23a6ba8d

### D4: Input hardening tracks stylus buttons, resets preedit on reconnect, fixes extra-key width, and centralizes `activeMachine()`

- **What**: `DisplayInputView` tracks `BUTTON_STYLUS_PRIMARY`/`BUTTON_STYLUS_SECONDARY` in `TRACKED_MOUSE_BUTTONS`, passes `0` to `syncMouseButtons` on mouse `ACTION_CANCEL`, and calls `clearComposing` in `onCreateInputConnection`; `DisplayExtraKeysView.onMeasure` unconditionally updates the final key's remainder width; and `DisplayActivity` routes `machineHandle()`, `toggleTouchMode()`, and `closeActiveWindow()` through `activeMachine()`.
- **Why**: Independent verification surfaced stuck stylus/mouse buttons, stale native preedit across `InputConnection` recreation, stale right-edge extra-key widths on resize, and inconsistent `guiAvailable` handle reads.
- **Tradeoffs**: Stylus primary/secondary buttons share `BTN_LEFT`/`BTN_RIGHT` state with mouse buttons without separate refcounting for simultaneous holds.
- **Watch out**: `DisplayInputConnection.sendKeyEvent` still drops all keys when Privacy Mode is locked rather than delegating system keys to `super` like `onKeyDown`/`onKeyUp` (tracked as technical debt in `.agents/maps/android/display.md`).
- **Source**: d61dc77c

### D5: `DisplayTouchpad` emits `scrollStop` on active axes and `DisplayInputView` batches X/Y scroll frames atomically

- **What**: `DisplayTouchpad` tracks `scrollAxisXActive`/`scrollAxisYActive` and emits `Sink.scrollStop` once via `stopScrollIfActive` when leaving two-finger mode, on a third finger, or on `cancel()`, while `DisplayInputView` batches touchpad and hardware wheel `ACTION_SCROLL` deltas into single `Native.displayPointerAxis` calls and routes `scrollStop` through `machineForRelease()` so `resetInput()` terminates active scrolls under Privacy lock.
- **Why**: Missing finger-scroll termination broke GTK3/Firefox APZ kinetic fling, and splitting vertical and horizontal axes across separate JNI calls prevented atomic diagonal scroll frames.
- **Tradeoffs**: Adds two active-axis flags to `DisplayTouchpad` and a `scrollStop` callback to `DisplayTouchpad.Sink`.
- **Watch out**: Real touchscreen two-finger lift jitter may still emit a brief one-finger `moveDelta` after `axis_stop` before the second finger lifts, so physical-device fling feel still needs hardware verification.
- **Source**: 6c2037fc
