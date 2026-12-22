# android/privacy Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/privacy.md` for the paired decision history (the pre-split boundary is D4 in `.agents/decisions/android/terminal.md`; privacy decisions not yet distilled into that snapshot remain in f61072f3 Decision 1 and c7309c0c Decision 3 with their android/terminal tags).
>
> Verified: 2026-12-17 (full refresh: 9 claims independently verified — 9 confirmed, 0 partial, 0 refuted)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: restored Material shield presentation without changing authentication gates)

## Responsibilities

`android/privacy` owns the app-wide authentication gate, process-local unlock state, secure activity and dialog windows, the locked-page shield, fresh authorization for log and backup exports, and the activity that authenticates private notification address and report copies.

Root: `Privacy.kt` and `NotificationActivity.kt` in `android/app/src/main/java/io/github/mthli/appine/`, and `layout/privacy_shield.xml`, `drawable/privacy_emblem.xml`, and `drawable/ic_lock.xml` under `android/app/src/main/res/`.

Outside the module: shared strings, themes, and `Ui.kt` (including `showPrivate`) belong to `android/terminal`; application startup is `android/native`'s; manifest and biometric dependency are `android/build`'s; instrumentation tests belong to `android/tests`. Settings controls and export handoff are `android/settings`'s; the `settings` preferences store is `android/service`'s; notification redaction/routing and diagnostic archives are `android/reports`'s; provider denial and grant revocation are `android/documents`'s. Call sites keep their own last-moment input, clipboard, browser, and export checks.

## Key types

- `Privacy` — process-local authentication controller (`internal object`, `Application.ActivityLifecycleCallbacks`) tracking `Gate` instances per `FragmentActivity`, `started` activities, registered mode listeners, weak `Dialog` references, `unlocked`, and `epoch`.
- `Privacy.Listener` — activity callback interface with `onPrivacyUnlocked()` and default no-op `onPrivacyLocked()` (invoked when `Gate.cover()` hides an activity).
- `Privacy.ExportListener` — activity callback interface with `onLogExportAuthorized(authorization)` and default no-op `onBackupExportAuthorized(authorization)`.
- `Privacy.ExportAuthorization` — token carrying `generation` (`epoch`), `privacyEnabled`, and `purpose: Purpose` (default `EXPORT_LOGS`) so log and backup export grants cannot substitute for each other.
- `Privacy.Purpose` — enum distinguishing `UNLOCK`, `ENABLE`, `DISABLE`, `EXPORT_LOGS`, and `EXPORT_BACKUP`.
- `Privacy.Request` — `ViewModel` per `FragmentActivity` preserving pending authentication `purpose`, `epoch`, and `succeeded` across configuration recreation (never across process death).
- `Privacy.Gate` — private per-activity helper managing `BiometricPrompt`, the non-cancelable fullscreen `FLAG_SECURE` shield `Dialog`, `resumed` state, and one-shot `deferUnlock`.
- `NotificationActivity` — non-exported `FragmentActivity` (`Theme.Appine.Terminal`) authenticating private notification copy actions before delegating to `Notifications.copyNotificationText` and finishing.

## Public entry points

- `Privacy.install(app)` — registered by `MainApplication` (skipping `:venus`) to attach activity lifecycle callbacks and a `RECEIVER_NOT_EXPORTED` `ACTION_SCREEN_OFF` receiver.
- `Privacy.locked(context)` — shared predicate checked by protected operations across activities, dialogs, services, and receivers.
- `Privacy.requestMode(activity, enabled)`, `Privacy.requestLogExport(activity)`, `Privacy.requestBackupExport(activity)`, `Privacy.canExport(context, authorization, purpose)`, and `Privacy.deferNextUnlock(activity)` — Settings mode and export flows.
- `Privacy.protect(dialog)` — registers dialog windows weakly and applies `FLAG_SECURE` immediately and on mode changes.
- `Privacy.addListener` / `Privacy.removeListener` — notifies `TerminalService` and `DisplayActivity` on privacy mode changes.
- `NotificationActivity` — receives private notification copy `PendingIntent`s created by `Notifications` when privacy mode is enabled.

## Data flow / lifecycle

### Gate lifecycle, window security, and authentication

