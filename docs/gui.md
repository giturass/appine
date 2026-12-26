# Guest GUI Support Design

> **Status**: Implemented — Phases 1–6 completed (2026-12-13).
>
> **Scope**: Native Wayland GUI support in Appine via a kernel-native host-bridged `AF_UNIX` endpoint (`core/kernel`), a zero-dependency pure Rust Wayland compositor (`core/wayland`), a lazy OpenGL ES renderer in `hosts/android`, and a dedicated `DisplayActivity` in `android/` gated behind an opt-in experimental Settings toggle.
>
> **Key references**: `core/kernel/src/{unix.rs,pipe.rs,machine.rs,kernel.rs,fd.rs}`, `core/kernel/src/syscall/{unix.rs,poll.rs}`, `core/kernel/src/vfs/mod.rs`, `hosts/android/src/{lib.rs,gpu.rs,audio.rs}`, `android/app/src/main/java/io/github/mthli/appine/{MainActivity.kt,TerminalService.kt,Settings.kt,SettingsActivity.kt,Rootfs.kt,Privacy.kt,ExtraKeysView.kt,Native.kt}`, `docs/audio.md`, `docs/mobile-gpu.md`, and `docs/design/13-engineering.md`.

---

## Summary of Design Decisions

| Area | Decision | Rationale |
| --- | --- | --- |
| **Display protocol** | Built-in host Wayland compositor; X11 apps via guest `Xwayland` | Unmodified Wayland clients (GTK3/4, Qt5/6, Firefox, Chromium, mpv, SDL2/3) run directly without a guest WM or daemon. Native Wayland gives clean IME (`text-input-v3`), clipboard, dynamic resize, and HiDPI scaling without bundling Xorg. |
| **Windowing model** | Single virtual output + maximized toplevel stack | `xdg_toplevel` surfaces open maximized without server-drawn titlebars (`xdg-decoration` server-side hidden) to preserve phone/tablet screen space. `xdg_popup` and transient dialogs overlay naturally. Multiple toplevels switch via a lightweight toolbar switcher; nested desktop environments (`labwc`, `sway`, rootful `Xwayland` + `xfce4`) fill the output and manage their own windows. |
| **Rendering & GPU** | v1: `wl_shm` zero-copy shared memory + host OpenGL ES compositing; reserve `zwp_linux_dmabuf_v1` | Works on 100% of Android 11+ devices without depending on vendor Vulkan Venus drivers or unimplemented DRM PRIME / external image sharing. Host GLES handles damage sub-uploads, alpha blending, subsurfaces, cursors, and scaling smoothly, while buffer abstraction leaves a clean slot for future Venus AHB dmabuf acceleration. |
| **Kernel ↔ Host bridge** | Kernel-native host-bridged `AF_UNIX` listener (`/run/appine/wayland-0`) | Zero guest proxy daemon. Matches `core/kernel`'s `gpu.rs` and `audio.rs` host-agnostic trait pattern, reuses guest `AF_UNIX` + `SCM_RIGHTS` semantics, safely extracts host `OwnedFd`s for `memfd`/regular files and bridges guest pipes for clipboard, and supports deterministic `MockDisplayBackend` tests in `cargo test`. |
| **Compositor crate** | New zero-external-crate pure Rust workspace crate (`core/wayland`) | Matches Appine's minimal dependency policy (5 workspace crates, AGPL `NoticesTask` / `cargo vendor` auditing). Wayland's wire format is compact and stable, avoiding `smithay`'s Linux-desktop assumptions and extra host `socketpair` hops. |
| **Android UI hosting** | Dedicated `DisplayActivity` (`FragmentActivity`) with automatic foreground entry & manual toggle | Decouples GUI `SurfaceView`, gestures, and IME from `MainActivity` (`VtView`). Zero terminal UI clutter when no GUI windows exist; auto-opens on first mapped toplevel when foreground, returns on last window close, provides one-tap Terminal ↔ GUI switching, supports split-screen side-by-side on tablets/foldables, and inherits `Privacy` protection automatically. |
| **Touch & pointer** | Virtual touchpad (default) + Direct touch toggle; native hardware mouse/trackpad | Desktop Linux widgets are small and rely on hover and right-click, making relative touchpad control essential on phones. Direct touch (`wl_touch`) remains one tap away for touch-friendly apps; Bluetooth/USB mice and trackpads drive `wl_pointer` directly. |
| **Keyboard & IME** | Dual-track `wl_keyboard` + `zwp_text_input_v3` (automatic keycode fallback) + compact extra-keys bar | Enables native Android Chinese/Unicode IME and composing preedit in Wayland-IME-aware apps, while falling back to synthetic `wl_keyboard` events for Xwayland and legacy clients. A compact modifier bar (`Esc`, `Tab`, `Ctrl`, `Alt`, `Super`, arrows) attaches above the soft keyboard. |
| **Clipboard & Privacy** | Foreground-only unlocked bidirectional UTF-8 text sync (`wl_data_device`); `FLAG_SECURE` + `SurfaceView.setSecure` | Follows Wayland's keyboard-focus selection rule and Android's foreground clipboard policy while respecting Appine's `Privacy` lock (screen-off or locked state shields the surface and blocks all input and clipboard sync). |
| **X11 compatibility** | Rootful `Xwayland` (24.x native `xdg-shell`) + lightweight `appine-x11` helper script; no host X11 WM in v1; no bundled GUI packages | Alpine 3.24 and Debian Trixie ship Xwayland 24+, whose rootful mode creates a standard `xdg_toplevel` with dynamic RandR resizing—running full X11 desktops (`xfce4`, `openbox`, `lxqt`) or single X11 apps with zero X11 protocol code in the host and zero APK bloat. |
| **HiDPI & scaling** | `wp_fractional_scale_manager_v1` + `wp_viewporter` with integer `wl_output.scale` fallback + manual scale selector | Adaptive default balances legibility and usable desktop width on high-DPI phones; users can override scale (`Auto` / `100%` / `125%` / `150%` / `200%`) in the floating toolbar for wider desktop layouts. |
| **Settings & lifecycle** | Opt-in experimental toggle in Settings (default off, kernel restart on change, matching Vulkan GPU) | Protects stable terminal users during rollout. When enabled, EGL/GLES initializes lazily only while `DisplayActivity` has a live `Surface`, frame callbacks pause in background/lockscreen to save battery, and `appine-run` CLI stays disabled by default. |

---

## End-to-End Architecture

```text
Guest processes (GTK3/4, Qt5/6, Firefox, mpv, foot, Xwayland + XFCE/Openbox)
  │  connect($XDG_RUNTIME_DIR/wayland-0 -> /run/appine/wayland-0)
  │  sendmsg / recvmsg + SCM_RIGHTS (wl_shm memfd, keymap memfd, clipboard pipe)
  ▼
core/kernel
  ├─ /run/appine/wayland-0 (S_IFSOCK, mode 0666, in RUN_MOUNT tmpfs)
  ├─ kernel/unix: Link::HostListening & Link::HostStream
  ├─ SCM_RIGHTS boundary:
  │    ├─ Guest→Host Regular/memfd ─► F_DUPFD_CLOEXEC OwnedFd (zero-copy mmap)
  │    ├─ Guest→Host Pipe write end ─► host pipe2() attached as Pipe external_source
  │    └─ Host→Guest OwnedFd (keymap memfd / clipboard write pipe) ─► guest OpenFile
  ├─ kernel/poll: eventfd wakeup + readiness() (same pattern as FileKind::AlsaPcm)
  └─ DisplayBackend / DisplayConnection traits (core/kernel/src/display.rs)
        │
        ├─ Tests: MockDisplayBackend (protocol & pixel inspection in cargo test)
        └─ core/wayland (zero-dep pure Rust Wayland compositor)
              ├─ Wire codec, object table, per-client message loop (off-BKL)
              ├─ Core + xdg-shell + xdg-decoration + viewporter + fractional-scale
              ├─ Seat (wl_pointer, wl_keyboard + static XKB keymap, wl_touch, text-input-v3)
              ├─ wl_data_device clipboard bridge + wl_shm pool mmap & damage tracking
              └─ SceneSnapshot (ordered layers: toplevel, subsurfaces, popups, cursor)
                    │
                    ▼
              hosts/android/src/display.rs (JNI + lazy EGL/GLES 3.0 render thread)
                ├─ Uploads dirty wl_shm rects to GL textures & composites to ANativeWindow
                ├─ Drives wl_surface.frame callbacks from Android Choreographer VSync
                └─ Notifies TerminalService / DisplayActivity of window & IME state
                      │
                      ▼
              Android UI (TerminalService + DisplayActivity + Privacy)
                ├─ SurfaceView (setSecure under Privacy Mode)
                ├─ Touchpad / Direct Touch / Hardware Mouse & Keyboard / InputConnection IME
                ├─ Collapsible floating toolbar (Terminal switch, windows, touch mode, IME, scale)
                └─ Settings → Debugging → Experimental Graphical display toggle
```

---

## Architecture by Module

### 1. Kernel Host-Bridged `AF_UNIX` & Display Traits (`core/kernel`)

Affected modules: `hal`, `kernel/unix`, `kernel/pipe`, `kernel/poll`, `kernel/vfs`, `kernel/files`, `kernel/mm`, `kernel/boot`.

