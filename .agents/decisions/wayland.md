# Wayland compositor (wayland) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: wayland"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)

## Active

### D1: Pure-Rust compositor core runs off-BKL with zero external dependencies and `SIGBUS`-safe `wl_shm`

- **What**: `core/wayland` (`appine-wayland`) depends only on `appine-kernel`, `appine-hal`, and `libc`, running `DisplayBackend`/`DisplayConnection` on a dedicated `appine-wayland` worker thread with zero-copy read-only `MAP_SHARED` for `F_SEAL_SHRINK` pools, `fstat`/`pread` fallback for unsealed pools, per-attach `BufferReleaseToken`s, a static US evdev XKB keymap memfd, and modular `state/` handlers.
- **Why**: The compositor must avoid kernel BKL stalls, third-party crate bloat, and process-wide `SIGBUS` handlers that conflict with Android ART and `guard.c` while keeping buffer releases accurate when clients reuse SHM buffers.
- **Tradeoffs**: Editing `core/kernel` triggers `appine-wayland` rebuilds during tests, unsealed unguarded pools pay a `pread` copy, and the embedded keymap covers US evdev only (relying on `zwp_text_input_v3` for non-ASCII input).
- **Watch out**: Version-gating, configure ordering, or keymap assumptions outside the embedded US evdev layout can still surface incompatibilities in new Wayland toolkits.
- **Source**: 2b0c46c8

### D2: `wl_data_device_manager` v3 bridges host and guest clipboards off-lock with server-allocated offers

- **What**: `state/data_device.rs` implements `wl_data_device_manager` v3 (`wl_data_device`, `wl_data_source`, `wl_data_offer`) with server-allocated offer IDs (`>= 0xff00_0000`, omitting `wl_display.delete_id`), keyboard-focus selection enforcement, host-epoch revocation with identical-text deduplication, direct guest-to-guest fd forwarding, and off-lock 1 MiB / 2 s async pipe threads (`appine-clip-rx` / `appine-clip-tx`) with thread-local `SIGPIPE` blocking.
- **Why**: Production Wayland clients such as `foot` require `wl_data_device_manager` to start, and bridging UTF-8 Android clipboard sync alongside arbitrary-MIME guest-to-guest copy/paste must never block the compositor thread or raise `SIGPIPE` under ART.
- **Tradeoffs**: Host-originated clipboard offers expose only UTF-8 text MIME types (rich/binary formats work only guest-to-guest), payloads over 1 MiB truncate at a UTF-8 boundary, and `start_drag` cancels the drag source rather than implementing drag-and-drop.
- **Watch out**: Rapidly repeating large guest copies spawns short-lived `appine-clip-rx` helper threads (capped in D6 and exited on generation mismatch or 2 s timeout), and server-allocated IDs must never emit `wl_display.delete_id`.
- **Source**: de5bb148, 23a6ba8d

### D3: `zwp_text_input_v3` drives native IME with `wl_keyboard` fallback and compositor-side cursor controls

- **What**: `state/text_input.rs` implements `zwp_text_input_manager_v3` and `zwp_text_input_v3` (v1) with double-buffered commit state, per-object `commit_serial` `done` handshakes, focus `enter`/`leave`, UTF-16-to-UTF-8 surrounding deletion, and automatic `wl_keyboard` ASCII/Backspace/Enter/modified-combo fallback, while `seat.rs` and `scene_build.rs` add `pointer_motion_delta`, `set_cursor_visible`, fallback-cursor redraw signaling, and `wl_pointer.axis` auto-enter.
- **Why**: Android CJK/Unicode IME preedit and commit must work alongside legacy/Xwayland clients that lack text-input support, while virtual touchpad motion and direct-touch cursor hiding need compositor-owned pointer state.
- **Tradeoffs**: Clients that omit `surrounding_text` (such as `foot`) fall back to synthetic `KEY_BACKSPACE`/`KEY_DELETE` events for surrounding deletions, and `set_text_change_cause`/`set_content_type` are parsed and ignored.
- **Watch out**: Clients relying on `content_type` hints (such as password fields) will not receive them, and rapid focus changes must keep per-object `commit_serial` handshakes synchronized.
- **Source**: 9de424ff

