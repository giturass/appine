//! WLCS (`canonical/wlcs`) `wlcs_server_integration` C ABI adapter for `appine-wayland`.
//!
//! Bridges WLCS's `WlcsDisplayServer` / `WlcsPointer` / `WlcsTouch` hooks directly onto
//! `appine_wayland::Compositor` over Unix `SOCK_STREAM` socketpairs (`DisplayBackend::accept`).

mod bridge;

use std::ffi::{CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use appine_wayland::protocol::GLOBALS;
use appine_wayland::{Compositor, DisplaySink, OutputConfig, Rect, WindowSummary};

const WLCS_INTEGRATION_DESCRIPTOR_VERSION: u32 = 1;
const WLCS_DISPLAY_SERVER_VERSION: u32 = 2;
const WLCS_SERVER_INTEGRATION_VERSION: u32 = 1;
const WLCS_POINTER_VERSION: u32 = 1;
const WLCS_TOUCH_VERSION: u32 = 1;

/// Virtual output geometry for WLCS runs (1.0x logical scale, ample area for popups/windows).
const OUTPUT_WIDTH: u32 = 1280;
const OUTPUT_HEIGHT: u32 = 1024;
const OUTPUT_SCALE_120: u32 = 120;

/// Virtual VSync pacing interval (throttles buffer-less frame callback storms while keeping tests
/// fast).
const VSYNC_INTERVAL: Duration = Duration::from_millis(4);
const VSYNC_IDLE_POLL: Duration = Duration::from_millis(8);

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- WLCS v1.8.1 C ABI definitions ----

#[repr(C)]
pub struct WlcsExtensionDescriptor {
    pub name: *const c_char,
    pub version: u32,
}

#[repr(C)]
pub struct WlcsIntegrationDescriptor {
    pub version: u32,
    pub num_extensions: usize,
    pub supported_extensions: *const WlcsExtensionDescriptor,
}

#[repr(C)]
pub struct WlcsDisplayServer {
    pub version: u32,
    pub start: Option<unsafe extern "C" fn(*mut WlcsDisplayServer)>,
    pub stop: Option<unsafe extern "C" fn(*mut WlcsDisplayServer)>,
    pub create_client_socket: Option<unsafe extern "C" fn(*mut WlcsDisplayServer) -> c_int>,
    pub position_window_absolute: Option<
        unsafe extern "C" fn(*mut WlcsDisplayServer, *mut c_void, *mut c_void, c_int, c_int),
    >,
    pub create_pointer: Option<unsafe extern "C" fn(*mut WlcsDisplayServer) -> *mut WlcsPointer>,
    pub create_touch: Option<unsafe extern "C" fn(*mut WlcsDisplayServer) -> *mut WlcsTouch>,
    pub get_descriptor:
        Option<unsafe extern "C" fn(*const WlcsDisplayServer) -> *const WlcsIntegrationDescriptor>,
    pub start_on_this_thread: Option<unsafe extern "C" fn(*mut WlcsDisplayServer, *mut c_void)>,
}

#[repr(C)]
pub struct WlcsServerIntegration {
    pub version: u32,
    pub create_server:
        Option<unsafe extern "C" fn(c_int, *const *const c_char) -> *mut WlcsDisplayServer>,
    pub destroy_server: Option<unsafe extern "C" fn(*mut WlcsDisplayServer)>,
}

#[repr(C)]
pub struct WlcsPointer {
    pub version: u32,
    pub move_absolute: Option<unsafe extern "C" fn(*mut WlcsPointer, i32, i32)>,
    pub move_relative: Option<unsafe extern "C" fn(*mut WlcsPointer, i32, i32)>,
    pub button_up: Option<unsafe extern "C" fn(*mut WlcsPointer, c_int)>,
    pub button_down: Option<unsafe extern "C" fn(*mut WlcsPointer, c_int)>,
    pub destroy: Option<unsafe extern "C" fn(*mut WlcsPointer)>,
}

#[repr(C)]
pub struct WlcsTouch {
    pub version: u32,
    pub touch_down: Option<unsafe extern "C" fn(*mut WlcsTouch, i32, i32)>,
    pub touch_move: Option<unsafe extern "C" fn(*mut WlcsTouch, i32, i32)>,
    pub touch_up: Option<unsafe extern "C" fn(*mut WlcsTouch)>,
    pub destroy: Option<unsafe extern "C" fn(*mut WlcsTouch)>,
}

// ---- Global extension descriptor ----

struct StaticDescriptor {
    _names: Vec<CString>,
    _entries: Vec<WlcsExtensionDescriptor>,
    descriptor: WlcsIntegrationDescriptor,
}

// SAFETY: Immutable after initialization; raw pointers target the owned `Vec`s in this struct.
unsafe impl Sync for StaticDescriptor {}
unsafe impl Send for StaticDescriptor {}

fn integration_descriptor() -> &'static WlcsIntegrationDescriptor {
    static DESCRIPTOR: OnceLock<StaticDescriptor> = OnceLock::new();
    let holder = DESCRIPTOR.get_or_init(|| {
        let names: Vec<CString> = GLOBALS
            .iter()
            .map(|g| CString::new(g.interface).expect("Wayland global name has interior NUL"))
            .collect();
        let entries: Vec<WlcsExtensionDescriptor> = GLOBALS
            .iter()
            .zip(&names)
            .map(|(g, name)| WlcsExtensionDescriptor {
                name: name.as_ptr(),
                version: g.version,
            })
            .collect();
        let descriptor = WlcsIntegrationDescriptor {
            version: WLCS_INTEGRATION_DESCRIPTOR_VERSION,
            num_extensions: entries.len(),
            supported_extensions: entries.as_ptr(),
        };
        StaticDescriptor {
            _names: names,
            _entries: entries,
            descriptor,
        }
    });
    &holder.descriptor
}

