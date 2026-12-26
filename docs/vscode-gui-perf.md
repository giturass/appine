# VS Code Wayland GUI Performance Survey & Optimization Assessment

> **Date**: 2026-12-22
> **Status**: Phase 2 Complete (Waves 1–3 Done: P0-a + P0-b + P1 + P2-a + P2-c + P2-b Physical Android Validation & Wayland Viewport-Damage Fix + Long-Session 256 MiB Code-Cache Stress Test)
> **Baseline / Revision**: `develop` (`0dec6ca9`, includes Firefox GUI Waves 1–9 in `docs/firefox-gui-perf.md`, Chromium GUI Waves 1–4 + Debian 13 validation in `docs/chromium-gui-perf.md`, DBT Cold-Translation Waves 1–4a, and D4-a/D4-b/D7/D9-a/1 GiB `.dbt` budget)
> **Target Workload**: Debian 13 (trixie) `arm64`, official Microsoft Visual Studio Code `1.151.1` (`code_1.151.1-1797642995_arm64.deb`: Electron `43.8.13`, Chromium `150.0.7871.250`, Node.js `24.22.3`, V8 `15.0.245.31-electron.0`)
> **Goal**: Determine empirically whether desktop VS Code over Wayland requires further Appine optimization after Firefox and Chromium, isolate any Electron/Node/glibc-specific compatibility or performance bottlenecks against a byte-identical native Debian 13 baseline, and rank any actionable fixes by impact.

---

## 1. Executive Summary

**Verdict: Yes — VS Code requires a targeted optimization round (two high-leverage root causes: P0 + P1).**