#### Host Display Traits (`core/kernel/src/display.rs`)

Define host-agnostic traits parallel to `core/kernel/src/gpu.rs` and `core/kernel/src/audio.rs`. No guest pointer or BKL-bound `Rc` ever crosses the trait boundary:

```rust
pub enum HostFd {
    /// Duplicated host backing fd of a guest memfd or regular file (used by wl_shm and keymaps).
    Memfd(OwnedFd),
    /// Non-blocking host pipe end (host write end for guest paste, host read end for guest copy).
    Pipe(OwnedFd),
}

pub struct HostMessage {
    pub data: Vec<u8>,
    pub fds: Vec<HostFd>,
}

pub trait DisplayBackend: Send + Sync {
    /// Called when a guest process connects to `/run/appine/wayland-0`.
    /// Must not block on UI or EGL work; returns a per-client stream handle immediately.
    fn accept(
        &self,
        peer_uid: u32,
        peer_gid: u32,
        peer_pid: i32,
    ) -> Result<Arc<dyn DisplayConnection>, Errno>;

    /// Called on Machine teardown (`kill_all`) off-BKL to disconnect all clients and stop compositor threads.
    fn shutdown(&self);
}

pub trait DisplayConnection: Send + Sync {
    /// Enqueue bytes + translated fds from guest sendmsg(). Consumes `fds` (draining the `Vec`)
    /// only when accepted; on `Err(EAGAIN)` leaves `fds` untouched so blocking retries do not
    /// re-duplicate or double-attach guest pipes.
    fn send(&self, data: &[u8], fds: &mut Vec<HostFd>) -> Result<usize, Errno>;

    /// Dequeue up to `max_bytes` and associated fds for guest recvmsg(). Returns EAGAIN if empty,
    /// Ok(empty) on peer EOF.
    fn recv(&self, max_bytes: usize, max_fds: usize) -> Result<HostMessage, Errno>;

    /// Bytes currently queued for guest reading (for `FIONREAD` / `TIOCINQ`).
    fn unread(&self) -> usize {
        0
    }

    /// Current poll readiness bitmask (POLLIN/POLLOUT/POLLHUP/POLLRDHUP/POLLERR).
    fn readiness(&self) -> i16;

    /// Non-blocking host eventfd (`appine_hal::eventfd_nonblock()`) signaled whenever readiness
    /// changes (data arrived, buffer space freed, EOF).
    fn wake_raw_fd(&self) -> Option<i32>;

    /// Drains the wake eventfd before sleeping in poll/epoll. Returns `true` if a pending wakeup
    /// was drained (prompting an immediate rescan without losing edge-triggered wakeups).
    fn drain_wake(&self) -> bool;

    /// Monotonic readiness generation counter for edge-triggered epoll (`arrivals()`).
    fn wake_gen(&self) -> [u64; 2];

    /// Called on guest shutdown(SHUT_WR/SHUT_RD) or final close of the client socket.
    fn shutdown_dir(&self, read: bool, write: bool);
    fn close(&self);
}
```

`Machine::start_with_devices(options, gpu, audio, display)` accepts `display: Option<Arc<dyn DisplayBackend>>` alongside `gpu` and `audio`. `Kernel` retains `display: Option<Arc<dyn DisplayBackend>>` and pins `display_listener: Option<SocketRef>` for `/run/appine/wayland-0`; `Machine::kill_all` takes `display` out of `Kernel` and invokes `DisplayBackend::shutdown()` after releasing the BKL.

#### Socket Registration in `/run` (`core/kernel/src/vfs/mod.rs`, `core/kernel/src/machine.rs`)

`/run` is already a boot-mounted tmpfs (`RUN_MOUNT` in `Vfs::open_with_devices`). When `display.is_some()`:

1. Kernel startup creates `/run/appine` (`0755`, `0:0`) and socket node `/run/appine/wayland-0` (`S_IFSOCK | 0666`, `0:0`) inside `RUN_MOUNT`.
2. Kernel registers a `Socket::Unix` with `Link::HostListening { backend, cred: INIT_UCRED }` in `Kernel::unix` under `Name::Path(wayland_ino)` and keeps one strong reference on `Kernel` so `Names`'s weak table entry stays live until kernel teardown.
3. Because `/run/appine/wayland-0` is a normal VFS socket inode in tmpfs:
   - Unprivileged UID 1000, root, and child mount/user namespaces (including bind mounts into containers) resolve it through standard `connect(2)` and `stat(2)`.
   - Per-user symlinks (e.g. `/run/user/1000/wayland-0 -> /run/appine/wayland-0`) work transparently via `find()`'s normal symlink traversal.
   - When `display` is `None` (GUI setting off or CLI default), `/run/appine/wayland-0` does not exist at all.

#### `Link::HostListening` and `Link::HostStream` (`core/kernel/src/unix.rs`, `core/kernel/src/syscall/unix.rs`)

Add two variants to `unix::Link`:

- `Link::HostListening { backend: Arc<dyn DisplayBackend>, cred: Ucred }`:
  - In `syscall::unix::connect`, matching `Link::HostListening` calls `backend.accept(cred.uid, cred.gid, cred.pid.tgid)` (non-blocking) and transitions the connecting client socket to `Link::HostStream { conn, peer_addr }`, setting `peer_cred = Some(server_cred)`.
  - `SO_ACCEPTCONN` reports `1`; `/proc/net/unix` lists the listening socket normally.
- `Link::HostStream { conn: Arc<dyn DisplayConnection>, peer_addr: AddrRef }`:
  - `send` / `sendmsg`: translates `SCM_RIGHTS` `FileRef`s into `Vec<HostFd>` (below), then calls `conn.send(payload, fds)`. If `EAGAIN` on a blocking socket, blocks on `conn.wake_raw_fd()` outside the BKL using the standard interruptible wait loop.
  - `recv` / `recvmsg`: calls `conn.recv(cap, max_fds)`, wraps returned `HostFd`s into guest `OpenFile`s via `FdTable::reserve` / `fill`, and copies data + `SCM_RIGHTS` cmsgs to guest memory.
  - `shutdown` / `unix::released`: notifies `conn.shutdown_dir(...)` / `conn.close()` on last reference drop so a `SIGKILL`ed guest client disconnects cleanly from the compositor immediately.
  - `poll.rs`: integrates `Link::HostStream` identically to `FileKind::AlsaPcm` (`readiness()`, `wake_raw_fd()`, `drain_wake()`, `wake_gen()`), supporting `ppoll`, `pselect6`, and both level-triggered and edge-triggered `epoll` (used by `libwayland-client`, `GLib`, `Qt`, and `Xwayland`).

#### Safe `SCM_RIGHTS` Descriptor Translation

Wayland passes three concrete fd patterns over `SCM_RIGHTS`:

1. **Guest → Host `wl_shm` pool (`FileKind::Regular` / `memfd` / tmpfs file)**:
   - Verify the `OpenFile` is a regular file backed by a host fd (`Regular`, including `memfd_create` and tmpfs files; reject directories, devices, sockets, `O_PATH`, etc. with `EOPNOTSUPP` / `EBADF`).
   - Duplicate the underlying host fd with `fcntl(fd, F_DUPFD_CLOEXEC, 0)` and wrap as `HostFd::Memfd(OwnedFd)`.
   - The compositor maps this host fd directly (`mmap` read-only) with zero extra pixel copies.
2. **Guest → Host clipboard paste pipe (`wl_data_offer.receive(mime, write_fd)` → `FileKind::Pipe`)**:
   - Because `core/kernel/src/pipe.rs`'s `FastPipe` relies on `FastPipeGate` excluding the BKL, off-BKL host threads must never mutate `PipeCore` directly.
   - Instead, when `sendmsg` on `Link::HostStream` receives a writable `FileKind::Pipe`:
     - Create a non-blocking host `pipe2(O_NONBLOCK | O_CLOEXEC)` pair `(host_read, host_write)` via `appine_hal::pipe_nonblock()`.
     - Hand `host_write` to the host compositor as `HostFd::Pipe(host_write)`, and only once `conn.send` consumes `fds`, attach `host_read` to `Pipe::external_sources: Vec<OwnedFd>` (setting `PipeCore::has_external_source = true`, which disables the BKL-free `FastPipe` shortcut on that pipe, matching existing `fifo`/`splicing`/`vm_slots` guards) and wake `pipe::object(&pipe)`.
     - If the guest already registered the pipe's read end in `epoll` before `sendmsg`, the wake transitions its epoll slot from `WatchMode::WakeObjects` to `WatchMode::Dynamic` so subsequent `epoll_wait` sleeps include `external_sources`' host fds without duplicating events.
     - When the guest reads, splices, or polls the read end of its pipe, `poll.rs` probes and waits on `external_sources`, and `read()` / `splice()` drains any already-buffered guest bytes first, then pulls from `external_sources` into the pipe ring until `EOF` (only reporting guest EOF once both guest writers == 0 and all external sources have reached EOF). Closing the last guest reader of an anonymous pipe drops `external_sources`, giving the host writer `EPIPE`.
     - Zero extra threads, zero BKL blocking, and works for arbitrary clipboard sizes.