// ---- Virtual VSync pumper & server lifecycle ----

#[derive(Default)]
struct PumpState {
    requested: bool,
    stopped: bool,
}

struct FramePumpSignal {
    state: Mutex<PumpState>,
    cv: Condvar,
}

impl FramePumpSignal {
    fn new() -> Self {
        Self {
            state: Mutex::new(PumpState::default()),
            cv: Condvar::new(),
        }
    }

    fn request(&self) {
        lock_unpoisoned(&self.state).requested = true;
        self.cv.notify_one();
    }

    fn stop(&self) {
        lock_unpoisoned(&self.state).stopped = true;
        self.cv.notify_all();
    }

    /// Waits for a frame request (up to `VSYNC_IDLE_POLL`) and returns `false` once stopped.
    fn wait_for_request(&self) -> bool {
        let mut st = lock_unpoisoned(&self.state);
        if st.stopped {
            return false;
        }
        if !st.requested {
            st = self
                .cv
                .wait_timeout(st, VSYNC_IDLE_POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if st.stopped {
                return false;
            }
        }
        st.requested = false;
        true
    }

    /// Sleeps for `delay` unless stopped; returns `false` if stopped.
    fn sleep_unless_stopped(&self, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        let mut st = lock_unpoisoned(&self.state);
        while !st.stopped {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return true;
            }
            st = self
                .cv
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        false
    }
}

struct WlcsSink(Arc<FramePumpSignal>);

impl DisplaySink for WlcsSink {
    fn request_frame(&self) {
        self.0.request();
    }
    fn on_windows_changed(&self, _: Vec<WindowSummary>, _: Option<u64>) {}
    fn on_ime_state(&self, _: bool, _: Option<Rect>) {}
    fn on_guest_clipboard(&self, _: String) {}
}

struct RunningServer {
    compositor: Arc<Compositor>,
    start_time: Instant,
    stop_flag: Arc<AtomicBool>,
    stop_eventfd: OwnedFd,
    pump_signal: Arc<FramePumpSignal>,
    vsync_thread: Option<JoinHandle<()>>,
    bridge_threads: Mutex<Vec<JoinHandle<()>>>,
    next_touch_id: AtomicI32,
}

impl RunningServer {
    fn start() -> Self {
        let pump_signal = Arc::new(FramePumpSignal::new());
        let sink: Arc<dyn DisplaySink> = Arc::new(WlcsSink(Arc::clone(&pump_signal)));
        let compositor = Compositor::new(
            OutputConfig::new(OUTPUT_WIDTH, OUTPUT_HEIGHT, OUTPUT_SCALE_120),
            sink,
        );
        let start_time = Instant::now();
        let stop_flag = Arc::new(AtomicBool::new(false));

        // SAFETY: Standard Linux syscall; `< 0` checked before wrapping.
        let raw_efd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(raw_efd >= 0, "eventfd creation failed");
        // SAFETY: `raw_efd` is a newly created valid fd.
        let stop_eventfd = unsafe { OwnedFd::from_raw_fd(raw_efd) };

        let vsync_comp = Arc::clone(&compositor);
        let vsync_signal = Arc::clone(&pump_signal);
        let vsync_thread = thread::Builder::new()
            .name("wlcs-vsync".to_owned())
            .spawn(move || run_vsync_loop(vsync_comp, vsync_signal, start_time))
            .expect("failed to spawn wlcs-vsync thread");

        Self {
            compositor,
            start_time,
            stop_flag,
            stop_eventfd,
            pump_signal,
            vsync_thread: Some(vsync_thread),
            bridge_threads: Mutex::new(Vec::new()),
            next_touch_id: AtomicI32::new(0),
        }
    }

    fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.pump_signal.stop();
        let val: u64 = 1;
        // SAFETY: Writing an 8-byte increment to our valid eventfd.
        unsafe {
            let _ = libc::write(
                self.stop_eventfd.as_raw_fd(),
                (&val as *const u64).cast(),
                std::mem::size_of::<u64>(),
            );
        }
        if let Some(handle) = self.vsync_thread.take() {
            let _ = handle.join();
        }
        self.compositor.stop();
        let bridges = std::mem::take(&mut *lock_unpoisoned(&self.bridge_threads));
        for handle in bridges {
            let _ = handle.join();
        }
    }
}

fn run_vsync_loop(compositor: Arc<Compositor>, signal: Arc<FramePumpSignal>, start_time: Instant) {
    let mut last_tick = start_time;
    while signal.wait_for_request() {
        if let Some(rem) = VSYNC_INTERVAL.checked_sub(last_tick.elapsed())
            && !rem.is_zero()
            && !signal.sleep_unless_stopped(rem)
        {
            break;
        }
        last_tick = Instant::now();
        let snap = compositor.snapshot();
        let uploaded: Vec<_> = snap
            .layers
            .iter()
            .map(|l| {
                (
                    l.surface_uid,
                    l.buffer_generation,
                    l.buffer.release_token().clone(),
                )
            })
            .collect();
        compositor.finish_frame_upload(&uploaded, Some(start_time.elapsed().as_millis() as u32));
    }
}

// ---- Wrapper objects & FFI dispatch helpers ----

#[repr(C)]
struct WlcsServerWrapper {
    vtable: WlcsDisplayServer,
    running: Mutex<Option<RunningServer>>,
}

impl WlcsServerWrapper {
    fn stop_running(&self) {
        if let Some(running) = lock_unpoisoned(&self.running).take() {
            running.stop();
        }
    }
}

#[repr(C)]
struct WlcsPointerWrapper {
    vtable: WlcsPointer,
    compositor: Arc<Compositor>,
    start_time: Instant,
}

#[repr(C)]
struct WlcsTouchWrapper {
    vtable: WlcsTouch,
    compositor: Arc<Compositor>,
    slot_id: i32,
    start_time: Instant,
}

unsafe fn with_server<R>(
    server: *mut WlcsDisplayServer,
    f: impl FnOnce(&WlcsServerWrapper) -> R,
) -> Option<R> {
    if server.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `server` points to a live `WlcsServerWrapper` with `vtable` at offset 0.
    Some(f(unsafe { &*server.cast::<WlcsServerWrapper>() }))
}