- `Privacy.install` registers `ActivityLifecycleCallbacks` and a non-exported `ACTION_SCREEN_OFF` receiver. Screen-off increments `epoch`, calls `lock()`, and cancels any active `BiometricPrompt` on every gate.
- `onActivityPostCreated` creates a `Gate` for every `FragmentActivity` (`MainActivity`, `DisplayActivity`, `SettingsActivity`, `LicensesActivity`, `LicenseActivity`, `NotificationActivity`) and calls `refresh()`. `Gate.refresh()` sets or clears `FLAG_SECURE` on `activity.window` from `Settings.privacyMode`, calling `cover()` if `locked(activity)` or `reveal()` if `resumed || !enabled`.
- `Privacy.locked(context)` returns true when `Settings.privacyMode(context)` is true AND (`!unlocked` OR `!deviceAvailable(context)` OR no gate has `resumed == true`), where `deviceAvailable` requires `PowerManager.isInteractive && !KeyguardManager.isDeviceLocked`.
- `onActivityPreStarted` adds the activity to `started` and refreshes; `onActivityPostResumed` runs `Gate.resume()`; `onActivityPaused` sets `resumed = false` without covering visible content; `onActivityStopped` removes the activity and calls `lock()` only when `started.isEmpty() && !activity.isChangingConfigurations` (preserving unlock across internal navigation and recreation); `onActivityDestroyed` destroys the gate and clears the shield dialog.
- `lock()` increments `epoch` if `unlocked` was true, sets `unlocked = false`, and calls `cover()` on all gates. `cover()` hides `android.R.id.content` (`View.INVISIBLE`), shows the non-cancelable fullscreen `FLAG_SECURE` shield `Dialog` (`R.layout.privacy_shield`, `R.style.Theme_Appine_Terminal`, `colorSurface` background, `360 dp` max column width with Unlock and Leave buttons), and calls `(activity as? Listener)?.onPrivacyLocked()`.
- `reveal()` dismisses the shield, sets `content.visibility = View.VISIBLE`, and if `resumed` calls `(activity as? Listener)?.onPrivacyUnlocked()`.
- `Gate.authenticate(purpose)` requires `request.purpose == null`, a live activity, `deviceAvailable`, and `BiometricManager.BIOMETRIC_SUCCESS` for `BIOMETRIC_STRONG or DEVICE_CREDENTIAL` (showing a long `privacy_unavailable` toast otherwise). It calls `lock()` before launching `BiometricPrompt` (because device-credential prompts may stop the activity), records `purpose`, `epoch`, and `succeeded = false` in `Request`, and shows the prompt titled for `EXPORT_LOGS`, `EXPORT_BACKUP`, or `settings_privacy`.
- `Gate.complete()` (invoked from `onAuthenticationSucceeded` and `Gate.resume()`) completes only when `request.succeeded && resumed && deviceAvailable(activity)` and `request.epoch == epoch`. It sets `unlocked = true`, applies `changeMode` for `ENABLE`/`DISABLE`, refreshes all gates, and invokes `notifyExportAuthorized` for export purposes.
- `changeMode(context, enabled)` calls `Settings.setPrivacyMode(context, enabled)` (which also clears `file_access` when enabling); when enabling, it calls `Documents.revokeAccess(context)` and cancels every active notification except id 1. In both cases it calls `Documents.rootsChanged(context)`, updates `FLAG_SECURE` on weakly tracked `dialogs`, invokes `listeners`, and refreshes all gates.

### Fresh export authorization and notification copy

- `requestLogExport` and `requestBackupExport` run `authenticate(purpose)` when `Settings.privacyMode` is true, or immediately deliver `ExportAuthorization(epoch, privacyEnabled = false, purpose)` when privacy mode is disabled.
- `canExport(context, authorization, purpose)` verifies `authorization.purpose == purpose`, `authorization.generation == epoch`, `authorization.privacyEnabled == Settings.privacyMode(context)`, `!locked(context)`, and `deviceAvailable(context)`. Ordinary `UNLOCK` authentication never calls `notifyExportAuthorized`.
- `deferNextUnlock(activity)` sets `gate.deferUnlock = true` only while `!gate.resumed`. On the next `Gate.resume()`, the one-shot flag suppresses automatic `BiometricPrompt` launch while keeping the shield visible (`locked` remains true); it does not survive gate recreation.
- `NotificationActivity` hosts an empty `FrameLayout`, receives `Notifications` copy intents created while privacy mode was on, waits for `onPrivacyUnlocked()`, invokes `Notifications.copyNotificationText(this, intent)`, clears `intent`, and calls `finish()`. Normal notification copies target `Notifications.ReportReceiver`; ongoing service controls (`EXIT_ALL`, `CANCEL_SWITCH`, `CANCEL_BACKUP`, `TOGGLE_KEEP_AWAKE`) remain direct service intents available while locked.

