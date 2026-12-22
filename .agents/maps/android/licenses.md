# android/licenses Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/licenses.md` for the paired decision history (pre-split decisions D3, D4, D13, the license-page part of D50 and D55 stay in `.agents/decisions/android/terminal.md`; the newer offline-reader decision remains in bd580227 Decision 1 with its android/terminal tag until distilled).
>
> Verified: 2026-12-17 (full refresh: 9 claims independently verified — 9 confirmed, 0 partial, 0 refuted)
>
> Maintained: 2026-12-22 (targeted verification only since the full mapping; latest change: restored tonal notice rows and reader subtitles)

## Responsibilities

`android/licenses` presents the checked-in component notices as a sorted list and an offline HTML reader, resolves catalog IDs and local document links, and preserves reading position across activity recreation.

Root: `LicensesActivity.kt`, `LicenseActivity.kt`, and `LicenseCatalog.kt` in `android/app/src/main/java/io/github/mthli/appine/`, and `layout/list_item.xml` and `values/ids.xml` under `android/app/src/main/res/`.

Outside the module: Settings' About entry (`android/settings`); shared strings, themes, `R.layout.page`, `dp`, and `themeColor` (`android/terminal`); automatic lifecycle authentication (`android/privacy`); checked-in notice HTML/JSON assets, `style.css`, dependency inventory, build, and manifest (`android/build`); instrumentation tests (`android/tests`). This module consumes those assets without owning their upkeep.

## Key types

- `LicenseCatalog` — internal singleton parsing `assets/notices/index.json` into `Entry(id, name, version, license, file, packageCount, fullText)` (`fullText = kind == "license"`), exposing `title` (`name` or `name version`) and localized `subtitle(context)` (plural package count when `packageCount > 0`, localized `license_public_domain` for `"Public domain"`, else `license`).
- `LicensesActivity` — non-exported `AppCompatActivity` rendering a Material 3 list of non-standalone `LicenseCatalog` entries (sorted case-insensitively by `name`), inflating `R.layout.list_item` into a `LinearLayout` inside a `NestedScrollView` (`id = R.id.license_list`, `clipToPadding = false`) on `R.layout.page`.
- `LicenseActivity` — non-exported `AppCompatActivity` hosting a private `Reader : WebView` inside `R.layout.page`, loading the selected `assets/notices/<file>` offline with Material theme colors injected as CSS variables and saving/restoring relative scroll position (`STATE_POSITION`).

## Public entry points

- `LicensesActivity`, launched from `SettingsFragment`'s About category (also launched directly as a lightweight `FragmentActivity` host by unrelated instrumentation tests).
- `LicenseActivity`, launched from `LicensesActivity` or from local links inside another notice document via `EXTRA_ID` (`"license_id"`). Unknown or missing IDs call `finish()` without loading a WebView.
- `LicenseCatalog.read(context)` — reads `assets/notices/index.json`.

## Data flow / lifecycle

### Catalog, navigation, and offline reading

- `assets/notices/index.json` covers Appine (`AGPL-3.0-or-later`), Fuchsia Starnix line discipline, `virglrenderer`, `libghostty-vt` and its linked libraries (`uucode`, `simdutf`, `Highway`, `Wuffs`, `translate-c`, `Zig compiler_rt`), `musl` (guest browser launcher), `JetBrains Mono`, `Alpine Linux` (reporting `packageCount` and plural package subtitle, covering busybox and bundled `doas`/`bash`/`procps-ng`/`bubblewrap` packages and dependencies), `Android libraries`, Rust crates (`crate-*`), `SQLite`, and 5 standalone license full texts (`kind: "license"`: `GPL-3.0`, `GPL-2.0`, `LGPL-2.1`, `Apache-2.0`, `MPL-2.0`). Standalone texts are filtered out of `LicensesActivity` and remain reachable via local links from component notices.
- Both activities apply `DynamicColors.applyToActivityIfAvailable`, `enableEdgeToEdge()`, and `R.layout.page` (`MaterialToolbar` inside `AppBarLayout` over `FrameLayout` `R.id.content`), padding left/right on `R.id.root` and top on `R.id.app_bar` for system bars and display cutouts (`LicensesActivity` pads bottom on `NestedScrollView`, `LicenseActivity` pads bottom on `R.id.root`).
- `LicenseActivity` resolves Material theme colors (`colorSurface`, `colorOnSurface`, `colorOnSurfaceVariant`, `colorPrimary`, `colorOutlineVariant`) on the UI thread into `:root` CSS (`colors.css`), builds a `WebViewAssetLoader` serving `/assets/` (`AssetsPathHandler`) and `/theme/colors.css` on `https://appassets.androidplatform.net`, and configures `Reader` with `javaScriptEnabled = false`, `allowFileAccess = false`, `allowContentAccess = false`, `blockNetworkLoads = true`, `builtInZoomControls = true`, `displayZoomControls = false`, and `textZoom = (fontScale * 100).roundToInt()`.
- `Reader`'s `WebViewClient`:
  - `shouldInterceptRequest` serves only `/assets/notices/<entry.file>`, `/assets/notices/style.css` (16 px / 1.65 line-height, 24 px side padding, 48 rem max width, `overflow-wrap: anywhere`), and `/theme/colors.css` from `appassets.androidplatform.net`; every other request receives an empty 404 response.
  - `shouldOverrideUrlLoading` blocks subframe navigation (`!isForMainFrame`), allows same-document anchors (`uri.path == pagePath`), opens another `LicenseActivity` when `uri.path` matches another catalog entry, and launches `CustomTabsIntent` for `http`/`https` links (showing `R.string.link_no_app` toast on `ActivityNotFoundException`).
  - `onPageFinished` registers a one-shot `WebView.VisualStateCallback` (`restorePending`) to apply `Reader.restorePosition(restoring)` after layout, and `onSaveInstanceState` saves the pending or current normalized scroll ratio (`scrollY / range`).
  - `onRenderProcessGone` removes and destroys the `WebView`, clears `reader`, and displays `R.string.license_unavailable` (`24 dp` padding). `onDestroy` removes and destroys any remaining `WebView`.
