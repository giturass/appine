//! Deterministic regressions for real compositor hazards uncovered during fuzzing:
//! 1. Oversized `wl_display.error` strings from huge `wl_registry.bind` interface names
//! 2. Signed integer overflows in `Rect::union`, `SceneSnapshot::render_rgba`, `toplevel_origin`,
//!    subsurface placement, cursor hotspot, and `xdg_positioner` constraints (`i32::MIN`/`MAX`),
//!    exponential `wl_region.subtract` blowup, and non-finite (`NaN`/`Inf`) host pointer coords
//! 3. Stalled-reader `s2c_msgs` FD exhaustion (`wl_seat.get_keyboard` flood without `recv()`)
//! 4. Unconsumed client `rx_fds` FD exhaustion (attaching fds to 0-fd `wl_display.sync`)
//! 5. Subsurface cycle attempts deeper than 64 hops

use std::os::fd::AsRawFd;
use std::sync::Arc;

use appine_kernel::display::{DisplayBackend, DisplayConnection, HostFd};
use appine_kernel::errno::Errno;
use appine_wayland::protocol::{
    GLOBALS, WL_DISPLAY_ID, wl_compositor, wl_display, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface, xdg_positioner, xdg_surface,
    xdg_wm_base,
};
use appine_wayland::wire::MAX_MESSAGE_SIZE;
use appine_wayland::{Compositor, OutputConfig, Rect};

use crate::harness::{
    CanaryClient, FuzzSink, drain_conn_events, latest_configure_serial, make_fuzz_host_fd,
    make_memfd, send_best_effort, wl_msg,
};

macro_rules! send {
    ($conn:expr, $($tt:tt)+) => {{
        let (bytes, fds) = wl_msg!($($tt)+).finish();
        let _ = send_best_effort($conn, &bytes, fds);
    }};
}

fn saw_display_error(conn: &dyn DisplayConnection) -> bool {
    drain_conn_events(conn)
        .iter()
        .any(|(oid, op, _)| *oid == WL_DISPLAY_ID && *op == wl_display::EVT_ERROR)
}

/// Binds `(name, iface, version, id)` tuples after requesting registry `id=2`.
fn bind_globals(conn: &dyn DisplayConnection, globals: &[(u32, &str, u32, u32)]) {
    send!(conn, WL_DISPLAY_ID, wl_display::REQ_GET_REGISTRY; u32(2));
    for &(name, iface, ver, id) in globals {
        send!(conn, 2, wl_registry::REQ_BIND; u32(name), string(iface), u32(ver), u32(id));
    }
}

/// Creates a 16x16 shm pool (`pool_id`) + buffer (`buf_id`) on `shm_id`.
fn create_16x16_buffer(
    conn: &dyn DisplayConnection,
    shm_id: u32,
    pool_id: u32,
    buf_id: u32,
    bgra: [u8; 4],
    fmt: u32,
) {
    let fd = make_memfd(4096, bgra, true);
    let dup = appine_hal::dup_owned(fd.as_raw_fd()).unwrap();
    send!(conn, shm_id, wl_shm::REQ_CREATE_POOL; u32(pool_id), fd(HostFd::Memfd(dup)), i32(4096));
    send!(conn, pool_id, wl_shm_pool::REQ_CREATE_BUFFER; u32(buf_id), i32(0), i32(16), i32(16), i32(64), u32(fmt));
}

/// Oversized `wl_registry.bind` interface string must truncate `wl_display.error` safely.
fn regression_huge_bind_error_truncates(compositor: &Compositor) {
    let rogue = compositor.accept(1000, 1000, 1).unwrap();
    send!(&*rogue, WL_DISPLAY_ID, wl_display::REQ_GET_REGISTRY; u32(2));
    let huge_iface = "X".repeat(MAX_MESSAGE_SIZE - 40);
    send!(&*rogue, 2, wl_registry::REQ_BIND; u32(GLOBALS[0].name as u32), string(&huge_iface), u32(1), u32(3));
    compositor.flush();
    assert!(
        saw_display_error(&*rogue),
        "expected clean wl_display.error for huge bind"
    );
    rogue.close();
}