### Shield presentation

The shield uses a 96 dp lock emblem with primary-container roles, HeadlineMedium/BodyLarge
text, a minimum-56 dp unlock control and 48 dp Leave control. Authentication, secure windows,
export authorization and activity lifecycle behavior remain unchanged.

## Dependencies (inbound / outbound)

### Inbound

- `android/native` (`MainApplication`: calls `Privacy.install`).
- `android/build` (`AndroidManifest.xml`: registers `NotificationActivity`, `androidx.biometric`).
- `android/terminal` (`MainActivity`, `TerminalLinks`, `Ui.showPrivate`, `NotificationPermission`, `LocalNetworkPermission`, `BatteryOptimization`).
- `android/display` (`DisplayActivity`: implements `Privacy.Listener` for surface security, IME/input/clipboard teardown on lock, and mode listeners).
- `android/settings` (`SettingsActivity`, `SettingsFragment`, `ChoiceDialog`: mode toggle, export authorizations, `deferNextUnlock`, `protect`).
- `android/licenses` (`LicensesActivity`, `LicenseActivity`: automatic `FragmentActivity` lifecycle protection).
- `android/service` (`TerminalService`: mode listener stopping dir tracking/redacting ongoing notification, `Privacy.locked` checks on clipboard/inFront).
- `android/reports` (`Notifications`: `Privacy.locked` check on clipboard copy, routing copy actions to `NotificationActivity` under privacy mode).
- `android/tests` (`PrivacyTest`, `BackupTest`, `DiagnosticsTest`, `DisplayTest`, `TerminalInputTest`, `GpuTest`).

### Outbound

- `android/service` (`Settings.privacyMode`, `Settings.setPrivacyMode`).
- `android/reports` (`Notifications.copyNotificationText`).
- `android/documents` (`Documents.revokeAccess`, `Documents.rootsChanged`).
- `android/terminal` (localized strings, `R.style.Theme_Appine_Terminal`, `dp`, `themeColor`).
- AndroidX Biometric 1.1.0, `FragmentActivity`, `ViewModelProvider`, `PowerManager`, `KeyguardManager`, `NotificationManager`, and `WindowManager.LayoutParams.FLAG_SECURE`.

## Invariants and gotchas

- Unlock state is strictly process-local; neither saved instance state nor preferences can unlock an activity. Pending authentication `Request` state survives configuration recreation only, never process death.
- A visible paused page does not cover its content until the last started activity stops or `ACTION_SCREEN_OFF` fires, yet `Privacy.locked` returns true whenever no gate is resumed or `deviceAvailable` is false, blocking protected operations immediately.
- Dialog windows do not inherit `FLAG_SECURE` from their host activity; every dialog must go through `Ui.showPrivate()` or `Privacy.protect`, and `Gate.resume()` dismisses and re-creates the shield above restored `DialogFragment` windows.
- `ExportAuthorization` binds `purpose` (`EXPORT_LOGS` vs `EXPORT_BACKUP`), `epoch`, and `privacyEnabled`; `canExport` must always be rechecked before generating or handing off an archive.
- Enabling privacy mode clears `file_access`, revokes provider grants, and cancels active non-ongoing notifications, while retaining background guest processes, terminal sessions, and rootfs files (access protection, not encryption or erasure). Disabling privacy mode never restores `file_access` or prior URI grants.

## Open questions

None.

## To verify

- Real biometric hardware (fingerprint/face prompts and fallback to device credentials), concurrent multi-window/split-screen visibility, and OEM lockscreen/BiometricPrompt behavior on physical devices.