3. **Host → Guest fds (`wl_keyboard.keymap` memfd and `wl_data_source.send` write pipe)**:
   - Both wrap in `FileKind::HostOwned(OwnedFd)`, which closes the host fd automatically on `OpenFile` drop (essential for clipboard pipe EOF and preventing host fd leaks) and duplicates via `appine_hal::dup_owned` on `/proc/self/fd` reopen.
   - `HostFd::Memfd(fd)`: wrapped read-only (`O_RDONLY`) with pseudo-path `/memfd:wayland-host (deleted)`, supporting `mmap(PROT_READ, MAP_PRIVATE | MAP_SHARED)` (with `EACCES` on writable shared maps and `ENODEV` on non-regulars), `fstat`, `lseek`, `pread64`, and `read` (required by `libxkbcommon`), and rejecting `epoll_ctl` with `EPERM` like regular files.
   - `HostFd::Pipe(fd)`: wrapped writable (`O_WRONLY`), supporting blocking and non-blocking `write()` (waiting on `POLLOUT` outside the BKL when full) and `ppoll`/`epoll`, allowing the guest client to write clipboard bytes and `close()` cleanly while the host reads the paired read end off-BKL.

---

### 2. Zero-Dependency Pure Rust Wayland Compositor (`core/wayland`)

Create a new workspace member `core/wayland` (`edition = "2024"`, `license = "AGPL-3.0-or-later"`, dependencies: workspace-internal `appine-kernel` and `appine-hal`, plus `libc`—zero new external crates). Implementing `appine_kernel::display::{DisplayBackend, DisplayConnection}` directly avoids duplicate transport glue across `hosts/android` and `hosts/cli` while reusing `appine-hal` helpers (`page_size`, `eventfd_nonblock`, `pipe_nonblock`, `dup_owned`); keeping `core/wayland` independent of `hosts/android` (JNI/EGL/GLES) still lets the entire compositor run headless in `cargo test` on Linux CI.

#### Wire Protocol Engine (`core/wayland/src/wire.rs`)

- Implements the binary Wayland wire protocol directly:
  - Fixed 8-byte header: `object_id: u32`, `size_and_opcode: u32` (`size = word >> 16`, `opcode = word & 0xffff`), followed by 32-bit aligned arguments (`int`, `uint`, `fixed` 24.8, `string`, `array`, `object`, `new_id`) and out-of-band `HostFd` queues.
- Per-client object ID table (`1..0xfeffffff` client-allocated, `0xff000000..` server-allocated for `wl_data_offer` and `wl_callback` when needed).
- Strict bounds and protocol validation: malformed messages, unknown object IDs, out-of-bounds shm offsets, or negative buffer dimensions send `wl_display.error(object_id, code, message)` and disconnect only the offending client—never panicking the compositor.

#### Supported Protocol Set (v1)