/// Boundary `i32::MIN`/`i32::MAX` geometry, subsurface, positioner, `Rect::union`, exponential
/// `wl_region.subtract` storm, and `NaN`/`Inf` host pointer coords.
fn regression_boundary_geometry_and_region_cap(compositor: &Compositor) {
    let u = Rect::new(i32::MIN, i32::MIN, 10, 10).union(Rect::new(i32::MAX - 5, 100, 5, 5));
    assert!(!u.is_empty());

    let rogue = compositor.accept(1000, 1000, 2).unwrap();
    bind_globals(
        &*rogue,
        &[
            (1, "wl_compositor", 5, 3),
            (2, "wl_subcompositor", 1, 4),
            (3, "wl_shm", 1, 5),
            (6, "xdg_wm_base", 6, 6),
        ],
    );
    create_16x16_buffer(
        &*rogue,
        5,
        7,
        8,
        [0x50, 0x60, 0x70, 0xff],
        wl_shm::FORMAT_ARGB8888,
    );

    // Toplevel with i32::MIN window geometry.
    send!(&*rogue, 3, wl_compositor::REQ_CREATE_SURFACE; u32(10));
    send!(&*rogue, 6, xdg_wm_base::REQ_GET_XDG_SURFACE; u32(11), u32(10));
    send!(&*rogue, 11, xdg_surface::REQ_GET_TOPLEVEL; u32(12));
    send!(&*rogue, 11, xdg_surface::REQ_SET_WINDOW_GEOMETRY; i32(i32::MIN), i32(i32::MIN), i32(i32::MAX), i32(i32::MAX));
    send!(&*rogue, 10, wl_surface::REQ_COMMIT);
    compositor.flush();

    if let Some(serial) = latest_configure_serial(&drain_conn_events(&*rogue), 11) {
        send!(&*rogue, 11, xdg_surface::REQ_ACK_CONFIGURE; u32(serial));
    }
    send!(&*rogue, 10, wl_surface::REQ_ATTACH; u32(8), i32(0), i32(0));

    // Subsurface at i32::MIN.
    send!(&*rogue, 3, wl_compositor::REQ_CREATE_SURFACE; u32(13));
    send!(&*rogue, 4, wl_subcompositor::REQ_GET_SUBSURFACE; u32(14), u32(13), u32(10));
    send!(&*rogue, 14, wl_subsurface::REQ_SET_POSITION; i32(i32::MIN), i32(i32::MIN));
    send!(&*rogue, 13, wl_surface::REQ_ATTACH; u32(8), i32(0), i32(0));
    send!(&*rogue, 13, wl_surface::REQ_COMMIT);

    // Popup with extreme i32::MIN / i32::MAX positioner values.
    send!(&*rogue, 6, xdg_wm_base::REQ_CREATE_POSITIONER; u32(15));
    send!(&*rogue, 15, xdg_positioner::REQ_SET_SIZE; i32(i32::MAX), i32(i32::MAX));
    send!(&*rogue, 15, xdg_positioner::REQ_SET_ANCHOR_RECT; i32(i32::MIN), i32(i32::MIN), i32(i32::MAX), i32(i32::MAX));
    send!(&*rogue, 15, xdg_positioner::REQ_SET_OFFSET; i32(i32::MIN), i32(i32::MIN));
    send!(&*rogue, 15, xdg_positioner::REQ_SET_CONSTRAINT_ADJUSTMENT; u32(0x3f));
    send!(&*rogue, 3, wl_compositor::REQ_CREATE_SURFACE; u32(16));
    send!(&*rogue, 6, xdg_wm_base::REQ_GET_XDG_SURFACE; u32(17), u32(16));
    send!(&*rogue, 17, xdg_surface::REQ_GET_POPUP; u32(18), u32(11), u32(15));

    // Exponential wl_region.subtract storm (20 subtracts would be 4^20 without cap).
    send!(&*rogue, 3, wl_compositor::REQ_CREATE_REGION; u32(19));
    send!(&*rogue, 19, wl_region::REQ_ADD; i32(0), i32(0), i32(10_000), i32(10_000));
    for i in 0..20 {
        let p = 50 + i * 25;
        send!(&*rogue, 19, wl_region::REQ_SUBTRACT; i32(p), i32(p), i32(10), i32(10));
    }
    send!(&*rogue, 10, wl_surface::REQ_SET_INPUT_REGION; u32(19));
    send!(&*rogue, 10, wl_surface::REQ_COMMIT);
    compositor.flush();

    let snap = compositor.snapshot();
    snap.render_rgba().expect("boundary geometry render_rgba");
    compositor.pointer_motion(f64::NAN, f64::INFINITY, 10);
    compositor.pointer_motion_delta(f64::NAN, f64::NEG_INFINITY, 11);
    assert!(
        compositor
            .snapshot()
            .cursor_pos
            .is_none_or(|(x, y)| x.is_finite() && y.is_finite()),
        "pointer_pos must never be poisoned with NaN/Inf"
    );
    rogue.close();
}