### D4: Adversarial hardening enforces popup-parent, subsurface-grab, transport, focus-leave, and buffer-release invariants

- **What**: Core protocol and transport paths reject self-parented or role-less `xdg_popup` parents with depth caps (`MAX_POPUP_DEPTH = 16`), walk `subsurface_parent` (depth 32) for pointer/touch popup grabs, re-check `stopped` under `pending_accepts`, preserve queued fds on zero-byte `ClientTransport::recv`, flush cached commits across all direct and empty-cache sync subsurfaces, preserve `keyboard_focus` into `reconcile_focus` on `wl_surface.destroy`, release overwritten pending buffers in `attach`, and ignore unfocused `wl_pointer.set_cursor`.
- **Why**: Independent adversarial verification uncovered crash, grab-dismissal, fd-drop, stale-subsurface, missing-focus-leave, and leaked-buffer-release edge cases across `core/wayland`.
- **Tradeoffs**: Parent commits perform slightly more subsurface child traversal, stricter popup/cursor validation rejects non-compliant requests, and `wl_surface.offset`, `buffer_transform`, missing-anchor positioner checks, and reactive popup reconfiguration remain deferred.
- **Watch out**: Clients that attempt to set a cursor surface before receiving `wl_pointer.enter` will have that early `set_cursor` ignored until pointer focus enters.
- **Source**: d61dc77c

### D5: Guarded zero-copy `wl_shm`, sparse multi-rect damage, batched upload acks, and visible-only VSync cut draw overhead

- **What**: `ShmPool`/`ShmBuffer` add kernel `ShmGuard`-backed zero-copy mappings (`new_with_guard`, `verify_backing_size`, `try_with_mapped_bytes`) and single-`fstat` wide-rect `pread` compaction for unsealed unguarded fds, `SceneLayer::upload_damage_rects` keeps up to 8 sparse rects (collapsing above 8 or at >= 75% bbox area), `Compositor::finish_frame_upload` batches releases with VSync, and `on_vsync` fires `wl_surface.frame` callbacks only for visible mapped surfaces.
- **Why**: Unsealed SHM reads, bounding-box damage amplification, separate release/VSync lock acquisitions, and animating hidden background windows wasted CPU and texture upload bandwidth.
- **Tradeoffs**: Hidden background windows pause `wl_surface.frame`-driven animation until re-activated, and `upload_damage_rects` runs an `O(N^2)` containment pass bounded by `MAX_UPLOAD_DAMAGE_RECTS = 8`.
- **Watch out**: Pathological clients submitting more than 8 disjoint small damage rectangles still fall back to full bounding-box upload.
- **Source**: 5c5ec746

### D6: Deterministic wire/stateful fuzzing, hard resource caps, and WLCS xdg-shell checks harden client isolation

- **What**: `core/wayland/tests/fuzz.rs` (`tests/fuzz/`) adds a zero-dependency SplitMix64 wire and structure-aware stateful fuzzer across all 11 globals and 33 object kinds with canary and `/proc/self/fd` leak checks, while `core/wayland/src/` caps `s2c_msgs` (`4 MiB` / `8192` msgs / `256` fds with monotonic `server_eof`), `rx_fds` (128), `wl_region` (2048), damage rects (256), `pending_serials` (256), `MAX_CLIPBOARD_THREADS` (16), and error strings, hardens geometry/cycle/NaN checks, and adds three WLCS xdg-shell validations.
- **Why**: An in-process compositor must survive hostile or malformed guest clients without unbounded host memory/fd/thread growth and pass spec-mandatory `libwayland-client` xdg-shell checks.
- **Tradeoffs**: Deterministic PRNG fuzzing lacks coverage-guided corpus mutation compared to `libFuzzer`, and hard per-client caps disconnect severely stalled clients (`ECONNRESET`) or collapse dense regions to a bounding box.
- **Watch out**: New Wayland globals or request handlers must be wired into `stateful_actions.rs` to stay fuzzed, and bursty legitimate clients must remain under the `s2c_msgs` cap.
- **Source**: ac392ed7

