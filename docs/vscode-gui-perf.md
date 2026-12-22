# VS Code Wayland GUI Performance Survey & Optimization Assessment

> **Date**: 2026-12-21
> **Status**: Phase 0 Bring-Up & Phase 1 Baseline / Profiling Complete (ready for Phase 2 Wave 1–2 implementation)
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
| **Wave 1** | **P0-a** | **Fix `CodeGroup::admit_or_demote` core-share predicate** (`core/kernel/src/mm.rs`): evaluate member core retention against file-backed `layout` bytes (or exclude non-conflicting anonymous/JIT `private` reservations from `member_total_bytes`) while keeping strict conflict/demotion-budget bounds (`<= 64` intervals, `<= 25%` of shared universe). | Eliminates 12–14 `CodeGroup` evictions/launch; collapses `23` `DbtSpace`s into `1–2` shared spaces (**`-650 to -800 MiB` `VmRSS`**) and removes **`~15–20%`** warm-startup live re-translation CPU. | Alternating ABBA on `/ltp/vs-bench` (`WARM_STARTUP`, `SETTLED_INTERACTIVE`, `smaps`, `APPINE_LOG=1` evictions = `0`); regression checks on Firefox 160, Debian Chromium 156, `appine-bench`, `appine-lockstep`, `cargo test --workspace`. |
| **Wave 1** | **P0-b** | **Extend D9-a canonical library placement to `glibc 2.41` `ld-linux-aarch64`** (`core/kernel/src/mm.rs`, `core/kernel/src/loader.rs`): handle `glibc`'s 64 KiB-aligned `mmap(PROT_NONE, ANONYMOUS)` + `MAP_FIXED` overlay sequence (or canonicalize `e.span + p_align - PAGE_SIZE` reservations) so Debian `.so` and `.node` modules land at stable `[CANONICAL_LIB_START, CANONICAL_LIB_END)` slots across processes. | Eliminates `0x7fff...` cross-process `.so`/`.node` address collisions and `.dbt` fragmentation (`7+` -> `1` `.dbt` per `.node`); improves all Debian glibc multi-process workloads (VS Code, Chromium, Node, Python). | Verify `/proc/<pid>/maps` places `.so`/`.node` inside `0x6000..0x7e00`, `vscode-sqlite3.node` produces `1` `.dbt` file, and `CodeGroup` demotions drop near `0`; full `cargo test --workspace` + glibc `difftest`. |
| **Wave 2** | **P1** | **Per-`Mm` mapped-tmpfs inode tracking for `dead_store_inodes`** (`core/kernel/src/mm.rs`, `core/kernel/src/syscall/fs.rs`): maintain a lightweight count/set of mapped ephemeral/tmpfs inodes on `Mm` so `Mm::visit_mapped_inos` skips non-tmpfs VMAs in O(1). | Eliminates **`24%`** of BKL time during multi-process scrolling (`1.16%` total CPU across 4.4 cores -> `~0%`) and cuts startup BKL contention. | Unbiased `perf` (`vs_scroll.perf.data` / `vs_startup.perf.data`) confirms `dead_store_inodes` drops near `0%`; `appine-kernel` tmpfs eviction unit tests + Firefox/Chromium ABBA parity. |
| **Wave 3** | **P2** *(conditional)* | **Post-Wave 1–2 re-profile & Android device validation**: re-run unbiased `perf` on settled/early `vs-bench` to measure residual `sync_written` / V8 `ic ivau` and `pid_status` cost, then validate end-to-end on physical Android (`DisplayActivity`, memory-limit headroom). | Confirms whether any V8-JIT-specific optimization is still justified and verifies real-device RAM headroom. | Unbiased `perf` + physical Android `VmRSS` / `DisplayActivity` smoke check. |