/// Stalled reader flooding `wl_seat.get_keyboard` (> `S2C_MAX_FDS`) must be reset cleanly and
/// have its mapped window reclaimed even if the guest consumes `ECONNRESET` via `recv()` before
/// the next `poll_clients()` pass and never calls `close()`.
fn regression_stalled_reader_s2c_fd_cap_reclaims_window(compositor: &Compositor) {
    let rogue = compositor.accept(1000, 1000, 3).unwrap();
    bind_globals(
        &*rogue,
        &[
            (1, "wl_compositor", 5, 3),
            (3, "wl_shm", 1, 4),
            (5, "wl_seat", 8, 5),
            (6, "xdg_wm_base", 6, 6),
        ],
    );
    create_16x16_buffer(
        &*rogue,
        4,
        7,
        8,
        [0x11, 0x22, 0x33, 0xff],
        wl_shm::FORMAT_XRGB8888,
    );

    send!(&*rogue, 3, wl_compositor::REQ_CREATE_SURFACE; u32(9));
    send!(&*rogue, 6, xdg_wm_base::REQ_GET_XDG_SURFACE; u32(10), u32(9));
    send!(&*rogue, 10, xdg_surface::REQ_GET_TOPLEVEL; u32(11));
    send!(&*rogue, 9, wl_surface::REQ_COMMIT);
    compositor.flush();

    let serial =
        latest_configure_serial(&drain_conn_events(&*rogue), 10).expect("rogue configure serial");
    send!(&*rogue, 10, xdg_surface::REQ_ACK_CONFIGURE; u32(serial));
    send!(&*rogue, 9, wl_surface::REQ_ATTACH; u32(8), i32(0), i32(0));
    send!(&*rogue, 9, wl_surface::REQ_COMMIT);
    compositor.flush();
    assert_eq!(compositor.windows().len(), 2, "canary + rogue mapped");

    for i in 0..270u32 {
        let (b, mut f) = wl_msg!(5, wl_seat::REQ_GET_KEYBOARD; u32(100 + i)).finish();
        if rogue.send(&b, &mut f).is_err() {
            break;
        }
    }
    compositor.flush();

    let recv_res = rogue.recv(65536, 16);
    assert!(
        matches!(recv_res, Err(Errno::ECONNRESET))
            || matches!(recv_res, Ok(ref m) if m.data.is_empty() && m.fds.is_empty()),
        "stalled reader exceeding S2C_MAX_FDS must be reset, got {recv_res:?}"
    );
    compositor.flush();
    assert_eq!(
        compositor.windows().len(),
        1,
        "rogue window must be reclaimed even when guest never calls close()"
    );
    rogue.close();
}

/// Excess unconsumed `HostFd`s attached to 0-fd `wl_display.sync` must disconnect rogue client.
fn regression_excess_rx_fds_disconnects(compositor: &Compositor) {
    let rogue = compositor.accept(1000, 1000, 4).unwrap();
    let mut disconnected = false;
    for i in 0..40u32 {
        let (b, _) = wl_msg!(WL_DISPLAY_ID, wl_display::REQ_SYNC; u32(100 + i)).finish();
        let mut fds: Vec<HostFd> = (0..8).map(make_fuzz_host_fd).collect();
        if rogue.send(&b, &mut fds).is_err() {
            disconnected = true;
            break;
        }
        compositor.flush();
    }
    assert!(
        disconnected,
        "rogue flooding unconsumed rx_fds must be disconnected"
    );
    rogue.close();
}

/// Subsurface cycle deeper than 64 hops must be rejected with `ERR_BAD_SURFACE`.
fn regression_deep_subsurface_cycle_rejected(compositor: &Compositor) {
    let rogue = compositor.accept(1000, 1000, 5).unwrap();
    bind_globals(
        &*rogue,
        &[(1, "wl_compositor", 5, 3), (2, "wl_subcompositor", 1, 4)],
    );

    let chain_len = 70u32;
    for i in 0..chain_len {
        send!(&*rogue, 3, wl_compositor::REQ_CREATE_SURFACE; u32(100 + i));
    }
    for i in 1..chain_len {
        send!(&*rogue, 4, wl_subcompositor::REQ_GET_SUBSURFACE; u32(300 + i), u32(100 + i), u32(100 + i - 1));
    }
    // Attempt to close the 70-hop cycle: s[0] child of s[69].
    send!(&*rogue, 4, wl_subcompositor::REQ_GET_SUBSURFACE; u32(500), u32(100), u32(100 + chain_len - 1));
    compositor.flush();

    assert!(
        saw_display_error(&*rogue),
        "70-hop subsurface cycle must trigger protocol error"
    );
    rogue.close();
}

pub fn run_all() {
    let compositor: Arc<Compositor> =
        Compositor::new(OutputConfig::new(320, 240, 120), FuzzSink::new());
    let mut canary = CanaryClient::connect_and_map(&compositor, 160, 120);

    regression_huge_bind_error_truncates(&compositor);
    regression_boundary_geometry_and_region_cap(&compositor);
    regression_stalled_reader_s2c_fd_cap_reclaims_window(&compositor);
    regression_excess_rx_fds_disconnects(&compositor);
    regression_deep_subsurface_cycle_rejected(&compositor);

    compositor.flush();
    canary.verify_healthy(0x77, 12345);
    canary.close();
    compositor.flush();
    assert!(compositor.windows().is_empty());
    assert!(compositor.snapshot().layers.is_empty());
    compositor.stop();
}