unsafe fn with_running<R>(
    server: *mut WlcsDisplayServer,
    f: impl FnOnce(&RunningServer) -> R,
) -> Option<R> {
    unsafe { with_server(server, |w| lock_unpoisoned(&w.running).as_ref().map(f)) }.flatten()
}

unsafe fn with_pointer(pointer: *mut WlcsPointer, f: impl FnOnce(&Compositor, u32)) {
    if pointer.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `pointer` points to a live `WlcsPointerWrapper`.
    let p = unsafe { &*pointer.cast::<WlcsPointerWrapper>() };
    p.compositor.flush();
    f(&p.compositor, p.start_time.elapsed().as_millis() as u32);
}

unsafe fn with_touch(touch: *mut WlcsTouch, f: impl FnOnce(&Compositor, i32, u32)) {
    if touch.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `touch` points to a live `WlcsTouchWrapper`.
    let t = unsafe { &*touch.cast::<WlcsTouchWrapper>() };
    t.compositor.flush();
    f(
        &t.compositor,
        t.slot_id,
        t.start_time.elapsed().as_millis() as u32,
    );
    t.compositor.touch_frame();
}

// ---- C ABI callbacks ----

unsafe extern "C" fn create_server(
    _argc: c_int,
    _argv: *const *const c_char,
) -> *mut WlcsDisplayServer {
    Box::into_raw(Box::new(WlcsServerWrapper {
        vtable: WlcsDisplayServer {
            version: WLCS_DISPLAY_SERVER_VERSION,
            start: Some(server_start),
            stop: Some(server_stop),
            create_client_socket: Some(server_create_client_socket),
            position_window_absolute: Some(server_position_window_absolute),
            create_pointer: Some(server_create_pointer),
            create_touch: Some(server_create_touch),
            get_descriptor: Some(server_get_descriptor),
            start_on_this_thread: None,
        },
        running: Mutex::new(None),
    }))
    .cast()
}

unsafe extern "C" fn destroy_server(server: *mut WlcsDisplayServer) {
    if server.is_null() {
        return;
    }
    // SAFETY: Allocated by `create_server` as `Box<WlcsServerWrapper>` with `vtable` at offset 0.
    let wrapper = unsafe { Box::from_raw(server.cast::<WlcsServerWrapper>()) };
    wrapper.stop_running();
}

unsafe extern "C" fn server_start(server: *mut WlcsDisplayServer) {
    unsafe {
        with_server(server, |w| {
            let mut slot = lock_unpoisoned(&w.running);
            if slot.is_none() {
                *slot = Some(RunningServer::start());
            }
        });
    }
}

unsafe extern "C" fn server_stop(server: *mut WlcsDisplayServer) {
    unsafe {
        with_server(server, WlcsServerWrapper::stop_running);
    }
}

unsafe extern "C" fn server_create_client_socket(server: *mut WlcsDisplayServer) -> c_int {
    unsafe {
        with_running(server, |running| {
            match bridge::spawn_client_bridge(
                &running.compositor,
                Arc::clone(&running.stop_flag),
                running.stop_eventfd.as_raw_fd(),
            ) {
                Ok((client_fd, handle)) => {
                    lock_unpoisoned(&running.bridge_threads).push(handle);
                    client_fd
                }
                Err(_) => -1,
            }
        })
    }
    .unwrap_or(-1)
}

unsafe extern "C" fn server_position_window_absolute(
    _server: *mut WlcsDisplayServer,
    _client: *mut c_void,
    _surface: *mut c_void,
    _x: c_int,
    _y: c_int,
) {
    // `appine-wayland` is a single-output maximized compositor without floating positioning.
}