### D7: Callback-only commits emit `request_vsync()` and `DrawPlan` culls occluded opaque layers

- **What**: `DisplaySink::request_vsync(&self)` (defaulting to `request_frame()`) receives callback-only or redundant commits detected via `apply_change` surface-state diffs in `commit.rs`, while `DrawPlan` (`SceneSnapshot::{draw_plan, draw_plan_with}`, reused by `render_rgba()`) culls off-screen and fully occluded layers beneath opaque fullscreen surfaces.
- **Why**: Frame-callback-only commits previously triggered full render/swap passes (37–80% no-op swaps on Android), and stacked opaque fullscreen surfaces such as Firefox's toplevel plus subsurface lacked shared occlusion culling.
- **Tradeoffs**: `wl_surface.commit` performs extra pending-vs-committed comparisons and exposes `DrawPlan` in `appine_wayland`'s public API.
- **Watch out**: Any future visual property added to `SurfacePending` must participate in `visual_change` in `commit.rs`, or commits modifying only that property with a frame callback will emit `request_vsync()` instead of `request_frame()`.
- **Source**: d6fe729e

### D8: `pointer_axis_frame` batches dual-axis scrolls atomically and `pointer_axis_stop` signals scroll termination

- **What**: `Compositor::pointer_axis_frame` filters zero/non-finite axes, auto-enters on focus mismatch, emits `axis_source` once (v5+), per-axis `axis_value120`/`axis_discrete` plus `axis`, and a single `wl_pointer.frame` (with `pointer_axis` delegating to it), while `Compositor::pointer_axis_stop` emits `axis_source`, `axis_stop`, and `frame` on v5+ focused pointers without auto-entering.
- **Why**: Single-axis `pointer_axis` split diagonal scrolls across two `wl_pointer.frame`s and lacked `wl_pointer.axis_stop`, preventing GTK3 and Firefox APZ from detecting finger-scroll termination and kinetic fling.
- **Tradeoffs**: Retains the thin single-axis `pointer_axis` wrapper alongside `pointer_axis_frame` and relies on hosts to supply accurate `axis_stop` notifications rather than tracking active scroll state in the compositor.
- **Watch out**: If pointer focus changes mid-scroll without an intervening stop, the subsequent `axis_stop` may land on the newly focused surface, which would require per-focus active-axis tracking if any toolkit reacts poorly.
- **Source**: 6c2037fc

### D9: `wl_surface.commit` tolerates non-multiple `buffer_scale` via ceiling division

- **What**: When `wp_viewport` is unset, `core/wayland/src/state/commit.rs` replaces fatal `wl_surface::ERR_INVALID_SIZE` rejection of non-multiple `buffer_scale` buffers with overflow-safe ceiling division (`div_ceil`) on buffer width and height, matching Weston, Mutter, KWin, and wlroots.
- **Why**: Chromium Ozone/Wayland attaches Adwaita's 9x16 I-beam XCursor bitmap at `buffer_scale = 2` without a `wp_viewport`, which previously disconnected Chromium as soon as the pointer hovered over page text.
- **Tradeoffs**: Relaxes strict Wayland `wl_surface.commit` validation for non-multiple `buffer_scale` dimensions and rounds odd sizes up by one logical pixel (for example, 9 px at 2x becomes 5 logical px).
- **Watch out**: A future conformance test explicitly asserting `wl_surface::ERR_INVALID_SIZE` on non-multiple `buffer_scale` would fail, while `surface_damage_to_buffer` clamps mapped damage to buffer bounds so trailing pixels remain safe.
- **Source**: a6f5d3a4

## Superseded

- ~~Advertising minimal no-op `wl_data_device_manager` (v3) without `wl_data_offer` or clipboard bridging (`de5bb148`)~~ → replaced by **D2** in 23a6ba8d (2026-12-13, no SUPERSEDES declared)