Out-of-the-box **functional compatibility and steady-state rendering are already strong**: on Debian 13 `arm64` (`glibc 2.41`), official VS Code `1.151.1` boots cleanly on the first attempt with the full Chromium/Electron sandbox enabled (`--sandbox on`), auto-selects Wayland via `ELECTRON_OZONE_PLATFORM_HINT=auto` from `android/app/src/main/assets/profile.sh`, binds `zwp_text_input_v3` IME with zero CLI flags, fails fast from `AUTO_GPU` to Skia CPU without launching SwiftShader, achieves **`100.0%` zero-copy `wl_shm`**, passes integrated terminal (`node-pty` + `bash`), file watching (`@parcel/watcher` `inotify`), and bundled ripgrep (`rg`) end-to-end with `0` kernel kills, `0` BKL stalls, and `Exited(0)`. Once background `tsserver` indexing finishes (`8 s` settle), steady-state editor scrolling reaches **`55.35 fps`** (`93.4%` of native Debian 13's `59.26 fps`).

However, controlled Appine-vs.-native measurements and unbiased profiling expose **two systemic bottlenecks that neither Firefox nor Chromium triggered at scale**:

| Dimension | Firefox 160.0 (Alpine) | Chromium 156 (Debian 13) | VS Code 1.151.1 (Debian 13) | Impact on Appine |
|---|---:|---:|---:|---|
| **Warm startup (`ready` vs. native)** | `~1,212 ms` | `774.4 ms` (`2.13×`) | **`2,638.4 ms` title / `3,679.3 ms` visual (`3.29×` / `3.78×`)** | `21.4%` of total warm-startup CPU spent live-translating despite converged `.dbt` cache |
| **Memory (`VmRSS` vs. native cgroup peak)** | `~863 MiB` | `~784–914 MiB` | **`2,367–3,226 MiB` vs. `1,379–1,519 MiB` (`+1.0–1.7 GiB`, `~2.0×`)** | High OOM risk under Android's default half-RAM `--memory-limit` (3–4 GiB on 6–8 GB devices) |
| **Multi-process & V8 footprint** | 3–5 procs | 14 procs (`1` renderer) | **20–23 procs** (Main, Renderer, GPU, 3× Zygote, ExtHost, FileWatcher, PtyHost, Shared, 2× `tsserver`, Copilot AgentHost) | 10+ concurrent V8/Node isolates, each reserving a **`253.9 MiB` `rwxp` `[anon:v8]`** CodeRange |
| **Shared `CodeGroup` retention** | Shared (`0` evictions) | Shared (`0` evictions) | **12–14 evictions/launch -> `23` separate `256 MiB` `DbtSpace` caches** | **`777.6 MiB` duplicated DBT RAM** (`663.4 MiB` `RssShmem` + `114.2 MiB` metadata) |
| **Early interactive scroll (`1.5 s` settle)** | `60.0 fps` | `60.1 fps` | **`25.99 fps`** (`max 399.85 ms`, `j33=23`) -> **`55.35 fps`** after `8 s` settle | Slow `tsserver`/ExtHost boot + BKL `dead_store_inodes` scans (`24%` of scroll BKL time) |

**Root causes proven in this survey**:
1. **P0 — `CodeGroup` Mass Eviction Cascade (`+778 MiB` duplicated DBT RAM + `21.4%` warm-startup live re-translation)**:
   - *Trigger*: `glibc 2.41` (`ld-linux-aarch64.so.1`) reserves 64 KiB-aligned libraries with `mmap(NULL, span + 0x10000, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_DENYWRITE, -1, 0)` before overlaying `fd` via `MAP_FIXED`. This bypasses `canonical_key_for_map` (`core/kernel/src/mm.rs`) and `canonical_library_key` (`core/kernel/src/loader.rs`), giving **0% canonical slot placement on Debian 13**: every `.so` and `.node` falls back to top-down `0x7fff...`, causing cross-process virtual-address collisions and fragmenting `.dbt` caches (7+ `.dbt` files for `vscode-sqlite3.node` alone).
   - *Amplifier*: Each Electron/Node V8 isolate maps a `253.9 MiB` `rwxp` `[anon:v8]` CodeRange around a `2.1 MiB` `r-xp` `RemapEmbeddedBuiltins` slice of `/usr/share/code/code`. Because `CodeGroup::admit_or_demote` counts that entire virtual `rwxp` reservation inside `member_total_bytes` (`194.3 + 253.9 = 448.2 MiB`), `kept_member_bytes * 2` (`388.6 MiB`) `< member_total_bytes` holds unconditionally — so **any** 4 KiB `.so`/`.node` collision or `RemapEmbeddedBuiltins` overlap fails `admit_or_demote` and evicts the entire process from `CodeGroup`.
2. **P1 — Multi-Process BKL Contention in `dead_store_inodes` (`24%` of scroll BKL time)**:
   - Across 20–23 VS Code processes (~8,000 total VMAs), releasing any unlinked `/dev/shm` buffer scans every process's full VMA `BTreeMap` inside `Mm::visit_mapped_inos` under the global BKL (`1.18%` total CPU in startup, `1.16%` in scroll). Tracking mapped tmpfs inodes per `Mm` eliminates the full-VMA scan.

---

## 2. Distribution Scope & Binary Anatomy (Verified)

### 2.1 Why Debian 13 `arm64` (Alpine 3.24 Availability Check)

Querying `alpine:3.24` (`v3.24/main` and `v3.24/community`) confirms there is **no `code`, `code-oss`, `vscodium`, or `electron` package** in Alpine 3.24. Desktop VS Code on Appine therefore targets Appine's supported glibc distribution, **Debian 13 (trixie) `arm64`**, installing Microsoft's official `arm64` `.deb` package (`code_1.151.1-1797642995_arm64.deb`, `225.8 MiB` compressed).

### 2.2 Runtime Versions & On-Disk Layout (`/usr/share/code/`, `894 MiB` Installed)

- **Runtime stack** (verified via `ELECTRON_RUN_AS_NODE=1 /usr/share/code/code -p 'process.versions'`):
  - **VS Code**: `1.151.1` (commit `5333c1dd67`, `microsoft-build 16373930`)
  - **Electron**: `43.8.13`
  - **Chromium**: `150.0.7871.250`
  - **Node.js**: `24.22.3` (`libuv 1.52.1`, `sqlite 3.54.1`, `icu 78.2`)
  - **V8**: `15.0.245.31-electron.0`
- **CLI launcher (`/usr/bin/code`)**:
  - Executes `ELECTRON_RUN_AS_NODE=1 /usr/share/code/code /usr/share/code/resources/app/out/cli.js "$@"`, which then spawns `/usr/share/code/code` as the Electron GUI main process (adds `+84–134 ms` vs. invoking `/usr/share/code/code` directly).
- **Major files in `/usr/share/code/` (`894 MiB` total)**:
  - `code` (`207 MiB`): monolithic PIE executable (`ET_DYN`, `AArch64`, `INTERP = /lib/ld-linux-aarch64.so.1`, `96` `DT_NEEDED` `.so`s — fewer than Debian Chromium's `102` and Alpine Chromium's `141`, `NT_GNU_BUILD_ID = 0e8d09a504341bba454747a113cc4c404c132ffc`).
  - `chrome-sandbox` (`17 KiB`, `-rwsr-xr-x`), `chrome_crashpad_handler` (`1.9 MiB`).
  - Bundled graphics & media shims: `libvk_swiftshader.so` (`17 MiB`), `libGLESv2.so` (`6.1 MiB`), `libvulkan.so.1` (`2.5 MiB`), `libffmpeg.so` (`2.1 MiB`), `libEGL.so` (`258 KiB`), `vk_swiftshader_icd.json`.
  - Bundled native addons & tools under `resources/app/node_modules.asar.unpacked/`:
    - `@microsoft/copilot-sdk-linux-arm64/prebuilds/linux-arm64/runtime.node` (**`159 MiB`**, **`.text 109.8 MiB`**, **no `NT_GNU_BUILD_ID`**) — **loaded automatically at startup** by `AgentHostProcessManager`!
    - `@vscode/os-proxy-resolver-linux-arm64-gnu/os_proxy_resolver.node` (`5.9 MiB`)
    - `@vscode/ripgrep-universal/bin/linux-arm64/rg` (`4.6 MiB`)
    - `@vscode/sqlite3/build/Release/vscode-sqlite3.node` (`2.0 MiB`, no `NT_GNU_BUILD_ID`)
    - `@parcel/watcher/build/Release/watcher.node` (`627 KiB`, no `NT_GNU_BUILD_ID`)
    - `@vscode/spdlog/build/Release/spdlog.node` (`577 KiB`, no `NT_GNU_BUILD_ID`)
    - `native-keymap/build/Release/keymapping.node` (`154 KiB`), `node-pty/build/Release/pty.node` (`81 KiB`), `vsda.node` (`77 KiB`), `vscode-policy-watcher.node` (`75 KiB`), `watchdog.node` (`71 KiB`).

### 2.3 Exact ELF `PT_LOAD` Layout of `/usr/share/code/code`

| Segment / Section | File Offset | VirtAddr | Size | Flags | Align | Appine Kernel / DBT Interaction |
|---|---:|---:|---:|---|---:|---|
| `LOAD 0` (incl. `.rodata` `33.89 MiB`) | `0x000000` | `0x00000000` | **`50.12 MiB`** (`0x321ec54`) | `R` | `64 KiB` | Eligible for Wave 7c `.rodata` folding (`> EAGER_MAX`, superpage-prefilled) |
| `LOAD 1` (incl. `.text` `149.23 MiB`, `.plt` `22.9 KiB`) | `0x3220000` | `0x03230000` | **`149.26 MiB`** (`0x9541d40`) | `R E` | `64 KiB` | Entry `0x3230000`; `ro_gap = 16` pages (`0x10000`), fits 8-bit `HEADER_FLAG_RO_GAP`; `.dbt` converges to `226.3 MiB` / `523k–535k` entries (`< 512 MiB` / `1M` Wave 1 caps) |
| `LOAD 2` (`GNU_RELRO`: `.data.rel.ro` `5.93 MiB`, `.got` `88.5 KiB`) | `0xc761d40` | `0x0c781d40` | **`6.04 MiB`** (`0x6092c0`) | `RW -> R` | `64 KiB` | Captured by Wave 2 `GNU_RELRO` folding (`[256 KiB, 32 MiB]`; verified `v2` header `relro_hash = 0x1a821fcc2476253f`) |
| `LOAD 3` (`.data` `814 KiB`, `.bss` `1.52 MiB`) | `0xcd70000` | `0x0cda0000` | `0.94 MiB` file / `2.46 MiB` mem | `RW` | `64 KiB` | Standard data/bss |

---

## 3. Testbed & Benchmark Methodology

Mirrors `docs/chromium-gui-perf.md` (§4, §15) on VM-local ext4 (`/ltp`) for apples-to-apples comparisons:

- **Host**: Colima ARM64 Linux 6.8 VM (`aarch64`, 8 vCPUs on Apple Silicon), VM-local ext4 `/ltp`.
- **Byte-identical rootfs**:
  - Native container: `appine-vs-deb-native:latest` (`debian:trixie-slim` + `code_1.151.1-1797642995_arm64.deb` + `fonts-dejavu` + `adwaita-icon-theme` + `git` + `bash` + `procps` + `guiuser` UID 1000), bridged over a real Linux `AF_UNIX` socket (`/ltp/vs-deb-native/wayland-0`, `SCM_RIGHTS`) into the identical `appine_wayland::Compositor` (`1080×2340`, `scale_120 = 240`, `540×1170` logical, 60 Hz VSync) with exact `t=0` FIFO handshake and cgroup v2 `memory.peak` / `memory.stat` accounting.
  - Appine store: `/ltp/vs-deb-prof/store` (`1.4 GiB`, `12,393` files imported directly from `docker export` of `appine-vs-deb-native:latest`).
- **Realistic synthetic workspace (`/home/guiuser/bench-ws`)**:
  - Initialized `git` repository with initial commit (activates VS Code's built-in Git extension).
  - `tsconfig.json` + `package.json` + `120` TypeScript modules across `12` subdirectories (`src/mod_1..12/file_1..10.ts`) — exercises `@parcel/watcher` recursive `inotify`, `tsserver` project loading, Quick Open, and `rg` workspace search.
  - `src/big.ts` (`4,002` lines of TypeScript classes/generics) — opened directly on launch for Monaco TextMate/semantic tokenization, large-file scrolling, and editor typing latency.
- **Harness (`/ltp/vs-bench-crate`)**:
  - Clean `--release --no-default-features` binary (`/ltp/vs-bench`) for timing/FPS/RSS; separate frame-pointer + debuginfo build (`/ltp/vs-bench-fp`, `-C force-frame-pointers=yes -C debuginfo=2`, `-fno-omit-frame-pointer -g`) for unbiased `perf record -F 999 -e cpu-clock -g --call-graph fp` inside `appine-perf:latest` (NO `APPINE_PERF_MAP=1`).
  - Pre-seeded `settings.json` disables non-deterministic prompts (`security.workspace.trust.enabled: false`, `workbench.startupEditor: "none"`, `update.mode: "none"`, `telemetry.telemetryLevel: "off"`, `extensions.autoCheckUpdates: false`, `window.restoreWindows: "none"`).
  - Deterministic launch flags (primary baseline): `--ozone-platform=wayland --disable-gpu --disable-gpu-compositing --enable-wayland-ime --wayland-text-input-version=3 --user-data-dir=/tmp/vs-prof --extensions-dir=/tmp/vs-ext --disable-telemetry --disable-updates --disable-crash-reporter --skip-welcome --skip-release-notes --password-store=basic /home/guiuser/bench-ws /home/guiuser/bench-ws/src/big.ts`.
  - **Readiness milestones**: `window` (first `xdg_toplevel` frame), `title_ready` (`xdg_toplevel.set_title` contains `"big.ts"`), and `visual_ready` (first rendered toplevel frame with `>= 15` distinct RGB colors and `>= 500` non-black sampled pixels).
  - **Raw logs & profiles**: archived under `/ltp/vs-deb-prof/{smoke,bench-appine,perf}/`.

---

## 4. Phase 0 Bring-Up & Compatibility Audit

All compatibility arms passed with `0` kernel kills, `0` BKL stalls, `100.0%` zero-copy `wl_shm` (`0` pread fallbacks, `0` SHM errors), and clean `Exited(0)`:

1. **Out-of-the-box `profile.sh` (`ELECTRON_OZONE_PLATFORM_HINT=auto`, `AUTO_GPU`, zero IME flags, `--sandbox on`)**:
   - Auto-selects native Wayland (`window 1,221.1 ms / title_ready 2,626.6 ms / visual_ready 3,175.1 ms`).
   - `AUTO_GPU` fails fast to Skia CPU without invoking bundled `libvk_swiftshader.so` (zero shader-JIT hang).
   - Binds `zwp_text_input_manager_v3` automatically (`IME_CHECK sink_ever=true`).
   - Full Chromium/Electron sandbox (`chrome-sandbox` + userns/pidns/netns + seccomp-BPF) works cleanly without `--disable-gpu-sandbox` (confirming Debian glibc does not hit Alpine musl's `pwritev2` GPU-sandbox failure).
2. **Real user CLI (`/usr/bin/code --wait`)**:
   - Boots cleanly (`window 1,305.2 ms / title_ready 2,761.7 ms / visual_ready 3,309.5 ms`), adding only `+84–134 ms` over direct `/usr/share/code/code` for the `ELECTRON_RUN_AS_NODE=1 cli.js` shim.
3. **Interactive editor subsystems**:
   - **Integrated terminal (`Ctrl+\``)**: `node-pty` allocates `/dev/pts/*`, spawns `/bin/bash`, executes `echo APPINE_PTY_OK > /tmp/pty-ok && touch /home/guiuser/bench-ws/src/mod_1/touched.ts` cleanly (`PTY_VERIFY` 100% pass).
   - **Workspace search (`Ctrl+Shift+F`) & Quick Open (`Ctrl+P`)**: bundled Rust `rg` (`4.6 MiB`) scans all `120` files cleanly (`7–9 ms` warm vs. `3–5 ms` native).
   - **Context menus**: VS Code uses custom HTML/DOM menus by default (no `xdg_popup` dependency); cursor surface (`24×24`, `scale=2`) renders cleanly.
4. **Stub & syscall audit (`APPINE_LOG=1`)**:
   - Every logged `unimplemented` item is a benign probe identical to Linux/Debian Chromium or standard Node/libuv probing:

| Category | Logged Item | Caller | Assessment |
|---|---|---|---|
| Syscalls | `444` (`landlock_create_ruleset`), `425` (`io_uring_setup`), `293` (`rseq`) | `code`, `sh` | Benign (`libuv 1.52` probes `io_uring` once and falls back to `epoll`) |
| `prctl` / `madvise` | `prctl 51/64`, `madvise -1` | `code` (zygote) | Benign (same as Debian Chromium) |
| `ioctl` | `0x8b01`/`0x8946` (socket), `0x8004f50c` (regular file: `F2FS_IOC_GET_FEATURES`), `0x80045430` (terminal: `TIOCGPTN` on non-master) | `ThreadPoolForeg`, `code` | Benign (`ENOTTY` matches Linux ext4 / slave TTY; master `TIOCGPTN` is implemented in `syscall/tty.rs`) |
| Synthetic paths | `/dev/dri`, `/dev/log`, `/sys/fs/selinux`, `/sys/class/tty`, `/sys/devices/system/cpu/{kernel_max,cpu<n>/cpufreq,cpu<n>/cache/index2/size}`, `/proc/version_signature`, `/proc/sys/kernel/yama`, `/proc/<pid>/loginuid` | `code`, `su`, `mkdir` | Benign (non-blocking fallback; D-Bus socket errors are identical on native container) |

---

## 5. Phase 1 Baseline Measurement Matrix (Appine Tier 1 vs. Native Debian 13)

Primary baseline uses `SW` (`--disable-gpu --disable-gpu-compositing`) + `--sandbox on` + `--ozone wayland` + `--ime v3` with clean release `/ltp/vs-bench` (no `perf`, no `APPINE_LOG=1`).

| Scenario | Metric | Native Debian 13 | Appine Tier 1 | Appine / Native |
|---|---|---:|---:|---:|
| **`COLD_EMPTY_DBT`** (`n=1`, `--fresh-profile --clear-dbt-cache`, `APPINE_LOG=1`) | `window` / `title` / `visual` ms | — | `1,529.6` / `4,515.6` / `5,216.1 ms` | — |
| | `POST_SETTLE (1.5 s)` `VmRSS` / `POST_TRIM` | — | `2,014.0 MiB` (`Anon 1,212.8`, `Shmem 376.0`) / `75.4 MiB` | — |
| | `.dbt` cache produced | — | `33` files, `194.7 MiB` (`code.dbt 133.5 MiB / 260k`; `runtime.node.dbt 34.6 MiB / 100k`) | — |
| **`WARM_STARTUP`** (`n=3` median `[min..max]`, `2 s` settle) | `window` ms | **`360.9`** `[357.5..376.1]` | **`1,083.7`** `[1022.9..1291.1]` | **`3.00×`** |
| | `title_ready` (`big.ts`) ms | **`802.4`** `[788.4..811.1]` | **`2,638.4`** `[2594.7..3021.5]` | **`3.29×`** |
| | `visual_ready` ms | **`973.2`** `[962.4..982.3]` | **`3,679.3`** `[3562.8..4056.4]` | **`3.78×`** |
| | Memory (`CgroupPeak` vs. `POST_SETTLE VmRSS`) | **`1,378.5 MiB`** (`Anon 1,254.8`, `File 90.9`, `Shmem 89.8`, `16` procs) | **`2,366.7 MiB`** (`Anon 1,367.5`, `File 544.8`, **`Shmem 491.3`**, `20` procs) | **`+988 MiB` (`1.72×`)** |
| | `POST_TRIM VmRSS` / `DBT_STATS` | — | `68.8 MiB`; `1.26M–1.71M` blocks, `69` flushes\*, **`455k–583k` invalidated** | — |
| **Control: `OOB profile.sh`** (`hint=auto`, `AUTO_GPU`, `ime=none`) | `window` / `title` / `visual` ms | — | `1,221.1` / `2,626.6` / `3,175.1 ms` (`POST_SETTLE 2,177.3 MiB`) | Parity w/ `SW` |
| **Control: CLI `/usr/bin/code --wait`** (`hint=auto`, `AUTO_GPU`) | `window` / `title` / `visual` ms | — | `1,305.2` / `2,761.7` / `3,309.5 ms` (`POST_SETTLE 2,293.8 MiB`) | `+84–134 ms` |
| **Control: `--no-sandbox`** (`SW`) | `window` / `title` / `visual` ms | — | `1,049.5` / `2,499.8` / `3,111.9 ms` (`POST_SETTLE 2,553.5 MiB`, **`Shmem 796.6 MiB`**) | `-34–139 ms`, `+305 MiB Shmem` |
| **`EDITOR_SCROLL` (early `1.5 s` settle)** (`190` ticks, `3.23 s`) | `fps` (`p50` / `p95` / `max` ms, `j33`) | **`59.09 fps`** (`16.67` / `18.25` / `64.47`, `j33=1`) | **`25.99 fps`** (`17.07` / **`116.67`** / **`399.85`**, **`j33=23`**) | **`0.44×`** *(4.4 cores busy w/ `tsserver`)* |
| **`EDITOR_SCROLL` (settled `8 s`)** (`190` ticks, `3.29 s`) | `fps` (`p50` / `p95` / `max` ms, `j33`) | **`59.26 fps`** (`16.75` / `18.75` / `68.99`, `j33=1`) | **`55.35 fps`** (`16.71` / `30.90` / `51.51`, `j33=2`, `j50=1`) | **`93.4%`** *(near-60 fps)* |
| **`EDITOR_TYPING` (settled `8 s`)** (`n=25/25`) | `commit p50` / `p95` / `max` ms | `7.16` / `14.65` / `22.84 ms` | **`17.38`** / **`33.05`** / `79.31 ms` | **`2.43×`** *(matches Chromium `2.45×`)* |
| **`QUICK_OPEN` / `WORKSPACE_SEARCH` / `TERMINAL`** (`8 s` settle) | open `commit` ms | `48.9` / `43.1` / `17.2 ms` | `172.6` *(14.6 early)* / `105.1` / `0.4 ms` (`PTY_VERIFY` pass) | — |
| **Settled Memory (`8–9 s`, `23` procs)** | Peak RAM | **`1,518.8 MiB`** (`Anon 1,394.6`, `Shmem 86.3`, `17` procs) | **`2,843.9–3,176.5 MiB`** (`smaps 3,225.8 MiB`, `23` procs) | **`+1.33–1.66 GiB` (`~2.0×`)** |
| **Standalone `rg`** (`120` TS files, `4` runs) | wall ms (cold / warm) | `5 ms` / **`3–5 ms`** | `28 ms` / **`7–9 ms`** | **`~1.8×`** |

*\*Of the `69` `DBT_STATS flushes`, ~58 come from `dump_guest_procs`'s `awk`/`tr` helper loop reusing warm-pool `DbtSpace` slots (same Debian coreutils artifact noted in `docs/chromium-gui-perf.md` §15.2); VS Code's own processes trigger 12–14 `CodeGroup` evictions and `455k–768k` block invalidations.*

---

## 6. Unbiased Profiling & Verified Root Causes

### 6.1 Unbiased `perf` Breakdown (NO `APPINE_PERF_MAP=1`, `0` Lost Samples)

Captured with `/ltp/vs-bench-fp` (`perf record -F 999 -e cpu-clock -g --call-graph fp`) in `appine-perf:latest`:

| Profile | Total Samples | DSO Breakdown | Top `vs-bench-fp` Hotspots (Inclusive / Self) | Dominant Guest Threads |
|---|---:|---|---|---|
| **`vs_startup.perf.data`** (`window 1,217 ms`, `title 2,914 ms`, `visual 3,523 ms`) | `7,817` (`7.82 CPU-s`) | `60.89% [JIT]`<br>`26.75% vs-bench-fp`<br>`9.82% kernel`<br>`2.37% libc` | • **`dbt_run`: `21.42%`** (`prepare_block 13.04%`, `dbt_translate_insn 5.63%`, `dbt_plan_group 2.50%`, `dbt_sync_all -> sync_written 1.93%`, `scan_block 1.73%`, `dbt_link_block 1.45%`, `dbt_template_store 1.42%`, `dbt_template_fetch 1.23%`)<br>• **`syscall::dispatch`: `7.67%`** + **`Shared::lock`: `2.83%`** (`2.43%` self): `pid_status` `1.46%` (`resident_split` `1.09%`), `evict_unlinked_tmpfs_inner -> dead_store_inodes` `1.18%`, `TmpfsMapping::fault_range` `1.42%` | Renderer main (`29.8%` + workers `8.3%`), Main (`15.6%`), Utilities/ExtHost (`20.2%`), `VizCompositorTh` (`2.4%`) |
| **`vs_scroll.perf.data`** (`1.5 s` settle, `3.23 s` scroll -> `4.42` busy cores!) | `14,287` (`14.29 CPU-s`) | `82.17% [JIT]`<br>`10.38% vs-bench-fp`<br>`5.70% kernel`<br>`1.67% libc` | • **`dbt_run`: `7.22%`** (`prepare_block 3.09%`, `dbt_translate_insn 1.07%`, `sync_written 0.84%`)<br>• **`syscall::dispatch`: `4.83%`** + **`Shared::lock`: `1.32%`** (`1.16%` self): **`evict_unlinked_tmpfs_inner -> dead_store_inodes -> Mm::visit_mapped_inos -> btree::Iter::next`: `1.16%`** (`24%` of all scroll BKL time!) | **2× `tsserver` + 6× `V8Worker` (`38.1%`)**, Renderer + `DedicatedWorker` + pool (`35.0%`), ExtHost (`6.0%`), `VizCompositorTh` (`3.3%`) |

The `vs_scroll.perf.data` thread attribution immediately resolved why `1.5 s`-settled scroll stuttered at `25.99 fps` (`max 399.85 ms`): `tsserver` (syntax + semantic servers, `304 MiB` each) and Extension Host were still saturating 4.4 cores while simultaneously hammering BKL sweeps and live DBT translation. Waiting `8 s` for `tsserver` to settle raised `EDITOR_SCROLL` straight to **`55.35 fps`**.

---

### 6.2 Root Cause #1 (P0 — Memory Explosion & Warm-Startup Re-translation): `CodeGroup` Mass Eviction -> 23 Separate `256 MiB` `DbtSpace`s

#### Evidence: Host `/proc/<pid>/smaps` at `t = 9 s` (`smaps-run.log`)

Sampling the live `vs-bench` process at `t = 9 s` (`23` guest processes) proves where the extra **`+1.3–1.7 GiB`** of RAM goes:

| Host Mapping Category | RSS (MiB) | PSS (MiB) | Anon (MiB) | Count | Attribution |
|---|---:|---:|---:|---:|---|
| **`DBT_CODE_CACHE_256M (r-xs + rw-s)`** | **`663.4`** | **`661.2`** | `0.0` | **`23`** | **23 separate `256 MiB` `DbtSpace` W^X code caches** |
| **`DBT_TABLE_16M` + `DBT_BLOCKS_24M` + `DBT_WORDS_96M`** | **`114.2`** | **`114.2`** | **`114.2`** | `16` / `15` / `10` | **Duplicated per-`DbtSpace` jump tables & metadata** |
| **Subtotal — Duplicated DBT Engine Overhead** | **`777.6`** | **`775.4`** | **`114.2`** | — | **Nearly `0.8 GiB` wasted from `CodeGroup` evictions alone** |
| `DBT_MAPPED_FILE (.dbt)` | `198.7` | `198.7` | `0.0` | `2` | Zero-copy `MAP_PRIVATE` mapped `.dbt` images (`code.dbt`, `runtime.node.dbt`) |
| `STORE_OBJECT_FILE` | `464.3` | `384.2` | `120.2` | `3,101` | Guest mapped binaries/assets + RELRO/data CoW |
| `OTHER_ANON (rw-p)` | `1,771.8` | `1,771.8` | `1,771.8` | `6,094` | Guest V8/Node/Blink heaps (~1.39 GiB native) + per-space auxiliary buffers / soft-MMU tables |
| `OTHER_FILE (/ltp/vs-bench)` | `8.1` | `8.1` | `0.2` | `3` | Harness binary |
| **Total** | **`3,225.8`** | **`3,142.4`** | **`2,008.9`** | — | *(Compare Native Debian 13 `CgroupPeak = 1,518.8 MiB`)* |

#### Exact Two-Stage Mechanism (Verified via `APPINE_STRACE=1` & `/proc/self/maps`)

**Stage A (Trigger) — `glibc 2.41` breaks D9-a Canonical Build-ID Slot Placement (`0%` hit rate on Debian 13)**:
Tracing `dlopen("vscode-sqlite3.node")` with `APPINE_STRACE=1` (`aarch64` syscall `222 = mmap`) reveals how `glibc 2.41`'s `_dl_map_segments` loads every 64 KiB-aligned (`p_align = 0x10000`) `.so` and `.node` on a 4 KiB host:

```text
0.207 [2] 222([0,            1e4f10, 0, 822, ffffffffffffffff, 0]) = 0x7fffba61b000   # 1. PROT_NONE anonymous reserve (span + 64 KiB)
0.207 [2] 222([7fffba620000, 1d4f10, 5, 812, 16,               0]) = 0x7fffba620000   # 2. MAP_FIXED file overlay at 64 KiB-aligned addr
```

Because `Mm::canonical_key_for_map` (`core/kernel/src/mm.rs`) requires `addr == 0 && !MAP_FIXED && prot & PROT_READ != 0 && fd >= 0` and `canonical_library_key` (`core/kernel/src/loader.rs`) requires exact `e.span == map_len`, **zero** Debian 13 shared libraries or `.node` addons land inside `[CANONICAL_LIB_START, CANONICAL_LIB_END)` (`0x6000_0000_0000..0x7e00_0000_0000`). Every library (`runtime.node` `109.8 MiB` `.text`, `vscode-sqlite3.node`, `watcher.node`, `libgtk-3.so`, `libc.so.6`, `libffmpeg.so`) falls back to top-down `find_free` at `0x7fff...`.

This produces two immediate failures:
1. Different VS Code processes `dlopen` `.node`/`.so` modules in different orders and **collide at identical `0x7fff...` addresses**.
2. Identical `.node` files produce fragmented `.dbt` caches at different load bases (e.g., `vscode-sqlite3.node` (`ino=962486`) already split across **7+ distinct `.dbt` files** at `0x7ffbb9c20000`, `0x7fffba620000`, `0x7ffbb9a20000`, `0x7fffb9220000`, etc.).

**Stage B (Amplifier) — `CodeGroup::admit_or_demote` counts V8's `253.9 MiB` virtual `rwxp` CodeRange in `member_total_bytes`**:
Inspecting `/proc/self/maps` of a single `/usr/share/code/code` process shows its exact executable VMA split:

```text
r-xp_file_MiB = 194.3 MiB    private_exec_MiB = 253.9 MiB    (total_exec_lines = 100)
  555558780000-555561cc2000 r-xp 03220000 /usr/share/code/code   (149.3 MiB main .text)
  5555f0000000-5555f7dc0000 rwxp 00000000 [anon:v8]              (125.8 MiB virtual JIT range)
  5555f7dc0000-5555f7fdd000 r-xp 03240000 /usr/share/code/code   (  2.1 MiB V8 RemapEmbeddedBuiltins)
  5555f7fdd000-555600000000 rwxp 00000000 [anon:v8]              (128.1 MiB virtual JIT range)
  7fffba620000-7fffba7dd000 r-xp 00000000 .../vscode-sqlite3.node
  7fffbd8a0000-7fffbda3c000 r-xp 00000000 .../libc.so.6
  7fffbe000000-7fffbe831000 r-xp 00000000 .../libgtk-3.so.0.2417.32
```

In `CodeGroup::admit_or_demote` (`core/kernel/src/mm.rs:10158-10184`), whenever a live member encounters even a tiny 4 KiB `.so`/`.node` collision (or a `2.1 MiB` `RemapEmbeddedBuiltins` vs. `[anon:v8]` overlap), `admit()` falls through to `admit_or_demote()` to demote just the conflicting interval. However, `admit_or_demote()` checks:

```rust
u128::from(kept_member_bytes) * 2 < u128::from(member_total_bytes)
```

where `member_total_bytes` sums `layout` (`194.3 MiB`) **plus** `private` (`253.9 MiB` of mostly untouched virtual `[anon:v8]` `rwxp` space) = **`448.2 MiB`**:
- `194.3 × 2 = 388.6 MiB < 448.2 MiB` -> **unconditionally `AdmitOutcome::Rejected`!**
- Consequently, **12–14 VS Code processes are evicted from `CodeGroup` on every launch**, discarding their shared `DbtSpace` (`space_generation++`), allocating `23` private `DbtSpace` caches (`+777.6 MiB` RAM), and forcing **`21.42%`** of warm-startup CPU back into live translation (`prepare_block` / `dbt_translate_insn` / `sync_written`).

---

### 6.3 Root Cause #2 (P1 — Multi-Process BKL Contention): `evict_unlinked_tmpfs_inner -> dead_store_inodes`

- In `vs_scroll.perf.data` (`14,287` samples), `run_post_syscall_sweeps -> collect_released -> evict_unlinked_tmpfs_inner -> dead_store_inodes -> Mm::visit_mapped_inos -> btree::Iter::next` consumes **`1.16%` of total 4.4-core CPU** (`~5%` of a single core, held exclusively under the global BKL — **`24%` of all `syscall::dispatch` time during scroll**), and **`1.18%`** during startup.
- Even after Chromium Wave 4's edge-triggered `ReleasedInos` and `[min_ino, max_ino]` guard, VS Code's `20–23` concurrent processes hold ~300–500 VMAs each (~8,000 VMAs total). Every unlinked `/dev/shm` release triggers `dead_store_inodes` (`core/kernel/src/syscall/fs.rs:12282`), which iterates every process's full VMA `BTreeMap`.
- Maintaining a tiny per-`Mm` index/multiset of mapped ephemeral/tmpfs inodes (typically 0–5 entries vs. ~400 total VMAs) turns `Mm::visit_mapped_inos` from `O(all processes × all VMAs)` into `O(mapped tmpfs VMAs)`.

---

### 6.4 Secondary Observations (P2 — Re-measure After P0)

- **`pid_status -> Mm::resident_split` (`1.46%` startup)**: VS Code's memory monitor / watchdog polls `/proc/<pid>/status` across 20+ processes. Low priority unless it stays prominent after P0 eliminates 23× `DbtSpace` churn.
- **`dbt_sync_all -> sync_written` (`1.93%` startup, `0.84%` scroll; `455k–768k` invalidated blocks)**: Heavily amplified by P0's 12–14 `CodeGroup` evictions and live re-translation across 23 `DbtSpace`s; re-profile residual V8 `ic ivau` cost *after* P0 lands before designing any V8-JIT-specific cache changes.

---

## 7. Ruled-Out Hypotheses & Non-Issues

1. **Wayland / `wl_shm` / Skia rasterization**: Official arm64 VS Code ships intact Clang `musttail` `SkRasterPipeline` codegen (like Debian Chromium), achieves `100.0%` zero-copy `wl_shm`, and reaches `55.35 fps` steady-state scrolling (`93.4%` of native). No compositor or Tier 1 NEON rasterization bottleneck exists.
2. **Default `profile.sh` / GPU backend / Sandbox**: `ELECTRON_OZONE_PLATFORM_HINT=auto` already enables Wayland + `zwp_text_input_v3` out of the box; `AUTO_GPU` fails fast without SwiftShader stalls; `--sandbox on` passes cleanly with negligible interactive overhead. No `profile.sh` workaround is needed.
3. **Node native tools (`rg`, `node-pty`, `@parcel/watcher`)**: Ripgrep searches 120 files in `7–9 ms` warm (`~1.8×` native); `node-pty` + `bash` + `inotify` work reliably with zero syscall gaps.
4. **`.dbt` size/block ceilings**: Converged `code.dbt` (`226.3 MiB`, `523k–535k` entries) and `runtime.node.dbt` (`34.7 MiB`, `99.9k` entries) stay well below Wave 1's `512 MiB` / `1,048,576`-block limits (`0` saturations).

---

## 8. Prioritized Pareto Optimization Roadmap

| Wave | Priority | Scope & Design | Expected Impact | Verification & Non-Regression |
|---|---|---|---|---|
| **Wave 1** | **P0-a** *(Done)* | **Fix `CodeGroup::admit_or_demote` core-share predicate** (`core/kernel/src/mm.rs`): evaluate member core retention against trusted file-backed `layout` bytes (`member_layout_bytes`) instead of summing anonymous/JIT `private` reservations, while preserving `shares_group_core` and demotion-budget bounds (`<= 64` intervals, `<= 25%` of shared universe). | **Verified (ABBA)**: `CodeGroup` evictions `12–14 -> 0` (2–4 single-range demotions across 13+ members); `WARM_STARTUP` `POST_SETTLE VmRSS` **`2,342.0 -> 2,031.1 MiB` (`-310.9 MiB`, `-13.3%`)**; `SETTLED_INTERACTIVE (8 s)` `VmRSS` **`3,098.6 -> 2,656.7 MiB` (`-441.9 MiB`, peak `-593.9 MiB`)** and `RssShmem` **`533.9–734.1 -> 304.8–321.8 MiB`**; `smaps` DBT overhead **`777.6 -> 321.2 MiB` (`-456.4 MiB`)**. Startup latency stayed flat (`title_ready 2,491.3 -> 2,479.4 ms`) because the single consolidated `256 MiB` `DbtSpace` fills to `240.6 MiB` (`252.2 MiB` RSS) and flushes twice while P0-b's non-canonical `.so`/`.node` collisions remain. | Alternating ABBAAB (`WARM_STARTUP`) & ABBA (`SETTLED_INTERACTIVE`) on `/ltp/vs-bench`, `smaps` at `t = 9 s`, `APPINE_LOG=1` eviction check, `code_groups_demote_with_large_private_jit_reservation` unit test, `clippy`, `cargo test --workspace`. |
| **Wave 1** | **P0-b** *(Done)* | **Extend D9-a canonical library placement to `glibc 2.41` `ld-linux-aarch64`** (`core/kernel/src/{loader,mm,task,syscall/{fs,mem,proc}}.rs`): record per-thread read-only non-pseudo `FileKind::Regular` opens (`Task::last_ro_regular_fd`) and match `glibc`'s `mmap(NULL, span + p_align, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_DENYWRITE, -1, 0)` reservation (`PAGE_SIZE < max_align <= LEAF_SPAN`) via `canonical_library_reserve_key` so the 2 MiB-aligned canonical slot lands the subsequent `MAP_FIXED` overlay directly at the canonical base. | **Verified**: **`99/99` (`100%`)** `.so`/`.node` modules in Debian 13 VS Code land in `[0x6000..0x7e00)` at bit-identical 2 MiB-aligned VAs across programs, `ulimit -s`, and reversed `dlopen` orders; `.dbt` cache collapses **`73 -> 29` files (`topdown_7fff 60 -> 0`, `dup_groups 9 -> 0`, `extra_files 42 -> 0`, `-28.26 MiB`)** (`libc.so.6` `12 -> 1`, `spdlog.node` `14 -> 1`, `vscode-sqlite3.node` `6 -> 1`); `CodeGroup` keeps `0` evictions and drops demotions to **`1`** (`RemapEmbeddedBuiltins` only; `0` `.so`/`.node` collisions across 101 shared ranges); cold empty-cache `title_ready` drops **`4,515.6 -> 3,470.3 ms` (`-1.05 s`)**. Warm startup remains flat vs. P0-a (`2,672 -> 2,668 ms`) because converged `code.dbt` (`234.6 MiB`) + `runtime.node.dbt` (`34.7 MiB`) alone (`269.3 MiB`) exceed a single `256 MiB` (`240.6 MiB` usable) `DbtSpace` code arena. | Live Debian 13 `/proc/self/maps` (`99/99` canonical), clean `.dbt` deduplication audit (`0` duplicates), `APPINE_LOG=1` eviction/demotion check, alternating ABBAAB (`WARM_STARTUP`) & ABBA (`SETTLED_INTERACTIVE`) vs. P0-a, host `smaps` at `t = 9 s`, `glibc_aligned_library_reserve_places_in_canonical_slot` + `mm.rs` unit tests, `clippy`, `cargo test --workspace`, Tier 1 `difftest`. |
| **Wave 2** | **P1** *(Done)* | **Per-`Mm` mapped-tmpfs/ephemeral inode tracking for `dead_store_inodes`** (`core/kernel/src/mm.rs`): maintain a reference-counted `EphemeralInos(BTreeMap<u64, u32>)` on `Mm` for non-FUSE (`v.fill.is_none()`) `store::is_ephemeral_ino` VMAs across `insert_vma`, `split_at`, `munmap`, `move_range`/`place_moved_vma`, and `label`, serving `Mm::maps_ino`, `Mm::visit_mapped_inos`, and `Drop` `EPHEMERAL_CLOSED` checks without scanning `vmas` (falling back to `vmas` for persistent store inodes). | **Verified**: Unbiased `perf` (`P0-b` -> `P1`): in `vs_scroll`, `Mm::visit_mapped_inos` drops **`178 -> 10` (`1.26% -> 0.07%`, `-94.4%`, `17.8×`)**, `dead_store_inodes` **`192 -> 25` (`-87.0%`)**, `evict_unlinked_tmpfs` **`219 -> 41` (`-81.3%`)**, `Shared::lock` BKL contention **`205 -> 141` (`-31.2%`)**, and total `syscall::dispatch` **`829 -> 614` (`-25.9%`)**; in `vs_startup`, `visit_mapped_inos` drops **`73 -> 4` (`-94.5%`)** and `dead_store_inodes` **`85 -> 6` (`-92.9%`)**. VS Code ABBA (`P0-b` vs `P1`, 14/14 clean): `WARM_STARTUP` `title_ready` **`2,621.9 -> 2,563.4 ms` (`-58.5 ms`, 3/3)** and `visual_ready` **`3,420.9 -> 3,379.7 ms` (`-41.2 ms`, 3/3)** (7/7 pairs faster on `title_ready` across all three workloads). | Unbiased `perf` (`P0-b` vs `P1`), VS Code ABBA (`WARM_STARTUP` / `EARLY_SCROLL` / `SETTLED_INTERACTIVE`), Firefox 160 & Chromium 158 ABBA parity, `ephemeral_inos_tracks_splits_moves_forks_relabels_and_queries` unit test, `clippy`, `cargo test --workspace`. |
| **Wave 3** | **P2-a** *(Done)* | **Tag-scoped `CodeGroup` invalidation + O(1) `DbtSpace::has_blocks()`** (`core/engine/src/c/{dbt,dbt_cache,dbt_trace,dbt_disk}.c`, `dbt_internal.h`, `engine.h`, `lib.rs`, `core/kernel/src/mm.rs`): pass `t->tag` into `dbt_invalidate_locked` and `dbt_trace_invalidate_locked` so one member's `ic ivau`/`mprotect`/`munmap` on `[anon:v8]` never compares against or retires other members' private blocks (`b->tag != 0 && b->tag != caller_tag`), bounding large private-only scans to `[tagged_block_lo, tagged_block_hi)`; add O(1) `DbtSpace::has_blocks()` for `Mm::code_space` instead of `block_count() == 0` scanning `flushed_items` under BKL + `d->lock`. | **Verified**: Eliminates `O(N^2)` cross-process V8 JIT fratricide (`71.7%–93.1%` dead V8 blocks + `15–24 MiB` forwarding stubs per flush); `DBT_STATS invalidated` drops **`-95.1%` to `-97.1%` (`20.5×–35×` lower: `588k–901k -> 25k–36k`)**, total translated `blocks` drop **`-37.4%` to `-40.5%` (`-573k` to `-1.06M`)**; `WARM_STARTUP` `title_ready` **`-90.1 ms` (3/3)**, `visual_ready` **`-217.5 ms`**, `STARTUP RssShmem` **`-97 MiB`**; `EARLY_SCROLL` `fps` **`+6.7%`**, `max` hitch **`-29.0%`**; unbiased `perf` `vs_scroll` `dbt_run` **`11.08% -> 7.31%` (`-34.0%`)**, `sync_written` **`1.49% -> 0.73%` (`-51.0%`)**, `appine_dbt_block_count` **`0.87% -> 0.00%` (`-100%`)**, and `vs_startup` `[JIT]` **`67.84% -> 70.86%`**. | Alternating ABBA (`vs-bench-p1` vs `vs-bench-p2a`, isolated converged `.dbt` caches, 14/14 clean), unbiased `perf` (`vs_startup`, `vs_scroll`), `code_group_private_invalidate_preserves_other_members` + `has_blocks_tracks_live_and_capacity_flushed_blocks` unit tests, `clippy`, workspace tests. |
| **Wave 3** | **P2-c** *(Done)* | **Skip `templates.arena` fetch/store on `rwxp` writable guest code pages** (`core/engine/src/c/{dbt_internal.h,dbt.c}`): record `writable = (pte & APPINE_PROT_WRITE) != 0` in `exec_span_view` (`dbt_exec_span_at`) and `x->src1_writable` in `dbt_extend_page1`, bypassing `dbt_template_fetch` and `dbt_template_store` whenever a block touches a writable executable page (such as `[anon:v8]` `rwxp` CodeRanges) while leaving `r-xp` ELF text and `RemapEmbeddedBuiltins` untouched. | **Verified**: Eliminates `~161 MiB` of dead V8 JIT template bloat in `templates.arena` (`608 MiB` VMA `194.6 -> 33.6 MiB` at `t = 9 s`, preventing unbounded growth up to `512 MiB` and unblocking `QuiescentTracker`); `SETTLED_INTERACTIVE (8 s)` `POST_SETTLE VmRSS` **`2,723.8 -> 2,472.1 MiB` (`-251.8 MiB`, `RssAnon -259.8 MiB`)**, `EDITOR_SCROLL` **`58.46 fps`** (`98.6%` of native `59.26 fps`, `j33=0/1`); `WARM_STARTUP` `POST_SETTLE VmRSS` **`2,198.4 -> 2,101.3 MiB` (`-97.1 MiB`, `RssAnon -108.7 MiB`, 3/3 lower)**; host `smaps` (`t = 9 s`) **`2,747.1 -> 2,487.1 MiB` (`-260.0 MiB` RSS, `-738.7 MiB` cumulative vs. Phase 1 baseline)**; unbiased `perf` `vs_scroll` `[JIT]` **`82.98% -> 83.98%`** (`dbt_run 7.39% -> 5.93%`, `-26.6%` samples; `dbt_template_fetch -61.7%`; `dbt_template_store -84.6%`). | Alternating ABBA (`vs-bench-p2a` vs `vs-bench-p2c`, isolated converged `.dbt` caches, 14/14 clean), host `smaps` (`t = 3 s / 9 s`), unbiased `perf` (`vs_startup`, `vs_scroll`), `writable_exec_pages_skip_anon_template_arena` unit test, `clippy`, `appine-engine`, `appine-lockstep`, `appine-kernel` (974/974). |
| **Wave 3** | **P2-b** *(Done)* | **Physical Android validation & Wayland `wp_viewport` damage fix** (`core/wayland/src/state/commit.rs`, `core/wayland/tests/compositor.rs`): validate Debian 13 VS Code `1.151.1` end-to-end on physical Samsung Galaxy S23 (`SM-S9110`, Android 16, Snapdragon 8 Gen 2, Adreno 740, `1080×2340@120 Hz`, `7,072.7 MiB` RAM -> `oom::default_limit() = 3,536.4 MiB`) and fix `surface_damage_to_buffer` failing to scale `wl_surface.damage` across the full buffer when `wp_viewport.set_destination` is set without `set_source`. | **Verified (Galaxy S23)**: Caught and fixed a real Android-only P0 rendering bug where every post-frame-1 Chromium/Electron update was clipped to the top-left `540×1099` quadrant on `2×` HiDPI displays; post-fix `PixelCopy` confirms full `1080×2197` rendering (Explorer, Monaco, integrated terminal, Copilot panel, status bar). Full OOB `profile.sh` (`--sandbox on`, `AUTO_GPU` -> Skia CPU in ~40 ms), `zwp_text_input_v3` ASCII + CJK IME (`20/20`, `p50 53.21 ms`, `Ln 1, Col 35`), touchpad scroll (`visual_changed=true`), `node-pty` bash terminal (`PTY ok=true`), bundled `rg` (`121` files, `99–165 ms`), `0` `CodeGroup` evictions (`1` demotion, `103` shared ranges), `0` BKL stalls, `0` kernel/OOM kills, peak `oom::footprint = 2,130.1 MiB` (`60.2%` of S23's `3,536.4 MiB` half-RAM limit, **`1.37 GiB` headroom**), and `POST_TRIM VmRSS 165.7–207.9 MiB`. | Physical Galaxy S23 `DisplayActivity` (`COLD` + `WARM1`/`WARM2` + `PixelCopy` visual audit + `smaps` + `/sys/fs/cgroup/memory.*`), `viewport_destination_only_scales_surface_damage_to_full_buffer` unit test, `appine-wayland` (37/37 + fuzz), `clippy`. |

---

## 9. Phase 2 Progress & Controlled ABBA Results

### 9.1 Wave 1 P0-a (`CodeGroup::admit_or_demote` member layout predicate)

**Change**: In `CodeGroup::admit_or_demote` (`core/kernel/src/mm.rs`), replaced `member_total_bytes` (which summed `layout` plus anonymous/JIT `private` reservations such as V8's `253.9 MiB` `[anon:v8]` CodeRange) with `member_layout_bytes = Self::ranges_bytes(layout)` so the `>= 50%` member retention gate evaluates shareable file-backed/trusted executable code while preserving `shares_group_core` and the `<= 64` intervals / `<= 25%` shared-universe demotion bounds. Added unit test `code_groups_demote_with_large_private_jit_reservation`.

**Controlled alternating ABBA on `/ltp/vs-bench` (clean release builds, converged `.dbt` cache, `0` kills / `0` stalls / `100.0%` zero-copy `wl_shm` across all runs)**:

| Workload | Metric | Baseline (A) | P0-a (B) | Delta |
|---|---|---:|---:|---:|
| **`APPINE_LOG=1` startup / 8 s** | `CodeGroup` evictions (inode `5756`) | `12–14` | **`0`** (`2–4` single-range demotions, `13` members) | **`-100%`** |
| **`WARM_STARTUP` (`2 s` settle, `n=3` ABBAAB)** | `window` / `title` / `visual` median ms | `1,022.7` / `2,491.3` / `3,211.6 ms` | `1,023.0` / `2,479.4` / `3,219.5 ms` | Flat (see note below) |
| | `POST_SETTLE VmRSS` median `[min..max]` | `2,342.0` `[2,339.8..2,511.6] MiB` | **`2,031.1`** `[2,028.8..2,173.6] MiB` | **`-310.9 MiB` (`-13.3%`)** |
| | `POST_SETTLE RssShmem` median | `569.9 MiB` | **`346.3 MiB`** | **`-223.6 MiB` (`-39.2%`)** |
| **`SETTLED_INTERACTIVE` (`8 s` settle, `n=2` ABBA)** | `POST_SETTLE VmRSS` (`A1/A2` vs `B1/B2`) | `2,971.8 / 3,225.4 MiB` (avg `3,098.6`) | **`2,631.5 / 2,681.9 MiB`** (avg **`2,656.7`**) | **`-441.9 MiB` (peak `-593.9 MiB`)** |
| | `POST_SETTLE RssShmem` | `533.9 / 734.1 MiB` | **`321.8 / 304.8 MiB`** | **`-212 to -429 MiB` (`-40% to -58%`)** |
| | `EDITOR_SCROLL` fps (`max` ms) | `57.59 / 58.53 fps` (`34.35 / 32.99 ms`) | `57.01 / 55.57 fps` (`50.63 / 50.01 ms`) | Near-parity (cache-cap flushes, see below) |
| **`EARLY_SCROLL` (`1.5 s` settle, `n=1`)** | `POST_SETTLE VmRSS` (`RssShmem`) | `2,249.5 MiB` (`605.6 MiB`) | **`2,006.8 MiB`** (**`305.3 MiB`**) | **`-242.7 MiB` (`-300.3 MiB` Shmem)** |
| | `EDITOR_SCROLL` fps (`max` ms) | `26.53 fps` (`449.84 ms`) | **`29.13 fps`** (**`200.29 ms`**) | `+9.8%` fps, **`-55%` max hitch** |
| **Host `/proc/<pid>/smaps` (`t = 9 s`)** | `DBT_CODE_CACHE_256M` + `DBT_META` | `663.4 + 114.2 = 777.6 MiB` | **`307.9 + 13.3 = 321.2 MiB`** | **`-456.4 MiB` (`-58.7%`)** |
| | Active `/usr/share/code/code` `DbtSpace`s | `23` spaces (`663.4 MiB`) | **`1` shared space (`252.2 MiB`)** | Collapsed to `1` |

**Key finding motivating P0-b (and follow-up capacity check)**:
- Collapsing all `13+` `/usr/share/code/code` processes into **1** shared `256 MiB` `DbtSpace` immediately cut `VmRSS` by **`311–594 MiB`** (`-456 MiB` in DBT code/metadata alone).
- However, startup latency remained flat (`2,491 -> 2,479 ms`) and `DBT_STATS` showed higher block churn (`1.20M -> 1.59M` blocks, `423k -> 594k` invalidated) because the single shared `256 MiB` `DbtSpace` fills right up to its usable `240.6 MiB` code-arena ceiling (`252.2 MiB` RSS) and triggers **two full `dbt_flush`es** during startup (`table=557,489` at `240.6 MiB`, then `table=714,287` at `240.4 MiB`).
- Contributing space pressure comes from `code.dbt` (`502k` blocks), `runtime.node.dbt` (`100k` blocks), `10+` V8 isolates' JIT blocks, and **per-member private copies of demoted/colliding `.so`/`.node` and `RemapEmbeddedBuiltins` ranges** (because P0-b has not yet landed). Re-measure code-arena headroom immediately after P0-b eliminates cross-process `.so`/`.node` duplication.

### 9.2 Wave 1 P0-b (`glibc 2.41` `ld-linux-aarch64` Canonical Library Placement)

**Survey & Change**:
- Surveying all `635` `ET_DYN` executable shared libraries and `.node` addons in Debian 13 `/ltp/vs-deb-prof/store` confirmed `635/635` (`100%`) have `max p_align = 0x10000` (`64 KiB`), `0` have `lo != 0`, `7` use `-z separate-code`, and `618/635` carry `NT_GNU_BUILD_ID` (`17` use the existing `(file_size, head[..4096])` fallback).
- Tracing `98/98` library loads in `/usr/share/code/code` + `vscode-sqlite3.node`/`watcher.node`/`spdlog.node` via `APPINE_STRACE=1` confirmed `100%` follow `openat(O_RDONLY)` -> `read(832)` -> `fstat` -> (optional `mmap(RW, ANON)` for `ld.so` allocator) -> `mmap(NULL, allocend + 0x10000, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_DENYWRITE, -1, 0)` -> `mmap(aligned, allocend, prot, MAP_PRIVATE | MAP_FIXED | MAP_DENYWRITE, fd, 0)`, with `page_up(reserve) - page_up(map) == 0x10000` on all `98/98`.
- Added `Task::last_ro_regular_fd` (recorded by `openat`/`openat2` on read-only non-pseudo `FileKind::Regular`, cleared on `execve`), `CanonicalElf::max_align` + `loader::canonical_library_reserve_key` (matching `span + max_align` or `span + max_align - PAGE_SIZE` for `PAGE_SIZE < max_align <= LEAF_SPAN`), and `syscall::mem::canonical_reserve_key` -> `Mm::canonical_reserve_key_for_fd` -> `Mm::map_with_canonical_key`. Because `find_canonical_free` returns a 2 MiB-aligned slot (`LEAF_SPAN`), `ALIGN_UP(slot, 64 KiB) == slot`, so `MAP_FIXED` lands directly at the canonical base without a leading `munmap` and enables 2 MiB STLB superpages on large libraries (`runtime.node`, `libgtk-3.so`).

**Verification & Controlled ABBA (`vs-bench-p0a` [A] vs. `vs-bench-p0b` [B], clean release builds, converged `.dbt` caches, `0` kills / `0` stalls / `100.0%` zero-copy `wl_shm`)**:

| Workload / Audit | Metric | P0-a (A) | P0-b (B) | Delta |
|---|---|---:|---:|---:|
| **Debian 13 `/proc/self/maps` (`code` + 3 `.node`)** | Canonical `.so`/`.node` placement | `0 / 99` (`0%`) | **`99 / 99` (`100%`)** (`libc.so.6` bit-identical `0x798462000000` across `cat`/`sh`/`ulimit -s 4096`/`code`; identical under reversed `dlopen` order) | **`+100%`** |
| **Clean `.dbt` cache audit** | `.dbt` files / `topdown_7fff` / `dup_groups` / `extra_files` | `73` / `60` / `9` / `42` (`28.26 MiB` wasted; `libc` `12`, `spdlog` `14`, `sqlite3` `6`) | **`29`** / **`0`** / **`0`** / **`0`** (`0.00 MiB` wasted; `20/20` libs canonical incl. `runtime.node` `0x77492877c000`, `sqlite3` `1`) | **`-44` files (`-100%` dups)** |
| **`APPINE_LOG=1` `CodeGroup` (inode `5756`)** | Evictions / demotions | `0` / `2–4` | **`0` / `1`** (`RemapEmbeddedBuiltins` only; `101` shared `.so`/`.node` ranges with `0` collisions) | **Zero `.so`/`.node` collisions** |
| **`COLD_EMPTY_DBT`** (`n=1`, `--clear-dbt-cache`) | `window` / `title` / `visual` ms | `1,529.6` / `4,515.6` / `5,216.1 ms` *(Phase 1 baseline)* | `1,714.5` / **`3,470.3`** / **`4,506.1 ms`** (`files=26`) | **`-1,045 ms` title (`-23.1%`)** |
| **`WARM_STARTUP` (`2 s` settle, `n=3` ABBAAB)** | `window` / `title` / `visual` median ms | `1,111.6` / `2,672.1` / `3,612.9 ms` | `1,129.3` / `2,667.6` / `3,675.6 ms` | Flat (see capacity note) |
| | `POST_SETTLE VmRSS` median | `2,087.0 MiB` | `2,120.2 MiB` | Flat (`~2.1 GiB`) |
| **`SETTLED_INTERACTIVE` (`8 s`, `n=2` ABBA)** | `POST_SETTLE VmRSS` avg (`A1/A2` vs `B1/B2`) | `2,727.0 MiB` (`2,775.2 / 2,678.7`) | `2,701.7 MiB` (`2,720.3 / 2,683.1`) | `-25.3 MiB` |
| | `EDITOR_SCROLL` fps (`j33`) | `47.78 / 56.46 fps` (`16 / 3`) | `52.68 / 51.30 fps` (`8 / 7`) | Parity |
| **Host `/proc/<pid>/smaps` (`t = 9 s`)** | `TOTAL` RSS (`PSS`) / `DBT_CODE_CACHE` + `META` / `DBT_MAPPED_FILE` | `3,225.8` / `777.6` / `198.7 MiB` *(Phase 1 baseline)* | **`2,646.3 MiB`** (`2,555.3`) / **`330.9 MiB`** / **`273.0 MiB`** | **`-579.5 MiB` vs. baseline** |

**Post-P0-b Arena-Capacity Finding (next follow-up after Wave 2 P1)**:
- Even with `0` `CodeGroup` evictions (P0-a) and `0` `.so`/`.node` collisions or `.dbt` duplicates (P0-b), `WARM_STARTUP` stayed near `~2.67 s` (`blocks ~1.6M`, `invalidated ~660k`). Host `smaps` at `t = 9 s` shows why: the converged on-disk `.dbt` images mapped into the shared `CodeGroup` (`code.dbt 234.6 MiB / 544.7k entries` + `runtime.node.dbt 34.7 MiB / 100.3k entries` = **`269.3 MiB`** in `DBT_MAPPED_FILE`) **already exceed** a single `256 MiB` (`240.6 MiB` usable) `DbtSpace` code arena *before* counting `10+` V8 isolates' JIT blocks and other libraries. Eliminating warm-startup re-translation / flushes on monolithic Electron + `runtime.node` + multi-isolate V8 therefore requires evaluating whether static hot blocks or high-churn V8 JIT blocks dominate the `240.6 MiB` arena fills, then sizing/isolating accordingly (separate `engine/dbt-cache` decision).

### 9.3 Wave 2 P1 (Per-`Mm` Ephemeral/Tmpfs Inode Index for `dead_store_inodes`)

**Change**: Added a reference-counted `EphemeralInos(BTreeMap<u64, u32>)` field on `Mm` (`core/kernel/src/mm.rs`) tracking non-FUSE (`v.fill.is_none()`) ephemeral store inodes (`store::is_ephemeral_ino`, `[1 << 61, 1 << 62)`) across `insert_vma`, `split_at`, `munmap`, `move_range`/`place_moved_vma`, and `label` (zero heap allocation when empty; zero overhead on persistent `.so` mappings; excludes FUSE VMAs whose daemon-supplied `attr.ino` may fall in the ephemeral numeric range). `Mm::maps_ino` and `Mm::visit_mapped_inos` serve ephemeral queries directly from `ephemeral_inos` (fast-pathing `min_ino == max_ino` via `contains_key` and `min_ino < max_ino` via `BTreeMap::range`), falling back to `self.vmas` for persistent store inodes; `Drop for Mm` replaces its second full-VMA scan with `!self.ephemeral_inos.is_empty()`. Added unit test `ephemeral_inos_tracks_splits_moves_forks_relabels_and_queries`.

**Unbiased `perf` comparison (`vs-bench-p0b-fp` vs. `vs-bench-p1-fp`, `perf record -F 999 -e cpu-clock -g --call-graph fp`, no `APPINE_PERF_MAP`, `/ltp/vs-deb-prof/p1/perf-{p0b,p1}/`)**:

| Profile | Metric | P0-b Baseline | P1 | Delta |
|---|---|---:|---:|---:|
| **`vs_startup.perf.data`** (`8,434` vs `8,325` samples) | `Mm::visit_mapped_inos` | `73` (`0.87%`) | **`4` (`0.05%`)** | **`-94.5%` (`18.3×`)** |
| | `dead_store_inodes` | `85` (`1.01%`) | **`6` (`0.07%`)** | **`-92.9%` (`14.2×`)** |
| | `evict_unlinked_tmpfs` | `89` (`1.06%`) | **`18` (`0.22%`)** | **`-79.8%` (`4.9×`)** |
| | `Shared::lock` (BKL contention) | `289` (`3.43%`) | **`254` (`3.05%`)** | **`-12.1%`** |
| | `syscall::dispatch` | `656` (`7.78%`) | **`616` (`7.40%`)** | **`-6.1%`** |
| **`vs_scroll.perf.data`** (`14,168` vs `14,266` samples, `1.5 s` settle) | `Mm::visit_mapped_inos` | `178` (`1.26%`) | **`10` (`0.07%`)** | **`-94.4%` (`17.8×`)** |
| | `dead_store_inodes` | `192` (`1.36%`) | **`25` (`0.18%`)** | **`-87.0%` (`7.7×`)** |
| | `evict_unlinked_tmpfs` | `219` (`1.55%`) | **`41` (`0.29%`)** | **`-81.3%` (`5.3×`)** |
| | `Shared::lock` (BKL contention) | `205` (`1.45%`) | **`141` (`0.99%`)** | **`-31.2%`** |
| | `syscall::dispatch` | `829` (`5.85%`) | **`614` (`4.30%`)** | **`-25.9%`** |

**Controlled alternating ABBA (`vs-bench-p0b` [A] vs. `vs-bench-p1` [B], clean release builds, 14/14 clean with `0` kills / `0` stalls / `100.0%` zero-copy `wl_shm`, `/ltp/vs-deb-prof/p1/abba/`)**:

| Workload | Metric | P0-b (A) | P1 (B) | Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP` (`2 s` settle, ABBAAB `n=3` median)** | `window` ms | `1,101.9` `[1053.2..1111.1]` | **`1,082.0`** `[1062.6..1102.5]` | **`-19.9 ms`** |
| | `title_ready` (`big.ts`) ms | `2,621.9` `[2609.5..2628.3]` | **`2,563.4`** `[2524.6..2563.7]` | **`-58.5 ms` (`3/3` faster)** |
| | `visual_ready` ms | `3,420.9` `[3411.0..3614.8]` | **`3,379.7`** `[3281.2..3386.4]` | **`-41.2 ms` (`3/3` faster)** |
| **`EARLY_SCROLL` (`1.5 s` settle, ABBA `n=2` avg)** | `title_ready` ms | `2,611.2` (`2591.5 / 2630.8`) | **`2,570.7`** (`2572.8 / 2568.5`) | **`-40.5 ms` (`2/2` faster)** |
| | `EDITOR_SCROLL` fps (`max` ms) | `22.89` (`17.93 / 27.84`, `max 516.6 / 216.7`) | **`24.89`** (`24.27 / 25.51`, `max 200.0 / 250.0`) | **`+8.7%` fps** |
| **`SETTLED_INTERACTIVE` (`8 s` settle, ABBA `n=2` avg)** | `window` / `title` / `visual` ms | `1,131.3` / `2,679.7` / `3,669.9` | **`1,093.9` / `2,650.3` / `3,489.1`** | **`-37.4` / `-29.4` / `-180.8 ms`** |
| | `EDITOR_SCROLL` fps (`j33`) | `48.01` (`45.09 / 50.93`, `j33=16/12`) | **`48.32`** (`48.78 / 47.85`, `j33=11/11`) | Parity (`j33` `-21%`) |
| | `POST_SETTLE VmRSS` avg | `2,704.3 MiB` | `2,660.3 MiB` | Parity |

**Browser ABBA parity (`/ltp/vs-deb-prof/p1/browser-parity/`, `0` flushes, `0` kills)**:
- **Firefox 160.0** (`ff-bench-w4` vs. `ff-bench-p1`, ABBA `n=2`): `WARM` `ready 1,279.3/1,223.5 -> 1,289.2/1,256.4 ms` (`VmRSS 868.4 -> 866.7 MiB`); `INTERACTIVE` `ready 1,288.4/1,235.1 -> 1,250.5/1,230.4 ms`, `SMALL_ANIM 60.1/60.1 -> 60.2/60.2 fps`, `SCROLL 60.1/59.4 -> 60.2/59.7 fps` (parity).
- **Chromium 158** (`cr-bench-w4` vs. `cr-bench-p1`, ABBA `n=2`): `WARM_STARTUP` `window 866.4 -> 849.0/866.0 ms`, `ready 932.2 -> 924.4/934.6 ms` (`VmRSS 1,000.5 MiB`); `INTERACTIVE` `SMALL_ANIM 60.3/59.9 -> 60.1/60.2 fps`, `SCROLL 36.1/35.9 -> 37.0/36.2 fps`, `TYPING commit p95 10.25/11.36 -> 9.49/9.69 ms`, `vsync p50 21.17/21.75 -> 13.50/14.72 ms` (parity / improved typing latency).

### 9.4 Wave 3 P2-a (Tag-Scoped `CodeGroup` Invalidation + O(1) `DbtSpace::has_blocks`)

**Diagnostic Discovery (Single-`DbtSpace` Flush Composition & Post-P1 `perf`)**:
- Instrumenting `flush_world` on the shared `/usr/share/code/code` `256 MiB` (`252 MiB` usable) `DbtSpace` overturned the assumption that static `.dbt` code exceeded `252 MiB`: `runtime.node` (`34.7 MiB`) lives in a separate Copilot process (`0.00 MiB` in `code`'s space), and all shared ELF blocks (`code` + 99 `.so`s) used only **`91–127 MiB`**.
- Instead, all 3 capacity flushes in 11.6 s were caused by **dead V8 JIT garbage + 64 B retirement forwarding stubs** (`Flush #1 @ 3.82 s`: `78.96 MiB` V8 JIT with **`71.7%` dead** + `14.72 MiB` fwd stubs; `Flush #2 @ 6.22 s`: `110.50 MiB` V8 JIT with **`81.2%` dead** + `20.79 MiB` fwd stubs; `Flush #3 @ 11.61 s`: `108.47 MiB` V8 JIT with **`93.1%` dead** / only `29.6k` ≈ `7.5 MiB` live + `24.34 MiB` fwd stubs = **`~137 MiB` dead V8 garbage**).
- **Root cause #1**: `appine_dbt_invalidate` (`dbt.c`) and `dbt_code_changed` (`dbt.c`) called `dbt_invalidate_locked` (`dbt_cache.c`) and `dbt_trace_invalidate_locked` (`dbt_trace.c`) without passing `t->tag`. Because 10+ V8 processes in the `CodeGroup` map `[anon:v8]` at the identical virtual range `0x5555f0000000..0x555600000000`, any member's `ic ivau` or `mprotect`/`munmap` ran `block_matches` against *its own* `mmu` for every other member's private V8 blocks at that address, always failed, and mass-retired all other members' V8 JIT blocks in an `O(N^2)` fratricide cascade (explaining why `vs_scroll` `dbt_run` had regressed `7.22% -> 11.08%` after P0 merged spaces).
- **Root cause #2**: Post-P1 `vs_scroll.perf.data` also exposed `Mm::code_space -> appine_dbt_block_count` as the **#3 self hotspot (`0.87%` self / `0.91%` inclusive)** — once a shared space flushed (`flushed_live ~485k–528k`), every new child joining the `CodeGroup` called `space.block_count() == 0` under both the global BKL and `d->lock`, scanning all ~500k `flushed_items` entries.

**Change**:
1. Passed `t->tag` from `appine_dbt_invalidate` and `dbt_code_changed` into `dbt_invalidate_locked` and `dbt_trace_invalidate_locked`, skipping other members' private blocks/traces (`caller_tag && tag && tag != caller_tag`) and bounding large (`>= INVALIDATE_MAX_PAGES`) private-only range scans disjoint from `d->shared` (when `!dbt_flush_pending_relaxed(d)`) to `[tagged_block_lo, tagged_block_hi)`. Added `code_group_private_invalidate_preserves_other_members` in `core/engine/tests/dbt.rs`.
2. Added O(1) `appine_dbt_has_blocks` / `DbtSpace::has_blocks()` (`d->table_count > d->blocks_dead || d->flushed_live > 0`) and switched `Mm::code_space` (`core/kernel/src/mm.rs`) from `block_count() == 0` to `!has_blocks()`. Added `has_blocks_tracks_live_and_capacity_flushed_blocks` in `core/engine/tests/dbt/disk.rs`.

**Unbiased `perf` comparison (`vs-bench-p1-fp` vs. `vs-bench-p2a-fp`, `perf record -F 999 -e cpu-clock -g --call-graph fp`, no `APPINE_PERF_MAP`, `/ltp/vs-deb-prof/{p1/perf-p1,p2a/perf-p2a}/`)**:

| Profile | Metric | P1 Baseline | P2-a | Delta |
|---|---|---:|---:|---:|
| **`vs_startup.perf.data`** (`8,325` vs `7,887` samples, `-5.3%` total CPU-s) | `[JIT]` share / `vs-bench` share | `67.84%` / `16.91%` | **`70.86%` / `16.24%`** | **`+3.02 pp` JIT** |
| | `dbt_run` (incl.) | `10.16%` | **`8.43%`** | **`-17.0%`** (`-21.4%` samples) |
| | `dbt_invalidate_locked` (incl.) | `1.02%` (`retire 0.62%/0.59%`) | **`0.29%`** (`retire < 0.1%`) | **`-71.6%`** |
| | `sync_written` (incl.) | `1.54%` (`110` self) | **`1.12%`** (`86` self) | **`-27.3%`** |
| | `dbt_link_block` / `link_one` | `1.27%` / `1.21%` | **`0.70%` / `0.74%`** | **`-44.9%` / `-38.8%`** |
| **`vs_scroll.perf.data`** (`14,266` vs `13,223` samples, `-7.3%` total CPU-s) | `[JIT]` share / `vs-bench` share | `78.45%` / `12.17%` | **`82.98%` / `9.32%`** | **`+4.53 pp` JIT** (`-23.4%` host) |
| | `appine_dbt_block_count` (`Mm::code_space`) | `0.87%` (`124` self, `0.91%` incl.) | **`0.00%` (`0` samples)** | **`-100%`** |
| | `dbt_run` (incl.) | `11.08%` | **`7.31%`** | **`-34.0%`** (`-38.8%` samples) |
| | `sync_written` (incl.) | `1.49%` (`208` self) | **`0.73%`** (`92` self) | **`-51.0%`** |
| | `dbt_link_block` / `link_one` | `1.03%` / `0.93%` | **`0.57%` / `0.49%`** | **`-44.7%` / `-47.3%`** |
| | `dbt_template_fetch` / `install_mapped_direct` | `1.47%` / `0.62%` | **`0.97%` / `0.38%`** | **`-34.0%` / `-38.7%`** |
| | `dbt_invalidate_locked` | `0.58%` (`retire 0.34%/0.31%`) | **`0.33%`** (`retire < 0.1%`) | **`-43.1%`** |

**Controlled alternating ABBA (`vs-bench-p1` [A] vs. `vs-bench-p2a` [B], clean release builds, isolated converged `.dbt` caches, 14/14 clean with `0` kills / `0` stalls / `100.0%` zero-copy `wl_shm`, `/ltp/vs-deb-prof/p2a/abba/`)**:

| Workload | Metric | P1 (A) | P2-a (B) | Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP` (`2 s` settle, ABBAAB `n=3` median)** | `window` ms | `1,105.6` `[1082.2..1214.6]` | **`1,080.0`** `[1069.1..1085.2]` | **`-25.6 ms`** |
| | `title_ready` (`big.ts`) ms | `2,573.7` `[2547.8..2704.8]` | **`2,483.6`** `[2478.4..2497.7]` | **`-90.1 ms` (`3/3` faster)** |
| | `visual_ready` ms | `3,392.4` `[3309.8..3522.5]` | **`3,174.9`** `[3147.8..3407.9]` | **`-217.5 ms`** |
| | `STARTUP VmRSS` (`RssShmem`) median | `1,683.3 MiB` (`331.3 MiB`) | **`1,549.4 MiB`** (**`234.3 MiB`**) | **`-133.9 MiB` (`-97.0 MiB` Shmem)** |
| | `DBT_STATS` `blocks` / `invalidated` / `exits_lookup` | `1.53M` / `587.6k` / `96.5k` | **`959.8k`** / **`28.7k`** / **`62.1k`** | **`-37.4%` blocks / `-95.1%` inval (`20.5×`)** |
| **`EARLY_SCROLL` (`1.5 s` settle, ABBA `n=2` avg)** | `EDITOR_SCROLL` fps (`p95` / `max` ms) | `28.87` (`125.1` / `225.0 ms`) | **`30.80`** (**`100.1` / `159.7 ms`**) | **`+6.7%` fps, `-29.0%` max hitch** |
| | `TYPING commit_p95` avg | `86.20 ms` (`96.89 / 75.50`) | **`67.84 ms`** (`81.46 / 54.21`) | **`-21.3%`** |
| | `DBT_STATS` `blocks` / `invalidated` | `2.63M` / `894.0k` | **`1.57M`** / **`25.6k`** | **`-40.4%` blocks / `-97.1%` inval (`35.0×`)** |
| **`SETTLED_INTERACTIVE` (`8 s` settle, ABBA `n=2` avg)** | `title_ready` / `visual_ready` ms | `2,571.9` / `3,571.9 ms` | **`2,454.8` / `3,317.8 ms`** | **`-117.1` / `-254.1 ms` (`2/2` faster)** |
| | `STARTUP` / `POST_SETTLE RssShmem` | `351.7` / `337.8 MiB` | **`259.4` / `301.7 MiB`** | **`-92.4` / `-36.1 MiB` Shmem** |
| | `EDITOR_SCROLL` fps (`TYPING p50`) | `55.97` (`21.44 ms`) | `51.06` (**`20.13 ms`**) | Near-parity *(B warmed 2 runs vs A multi-run)* |
| | `DBT_STATS` `blocks` / `invalidated` | `2.56M` / `865.6k` | **`1.60M`** / **`35.1k`** | **`-37.5%` blocks / `-95.9%` inval (`24.7×`)** |

### 9.5 Wave 3 P2-c (Post-P2-a Audit & Bypassing `templates.arena` on `rwxp` Writable Code Pages)

**Post-P2-a Audit Discovery (`smaps` + `APPINE_LOG=1` + `perf`, `/ltp/vs-deb-prof/p2a/audit/`)**:
- **Capacity flushes resolved**: After P2-a, `APPINE_LOG=1` showed `0` `CodeGroup` evictions and `1` demotion (`RemapEmbeddedBuiltins`, 101 shared ranges intact), `vs_startup`/`vs_scroll` `perf` recorded `0` samples (`0.00%`) in `dbt_flush_locked`/`flush_world`, and `/usr/share/code/code`'s shared `256 MiB` (`252 MiB` usable) code cache stayed at `179.3 MiB` (`t = 3 s`) -> `234.1 MiB` (`t = 9 s`).
- **Hidden `~194 MiB` `RssAnon` leak in `templates.arena`**: Categorizing `t = 3 s` vs. `t = 9 s` host `smaps` revealed that a `608.00 MiB` merged anonymous VMA (`512 MiB` `templates.arena` + adjacent `96 MiB` `d->words`) ballooned from `54.1 MiB` at `t = 3 s` to **`194.6 MiB`** at `t = 9 s` on a **converged warm `.dbt` cache**. Inspecting `prepare_block()` (`core/engine/src/c/dbt.c`) showed it called `dbt_template_fetch()` and `dbt_template_store()` for every translated block — including `~567k` ephemeral `rwxp` V8 JIT blocks across 10+ isolates (`~350 B` each ≈ `~195 MiB`). Because V8 JIT blocks are never persisted to `.dbt` (`export_source_stream` only exports `t->shared` ELF sources), continuously bump `templates.shards[].stores` (poisoning `QuiescentTracker`), and warm runs have `had_published == false` (never calling `trim_anon_templates()`), `templates.arena` leaked `RssAnon` toward its `512 MiB` ceiling while adding `~1.17%` scroll CPU in shard-lock + `memcmp` hash collisions across isolates at `0x5555f0000000..0x555600000000`.
- **Remaining startup hotspot note**: Post-P2-a `vs_startup.perf.data` showed `openat -> pid_status -> Mm::resident_split -> mincore` at `1.65%` total CPU (`22%` of all BKL `syscall::dispatch` time, `127/130` samples from main-process `ThreadPoolSingl`), paired with `Shared::lock` (`3.12%`) and `TmpfsMapping::fault_range -> fallocate` (`1.00%`); kept as an optional future micro-optimization while P2-c targeted the far higher-leverage memory leak.

**Change**:
- Added `bool writable` (`view->host != NULL && (pte & APPINE_PROT_WRITE) != 0`) to `struct exec_span_view` (`dbt_exec_span_at`) and `bool src1_writable` to `struct xlate` (`dbt_extend_page1` reusing `dbt_exec_span_at`) in `core/engine/src/c/dbt_internal.h`.
- Updated `prepare_block` (`core/engine/src/c/dbt.c`) to skip `dbt_template_fetch` when `writable` and skip `dbt_template_store` when `writable || (total_nguest > x->limit0 && x->src1_writable)`. All `r-xp` ELF text and `RemapEmbeddedBuiltins` (`r-xp`) continue using `templates.arena` and `.dbt` caches unchanged.
- Added isolated unit test `writable_exec_pages_skip_anon_template_arena` in `core/engine/tests/dbt/disk.rs` covering pure `rwxp`, cross-page `r-xp -> rwxp`, pure `r-xp`, and `mprotect` `r-xp -> rwxp` transitions.

**Host `/proc/<pid>/smaps` (`t = 9 s`, P2-a vs. P2-c, `/ltp/vs-deb-prof/{p2a,p2c}/audit/smaps-9s.txt`)**:

| Host Mapping Category | Phase 1 Baseline | P2-a (`t = 9 s`) | P2-c (`t = 9 s`) | Delta (P2-c vs. P2-a / Baseline) |
|---|---:|---:|---:|---:|
| `608 MiB` (`templates.arena` + adj. `d->words`) | *(in `OTHER_ANON`)* | `194.6 MiB` | **`33.6 MiB`** | **`-161.0 MiB` Anon** |
| `DBT_CODE_CACHE_256M` | `663.4 MiB` | `301.2 MiB` | **`298.4 MiB`** (`297.8` PSS) | `-2.8 MiB` / **`-365.0 MiB`** |
| `DBT_MAPPED_FILE (.dbt)` | `198.7 MiB` | `271.2 MiB` | **`268.5 MiB`** (`RssFile`) | `-2.7 MiB` *(OS-reclaimable)* |
| `STORE_OBJECT_FILE` + `OTHER_FILE` + `SHMEM` | `472.4 MiB` | `404.7 MiB` | **`413.0 MiB`** (`338.5` PSS) | `+8.3 MiB` |
| `OTHER_ANON` + `DBT_META` (excl. `608M` above) | `1,886.0 MiB` | `1,575.4 MiB` | **`1,473.6 MiB`** | **`-101.8 MiB` Anon** |
| **Total Host `smaps` RSS (`PSS`, `Anon`)** | **`3,225.8 MiB`** (`3,142.4`, `2,008.9`) | `2,747.1 MiB` (`2,670.0`, `1,890.5`) | **`2,487.1 MiB`** (`2,411.9`, **`1,627.6`**) | **`-260.0 MiB` vs. P2-a (`-738.7 MiB` vs. Baseline)** |

*(Non-reclaimable `RssAnon + RssShmem` at `t = 9 s` is now `~1.92 GiB` vs. Native Debian 13's `1,480.9 MiB` — only `~+445 MiB` across 23 concurrent Electron/V8/Node processes; the remaining `~550 MiB` is clean OS-reclaimable file page cache.)*

**Unbiased `perf` comparison (`vs-bench-p2a-fp` vs. `vs-bench-p2c-fp`, no `APPINE_PERF_MAP`, `/ltp/vs-deb-prof/{p2a/perf-p2a,p2c/perf-p2c}/`)**:

| Profile | Metric | P2-a Baseline | P2-c | Delta |
|---|---|---:|---:|---:|
| **`vs_startup.perf.data`** (`7,887` vs `7,222` samples, `-8.4%` CPU-s) | `[JIT]` / `libc.so.6` share | `70.86%` / `2.28%` | **`71.30%` / `1.79%`** | `+0.44 pp` JIT (`-21.5%` libc) |
| | `dbt_run` (incl.) | `8.56%` (`675`) | **`7.50%` (`542`)** | **`-19.7%` samples** |
| | `prepare_block` (incl.) | `3.06%` (`241`) | **`2.34%` (`169`)** | **`-29.9%` samples** |
| | `dbt_template_fetch` / `dbt_template_store` | `0.72%` (`57`) / `0.22%` (`17`) | **`0.43%` (`31`) / `0.03%` (`2`)** | **`-45.6%` / `-88.2%` samples** |
| **`vs_scroll.perf.data`** (`13,223` vs `12,098` samples, `-8.5%` CPU-s) | `[JIT]` / `libc.so.6` share | `82.98%` / `2.11%` | **`83.98%` / `1.33%`** | **`+1.00 pp` JIT (`-37.0%` libc)** |
| | `dbt_run` (incl.) | `7.39%` (`977`) | **`5.93%` (`717`)** | **`-26.6%` samples** |
| | `dbt_template_fetch` / `dbt_template_store` | `0.97%` (`128`) / `0.20%` (`26`) | **`0.41%` (`49`) / `0.03%` (`4`)** | **`-61.7%` / `-84.6%` samples** |

**Controlled alternating ABBA (`vs-bench-p2a` [A] vs. `vs-bench-p2c` [B], clean release builds, isolated converged `.dbt` caches, 14/14 clean with `0` kills / `0` stalls / `100.0%` zero-copy `wl_shm`, `/ltp/vs-deb-prof/p2c/abba/`)**:

| Workload | Metric | P2-a (A) | P2-c (B) | Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP` (`2 s` settle, ABBAAB `n=3` median)** | `title_ready` / `visual_ready` ms | `2,393.6` / `3,049.1 ms` | `2,406.9` / **`3,046.0 ms`** | Parity |
| | `STARTUP VmRSS` (`RssAnon`) median | `1,574.3` (`788.2`) MiB | **`1,512.3`** (**`722.1`**) MiB | **`-62.0 MiB` (`-66.1 MiB` Anon, 3/3)** |
| | `POST_SETTLE VmRSS` (`RssAnon`) median | `2,198.4` (`1,323.4`) MiB | **`2,101.3`** (**`1,214.7`**) MiB | **`-97.1 MiB` (`-108.7 MiB` Anon, 3/3)** |
| **`EARLY_SCROLL` (`1.5 s` settle, ABBA `n=2` avg)** | `TYPING commit_p95` / `SCROLL max` ms | `63.7` / `125.4 ms` | **`56.7`** / **`117.6 ms`** | **`-11.0%` / `-6.2%`** |
| | `DBT_STATS` `blocks` / `invalidated` | `1.66M` / `29.1k` | **`1.59M`** / **`24.1k`** | `-4.1%` / `-17.3%` |
| **`SETTLED_INTERACTIVE` (`8 s` settle, ABBA `n=2` avg)** | `title_ready` / `visual_ready` ms | `2,383.8` / `3,219.3 ms` | **`2,383.6`** / **`3,193.7 ms`** | Parity (`-25.7 ms` visual) |
| | `STARTUP VmRSS` (`RssAnon`) | `1,634.8` (`832.5`) MiB | **`1,580.3`** (**`775.6`**) MiB | **`-54.4 MiB` (`-56.9 MiB` Anon, 2/2)** |
| | `POST_SETTLE VmRSS` (`RssAnon`) | `2,723.8` (`1,859.2`) MiB | **`2,472.1`** (**`1,599.5`**) MiB | **`-251.8 MiB` (`-259.8 MiB` Anon, 2/2)** |
| | `EDITOR_SCROLL` fps (`j33`) | `53.60 fps` (`58.65 / 48.55`, `j33=0/13`) | **`58.46 fps`** (`58.78 / 58.13`, **`j33=0/1`**) | **`+4.86 fps` (`98.6%` of native `59.26 fps`)** |
| **`COLD_EMPTY_DBT`** (`warmup-1`, `--clear-dbt-cache`) | `window` / `title` / `visual` ms | `1,529.6` / `4,515.6` / `5,216.1 ms` *(Phase 1 baseline)* | **`1,400.1`** / **`3,028.2`** / **`3,910.5 ms`** (`files=29`) | **`-1,487 ms` title (`-32.9%`)** |

### 9.6 Wave 3 P2-b (Physical Android Device Validation — Samsung Galaxy S23 & Wayland `wp_viewport` Damage Fix)

**Testbed**: Physical **Samsung Galaxy S23 (`SM-S9110`)**, Android 16 (API 36), `arm64-v8a`, 4 KiB host pages, Snapdragon 8 Gen 2, Qualcomm Adreno 740 (`OpenGL ES 3.2`), `1080×2340@120 Hz` (`1080×2197` usable `SurfaceView`, adaptive auto scale `2.0×` -> `540×1099` logical), `MemTotal = 7,072.7 MiB` (`oom::default_limit() = 3,536.4 MiB`, `MemAvailable = 1.54–1.63 GiB` before test), running the debug APK (`--profile release --features test-hooks,borrow-check`) at `d1c3c68a` + Wayland fix, launching Debian 13 VS Code `1.151.1` out-of-the-box via `/etc/profile.d/appine.sh` (`ELECTRON_OZONE_PLATFORM_HINT=auto`, `AUTO_GPU`, `--sandbox on`, zero extra CLI flags) on `/home/guiuser/bench-ws/src/big.ts`.

#### Real-Device Wayland Bug Caught & Fixed (`core/wayland/src/state/commit.rs`)

- **Symptom**: Inspecting the initial S23 `PixelCopy` captures revealed that while frame 1 uploaded the entire `1080×2197` surface (leaving top-right `_ □ X` buttons at `x = 950..1079, y = 0..67`), **every subsequent update** (Explorer file tree, Monaco editor text/line numbers, scrolling, IME typing, and the bottom integrated terminal panel) was hard-clipped to the top-left **`540×1099`** pixel quadrant (`x ∈ [0, 539], y ∈ [0, 1098]`).
- **Root cause**: Chromium/Electron with `wp_fractional_scale_v1` + `wp_viewporter` attaches a `1080×2197` physical buffer with `buffer_scale = 1`, calls `wp_viewport.set_destination(540, 1099)` *without* calling `set_source`, and reports damage in surface coordinates via `wl_surface.damage`. `surface_damage_to_buffer()` (`core/wayland/src/state/commit.rs`) only used proportional scaling when `src_buf.is_some()` and fell back to `sx * buffer_scale` (`scale = 1`) otherwise — causing `appine-gles`'s incremental `glTexSubImage2D` path to upload only the top-left quarter of every frame (invisible to headless `vs-bench`, which reads full `ShmBuffer` backing memory).
- **Fix & verification**: Per `wp_viewporter`, when `viewport_dst` is set without `viewport_src`, the effective source rectangle is the entire buffer `(0, 0, full_buf.width, full_buf.height)` regardless of `buffer_scale`. Updated `surface_damage_to_buffer()` to resolve `effective_src = src_buf.or_else(|| has_viewport_dst.then(|| FRect(0, 0, full_buf.w, full_buf.h)))`, added regression test `viewport_destination_only_scales_surface_damage_to_full_buffer` in `core/wayland/tests/compositor.rs` (`37/37` `appine-wayland` tests + 4 fuzzers pass, 0 clippy warnings), refreshed `.agents/maps/wayland.md`, and re-verified full unclipped `1080×2197` rendering on S23 via `PixelCopy` (Explorer, syntax-highlighted Monaco, minimap, sticky scroll, integrated bash terminal, Copilot panel, and status bar).

#### Physical Galaxy S23 Measurements (Debug APK w/ `borrow-check`, OOB `profile.sh`, `--sandbox on`)

| Phase / Metric | `COLD` (Empty `.dbt`) | `WARM1` (Converging `.dbt`) | `WARM2` (Converged `.dbt`) | Notes / Limit Comparison |
|---|---:|---:|---:|---|
| **Startup (`window` / `title` / `visual`)** | `4.20 s` / `11.56 s` / `12.30 s` | `3.58 s` / `12.59 s` / `12.78 s` | **`3.85 s` / `9.34 s` / `9.47 s`** | Debug APK w/ `borrow-check` + mobile cores (`WARM1` grew `runtime.node.dbt` `11.5 -> 34.9 MiB`); GPU process failed fast to Skia CPU in `~40 ms` |
| **`.dbt` cache on device** | `28` files (`245.7 MiB`) | `30` files (`284.8 MiB`) | **`30` files (`288.1 MiB`)** | `code.dbt 230.9 MiB`, `runtime.node.dbt 34.9 MiB`; `0` duplicates |
| **`CodeGroup` (`inode 5870`)** | `0` evictions, `1` demotion | `0` evictions, `1` demotion | **`0` evictions, `1` demotion** | `8–9` members, `103` shared ranges intact (`RemapEmbeddedBuiltins` only) |
| **`STARTUP` `VmRSS` / `oom::footprint`** | `1,196` / `1,116 MiB` (`11` procs) | `1,404` / `884 MiB` (`9` procs) | **`1,296` / `842 MiB`** (`9` procs) | `23.8%` of S23's `3,536.4 MiB` half-RAM `oom::default_limit()` |
| **`SETTLE_2S` `VmRSS` / `oom::footprint`** | `1,293` / `1,305 MiB` (`12` procs) | `1,608` / `1,083 MiB` (`12` procs) | **`1,543` / `1,062 MiB`** (`12` procs) | `30.0%` of limit |
| **`SETTLED_8S` `VmRSS` / `oom::footprint`** | `1,668` / `1,746 MiB` (`15` procs) | `1,730` / `1,278 MiB` (`12` procs) | **`1,790` / `1,350 MiB`** (`13` procs) | `38.2%` of limit (`tsserver` still booting at 8 s on mobile) |
| **`SETTLED_20S` `VmRSS` / `oom::footprint`** | — | `2,051` / `1,854 MiB` (`16` procs) | **`1,977` / `1,905 MiB`** (`16` procs) | **`53.9%` of limit** (`Swap 254–356 MiB` under ZRAM; `smaps`: `dbt_code 238.1 MiB`, `dbt_tpl 32.8 MiB`, `dbt_file 224.0 MiB` reclaimable) |
| **Session Peak `oom::footprint` / `oom_kill`** | `2,033.8 MiB` / **`0`** | `2,130.1 MiB` / **`0`** | **`2,130.1 MiB` / `0`** | **`60.2%` of `3,536.4 MiB` limit (`1.37 GiB` headroom on 8 GB; fits 6 GB `~2.8 GiB` limit)** |
| **`POST_TRIM` `VmRSS` / `oom::footprint`** | `147.4` / `145.6 MiB` (`0` procs) | `165.7` / `163.3 MiB` (`0` procs) | **`207.9` / `237.5 MiB`** (`0` procs) | Clean teardown + `appine-gles` thread reclaimed; `0` BKL stalls, `0` kernel kills |
| **UX: `zwp_text_input_v3` IME + CJK** | — | `20/20`, `p50 58.29 ms`, `visual=true` | **`20/20`, `p50 53.21 ms` (`p95 112.0`, `max 159.9 ms`)** | `ime_ever=true`; ASCII + CJK `InputConnection.commitText(" // S23中文IME测试")` landed visibly (`Ln 1, Col 35`) |
| **UX: Touchpad scroll (`190` finger ticks)** | — | `4.27 fps` (`visual=true`, warming `.dbt`) | **`12.49 fps`** (`p50 73.98 ms`, `visual=true`) | Full `1080×2197` software Skia + `borrow-check` + ZRAM pressure (mirrors Firefox S23 `10.9 fps` full-viewport SWGL ceiling); scrolled `big.ts` to line `2040+` |
| **UX: Integrated terminal & `rg`** | — | `PTY ok=true`, `rg 121 files / 99 ms` | **`PTY ok=true`, `rg 121 files / 165 ms`** | `Ctrl+\`` opened visible bash terminal (`node-pty`) and executed command cleanly |

### 9.7 Long-Session 256 MiB Code-Cache Stress Test (~113 s Multi-Round Coding Session)

**Motivation**: Because P2-a/P2-c showed the shared `/usr/share/code/code` `256 MiB` (`252 MiB` usable) `DbtSpace` reaching `234.1 MiB` by `t = 9 s` (`~18 MiB` headroom), we stress-tested a continuous ~113 s multi-round coding session at `5218cc9e` (`--mode long_session --settle-ms 8000 --rounds 5`) to measure whether prolonged IDE usage causes disruptive flush thrashing, memory leaks, or interactive jank. Each of the 5 rounds opens 2 distinct TypeScript modules via Quick Open (`Ctrl+P`), edits + invokes autocomplete (`Ctrl+Space`) + saves (`Ctrl+S`), switches back to `big.ts`, runs Go-to-Symbol (`Ctrl+Shift+O`), triggers Workspace Search (`Ctrl+Shift+F` / bundled `rg`), runs shell commands in the integrated terminal (`git status`, `git diff`, `wc`, `grep`), and measures `190`-tick `EDITOR_SCROLL` + `25`-key `EDITOR_TYPING` + live host `/proc/self/smaps`.

#### Uninstrumented Warm-Cache 5-Round Session (`5218cc9e`, clean release build, `0` kills, `0` stalls, `100.0%` zero-copy `wl_shm` across `4,587` frames)

| Stage | Time | `EDITOR_SCROLL` (`fps`, `p50` / `p95` / `max`, `j33`) | `EDITOR_TYPING` (`p50` / `p95` / `max` commit) | `VmRSS` | `max_space` (`256 MiB` shared) | `dbt_tpl` (`templates.arena`) |
|---|---:|---|---:|---:|---:|---:|
| `SETTLED_R0` | `12.4 s` | — | — | `2,509.6 MiB` | `232.1 MiB` | `33.3 MiB` |
| `ROUND_1` | `33.7 s` | `57.49 fps` (`16.67` / `18.18` / `34.65 ms`, `j33=2`) | `15.92` / `29.45` / `43.74 ms` | `2,763.4 MiB` | `249.1 MiB` | `38.0 MiB` |
| `ROUND_2` | `53.6 s` | `58.83 fps` (`16.70` / `17.43` / `32.21 ms`, `j33=0`) | `16.34` / `26.20` / `48.46 ms` | `2,619.7 MiB` | `249.1 MiB` | **`7.4 MiB`** *(hot-swap trimmed)* |
| `ROUND_3` | `72.8 s` | `56.19 fps` (`16.69` / `18.97` / `65.54 ms`, `j33=2, j50=1`) | `16.72` / `19.79` / `32.18 ms` | `2,799.8 MiB` | `249.1 MiB` | `7.2 MiB` |
| `ROUND_4` | `92.6 s` | `58.73 fps` (`16.71` / `17.45` / `64.73 ms`, `j33=1, j50=1`) | `15.63` / `25.65` / `26.41 ms` | `2,900.9 MiB` | `249.1 MiB` | `7.8 MiB` |
| `ROUND_5` | `112.4 s` | **`59.07 fps`** (`16.68` / `17.58` / `18.61 ms`, `j33=0`) | `16.52` / `18.96` / `21.91 ms` | `2,847.4 MiB` | `249.1 MiB` | `9.1 MiB` |
| `POST_TRIM` | Exit | — | — | **`132.6 MiB`** (`Anon 123.1`, `Shmem 0.0`) | — | — |

#### Cache Composition & `flush_world` Telemetry (Temporary `APPINE_DBT_DIAG=1` Probe on Matched Warm Session)

| Event | Timing | Trigger | Code Cache Used / `252 MiB` | `table_count` / `786,432` | `sh_code` (ELF) | `pr_v8_5555` (V8 JIT) | Cold Stubs (`a+b`) | `fwd` (`dead%`) | STW Pause (`wait + flush`) |
|---|---|---|---|---|---|---|---|---|---|
| **Flush #1** (`gen 0->1`) | `~9 s` (end of settle) | **`TABLE_LIMIT`** (`100%`) | `235.1 / 252.0 MiB` *(`16.9 MiB` free)* | **`786,432 / 786,432`** | `127.6 MiB` (`476k` blk) | `61.5 MiB` (`244k` blk, `97.2%` live) | `23.4 MiB` | `1.50 MiB` (`3.1%`) | `0.25 + 30.06 = 30.3 ms` |
| **Flush #2** (`gen 1->2`) | `+16.4 s` (mid Round 1) | **`TABLE_LIMIT` + `CACHE`** | **`251.0 / 252.0 MiB`** (`99.6%`) | **`786,432 / 786,432`** | `97.9 MiB` (`312k` blk) | **`117.9 MiB`** (`455k` blk, `97.7%` live) | `28.8 MiB` | `0.68 MiB` (`1.4%`) | `0.07 + 27.50 = 27.6 ms` |
| **Steady `gen=2` (`+24.5 s..+103.5 s`)** | `83 s` (Rounds 1–5) | `0` flushes during active coding | `104.3 -> 224.6 / 252.0 MiB` | `287k -> 659k / 786k` | `60.8 -> 83.6 MiB` (`253k`, `99%` disk) | `29.7 -> 111.2 MiB` (`400k`, `94%` live) | `12.1 -> 25.9 MiB` | `0.02 -> 1.54 MiB` | `0` flushes |
| **Flush #3** (`gen 2->3`) | `+107.7 s` (window close) | **`batch_cache_full`** | **`252.0 / 252.0 MiB`** (`100%`) | `763,474 / 786,432` (`97.1%`) | `88.8 MiB` (`277k` blk) | **`128.1 MiB`** (`472k` blk, `94.6%` live) | `29.0 MiB` | `1.60 MiB` (`3.4%`) | `0.03 + 27.04 = 27.1 ms` |

**Verified findings & architectural decision**:
1. **No dead-block leak, no orphan-tag leak, and no `templates.arena` leak**: During active coding, `orphan_tags = 0 (0.00 MiB)`, dead blocks stay at `1.4%–3.4%` (`fwd` stubs `<= 1.60 MiB`), `words[]` stays below `46.6 / 96.0 MiB`, `veneer` stays below `0.28 / 2.0 MiB`, and `templates.arena` stays bounded at `7.2–11.8 MiB` after `QuiescentTracker` hot-swap.
2. **Capacity is consumed by genuinely live V8 JIT across 10–11 concurrent isolates (>50% of both slots and code)**: Renderer (`t12`, `52.6 -> 67.6 MiB`, `212k -> 248k` live blocks) accounts for half of all private V8 JIT, followed by semantic `tsserver` (`t31`, `19.9 -> 23.2 MiB`), ExtHost (`t21`, `11.5 MiB`), syntax `tsserver` (`t29`, `9.5–11.2 MiB`), and 6 smaller utility/main isolates (`~15–20 MiB` combined).
3. **Healthy steady-state cadence — no `engine/dbt-cache` redesign warranted**: Flush #1 hits `TABLE_LIMIT` (`786,432`) early only because `gen=0` retains one-shot startup/prewarm ELF blocks (`476k` `sh_code` + `48k` `sh_canon_other`). Once flushed to the active interactive working set (`gen=2`), `sh_code` saturates cleanly at `~83–89 MiB` (`~250k–277k` blocks, `99%` zero-copy from `code.dbt`), while live V8 JIT grows slowly (`~0.4–0.6 MiB/s`), giving **`~83–120 s` per capacity cycle** with `~27 ms` STW flush latency and `56.2–59.1 fps` sustained scrolling. Splitting Renderer/`tsserver` into separate `DbtSpace`s would trade an extra `+150–200 MiB` of `RssShmem`/metadata per space on memory-constrained 6–8 GB phones merely to defer an already-imperceptible `27 ms` flush, and raising `TABLE_LIMIT` alone cannot surpass the AArch64 `±128 MiB` direct-branch `252 MiB` code-arena ceiling (hit simultaneously at Flush #2 and #3).

---

## 10. Cumulative Phase 1 -> Phase 2 Summary

| Metric | Phase 1 Baseline | Phase 2 Final (`P0-a..P2-b`) | Cumulative Delta |
|---|---:|---:|---|
| **Headless host `smaps` RSS (`t = 9 s`, 23 procs)** | `3,225.8 MiB` | **`2,487.1 MiB`** | **`-738.7 MiB` (`-22.9%`)** |
| **Headless `SETTLED_INTERACTIVE` `VmRSS`** | `2,844–3,177 MiB` | **`2,472.1 MiB`** | **`-372` to `-705 MiB`** |
| **Headless `COLD_EMPTY_DBT` `title_ready`** | `4,515.6 ms` | **`3,028.2 ms`** | **`-1,487 ms` (`-32.9%`)** |
| **Headless `WARM_STARTUP` `title` / `visual`** | `2,638.4` / `3,679.3 ms` | **`2,406.9` / `3,046.0 ms`** | **`-231.5` / `-633.3 ms`** |
| **Headless `EDITOR_SCROLL` (`8 s` settle)** | `55.35 fps` (`j33=2`) | **`58.46 fps`** (`j33=0/1`) | **`98.6%` of native `59.26 fps`** |
| **`CodeGroup` evictions / canonical `.so` / `.dbt` dups** | `12–14` / `0%` / `42` extra | **`0` / `100%` (`99/99`) / `0` extra** | Eliminated |
| **DBT `invalidated` blocks / startup flushes** | `455k–901k` / `2–3` | **`24k–35k` / `0`** | **`-95%` to `-97%`** |
| **Physical Galaxy S23 (`SM-S9110`, 8 GB)** | Unverified *(+ viewport damage clip bug)* | **Pass (`0` OOM/BKL/kills, `1.37 GiB` OOM headroom, full `1080×2197` UI/IME/PTY/scroll)** | End-to-end Android verified |
| **Headless 113 s Long-Session Stress Test (5 rounds)** | Unverified | **`56.2–59.1 fps` scroll, `VmRSS 2.62–2.90 GiB` (`dbt_tpl 7–12 MiB`), `83 s` steady-state per `27 ms` flush** | No leak / no thrashing |