| Global / Interface | Version | Purpose |
| --- | ---: | --- |
| `wl_display`, `wl_registry`, `wl_callback` | 1 | Core object lifecycle, global advertisement, `sync` roundtrips, frame callbacks |
| `wl_compositor`, `wl_surface`, `wl_region` | 5 | Surface double-buffered commit, `damage` / `damage_buffer`, `set_buffer_scale`, `set_opaque_region`, `set_input_region`, `offset` |
| `wl_subcompositor`, `wl_subsurface` | 1 | Child surfaces (used by GTK, Qt, Firefox, mpv OSD, video overlays) with sync/desync commit order |
| `wl_shm`, `wl_shm_pool`, `wl_buffer` | 1 | Formats `ARGB8888` (0) and `XRGB8888` (1); pool resize, buffer release (`wl_buffer.release`) after GL upload |
| `wl_output` | 4 | Single virtual output reporting logical mode, physical size estimate, integer scale, name (`"appine-0"`), `done` |
| `wl_seat` (`wl_pointer`, `wl_keyboard`, `wl_touch`) | 8 | Capabilities, pointer motion/buttons/axis/frame/cursor, keyboard with built-in static US evdev XKB keymap memfd + repeat info, multi-touch |
| `wl_data_device_manager`, `wl_data_device`, `wl_data_source`, `wl_data_offer` | 3 | Foreground clipboard copy/paste (`text/plain;charset=utf-8`, `UTF8_STRING`, `TEXT`, `text/plain`) |
| `xdg_wm_base`, `xdg_surface`, `xdg_toplevel`, `xdg_popup`, `xdg_positioner` | 6 | Maximized toplevel stack, `configure` / `ack_configure` serial handshake, popup positioning + constraint flip/slide + grab dismissal, `ping` / `pong` |
| `zxdg_decoration_manager_v1`, `zxdg_toplevel_decoration_v1` | 1 | Negotiates `SERVER_SIDE` decoration mode so GTK/Qt/Electron/Xwayland suppress client-side titlebars on phone screens |
| `wp_viewporter`, `wp_viewport` | 1 | Source cropping and fractional destination sizing (required by fractional scaling and video players like `mpv`) |
| `wp_fractional_scale_manager_v1`, `wp_fractional_scale_v1` | 1 | Reports preferred scale in 1/120 increments (`preferred_scale`) |
| `zwp_text_input_manager_v3`, `zwp_text_input_v3` | 1 | Android IME enable/disable, cursor rectangle, preedit string, commit string, delete surrounding text |
| `wp_single_pixel_buffer_manager_v1` | 1 | `create_u32_rgba_buffer`: 1×1 premultiplied `wl_buffer` (32 bits per channel, rounded to 8 bits) drawn as a solid colour scaled by `wp_viewport` (nested KWin's main surface) |
| `wp_presentation`, `wp_presentation_feedback` | 2 | `CLOCK_MONOTONIC` presentation timestamps: `presented` once the frame holding the commit is swapped on the Android surface, `discarded` when superseded, the surface is destroyed or hidden, or the display is detached (background, locked) |
| `zwp_pointer_constraints_v1`, `zwp_locked_pointer_v1`, `zwp_confined_pointer_v1` | 1 | Pointer lock / confinement (oneshot or persistent, double-buffered region and cursor hint), active while the pointer focus is on the surface or one of its subsurfaces and inside the region; a lock keeps the cursor still, a confinement clamps it |
| `zwp_relative_pointer_manager_v1`, `zwp_relative_pointer_v1` | 1 | Unaccelerated relative motion of host pointer input for the focused client, also while its pointer is locked (nested KWin offers pointer lock only with both globals) |
| *(`zwp_linux_dmabuf_v1`)* | *(reserved)* | *Buffer trait (`SurfaceBuffer::Shm(...)`) leaves an enum slot for future Venus GPU / AHB external images* |

#### Surface Commit, Window Stack, and Scene Graph

- **Double-buffered state**: Each `wl_surface` separates `pending` and `committed` state. Nothing becomes visible until `wl_surface.commit`. Synchronized subsurfaces cache commits until their parent commits.
- **Maximized toplevel stack**:
  - Topmost mapped `xdg_toplevel` occupies the full logical viewport (`[0, 0, logical_w, logical_h]`) with states `[MAXIMIZED, ACTIVATED]` (and `FULLSCREEN` if requested by the client).
  - Child dialogs (`xdg_toplevel.set_parent`) center over their parent without replacing the parent in the background; `xdg_popup`s position relative to their parent anchor rect, clamped to output bounds via `xdg_positioner` constraint adjustment.
  - Opening a new toplevel pushes it onto the focus stack; closing (`destroy` / unmap) pops it and activates the previous toplevel.
  - Window metadata (`window_id`, `title`, `app_id`) is exposed to Android for the toolbar switcher and close button (`xdg_toplevel.close`).
- **Frame pacing & battery**:
  - `wl_surface.frame` callbacks queue on the surface and fire only when the host reports a VSync frame completion (`Compositor::on_vsync(timestamp_ms)`).
  - When `DisplayActivity` is stopped/backgrounded or `Privacy.locked` is true, VSync ticks stop—clients waiting on `wl_surface.frame` naturally pause rendering and burn zero GPU/CPU cycles.
- **Buffer release contract**:
  - After the renderer uploads a `wl_shm` buffer's dirty rectangles into its GL texture, the compositor immediately emits `wl_buffer.release` so single-buffered and double-buffered clients can reuse slots without stalling.

#### Built-in XKB Keymap (No `libxkbcommon` Dependency)

`wl_keyboard.keymap(XKB_V1, fd, size)` requires a valid XKB text keymap file descriptor. `core/wayland` embeds a compact, standard `evdev` US-ASCII XKB keymap string (~10 KiB, covering `KEY_ESC` through `KEY_F12`, modifiers `Shift`/`Ctrl`/`Alt`/`Super`/`CapsLock`, arrows, navigation, and numpad) written into a sealed `memfd` (`MFD_CLOEXEC | MFD_ALLOW_SEALING` with `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL`) and shared read-only with connecting clients. This satisfies `libxkbcommon` in GTK, Qt, SDL, Firefox, and Xwayland with zero native C libraries.

#### `DisplaySink` Trait (Host Abstraction)

`core/wayland` communicates outward through a small `DisplaySink` trait:

```rust
pub trait DisplaySink: Send + Sync {
    /// A committed scene update is ready to render; wake the GLES thread.
    fn request_frame(&self);
    /// Window list changed (first window mapped, title changed, last window closed).
    fn on_windows_changed(&self, windows: Vec<WindowSummary>, active_id: Option<u64>);
    /// Focused surface enabled/disabled text-input-v3 or moved cursor rect.
    fn on_ime_state(&self, active: bool, cursor_rect: Option<Rect>);
    /// Guest set clipboard selection (UTF-8 text read asynchronously off the compositor loop).
    fn on_guest_clipboard(&self, text: String);
}
```

In `cargo test`, a `MockDisplaySink` records frames, window lists, IME transitions, and clipboard text while allowing tests to inspect rendered RGBA pixel buffers directly.

---

### 3. Host OpenGL ES Renderer & Android Native Bridge (`hosts/android`)

Affected modules: `android/native`, `android/build`.

#### Build & Linking (`hosts/android/build.rs`, `hosts/android/Cargo.toml`)

- Add `appine-wayland` (`core/wayland`) to `hosts/android/Cargo.toml`.
- Link NDK system libraries already guaranteed on API 30+:
  - `cargo:rustc-link-lib=EGL`
  - `cargo:rustc-link-lib=GLESv3`
  - `cargo:rustc-link-lib=android` (for `ANativeWindow_fromSurface` / `ANativeWindow_release`)
- Zero third-party C/C++ or Rust crates, zero new `NoticesTask` entries.

#### Lazy EGL / OpenGL ES 3.0 Render Thread (`hosts/android/src/display.rs`)

- **Lifecycle**:
  - Starting the kernel with `gui = true` starts the lightweight Wayland compositor loop thread (`appine-wayland`) and registers `/run/appine/wayland-0`, but creates **no** EGL display, **no** GLES context, and **no** render thread.
  - When `DisplayActivity`'s `SurfaceView` calls `surfaceCreated(surface)` / `surfaceChanged(surface, w, h)`, JNI converts `Surface` via `ANativeWindow_fromSurface` and hands it to the lazy `appine-gles` render thread (creating EGL 1.4 + OpenGL ES 3.0 context + `EGLSurface` on demand).
  - On `surfaceDestroyed()`, `appine-gles` destroys its `EGLSurface` (and tears down the EGL context) and pauses frame callbacks, while the Wayland compositor keeps all guest clients, surfaces, and committed `wl_shm` pools intact so returning to `DisplayActivity` or rotating the screen redraws instantaneously without killing any guest app.
- **Compositing pipeline**:
  - Maintains one `GL_TEXTURE_2D` per live Wayland surface (reallocated only when dimensions change).
  - On each VSync when dirty:
    1. Snapshots the ordered visible layer list (active toplevel, synchronized/desync subsurfaces, transient dialogs, popups, software cursor) from `core/wayland`.
    2. For each layer with pending `wl_shm` damage: maps/reads the `wl_shm_pool` backing under `SIGBUS` guard (see Invariants), uploads only the bounding damage rect via `glTexSubImage2D` (`GL_UNPACK_ROW_LENGTH` handles arbitrary `stride`), then notifies `core/wayland` to send `wl_buffer.release`.
    3. Renders layers back-to-front with a minimal GLES 3.0 shader handling `ARGB8888`/`XRGB8888` (`BGRA`→`RGBA` channel swizzle and opaque alpha override for `XRGB8888`), `wp_viewport` UV crop, and bilinear/nearest filtering (`glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA)` for premultiplied Wayland alpha).
    4. Draws the pointer cursor last (either the client's `wl_pointer.set_cursor` surface bitmap at its hotspot offset, or a crisp built-in arrow cursor when touchpad mode is active and no custom cursor is set).
    5. Calls `eglSwapBuffers` and triggers `Compositor::on_vsync(now_ms)`.

#### JNI Surface (`Native.kt`, `hosts/android/src/lib.rs`)

Extend `RegisteredMachine` with `display: Option<Arc<AndroidDisplay>>` (all JNI functions wrapped in `guarded!`):

| JNI Method | Contract |
| --- | --- |
| `start(store: String, tier: Int, gpu: Boolean, gui: Boolean): Long` | Attaches `AndroidDisplay` when `gui == true`, passing it to `Machine::start_with_devices`. |
| `hasGui(machine: Long): Boolean` | Lock-free check of whether the machine started with Wayland display support. |
| `displayAttachSurface(machine: Long, surface: Surface, widthPx: Int, heightPx: Int, density: Float, scaleOverride: Float)` | Installs/resizes `ANativeWindow` and updates `wl_output` + `xdg_toplevel` configure. |
| `displayDetachSurface(machine: Long)` | Detaches `ANativeWindow`, destroys `EGLSurface`, and pauses VSync frame callbacks. |
| `displayVsync(machine: Long, timestampMs: Long)` | Driven by `Choreographer.FrameCallback` while `DisplayActivity` is visible and unlocked. |
| `displaySetScale(machine: Long, scaleOverride: Float)` | Updates logical scale (`0f` = Auto, or explicit `1.0f`/`1.25f`/`1.5f`/`2.0f`) and reconfigures output & windows. |
| `displayPointerMotion / Button / Axis` | Injects pointer events (both touchpad-translated and hardware mouse/trackpad). |
| `displayTouch(machine: Long, action: Int, id: Int, x: Float, y: Float, timeMs: Int)` | Injects direct touch events (`wl_touch`). |
| `displayKey(machine: Long, linuxKeycode: Int, pressed: Boolean, modsMask: Int, timeMs: Int)` | Injects `wl_keyboard` key and modifier state. |
| `displayImePreedit / Commit / DeleteSurrounding` | Routes Android `InputConnection` text to `zwp_text_input_v3` (with automatic `wl_keyboard` ASCII fallback when `text_input_v3` is inactive). |
| `displaySetClipboard(machine: Long, text: String?)` | Updates host clipboard selection offer (called only when foreground and unlocked). |
| `displayWindows(machine: Long): Array<String>?` | Returns active window summaries (`id\ttitle\tappId\tactive`) for the toolbar switcher. |
| `displayActivateWindow / CloseWindow(machine: Long, windowId: Long)` | Switches focused toplevel or sends `xdg_toplevel.close`. |

To avoid JNI upcall churn on the render hot path, `Native.poll` (or a lightweight callback listener registered by `TerminalService`) reports display state transitions (`hasWindows`, `firstWindowMapped`, `imeActive`, `guestClipboardText`) safely onto the Android main thread.

---

### 4. Android UI, Input, Privacy, Settings & Guest Setup (`android/`)

Affected modules: `android/service`, `android/settings`, `android/terminal`, `android/setup`, `android/privacy`, `android/build`, and a new `android/display` module.

#### Settings Toggle & Service Integration

- **`Settings.kt`**: Add `KEY_GUI = "gui"` (default `false`), `gui(context)` / `setGui(context, on)`.
- **`SettingsActivity.kt`**: Under **Debugging** (alongside **Vulkan GPU**), add **Graphical display** switch with summary explaining that it is experimental and runs Wayland apps, restarting the Linux environment on change.
- **`TerminalService.kt`**:
  - Captures `gui = Settings.gui(this)` on startup alongside `tier` and `gpu`.
  - Passes `gui` to `Rootfs.prepareStart(...)` and `Native.start(store, tier, gpu, gui)`.
  - Tracks live `displayWindowCount` and `guiAvailable`, notifying `MainActivity` and `DisplayActivity` via `TerminalService.Listener`.
  - When `displayWindowCount` transitions `0 -> 1` while `MainActivity` is resumed and unlocked (`!Privacy.locked`), launches `DisplayActivity` automatically. When `displayWindowCount` drops to `0`, `DisplayActivity` finishes cleanly and returns to `MainActivity`.
  - Adds a compact GUI button to `TabBarView` / `MainActivity` **only when `displayWindowCount > 0`**, keeping the terminal UI 100% unchanged when no GUI app is running.

#### `DisplayActivity` (`android/app/src/main/java/io/github/mthli/appine/DisplayActivity.kt`)

- Registered in `AndroidManifest.xml` as `android:exported="false"`, `android:launchMode="singleTop"`, `android:windowSoftInputMode="stateAlwaysHidden|adjustResize"`, and `android:configChanges="orientation|screenSize|smallestScreenSize|screenLayout|keyboard|keyboardHidden|navigation|uiMode"`.
- Extends `FragmentActivity` so `MainApplication`'s `Privacy.install` automatically wraps it with:
  - `FLAG_SECURE` + `SurfaceView.setSecure(Settings.privacyMode(this))` (updated on mode changes).
  - Fullscreen `privacy_shield.xml` overlay and biometric/credential unlock gate.
  - Complete input, VSync, and clipboard gating whenever `Privacy.locked` is true.
- **Layout**:
  - Fullscreen edge-to-edge `SurfaceView` filling the window (resizing cleanly when the soft keyboard opens via `WindowInsetsCompat`, triggering `xdg_toplevel.configure` so text fields stay visible above the IME).
  - Compact draggable/collapsible floating pill toolbar at the top/side edge (auto-fades to low opacity when idle, never blocking screen edges permanently) with quick actions:
    1. **Switch to Terminal** (brings `MainActivity` to front without closing GUI windows)
    2. **Windows** (badge count; opens a lightweight popup list to switch or close toplevels when > 1 window is open)
    3. **Touch mode** (`Touchpad` / `Direct Touch` toggle, persisted per preference)
    4. **Keyboard** (manually show/hide Android soft keyboard + extra-keys bar)
    5. **Scale** (`Auto` / `100%` / `125%` / `150%` / `200%` quick picker)
    6. **Close active window** (sends `xdg_toplevel.close`)
  - Compact single-row **GUI Extra Keys Bar** (shown only when the soft keyboard is visible, anchored directly above the IME): `Esc`, `Tab`, `Ctrl`, `Alt`, `Super`, `←`, `↓`, `↑`, `→`, reusing `ExtraKeysView`'s one-shot and double-tap lock modifier semantics.

#### Touch, Pointer, Keyboard, and IME Input

1. **Hardware input (`SOURCE_MOUSE`, `SOURCE_TOUCHPAD`, `SOURCE_KEYBOARD`)**:
   - Hover (`ACTION_HOVER_MOVE`), button press/release (left/right/middle/back/forward), scroll wheel (`AXIS_VSCROLL` / `AXIS_HSCROLL`) map directly to `wl_pointer`.
   - Hardware `KeyEvent`s translate Android `KEYCODE_*` to Linux `evdev` scancodes (`KEY_*`) and update XKB modifier masks (`Shift`, `Ctrl`, `Alt`, `Super`, `CapsLock`).
2. **Virtual Touchpad Mode (default for touchscreen fingers)**:
   - Single-finger drag: relative pointer movement with gentle velocity acceleration, clamped to logical viewport bounds; moves cursor visibly even when no button is pressed (enabling hover tooltips/menus).
   - Single-finger tap: left click (`BTN_LEFT` down + up).
   - Double-tap and hold + drag: left button held drag (text selection, scrollbar drag, drag-and-drop).
   - Two-finger tap: right click (`BTN_RIGHT`).
   - Two-finger vertical/horizontal drag: smooth scroll (`wl_pointer.axis` + `wl_pointer.axis_source(FINGER)`).
   - Three-finger tap: middle click (`BTN_MIDDLE`).
3. **Direct Touch Mode (toggleable)**:
   - Maps multi-touch pointers (`ACTION_DOWN`, `ACTION_POINTER_DOWN`, `ACTION_MOVE`, `ACTION_UP`, `ACTION_CANCEL`) directly to `wl_touch` in surface-local logical coordinates.
4. **Dual-track Soft Keyboard & IME**:
   - Custom `DisplayInputView` overrides `onCreateInputConnection` to handle `setComposingText`, `commitText`, `deleteSurroundingText`, `sendKeyEvent`, and `performEditorAction`.
   - When the compositor reports `imeActive == true` (client enabled `zwp_text_input_v3`):
     - Preedit and UTF-8 commits (including Chinese pinyin, Japanese/Korean IME, swipe typing, emoji) route directly to `zwp_text_input_v3.preedit_string` + `commit_string` + `done`.
     - Opening a text field can auto-summon the soft keyboard when the user tapped inside the surface.
   - When `imeActive == false` (Xwayland, older SDL2, terminal emulators without `text-input-v3`):
     - Printable ASCII, newline, tab, and backspace from `commitText` / `deleteSurroundingText` automatically synthesize `wl_keyboard` key down/up events (with Shift modifier as needed) combined with any latched modifier from the GUI Extra Keys Bar.

#### Clipboard Sync Rules

- **Android → Guest**: On `DisplayActivity.onWindowFocusChanged(true)` and `onResume()` (only when `!Privacy.locked`), read `ClipboardManager.primaryClip` plain text (bounded, e.g., ≤ 1 MiB) and push via `Native.displaySetClipboard`. The compositor advertises it via `wl_data_device.selection` **only** to the currently keyboard-focused surface. On `onPause()` or `Privacy.locked`, clear the host offer so backgrounded clients cannot read stale system clipboard data.
- **Guest → Android**: When the focused guest client calls `wl_data_device.set_selection` with a valid interaction serial, the compositor requests `text/plain;charset=utf-8` (or `UTF8_STRING` / `text/plain`) via `wl_data_source.send(mime, host_write_pipe)`, reads up to 1 MiB asynchronously on a bounded reader, and delivers it to `DisplayActivity` to write into Android's `ClipboardManager` (skipped if locked or backgrounded).

#### Scaling & Resolution Defaults

- Physical surface size `(W_px, H_px)` and Android `DisplayMetrics.density` determine the `Auto` logical scale:
  - Compute `raw = density.coerceIn(1.0f, max_scale)` where `max_scale = (min(W_px, H_px) / 540.0).max(1.0)`, then snap down to `0.25` increments (`floor(raw * 4) / 4`, clamped `>= 1.0`). On a 1080×2340 2.75×–3.0× phone, `Auto` picks exact integer `2.0×` → `540 px` logical width (fitting Firefox's ~500 px minimum-width chrome and letting non-fractional GTK3/Firefox/Xwayland clients render crisp 1:1 `2×` buffers via `GL_NEAREST`), while tablets naturally follow native display density.
  - Advertise `wp_fractional_scale_v1.preferred_scale(round(scale * 120))` and `wl_output.scale(ceil(scale))` (matching standard Wayland fractional-scale protocol semantics: clients supporting `wp_fractional_scale_v1` render at exact fractional pixel size and set `wp_viewport.set_destination(logical_w, logical_h)`; legacy clients render at integer `ceil(scale)` and GLES downscales cleanly).
  - Manual scale overrides (`100%`, `125%`, `150%`, `200%`, `Auto`) persist in activity/display preferences and immediately fire `wl_output` + `wp_fractional_scale_v1` + `xdg_toplevel.configure`.

#### Guest Environment & `appine-x11` Helper (`android/setup`)

- **`profile.sh`** (updated via existing unchanged-file upgrade mechanism in `Rootfs.kt`):
  - When `/run/appine/wayland-0` is readable/writable (i.e. GUI toggle is on):
    - Ensures a per-user `0700` runtime directory `/run/user/$(id -u)` exists and exports `XDG_RUNTIME_DIR="/run/user/$(id -u)"` (if unset).
    - Creates/updates symlink `$XDG_RUNTIME_DIR/wayland-0 -> /run/appine/wayland-0` and exports `WAYLAND_DISPLAY=wayland-0` and `XDG_SESSION_TYPE=wayland`.
    - Exports toolkit hints only where harmless (`MOZ_ENABLE_WAYLAND=1`, `QT_QPA_PLATFORM="wayland;xcb"`, `SDL_VIDEODRIVER=wayland,x11`, `GDK_BACKEND=wayland,x11`, `ELECTRON_OZONE_PLATFORM_HINT=auto`) so unmodified Alpine/Debian packages prefer native Wayland automatically while falling back gracefully if `DISPLAY` is set.
- **`/usr/local/bin/appine-x11`** (installed by `Rootfs.prepareStart` when `gui == true`, parallel to `appine-gpu.sh`):
  - Checks that `/run/appine/wayland-0` exists and `command -v Xwayland` succeeds (otherwise prints distro-specific install instructions: `apk add xwayland` on Alpine or `apt install xwayland` on Debian).
  - Picks an unused X display number (`:0`..`:9`), launches rootful `Xwayland :<N> -host-grab -decorate=no` (or plain rootful `Xwayland :<N>` matching Xwayland 24+ flags) with `-displayfd` readiness synchronization, exports `DISPLAY=:<N>`, runs the user's command (e.g., `appine-x11 startxfce4` or `appine-x11 xclock`), and cleanly terminates that `Xwayland` instance when the command exits.

---

## Key Invariants and Edge Cases

1. **BKL isolation**:
   - All Wayland protocol decoding, `wl_shm` `mmap`/reads, EGL/GLES calls, and clipboard pipe reads run **completely off the BKL**.
   - `DisplayBackend::accept`, `DisplayConnection::send/recv/readiness` hold only short leaf mutexes and never wait on the Android main thread or GLES thread (preventing 2 s BKL watchdog stalls).
2. **Zero-copy `wl_shm` safety & `SIGBUS` defense**:
   - A buggy or malicious guest client can `ftruncate` a `wl_shm` backing `memfd`/file smaller than the committed buffer size, which would raise `SIGBUS` when the host reads pixels during `glTexSubImage2D`!
   - Defense in depth:
     1. Before mapping a `wl_shm_pool`, validate `fstat(fd).st_size >= pool_size`, check `stride * height + offset <= pool_size` with checked arithmetic, and refuse mapping if `st_size` is insufficient (`WL_SHM_ERROR_INVALID_FD`).
     2. For `memfd`s where sealing is allowed (`F_GET_SEALS` succeeds without `F_SEAL_SEAL`), check `F_SEAL_SHRINK`; for unsealed files/memfds, install a lightweight per-thread `SIGBUS` `sigsetjmp` guard around pixel copy (or copy via `pread` fallback when unsealed) so a truncated guest shm buffer can **never** crash the Android app process—it only disconnects the misbehaving client with a protocol error.
3. **16 KiB host page size compatibility**:
   - All `mmap` calls on guest `wl_shm` pools align offsets to `hal::page_size()` (`4 KiB` or `16 KiB`) and never assume 4 KiB pages.
4. **Client crash (`SIGKILL` / OOM) and Activity lifecycle decoupling**:
   - Dropping a guest process's fd table calls `DisplayConnection::close()`, immediately destroying that client's Wayland surfaces, popups, buffers, and grabs, and updating the window stack.
   - Rotating the device, splitting the screen, or pressing Home destroys and recreates `DisplayActivity`'s `SurfaceView` without disconnecting Wayland clients; `appine-gles` simply attaches the new `ANativeWindow` and redraws the current committed scene.
5. **Shutdown ordering**:
   - `Machine::shutdown` / `stop` / `drop` invokes `DisplayBackend::shutdown()`, closing all client connections, stopping the `appine-wayland` loop, and joining/stopping `appine-gles` before releasing `HostFd` mappings.
6. **Privacy Mode surface protection**:
   - On Android, window-level `FLAG_SECURE` alone does not always cover a `SurfaceView`'s independent hardware compositor layer on all OEMs; `DisplayActivity` explicitly calls `surfaceView.setSecure(Settings.privacyMode(this))` before surface creation (recreating the `SurfaceView` if privacy mode toggles while active) and blanks/pauses rendering while locked.

---

## Phased Implementation Plan

### Phase 1 — Kernel Host-Bridged `AF_UNIX` & Pipe Bridge (`core/kernel`) — Completed
- Added `appine_hal::{dup_owned, pipe_nonblock, eventfd_nonblock}` in `core/hal/src/lib.rs`.
- Added `core/kernel/src/display.rs` (`DisplayBackend`, `DisplayConnection`, `HostFd`, `HostMessage`) and `FileKind::HostOwned(OwnedFd)` across `fd.rs`, `pseudo.rs`, `stub.rs`, `syscall/fs.rs`, `syscall/mem.rs`, and `syscall/poll.rs`.
- Extended `core/kernel/src/unix.rs`, `syscall/unix.rs`, and `pseudo.rs` with `Link::HostListening` and `Link::HostStream`.
- Added `Pipe::external_sources` / `PipeCore::has_external_source` (`attach_external_source`, `probe_external`, `external_wait_fds`, `pull_external`) in `core/kernel/src/pipe.rs` (disabling `FastPipe` when attached) and wired `syscall/fs.rs` + `syscall/poll.rs` (including `WakeObjects` → `Dynamic` epoll demotion) for both `Link::HostStream` and `Pipe` external sources.
- Exposed `/run/appine/wayland-0` in `RUN_MOUNT` when `display.is_some()` via `Machine::start_with_devices(options, gpu, audio, display)` and off-BKL `DisplayBackend::shutdown()` in `Machine::kill_all`.
- **Verification**: Unit tests in `core/kernel/src/syscall/display_tests.rs` (5 tests) and end-to-end guest tests in `hosts/cli/tests/display.rs` + `tests/guest/display.c` (2 tests across Tier 0 & Tier 1) verifying `connect`, `SO_PEERCRED`, `FIONREAD`, `sendmsg`/`recvmsg`, `SCM_RIGHTS` (`memfd` guest→host, `memfd` host→guest `mmap`, guest pipe→host write with pre-registered `epoll`, host pipe→guest write), `ppoll`/`epoll` (LT + ET), `SIGKILL` cleanup, off-BKL `shutdown()`, and absence of `/run/appine/wayland-0` when disabled. Refreshed affected `.agents/maps/` files.

### Phase 2 — Zero-Dependency Wayland Compositor Core (`core/wayland`) — Completed
- Added workspace crate `core/wayland` (`appine-wayland`, dependencies: `appine-kernel`, `appine-hal`, `libc`—zero new external crates) implementing `DisplayBackend` / `DisplayConnection` (`ClientTransport`) with an off-BKL `appine-wayland` worker thread and acyclic lock ordering.
- Implemented binary wire codec (`wire.rs`), protocol constants (`protocol.rs`), embedded sealed static evdev US XKB keymap memfd (`keymap.rs`), 16 KiB-aligned `wl_shm_pool` / `wl_buffer` backing (`shm.rs`, zero-copy `MAP_SHARED` for `F_SEAL_SHRINK` memfds + `SIGBUS`-proof `pread` for unsealed fds + buffer reuse release tokens), and scene graph / software RGBA compositor (`scene.rs`: `SceneSnapshot`, `SceneLayer`, `OutputConfig`, `DisplaySink`).
- Implemented core + extension protocol state machine (`state/{mod,core_proto,xdg,commit,scene_build,seat}.rs`, `compositor.rs`): `wl_display`, `wl_registry`, `wl_callback`, `wl_compositor`, `wl_surface`, `wl_region`, `wl_subcompositor`/`wl_subsurface` (sync caching & Z-ordering), `wl_shm`, `wl_output`, `wl_seat` (`wl_pointer` + cursor, `wl_keyboard`, `wl_touch`), `xdg_wm_base` / `xdg_positioner` / `xdg_surface` / `xdg_toplevel` (maximized stack + centered child dialogs) / `xdg_popup` (constraint clamping + grab dismissal + v3 reposition), `zxdg_decoration_manager_v1` (`SERVER_SIDE`), `wp_viewporter`, and `wp_fractional_scale_manager_v1`.
- **Verification**: 2 wire codec unit tests + 12 headless protocol/pixel integration tests in `core/wayland/tests/compositor.rs`, plus end-to-end guest integration test in `hosts/cli/tests/wayland.rs` + `tests/guest/wayland_shm.c` (across Tier 0 & Tier 1 verifying UID 1000 connect via symlink, keymap memfd `mmap`, fractional scale, `SERVER_SIDE` decoration, 4-quadrant RGBA rendering, `wl_buffer.release` + VSync `wl_surface.frame`, reused buffer partial `damage_buffer`, dynamic output resize `configure`, unsealed `pread` frame, and clean `xdg_toplevel.close` disconnect). Refreshed `.agents/maps/harness/cli.md`.

### Phase 3 — Android GLES Renderer, Settings Toggle & `DisplayActivity` MVP (`hosts/android`, `android/`) — Completed
- Implemented `hosts/android/src/display.rs` (`AndroidDisplay` wrapping `WaylandCompositor`): lazy EGL 1.4 / GLES 3.0 render thread (`appine-gles`) spawned only on `displayAttachSurface` and synchronously joined on `displayDetachSurface` / teardown, zero-copy `GL_UNPACK_ROW_LENGTH` upload for `F_SEAL_SHRINK` `wl_shm` memfds + `SIGBUS`-proof `pread` fallback for unsealed fds, BGRA→RGBA swizzle fragment shader, 16×16 premultiplied fallback arrow cursor, adaptive scaling, and coalesced `DisplayListener` (`onWindowsChanged`, `onFrameRequested`).
- Added minimal `wl_data_device_manager` (v3) / `wl_data_device` / `wl_data_source` global & protocol handling in `core/wayland` so real production clients such as `foot` start cleanly (full Android clipboard bridging remains in Phase 5).
- Extended `hosts/android/{Cargo.toml,build.rs,src/lib.rs}` (linking NDK `EGL`/`GLESv3` and workspace `appine-wayland` with zero new third-party dependencies), `Native.kt`, `proguard-rules.pro`, `Settings.kt`, `SettingsActivity.kt` (opt-in **Graphical display** switch under Debugging with restart confirmation), `Diagnostics.kt` (`, Wayland GUI`), `TerminalService.kt`, `TabBarView.kt` (conditional `□` display button), `MainActivity.kt` (auto-open on `0 -> >0` mapped windows while resumed and unlocked), `Rootfs.kt` (`REPLACED_PROFILES`), `profile.sh` (`XDG_RUNTIME_DIR`, `wayland-0` symlink, `WAYLAND_DISPLAY`, toolkit hints), `login.sh` (`0700` `/run/user/$uid` pre-creation), `AndroidManifest.xml`, and all 5 localized `strings.xml` files.
- Implemented `DisplayActivity.kt` MVP (`SurfaceView` with `setSecure` under Privacy Mode, `WindowInsetsCompat` system bars/cutout/IME padding, `Choreographer` VSync pacing, auto-finish on last window close, and collapsible auto-fading floating toolbar for Terminal ↔ GUI switch and active-window close).
- **Verification**: `cargo fmt --check`, `scripts/dev cargo clippy --workspace --all-targets -- -D warnings`, `scripts/dev cargo test -p appine-wayland` (14 tests), `scripts/dev cargo test -p appine-run --test wayland --test display` (3 tests), Android NDK release clippy (`-D warnings`), `./gradlew testDebugUnitTest assembleDebug lintDebug`, and instrumentation suite `DisplayTest` (5 tests) + `LicenseTest` (2 tests) verified on both **4 KiB-page** (`Pixel_4a_API_34`) and **16 KiB-page** (`Qenix_16K_API_37`) arm64 Android emulators—including `PixelCopy` visual/animation/color-swizzle verification of real `weston-simple-shm` and `foot` on **Alpine 3.24** and `foot` on **Debian 13**, Terminal ↔ GUI switching with lazy `appine-gles` teardown, and zero BKL stalls. Refreshed affected `.agents/maps/` files.

### Phase 4 — Full Input Stack (Touchpad, Direct Touch, Hardware Input, IME & Extra Keys) — Completed
- Added `zwp_text_input_manager_v3` / `zwp_text_input_v3` (v1) protocol in `core/wayland/src/{protocol.rs,keymap.rs,state/text_input.rs}` with double-buffered commit state, per-object `commit_serial` `done` handshakes, focus `enter`/`leave` synchronization, `DisplaySink::on_ime_state`, UTF-16→UTF-8 surrounding deletion, and automatic `wl_keyboard` ASCII fallback (plus latched `Ctrl`/`Alt`/`Super` modifier routing and Enter CR handling), alongside relative pointer deltas (`pointer_motion_delta`), cursor visibility toggling (`set_cursor_visible`), and `wl_pointer.axis` auto-enter.
- Extended `hosts/android/src/{display.rs,lib.rs}`, `Native.kt`, `proguard-rules.pro`, and `TerminalService.kt` with 10 input/IME JNI entry points (`displayPointerMotion`, `displayPointerDelta`, `displayPointerButton`, `displayPointerAxis`, `displaySetCursorVisible`, `displayTouch`, `displayKey`, `displayImePreedit`, `displayImeCommit`, `displayImeDeleteSurrounding`) and `DisplayListener.onImeState` (`onDisplayImeState`).
- Implemented the Android display input stack (`DisplayKeys.kt`, `DisplayTouchpad.kt`, `DisplayExtraKeysView.kt`, `DisplayInputView.kt`), persisted `Settings.displayDirectTouch` preference (defaulting to virtual touchpad), and integrated them into `DisplayActivity.kt` with Touchpad↔Direct Touch and keyboard toolbar buttons, IME-attached single-row extra keys (`ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`, arrows with one-shot/long-press lock), auto-IME on recent surface tap, Privacy Mode gating, and 5-locale string resources.
- **Verification**: `cargo fmt --check`, `scripts/dev cargo test -p appine-wayland` (17 tests, including `zwp_text_input_v3` CJK preedit/commit/delete + fallback and pointer delta/cursor visibility/axis auto-enter), `scripts/dev cargo test -p appine-run --test wayland`, workspace `clippy --all-targets -- -D warnings`, Android NDK arm64 release `clippy -- -D warnings`, `./gradlew testDebugUnitTest lintDebug` (including 8 JVM unit tests in `DisplayInputUnitTest`), and instrumentation suites `DisplayTest` (all 5 Alpine/core tests, including new `alpineFootInputImeExtraKeysAndTouchpad` verifying hardware keys, `zwp_text_input_v3` Chinese UTF-8 `"你好世界"`, Backspace fallback, Extra Keys one-shot/locked `Ctrl`, 1/2/3-finger touchpad clicks & 2-finger scroll, hardware mouse wheel scroll, and Direct Touch toggle live against real `foot`) + `LicenseTest` (2 tests) on both **4 KiB-page** (`Pixel_4a_API_34`) and **16 KiB-page** (`Qenix_16K_API_37`) arm64 emulators with zero BKL stalls. Refreshed affected `.agents/maps/` files.

### Phase 5 — Clipboard, Multi-Window Switcher, Manual Scaling, Privacy & `Xwayland` — Completed
- Implemented full `wl_data_device_manager` (v3) / `wl_data_device` / `wl_data_source` / `wl_data_offer` clipboard bridge in `core/wayland/src/state/data_device.rs` (server-allocated `wl_data_offer` IDs `0xff00_0000..` without `wl_display.delete_id`, keyboard-focus selection enforcement, host clipboard epoch revocation + identical-text deduplication, guest-to-guest arbitrary MIME forwarding, and off-lock bounded 1 MiB async pipe I/O with thread-local `SIGPIPE` blocking).
- Wired `Native.displaySetClipboard`, `DisplayListener.onGuestClipboard` (preserved in `proguard-rules.pro`), and `TerminalService.Listener.onDisplayGuestClipboard` across `hosts/android/src/{display.rs,lib.rs}`, `Native.kt`, and `TerminalService.kt`.
- Added persisted `Settings.displayScale` (`0f` = Auto, `1.0f`/`1.25f`/`1.5f`/`2.0f`), toolbar multi-window switcher/closer dialog (with live window-count badge) and manual HiDPI scale picker dialog (both protected via `showPrivate()`), foreground-only unlocked bidirectional Android `ClipboardManager` sync, and Privacy Mode hardening (`Privacy.Listener.onPrivacyLocked` triggered from `Gate.cover()`, immediate dialog dismissal / clipboard revocation / surface detach while locked, and `SurfaceView.setSecure` recheck on resume/mode changes) across `DisplayActivity.kt`, `Settings.kt`, `Privacy.kt`, and all 5 localized `strings.xml` files.
- Added `/usr/local/bin/appine-x11` (`android/app/src/main/assets/appine-x11.sh`) installed by `Rootfs.prepareStart(..., gui = true)` (`Rootfs.ensureX11Command`) using rootful `Xwayland -noreset -displayfd 3` with POSIX FIFO readiness sync and isolated child X11 toolkit environment (`DISPLAY`, `XDG_SESSION_TYPE=x11`, `GDK_BACKEND=x11`, `QT_QPA_PLATFORM=xcb`, `SDL_VIDEODRIVER=x11`, `unset WAYLAND_DISPLAY`), plus root pre-creation of `1777` `/tmp/.X11-unix` in `login.sh` when Wayland display is active.
- **Verification**: `cargo fmt --check`, `scripts/dev cargo clippy --workspace --all-targets -- -D warnings`, `scripts/dev cargo test -p appine-wayland` (20 tests: 3 unit + 17 integration including host→guest paste/revocation/dedup/>128 KiB/closed-pipe, guest→host focus enforcement, and guest→guest custom-MIME forwarding), `scripts/dev cargo test -p appine-run --test wayland --test display` (3 tests), Android NDK arm64 release `clippy -- -D warnings`, `./gradlew testDebugUnitTest lintDebug` (including new `StartConfigTest` and `DisplayInputUnitTest` cases), and instrumentation suites `DisplayTest` (7 Alpine/core cases, including new `alpineClipboardSwitcherScaleAndPrivacy` verifying Android→`foot` UTF-8 paste, `wl-copy`→Android clipboard, 100%→200% scale picker `foot` resize `108→56` cols, multi-window switcher/closer, `SIGKILL` recovery, and Privacy Mode `FLAG_SECURE`/`setSecure`/GLES-pause/clipboard-block, plus `alpineAppineX11RootfulXwayland` verifying UID 1000 `appine-x11` with Alpine `xwayland` 24.1.15 + `mesa-egl` + `xkbcomp` + `xkeyboard-config`, blue `xsetroot` `PixelCopy`, dynamic `xrandr` resize `1080×1291 → 540×646`, and clean teardown) + `PrivacyTest` (7 cases) + `LicenseTest` (2 cases) verified on both **4 KiB-page** (`Pixel_4a_API_34`) and **16 KiB-page** (`Qenix_16K_API_37`) arm64 emulators with zero BKL stalls. Refreshed affected `.agents/maps/` files.

### Phase 6 — Maps, Documentation & Polish — Completed
- Verified heavy real-world workloads in `DisplayTest` (`guiHeavy=true`, 4 new tests) with `PixelCopy` inspection across GTK3 `mousepad` (`zwp_text_input_v3` CJK IME, right-click `xdg_popup`, `Ctrl+S`, clipboard), GTK4 `gtk4-demo` (out-of-the-box Cairo/SHM fallback), `mpv --vo=wlshm --ao=alsa` (concurrent video + virtual ALSA audio), `appine-x11` running `openbox` + `xclock` + `xterm` (hardware keyboard + IME fallback via Xwayland XKB), and native Wayland `firefox` (multi-subsurface rendering, touchpad scroll, right-click `xdg_popup`).
- Applied two compatibility/UX fixes surfaced by real-app inspection: set `DisplayActivity` `windowSoftInputMode="stateAlwaysHidden|adjustResize"` so GUI apps open fullscreen when launched from `MainActivity`, and raised Auto scaling's minimum logical edge from `480 px` to `540 px` (snapped down in `0.25` steps) so 1080p phones pick exact integer `2.0×` (`540 px` logical width, avoiding Firefox toolbar clipping and cutting non-fractional software rendering pixels by ~44%).
- Created full source-verified module maps `.agents/maps/wayland.md` (16 claims independently verified) and `.agents/maps/android/display.md` (12 claims independently verified); audited `.agents/MODULES.md` (`android/native` updated with `hosts/android/src/display.rs`) and refreshed `.agents/maps/kernel/procfs.md`, `.agents/maps/android/build.md`, and `.agents/maps/android/tests.md`.
- Hardened `core/wayland` and `android/display` against edge-case defects surfaced during adversarial map verification: rejected self-parented/role-less `xdg_popup` parents and bounded `xdg_surface_global_geo_origin` recursion (depth 16), kept popup grabs alive when clicking/touching popup subsurfaces, closed the `DisplayBackend::accept` vs `Compositor::stop()` TOCTOU race, preserved queued fds on zero-byte `ClientTransport::recv`, flushed cached commits on desync grandchildren and empty-cache intermediate sync subsurfaces, emitted `wl_keyboard.leave` / `zwp_text_input_v3.leave` / IME reset on focused `wl_surface.destroy`, released overwritten pending `wl_surface.attach` buffers, restricted `wl_pointer.set_cursor` to the pointer-focused client, tracked stylus button releases and mouse `ACTION_CANCEL` cleanly in `DisplayInputView`, cleared active native preedit on `onCreateInputConnection`, and updated the last key's width remainder in `DisplayExtraKeysView.onMeasure`.
- Added user setup instructions (Alpine & Debian) and verified compatibility/performance notes below and in `android/README.md`.
- **Verification**: `cargo fmt --check`, `scripts/dev cargo clippy --workspace --all-targets -- -D warnings`, `scripts/dev cargo test -p appine-wayland` (25 tests: 3 unit + 22 integration, including 5 new regression tests), `scripts/dev cargo test -p appine-run --test wayland --test display` (3 tests), Android NDK arm64 release `clippy -- -D warnings`, `./gradlew testDebugUnitTest assembleDebug lintDebug`, and all 11 Alpine/core + heavy-workload `DisplayTest` cases green with zero BKL stalls on both **4 KiB-page** (`Pixel_4a_API_34`) and **16 KiB-page** (`Qenix_16K_API_37`) arm64 emulators.

---

## Testing and Verification

### 1. Kernel & Compositor Tests (`scripts/dev cargo test --workspace`)

- **Bridge & `SCM_RIGHTS`**: Path resolution of `/run/appine/wayland-0`, permissions (`0666`), UID 1000 connect, `memfd` zero-copy round-trip, guest pipe external-source streaming + EOF semantics, host→guest keymap memfd `mmap`, `epoll` LT/ET wakeups, `SIGKILL` disconnect.
- **Compositor protocol**: `wl_registry` global bindings, `wl_shm` pixel upload & truncated-fd error handling (no crash), `xdg_toplevel` configure/ack handshake, `zxdg_decoration_manager_v1` SSD negotiation, `xdg_popup` constraint clamping & grab dismiss, `wl_subsurface` sync commit ordering, `wp_fractional_scale_v1` + `wp_viewporter`, `zwp_text_input_v3` preedit/commit, `wl_data_device` copy/paste, multi-client window stack focus switching.

### 2. Android On-Device Verification (Alpine 3.24 and Debian 13, UID 1000)

| Workload | Packages (Alpine / Debian) | What it verifies |
| --- | --- | --- |
| `weston-simple-shm` / `weston-simple-damage` | `weston-clients` / `weston` | `wl_shm` rendering, damage sub-uploads, 60 fps VSync pacing, `wl_buffer.release` |
| `foot` / `sakura` | `foot` | `wl_keyboard` XKB keymap, modifier combos, extra-keys bar, fractional HiDPI scaling, resize on IME open |
| `gtk4-demo` / `mousepad` | `gtk4.0-demo` / `mousepad` | `xdg-decoration` hidden titlebar, `xdg_popup` menus, `zwp_text_input_v3` Chinese IME preedit & commit, bidirectional clipboard |
| `mpv --vo=wlshm` (with ALSA audio) | `mpv` | High-throughput frame updates, `wp_viewporter`, concurrent GUI + virtual ALSA playback |
| `firefox` / `chromium` | `firefox` / `chromium` | Multi-subsurface rendering, complex popups, touchpad scrolling/right-click, clipboard, `xdg-open` coexistence |
| `appine-x11 startxfce4` / `appine-x11 xclock` | `xwayland`, `xfce4` / `x11-apps` | Rootful `Xwayland` 24+ over `xdg-shell`, dynamic RandR resize on rotation/scale change, full X11 desktop |
| Multi-window & lifecycle | 2+ Wayland apps + `SIGKILL` + Home/Rotate + Privacy Mode | Window switcher, clean recovery on `SIGKILL`, survival across screen rotation/background, zero redraw in background, `FLAG_SECURE` + shield + clipboard block when locked |

---

## User Setup & Compatibility Notes

### Enabling Graphical Display

1. Open **Settings → Debugging → Graphical display** and confirm the Linux environment restart.
2. Open a terminal tab. `/etc/profile.d/appine.sh` automatically exports `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY=wayland-0` (symlinked to `/run/appine/wayland-0`), `XDG_SESSION_TYPE=wayland`, and toolkit hints (`MOZ_ENABLE_WAYLAND=1`, `QT_QPA_PLATFORM="wayland;xcb"`, `SDL_VIDEODRIVER=wayland,x11`, `GDK_BACKEND=wayland,x11`, `ELECTRON_OZONE_PLATFORM_HINT=auto`).
3. Launching any Wayland client automatically opens the graphical display view; use the top-right collapsible floating toolbar to switch back to Terminal (`>_`), switch/close multiple windows, toggle Virtual Touchpad (`↖`) vs Direct Touch (`◎`), summon the soft keyboard + extra-keys bar (`Aa`), change HiDPI scale (`Auto` / `100%`–`200%`), or close the active window (`×`).

### Recommended Packages

#### Alpine Linux (3.24)

```sh
# Fonts, icons, and a lightweight Wayland terminal / demo
apk add font-dejavu adwaita-icon-theme foot weston-clients

# GTK3 / GTK4 desktop apps
apk add mousepad gtk4.0-demo

# Video playback (Wayland SHM + virtual ALSA audio)
apk add mpv
mpv --vo=wlshm --ao=alsa <file>

# Native Wayland browser
apk add firefox

# X11 apps and desktop environments via appine-x11 (rootful Xwayland 24+)
apk add xwayland mesa-egl xkbcomp xkeyboard-config openbox xterm xclock xrandr
appine-x11 openbox
# Or a full lightweight desktop:
# apk add xfce4 && appine-x11 startxfce4
```

#### Debian (13 Trixie)

```sh
# Fonts, icons, and a lightweight Wayland terminal / demo
apt update
apt install --no-install-recommends fonts-dejavu-core adwaita-icon-theme foot weston

# GTK3 / GTK4 desktop apps
apt install --no-install-recommends mousepad gtk-4-examples

# Video playback (Wayland SHM + virtual ALSA audio)
apt install --no-install-recommends mpv
mpv --vo=wlshm --ao=alsa <file>

# Native Wayland browser
apt install --no-install-recommends firefox-esr

# X11 apps and desktop environments via appine-x11 (rootful Xwayland 24+)
apt install --no-install-recommends xwayland x11-xkb-utils xkb-data openbox xterm x11-apps x11-xserver-utils
appine-x11 openbox
```

> [!TIP]
> For Chinese/Japanese/Korean glyphs inside GTK/Firefox/X11 windows, install a CJK font package such as `font-noto-cjk` (Alpine) or `fonts-noto-cjk` (Debian).

### Measured Compatibility & Performance Notes

Verified on arm64 Android emulators across both **4 KiB pages** (`Pixel_4a_API_34`, `1080×2340`) and **16 KiB pages** (`Qenix_16K_API_37`, `1080×2400`) with Tier 1 DBT and zero BKL stalls:

- **Scaling & sharpness**: On 1080p phones, `Auto` scale selects exact integer `2.0×` (`540 px` logical width), allowing Firefox's full toolbar/menu chrome to fit without clipping and letting non-fractional clients (`GTK3`, `Firefox`, `Xwayland`) render 1:1 native `2×` buffers (`GL_NEAREST`) instead of downsampling `3×` buffers.
- **GTK4 rendering**: Without Vulkan/EGL hardware display sharing (`zwp_linux_dmabuf_v1`), `gtk4-demo` probes EGL/Zink and falls back automatically to Cairo/`wl_shm` with crisp HiDPI output and no `GSK_RENDERER` override required.
- **Video + audio**: `mpv --vo=wlshm --ao=alsa` plays `640×360@30fps` test streams with concurrent 48 kHz PCM audio cleanly (`A-V: 0.000`, 8 dropped frames over 6 s / 180 frames on emulator) and scales smoothly via `wp_viewporter`. Pass `--vo=wlshm` explicitly so `mpv` avoids slow software-GL (`llvmpipe`) probing.
- **X11 via `appine-x11`**: Rootful `Xwayland` 24.1.15 runs `openbox`, `xclock`, `xterm`, and dynamic `xrandr` resizes across scale changes (`100%` ↔ `200%`), forwarding both hardware keys and IME ASCII fallback cleanly through XKB. On Alpine, `mesa-egl`, `xkbcomp`, and `xkeyboard-config` are required alongside `xwayland`.
- **Non-blocking warnings**: GTK4 and Firefox log a harmless D-Bus/a11y warning when `/etc/machine-id` is absent (run `dbus-uuidgen --ensure` as root if a guest session bus is desired). GTK3 `mousepad` may log a harmless `Gdk-WARNING: Broken pipe` if it replaces a clipboard selection while a previous host sync pipe is draining; the newer selection still syncs to Android normally.

---

## Out of Scope / Future Work

- **Venus GPU hardware-accelerated Wayland (`zwp_linux_dmabuf_v1`)**: Requires adding DRM PRIME fd exchange, syncobj/explicit sync, and AHB external-image sharing to `kernel/files` and `hosts/android/gpu` (`:venus`), then plugging `SurfaceBuffer::Dmabuf` into `core/wayland` and EGLImage import (`EGL_ANDROID_image_native_buffer`) into `hosts/android/src/display.rs`.
- **Host-side Rootless Xwayland WM**: Implementing an X11 Window Manager client (ICCCM/EWMH + X11 selection bridge) inside the host compositor so single X11 apps open without rootful `Xwayland` or a nested Wayland WM.
- **Rich clipboard MIME types & drag-and-drop**: Image clipboard (`image/png`) and `wl_data_device` drag-and-drop between guest windows.
- **Multi-output / external display**: Exposing a second `wl_output` when Android detects an external HDMI/USB-C display or desktop mode secondary screen.
- **Linux CLI (`appine-run`) display**: Optional desktop window backend on Linux hosts for local development.
