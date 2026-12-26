# Appine Android app

The Gradle project for the Android shell. For deeper architecture details, see the
[architecture overview](../docs/design/README.md#3-overall-architecture), the
[`android/*` module maps](../.agents/maps/android), and the
[`kernel/tty` map](../.agents/maps/kernel/tty.md).

- **Terminal UI, graphical display, and service (`app/`)**: `TerminalService` is a `specialUse`
  foreground service that owns the guest kernel, terminal sessions, and optional Wayland display
  session. `MainActivity` presents terminal tabs with Material 3 controls, search, and extra keys,
  rendering via `VtView` (`libghostty-vt` linked into `libappine.so` through `hosts/android/src/vt.c`
  and `vt.rs`) and bundled JetBrains Mono fonts, horizontally condensed on a half-em grid
  while CJK fallback glyphs retain their natural proportions.
  When **Settings → Debugging → Graphical display**
  is enabled, `DisplayActivity` hosts guest Wayland and rootful `Xwayland` (`appine-x11`)
  windows on a fullscreen `SurfaceView` with virtual touchpad/direct touch, hardware mouse/keyboard,
  dual-track IME (`zwp_text_input_v3` + keyboard fallback), foreground clipboard sync, multi-window
  switching, and HiDPI scaling (see [docs/gui.md](../docs/gui.md)).
- **Guest system and login**: `Rootfs` imports Alpine from APK assets on first launch and can
  replace it with Debian (downloaded and verified against a pinned SHA-256 digest). During import
  it selects the fastest package mirror measured before local setup finishes, falling back to the
  official mirror if none responds in time. On the first launch of a new or upgraded Alpine system,
  Appine installs OpenRC offline if missing and boots it before opening a tab (leaving existing
  configurations intact and respecting later `apk del`). Each tab runs `assets/login.sh` as root to
  pick the login account, grant `doas`/`sudo` on a regular user's first login, install the bundled
  offline packages (`bash`, `procps-ng`, `bubblewrap`) on new Alpine systems, and switch to the
  user shell.
- **Native runtime, GPU, audio, display, and browser bridge (`hosts/android/`)**: `Native` is the JNI
  interface to `libappine.so`, built from `hosts/android` with `cargo-ndk`. The native layer also
  provides the Venus Vulkan compute bridge (`GpuService`, `hosts/android/src/gpu.rs`,
  `hosts/android/gpu/`), the in-process NDK AAudio backend (`hosts/android/src/audio.rs`), the lazy
  EGL/GLES 3.0 Wayland display renderer (`hosts/android/src/display.rs` wrapping `core/wayland`),
  and the static Linux browser launcher (`hosts/android/open-url.c`, bridged to Custom Tabs by
  `BrowserBridge`).
- **Settings, Files, and privacy**: `SettingsActivity` manages distribution switching, rootfs
  reset and backup/restore, login account selection, execution mode (Tier 1 by default; Tier 0
  available for troubleshooting in both debug and release builds), biometric/credential lock
  (`Privacy`), and diagnostic log export (`Diagnostics`). `Documents` exposes guest files to
  Android's Files app via `DocumentsProvider`.

## Shared storage

Guest commands can read and write Android's shared storage at both `/sdcard` and
`/storage/emulated/0`. Grant access through **Settings → Shared storage access**; Android's
all-files authorization controls which host files the guest can access. Both paths refer to the
same live host directory, so changes are visible in Android file managers and the guest without
importing files. Shared storage is mounted with `nosuid`, `nodev`, and `noexec`.

## Building

### Prerequisites

- **Android SDK**: Platform 37, NDK `29.0.14206865`, and SDK CMake `3.22.1` (includes Ninja)
- **Host tools**: JDK 17 or later, Python 3, `patch`
- **Rust**: `rustup target add aarch64-linux-android` and `cargo install cargo-ndk --locked`
- **Zig**: `0.17.0` on `PATH`, in `ZIG`, or configured via `zig.path` below

Fetch the pinned native and rootfs inputs from the repository root before building:

```sh
scripts/fetch-rootfs        # Alpine minirootfs and bundled APK packages
scripts/fetch-ghostty       # libghostty-vt source release and Zig packages
scripts/fetch-virglrenderer # pinned Venus Vulkan decoder source
```

Once fetched, the Zig and Venus builds run offline. Zig also compiles the static
`aarch64-linux-musl` browser launcher from `hosts/android/open-url.c`; its musl notice is included
in the APK.

### Android Studio and Zig path

Gradle resolves Zig in order: `zig.path` in `android/local.properties`, then the `ZIG` environment
variable, then `zig` on `PATH`. A missing or blank local value falls back to the environment. Both
the browser launcher and the Rust native build use this setting.

For Android Studio on macOS with Homebrew, add this to the Git-ignored `android/local.properties`:

```properties
zig.path=/opt/homebrew/bin/zig
```

### Build commands and variants

Run Gradle commands from `android/`:

```sh
./gradlew assembleDebug lintDebug # build debug APK and run lint (CI default)
./gradlew installDebug            # build and install on a connected arm64 device
./gradlew assembleRelease         # build app/build/outputs/apk/release/app-release.apk
```

- **ABI and Cargo profiles**: Both APKs build `libappine.so` for `arm64-v8a` (stored uncompressed
  and 16 KB-aligned). Debug uses Cargo's `release` profile with the `test-hooks,borrow-check`
  features so the interpreter stays fast while supporting instrumentation, appends `.debug` to the
  application ID (`io.github.mthli.appine.debug`), and uses a lemon yellow launcher icon outline
  (`#F5DF4D`). Release uses Cargo's `android-release` profile for cross-crate LTO and a smaller
  binary.
- **Strict warnings**: Kotlin compiler warnings (`allWarningsAsErrors`) and Android lint warnings
  (`warningsAsErrors`, excluding external version checks) fail the build.
- **Release shrinking and signing**: Release enables R8 and resource shrinking. Gradle signs its
  intermediate APK with the local debug key; GitHub Actions signs the distribution APK with the
  established release key. `app/proguard-rules.pro` preserves JNI methods, the `VtSession.on*` callbacks
  looked up by name from Rust, `DisplayListener`, `GpuService`, `GpuConnection.close()`, and
  `BackupProgress.onProgress(long, long, long)`. Archive
  `app/build/outputs/mapping/release/mapping.txt` with its APK to decode stack traces.

## Testing

Run unit and instrumentation tests from `android/`:

```sh
./gradlew testDebugUnitTest         # JVM unit tests on the host
./gradlew connectedDebugAndroidTest # instrumentation tests on an arm64 device or emulator
```

- **Page sizes**: Run instrumentation tests on both a 4K-page and a 16K-page system image.
- **Network tests**: Pass `-Pandroid.testInstrumentationRunnerArguments.network=true` to run tests
  that download external tarballs or packages:
  - `MachineTest`: `downloadedDistributionsRun` and `debianImportsBothSourcesWithTheSelectedMirror`
    (each imports the ~50 MB Debian tarball)
  - `BrowserTest`: `tmuxAndScreenSurviveReattachAndNesting` (installs `tmux` and `screen`)
  - `AudioTest`: `alpineAlsaPlaybackMixerConcurrentAndKill` and `alpinePulseAudioAlsaSinkPlayback`
    (installs ALSA and PulseAudio tools)
  - `DisplayTest`: Wayland (`weston-simple-shm`, `foot`, `wl-copy`) and `appine-x11` (`Xwayland`)
    tests. Additional flags: `guiHeavy=true` (GTK3 `mousepad`, GTK4 `gtk4-demo`, `mpv` + ALSA,
    `openbox`/`xclock`/`xterm`, `firefox`), `guiDebian=true` (Debian 13 `foot`), and
    `saveScreenshots=true` (saves `PixelCopy` PNGs under `getExternalFilesDir(null)`).
- **GPU tests**: `GpuTest` supports `gpuUnsupported=true` and `gpuDistro=alpine|debian`; see
  [docs/mobile-gpu.md](../docs/mobile-gpu.md#reproduce) for fixture setup.

### Emulator proxy

Starting an emulator with `-http-proxy` also sends connections to `127.0.0.1` through the proxy,
which breaks `downloadsResumeWhereTheyBrokeOff`. Set the Android system proxy instead so only the
app's own HTTP downloads use it and `127.0.0.1` stays direct:

```sh
adb shell settings put global http_proxy 10.0.2.2:<port> # set proxy
adb shell settings put global http_proxy :0              # clear afterwards
```

Do not use `adb shell settings delete global http_proxy`: deleting the setting leaves
`global_http_proxy_host` and `global_http_proxy_port` behind with an empty exclusion list, so
`127.0.0.1` continues going to the proxy until the next reboot.

## Release APKs in GitHub Actions

The manual `release.yml` workflow first runs the six live shared-storage integration cases on
ARM64 Linux in both CPU tiers, with the pinned Rust toolchain and required Alpine rootfs. A failed
case blocks the release job. The workflow then builds and lints the same exact Appine revision,
runs debug JVM unit tests, compiles debug instrumentation sources, aligns the APK for 16 KB
pages, and signs it with the established Appine PKCS12 key after Gradle finishes.
Signing passwords stay out of Gradle, and the release build disables its configuration cache.
The ordinary `android.yml` workflow keeps building debug APKs on matching pushes and pull requests.

Select the workflow branch and optionally set `source_sha` to a full lowercase, 40-character
commit SHA available on GitHub. An empty value builds the selected branch's tip. For example,
after the requested commit and workflow are on `master`:

```sh
gh workflow run release.yml --ref master -f source_sha="$(git rev-parse HEAD)"
```

Release signing uses these repository secrets:

| Secret | Value |
| --- | --- |
| `APPINE_RELEASE_KEYSTORE_BASE64` | Base64 of the established PKCS12 keystore |
| `APPINE_RELEASE_STORE_PASSWORD` | Keystore password |
| `APPINE_RELEASE_KEY_ALIAS` | Signing key alias |
| `APPINE_RELEASE_KEY_PASSWORD` | Signing key password |

Keep the established key and credentials outside the checkout, with a private backup.
Supply secrets through private files or stdin rather than plaintext command-line arguments.
The workflow decodes the key into the runner's temporary directory and removes it when finished.

The `appine-release-<full SHA>` artifact contains `appine-<version>-<short SHA>-release.apk`,
its SHA-256 checksum, `SOURCE_SHA`, the matching R8 `mapping.txt`, and `verification.json`.
Verification compares the APK version with the source's Gradle metadata, pins Appine's signing
certificate, and checks the APK manifest, assets, JNI, shared-storage `Native.start` signature
(including the graphical-display flag), and ELF/ZIP alignment. It does not install the APK
or exercise Android's all-files access grant. The workflow does not publish a GitHub release.

## Open source licenses

The notices under **Settings → Open source licenses** are checked-in resources in
`app/src/main/assets/notices/`; Gradle does not generate them. `index.json` records each entry's
stable ID, project name, version, short license label, and HTML file. The optional `packageCount`
produces the localized Alpine summary, and `kind: "license"` identifies a standalone license text
hidden from the main list but reachable through component detail links. Each HTML document links to
the shared `style.css`. The reader supplies `/theme/colors.css` from the current Material theme,
opens external web links in Custom Tabs, and needs no network connection.

Keep notices in the same change as dependency updates:

- **Appine**: includes the repository's `LICENSE`, copyright, warranty, and source link.
- **Upstream component notices**: Fuchsia, virglrenderer, libghostty-vt and its linked components,
  musl (guest browser launcher), and JetBrains Mono retain their original notices; `licenses/`
  keeps the upstream source copies for comparison.
- **Rust crates and SQLite**: cover the normal dependencies reachable from `appine-android` on
  `aarch64-linux-android`, excluding workspace members, build dependencies, and proc-macros. Record
  the chosen MIT license when offered as an alternative, and retain the upstream expression and any
  additional notices in the detail page. Keep separate entries for simultaneously linked versions
  (such as `jni-sys` 0.3 and 0.4), and keep `sqlite.html` aligned with `libsqlite3-sys`.
- **Android libraries (`android.html`)**: list the resolved Android runtime libraries, including
  transitive ones; check both debug and release runtime classpaths when changing the version
  catalog.
- **Alpine packages (`alpine.html`)**: record the bundled rootfs and
  `doas`/`bash`/`procps`/`bubblewrap`/OpenRC packages with versions, license expressions, and
  aports commits. Compare with the artifacts Gradle selects in `target/rootfs`, and count shared
  packages only once.
- **HTML and release bundles**: preserve license wording, copyright notices, and all required
  component notices when editing HTML. Use paragraphs and headings for reflow; do not shrink
  fixed-width text. Keep IDs stable across upgrades, and update the separate source bundles with
  `scripts/release-sources`.

`LicenseTest` checks catalog coverage, offline rendering, and scroll restoration without starting
the kernel or modifying its store. It does not detect every dependency upgrade; reviewing the
resolved dependencies and bundled package metadata remains part of updating the static files.

```sh
./gradlew assembleDebug lintDebug
./gradlew connectedDebugAndroidTest -Pandroid.testInstrumentationRunnerArguments.class=io.github.mthli.appine.LicenseTest
```