- `LicensesActivity` handles `orientation|screenSize|smallestScreenSize|screenLayout|keyboard|keyboardHidden|navigation` (`NestedScrollView` preserves scroll state); `LicenseActivity` handles no `configChanges` and recreates on orientation, dark-mode, density, locale, and font-scale changes, restoring relative scroll position after reflow.

### List and reader presentation

Notice rows have minimum height 80 dp, 20 dp horizontal/16 dp vertical padding, 6 dp gaps,
a trailing chevron and `settings_item_background`. Outer padding is 16 dp at top/sides and
24 dp plus the bottom inset. The reader toolbar displays the selected entry subtitle.
Offline routing, reader restoration and security contracts remain unchanged.

## Dependencies (inbound / outbound)

### Inbound

- `SettingsFragment` (`android/settings`: launches `LicensesActivity` from About).
- `android/build` (`AndroidManifest.xml` registration and `assets/notices/` bundle).
- `android/privacy` (automatic `FragmentActivity` lifecycle gate on `LicensesActivity` and `LicenseActivity`).
- `android/tests` (`LicenseTest`, plus `PrivacyTest`, `TerminalInputTest`, and `SearchExtraKeysInstrumentedTest` using `LicensesActivity` as a lightweight host activity).

### Outbound

- `android/terminal` (`R.layout.page`, `R.string.settings_licenses`, `R.string.license_unavailable`, `R.string.link_no_app`, `R.plurals.license_packages`, `R.string.license_public_domain`, `Theme.Appine`, `dp`, `themeColor`).
- `android/build` (`assets/notices/index.json`, notice HTML files, `assets/notices/style.css`).
- AndroidX WebKit (`WebViewAssetLoader`), AndroidX Browser (`CustomTabsIntent`), Android `WebView`, AppCompat, Material Components (`DynamicColors`, `AppBarLayout`, `MaterialToolbar`), and `org.json.JSONArray`.

## Invariants and gotchas

- Open `LicenseActivity` exclusively by catalog `EXTRA_ID` (`"license_id"`), never by arbitrary URL; `shouldInterceptRequest` restricts loads to the single selected notice HTML, shared `style.css`, and generated `colors.css`, and local navigation resolves against `LicenseCatalog`.
- Standalone full-text licenses (`kind: "license"`) must remain in `LicenseCatalog` so local links resolve, while `LicensesActivity` filters them out of the main component list.
- Material colors must be resolved on the UI thread before `WebView` worker threads invoke `WebViewAssetLoader` path handlers.
- Both `LicensesActivity` and `LicenseActivity` omit `uiMode` and `density` from `configChanges` so dark-mode and display-size changes recreate views and `WebView` colors cleanly.
- Both activities receive `android/privacy`'s automatic `FragmentActivity` gate; keeping separate reader/list activities must not bypass `FLAG_SECURE` or lock enforcement.

## Open questions

None.

## To verify

- `LicenseActivity` renderer-exit fallback (`onRenderProcessGone`), pinch zoom, very large system font scales, and tablet layouts on physical devices.
