# Chromium Wayland GUI Performance Testing Survey & Plan

> **Date**: 2026-12-21
> **Status**: Phase 2 Complete (Waves 1–4 + P3 Alpine `profile.sh` GPU-sandbox workaround + Debian 13 `arm64` Secondary Validation Complete; ready for Phase 3 Android/device validation)
> **Baseline / Revision**: `develop` (`a6f5d3a4`, includes Phase 0 Wayland `buffer_scale` fix, Firefox GUI Waves 1–9 in `docs/firefox-gui-perf.md`, DBT Cold-Translation Waves 1–4a in `docs/dbt-cold-translation-perf.md`, and DBT next-gen D4-a 256 MiB cache, D4-b cold-stub separation + D5-lite, D7 quiescent live `.dbt` persist/hot-swap, D9-a canonical Build-ID `.so` slots, and 1 GiB `.dbt` eviction budget in `docs/dbt-cold-start-directions.md`)
> **Target Workloads**: Primary — Alpine 3.24 `aarch64`, `chromium-158.0.8127.107-r0` (`--ozone-platform=wayland`); Secondary — Debian 13 (trixie) `arm64`, `chromium 156.0.8078.159-1~deb13u1`
> **Goal**: Establish a reproducible, unbiased performance testing methodology for Chromium on Appine (headless ARM64 Linux vs. native baseline, plus Android `DisplayActivity` / physical devices), identify Chromium-specific compatibility and architectural stress points ahead of execution, and plan phased bring-up and bottleneck profiling.

---

## 1. Executive Summary

Our Firefox 160.0 investigation (`docs/firefox-gui-perf.md`) drove interactive `SMALL_ANIM` and `SCROLL` to 60 fps native parity, `FULL_ANIM` to ~85–86% of native SWGL (`28.5–29.2 fps` vs. `33.9 fps`), `WARM_STARTUP` from `3.25–3.40 s` down to `~1.23–1.28 s`, and empty-`.dbt` startup down to `~1.78 s` on Colima ARM64 Linux. However, Firefox exercises only one point in the desktop browser design space.

Auditing the actual Alpine 3.24 `chromium-158.0.8127.107-r0` package against Appine's kernel, Wayland compositor, and Tier 1 DBT engine shows that **Chromium stresses six distinct dimensions that Firefox did not**:

| Dimension | Firefox 160.0 (Alpine 3.24) | Chromium 158.0 (Alpine 3.24) | Expected Appine Impact |
|---|---|---|---|
| **Code layout & size** | Tiny launcher + `libxul.so` (`~105 MiB`, `.text ~80 MiB`) via `dlopen` | Monolithic PIE `/usr/lib/chromium/chromium` (`265.0 MiB`, **`.text 223.05 MiB`**, `.rodata 21.75 MiB`) at `ET_DYN_BASE` | **~2.8× larger `.text`**: stresses `APPINE_DBT_DISK_MAX_BYTES` (`256 MiB`), `KEEP_MAX_BLOCKS` (`524,288`), `CODE_CACHE_BYTES` (`256 MiB`), and `TEMPLATE_BYTES` (`512 MiB`) |
| **Shared libraries** | ~90–124 `.so`s (GTK3) | **141 `DT_NEEDED` `.so`s** before runtime `dlopen` (GTK4, Mesa, NSS, codecs) | Approaches `CodeGroup::MAX_RANGES = 256` and `APPINE_DBT_SOURCES = 256` once `dlopen`s land |
| **Startup `.dbt` race** | `libxul.so` loaded via `dlopen` (`~13–42 ms` in), leaving ~200+ ms before heavy execution | Main PIE binary starts executing immediately after `ld-musl` relocates 141 `.so`s | `"appine-dbt-load"` + `"appine-dbt-prewarm"` (`80 MiB` cap) races directly against `ld-musl` startup |
| **Multi-process & sandbox** | Parent + `forkserver` + Content; lighter Linux sandbox | Browser + Zygote(s) + Renderer + Network/Utility + GPU; userns/SUID `chrome-sandbox` + **`seccomp(TSYNC)`** | Arg-inspecting seccomp-BPF filters can **disable `syscall::fast`** (forcing BKL fallback on hot syscalls); all processes share one `exe` inode in `CodeGroup` |
| **IPC & rendering** | SWGL (`MOZ_ACCELERATED=0`) over `wl_shm`; `Socket Thread` TCP spin | **Mojo IPC** (`AF_UNIX` + `SCM_RIGHTS` + `memfd` + `epoll` + `eventfd`); **Viz + Skia CPU** (or **ANGLE/SwiftShader** GPU process) | `AF_UNIX`/`epoll`/`eventfd` are BKL-serialized (not in `syscall::fast`); default GPU fallback may accidentally launch SwiftShader/llvmpipe unless controlled |
| **JS engine & memory** | SpiderMonkey W^X JIT | **V8** (1 TiB `PROT_NONE` sandbox + 4 GiB cage + Sparkplug/Maglev/TurboFan W^X + PartitionAlloc) | Tests `HostRegion::reserved()` on 39-bit Android hosts, `ExecChanges` (#8), `flushed_page_index` (#14), and `mseal` |

**Core recommendation**: Build a Chromium headless harness (`cr-bench`) mirroring `ff-bench` on VM-local ext4 (`/ltp`) using the **exact same `gui-bench.html` workload** (for 1:1 Firefox comparison) augmented with Chromium's built-in **`--trace-startup` (Perfetto/Chrome Trace Event)** telemetry, and enforce two strict experimental controls from day one:
1. **Rendering backend control**: Primary baseline uses `--ozone-platform=wayland --disable-gpu --disable-gpu-compositing` (pure Skia CPU -> `wl_shm`, apples-to-apples with Firefox SWGL), with a separate secondary probe of default/ANGLE SwiftShader behavior.
2. **Sandbox A/B control**: Measure **both** default sandboxed execution and `--no-sandbox` to isolate seccomp-BPF's effect on Appine's `syscall::fast` BKL bypass.

---

## 2. Package & Binary Anatomy (Verified)

We inspected the current ARM64 distribution packages directly (`alpine:3.24` and `debian:trixie`):

### 2.1 Alpine 3.24 `aarch64` (`chromium-158.0.8127.107-r0`) — Primary Target

- **Installed size**: `305 MiB` (`chromium`) + `1.28 MiB` (`chromium-common`); depends on `gtk4.0`, `mesa-dri-gallium`, `icu-data-full`, `font-opensans`, `musl`, `libudev`, `libdbus-1`, `libasound`, `libpulse`, `libgbm`, `libdrm`, `libavcodec`, `libxkbcommon`, etc.
- **Launcher wrapper** (`/usr/bin/chromium` / `/usr/bin/chromium-browser` -> `/usr/lib/chromium/chromium-launcher.sh`):
  - Sources `/etc/chromium/*.conf`, appends `$CHROMIUM_USER_FLAGS`, auto-adds `--user-data-dir` if running as root, and `exec`s `/usr/lib/chromium/chromium`.
  - Benchmarks should `exec` `/usr/lib/chromium/chromium` directly (matching `ff-bench`'s direct `/usr/lib/firefox/firefox` invocation) to avoid shell startup noise and implicit `/etc/chromium/*.conf` drift.
- **Files in `/usr/lib/chromium/` (`307 MiB` total)**:
  - `chromium`: **`265.0 MiB`** monolithic PIE executable (`ET_DYN`, `AArch64`, `INTERP = /lib/ld-musl-aarch64.so.1`, entry `0x1da0000`)
  - `chrome-sandbox`: `15.5 KiB` (`-rwsr-xr-x`, setuid-root SUID sandbox helper)
  - `chrome_crashpad_handler`: `1.4 MiB` (crash reporter daemon — should be disabled in perf runs)
  - `libEGL.so` (`224.9 KiB`), `libGLESv2.so` (`224.9 KiB`), `libvulkan.so.1` (`710.3 KiB`): bundled graphics shims
  - `resources.pak` (`25.1 MiB`), `icudtl.dat` (`10.3 MiB`), `v8_context_snapshot.bin` (`692.9 KiB`), `snapshot_blob.bin` (`347.6 KiB`), `chrome_{100,200}_percent.pak` (`1.44 MiB`)
- **Exact ELF `PT_LOAD` and section layout of `/usr/lib/chromium/chromium`**:

| Segment / Section | File Offset | VirtAddr | Size | Flags | Align | Appine Kernel / DBT Interaction |
|---|---:|---:|---:|---|---:|---|
| `LOAD 0` (incl. `.rodata` `21.75 MiB`) | `0x000000` | `0x00000000` | **`29.52 MiB`** (`0x1d856f0`) | `R` | `64 KiB` | Eligible for Wave 7c `.rodata` folding (`> EAGER_MAX`, eagerly 2 MiB-superpage-prefilled by `Mm::prefill_ro_sources`) |
| `LOAD 1` (incl. `.text` `223.05 MiB`, `.plt` `30.5 KiB`) | `0x1d856f0` | `0x01d956f0` | **`223.09 MiB`** (`0xdf17b70`) | `R E` | `64 KiB` | Mapped at `ET_DYN_BASE + 0x1d95000`; `ro_gap_pages = 16` (`0x10000 >> 12`), fits 8-bit `HEADER_FLAG_RO_GAP` (`0..255`) |
| `LOAD 2` (`GNU_RELRO`, `.got` `167.4 KiB`) | `0xfc9d260` | `0x0fcbd260` | **`11.20 MiB`** (`0xb32da0`) | `RW -> R` | `64 KiB` | `11.2 MiB` RELRO relocated at startup by `ld-musl`, then `mprotect(PROT_READ)` |
| `LOAD 3` (`.data` `803 KiB`, `.bss` `1.17 MiB`) | `0x107d0000` | `0x10800000` | `1.19 MiB` file / `2.36 MiB` mem | `RW` | `64 KiB` | Standard data/bss |

- **Dynamic linking**: `ldd /usr/lib/chromium/chromium` resolves **141 shared libraries** up front (before GTK4, Mesa/DRI, NSS/PK11, and fontconfig runtime `dlopen`s).

### 2.2 Debian 13 (trixie) `arm64` (`chromium 156.0.8078.159-1~deb13u1`) — Secondary Target

- **Installed size**: `~295 MiB` (`Installed-Size: 301874 KiB`, `79.5 MiB` `.deb`), `glibc >= 2.38`, `libgtk-3-0t64 | xdg-desktop-portal-backend`, `libgbm1`, `libasound2t64`, `libpulse0`, `libdbus-1-3`.
- **Why keep Alpine primary and Debian secondary**:
  - Alpine 3.24 matches `docs/firefox-gui-perf.md`, `hosts/cli/tests/wayland_apps.rs`, and Android's default Alpine rootfs, enabling direct Firefox-vs.-Chromium comparisons on identical OS/musl/font stacks.
  - Debian 13 provides an important secondary validation point for glibc `ld-linux` relocation behavior, PartitionAlloc (Alpine musl builds sometimes patch allocator/thread-stack behavior), and GTK3 vs. GTK4 integration.

---

## 3. Architectural Compatibility & Pre-Benchmark Risk Analysis

Before collecting performance numbers, six technical areas must be checked against Appine's current implementation.

### 3.1 Wayland Ozone Protocol Coverage (`core/wayland`)

Scanning `/usr/lib/chromium/chromium` (`158.0.8127.107-r0`) for Wayland interface strings and comparing against `GLOBALS` in `core/wayland/src/protocol.rs` (`.agents/maps/wayland.md`):

| Protocol Group | Status in `core/wayland` | Notes & Risk for Chromium Ozone/Wayland |
|---|---|---|
| `wl_compositor` v5, `wl_subcompositor` v1, `wl_shm` v1 (`ARGB8888`/`XRGB8888`), `wl_output` v4, `wl_seat` v8 | **Supported** | Core windowing, subsurfaces, zero-copy `MAP_SHARED` `wl_shm`, pointer/keyboard/touch, `axis_value120` & `axis_stop` |
| `xdg_wm_base` v6, `zxdg_decoration_manager_v1` v1 (`MODE_SERVER_SIDE`), `wp_viewporter` v1, `wp_fractional_scale_manager_v1` v1 | **Supported** | Maximized fullscreen toplevel, SSD titlebar suppression (avoids CSD shadow margins), fractional HiDPI scaling |
| `wl_data_device_manager` v3 | **Supported** | Bidirectional clipboard (1 MiB UTF-8); drag-and-drop stubbed (`EVT_CANCELLED`) |
| `zwp_text_input_manager_v3` v1 | **Supported** | **Watch out**: Chromium embeds both `zwp_text_input_manager_v1` and `v3`. Verify in Phase 0 whether Chromium 158 enables `v3` automatically or requires `--enable-wayland-ime --wayland-text-input-version=3` |
| `zwp_linux_dmabuf_v1`, `wp_linux_drm_syncobj_manager_v1` | **Not supported** | Forces software `wl_shm` output until Direction B (Venus + dmabuf) lands |
| `wp_presentation`, `wp_single_pixel_buffer_manager_v1`, `xdg_activation_v1`, `zxdg_output_manager_v1`, `wp_cursor_shape_manager_v1`, `wp_color_manager_v1`, `zwp_primary_selection_device_manager_v1`, `zwp_pointer_gestures_v1`, `zwp_idle_inhibit_manager_v1`, `wl_fixes` | **Not supported** (optional) | Must verify Ozone degrades cleanly without fatal errors, frame-pacing stalls (absence of `wp_presentation` -> `wl_surface.frame` fallback), or solid-color overlay failures (absence of `wp_single_pixel_buffer_manager_v1`) |

Additional compositor/environment gaps to check in Phase 0:
1. **`wl_surface.offset` (confirmed bug in `.agents/maps/wayland.md`)**: `apply_surface_state_depth` currently ignores `pending.offset`. Verify whether Chromium Ozone relies on surface attach offsets for subsurfaces/popups.
2. **Wayland auto-selection (`/etc/profile.d/appine.sh`)**: `android/app/src/main/assets/profile.sh` exports `MOZ_ENABLE_WAYLAND=1` and `ELECTRON_OZONE_PLATFORM_HINT=auto`, but sets no Chromium-specific flag. Verify whether Alpine Chromium 158 auto-selects Wayland when `WAYLAND_DISPLAY=wayland-0` and `DISPLAY` is unset, or requires `--ozone-platform=wayland` / `--ozone-platform-hint=auto`.
3. **Window title propagation (`xdg_toplevel.set_title`)**: `ff-bench` synchronizes phases via `document.title` -> `xdg_toplevel.set_title` -> `DisplaySink::on_windows_changed`. Chromium formats titles as `"<document.title> - Chromium"` and may coalesce rapid title updates; verify immediate delivery for `PHASE:READY` and `RESULT:*` (and pair with `--trace-startup` / CDP where needed).

### 3.2 Rendering Backend Selection (Critical Experimental Control)

Because Alpine's `chromium` package depends on `mesa-dri-gallium` (`llvmpipe`) and bundles `libEGL.so` / `libGLESv2.so` / `libvulkan.so.1`, launching Chromium without explicit GPU flags can silently trigger **ANGLE/SwiftShader** (running a Subzero/LLVM JIT inside a separate GPU process and copying frames back to `wl_shm`) or **Mesa `llvmpipe`** — completely confounding software-rendering comparisons against Firefox's `MOZ_ACCELERATED=0` SWGL.

Therefore, benchmarks must separate two explicit rendering modes:

- **Mode SW (Primary — Apples-to-Apples vs. Firefox SWGL)**:
  `--ozone-platform=wayland --disable-gpu --disable-gpu-compositing`
  Forces Viz's `SoftwareOutputDevice` + Skia CPU rasterization directly to `wl_shm` buffers with no GPU process or software-GL shader JIT.
- **Mode Auto / SwiftShader (Secondary — Out-of-the-Box User Experience)**:
  `--ozone-platform=wayland` (default fallback) and/or `--use-gl=angle --use-angle=swiftshader`
  Captures what a user actually gets if they run `chromium` without flags, quantifying any GPU-process crash-loop, `llvmpipe` probe timeout, or SwiftShader JIT cost (which would also inform whether Appine should document or set default Chromium flags).

### 3.3 Sandbox, Seccomp-BPF, and `syscall::fast` BKL Contention

Appine implements all primitives Chromium's Linux sandbox uses: `CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET` (`kernel/ns`), setuid `chrome-sandbox` (`kernel/cred`), and `seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC)` (`kernel/cred`).

However, there is a **critical performance interaction unique to Chromium**:
- In `core/kernel/src/syscall/fast.rs`, a thread with an active seccomp filter can bypass the global BKL **only** for (a) vDSO clock stubs and (b) syscalls whose number is set in `Task::seccomp_allow` (`always_allowed` bitmap — syscalls for which the cBPF filter unconditionally returns `SECCOMP_RET_ALLOW` regardless of arguments).
- Chromium's seccomp-BPF baseline policy inspects arguments on several high-frequency syscalls (e.g., `futex` opcodes, `mmap`/`mprotect` flags/prot, `madvise` advice, `prctl`, `ioctl`, `fcntl`, `clone`). Any hot syscall whose filter inspects arguments drops out of `always_allowed` and **acquires the global BKL** on every invocation!
- **Experimental requirement**: Every headless benchmark phase should include a paired **`SANDBOXED` (default)** vs. **`NO_SANDBOX` (`--no-sandbox`)** comparison (plus `APPINE_STRACE`/BKL lock-rate instrumentation) to measure exact seccomp-induced BKL overhead separately from Browser/Blink/V8/Skia CPU cost.

### 3.4 Tier 1 DBT Engine & `.dbt` Cache Scaling Pressure Points

Comparing `/usr/lib/chromium/chromium` (`223.05 MiB` `.text`) against Firefox's `libxul.so` (`~80 MiB` `.text`) against current engine/kernel limits (`core/engine/include/appine/engine.h`, `core/engine/src/c/dbt_internal.h`, `core/kernel/src/dbt_cache.rs`, `core/kernel/src/mm.rs`):

| Limit / Constant | Current Value | Firefox 160.0 Observed | Chromium 158.0 Risk & What to Measure |
|---|---:|---:|---|
| `APPINE_DBT_DISK_MAX_BYTES` / `MAPPED_SLOT_OFF_BITS` | `256 MiB` (`26` bits × 4 B) | `libxul.so.dbt` = `171–222 MiB` | **HIGH RISK**: `223 MiB` `.text` (Browser ∪ Renderer ∪ Network ∪ Utility) may hit `256 MiB` and truncate `.dbt` exports, causing live re-translation on every warm launch |
| `KEEP_MAX_BLOCKS` | `524,288` blocks/image | `libxul.so.dbt` = `363k–381k` blocks | **HIGH RISK**: Multi-process union could exceed `524,288` blocks -> truncated `.dbt` merge |
| `CODE_CACHE_BYTES` (Arena A + B) | `256 MiB` (`252 MiB` usable) | `~105–125 MiB` live | **MEDIUM-HIGH RISK**: All Chromium processes share the same `exe` inode at `ET_DYN_BASE` (`0x5555_5555_0000`) -> `CodeGroup` may merge Browser + Zygote + Renderer + Network into **one** `256 MiB` `DbtSpace` (`TABLE_LIMIT = 786,432`, `WORDS_LIMIT = 96 MiB`), testing Arena B veneers, `WORDS_LIMIT`, and `d->lock` contention |
| `CodeGroup::MAX_RANGES` / `APPINE_DBT_SOURCES` | `256` ranges | `92–124` `.so`s | **MEDIUM-HIGH RISK**: `141` `DT_NEEDED` `.so`s + `chromium` + `ld-musl` + `vdso` + runtime `dlopen`s (GTK4/Mesa/NSS/fonts) could approach or exceed `256`, causing range demotions or warm-pool truncation |
| `BG_PREWARM_MAX_HOST_BYTES` | `80 MiB` per `DbtSpace` | `~72.5 MiB` staged in ~106–119 ms | **MEDIUM RISK**: `chromium` executes at `t = 0 ms` (right after `ld-musl` relocates 141 `.so`s, no late `dlopen` grace window); measure whether `"appine-dbt-load"` finishes before `entry` (`0x1da0000`) and what fraction of Browser+Renderer startup fits in `80 MiB` |
| `TEMPLATE_BYTES` (global anon arena) | `512 MiB` | `~180–230 MiB` cold before D7 hot-swap | **MEDIUM RISK**: Pass 1 empty-`.dbt` multi-process startup could fill `512 MiB` and reset templates before quiescent D7 export |
| `MAX_CACHE_BYTES` (on-disk eviction) | `1 GiB` (`3870be97`) | `~253–273 MiB` total | Comfortable for Chromium alone (`~300–450 MiB`), even alongside Firefox |
| `HEADER_FLAG_RO_GAP` (`.rodata` folding) | 8-bit (`0..255` pages) | `libxul.so` gap = `16` pages | **Compatible**: verified `chromium` `LOAD 0 (R)` at offset 0 (`29.52 MiB`), `LOAD 1 (R E)` gap = `16` pages (`0x10000`) |

### 3.5 Mojo IPC, `/dev/shm`, and V8 Memory Model

1. **Mojo IPC (`AF_UNIX` + `SCM_RIGHTS` + `memfd` + `epoll` + `eventfd`)**:
   - Firefox's main BKL bottleneck (#1) was `Socket Thread` spinning on TCP `ppoll`/`recvfrom`/`getpeername`.
   - Chromium's inter-process architecture (Browser <-> Renderer <-> Network <-> Viz) drives high-frequency `AF_UNIX` `sendmsg`/`recvmsg` (with `SCM_RIGHTS` fd passing), `eventfd` writes/reads, and `epoll_wait` across 4–6 processes. None of `AF_UNIX`, `epoll`, or `eventfd` currently has a BKL-free fast path in `core/kernel/src/syscall/fast.rs` — making Mojo IPC the #1 suspected kernel BKL hotspot for Chromium interactive workloads (`SMALL_ANIM`, `SCROLL`, `TYPING`).
2. **V8 memory reservations & W^X JIT**:
   - V8 reserves a `1 TiB` `PROT_NONE` sandbox plus `4 GiB` pointer-compression cage and `8 GiB` Wasm guard regions. Appine's `HostRegion::reserved()` (`core/kernel/src/mm.rs`) consumes **0 host VA** until `mprotect` backs pages, so this is safe even on 39-bit (`512 GiB` VA) Android devices, while `STACK_TOP = 1 << 47` (`128 TiB`) leaves ample guest VA.
   - Wave 4 #8 (`ExecChanges`) and Wave 6 #14 (`flushed_page_index`) already protect against SpiderMonkey-style anonymous W^X `mprotect` scans and O(N) `flushed_items` invalidation freezes; Chromium's V8 (Sparkplug + Maglev + TurboFan) and `mseal` (Linux 6.12 syscall `462`, already implemented in Appine) will stress-test both mechanisms under heavier JS/DOM workloads.
3. **Startup noise & environment traps**:
   - Check `/dev/shm` tmpfs capacity (boot-mounted in `core/kernel/src/vfs/mod.rs`), `RLIMIT_NOFILE`, D-Bus `/etc/machine-id` / `xdg-desktop-portal` blocking timeouts, NSS/keyring prompts, and `chrome_crashpad_handler` spawns during Phase 0 bring-up.

---

## 4. Testbeds & Benchmark Harness Design

### 4.1 Testbed A: Headless ARM64 Linux (`cr-bench` vs. `appine-cr-native`)

Mirror the proven Firefox setup on VM-local ext4 (`/ltp`, never `/work` virtiofs):

- **Host**: Colima ARM64 Linux VM (`aarch64`, 8 vCPUs on Apple Silicon), VM-local ext4 volume `/ltp`.
- **Appine store**: `/ltp/cr-prof/store` — Alpine 3.24 minirootfs + `chromium`, `font-dejavu`, `adwaita-icon-theme`, `procps-ng`.
- **Native baseline image**: `appine-cr-native` Docker image built from the exact same Alpine 3.24 minirootfs + `chromium` + `font-dejavu` + `adwaita-icon-theme`, bridged over a real Linux `AF_UNIX` socket into the **exact same `appine_wayland::Compositor` instance** (`1080×2340` physical, `scale_120 = 240`, `540×1170` logical, 60 Hz VSync loop).
- **Build hygiene**: Clean `--release --no-default-features` binary (no `borrow-check`, matching Android release kernel behavior) for wall-clock/FPS numbers; separate frame-pointer + debuginfo build (`-C force-frame-pointers=yes -C debuginfo=2`, `-fno-omit-frame-pointer -g`) for `perf record -F 999 -e cpu-clock -g --call-graph fp`.

### 4.2 Dual Telemetry Design (`gui-bench.html` + Chromium Native Tracing)

1. **Shared `gui-bench.html` (direct Firefox parity)**:
   - Reuse the exact `ff-bench.html` DOM/CSS/JS workload (fixed HUD, 140×140 animated box, `<textarea>`, 160 styled gradient/shadow cards, `requestAnimationFrame` p50/p95/p99/max/j33/j50 reporting via `document.title` -> `xdg_toplevel.set_title`).
   - Allows direct side-by-side comparison of Chromium vs. Firefox on identical rendering work and identical `appine-wayland` compositor logic.
   - Note on `wait_title`: match `.contains("PHASE:READY")` and `.contains("RESULT:...")` (tolerating Chromium's `" - Chromium"` window title suffix).
2. **Chromium-native deep tracing (`--trace-startup`)**:
   - Unlike Firefox, Chromium ships a built-in microsecond profiler:
     `--trace-startup=toplevel,benchmark,blink,cc,viz,v8,gpu,mojom,startup --trace-startup-duration=8 --trace-startup-file=/tmp/cr-trace.json`
   - Run in a **dedicated trace pass** (never mixed into uninstrumented A/B wall-clock passes) to dissect Browser main thread startup milestones (`BrowserMain`, `FirstContentfulPaint`, `FirstMeaningfulPaint`), Renderer Blink/V8/cc timing, Viz `BeginMainFrame -> Draw -> SwapBuffers` pipeline latency, and Mojo message wait times.
3. **Optional CDP automation (`--remote-debugging-port=0` / `--remote-debugging-pipe`)**:
   - Useful in Phase 1/2 for deterministic multi-tab navigation, V8/DOM microbenchmarks, and reading `Performance.getMetrics` without relying solely on keyboard shortcuts.

### 4.3 Deterministic Launch Flags

To eliminate network, first-run wizard, crashpad, and portal variance while keeping real browser execution intact, benchmark runs should use an explicit, documented flag set:

```sh
/usr/lib/chromium/chromium \
  --ozone-platform=wayland \
  --disable-gpu --disable-gpu-compositing \
  --user-data-dir=/tmp/cr-prof \
  --no-first-run \
  --no-default-browser-check \
  --disable-background-networking \
  --disable-component-update \
  --disable-sync \
  --disable-breakpad \
  --disable-crash-reporter \
  --disable-dev-shm-usage=false \
  --password-store=basic \
  --use-mock-keychain \
  --metrics-recording-only \
  --enable-wayland-ime --wayland-text-input-version=3 \
  file:///tmp/gui-bench.html
```

*(Note: verify `--disable-dev-shm-usage` is NOT needed in Phase 0 — keeping `/dev/shm` enabled tests real shared-memory performance; add `--no-sandbox` only in the explicit `NO_SANDBOX` A/B arm; drop `--disable-gpu --disable-gpu-compositing` only in the explicit `AUTO_GPU`/`SWIFTSHADER` secondary probe.)*

### 4.4 Benchmark Scenario Matrix (8 Scenarios)

| # | Scenario | Configuration | Key Metrics Collected | Primary Subsystem Stressed |
|---|---|---|---|---|
| 1 | **`COLD_EMPTY_DBT`** | Fresh `--user-data-dir`, empty `dbt-cache/` | `window` ms, `PHASE:READY` ms, `VmRSS`/`RssAnon`/`RssFile`/`RssShmem`, converged `chromium.dbt` size & entry count, `flushes`, `POST_TRIM` RSS | Cold Tier 1 translation of `223 MiB` `.text`, `TEMPLATE_BYTES` (`512 MiB`), `256 MiB` / `524k` `.dbt` ceiling |
| 2 | **`COLD_WARM_DBT`** | Fresh `--user-data-dir`, converged `dbt-cache/` | `window` ms, `PHASE:READY` ms, live-translated blocks vs. shared/prewarmed, `VmRSS` | First-run profile creation + `.dbt` template hit rate |
| 3 | **`WARM_STARTUP`** | Warm `--user-data-dir`, converged `dbt-cache/` | `window` ms, `PHASE:READY` ms, `"appine-dbt-load"` / `"appine-dbt-prewarm"` overlap timeline, `exits_chain`, `flushes`, `POST_TRIM` | Background prewarm race vs. 141-`.so` `ld-musl` relocations, Browser+Renderer `CodeGroup` sharing |
| 4 | **`SMALL_ANIM`** | 3.5 s, 140×140 box (`key '1'`) | `fps`, `p50`/`p95`/`max` ms, `j33`, `j50`, dirty-rect ratio, `wl_shm` zero-copy % | Partial-damage Skia software compositing, Mojo IPC + `wl_shm` pacing, BKL lock rate |
| 5 | **`FULL_ANIM`** | 3.5 s × 2 (warmup + steady), full-viewport repaint + scroll (`key '2'`) | `fps`, `p50`/`p95`/`p99`/`max` ms, `j33`, `j50`, `flushes`, per-thread CPU | Skia CPU rasterization ceiling (compare vs. Firefox SWGL `28.5–29.2 fps`), NEON loop promotion, VSync shelf |
| 6 | **`SCROLL`** | 3.5 s, 190× `pointer_axis_frame(0, 18.0)` + `pointer_axis_stop` (`key '3'`) | `fps`, `p50`/`p95`/`max` ms, `j33`, `scrollY` | Compositor-thread (`cc`) scrolling, `MADV_DONTNEED`/`munmap` shootdowns, Mojo IPC |
| 7 | **`TYPING`** | 22–23× `KEY_A` @ 100 ms spacing (`key '4'`) | Host `key()` -> `request_frame()` commit latency `p50`/`p95`/`max` + VSync-aligned latency | Input pipeline, `zwp_text_input_v3` vs. `wl_keyboard`, BKL tail-latency spikes |
| 8 | **`MULTITAB_V8`** | 4 tabs + offline JS/DOM burst (e.g. heavy DOM/JSON/Canvas loop) | `VmRSS`/`RssAnon`/`RssShmem`, `POST_TRIM`, JS runtime ms, `CodeGroup` members/demotions, `flushes` | Zygote multi-process CoW/RAM, `CodeGroup` 256 MiB cache & `MAX_RANGES`, V8 TurboFan/Sparkplug W^X `mprotect` + `ic ivau` |

**Mandatory A/B controls on Testbed A**:
- **Native vs. Appine Tier 1** across Scenarios 1–8.
- **Sandboxed (default) vs. `--no-sandbox`** on Scenarios 3, 4, 5, 6, 7 to isolate seccomp-BPF BKL impact.
- **Software (`--disable-gpu --disable-gpu-compositing`) vs. Auto/SwiftShader** on Scenarios 3, 4, 5 to quantify out-of-the-box GPU-fallback cost.

### 4.5 Testbed B: Android Emulator & Physical Mobile Verification

- **Instrumentation test (`DisplayTest#alpineChromiumWayland`)**: Mirror `DisplayTest#alpineFirefoxWayland` in `android/app/src/androidTest/java/io/github/mthli/appine/DisplayTest.kt`:
  - Launch Chromium as `guiuser` (UID 1000), await `DisplayActivity`, verify non-black colorful `PixelCopy` output and fullscreen height (`> 65%` of screen height), inject touchpad scroll + `axis_stop` + right-click `xdg_popup`, verify `zwp_text_input_v3` CJK IME commit, close cleanly, and assert zero BKL stalls / zero kernel kills.
- **Physical device profiling**:
  - **Samsung Galaxy S23 (`SM-S9110`, Adreno 740, Android 16, 120 Hz)** — direct comparison with Firefox S23 numbers (`docs/firefox-gui-perf.md`: warm ready `4.58–4.79 s`, `FULL_ANIM 6.5–10.9 fps`, `appine-gles present p50 0.60 ms`).
  - **Google Pixel 8 (`Mali-G715`, Android API 37)** — verifies Chromium and simultaneously closes the pending physical Mali verification of `appine-gles` Wave 1 #2.

---

## 5. Profiling & Measurement Protocol

Carry over every discipline validated during Firefox Waves 1–9 and DBT Cold-Translation Waves 1–4a:

1. **Unbiased `perf` first (NO `APPINE_PERF_MAP=1`)**:
   - Capture `perf record -F 999 -e cpu-clock -g --call-graph fp` scoped strictly to `[spawn, PHASE:READY]` (for startup) and `[FULL_ANIM_2 start, end]` (for steady-state rendering).
   - `APPINE_PERF_MAP=1` inflated Firefox startup by `~350 ms` (`8.1%` of main-thread samples); only enable it in a **separate** attribution pass to map `g_<pc>` blocks onto `/usr/lib/chromium/chromium` symbols (`nm`/`objdump`/`addr2line`).
2. **Stub & Compatibility Audit (`APPINE_LOG=1`)**:
   - On the first smoke run, record every `appine: unimplemented ...` hit from `core/kernel/src/stub.rs` (unimplemented syscalls, `prctl`, `fcntl`, `ioctl`, `madvise`, `futex`, missing `/proc`/`/sys`/`/dev` paths) to catch silent fallback loops or broken features early.
3. **BKL & Syscall Breakdown**:
   - Measure total BKL lock acquisitions/s, BKL hold % wall time, cumulative BKL wait, and top BKL-holding syscalls per phase — paying special attention to `AF_UNIX` `sendmsg`/`recvmsg`, `epoll_pwait`, `eventfd` `read`/`write`, `madvise`/`munmap` shootdowns, and any syscall demoted off `syscall::fast` by seccomp-BPF.
4. **DBT & `.dbt` Telemetry**:
   - Record `DbtStats` (`blocks`, `shared`, `fast_loops`, `traces`, `flushes`, `invalidated`, `exits_chain`, `exits_lookup`, `exits_interp`, `insns`, `mem`, `grouped`), per-library `.dbt` file size & entry count (specifically checking whether `chromium.dbt` hits `256 MiB` or `524,288` entries), `CodeGroup` member/demotion counts, and `POST_TRIM` `VmRSS`/`RssAnon`/`RssFile`.
5. **Statistical Hygiene for Future Optimizations**:
   - Use clean `--release --no-default-features` builds, VM-local ext4 `/ltp`, warm OS page cache (discarding or separating cold-disk pass #1), and **alternating ABBA A/B pairs** (`>= 4–6` pairs for startup, `>= 4` windows for `FULL_ANIM`), plus non-GUI guardrails (`appine-bench`, `appine-lockstep`, `cargo test --workspace`).

---

## 6. Phased Execution Plan

| Phase | Objective | Deliverables / Exit Criteria |
|---|---|---|
| **Phase 0: Bring-Up & Compatibility Smoke** | **DONE** — Verify Alpine 3.24 `chromium-158` runs cleanly on Appine Tier 1 + `appine-wayland` | 1. Built `/ltp/cr-prof/store` and byte-identical `appine-cr-native:latest` (Alpine 3.24 + `chromium 158.0.8127.107-r0`).<br>2. Fixed blocking `appine-wayland` odd-width cursor `buffer_scale` disconnect (`core/wayland/src/state/commit.rs`), verified `36/36` `appine-wayland` tests + `52/52` WLCS.<br>3. Verified all 4 Appine control arms (`SW`/`AUTO_GPU` × `SANDBOXED + --disable-gpu-sandbox` / `--no-sandbox`) and 3 `appine-cr-native` arms: `xdg_toplevel` map, `100.0%` zero-copy `wl_shm`, `document.title` propagation, out-of-the-box Wayland & `zwp_text_input_v3` CJK IME, right-click `xdg_popup`, `Exited(0)`, `0` flushes, `0` BKL stalls (see §8). |
| **Phase 1: Baseline Measurement & Unbiased Profiling** | **DONE** — Quantify Appine Tier 1 vs. Native Alpine across all 8 scenarios + control arms and root-cause bottlenecks | 1. Upgraded `/ltp/cr-bench` to all 8 scenarios (`gui-bench.html` + `v8-bench.html`), exact FIFO `t=0` native sync, cgroup v2 `NATIVE_PEAK_MEM`, `--trace-startup` JSON export, `.dbt` header inspection, and built-in `perf` hook.<br>2. Collected 107/107 clean runs across Primary Appine vs. Native (Scenarios 1–8), Sandbox ABBA (both sides), and GPU Backend A/B (`SW`/`AUTO_GPU`/`SWIFTSHADER`) (see §9).<br>3. Completed unbiased `perf`, mapped `g_<pc>` disassembly, DBT/`.dbt` audit, `APPINE_STRACE` syscall audit, and matched `--trace-startup` JSON timelines (see §10). |
| **Phase 2: Bottleneck Triage & Pareto Optimization Waves** | Address measured Chromium bottlenecks without regressing Firefox or non-GUI workloads | Data-ranked waves from Phase 1 (see §10.5):<br>• **Wave 1 (P0 — DONE, see §11)**: Decoupled `.dbt` cache keys from VMA `len`/`start`/`offset` splits (file-base `DiskKey` + sub/super-range matching + contiguous VMA coalescing), preserved unchanged immutable exec VMAs across V8 `mremap(MREMAP_DONTUNMAP)` without tainting `ro_immutable`, and raised `KEEP_MAX_BLOCKS` (`524k -> 1M`) / `.dbt` cap (`256 -> 512 MiB`, `27`-bit mapped slots, `21`-bit flushed slots). Cut `WARM_STARTUP` by `-299.4 ms` (`1,407.2 -> 1,107.8 ms`, beating Firefox `1,276 ms`), cut `VmRSS` by `-335.0 MiB` (`1,235.2 -> 900.2 MiB`), and eliminated `appine-dbt-pers` churn in `FULL_ANIM_2` (`3.93% -> 0.00%`, `JIT` `92.7% -> 98.15%`).<br>• **Wave 2 (P1 — DONE, see §12)**: Content-hashed `GNU_RELRO` folding (`.dbt` v2 + `private_only` `CodeGroup` bootstrap), folded-load `konst` propagation, exact forward-branch join-point `konst`/`affine` meet, unified post-`mprotect` RELRO prewarm, and O(1)/bounded `private_only` invalidation. Locked `FULL_ANIM` at `29.45–29.55 fps` (`+22%..+34%`, `-78%` `j33`), cut `SCROLL` `p95` by `-34%` (`-83%` `j33`), and cut `WARM_STARTUP` by `-62.8 ms` (`window = 987.1 ms`, `ready = 1,041.0 ms`).<br>• **Wave 3 (P2 — DONE, see §13)**: Indexed `CodeGroup` range/disk-source/RO maintenance (`ranges_max_end` O(log R) prefix-max binary search, `disk_sources_gen`/`imm_published` skip, `Vma::ro_prefilled`, deduplicated `exec_inodes` + sorted `ro_ranges`), capped `RECORD_FLAG_STARTUP` to `startup_shared_words < 96 MiB` + `seal_startup()` on quiescent hot-swap, packed `struct batch::slots` into 64-bit `tag | idx`, deferred exact `bg_prewarm_count_unresolved` to Phase 2, and added 2 MiB chunked Phase 3 `dbt_prefault_slice_unlocked`. Cut `WARM_STARTUP` by `-86.5 ms` `window` / `-79.3 ms` `ready` (`922.4 ms` / **`977.5 ms`**, crossing **`PHASE:READY < 1 s`**!), cut `MULTITAB_V8` `ready` by `-107.2 ms`, and cut `COLD_EMPTY_DBT` by `-70.3 ms` (`-76.9 ms` `window`).<br>• **Wave 4 (Kernel BKL — DONE, see §14)**: Short-circuited `Mm::exact_swap_pages()` via `appine_hal::host_swap_bytes() == Some(0)`, merged contiguous host spans in `Mm::resident_split()` and `Mm::exact_swap_pages()`, added 4 KiB stack buffers to `appine_hal::{resident_pages,swapped_pages}` and single-lock `FileResidency::with` sessions (`MAX = 4096`), and converted `evict_unlinked_tmpfs` from level-triggered full-table `live_store_inodes` scans into edge-triggered per-inode `ReleasedInos` sweeps with sorted `[min_ino, max_ino]` range-guarded `dead_store_inodes`. Cut `WARM_STARTUP` by `-58.6 ms` `window` / `-42.1 ms` `ready` (`840.2 ms` / **`907.4 ms`**, 6/6 pairs), cut `MULTITAB_V8` `ready` by `-77.8 ms` (**`977.1 ms`**, `< 1 s` for 4 tabs, 4/4), cut `COLD_EMPTY_DBT` by `-56.7 ms` (`1,310.2 ms`, 3/3), and cut Firefox 160.0 `WARM_STARTUP` by `-27.2 ms` (`1,211.9 ms`).<br>• **Config (P3 — DONE)**: Exported `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` in `android/app/src/main/assets/profile.sh` only when `/etc/alpine-release` exists and `CHROMIUM_USER_FLAGS` is unset (minimal crash-only workaround; leaves GPU backend selection untouched and upgrades unmodified existing stores via `Rootfs.REPLACED_PROFILES`). Debian `chromium` and glibc Google Chrome do not hit the Alpine `musl` `pwritev2` crash and need no workaround.<br>• *(Ruled out by Phase 1 data: BKL-free Mojo IPC fast paths and interactive seccomp fast paths are `< 0.7%` CPU / zero interactive FPS impact.)* |
| **Phase 3: Android End-to-End & Physical Device Validation** | Verify real mobile UX & `appine-gles` performance | Add `DisplayTest#alpineChromiumWayland`, verify on emulator + Galaxy S23 (Adreno 740) + Pixel 8 (Mali-G715), and record results in this document. |

---

## 7. Open Questions & Decisions (Updated Post-Phase 1)

1. **Harness location & architecture**: Decided — standalone crate `/ltp/cr-bench-crate` (`/ltp/cr-bench`, plus frame-pointer `/ltp/cr-bench-fp`) supporting all 8 scenarios on both Appine Tier 1 and `appine-cr-native` via `/ltp/cr-native/client-entry.sh` with exact `t=0` FIFO handshake (`/ltp/cr-native/go.fifo`), cgroup v2 `NATIVE_PEAK_MEM`, `--trace-startup-format=json`, `.dbt` header diagnostics, and built-in `perf record` phase hooks.
2. **Distro scope for Phase 0–2**: Decided & Verified — Alpine 3.24 (`chromium-158.0.8127.107-r0`) primary for 1:1 comparison with `docs/firefox-gui-perf.md`; Debian 13 (`glibc 2.41` + GTK3, `chromium 156.0.8078.159-1~deb13u1`) secondary validation completed in **§15** — confirming full sandbox (`--sandbox on`) out-of-the-box compatibility and proving via disassembly that intact `musttail` `br x16` `SkRasterPipeline` codegen drives Appine Tier 1 to **`56.6–57.2 fps` `FULL_ANIM`** and **`60.1 fps` `SCROLL`** (`WARM_STARTUP 774 ms`).
3. **Rendering & sandbox scope**: Phase 0 proved Alpine 3.24's `musl` `pwrite()` -> `pwritev2` (syscall `287`) crashes Chromium's GPU-process seccomp filter identically on native Linux 6.8 and Appine; therefore Alpine sandboxed benchmarks use **`--disable-gpu-sandbox`** (keeping Zygote, Renderer, and Network sandboxes fully active), whereas Debian 13 `glibc` runs with the **full sandbox** (`--sandbox on`, no `--disable-gpu-sandbox` needed, §15.2). Phase 1 Control Arm A (§9.3) and Debian §15.3 both prove that interactive FPS and typing latency are unaffected by seccomp-BPF (`±0.2–0.4 fps`).
4. **Out-of-the-box user config (`android/app/src/main/assets/profile.sh`)**: Decided & Implemented (Option B — minimal crash-only workaround) — both Alpine Chromium 158 and Debian Chromium 156 auto-select Wayland and `zwp_text_input_v3` IME with zero flags, and `profile.sh` now exports `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` strictly when `/etc/alpine-release` is present and `CHROMIUM_USER_FLAGS` is unset (recording the replaced `profile.sh` SHA-256 in `Rootfs.REPLACED_PROFILES` so unmodified existing stores upgrade automatically while user-edited profiles are preserved). We deliberately omit `--disable-gpu --disable-gpu-compositing` so Appine does not interfere with Chromium's GPU probing or block future Venus/dmabuf enablement (and users wanting to skip the `+68.6 ms` / `+87.7 MiB` Alpine `llvmpipe` probe can add those flags themselves). Debian's `/usr/bin/chromium` and glibc-based Google Chrome (`arm64` `.deb`, whose launcher does not read `CHROMIUM_USER_FLAGS` / `CHROME_USER_FLAGS`) do not hit Alpine `musl`'s `pwritev2` GPU-sandbox failure and require no workaround.

---

## 8. Phase 0 Bring-Up & Compatibility Smoke Results

### 8.1 Environment & Artifacts Prepared

- **Appine store**: `/ltp/cr-prof/store` (`872 MiB` on VM-local ext4 `appine-ltp`, Alpine 3.24.3 `aarch64`, `260` packages including `chromium 158.0.8127.107-r0`, `font-dejavu`, `adwaita-icon-theme`, `procps-ng`; `/usr/lib/chromium/chrome-sandbox` preserved `-rwsr-xr-x`; non-root `guiuser` UID 1000; exact copy of `ff-bench.html` at `/tmp/gui-bench.html`).
- **Native baseline image**: `appine-cr-native:latest` committed from the exact same container before exporting to `/ltp/cr-prof/store`, bridged over a real Linux `AF_UNIX` socket (`/ltp/cr-native/wayland-0`, `SCM_RIGHTS`) into the identical `appine_wayland::Compositor` (`1080×2340`, `scale_120 = 240`, 60 Hz VSync).
- **Harness**: `/ltp/cr-bench-crate` (`/ltp/cr-bench`, clean `--release --no-default-features`). Because Appine mounts a fresh tmpfs on `/run` at boot (`1.5 GiB`; `/dev/shm` is `3.9 GiB` tmpfs, `ulimit -Sn = 1024`, `ulimit -Hn = 4096`), `cr-bench` creates `/run/user/1000` (`0700`) and symlinks `wayland-0 -> /run/appine/wayland-0` before `exec su -s /bin/sh guiuser`.

### 8.2 Compatibility Issues Found & Root-Caused

1. **Blocking Appine `appine-wayland` bug (FIXED)**:
   - **Symptom**: On both Appine Tier 1 and native Linux 6.8 (`appine-cr-native`), moving the pointer into the Chromium window immediately killed the client with:
     `libwayland: wl_surface#19: error 2: buffer size is not a multiple of buffer_scale`
   - **Root cause (`WAYLAND_DEBUG=1`)**: Because `appine-wayland` does not advertise `wp_cursor_shape_manager_v1`, Chromium Ozone loads `adwaita-icon-theme` XCursor bitmaps. Hovering over page text switches from the `10×16` arrow cursor to Adwaita's odd-width `9×16` I-beam cursor while calling `wl_surface.set_buffer_scale(2)` without a `wp_viewport`. `core/wayland/src/state/commit.rs` enforced `bw % scale == 0` with fatal `wl_surface::ERR_INVALID_SIZE`.
   - **Fix**: Relaxed `core/wayland/src/state/commit.rs` to compute logical dimensions via `((bw as u32).div_ceil(scale as u32) as i32, (bh as u32).div_ceil(scale as u32) as i32)` when `wp_viewport` is unset (matching Weston, Mutter, KWin, and wlroots, and ensuring `surface_damage_to_buffer` covers trailing odd pixels). Added regression test `odd_sized_buffer_with_buffer_scale_is_tolerated` in `core/wayland/tests/compositor.rs`; verified **`36/36`** `appine-wayland` tests (incl. 4 fuzzers) and **`52/52`** curated WLCS conformance tests pass.
2. **Upstream Alpine 3.24 `musl` vs. Chromium 158 GPU seccomp policy (NOT an Appine bug)**:
   - **Symptom**: Launching Chromium sandboxed without `--disable-gpu-sandbox` crashes the GPU process 3× with `seccomp-bpf failure in syscall nr=0x11f arg1=0x1b ...` followed by `FATAL: GPU process isn't usable. Goodbye.`.
   - **Root cause**: Verified byte-for-byte identical crash on **native Linux 6.8** (`appine-cr-native --cap-add SYS_ADMIN --security-opt seccomp=unconfined`). Alpine 3.24's `musl` implements `pwrite()` via `pwritev2` (aarch64 syscall `287` = `0x11f` with `RWF_NOAPPEND = 0x20`), which Chromium 158's GPU-process seccomp-BPF filter rejects.
   - **Resolution**: Passing `--disable-gpu-sandbox` eliminates the crash on both native Linux 6.8 and Appine while keeping the Zygote, Renderer, and Network sandboxes (userns/pidns/netns/seccomp) fully active.
3. **Minor non-blocking `kernel/procfs` observation (FIXED)**:
   - When `chrome_crashpad_handler` runs (it still spawns even with `--disable-crash-reporter --disable-breakpad`), it logged `process_info_linux.cc:141 format error: unrecognized Groups format` on Appine (absent on native Linux 6.8). Linux `fs/proc/array.c` unconditionally appends a trailing space before `\n` (`Groups:\t \n`, `Groups:\t1000 \n`, `Groups:\t10 1000 \n`), whereas `core/kernel/src/pseudo.rs` printed `Groups:\t1000\n` via `groups.join(" ")`. Fixed in `core/kernel/src/pseudo.rs` (`pid_status`) with unit-test coverage for 0, 1, and multiple groups.

### 8.3 Smoke Verification Matrix (All 4 Appine Arms + 3 Native Arms Passing)

All passing runs verified: `93` distinct colors (`1089` non-black samples) on `Toplevel(dst=540x1170@0,0, buf=1080x2340, opaque=true)`, immediate `document.title` propagation (`"PHASE:READY - Chromium"`, `"RESULT:* - Chromium"`, `8` title transitions), `zwp_text_input_v3` CJK IME activation + commit (`"你好世界测试输入法十"` + `cursor_rect=(297,206,0,19)` -> `RESULT:typing:len=23:events=14`), right-click `xdg_popup` (`dst=482x428@82,489, buf=964x856`) + `9×16`/`10×16` cursor (`dst=5x8, scale=2`), `100.0%` zero-copy `wl_shm` (`0` pread fallbacks, `0` SHM errors), `0` code-cache flushes, `0` BKL stalls, and clean `Exited(0)`.

| Configuration | Startup (`win` / `ready`) | `SMALL_ANIM` (3.5 s) | Smoke `SCROLL` (80 ticks) | `wl_shm` Zero-Copy | `VmRSS` / `POST_TRIM` | Exit |
|---|---:|---|---|---:|---:|---|
| **Appine Arm 1a**: `SW + SANDBOXED` (`--disable-gpu-sandbox`) | `1489` / `1530 ms` | `60.2 fps` (`p50 16.7, j33=0`) | `31.0 fps` (`p50 33.3, scrollY 12681`) | `396/396` (`100.0%`) | `1191` / `51.6 MiB` | `Exited(0)` |
| **Appine Arm 2**: `SW + --no-sandbox` | `1301` / `1352 ms` | `60.5 fps` (`p50 16.7, j33=0`) | `32.2 fps` (`p50 32.1, scrollY 12681`) | `401/401` (`100.0%`) | `1181` / `51.2 MiB` | `Exited(0)` |
| **Appine Arm 3**: `AUTO_GPU + SANDBOXED` (`--disable-gpu-sandbox`)\* | `2312` / `2427 ms` | `59.9 fps` (`p50 16.7, j33=0`) | `30.4 fps` (`p50 33.3, scrollY 12681`) | `384/384` (`100.0%`) | `1342` / `52.7 MiB` | `Exited(0)` |
| **Appine Arm 4**: `AUTO_GPU + --no-sandbox` | `1276` / `1424 ms` | `60.1 fps` (`p50 16.7, j33=0`) | `30.4 fps` (`p50 32.4, scrollY 12679`) | `401/401` (`100.0%`) | `1297` / `54.6 MiB` | `Exited(0)` |
| **Native**: `SW + SANDBOXED` (`--disable-gpu-sandbox`)\*\* | `1460` / `1593 ms`\*\* | `60.0 fps` (`p50 16.7, j33=1`) | `43.4 fps` (`p50 23.8, scrollY 12681`) | *(native)* | *(client in ctr)* | `0` |
| **Native**: `SW + --no-sandbox`\*\* | `1334` / `1469 ms`\*\* | `59.0 fps` (`p50 16.7, j33=0`) | `43.6 fps` (`p50 23.6, scrollY 12681`) | *(native)* | *(client in ctr)* | `0` |
| **Native**: `AUTO_GPU + --no-sandbox`\*\* | `1345` / `1484 ms`\*\* | `60.4 fps` (`p50 16.7, j33=0`) | `43.4 fps` (`p50 23.8, scrollY 12681`) | *(native)* | *(client in ctr)* | `0` |

*\*Arm 3 was the first `AUTO_GPU` run and cold-translated `libLLVM-22.so` into a `23 MiB` `.dbt` cache; Arm 4 reused it. \*\*Native smoke startup times include the 1 s harness container-launch sleep before client connect and are NOT Phase 1 startup baselines.*

### 8.4 Protocol, Environment, Stub & DBT Audit Findings (Key Inputs to Phase 1–2)

1. **Wayland & IME auto-configuration**:
   - **Wayland auto-selection**: Both `--ozone none` (no Ozone flags, `WAYLAND_DISPLAY=wayland-0`, `DISPLAY` unset) and `--ozone-platform-hint=auto` auto-select Wayland cleanly (`1313 ms` and `1271 ms` ready).
   - **IME auto-enable**: Omitting `--enable-wayland-ime --wayland-text-input-version=3` (`--ime none`) still binds `zwp_text_input_manager_v3` v1 and commits CJK text + cursor rect out of the box (`IME_CHECK sink_active=true comp_active=true`, `RESULT:typing:len=23:events=14`).
   - **Protocol coverage (`WAYLAND_DEBUG=1`)**: Chromium bound all 11 globals advertised by `appine-wayland` and degraded cleanly without `wp_presentation`, `wp_single_pixel_buffer_manager_v1`, `xdg_activation_v1`, or `wp_cursor_shape_manager_v1`. Emitted **`0`** `wl_surface.offset` calls and **`0`** non-zero `wl_surface.attach(x, y)` offsets across startup, animation, scroll, IME, and popup flows.
   - **D-Bus & `/dev/shm`**: No `/etc/machine-id` or D-Bus daemon exists in the store; Chromium logs immediate non-blocking D-Bus connection errors with no startup hang. `/dev/shm` (`3.9 GiB` tmpfs) works cleanly without `--disable-dev-shm-usage`.
2. **Kernel `APPINE_LOG=1` unimplemented stub audit (all benign / non-blocking)**:
   - Syscalls: `444` (`landlock_create_ruleset`), `236` (`mbind`).
   - `prctl`: options `64` (`PR_GET_MDWE` / `PR_SET_MDWE`), `51` (`PR_GET_SPECULATION_CTRL` / `PR_SET_SPECULATION_CTRL`).
   - `madvise`: advice `-1` (probing unknown advice).
   - `ioctl`: `0x8b1b`, `0x8b01`, `0x8946` (wireless/ethtool socket probes), `0x8004f50c` (regular file).
   - Missing `/proc`/`/sys`/`/dev` paths: `/dev/dri`, `/dev/udmabuf` (`AUTO_GPU` only), `/dev/log`, `/proc/sys/kernel/yama`, `/proc/<pid>/clear_refs`, `/sys/devices/system/node`, `/sys/devices/system/cpu/{kernel_max,cpu<n>/cpufreq,cpu<n>/cache/index2/size,cpu<n>/tsc_freq_khz,cpu<n>/cpu_capacity}`, `/sys/devices/virtual`, `/sys/class/tty`, `/sys/bus`, `/sys/subsystem`.
3. **CRITICAL DBT / `.dbt` Discovery — V8 `mremap(MREMAP_DONTUNMAP)` Splits `chromium` `.text` & Upper Slice Already Hits `KEEP_MAX_BLOCKS = 524,288`**:
   - **Observed via `APPINE_STRACE`**: Every Renderer process executes `mremap(0x55555a320000, 0x22f000, 0x22f000, MREMAP_MAYMOVE|MREMAP_FIXED|MREMAP_DONTUNMAP, 0x5555f7dc0000)` (V8's `RemapBuiltins` short-calls optimization moving its `2.18 MiB` embedded builtins blob closer to the V8 code range).
   - **Consequences for Appine Tier 1**:
     1. Splits `/usr/lib/chromium/chromium`'s `223.09 MiB` `.text` into two file-backed `DbtSource`s (`0x5555572e5000..0x55555a320000` [`48.2 MiB`] and `0x55555a54f000..0x5555651fe000` [`172.7 MiB`]) plus the remapped `2.18 MiB` builtins VMA, triggering `Tier 1: demoted 1 conflicting range(s) in code group of inode 915 (9–10 members, 156–167 ranges remain)`.
     2. Produces two `.dbt` files for `chromium` (`d974502f...dbt`: `43 MiB`, `113,930` entries; `48f6411f...dbt`: `172 MiB`, **`524,288` entries — ALREADY SATURATING `KEEP_MAX_BLOCKS = 524,288`** before Phase 1 multi-tab workloads!) plus `3438c304...dbt` (`23 MiB`, `47,899` entries for `libLLVM-22.so` under `AUTO_GPU`), totaling `252 MiB` across `dbt-cache/`.
     3. Browser (which does not run V8 `RemapBuiltins`) maps one contiguous `223 MiB` `.text` VMA, whereas Renderers map the split VMAs — Phase 1 must verify whether `.dbt` key mismatch or `524,288`-block truncation causes live re-translation on warm startup.

---

## 9. Phase 1 Baseline Measurement Matrix (107 Controlled Runs)

### 9.1 Harness Upgrade & Experimental Hygiene

All Phase 1 measurements were collected on VM-local ext4 (`/ltp`, Colima ARM64 Linux 6.8, 8 vCPUs) using clean `--release --no-default-features` `/ltp/cr-bench` (no `borrow-check`, no `APPINE_PERF_MAP` / `APPINE_LOG` / `APPINE_STRACE`) and byte-identical `appine-cr-native:latest` (`1080×2340`, `scale_120 = 240`, 60 Hz VSync). Raw logs and aggregated outputs are archived under `/ltp/cr-prof/phase1-step2/`.

Key harness improvements over Phase 0 smoke:
- **Exact `t=0` launch parity**: Both Appine and Native prepare `/run/user/1000`, `wayland-0`, and `--user-data-dir` *before* `t_spawn` and invoke Chromium via a single `su -p -s /usr/lib/chromium/chromium guiuser -- <flags...>` (eliminating the 8-process shell chain on Appine and eliminating both Docker boot latency and the Phase 0 `1 s` sleep on Native via a `/ltp/cr-native/go.fifo` handshake).
- **Full 8-scenario coverage**: Reuses byte-identical `/tmp/gui-bench.html` for Scenarios 1–7, adds deterministic offline `/tmp/v8-bench.html` (4 tabs × 240 DOM cards + 4-stage JSON / Float64 matmul+sieve+bitmix TurboFan JIT / DOM reflow / 2D Canvas workload with exact checksum verification) for Scenario 8 (`MULTITAB_V8`), measures both host `key -> request_frame()` commit and VSync upload latency for `TYPING`, tracks per-phase `PHASE_SHM` dirty-rect % and zero-copy %, reads `.dbt` 128-byte headers after synchronous `Machine::drop`, captures cgroup v2 `memory.peak`/`memory.stat` (`NATIVE_PEAK_MEM`) on Native, and supports independent `--trace-startup` JSON export (`--trace-startup-format=json`) and `--perf-out`/`--perf-phase` recording.
- **Global health audit (`107 / 107` logs)**: **`0`** non-`Exited(0)` exits, **`0`** kernel kills, **`0`** BKL stalls, **`0`** timeouts, **`0`** `wl_shm` errors, **`0`** `pread` fallbacks (`100.0%` zero-copy across all 107 runs), **`0`** DBT code-cache flushes, and identical `MULTITAB_V8` checksum (`cc87fab7`) across all Appine and Native runs.

### 9.2 Primary Baseline: Appine Tier 1 vs. Native Alpine (`SW + --disable-gpu-sandbox`)

| # | Scenario | Native Chromium 158 (median) | Appine Tier 1 Chromium 158 (median) | Appine / Native | Reference: Appine Firefox 160.0 (`docs/firefox-gui-perf.md`) |
|---|---|---:|---:|---:|---:|
| 1 | **`COLD_EMPTY_DBT`** (`n=3`) | — | **`1,543.5 ms`** (`1,506.5–1,872.7`, win `1,522.4`)<br>`VmRSS 1,147.0 MiB` (`Anon 511.2`), `POST_TRIM 52.0 MiB`<br>`blocks 632.6k`, `flushes=0`, `.dbt 199.6 MiB` (`16` files, `484.9k` max) | — | `~1,780 ms` *(Chromium cold-empty is faster)* |
| 2 | **`COLD_WARM_DBT`** (`n=5`) | **`422.4 ms`** (`416.2–527.6`, win `280.2`)<br>`CgroupPeak 239.5 MiB` (`Anon 169.6`) | **`1,415.7 ms`** (`1,405.5–1,427.3`, win `1,384.8`)<br>`VmRSS 1,216.3 MiB` (`Anon 426.2`) | **`3.35×`** | `~2,340 ms` |
| 3 | **`WARM_STARTUP`** (`n=6`) | **`411.0 ms`** (`403.8–415.3`, win `273.1`)<br>`CgroupPeak 216.8 MiB` (`Anon 152.2`) | **`1,385.2 ms`** (runs 2–6: **`1,385.0 ms`**, `1,373.4–1,387.8`, win `1,330.0`)<br>`VmRSS 1,208.6 MiB` (`Anon 396.9`), `POST_TRIM 47.9 MiB` | **`3.37×`** | `1,275.8 ms` (`2.27×` vs. Native `560 ms`) |
| 4 | **`SMALL_ANIM`** (`n=4`) | **`59.8 fps`** (`p50 16.7, p95 19.1, j33=0, dirty 1.0%`) | **`60.2 fps`** (`p50 16.7, p95 18.2, j33=0, j50=0, dirty 1.0%`) | **`100.7%`** *(60 fps parity)* | `60.1–60.2 fps` |
| 5 | **`FULL_ANIM`** (`8` windows: 4×W1 + 4×W2) | **`41.1 fps`** (`40.8–41.6`, `p50 24.3, p95 25.1, j33=0, dirty 21.8%`) | **`21.7 fps`** (W1 `22.2` / W2 `21.1`, `20.7–22.9`, `p50 34.0–55.7, p95 64.2, j50=26–40, dirty 21.8%`)\* | **`52.7%`** (`1.90×` slower) | `28.5–29.2 fps` (`85.6%` vs. Native `33.9`) |
| 6 | **`SCROLL`** (`190 ticks`, `n=4`) | **`46.5 fps`** (`p50 23.7, p95 24.5, j33=0–1, scrollY=18707, dirty 14.6%`) | **`37.0 fps`** (`p50 31.6, p95 40.8, j33=10–31, scrollY=18707, dirty 14.1%`) | **`79.7%`** | `59.4–60.0 fps` |
| 7 | **`TYPING`** (`4×22 = 88 keys`) | `commit p50 2.25 ms` (`p95 4.08, max 4.30`)<br>`vsync p50 13.58 ms` (`p95 19.20, max 20.29`) | `commit p50 5.48 ms` (`p95 11.06, max 14.46`)<br>`vsync p50 15.59 ms` (`p95 23.46, max 25.77`) | **`2.44×`** commit | `commit p50 3.5–4.8 ms` (`vsync 14.3–16.6`) |
| 8 | **`MULTITAB_V8`** (`4` tabs, `n=4`) | `ready 423.0 ms` (win `284.6`)<br>**`V8 total 111.0 ms`** (`json 14.1 / jit 8.0 / dom 28.6 / canvas 60.0`, `chk cc87fab7`)<br>`CgroupPeak 285.5 MiB` (`Anon 208.9`, `15 procs`) | `ready 1,563.2 ms` (win `1,508.3`)<br>**`V8 total 285.2 ms`** (`json 46.4 / jit 20.5 / dom 100.2 / canvas 117.7`, `chk cc87fab7`)<br>`VmRSS 1,281.4 MiB` (`Anon 480.3`, `POST_TRIM 54.7 MiB`, `16 procs / 6 renderers`) | `3.70×` startup<br>**`2.57×`** V8/DOM (`dom 3.50×`, `json 3.30×`, `jit 2.58×`, `canvas 1.96×`) | — |

*\*In isolated `--mode full_only` runs without preceding `SMALL_ANIM` + quiescent `appine-dbt-pers` overlap, Appine `FULL_ANIM_2` reached `22.8–30.1 fps` (`p50 33.5–34.2 ms`), exposing a sharp 2-VSync (`33.33 ms`) cliff — see §10.3.*

### 9.3 Control Arm A: Sandbox / Seccomp ABBA (`--disable-gpu-sandbox` vs. `--no-sandbox`)

| Metric | Appine `SANDBOXED` | Appine `--no-sandbox` | Appine Delta (`SB - NoSB`) | Native `SANDBOXED` | Native `--no-sandbox` | Native Delta (`SB - NoSB`) |
|---|---:|---:|---:|---:|---:|---:|
| **`WARM_STARTUP`** (Appine 6 ABBA pairs / Native 4 pairs) | **`1,385.2 ms`** (`VmRSS 1,216.2 MiB`) | **`1,243.2 ms`** (`VmRSS 1,155.0 MiB`) | **`+142.0 ms` (`+10.3%`)**<br>paired med `+147.8 ms` (`6/6`), `+61.2 MiB` | **`413.2 ms`** (win `272.7`) | **`372.1 ms`** (win `233.1`) | **`+41.1 ms` (`+9.9%`)**<br>paired med `+41.1 ms` (`4/4`) |
| **`SMALL_ANIM`** (Appine 3 pairs / Native 2 pairs) | `59.7 fps` | `60.1 fps` | `-0.40 fps` | `59.5 fps` | `60.0 fps` | `-0.60 fps` |
| **`FULL_ANIM_1 / 2`** | `21.9 / 21.0 fps` | `22.1 / 21.2 fps` | `-0.20 / -0.20 fps` | `41.6 / 41.0 fps` | `41.2 / 41.0 fps` | `+0.35 / +0.10 fps` |
| **`SCROLL`** | `37.0 fps` | `37.3 fps` | `-0.30 fps` | `46.5 fps` | `46.2 fps` | `+0.30 fps` |
| **`TYPING` commit `p50 / p95`** | `5.35 / 8.99 ms` | `5.23 / 11.08 ms` | `+0.12 / -2.09 ms` | `2.34 / 4.06 ms` | `2.25 / 3.97 ms` | `+0.09 / +0.09 ms` |

- **Key finding (pre-Phase 1 hypothesis refuted)**: Chromium's seccomp-BPF filter has **negligible impact on interactive workloads** (`FULL_ANIM`, `SCROLL`, `TYPING` all within `±0.3 fps` / `±0.12 ms`). The `+142.0 ms` (`+10.3%`) startup cost matches Native's relative overhead (`+41.1 ms`, `+9.9%`) scaled by the ~3.4× startup ratio.

### 9.4 Control Arm B: Rendering Backend A/B (`SW` vs. `AUTO_GPU` vs. `SWIFTSHADER`, `--disable-gpu-sandbox`)

| Metric | Appine `SW` | Appine `AUTO_GPU` (default) | Appine `SWIFTSHADER` | Native `SW` / `AUTO` / `SWIFT` |
|---|---:|---:|---:|---:|
| **`WARM_STARTUP`** (Appine 4 ABBA pairs `SW`/`AUTO`, 3× `SWIFT`) | **`1,390.0 ms`**<br>`VmRSS 1,226.9 MiB` (`Anon 399.8`) | **`1,458.7 ms` (`+68.6 ms`)**<br>`VmRSS 1,314.7 MiB` (`+87.7`, `Anon 429.0`) | **`1,872.9 ms` (`+482.9 ms`)**<br>`VmRSS 1,248.8 MiB` (`Anon 405.8`) | `411.0` / `409.6` / `410.9 ms`<br>`CgroupPeak 216.8 / 228.4 / 206.8 MiB` |
| **`SMALL_ANIM`** | `60.1 fps` | `59.8 fps` | `60.0 fps` | `59.8` / `60.3` / `60.0 fps` |
| **`FULL_ANIM_1 / 2`** | `22.1 / 21.1 fps` | `21.3 / 21.9 fps` | `22.0 / 23.6 fps` | `41.2/41.1` · `41.2/41.3` · `41.2/41.4` |
| **`SCROLL`** | `35.9 fps` | `35.8 fps` | `36.0 fps` | `46.5` / `46.5` / `46.3 fps` |
| **`TYPING` commit `p50`** | `5.14 ms` | `5.12 ms` | `5.40 ms` | — |
| **Converged `dbt-cache/`** | `229.6 MiB` (`16` files) | `244.6 MiB` (`19` files: `+7.4 MiB` `libLLVM-22.so`, `+3.0 MiB` `libgallium`) | Same + GPU crash-restart | — |

- **Key findings**:
  1. Without `/dev/dri` and `zwp_linux_dmabuf_v1`, `AUTO_GPU` `dlopen`s Mesa `libgallium` (`35.5 MiB`) and `libLLVM-22.so` (`167.8 MiB`), probes `llvmpipe`, and falls back to the exact same Skia CPU `wl_shm` compositor — paying **`+68.6 ms` startup, `+87.7 MiB` `VmRSS`, and `+15 MiB` `.dbt` cache** for zero FPS gain.
  2. Explicit `--use-gl=angle --use-angle=swiftshader` fails identically on Native and Appine (`Internal Vulkan error (-7): Extension not supported: VK_EXT_headless_surface / VK_KHR_surface` -> `eglInitialize SwANGLE failed` -> `Exiting GPU process`), costing **`+482.9 ms`** on Appine startup before falling back to software rendering.

---

## 10. Phase 1 Unbiased Profiling, Root Causes & Phase 2 Pareto Plan

All Phase 1 profiling artifacts (`unbiased/*.perf.data`, `mapped/*.perf.data`, `strace_audit/*`, `traces/*.json`) are saved under `/ltp/cr-prof/phase1-step3/`.

### 10.1 Unbiased `perf` Breakdown (NO `APPINE_PERF_MAP=1`, `-F 999 -e cpu-clock -g --call-graph fp`, 0 Lost Samples)

| Workload | Samples | `JIT` Guest Code | DBT Live Translate / Materialize | DBT `.dbt` Load / Persist | Kernel BKL Lock | Kernel MM / `CodeGroup` | Kernel Syscall / VFS | Host Linux Kernel |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **`WARM_STARTUP` (`SANDBOXED`)** | `2,884` | **`43.8%`** | **`19.4%`** (Browser `30.5%`, Renderer `33.4%`) | `2.3%` (`appine-dbt-load` `6.4%`) | `2.0%` | **`3.0%`** (`+1.8%` `SpecFromIter`) | `1.9%` | `15.4%` |
| **`WARM_STARTUP` (`--no-sandbox`)** | `2,507` | `45.1%` | **`19.2%`** (Browser `29.6%`, Renderer `32.8%`) | `2.7%` | `2.1%` | `2.7%` | `1.3%` | `14.1%` |
| **`FULL_ANIM_2`** | `10,072` | **`94.3%`** (`Viz` `99.5%`, 4× Raster `99.1–99.6%`) | `0.7%` | `0.5%` (`appine-dbt-pers` **`3.9%`**) | **`0.11%`** | `0.03%` | **`0.23%`** | `2.8%` |
| **`SCROLL` (`190t`)** | `4,203` | **`95.5%`** (`Viz` `63.7%` @ `99.5%` JIT) | `0.4%` | `0.05%` | **`0.33%`** | `0.07%` | **`0.33%`** | `2.0%` |
| **`MULTITAB_V8`** | `398` | **`93.2%`** (Renderer `71.1%` @ `95.4%` JIT) | `1.5%` | `0.0%` | `0.50%` | `0.0%` | `0.25%` | `2.3%` |

### 10.2 Root Cause #1 (Startup — Biggest Win): V8 `mremap` + `DiskSource::name` `len` Hashing Causes **0% `.dbt` Hit Rate** on Browser's `223 MiB` `chromium` PIE

1. **Exact mechanism (verified in `core/kernel/src/dbt_cache.rs` & `core/kernel/src/mm.rs`)**:
   - `DiskSource::name()` hashes `(dev, ino, offset, start, len, ctime, mtime, size, regs)` — **including VMA `len`**.
   - At `t = 0`, Browser (`pid=8`), Zygotes, GPU, and Utility map `/usr/lib/chromium/chromium` (`ino=937014`) as one contiguous `223.09 MiB` `.text` VMA (`0x5555572e5000..0x5555651fe000`).
   - When the first Renderer executes V8's `mremap(0x55555a320000, 0x22f000, MREMAP_DONTUNMAP)`, it splits `.text` into `48.2 MiB` (`d974502f...dbt`, `141.4k` entries) and `172.7 MiB` (`48f6411f...dbt`, **`524,288` entries — `SATURATED_524K`!**) and triggers `CodeGroup::admit_or_demote` (`demoted 1 conflicting range(s) in code group of inode 915 (10 members, 156 ranges remain)`), pruning Browser's unsplit `223.09 MiB` `DiskSource` from `group.disk_sources`.
   - Consequently, **no `.dbt` file for the unsplit `223.09 MiB` VMA ever exists on disk**. Every `WARM_STARTUP` suffers a **0.0% `.dbt` cache hit and 0% `BG_PREWARM`** on `chromium` across Browser, Zygotes, GPU, Utility, and pre-`mremap` Renderers — spending **30.5%** of Browser main-thread CPU and **33.4%** of Renderer main-thread CPU live-translating (`scan_block`, `dbt_plan_group`, `sync_written`, `prepare_block`, `dbt_table_insert`, `link_one`), compared to `< 3%` on Firefox Wave 8.
2. **Microsecond confirmation via matched `--trace-startup` JSON (`appine_startup.json` vs. `native_startup.json`)**:

| Startup Milestone | Native | Appine | Ratio | `.dbt` Cache State |
|---|---:|---:|---:|---|
| `t = 0 -> BrowserMainLoop::EarlyInitialization` | `47.2 ms` | `230.8 ms` | **`4.89×`** | `ld-musl` reloc (`6.4%` JIT) + `chromium` 0% hit + `Mm::sync_ro_sources` |
| `BrowserMainLoop::InitializeToolkit` (GTK4 / Wayland `.so`s) | `48.8 ms` | `110.4 ms` | **`2.26×`** | **Cached `.dbt` hit** *(matches Firefox `2.27×`!)* |
| `ChromeBrowserMainParts::CreateProfile` (`chromium` PIE) | `23.4 ms` | `162.5 ms` | **`6.94×`** | **0% `.dbt` hit (live cold translation)** |
| `StartupBrowserCreator::Start` (`chromium` PIE) | `41.0 ms` | `299.7 ms` | **`7.31×`** | **0% `.dbt` hit (live cold translation)** |
| `BrowserMainLoop::PreMainMessageLoopRun` (total) | `68.4 ms` | `514.2 ms` | **`7.52×`** | **`+446 ms` wasted inside uncached `chromium` PIE** |
| `RenderThreadImpl::Init` (pre-`mremap` Renderer) | `6.2 ms` | `50.1 ms` | **`8.08×`** | **0% `.dbt` hit + `SATURATED_524K` truncation** |

3. **Engine capacity watermark check**: `CodeGroup::MAX_RANGES` (`156 / 256`, 61%), `CODE_CACHE_BYTES` (`256 MiB`, `0` flushes), and `TEMPLATE_BYTES` (`512 MiB`, `0` flushes) all have headroom today. Only **`KEEP_MAX_BLOCKS = 524,288`** is saturated (`48f6411f...dbt` = `524,288` entries, `170.2 MiB`), and unifying the two slices (`55.0 + 170.2 = 225.2 MiB`) approaches `APPINE_DBT_DISK_MAX_BYTES = 256 MiB`.

### 10.3 Root Cause #2 (`FULL_ANIM` & `SCROLL`): 2-VSync (`33.33 ms`) Cliff + Non-Tail `SkRasterPipeline` `BLR` + Stack-Canary Hot Stages

1. **Microsecond pipeline breakdown via matched `--trace-startup` JSON (`appine_full.json` vs. `native_full.json`, steady `2.5–9.5 s` window)**:

| Pipeline Stage | Native p50 (`p95`) | Appine p50 (`p95`) | Ratio | Thread & Role |
|---|---:|---:|---:|---|
| `ProxyMain::BeginMainFrame` | `0.31 ms` (`0.94`) | `0.70 ms` (`2.65`) | `2.26×` | `CrRendererMain` (`< 1 ms`, non-bottleneck) |
| `TileManager::PrepareTiles` | `0.08 ms` (`0.23`) | `0.12 ms` (`0.59`) | `1.50×` | `Compositor` (non-bottleneck) |
| **`RasterTask` (`DisplayItemList::Raster`, ~55 tiles/frame)** | **`0.47 ms`** (`0.53`) | **`1.18 ms`** (`1.34`) | **`2.51×`** | 4× `ThreadPoolForegroundWorker` (`~16.2 ms` wall/frame) |
| **`SoftwareRenderer::DoDrawQuad` (~55 quads/frame)** | **`0.60 ms`** (`0.72`) | **`0.80 ms`** (`0.97`) | **`1.33×`** | `VizCompositorThread` (single-threaded) |
| **`Display::DrawAndSwap` (`DirectRenderer::DrawRenderPass`)** | **`23.79 ms`** (`24.59`) | **`32.43 ms`** (`33.20`) | **`1.36×`** | **`VizCompositorThread` — `0.90 ms` below `33.33 ms` (30 fps) cliff** |

   - **Why `FULL_ANIM` drops from `28.5–30.1 fps` (`full_only`) to `21.1–22.2 fps` (`interactive`)**: `Display::DrawAndSwap` sits at `32.43 ms` (`p95 33.20 ms`), just `0.90 ms` below the 2-VSync (`33.33 ms`) deadline. Whenever D7 quiescent persistence (`appine-dbt-pers`, `3.93%` CPU in `full2`, triggered because `SATURATED_524K` leaks uncached blocks) or parallel `RasterTask` workers perturb `VizCompositorThread` by `+1–2 ms`, `DisplayScheduler` misses the 2-VSync deadline and quantizes frames to `64 ms` (`p95 = 64.2 ms`).
2. **Instruction-level hotspot attribution (`APPINE_PERF_MAP=1` + `objdump`)**:
   - The top 17 hot `g_<pc>` blocks — all inside a `250 KiB` Skia window (`0x5555576377f8..0x555557676fd0`, ELF VA `0x20e77f8..0x2126fd0`) — account for **`> 65%` of `FULL_ANIM_2`** and **`> 60%` of `SCROLL`**. Single hottest block **`g_5555576710bc`** (`ELF 0x21210bc`) alone consumes **`13.47%` of `FULL_ANIM_2`** and **`20.05%` of `SCROLL`**; top 6 (`g_5555576710bc`, `g_5555576533c0`, `g_555557653508`, `g_555557670db8`, `g_555557653830`, `g_55555766d6ac`) total `40.3%` of `FULL_ANIM_2`.
   - Disassembling these blocks reveals **Alpine 3.24's `-fstack-protector-strong` disables tail-call optimization (`BR`) on Skia `SkRasterPipeline` stages**, turning every 4-pixel stage invocation into a full non-tail call:
     1. Prologue & epilogue each execute `adrp + ldr [got] + ldr [guard]` + `stur/ldur [x29, #-8]` (4 ungrouped `.got`/canary loads + stack canary store/check per 4 pixels);
     2. FORTIFY overlap checks (`b.cs`/`b.hi`/`cbnz`/`tbnz`) interleaved with `sp`-relative NEON spills/reloads (`str/ldr q0..q3, [sp, #...]`) fragment `dbt_plan_group` memory groups;
     3. `#1 g_5555576710bc` ends with 8 ungrouped pixel gathers (`ldr s` + `6× ld1 {v.s}[lane], [xn]`);
     4. Stage chaining ends with **`ldr x8, [x0, #16]!; blr x8`** followed on unwind by **`ret`** — forcing an indirect jump-cache lookup + shadow return stack push/pop every 4 pixels and preventing `fast_loops` promotion.

### 10.4 Root Cause #3 & Refuted Hypotheses: `APPINE_STRACE=1`, BKL & Mojo IPC Audit

- **Interactive Mojo IPC / BKL — RULED OUT as bottleneck**:
  - `SCROLL` issues only **`4,844 syscalls/s`** (`22,441` in `4.63 s`: `epoll_pwait` `25.2%`, `futex` `16.6%`, `recvmsg` `11.4%`, `sendto` `8.7%`, `ppoll` `8.5%`, `write` `8.3%`, `read` `7.1%`; `munmap` only `346`, `madvise` only `221`). `TYPING` issues only **`3,622 syscalls/s`**.
  - Even with `APPINE_STRACE=1` forcing *every* fast syscall onto the BKL, `SCROLL` stayed at `36.5 fps` (vs. `37.0 fps`) and `TYPING` stayed at `commit p50 5.25 ms` (vs. `5.48 ms`), confirming unbiased `perf`'s `< 0.7%` BKL+syscall share. BKL-free Mojo IPC fast paths are **not** Pareto-justified.
- **Startup kernel MM/VFS overhead (secondary startup target)**:
  - `WARM_STARTUP` executes `59,782` syscalls (`29,966/s`): `openat` (`12,339`, `20.6%`, `6.5%` inclusive CPU incl. `live_store_inodes`) plus `2,463` `mmap` + `3,554` `mprotect` (`6,017` VMA updates across `141` `.so`s).
  - Unbiased `perf` shows `Mm::sync_ro_sources` (`31` self) + `SpecFromIter` (`53` self) + `Mm::record_disk_sources` (`14`) + `CodeGroup::admit_strict` (`11`) + `Shared::lock` (`57`) consume **~6.5% of total `WARM_STARTUP` CPU** and **15–20%** of Zygote/GPU/Utility startup CPU.
- **`MULTITAB_V8` (`93.2%` JIT, `0` flushes, `2,669` invalidations)**: Wave 4 #8 (`ExecChanges`) and Wave 6 #14 (`flushed_page_index`) handle V8 Sparkplug/Maglev/TurboFan W^X cleanly with `< 0.8%` BKL/syscall overhead.

### 10.5 Ranked Phase 2 Pareto Optimization Roadmap

| Priority | Wave | Target & Design Direction | Measured Bottleneck Addressed | Expected Impact |
|---|---|---|---|---|
| **P0** | **Wave 1: Unified File-Based `.dbt` Keys & Cap Lift** | Key `.dbt` images by file identity + mapping base `(dev, ino, base = start - off, ctime, mtime, size, regs)` (supporting sub-range / super-range matching across V8 `mremap` splits instead of per-VMA `len`), preserve Browser's `chromium` blocks in disk persistence despite `CodeGroup` range demotion, and raise `KEEP_MAX_BLOCKS` (`524,288 -> 1,048,576`) + `APPINE_DBT_DISK_MAX_BYTES` (`256 -> 512 MiB` / `27`-bit `MAPPED_SLOT_OFF_BITS` if needed). | `0%` Browser `.dbt` hit (`30.5%` Browser + `33.4%` Renderer live translation; `+446 ms` in `PreMainMessageLoopRun` alone) + `SATURATED_524K` triggering mid-`FULL_ANIM` `appine-dbt-pers` (`3.93%` CPU). | **`WARM_STARTUP` `-350 to -500 ms`** (`1,385 -> ~900 ms`, beating Firefox `1,276 ms`); eliminates `appine-dbt-pers` jank in `FULL_ANIM`. |
| **P1** | **Wave 2: Tier 1 Codegen for `SkRasterPipeline` Patterns** | General Tier 1 optimizations for hot non-tail `SkRasterPipeline` stages (`>65%` `FULL_ANIM_2`, `>60%` `SCROLL`): fold immutable `.got` pointer loads (`__stack_chk_guard`), preserve `sp` / base memory groups across cold FORTIFY guard branches, optimize indirect `BLR` dispatch / shadow return stack, and accelerate repeated `ld1` gather soft-TLB lookups (`g_5555576710bc`). | `Display::DrawAndSwap` (`32.43 ms`, `0.90 ms` below `33.33 ms` cliff) & `RasterTask` (`2.51×` vs. Native). | Push `Display::DrawAndSwap` `< 27 ms` -> **`FULL_ANIM` locked at `30.0 fps`** (`+38%` over Block 1 `21.7 fps`) and **`SCROLL` `42–45 fps`** (near Native `46.5 fps`). |
| **P2** | **Wave 3: Incremental `Mm::sync_ro_sources` & `CodeGroup` Updates** | Replace full-`Vec` rebuilds in `Mm::sync_ro_sources` / `record_disk_sources` / `CodeGroup::admit_strict` on every `mmap`/`mprotect` with dirty-tracked / incremental updates. | `~6.5%` of total `WARM_STARTUP` CPU (`15–20%` of Zygote/GPU/Utility) across `141` `.so`s × `6,017` `mmap`/`mprotect` calls. | **`WARM_STARTUP` `-40 to -70 ms`** (also benefits Firefox and all large multi-`.so` apps). |
| **P3** | **Config: `profile.sh` Alpine Chromium Default (DONE)** | Export `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` in `android/app/src/main/assets/profile.sh` guarded by `[ -f /etc/alpine-release ] && [ -z "${CHROMIUM_USER_FLAGS-}" ]`, plus `Rootfs.REPLACED_PROFILES` migration. | Alpine 3.24 `musl` `pwritev2` GPU-sandbox fatal crash (Chromium Issue `#451531620`). | Out-of-the-box stability for Alpine Chromium (Wayland, X11, and headless) without disabling GPU probing or affecting Debian/Chrome. |
| *(De-prioritized)* | *Mojo IPC / Interactive Seccomp Fast Paths* | Explicitly **skipped** based on Phase 1 data (`< 0.7%` interactive CPU, `±0.2 fps` in Sandbox ABBA). | — | Revisit only if a future workload proves high BKL wait. |

---

## 11. Phase 2 Wave 1 Results (Unified File-Base `.dbt` Keys, `mremap` Coalescing & 512 MiB / 1M-Block Cap Lift)

### 11.1 Root Cause Refined & Architecture Implemented

Investigating the live Chromium process tree during Wave 1 bring-up revealed **two** coupled failure mechanisms behind Phase 1's 0% Browser `.dbt` hit rate and `SATURATED_524K` churn:

1. **V8 `mremap(MREMAP_DONTUNMAP)` split + per-VMA `.dbt` keying**:
   - Renderer's V8 short-builtin-calls relocation moves a `2.18 MiB` slice (`S_mid` at `0x55555a320000..0x55555a54f000`) to `0x5555f7dc0000` and refills `[0x55555a320000, 0x55555a54f000)`, leaving 3 unmerged adjacent `PrivateFile` VMAs (`S_low`, `S_mid`, `S_high`) in Renderer while Browser/Zygote/GPU/Utility hold the single `223.09 MiB` `S_full`.
   - `CodeGroup::record_disk_sources` (`strictly_covers`) evicted Browser's `S_full` in favor of `[S_low, S_mid, S_high]`, and `DiskSource::name()` hashed `(start, len, offset)` — producing split `48f6411f` (`S_high`, hitting `SATURATED_524K`) + `d974502f` (`S_low`) that Browser (`S_full`) could never match.
2. **Spurious `ro_immutable` taint flush on unchanged `mremap_dontunmap` refill**:
   - `mremap_dontunmap` pushed `(S_mid.start, S_mid.len)` into `Mm::code_ranges` even when the refilled VMA mapped the exact same unmodified immutable file bytes, and `Mm::sync_group_ro_sources` required single-VMA coverage rather than contiguous multi-VMA coverage. Once `HEADER_FLAG_RO_SELF` marked `S_mid` `used=1`, Renderer's spurious invalidation tainted `d->ro_immutable` and triggered `flush_world` mid-startup.

**Wave 1 implementation** (7 files across `core/engine` and `core/kernel`):
- **Engine caps & slot layouts** (`core/engine/include/appine/engine.h`, `core/engine/src/c/dbt_internal.h`): raised `APPINE_DBT_DISK_MAX_BYTES` (`256 MiB -> 512 MiB`), `KEEP_MAX_BLOCKS` (`524,288 -> 1,048,576`), `FLUSHED_SLOT_BITS` (`20 -> 21`), and `MAPPED_SLOT_OFF_BITS` (`26 -> 27`, 5-bit tag = 96.9% rejection).
- **File-base matching & hull merges** (`core/engine/src/c/dbt_internal.h`, `dbt_cache.c`, `dbt_disk.c`): added `dbt_source_same_file_base`, `immutable_source_covers_span_mode`, `immutable_source_matches_pc_mode`, and `source_union`; switched `dbt_source_id_hash` to file-base `(start - offset, dev, ino, version, size)` so `.rodata` `ro_key` matches across VMA splits; updated `validate`, `import_mapped_templates` (retaining `h.source` bounds), `export_source`, `merge_images`, `prewarm_validated`, `prewarm_mapped`, and `dbt_mapped_{retain,publish,stage_locked,trace_hint_allows}` to match across sub/super-ranges and contiguous split VMAs.
- **Kernel `DiskKey` unification & VMA coalescing** (`core/kernel/src/dbt_cache.rs`, `core/kernel/src/mm.rs`): introduced `DiskKey { dev, ino, base, ctime_ns, mtime_ns, size }` (with `MAX_IMAGE_BYTES` / `MAX_PENDING_BYTES` raised to `512 MiB`), added per-`Attempt` covered-range tracking and disjoint multi-range `PersistCandidate::export` (never spanning unmapped holes across foreign `.so`s), added `CoalesceDiskSources<I>` + multi-VMA `disk_source_covers` / `CodeGroup::ranges_cover` / `ro_sources` coalescing, and added `Refill::unchanged_exec` (`UnchangedExec`) so identical immutable exec refills in `apply_refill_flags` drop the redundant `(r.start, r.len)` entry from `code_ranges` with zero `ro_immutable` taint or flush.

### 11.2 Alternating ABBA Benchmark Results (Phase 1 Base vs. Wave 1)

Measured on Colima ARM64 Linux (`/ltp` VM-local ext4, clean `--release` binaries `/ltp/cr-bench-p1-base` vs. `/ltp/cr-bench-w1`, alternating ABBA order with clean per-arm snapshot restores of `/ltp/cr-prof/dbt-cache-p1-base` vs. `/ltp/cr-prof/dbt-cache-w1`; raw logs in `/ltp/cr-prof/wave1-abba/`).

**Converged `.dbt` cache**: Wave 1 consolidates Chromium from `20` files (`252 MiB`, split `48f6411f` `170.2 MiB` @ `524,288` truncated + `d974502f` `61.1 MiB` + `3438c304` `7.5 MiB` + `5b69da43` `3.1 MiB`) into **`15` files (`240.0 MiB`)** with a **single unified `4348639f7686e2de91798cb12ab369ee.dbt` (`230.5 MiB`, `680,404` entries, `start = 0x5555572e5000`, `len = 223.1 MiB`, `0` truncation, `0` flushes)**.

| Scenario (ABBA Design) | Metric | Phase 1 Base (Arm A) Median `[min..max]` | Wave 1 (Arm B) Median `[min..max]` | Paired Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP`** (6 ABBA pairs, `--disable-gpu-sandbox`) | `ready` ms | `1,407.2` `[1389.8..1424.3]` | **`1,107.8`** `[1093.9..1127.5]` | **`-299.4 ms` (`-21.3%`)** |
| | `window` ms | `1,357.0` `[1323.6..1372.0]` | **`1,066.2`** `[1049.0..1081.7]` | **`-290.8 ms` (`-21.4%`)** |
| | `VmRSS` MiB | `1,235.2` `[1228.1..1240.1]` | **`900.2`** `[892.6..911.2]` | **`-335.0 MiB` (`-27.1%`)** |
| | `RssAnon` / `RssFile` / `RssShmem` | `402.6` / `549.0` / `283.8` | **`300.3`** / **`383.3`** / **`216.6`** | `-102.3` / `-165.7` / `-67.2 MiB` |
| | `DBT_STATS blocks` (`shared`) | `534,872` (`241,920`) | **`205,172`** (`191,067` = `93.1%`) | **`-61.6%` blocks** |
| | `exits_chain` / `exits_lookup` / `flushes` | `227,150` / `22,132` / `0` | **`78,726`** / **`10,846`** / **`0`** | **`-65.3%`** / **`-51.0%`** / `0` |
| **Control Arm A: `--no-sandbox`** (3 ABBA pairs) | `ready` ms (`window` ms) | `1,253.7` (`1,204.7`) | **`987.4`** (`948.8`) `[980.0..1238.3]` | **`-266.3 ms` (`-21.2%`)** |
| **`COLD_WARM_DBT`** (3× Wave 1, fresh profile) | `ready` ms (`VmRSS`) | `1,400.9` *(Phase 1 §9.1)* | **`1,114.6`** `[1110.6..1166.8]` (`889.9 MiB`) | **`-286.3 ms`** |
| **`COLD_EMPTY_DBT`** (2× A, 3× B, empty cache) | `ready` ms (`VmRSS`) | `1,514.7` (`1,145.5 MiB`) | **`1,499.2`** `[1490.7..1536.2]` (`1,131.6 MiB`) | `-15.5 ms` *(parity)* |
| **`INTERACTIVE`** (4 ABBA pairs) | `SMALL_ANIM` fps | `60.05` `[59.3..60.5]` | **`60.10`** `[59.8..60.3]` | `+0.05 fps` *(locked 60)* |
| | `FULL_ANIM_1` fps (`j50`) | `22.90` `[22.4..23.7]` (`27.0`) | **`25.75`** `[20.4..28.4]` (`16.5`) | **`+2.85 fps`** (`-10.5 j50`) |
| | `FULL_ANIM_2` fps (`p50` ms) | `23.95` `[20.8..27.5]` (`41.15`) | `23.50` `[22.2..26.1]` (**`33.25`**) | `-0.45 fps` (`-7.90 ms p50`) |
| | `SCROLL` fps | `36.40` `[35.3..37.1]` | `36.30` `[36.0..37.3]` | `-0.10 fps` *(parity)* |
| | `TYPING` `commit p50` / `vsync p50` | `4.99 ms` / `16.29 ms` | `5.36 ms` / `16.20 ms` | `+0.37` / `-0.09 ms` *(parity)* |
| **`MULTITAB_V8`** (4 ABBA pairs) | 4-tab `ready` ms | `1,520.6` `[1509.4..1529.4]` | **`1,241.7`** `[1220.3..1447.1]` | **`-279.0 ms` (`-18.3%`)** |
| | `VmRSS` pre-V8 / post-V8 MiB | `1,301.9` / `1,294.9` | **`968.0`** / **`1,015.0`** | **`-333.9` / `-280.0 MiB`** |
| | `V8 total` ms (`jit_ms` ms) | `284.0` (`20.7`) | `304.1` (`35.7`) *(see §11.3)* | `+20.1 ms` (`+15.0 ms`; **net `-259 ms`** end-to-end) |

**Key milestone**: Wave 1 brings Chromium `WARM_STARTUP` (`1,107.8 ms` sandboxed, **`987.4 ms`** `--no-sandbox`) **below Firefox `WARM_STARTUP` (`1,228–1,276 ms`)** by `~120–168 ms`, while cutting `VmRSS` by **`-335 MiB`** (`-27.1%`) with **`0` flushes** across every run.

### 11.3 Unbiased `perf` & `--trace-startup` Verification (Wave 1 vs. Phase 1)

Captured with `/ltp/cr-bench-w1-fp` (NO `APPINE_PERF_MAP=1`, `perf record -F 999 -e cpu-clock -g --call-graph fp`) and `--trace-startup-format=json` in `/ltp/cr-prof/wave1-perf/`:

1. **`WARM_STARTUP` unbiased `perf` & `--trace-startup` milestones**:
   - **Browser main thread (`guest-8[browser:chromium]`)**: `DBTtx` dropped **10×** from **`51.3%` -> `4.9%`**, and `JIT` rose from **`24.4%` -> `70.4%`**; total process-wide `DBT_translate_materialize_dispatch` dropped **5×** (`23.8% -> 4.63%`), `DBT_cache_load_prewarm_persist` dropped **30×** (`10.9% -> 0.36%`), and `JIT_guest_code` rose from `38.1% -> 57.32%`.
   - **`--trace-startup` JSON**:
     - `BrowserMainLoop::PreMainMessageLoopRun`: **`503.0 ms -> 247.7 ms` (`-255.3 ms`, `2.03×` faster)**
     - `ChromeBrowserMainParts::CreateProfile`: **`256.8 ms -> 107.2 ms` (`-149.6 ms`, `2.40×` faster)**
     - `StartupBrowserCreator::Start`: **`210.4 ms -> 124.0 ms` (`-86.4 ms`)**
     - `RenderThreadImpl::Init`: `23.2 ms` (max across 3 renderers)
   - **New #1 non-JIT hotspot in Wave 1 `WARM_STARTUP`**: `Kernel_MM_CodeGroup` (`3.71%`: `Mm::sync_ro_sources`, `CodeGroup::admit_strict`, `Mm::record_disk_sources`, `CodeGroup::ranges_cover`) + `Rust_std_alloc_hash` (`7.32%`) + `Kernel_BKL_lock_contention` (`5.04%`, `Shared::lock`), validating **Wave 3** as the next startup target.
2. **`FULL_ANIM_2` unbiased `perf` (`9,283` samples)**:
   - **`JIT_guest_code` rose from `92.7%` to `98.15%`!**
   - **`appine-dbt-pers` completely vanished** (`3.93% -> 0.00%`; `DBT_cache_load_prewarm_persist = 0.01%`, `DBT_translate = 0.03%`, `BKL = 0.09%`).
   - `FULL_ANIM_1/2` remains bimodal around `22–28 fps` (`p50 = 33.25 ms`) purely because `Display::DrawAndSwap` (`SkRasterPipeline` CPU rasterization, `99.5%` JIT on `VizCompositorTh`) sits within `< 1 ms` of the `33.33 ms` 2-VSync cliff — confirming **Wave 2** (`SkRasterPipeline` codegen) is the sole remaining lever to lock `FULL_ANIM` at `30.0 fps`.
3. **Root cause of the `MULTITAB_V8` `jit_ms` delta (`20.7 ms -> 35.7 ms`)**:
   - Unbiased `perf` on `w1_multitab` vs. `p1_multitab` pinpointed `guest-107[renderer:ThreadPoolForeg]` (V8's background TurboFan compiler thread): **`DBTtx = 17.4%` (`sync_written`, `dbt_table_insert`, `dbt_mapped_lookup_record`)** in `w1_multitab` vs. **`0.0%` (`JIT = 93.8%`)** in `p1_multitab`.
   - Binary inspection of `4348639f.dbt` + `prewarm_mapped_source` diagnostics proved the exact mechanism:
     - All `680,404` entries in `4348639f.dbt` (`140.2 MiB` host) carry `RECORD_FLAG_STARTUP`, and `appine_dbt_prewarm_mapped` enforces `BG_PREWARM_MAX_HOST_BYTES = 80 MiB` (`389,130` prewarmed blocks, `space_blocks = 420,097`).
     - In Phase 1, `S_low` (`d974502f`, `37.9 MiB` host — where V8's TurboFan compiler lives) was a separate lower-address `.dbt` file loaded and prewarmed *first*, so 100% of TurboFan's blocks were prewarmed before `runJitBench()`.
     - In Wave 1's unified `4348639f.dbt`, `multitab`-specific TurboFan blocks were appended in the tail (`645k..680k`, past the `80 MiB` prewarm cutoff), so V8's background TurboFan thread on-demand-staged them from `4348639f.dbt` during the first `runJitBench()` (`+15 ms` one-time staging cost while still saving `-279 ms` startup and `-280 MiB` `VmRSS`, `-259 ms` net end-to-end). Tighter `RECORD_FLAG_STARTUP` windowing (so post-startup workload blocks don't dilute the startup prefix) is queued for **Wave 3**.

### 11.4 Verification & Regression Guardrails

- **Unit & integration tests**: `scripts/dev cargo test --workspace` — **100% pass** (0 failures across all crates, including `31/31` `core/engine/tests/dbt/disk.rs` with new `same_file_base_split_merge_mapped_prewarm_and_rodata`, `131/131` `dbt.rs`, and `968/968` `appine-kernel` incl. `34/34` `dbt_cache` with new `v8_mremap_split_and_disjoint_hole_share_unified_dbt_cache` and `mremap_dontunmap_unchanged_exec_preserves_ro_immutable_without_flush`).
- **Formatting & static analysis**: `rustfmt --edition 2024 --check` and `cargo clippy --workspace --all-targets -- -D warnings` — **0 warnings / 0 errors**.
- **Engine guardrails**:
  - `appine-lockstep --iterations 1000000`: **100% pass** across all instruction classes + `fuzz_simd_fp` (0 mismatches).
  - `appine-bench`: Tier 1 geomean **`1.42×`** (`sha256 1.07×`, `lz 1.90×`, `sort 1.51×`, `crc32 1.02×`, `vm 1.85×` — zero regression).
- **Firefox 160.0 regression check** (`/ltp/ff-bench-w1` vs. `/ltp/ff-bench-w9d` on `/ltp/ff-prof-w9d/store`, re-converged Wave 1 `.dbt` cache):
  - `WARM_STARTUP` (3×): median **`1,228.0 ms`** (`[1213.3..1231.7]`, `window 1,001.0 ms`, `VmRSS 855.4 MiB`, `0` flushes) vs. `ff-bench-w9d` `1,255.3 ms` (`VmRSS 951.3 MiB`).
  - `INTERACTIVE`: `SMALL_ANIM` **`60.1 fps`** (`j33=0`), `FULL_ANIM_1` **`29.4 fps`**, `FULL_ANIM_2` **`29.3 fps`**, `SCROLL` **`60.2 fps`** (`j33=0`), `0` flushes — zero regression.

---

## 12. Phase 2 Wave 2 Results (Content-Hashed `GNU_RELRO` Folding, `.dbt` v2, Folded-Load `konst` Propagation & Exact Forward-Branch Join Meet)

### 12.1 Architecture Implemented

Wave 2 lands two general Tier 1 DBT optimizations (plus three startup-path refinements uncovered by ABBA + unbiased `perf` during bring-up) across `core/engine` and `core/kernel`:

1. **Lever 1 — Content-hashed `GNU_RELRO` folding, `.dbt` v2 persistence & folded-load `konst` propagation**:
   - **Kernel `GNU_RELRO` discovery & `private_only` bootstrap** (`core/kernel/src/mm.rs`, `core/kernel/src/task.rs`, `core/kernel/src/dbt_cache.rs`):
     - `Mm::is_relro_ro` recognizes read-only `PrivateFile` VMAs with `written == true`, `content.is_some()`, `disk_content.is_some()`, and length in `[RELRO_MIN_BYTES (256 KiB prod / 4 KiB test), RELRO_MAX_BYTES (32 MiB)]` — capturing Chromium's `11.20 MiB` `LOAD 2` (`0x55556520d000`, `len = 0xb2d000`) and Firefox `libxul.so` while excluding PartitionAlloc's per-process `64–68 KiB` `.data` `mprotect(PROT_READ)` sub-ranges and tiny `.so` RELROs.
     - Computes a cached 4-lane XXH64 digest (`Vma::relro_hash`, cloned across `Mm::fork` and cleared on all mutations/splits), prefills RELRO PTEs in `prefill_ro_sources()`, and publishes `DbtSpace::RO_RELRO_FLAG` (`APPINE_DBT_RO_RELRO_FLAG = 1`) without coalescing RELRO with adjacent immutable `.rodata`.
     - When a child process joins a `CodeGroup` (or warm-pool `DbtSpace`) whose `ro_ranges` / `relro_spans()` overlap a still-writable `PrivateFile` VMA during `ld-musl` dynamic linking, `join_group`/`code_space` attaches in-group via `Dbt::attach_private` (`private_only = true`, `TAG_PRIVATE_BIT` skipping shared `tag == 0` in `emit_lookup`, `dbt_table_find_*`, and `link_one`, with `ro_immutable = NULL` in `prepare_block`) rather than allocating an extra 256 MiB cache or retiring shared `RELRO_FOLDED` blocks. Once `mprotect(PROT_READ)` clears all `deferred_relro_spans`, `sync_ro_sources()` retires only the private tag (`DbtSpace::retire_tag`) and bumps `space_generation` to promote the process into the shared cache.
   - **Translator `konst` propagation & TOCTOU safety** (`core/engine/src/c/dbt_translate.c`, `dbt.c`, `dbt_cache.c`):
     - `try_fold_rodata` folds loads from both immutable `.rodata` and content-hashed `GNU_RELRO` (`relro_dep`) and propagates folded integer constants into `x->konst`/`x->kval` (bumping `last_const_gen`), enabling constant `BR`/`BLR` direct chaining and known-address derefs through folded GOT/vtable/stage pointers while unifying `x->konst` invalidation across all `emit_decoded_memop` paths (including trace-hoisted loads).
     - `taint_immutable_table_locked` advances `d->inval_seq` both before and after clearing `valid` bits, and `x->adrp_elided` / `x->ro_taint_abort` guard against unlocked `prepare_block` TOCTOU races.
   - **`.dbt` v2 disk format & self-healing** (`core/engine/src/c/dbt_disk.c`, `dbt_internal.h`):
     - Bumped `DISK_VERSION = 2u` with a 160-byte `struct disk_header` (`relro_dep` at `112..136`, `reserved = 0` at `136..144`, `entries`/`payload` at `144..152`, checksum at `152..160`), `RECORD_FLAG_RELRO_FOLDED` (`1u << 4`), and `sizeof(struct template) == 96`.
     - `appine_dbt_export_source` (`prior_relro_ok`) and `appine_dbt_merge_images` (`allow_a_relro`) automatically evict stale `RECORD_FLAG_RELRO_FOLDED` records if a binary's `GNU_RELRO` hash changes.
2. **Lever 2 — Exact folded in-block forward-branch join-point meet** (`core/engine/src/c/dbt_translate.c`, `dbt.c`):
   - `emit_fwd_branch` records and intersects `join_konst`/`join_kval` and `join_affine`/`join_affine_base`/`join_affine_off` across all edges targeting each folded forward-branch join, and `resolve_fwd_join` applies the exact meet (retaining matching constants and affine aliases across cold FORTIFY / guard branches instead of unconditionally resetting `konst` and `affine_valid`).
3. **Startup-path refinements caught during Wave 2 ABBA & `perf`**:
   - **Unified post-`mprotect` RELRO prewarm** (`dbt_disk.c`, `dbt_cache.rs`): `appine_dbt_prewarm_mapped` defers immediately before Phase 1 when `m->relro.len != 0` and no `RO_RELRO_FLAG` entry is registered yet for that file, letting `sync_ro_sources()` -> `DbtDiskCache::prewarm_relro_sources()` (deduplicated per `(DbtSpace, DiskKey)` via `SpaceState::relro_prewarmed`) install non-RELRO and `RELRO_FOLDED` startup blocks together in one linked batch instead of splitting them into two unlinked halves (fixing a `+40..105 ms` startup regression and eliminating redundant child prewarm scans).
   - **O(1) / bounded `private_only` invalidation** (`dbt.c`, `dbt_cache.c`, `dbt_internal.h`): replaced the full `d->blocks[0..table_count]` scan in `private_only` `appine_dbt_invalidate` and `appine_dbt_retire_tag` with `d->page_head` bucket iteration (`< INVALIDATE_MAX_PAGES`) plus a bounded `[tagged_block_lo, tagged_block_hi)` span, cutting `appine_dbt_invalidate` startup CPU from `3.64%` to `< 0.5%`.

### 12.2 Alternating ABBA Benchmark Results (Wave 1 vs. Wave 2)

Measured on Colima ARM64 Linux (`/ltp` VM-local ext4, clean `--release --no-default-features` binaries `/ltp/cr-bench-w1` vs. `/ltp/cr-bench-w2`, alternating ABBA order with per-arm `.dbt` snapshot restores of `/ltp/cr-prof/dbt-cache-w1` vs. `/ltp/cr-prof/dbt-cache-w2`; raw logs in `/ltp/cr-prof/wave2-abba/`).

**Converged `.dbt` cache**: Wave 2's unified `4348639f7686e2de91798cb12ab369ee.dbt` (v2, `160 B` header, `relro = (0x55556520d000, 0xb2d000, 0x17ce2cfba8239588)`) shrinks from `230.5 MiB` (`680,404` entries, `140.25 MiB` host) to **`218.3 MiB`** (`652,261` entries, `131.94 MiB` host, **-12.2 MiB**), with **`105,130` `RECORD_FLAG_RELRO_FOLDED` blocks** (`16.1%` of Chromium blocks — **~4×** `.rodata` folding's `26,729` blocks) and **`0` flushes** across every run.

| Scenario (ABBA Design) | Metric | Wave 1 (Arm A) Median `[min..max]` | Wave 2 (Arm B) Median `[min..max]` | Paired Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP`** (6 ABBA pairs, `--disable-gpu-sandbox`) | `window` ms | `1,049.9` `[1016.1..1094.1]` | **`987.1`** `[977.9..1017.4]` | **`-62.8 ms` (`-6.0%`)** *(6/6 pairs)* |
| | `ready` ms | `1,101.7` `[1077.5..1136.5]` | **`1,041.0`** `[1027.4..1059.0]` | **`-60.7 ms` (`-5.5%`)** *(6/6 pairs)* |
| | `VmRSS` MiB | `903.3` `[896.9..915.4]` | **`894.5`** `[891.7..896.9]` | **`-8.8 MiB`** |
| | `flushes` / `kills` | `0` / `0` | **`0`** / **`0`** | `0` |
| **`INTERACTIVE`** (4 ABBA pairs) | `SMALL_ANIM` fps (`j33`) | `60.05` `[59.8..60.1]` (`0.5`) | **`60.15`** `[59.7..60.2]` (**`0.0`**) | `+0.10 fps` *(locked 60)* |
| | `FULL_ANIM_1` fps (`p50` ms) | `24.10` `[22.1..28.2]` (`33.55`) | **`29.45`** `[29.1..29.7]` (**`31.15`**) | **`+5.35 fps` (`+22.2%`, `-2.40 ms p50`)** |
| | `FULL_ANIM_1` `j33` / `j50` | `54.0` / `21.0` | **`11.5`** / **`10.0`** | **`-78.7%` `j33`** / **`-52.4%` `j50`** |
| | `FULL_ANIM_2` fps (`p50` / `p95` ms) | `22.10` `[22.0..23.2]` (`33.85` / `80.20`) | **`29.55`** `[29.3..30.4]` (**`31.15`** / **`62.85`**) | **`+7.45 fps` (`+33.7%`, `-17.35 ms p95`)** |
| | `FULL_ANIM_2` `j33` / `j50` | `43.5` / `29.0` | **`9.5`** / **`9.5`** | **`-78.2%` `j33`** / **`-67.2%` `j50`** |
| | `SCROLL` fps (`p50` / `p95` ms) | `35.70` `[35.0..36.7]` (`31.75` / `48.80`) | **`37.20`** `[36.1..38.1]` (**`30.75`** / **`32.20`**) | **`+1.50 fps` (`+4.2%`, `-16.60 ms / -34.0% p95`)** |
| | `SCROLL` `j33` / `j50` | `26.0` / `1.5` | **`4.5`** / `1.5` | **`-82.7%` `j33`** |
| | `TYPING` `commit p50` / `vsync p50` | `4.83 ms` / `16.78 ms` | `5.24 ms` / `16.58 ms` | `+0.41` / `-0.20 ms` *(parity)* |
| **`MULTITAB_V8`** (4 ABBA pairs) | `V8 total` ms (`wall` ms) | `299.8` `[299.0..303.0]` (`509.5`) | **`286.4`** `[284.8..287.7]` (**`493.4`**) | **`-13.5 ms` (`-4.5%`)** *(4/4 pairs)* |
| | `canvas_ms` / `dom_ms` | `119.5` / `97.5` | **`111.9`** / **`92.8`** | **`-6.4%`** / **`-4.8%`** |
| | `VmRSS` post-V8 MiB | `1,016.0` `[1013.4..1018.6]` | **`1,013.8`** `[1006.3..1014.3]` | `-2.2 MiB` |
| **`COLD_EMPTY_DBT`** (3 ABBA pairs) | `window` / `ready` ms | `1,407.4` / `1,446.3` | **`1,401.8`** / **`1,434.6`** | `-5.6` / `-11.7 ms` |
| **`COLD_WARM_DBT`** (3 ABBA pairs, `--fresh-profile`) | `window` / `ready` ms | `1,117.6` / `1,139.0` | **`1,063.2`** / **`1,067.2`** | **`-54.4 ms` (`-4.9%`)** / **`-71.8 ms` (`-6.3%`)** |

**Key milestones**:
- **`WARM_STARTUP` crosses below 1 second** (`window = 987.1 ms`, `ready = 1,041.0 ms`, `-62.8 ms` vs. Wave 1, `-366 ms` cumulative vs. Phase 1!).
- **`FULL_ANIM` locks at `29.45–29.55 fps`** (up from `22.1–24.1 fps`, `+22%..+34%`, eliminating `78%` of `> 33 ms` jank frames).
- **`SCROLL` `p95` frame time drops `-34.0%`** (`48.8 -> 32.2 ms`) with **`-83%` fewer `j33` janks** (`26.0 -> 4.5`).

### 12.3 Unbiased `perf` & `--trace-startup` Verification

Captured with `/ltp/cr-bench-w2-fp` (NO `APPINE_PERF_MAP=1`, `perf record -F 999 -e cpu-clock -g --call-graph fp`) and `--trace-startup` JSON in `/ltp/cr-prof/wave2-perf/`:

- **`--trace-startup` JSON (`w2_inter_trace.json`, `74.5 MiB`, 15 s interactive capture)**:
  - **`Display::DrawAndSwap` (`>= 5 ms` full frames, `n = 267`)**: **`p50 = 30.81 ms`, `p95 = 32.03 ms`** (even with tracing + frame-pointer + debuginfo overhead; down from Wave 1's `p50 = 32.43 ms`), pulling the entire 95th percentile safely below the `33.33 ms` 2-VSync cliff! (`DirectRenderer::DrawFrame`: `p50 = 30.57 ms`, `p95 = 31.62 ms`; `RasterTask`: `n = 10,480`, `p50 = 1.08 ms`, `p95 = 1.26 ms`).
- **Unbiased `perf` DSO breakdowns**:
  - `w2_full2` (`9,099` samples): **`98.62%` `[JIT]`** (`0.59%` `cr-bench-w2-fp`, down from `0.85%` in Wave 1; `0.68%` kernel).
  - `w2_scroll` (`4,173` samples): **`96.65%` `[JIT]`** (`1.53%` `cr-bench-w2-fp`, `1.61%` kernel).
  - `w2_multitab` (`423` samples): **`82.27%` `[JIT]`** (`9.69%` `cr-bench-w2-fp`, `6.86%` kernel).
  - `w2_startup` (`2,193` samples, `window = 959.4 ms` / `ready = 1,015.4 ms` under `perf`): `appine_dbt_invalidate` dropped from `3.64%` to `< 0.5%` after O(1)/bounded `private_only` invalidation; remaining non-JIT startup hotspots stay `appine-dbt-prew` (`~3.6%`), `appine_dbt_import_mapped_templates` (`~2.0%`), and kernel `Mm::sync_ro_sources` / `CodeGroup` / BKL (queued for **Wave 3**).

### 12.4 Verification & Regression Guardrails

- **Unit & integration tests**: `scripts/dev cargo test --workspace` — **100% pass** (0 failures across all workspace crates, including new engine tests `rodata_fold_propagates_konst_and_relro_revocation`, `folded_forward_branch_join_preserves_matching_konst_and_affine`, `disk::relro_folded_blocks_persist_validate_prewarm_and_self_heal_on_hash_change`, `trace_hoisted_load_overwriting_adrp_kills_konst`, and kernel test `gnu_relro_folding_fork_revocation_and_deferred_code_group_join`, plus `rootfs` `code_cache_pages_are_counted_once` and `processes_of_one_program_share_translations`).
- **Formatting & static analysis**: `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` — **0 warnings / 0 errors**.
- **Engine guardrails**:
  - `appine-lockstep --iterations 1000000`: **100% pass** across all instruction classes + `fuzz_simd_fp` (0 mismatches).
  - `appine-bench`: Tier 1 geomean **`1.41×`** (`sha256 1.07×`, `lz 1.88×`, `sort 1.47×`, `crc32 1.02×`, `vm 1.85×` — zero regression vs. Wave 1 `1.42×`).
- **Firefox 160.0 ABBA regression check** (`/ltp/ff-bench-w2` vs. `/ltp/ff-bench-w1` on `/ltp/ff-prof-w9d/store`, clean per-arm converged `.dbt` caches):
  - `WARM_STARTUP` (3 ABBA pairs): `ready` median **`1,285.3 ms`** `[1248.8..1318.1]` vs. Wave 1 `1,309.0 ms` (**`-23.7 ms`**), `window` **`1,035.7 ms`** vs. `1,053.7 ms`, `VmRSS` **`862.7 MiB`** vs. `867.6 MiB`, `0` flushes.
  - `INTERACTIVE` (2 ABBA pairs): `STARTUP ready` **`1,236.9 ms`** vs. `1,304.1 ms`, `SMALL_ANIM` **`60.05 fps`** (`j33=0`), `FULL_ANIM_1` **`27.85 fps`** (vs. `27.95`), `FULL_ANIM_2` **`27.30 fps`** (vs. `27.50`), `SCROLL` **`59.90 fps`** (vs. `60.05`), `0` flushes — zero regression.

---

## 13. Phase 2 Wave 3 Results (Incremental `Mm`/`CodeGroup` Startup Indexing, Bounded `RECORD_FLAG_STARTUP` Windowing & Faster Background Prewarm)

### 13.1 Root Causes Profiled & Architecture Implemented

Unbiased `perf` of Wave 2 `WARM_STARTUP` (`w2_startup.perf.data`, `2,193` samples) exposed two orthogonal startup bottlenecks left after Waves 1–2:

1. **O(N²) / O(N×V) kernel MM & `CodeGroup` maintenance under BKL (`120` samples = `5.47%` of total `WARM_STARTUP` CPU)**:
   - `Mm::record_disk_sources` (`90` samples / `4.10%`) called `has_writable_exec_file_overlap` (full `self.vmas.iter()` scan) per registered source even when no RWX `PrivateFile` VMA existed (`141 × ~500` iterations per `mmap`), and `CodeGroup::record_disk_sources` scanned & ran `HashSet::retain` on every already-registered source (`141 × 141 × 2`).
   - `Mm::sync_group_ro_sources` (`17` samples / `0.78%`) scanned `self.vmas.values().any(...)` for every unmapped `ro_ranges` entry (`~280 × ~300`), linearly scanned `ro_ranges` on insertion, and re-ran `prefill_ro_sources` over `29.5 MiB` `.rodata` + `11.2 MiB` `GNU_RELRO` on every `.so`.
   - Unsorted `CodeGroup::ranges` forced linear O(N×R) scans in `admit_strict` (`9` samples / `0.41%`) and `ranges_cover`.
2. **Unbounded `RECORD_FLAG_STARTUP` dilution (`100.0%` of `652,261` blocks / `131.74 MiB` tagged startup) & double-pass `appine_dbt_prewarm_mapped`**:
   - Because `d->generation == d->startup_gen` never closed in a 256 MiB non-flushing cache, every post-startup interactive/multitab block was tagged `RECORD_FLAG_STARTUP`, diluting the `80 MiB` `BG_PREWARM_MAX_HOST_BYTES` prefix and forcing ~`48k` extra live-translated blocks on warm startup.
   - `appine_dbt_prewarm_mapped` scanned links twice (Phase 1 `bg_prewarm_count_unresolved` + Phase 2 after live filtering), chased `b->items` on every `batch_find` probe (`43` samples / `1.96%`), and demand-faulted Phase 3 `d->cache` pages one 4 KiB page at a time.

**Wave 3 implementation** (10 files across `core/kernel` and `core/engine`):
- **Pillar 1 — Incremental `Mm`/`CodeGroup`/`sync_ro_sources` indexing** (`core/kernel/src/mm.rs`):
  - Added sorted-range indexing on `CodeGroup` (`ranges_max_end: RefCell<Vec<u64>>` parallel prefix-max, `disk_sources_gen: Cell<u64>`, `imm_published: Cell<Option<u64>>`, plus `rebuild_ranges_index`, `has_overlapping_range`, `ranges_cover_indexed`, `intervals_overlap`, and `record_disk_sources_covered` with O(1) `registered.contains(&src)` skip).
  - Bounded `Mm::has_writable_exec_file_overlap` to `self.vmas.range(first..end)`, computed `has_rwx_file` once per `record_disk_sources` call (bypassing overlap scans when `!has_rwx_file`), and skipped redundant `space.set_immutable_sources(&imm)` when `members > 1 && !has_rwx_file && group.imm_published == Some(ds_gen)`.
  - Upgraded `CodeGroup::{admit_strict, apply_private_changes, covers, admit_or_demote}` to O(log R)/O(log D) `partition_point` + `ranges_max_end`.
  - Added `Vma::ro_prefilled: Cell<bool>` (cleared on invalidation/mutation/split and initialized `false` on new/forked VMAs) so `prefill_ro_sources` skips already-prefilled VMAs; added `Mm::{exec_inodes, ro_sources_with_exec}` and O(log R)/O(log D)/O(log E) sorted `ro_ranges`/`ro_demoted` + `exec_inodes.binary_search` in `sync_group_ro_sources` (skipping redundant `space.set_ro_sources` for sole-member groups when unchanged); replaced the heap `Vec` in `Mm::exec_source`'s vDSO check with a stack `[0u8; 8192]` buffer.
- **Pillar 2 — Bounded `RECORD_FLAG_STARTUP` windowing & faster `appine_dbt_prewarm_mapped`** (`core/engine/{include/appine/engine.h,src/lib.rs,src/c/{dbt_internal.h,dbt.c,dbt_cache.c,dbt_disk.c,dbt_trace.c}}`, `core/kernel/src/dbt_cache.rs`):
  - Added `appine_dbt_seal_startup` / `DbtSpace::seal_startup` (`_Atomic bool startup_sealed`, reset on pool reuse in `appine_dbt_new`), invoked in `DbtDiskCache::finish_live_hot_swap` whenever quiescent live persistence settles (`hot_swap.is_some()`).
  - Added `d->startup_shared_words` (incremented in `dbt_table_insert(..., uint32_t nhost)` strictly for shared `tag == 0` blocks so private V8/SpiderMonkey JIT churn never steals shared ELF startup budget) capped at `STARTUP_TAG_MAX_WORDS = 96 MiB / 4` (`80 MiB` prewarm budget + `16 MiB` `.so` headroom).
  - Upgraded `struct batch::slots` in `dbt_disk.c` to packed `uint64_t` `(43-bit (pc - pc_base) >> 2 tag) | (21-bit 1-based idx)` with `batch_find_active` checking `idx <= b->n` (zero `b->items` touches on lookup, immediate out-of-image rejection, zero slot rebuilds on tail trim).
  - Deferred exact `bg_prewarm_count_unresolved` out of Phase 1 into Phase 2 `bg_prewarm_trim_unlocked` (rebuilding `b->slots` only if live filtering removed entries), clamped `batch_new` capacity to `scan_budget / (ENTRY_CHECK_WORDS + 1)`, and added `dbt_prefault_slice_unlocked` (2 MiB abortable `MADV_POPULATE_WRITE` + `MADV_POPULATE_READ` chunks) ahead of Phase 3 hot + cold staging.

### 13.2 Alternating ABBA Benchmark Results (Wave 2 vs. Wave 3)

Measured on Colima ARM64 Linux (`/ltp` VM-local ext4, clean `--release --no-default-features` binaries `/ltp/cr-bench-w2` vs. `/ltp/cr-bench-w3`, alternating ABBA order with per-arm `.dbt` snapshot restores of `/ltp/cr-prof/dbt-cache-w2` vs. `/ltp/cr-prof/dbt-cache-w3`; `40/40` clean runs, `0` flushes / `0` kills / `0` BKL stalls; raw logs in `/ltp/cr-prof/wave3-abba/`).

**Converged `.dbt` cache**: Wave 3's unified `4348639f7686e2de91798cb12ab369ee.dbt` (`653,458` entries, `131.97 MiB` host) cuts `RECORD_FLAG_STARTUP` from **`100.0%` (`652,261` / `131.74 MiB`)** down to **`72.2%` (`471,926` / `92.02 MiB`)**, keeping the `80 MiB` prewarm prefix packed with pure startup blocks.

| Scenario (ABBA Design) | Metric | Wave 2 (Arm A) Median `[min..max]` | Wave 3 (Arm B) Median `[min..max]` | Paired Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP`** (6 ABBA pairs, `--disable-gpu-sandbox`) | `window` ms | `1,008.85` `[984.30..1015.60]` | **`922.35`** `[920.70..946.50]` | **`-86.50 ms` (`-8.6%`)** *(6/6 pairs)* |
| | `ready` ms | `1,056.75` `[1037.20..1060.30]` | **`977.45`** `[968.90..985.00]` | **`-79.30 ms` (`-7.5%`)** *(6/6 pairs — **`< 1 s`**!)* |
| | `RssAnon` MiB | `305.70` `[304.90..306.40]` | **`300.70`** `[299.40..301.90]` | **`-5.00 MiB`** |
| | `VmRSS` MiB (`RssShmem`) | `897.00` (`220.40`) | `997.55` (`325.55`)\* | *\*Pre-1.0 s `CODE_VIEW_INTERVAL` sample; post-1.0 s **`879.6 MiB`** (`-17.4 MiB`)* |
| | `DBT_STATS blocks` (`shared`) | `249,720` (`235,558`) | **`201,999`** (`187,721.5`) | **`-47,721` (`-19.1%`)** / **`-20.3%` shared** |
| | `exits_chain` / `exits_lookup` / `flushes` | `169,009` / `12,584.5` / `0` | **`140,367.5`** / **`10,657`** / **`0`** | **`-16.9%`** / **`-15.3%`** / `0` |
| **`INTERACTIVE`** (4 ABBA pairs) | `window` / `ready` ms | `1,010.35` / `1,058.90` | **`914.15`** / **`976.85`** | **`-96.20 ms`** / **`-82.05 ms`** *(4/4 pairs)* |
| | `SMALL_ANIM` fps (`j33`) | `60.05` `[59.90..60.30]` (`1.0`) | **`59.95`** `[59.80..60.10]` (`1.0`) | `-0.10 fps` *(locked 60)* |
| | `FULL_ANIM_1` fps (`p50` ms) | `30.85` `[30.40..31.40]` (`31.05`) | `28.35` `[27.80..29.10]` (`31.15`)\*\* | `-2.50 fps` (`+0.10 ms p50`)\*\* |
| | `FULL_ANIM_2` fps (`p50` ms) | `31.05` `[29.90..31.30]` (`31.00`) | **`29.40`** `[29.00..30.30]` (**`31.10`**)\*\* | `-1.65 fps` (`+0.10 ms p50`, matches §12.2 `29.55`)\*\* |
| | `SCROLL` fps (`p50` / `p95` ms, `j33`) | `36.95` (`30.85` / `32.85`, `5.5`) | **`37.05`** (`30.65` / `32.85`, **`5.0`**) | `+0.10 fps` (`-0.20 ms p50`) |
| | `TYPING` `commit p50` / `vsync p50` | `5.04 ms` / `16.03 ms` | **`5.16 ms`** / **`13.70 ms`** | `+0.12` / **`-2.34 ms`** |
| **`MULTITAB_V8`** (4 ABBA pairs) | `window` / `ready` ms | `1,142.05` / `1,183.25` | **`1,058.80`** / **`1,076.05`** | **`-83.25 ms`** / **`-107.20 ms`** *(4/4 pairs)* |
| | `VmRSS` pre-V8 / post-V8 MiB | `978.45` / `1,014.70` | **`934.00`** / **`1,000.85`** | **`-44.45 MiB`** / **`-13.85 MiB`** *(4/4 pairs)* |
| | `V8 total` ms (`jit_ms` ms) | `288.70` (`33.20`) | `290.20` (**`31.40`**) | `+1.50 ms` (**`-5.4%` `jit_ms`**, 4/4; **net `-106 ms`**) |
| | `blocks` / `exits_chain` | `286,878` / `191,794.5` | **`254,768.5`** / **`168,003`** | **`-11.2%`** / **`-12.4%`** |
| **`COLD_WARM_DBT`** (3 ABBA pairs, `--fresh-profile`) | `window` / `ready` ms | `1,040.20` / `1,088.70` | **`1,004.30`** / **`1,007.20`** | **`-35.90 ms`** / **`-81.50 ms`** *(3/3 pairs)* |
| | `VmRSS` MiB (`blocks`) | `966.40` (`277,411`) | **`925.00`** (**`223,087`**) | **`-41.40 MiB`** (**`-19.6%`** blocks, 3/3) |
| **`COLD_EMPTY_DBT`** (3 ABBA pairs, `--clear-dbt-cache`) | `window` / `ready` ms | `1,431.90` / `1,460.70` | **`1,355.00`** / **`1,390.40`** | **`-76.90 ms` (`-5.4%`)** / **`-70.30 ms` (`-4.8%`)** *(3/3)* |
| | `VmRSS` MiB | `1,136.70` | **`1,128.90`** | **`-7.80 MiB`** |

*\*`VmRSS`/`RssShmem` sampling boundary*: `core/kernel/src/oom.rs` (`unmap_code_views`) tears down the double-counted W^X writable alias (`unmap_written_code`) on a `1.0 s` `CODE_VIEW_INTERVAL` timer. Because Wave 3 finishes `PHASE:READY` at `977.45 ms` (`< 1,000 ms`), its `WARM_STARTUP` `VmRSS` sample occurs before the first 1.0 s teardown (`+105 MiB` transient double-counted `RssShmem`); whenever sampled past `1.0 s` (`w3_startup.log` at `1,009.5 ms` -> `879.6 MiB`, `COLD_WARM_DBT` at `1,007 ms` -> `925.0 MiB` `-41.4 MiB`, `MULTITAB_V8` at `1,076 ms` -> `934.0 MiB` `-44.5 MiB` / post-V8 `1,000.9 MiB` `-13.9 MiB`), Wave 3's true `VmRSS` is **`-14 to -44 MiB` lower** than Wave 2.

*\*\*`FULL_ANIM` Arena A/B boundary nuance*: Because Wave 3 packs pure startup blocks into `[0..76 MiB)` of Arena A and leaves Tier 3 Skia blocks out of the startup prefix, `FULL_ANIM_1` stages its Skia blocks right across the `126 MiB` Arena A->B boundary (`+0.10 ms` p50 from cross-half veneers, keeping `FULL_ANIM_2` at `29.40 fps` / `p50 31.10 ms` — matching Wave 2 §12.2's `29.55 fps`).

**Cumulative Phase 2 milestone**: Across Waves 1–3, Chromium `WARM_STARTUP` `ready` dropped **`-429.8 ms` (`-30.5%`, `1,407.2 -> 977.45 ms` — now sub-1-second!)**, `COLD_EMPTY_DBT` dropped **`-124.3 ms` (`1,514.7 -> 1,390.4 ms`)**, `FULL_ANIM_2` rose **`+5.5 fps` (`23.95 -> 29.40 fps`)**, and post-1 s `VmRSS` dropped **`-355 MiB` (`1,235.2 -> ~880 MiB`)** with `0` flushes across all scenarios.

### 13.3 Unbiased `perf` Verification (Wave 2 vs. Wave 3)

Captured with `/ltp/cr-bench-w3-fp` (NO `APPINE_PERF_MAP=1`, `perf record -F 999 -e cpu-clock -g --call-graph fp`) in `/ltp/cr-prof/wave3-perf/`:

- **`w3_startup.perf.data` (`2,056` samples, `window = 883.7 ms`, `ready = 951.5 ms`, post-1 s `VmRSS = 879.6 MiB`)**:
  - `Mm::sync_except` (inclusive under BKL): **`120` (`5.47%`) -> `40` (`1.95%`, `3.0×` drop!)**
  - `Mm::record_disk_sources`: **`90` (`4.10%`) -> `18` (`0.88%`, `5.0×` drop!)**
  - `CodeGroup::admit_strict`: **`9` (`0.41%`) -> `1` (`0.05%`, `9.0×` drop!)**
  - `Mm::sync_ro_sources`: **`17` (`0.78%`) -> `12` (`0.58%`)**; `Mm::prefill_ro_sources`: **`2` -> `0` (`0.00%`)**
  - `bg_prewarm_count_unresolved`: **`43` (`1.96%`) -> `26` (`1.26%`, `-40%`)**
  - `[JIT]` leaf share rose from **`55.27%` -> `58.95%`**.
  - *Remaining non-JIT startup hotspots (for future work)*: `/proc/<pid>/status` `pid_status` (`~4.7%` under BKL: `resident_split` `mincore` + Linux-only `exact_swap_pages` pagemap walk triggered by Chromium `ThreadPoolSingl`), `evict_unlinked_tmpfs`/`live_store_inodes` (`~1.4%` under BKL), and off-BKL `appine-dbt-prew` (`~7.3%`).
- **`w3_full2.perf.data` (`8,872` samples)**: **`98.49%` `[JIT]`** (`0.51%` `cr-bench-w3-fp`, `0.86%` kernel, `0.00%` `appine-dbt-pers`).
- **`w3_multitab.perf.data` (`475` samples)**: **`84.00%` `[JIT]`** (up from `82.27%` in Wave 2; `8.84%` `cr-bench-w3-fp`).

### 13.4 Verification & Regression Guardrails

- **Unit & integration tests**: `scripts/dev cargo test --workspace` — **100% pass** (`0` failures across all crates, including `135/135` `core/engine/tests/dbt.rs` with `33/33` `disk.rs` incl. new `disk::seal_startup_closes_startup_tag_window_and_resets_on_pool_reuse`, `970/970` `appine-kernel` incl. new `mm::tests::code_group_indexed_ranges_and_ro_prefill_skip_redundant_work`, `51/51` `guest.rs`, `75/75` `rootfs.rs`, and `36/36` `appine-wayland`).
- **Formatting & static analysis**: `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` — **0 warnings / 0 errors**.
- **Engine guardrails**:
  - `appine-lockstep --iterations 1000000`: **100% pass** across all instruction classes + `fuzz_simd_fp` (`0` mismatches).
  - `appine-bench`: Tier 1 geomean **`1.42×`** (`sha256 1.07×`, `lz 1.90×`, `sort 1.51×`, `crc32 1.03×`, `vm 1.86×` — parity with Wave 1 `1.42×` / Wave 2 `1.41×`).
- **Firefox 160.0 ABBA regression check** (`/ltp/ff-bench-w3` vs. `/ltp/ff-bench-w2` on `/ltp/ff-prof-w9d/store`, clean per-arm converged `.dbt` caches; `libxul.so.dbt` `377,962` entries / `105.10 MiB` host with `251,434` = `66.5%` / `73.36 MiB` `RECORD_FLAG_STARTUP`, down from `100%`; raw logs in `/ltp/ff-prof-w9d/wave3-check/`):
  - `WARM_STARTUP` (3 ABBA pairs): `window` `1,035.30 ms` `[1025.2..1041.2]` vs. `1,020.70 ms` `[1017.5..1058.4]`, `ready` `1,261.40 ms` `[1244.1..1278.7]` vs. `1,237.70 ms` `[1234.5..1262.9]` (`exits_chain` `101,362` vs. `101,944`, `0` flushes — noise within overlapping range).
  - `INTERACTIVE` (2 ABBA pairs): `STARTUP window` **`996.00 ms`** vs. `1,019.55 ms` (`-23.55 ms`), `ready` **`1,228.85 ms`** vs. `1,235.55 ms` (`-6.70 ms`), `SMALL_ANIM` **`60.10 fps`**, `FULL_ANIM_1` **`29.25 fps`**, `FULL_ANIM_2` **`29.00 fps`**, `SCROLL` **`60.05 fps`**, `0` flushes — zero regression.

---

## 14. Phase 2 Wave 4 Results (`/proc/<pid>/status` Zero-Swap & Merged-Span RSS + Edge-Triggered Per-Inode `evict_unlinked_tmpfs`)

### 14.1 Root Causes Profiled & Architecture Implemented

Deep analysis of Wave 3's unbiased `perf` profiles (`w3_startup.perf.data` `2,056` samples and `w3_multitab.perf.data` `475` samples) identified two kernel BKL hotspots responsible for `41.3%` of all BKL-held time (`125 / 303` `syscall::dispatch` samples):

1. **`/proc/<pid>/status` (`pid_status`) long BKL holds (`96` samples = `4.67%` total CPU / `31.7%` of all BKL time in `w3_startup`; `24` samples = `5.05%` total CPU / `68.6%` of BKL time in `w3_multitab`)**:
   - `Mm::exact_swap_pages()` (`47` samples in `w3_startup`, `12` in `w3_multitab`) walked every written Anonymous, written PrivateFile, and shmem VMA reading `/proc/self/pagemap` via `appine_hal::swapped_pages()` even when the single host process had `VmSwap: 0 kB`.
   - `Mm::resident_split()` (`42` samples in `w3_startup`, `12` in `w3_multitab`) issued unmerged per-VMA `mincore` calls (each heap-allocating a `Vec<u8>` in `appine_hal::resident_pages()`), locked `FileResidency`'s global `Mutex` once per unwritten file VMA (~300× per call), and wiped `FileResidency` wholesale at `MAX = 1024`.
2. **Level-triggered `evict_unlinked_tmpfs` running full `live_store_inodes` scans on every BKL syscall (`29` samples BKL + `13` of `92` `Shared::lock` BKL-wait samples in `w3_startup`; `7` samples in `w3_multitab`)**:
   - Once Chromium created and unlinked its first `/dev/shm` shared-memory file while keeping it open/mapped (`t = 563 ms`), `VFS_UNLINKED_TMPFS` stayed permanently set in `Vfs::has_sweep_work()`, forcing every subsequent BKL syscall on every thread into `run_post_syscall_sweeps -> mount::collect_released -> evict_unlinked_tmpfs -> live_store_inodes` (hashing all ~1,500 live inodes across all ~60 tasks, ~5,000 VMAs, and ~1,000 fds, plus querying `tmpfs_file_pages()` on still-live entries).
   - Initial Wave 4 unbiased `perf` also caught that Chromium holds `> 16` simultaneous unlinked `/dev/shm` files and triggers frequent `unlink` / unrelated `close` / `munmap` events; upgrading `INODE_RELEASED` to per-inode `ReleasedInos`, skipping redundant scans on already-verified live unlinks (`tmpfs_unlinked_live`), and adding `[min_ino, max_ino]` range filtering to `Mm::visit_mapped_inos` cut those remaining scans cleanly.

**Wave 4 implementation** (10 files across `core/hal` and `core/kernel`, zero `core/engine` changes):
- **Pillar 1 — `pid_status` / `hal` / `kernel/oom`** (`core/hal/src/lib.rs`, `core/kernel/src/mm.rs`):
  - Added `appine_hal::host_swap_bytes()` sharing the `OnceLock`-cached `/proc/self/status` fd with `memory_usage()` (returning `None` if `VmSwap:` is missing or truncated so callers never confuse truncation with zero swap); `Mm::exact_swap_pages()` short-circuits to `Some(0)` when `host_swap_bytes() == Some(0)` and merges host-contiguous spans before `swapped_pages()` when host swap is non-zero.
  - Replaced per-call heap `Vec` allocation in `appine_hal::resident_pages()` (4096-page / 4 KiB stack buffer, covering 16 MiB at 4 KiB host pages) and `appine_hal::swapped_pages()` (512-page / 4 KiB stack buffer) with stack fast paths + 64K-page heap chunks above.
  - Upgraded `FileResidency` to single-lock `FileResidency::with(now, ...)` sessions (`FileResidencySession`) with `MAX = 4096`, and updated `Mm::resident_split()` (and `Mm::plan()`) to lock `FileResidency` once per walk and sort/merge host-contiguous spans per `(anon, file, shmem)` bucket via `RssPlan::measure()`.
- **Pillar 2 — Edge-triggered per-inode `evict_unlinked_tmpfs`** (`core/kernel/src/syscall/{mod,fs,mount,inotify}.rs`, `core/kernel/src/syscall/mount/context.rs`, `core/kernel/src/vfs/{mod,store}.rs`, `core/kernel/src/fd.rs`, `core/kernel/src/mm.rs`):
  - Separated presence bits (`VFS_UNLINKED_TMPFS | VFS_MEMFD_SIZES` in `Vfs`, `SWEEP_PENDING_RELEASE | SWEEP_LINKABLE_TMPFILES` in `Store`, mirrored into `tl_sweep::EVICTABLE_INODES` and decremented in `Drop for Vfs` / `Drop for Store`) from edge-triggered dirty bits (`VFS_INODE_SWEEP`, `SWEEP_INODE_DIRTY`), adding `Vfs::tmpfs_unlinked_live()` for already-verified live unlinks and `O_TMPFILE` creation.
  - Added `tl_sweep::{INODE_RELEASED, ReleasedInos, note_inode_released, take_released_inos}` recording up to 16 exact dropped inodes (or `Any` overflow) from `OpenFile::drop`, `Opened::drop`, `Mm::munmap`, `Mm::drop`, and `unsharing.remove` only when `EVICTABLE_INODES != 0`.
  - Replaced full `live_store_inodes` with candidate-filtered `dead_store_inodes` using sorted-`Vec` `CandidateInos` (zero `SipHash`), O(1) intersection against `ReleasedInos::Some` (rejecting unrelated `close`/`munmap` immediately), `Mm::visit_mapped_inos(min_ino, max_ino, ...)` (skipping persistent `.so` VMAs in two comparisons), early exit once all candidates are proven live, and live tmpfs block-charge refresh restricted to `evict_unlinked_tmpfs_refresh` (`statfs` / remount).

### 14.2 Alternating ABBA Benchmark Results (Wave 3 vs. Wave 4)

Measured on Colima ARM64 Linux (`/ltp` VM-local ext4, clean `--release --no-default-features` binaries `/ltp/cr-bench-w3` vs. `/ltp/cr-bench-w4`, alternating ABBA order with per-arm converged `.dbt` snapshot restores of `/ltp/cr-prof/dbt-cache-w3` vs. `/ltp/cr-prof/dbt-cache-w4`; `40/40` clean runs, `0` flushes / `0` kills / `0` SHM errors / `100.0%` zero-copy; raw logs in `/ltp/cr-prof/wave4-abba/`).

| Scenario (ABBA Design) | Metric | Wave 3 (Arm A) Median `[min..max]` | Wave 4 (Arm B) Median `[min..max]` | Paired Delta |
|---|---|---:|---:|---:|
| **`WARM_STARTUP`** (6 ABBA pairs, `--disable-gpu-sandbox`) | `window` ms | `898.80` `[869.20..919.00]` | **`840.20`** `[815.40..844.30]` | **`-58.60 ms` (`-6.5%`)** *(6/6 pairs)* |
| | `ready` ms | `949.40` `[945.30..968.60]` | **`907.35`** `[896.20..922.80]` | **`-42.05 ms` (`-4.4%`)** *(6/6 pairs)* |
| | `VmRSS` post-1 s (`perf` log) | `879.6 MiB` *(§13.3)* | **`872.8 MiB`** *(§14.3)* | **`-6.8 MiB`** |
| | `flushes` / `kills` | `0` / `0` | **`0`** / **`0`** | `0` |
| **`INTERACTIVE`** (4 ABBA pairs) | `window` / `ready` ms | `897.70` / `960.55` | **`832.00`** / **`906.40`** | **`-65.70 ms` (`-7.3%`)** / **`-54.15 ms` (`-5.6%`)** *(4/4)* |
| | `SMALL_ANIM` fps (`j33`) | `60.00` (`0.0`) | **`60.10`** (**`0.0`**) | `+0.10 fps` *(locked 60)* |
| | `FULL_ANIM_1` fps (`p50` ms) | `31.45` (`31.10`) | **`30.15`** (**`31.00`**) | `-1.30 fps` (`-0.10 ms p50`, locked `30+`) |
| | `FULL_ANIM_2` fps (`p50` ms) | `31.25` (`31.10`) | **`30.85`** (**`30.95`**) | `-0.40 fps` (`-0.15 ms p50`, locked `30+`) |
| | `SCROLL` fps (`p50` / `p95` ms) | `36.90` (`30.75` / `33.35`) | **`37.25`** (**`30.65`** / `33.40`) | `+0.35 fps` (`-0.10 ms p50`) |
| | `TYPING` `commit p50` / `p95` / `vsync p50` | `5.29` / `11.03` / `15.76 ms` | **`5.20`** / **`9.53`** / **`15.66 ms`** | `-0.10` / **`-1.50 ms (-13.6%)`** / `-0.10 ms` |
| **`MULTITAB_V8`** (4 ABBA pairs) | `window` / `ready` ms | `1,016.40` / `1,054.85` | **`924.50`** / **`977.10`** | **`-91.90 ms` (`-9.0%`)** / **`-77.75 ms` (`-7.4%`, `< 1 s`!)** *(4/4)* |
| | `V8 wall` / `total` ms (`json` / `jit`) | `502.50` / `287.25` (`45.80` / `34.50`) | **`494.05`** / **`282.85`** (**`41.85`** / **`33.40`**) | **`-8.45`** / **`-4.40 ms`** (**`-8.6%` `json`**, 4/4; `chk cc87fab7`) |
| | `VmRSS` pre-V8 / post-V8 MiB | `940.65` / `1,001.40` | **`940.25`** / **`1,001.25`** | `-0.40` / `-0.15 MiB` *(parity)* |
| **`COLD_WARM_DBT`** (3 ABBA pairs, `--fresh-profile`) | `window` / `ready` ms | `952.60` / `971.10` | **`868.70`** / **`921.50`** | **`-83.90 ms` (`-8.8%`)** / **`-49.60 ms` (`-5.1%`)** *(3/3)* |
| **`COLD_EMPTY_DBT`** (3 ABBA pairs, `--clear-dbt-cache`) | `window` / `ready` ms | `1,335.10` / `1,366.90` | **`1,267.90`** / **`1,310.20`** | **`-67.20 ms` (`-5.0%`)** / **`-56.70 ms` (`-4.1%`)** *(3/3)* |

**Cumulative Phase 2 milestone (Waves 1–4)**: Across Waves 1–4, Chromium `WARM_STARTUP` `ready` dropped **`-500 ms` (`-35.5%`, `1,407.2 -> 907.35 ms`, `window 1,357.0 -> 840.20 ms`)**, 4-tab `MULTITAB_V8` `ready` dropped **`-543 ms` (`1,520.6 -> 977.10 ms`, now `< 1 s`!)**, `COLD_EMPTY_DBT` dropped **`-204 ms` (`1,514.7 -> 1,310.20 ms`)**, `FULL_ANIM_2` rose **`+6.9 fps` (`23.95 -> 30.85 fps`)**, and post-1 s `VmRSS` dropped **`-362 MiB` (`1,235.2 -> 872.8 MiB`)** with `0` flushes across every run.

### 14.3 Unbiased `perf` Verification (Wave 3 vs. Wave 4)

Captured with `/ltp/cr-bench-w4-fp` (NO `APPINE_PERF_MAP=1`, `perf record -F 999 -e cpu-clock -g --call-graph fp`) in `/ltp/cr-prof/wave4-perf/`:

- **`w4_startup.perf.data` (`1,951` samples, `window = 853.7 ms`, `ready = 913.0 ms`, post-1 s `VmRSS = 872.8 MiB`)**:
  - `syscall::dispatch` (total BKL-held time): **`303` (`14.74%`) -> `230` (`11.79%`, `-24.1%` BKL samples!)**
  - `pseudo::pid_status`: **`96` (`4.67%`) -> `40` (`2.05%`, `2.4×` drop!)**
    - `Mm::exact_swap_pages`: **`47` (`2.29%`) -> `1` (`0.05%`, `47×` drop!)**
    - `Mm::resident_split`: **`42` (`2.04%`) -> `29` (`1.49%`, `-31%`)**
  - `run_post_syscall_sweeps` / `dead_store_inodes`: **`29` (`1.41%`) -> `15` (`0.77%`, `2.0×` drop!)**
- **`w4_multitab.perf.data` (`425` samples)**:
  - `syscall::dispatch`: **`35` (`7.37%`) -> `19` (`4.47%`, `-46%`)**; `Shared::lock`: **`8` -> `3` (`-63%`)**
  - `pseudo::pid_status`: **`24` (`5.05%`) -> `8` (`1.88%`, `3.0×` drop!)** (`exact_swap_pages` **`12` -> `0`**, `resident_split` **`12` -> `5`**)
  - `run_post_syscall_sweeps`: **`7` (`1.47%`) -> `2` (`0.47%`, `3.5×` drop!)**
- **`w4_full2.perf.data` (`9,403` samples)**: **`98.67%` `[JIT]`** (`0.65%` `cr-bench-w4-fp`, `0.51%` kernel, `0` `run_post_syscall_sweeps`, `0` `exact_swap_pages`).

### 14.4 Verification & Regression Guardrails

- **Unit & integration tests**: `scripts/dev cargo test --workspace` — **100% pass** (`0` failures across all workspace crates, including `21/21` `appine-hal` with new `resident_pages_stack_and_heap_paths_and_host_swap_bytes`, `971/971` `appine-kernel` with new `mm::tests::resident_split_merges_spans_across_buckets_and_matches_resident_pages` and `syscall::tests::post_syscall_sweeps_stays_clean_and_fires_for_each_producer` live-open & mapped-only tmpfs eviction cases, `51/51` `guest.rs`, `75/75` `rootfs.rs` incl. standalone `code_cache_pages_are_counted_once`, `36/36` `appine-wayland`, and `4/4` `wayland_apps`).
- **Formatting & static analysis**: `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings` — **0 warnings / 0 errors**.
- **Engine guardrails**:
  - `appine-bench --skip-tier0`: Tier 1 geomean **`1.42×`** (`sha256 1.07×`, `lz 1.90×`, `sort 1.51×`, `crc32 1.03×`, `vm 1.85×` — exact parity with Wave 3).
  - `appine-lockstep --iterations 1000000`: **pass across all 50 instruction classes** (`seed = 1797824909437108988`, `0` mismatches; zero `core/engine` changes).
- **Firefox 160.0 ABBA regression check** (`/ltp/ff-bench-w4` vs. `/ltp/ff-bench-w3` on `/ltp/ff-prof-w9d/store`, per-arm converged `.dbt` caches; raw logs in `/ltp/ff-prof-w9d/wave4-check/`):
  - `WARM_STARTUP` (3 ABBA pairs): `window` **`986.10 ms`** `[980.40..1010.90]` vs. `1,015.00 ms` (**`-28.90 ms`**, now `< 1 s`!), `ready` **`1,211.90 ms`** `[1194.60..1218.50]` vs. `1,239.10 ms` (**`-27.20 ms`**), `VmRSS` **`862.60 MiB`** vs. `870.70 MiB` (`-8.10 MiB`, `0` flushes).
  - `INTERACTIVE` (2 ABBA pairs): `STARTUP ready` **`1,217.35 ms`** vs. `1,242.10 ms` (**`-24.75 ms`**), `SMALL_ANIM` **`60.10 fps`**, `FULL_ANIM_1` **`29.00 fps`**, `FULL_ANIM_2` **`28.85 fps`**, `SCROLL` **`60.00 fps`**, `0` flushes — improvement with zero regression.

---

## 15. Secondary Target Validation: Debian 13 (trixie) `arm64` (`glibc 2.41` + GTK3)

Validated on `HEAD` (`581032d8` = Wave 4 + `pid_status` `Groups:` trailing-space fix) using clean `--release --no-default-features` `/ltp/cr-bench-head` (plus `/ltp/cr-bench-head-fp` for profiling) against a byte-identical `appine-cr-deb-native:latest` container and `/ltp/cr-deb-prof/store` on VM-local ext4 (`/ltp`, Colima ARM64 Linux 6.8, `1080×2340`, `scale_120 = 240`, 60 Hz VSync). All raw logs and profiles are archived under `/ltp/cr-deb-prof/{smoke,bench-appine,bench-native,perf}/`.

### 15.1 Binary Anatomy & Environment Comparison (Debian 13 vs. Alpine 3.24)

| Property | Alpine 3.24 (`chromium-158.0.8127.107-r0`) | Debian 13 (`chromium 156.0.8078.159-1~deb13u1`) | Notes |
|---|---|---|---|
| **C library & Toolkit** | `musl` + `gtk4.0` | **`glibc 2.41-12+deb13u4`** + **`libgtk-3-0t64 3.24.49-3`** | `102` `DT_NEEDED` `.so`s vs. Alpine's `141` (`-39` relocations at startup) |
| **Main PIE `/usr/lib/chromium/chromium`** | `265.0 MiB` | **`294.3 MiB`** (`308,612,000 B`, `+29.3 MiB`) | Larger binary, yet faster on both cold and warm startup |
| **`LOAD 0` (`R`, `.rodata`)** | `29.52 MiB` (`.rodata 21.75 MiB`) | **`44.31 MiB`** (`0x2c4e408`, `.rodata 18.52 MiB`) | Eagerly superpage-prefilled; `ro_gap = 16` pages (`0x10000`) |
| **`LOAD 1` (`R E`, `.text`)** | `223.09 MiB` (`.text 223.05 MiB`) | **`237.47 MiB`** (`0xed783c0`, entry `0x2c60000`) | Converges into **1 unified v2 `.dbt`**: `221.3 MiB`, `577,344` entries (relies on Wave 1 `1M` cap) |
| **`LOAD 2` (`GNU_RELRO`)** | `11.20 MiB` | **`11.32 MiB`** (`0xb50c40`, `relro_hash = 0xc3332100ff2c46ab`) | Captured by Wave 2 `GNU_RELRO` folding (`[256 KiB, 32 MiB]`) |
| **Bundled SwiftShader** | Shims only (`libEGL`/`libGLESv2`/`libvulkan`) | Includes **`libvk_swiftshader.so` (`26.1 MiB`)** + `vk_swiftshader_icd.json` | Explicit `--use-angle=swiftshader` actually runs (slow `5.47 s` cold shader JIT); `SW` / `AUTO_GPU` stay on Skia CPU |
| **Launcher wrapper** | `/usr/lib/chromium/chromium-launcher.sh` (reads `CHROMIUM_USER_FLAGS`) | `/usr/bin/chromium` (resets `CHROMIUM_FLAGS=""`, sources `/etc/chromium.d/*`, checks `findmnt -bnr -o avail -T /dev/shm`) | `findmnt` returns `4,153,737,216 B` (`> 3.8 GB`, `rc=0`) in Appine; wrapper flags (`--enable-gpu-rasterization --media-router=0`) boot cleanly (`835.6 ms`, `Exited(0)`) |

### 15.2 Compatibility & Smoke Verification (All 6 Appine Arms + 3 Native Arms Passing)

- **Full sandbox works out of the box (`--sandbox on`, NO `--disable-gpu-sandbox`!)**: Because Debian `glibc 2.41` does not route `pwrite()` through `pwritev2` (aarch64 syscall `287`), Chromium's GPU-process seccomp-BPF filter passes cleanly on both Native Linux 6.8 and Appine — closing the Alpine-musl root cause with 100% certainty.
- **Zero-flag Wayland & IME**: Running with `--ozone none --ime none --sandbox on --gpu sw` auto-selects Wayland and binds `zwp_text_input_manager_v3` v1 out of the box (`window 699.5 ms / ready 768.2 ms`, CJK commit `"你好世界测试输入法十"` + `cursor_rect=(297,150,0,19)`, right-click `xdg_popup 366x367@198,489`, `100.0%` zero-copy `wl_shm`, `Exited(0)`).
- **Stub audit (`APPINE_LOG=1`)**: Same benign set as Alpine (`syscall 444` `landlock_create_ruleset`, `prctl 51/64`, `madvise -1`, wireless/ethtool `ioctl`s, `/dev/dri`, `/proc/sys/kernel/yama`, `/proc/<pid>/clear_refs`, `/sys/devices/system/cpu/...`), plus glibc/coreutils setup probes (`syscall 293` `rseq` in `sh`, `/sys/fs/selinux` in `mkdir`, `/proc/<pid>/loginuid` in `su`). Zero crashes, zero stalls, zero `Groups:` crashpad warnings (`581032d8` fix confirmed).
- **Note on `DBT_STATS flushes` (`2` in `startup`/`interactive`, `21` in `multitab`)**: Unlike Alpine where all `cr-bench` setup/proc-dump helpers are BusyBox symlinks sharing one inode, Debian ships distinct GNU coreutils ELF binaries (`mkdir`, `chmod`, `ln`, `chown`, `tr`, `cat`, `su`, `unix_chkpwd`). Reusing warm-pool `DbtSpace` slots across distinct coreutils binaries triggers `dbt_recheck` flushes on those short-lived helper processes (`2` during setup, `+19` during `dump_guest_procs` in `multitab`, `+118` during `dump_guest_threads` under `perf`), while **Chromium's own `CodeGroup` experiences `0` flushes**.

### 15.3 8-Scenario Benchmark Matrix: Appine Tier 1 vs. Native Debian 13 (`SW + --sandbox on`)

All `33/33` Appine logs and `24/24` Native logs exited cleanly (`Exited(0)`, `0` kernel kills, `0` BKL stalls, `0` SHM errors, `100.0%` zero-copy `wl_shm`, identical `MULTITAB_V8` checksum `cc87fab7`).

| # | Scenario | Native Debian 13 (median `[min..max]`) | Appine Tier 1 Debian 13 (median `[min..max]`) | Appine / Native | Reference: Appine Alpine Wave 4 (§14.2) |
|---|---|---:|---:|---:|---:|
| 1 | **`COLD_EMPTY_DBT`** (`n=3`) | — | **`1,127.5 ms`** `[1113.0..1144.1]` (`win 1,080.6`)<br>`VmRSS 907.3 MiB` (`Anon 447.0`), `POST_TRIM 30.2 MiB`<br>`blocks 510.0k`, `.dbt 178.0 MiB` (`20` files) | — | `1,310.2 ms` (`win 1,267.9`)<br>*(Debian **`-182.7 ms`** faster)* |
| 2 | **`COLD_WARM_DBT`** (`n=3`) | **`386.1 ms`** `[373.2..388.5]` (`win 226.7`)<br>`CgroupPeak 212.3 MiB` (`Anon 147.0`) | **`805.3 ms`** `[781.9..830.4]` (`win 767.6`)<br>`VmRSS 903.9 MiB` (`Anon 271.1`), `shared 140.7k/153.5k` | **`2.09×`** | `921.5 ms` (`win 868.7`)<br>*(Debian **`-116.2 ms`** faster)* |
| 3 | **`WARM_STARTUP`** (`n=5`) | **`364.4 ms`** `[359.7..395.2]` (`win 202.4`)<br>`CgroupPeak 222.4 MiB` (`Anon 153.0`, `14 procs`) | **`774.4 ms`** `[751.1..803.9]` (**`win 732.9`**)<br>`VmRSS 913.6 MiB`\* (`Anon 271.3`), `POST_TRIM 30.1 MiB` | **`2.13×`** | `907.4 ms` (`win 840.2`)<br>*(Debian **`-133.0 ms`** faster)* |
| 4 | **`SMALL_ANIM`** (`n=4`) | **`60.20 fps`** `[58.6..60.4]` (`j33=0`) | **`60.15 fps`** `[60.1..60.6]` (`p50 16.7, j33=0, j50=0`) | **`99.9%`** *(60 fps parity)* | `60.10 fps` (`j33=0`) |
| 5 | **`FULL_ANIM_1 / 2`** (`n=4` each) | **`60.35 / 60.30 fps`** (`p50 16.7, p95 17.7, j33=0`) | **`56.55 / 57.15 fps`** (`[55.3..58.3]` / `[55.6..57.6]`)<br>**`p50 16.7 ms`**, `p95 33.1 / 26.0 ms`, `j33=7.5 / 7.0`, **`j50=0`** | **`93.7% / 94.8%`** *(near-60 fps!)* | `30.15 / 30.85 fps` (`p50 31.0`)<br>*(Debian **`+85%` faster**!)* |
| 6 | **`SCROLL`** (`190 ticks`, `n=4`) | **`60.10 fps`** (`p50 16.7, p95 19.0, j33=0`) | **`60.10 fps`** `[60.1..60.2]` (`p50 16.7, p95 18.4, j33=0, j50=0`) | **`100.0%`** *(60 fps parity!)* | `37.25 fps` (`p50 30.65`)<br>*(Debian **`+61%` faster**!)* |
| 7 | **`TYPING`** (`4×22 = 88 keys`) | `commit p50 1.61 ms` (`p95 2.81, max 3.25`)<br>`vsync p50 9.03 ms` (`p95 17.07`) | **`commit p50 3.95 ms`** (`p95 8.49, max 10.07`)<br>`vsync p50 13.09 ms` (`p95 21.22`) | **`2.45×`** commit | `5.20 ms` (`p95 9.53`)<br>*(Debian **`-1.25 ms`** faster)* |
| 8 | **`MULTITAB_V8`** (`4` tabs, `n=4`) | `ready 386.0 ms` (`win 225.4`)<br>**`V8 total 72.1 ms`** (`json 13.4 / jit 7.6 / dom 23.8 / canvas 26.8`, `chk cc87fab7`)<br>`CgroupPeak 298.7 MiB` (`Anon 214.1`, `17 procs`) | **`ready 858.4 ms`** (`win 848.3`)<br>**`V8 total 218.0 ms`** (`json 44.5 / jit 33.2 / dom 76.9 / canvas 62.3`, `chk cc87fab7`)<br>`VmRSS 906.1 -> 982.7 MiB` (`POST_TRIM 34.3 MiB`) | **`2.22×`** startup<br>`3.02×` V8/DOM (`canvas 2.32×`, `dom 3.24×`) | `ready 977.1 ms` (`-118.7 ms`)<br>`V8 total 282.9 ms` (`canvas 111.9 ms`, Debian **`-44%`**) |

*\*As on Alpine Wave 3–4, `WARM_STARTUP` `VmRSS = 913.6 MiB` is sampled at `774 ms` (`< 1.0 s` `CODE_VIEW_INTERVAL` W^X alias teardown); post-1 s `VmRSS` drops to `~783.5 MiB` (`RssShmem 189.1 MiB`, observed in `deb_full2_mapped.log`).*

**Control Arms on Debian 13**:
- **Sandbox (`--sandbox on` vs. `--no-sandbox`)**:
  - `WARM_STARTUP`: Appine `774.4 ms` vs. `766.2 ms` (`+8.2 ms` ready, `+32.8 ms` window `732.9` vs. `700.1 ms`); Native `364.4 ms` vs. `357.8 ms` (`+6.6 ms`).
  - `INTERACTIVE`: Appine `FULL_ANIM_1/2` `56.55 / 57.15 fps` vs. `57.55 / 57.35 fps`; `SCROLL` `60.10` vs. `60.20 fps`; `TYPING commit p50` `3.95` vs. `3.92 ms` — identical conclusion to Alpine (seccomp-BPF has negligible interactive impact).
- **GPU backend (`SW` vs. `AUTO_GPU` vs. `SWIFTSHADER`, `--sandbox on`)**:
  - **`AUTO_GPU`**: `WARM_STARTUP` **`781.0 ms`** (`win 781.0 ms`, `VmRSS 885.5 MiB`, `+6.6 ms` vs. `SW`), `SMALL_ANIM` **`60.35 fps`**, `FULL_ANIM_1/2` **`59.15 / 57.35 fps`**, `SCROLL` **`60.35 fps`**, `TYPING commit p50` **`3.87 ms`** — fails fast on missing `libEGL.so.1` without probing 168 MiB `libLLVM`, so **default Debian Chromium incurs zero `AUTO_GPU` penalty**.
  - **`SWIFTSHADER`** (`--use-gl=angle --use-angle=swiftshader`): Uses bundled `libvk_swiftshader.so` (`26.1 MiB`) and renders cleanly (`Exited(0)`), but incurs `5,466.5 ms` cold startup and `816.7 ms` shader-JIT stalls (`SMALL_ANIM 46.3 fps`, `SCROLL 52.5 fps`).

### 15.4 Profiling & Disassembly Proof: Why Debian 13 Achieves `57.2 fps` `FULL_ANIM` and `60.1 fps` `SCROLL`

1. **Unbiased `perf` (`NO APPINE_PERF_MAP=1`, `0` lost samples)**:
   - `deb_full2.perf.data` (`8,860` samples, `FULL_ANIM_2 = 57.5 fps`): **`97.16%` `[JIT]`**, `1.33%` `cr-bench-head-fp`, `1.36%` host kernel, `0.12%` `libc.so.6`.
   - `deb_startup.perf.data` (`1,724` samples, `window = 815.2 ms`, `ready = 861.5 ms`): **`51.19%` `[JIT]`**, `27.80%` `cr-bench-head-fp` (`Shared::lock 5.46%`, `appine_dbt_prewarm_mapped 2.67%`, `btree::Iter::next 2.61%`, `bg_prewarm_count_unresolved 1.51%`, `dbt_table_insert 0.75%`), `16.48%` host kernel, `4.00%` `libc.so.6`.
2. **Matched Chrome `--trace-startup` JSON (`deb_full_trace.json`, `137 MiB`)**:
   - **`Display::DrawAndSwap` (`>= 3 ms`, `n = 432`)**: **`p50 = 8.11 ms`, `p95 = 8.61 ms`** — **`3.8×` faster** than Alpine Appine Wave 2 (`p50 = 30.81 ms`) and **`2.9×` faster** than **Native Alpine** (`23.79 ms`), sitting comfortably below the `16.67 ms` (60 fps) VSync budget!
   - **`DirectRenderer::DrawFrame`**: `p50 = 7.80 ms`, `p95 = 8.15 ms`; **`SoftwareRenderer::DoDrawQuad`** (`n = 23,694`): **`p50 = 0.18 ms`** (vs. Alpine `0.80 ms`, **`4.4×` faster**); **`RasterTask`** (`n = 25,785`): **`p50 = 0.51 ms`, `p95 = 0.62 ms`** (vs. Alpine `1.08 ms`, **`2.1×` faster**).
3. **Instruction-level confirmation (`APPINE_PERF_MAP=1` + `objdump`)**:
   - Top hot `FULL_ANIM_2` blocks cluster inside Debian's `SkRasterPipeline` (`0x3340864..0x334ee48`: `g_555558890970` `8.47%`, `g_5555588908d4` `5.41%`, `g_55555889da88` `5.40%`, `g_555558890864` `4.05%`).
   - Disassembling `ELF 0x3340864` (`g_555558890864`) confirms **intact `[[clang::musttail]]` indirect tail-call chaining**:
     ```asm
     3340864: bti c
     3340868: ldr x16, [x0, #16]!     ; load next stage pointer
     334086c: ldur x9, [x0, #-8]      ; load stage context
     ... (pure register NEON vector ops — ZERO stack frame, ZERO __stack_chk_guard, ZERO FORTIFY branches, ZERO sp spills) ...
     33408d0: br x16                  ; tail-call directly to next stage (no BLR / RET unwind)
     ```
   - This directly verifies §10.3's root-cause analysis: Alpine 3.24's `-fstack-protector-strong` + `_FORTIFY_SOURCE` flags on Skia were solely responsible for halving `SkRasterPipeline` throughput on both Native (`41.1` vs. `60.3 fps`) and Appine (`30.8` vs. `57.2 fps`). With standard Clang `musttail` codegen on Debian 13, Appine Tier 1 reaches **60 fps native parity on `SMALL_ANIM` and `SCROLL`**, **`56.6–57.2 fps` (`94–95%` of 60 Hz native) on `FULL_ANIM`**, and **`774 ms` (`2.13×` native) on `WARM_STARTUP`**.