unsafe extern "C" fn server_create_pointer(server: *mut WlcsDisplayServer) -> *mut WlcsPointer {
    unsafe {
        with_running(server, |running| {
            Box::into_raw(Box::new(WlcsPointerWrapper {
                vtable: WlcsPointer {
                    version: WLCS_POINTER_VERSION,
                    move_absolute: Some(pointer_move_absolute),
                    move_relative: Some(pointer_move_relative),
                    button_up: Some(pointer_button_up),
                    button_down: Some(pointer_button_down),
                    destroy: Some(pointer_destroy),
                },
                compositor: Arc::clone(&running.compositor),
                start_time: running.start_time,
            }))
            .cast()
        })
    }
    .unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn server_create_touch(server: *mut WlcsDisplayServer) -> *mut WlcsTouch {
    unsafe {
        with_running(server, |running| {
            let slot_id = running.next_touch_id.fetch_add(1, Ordering::Relaxed);
            Box::into_raw(Box::new(WlcsTouchWrapper {
                vtable: WlcsTouch {
                    version: WLCS_TOUCH_VERSION,
                    touch_down: Some(touch_down),
                    touch_move: Some(touch_move),
                    touch_up: Some(touch_up),
                    destroy: Some(touch_destroy),
                },
                compositor: Arc::clone(&running.compositor),
                slot_id,
                start_time: running.start_time,
            }))
            .cast()
        })
    }
    .unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn server_get_descriptor(
    _server: *const WlcsDisplayServer,
) -> *const WlcsIntegrationDescriptor {
    integration_descriptor()
}

unsafe extern "C" fn pointer_move_absolute(pointer: *mut WlcsPointer, x: i32, y: i32) {
    unsafe {
        with_pointer(pointer, |c, ts| {
            c.pointer_motion(f64::from(x) / 256.0, f64::from(y) / 256.0, ts);
        });
    }
}

unsafe extern "C" fn pointer_move_relative(pointer: *mut WlcsPointer, dx: i32, dy: i32) {
    unsafe {
        with_pointer(pointer, |c, ts| {
            c.pointer_motion_delta(f64::from(dx) / 256.0, f64::from(dy) / 256.0, ts);
        });
    }
}

unsafe extern "C" fn pointer_button_down(pointer: *mut WlcsPointer, button: c_int) {
    unsafe {
        with_pointer(pointer, |c, ts| c.pointer_button(button as u32, true, ts));
    }
}

unsafe extern "C" fn pointer_button_up(pointer: *mut WlcsPointer, button: c_int) {
    unsafe {
        with_pointer(pointer, |c, ts| c.pointer_button(button as u32, false, ts));
    }
}

unsafe extern "C" fn pointer_destroy(pointer: *mut WlcsPointer) {
    if !pointer.is_null() {
        // SAFETY: Allocated by `server_create_pointer`.
        unsafe { drop(Box::from_raw(pointer.cast::<WlcsPointerWrapper>())) };
    }
}

unsafe extern "C" fn touch_down(touch: *mut WlcsTouch, x: i32, y: i32) {
    // Upstream WLCS (`src/in_process_server.cpp`) passes integer pixels (not wl_fixed_t).
    unsafe {
        with_touch(touch, |c, slot, ts| {
            c.touch_down(slot, f64::from(x), f64::from(y), ts);
        });
    }
}

unsafe extern "C" fn touch_move(touch: *mut WlcsTouch, x: i32, y: i32) {
    unsafe {
        with_touch(touch, |c, slot, ts| {
            c.touch_motion(slot, f64::from(x), f64::from(y), ts);
        });
    }
}

unsafe extern "C" fn touch_up(touch: *mut WlcsTouch) {
    unsafe {
        with_touch(touch, |c, slot, ts| c.touch_up(slot, ts));
    }
}

unsafe extern "C" fn touch_destroy(touch: *mut WlcsTouch) {
    if !touch.is_null() {
        // SAFETY: Allocated by `server_create_touch`.
        unsafe { drop(Box::from_raw(touch.cast::<WlcsTouchWrapper>())) };
    }
}

/// Main WLCS entry point symbol loaded via `dlsym(..., "wlcs_server_integration")`.
#[unsafe(no_mangle)]
pub static wlcs_server_integration: WlcsServerIntegration = WlcsServerIntegration {
    version: WLCS_SERVER_INTEGRATION_VERSION,
    create_server: Some(create_server),
    destroy_server: Some(destroy_server),
};
