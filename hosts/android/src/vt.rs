//! The libghostty-vt terminals of the app's tabs (the android/vtcore map): each
//! `VtSession` has a terminal here, fed straight from its kernel console, so console output never
//! crosses JNI as bytes.
//!
//! The matching Kotlin declarations are in
//! `android/app/src/main/java/io/github/mthli/appine/VtNative.kt`. Like [`Machine`]s in the crate
//! root, tabs are registered in a table and Kotlin holds a handle.
//!
//! A tab names its kernel by the crate root's handle too and looks it up for each call, as the
//! `Native` functions do, instead of holding an `Arc<Machine>`: `Native.stop` and `shutdown` only
//! remove the handle and end the processes, and the store is closed when the last reference is
//! dropped. A tab outliving its kernel would keep the old store open after a reboot or a distro
//! switch, and the next kernel would then start without the boot cleanup.
//!
//! Threads: Kotlin's pump thread runs [`pump`]'s loop (read the console, feed the terminal, write
//! the terminal's replies back) until the session ends; the main thread takes frames and the
//! pixels of the images they place, resizes, scrolls, encodes keys, mouse and focus events and
//! pastes, selects, searches and copies, and reads the title; the service's worker takes
//! transcripts and snapshots for saving tabs and compresses every tab's scrollback when memory is
//! trimmed;
//! the `vt-compress` thread compresses idle tabs' scrollback ([`compressor`]). The terminal is not
//! thread-safe, so every terminal call into vt.c holds the tab's terminal lock (`term`); frames
//! hold a separate render lock (`render`, always acquired before `term`), taking `term` only for
//! the short snapshot phase (`appine_vt_frame_begin`) and releasing it before deferred style work
//! and row encoding (`appine_vt_frame_end`). The frame buffer `appine_vt_frame_end` returns is
//! only written by `frame`, which only the main thread calls, so the main thread may read it after
//! the render lock is released.
//!
//! [`pump`]: Java_io_github_mthli_appine_VtNative_pump

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use appine_kernel::{ConsoleForeground, ConsoleForegroundKey, Machine};
use jni::JNIEnv;
use jni::objects::{JByteArray, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jbyteArray, jfloat, jint, jintArray, jlong, jobject, jstring};

use super::{machine, string, throw};

#[repr(C)]
struct AppineVt {
    _opaque: [u8; 0],
}

#[repr(C)]
struct AppineVtRender {
    _opaque: [u8; 0],
}

/// What `appine_vt_take_effects` reports (vt.c's `AppineVtEffects`).
#[repr(C)]
struct RawEffects {
    bells: u32,
    clipboard: i32,
    clip: *const u8,
    clip_len: usize,
    notified: bool,
    title: *const u8,
    title_len: usize,
    body: *const u8,
    body_len: usize,
    progress_state: i32,
    progress: i32,
    statuses: *const u8,
    statuses_len: usize,
    clipboard_reads: u32,
    clipboard_read_kind: u8,
    clipboard_reset: bool,
    clipboard_generation: u64,
    command_finished: bool,
    command_has_exit: bool,
    command_exit: i32,
    command_ms: u64,
    tmux_detached: bool,
}

/// vt.c's `APPINE_CLIPBOARD_TEXT` and `APPINE_CLIPBOARD_CLEAR`.
const CLIPBOARD_TEXT: i32 = 1;
const CLIPBOARD_CLEAR: i32 = 2;

/// vt.c's `STATUS_HEADER_BYTES`: the fixed part of a queued program status report.
const STATUS_HEADER_BYTES: usize = 7;

/// vt.c's `APPINE_COMPRESS_STEP` and `APPINE_COMPRESS_WAIT` (`APPINE_COMPRESS_DONE` is any other).
const COMPRESS_STEP: i32 = 1;
const COMPRESS_WAIT: i32 = 2;

/// vt.c's `APPINE_PROMPT_*` semantic-prompt modes.
const PROMPT_NONE: i32 = 0;
const PROMPT_FULL: i32 = 1;
const PROMPT_ASH: i32 = 2;

/// Bounded follow-up probe delays after a shell without preexec leaves its prompt or echoes a
/// newline while its foreground group is still the shell, catching silent commands (e.g. `sleep`)
/// once `fork`+`tcsetpgrp`+`execve` settle without polling idle tabs.
const FG_PROBE_DELAYS: [Duration; 3] = [
    Duration::from_millis(15),
    Duration::from_millis(35),
    Duration::from_millis(75),
];

/// How long a tab's terminal must stay unchanged before its scrollback is compressed, and the
/// pause between two steps of a pass, in which the pump and the main thread get the lock: Ghostty's
/// own intervals.
const COMPRESS_IDLE: Duration = Duration::from_millis(250);
const COMPRESS_STEP_GAP: Duration = Duration::from_millis(1);

/// Gentler pause between incremental compression steps while a tab is still actively receiving
/// console output (after [`COMPRESS_MAX_WAIT`]), so background compression does not hammer the
/// terminal lock against `vt-pump` and UI frame captures every millisecond.
const COMPRESS_ACTIVE_STEP_GAP: Duration = Duration::from_millis(25);

/// How long a scheduled pass waits for the terminal to be idle before it runs anyway (Ghostty
/// waits for good): output that never pauses would otherwise keep a tab's scrollback, and what a
/// transcript restored of it, uncompressed.
const COMPRESS_MAX_WAIT: Duration = Duration::from_secs(5);

/// Maximum foreground byte slice fed to `appine_vt_feed` before checking whether the UI thread is
/// waiting to capture a frame, bounding main-thread lock latency during high-throughput output.
const PUMP_FEED_CHUNK: usize = 8 * 1024;

/// Upper bound on how long `vt-pump` waits on `Tab::frame_gate` while yielding to a waiting frame.
const FRAME_YIELD_TIMEOUT: Duration = Duration::from_millis(8);

/// Process-wide monotonic milliseconds (always `>= 1` so `0` means "never").
fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX).saturating_add(1)
}

// vt.c
unsafe extern "C" {
    fn appine_vt_new(cols: u16, rows: u16, cell_width: u32, cell_height: u32) -> *mut AppineVt;
    fn appine_vt_restore(
        data: *const u8,
        len: usize,
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
    ) -> *mut AppineVt;
    fn appine_vt_set_cursor(vt: *mut AppineVt, style: i32, blink: bool);
    fn appine_vt_set_theme(vt: *mut AppineVt, light: bool);
    fn appine_vt_free(vt: *mut AppineVt);
    fn appine_vt_feed(vt: *mut AppineVt, data: *const u8, len: usize, background: bool);
    fn appine_vt_take_replies(vt: *mut AppineVt, len: *mut usize) -> *const u8;
    fn appine_vt_set_password_input(vt: *mut AppineVt, on: bool);
    fn appine_vt_resize(vt: *mut AppineVt, cols: u16, rows: u16, cell_width: u32, cell_height: u32);
    fn appine_vt_scroll(vt: *mut AppineVt, delta: i32);
    fn appine_vt_at_prompt(vt: *mut AppineVt) -> bool;
    fn appine_vt_is_alternate(vt: *mut AppineVt) -> bool;
    fn appine_vt_prompt_mode(vt: *mut AppineVt) -> i32;
    fn appine_vt_jump_prompt(vt: *mut AppineVt, delta: i32);
    fn appine_vt_render_new() -> *mut AppineVtRender;
    fn appine_vt_render_free(render: *mut AppineVtRender);
    fn appine_vt_frame_begin(vt: *mut AppineVt, render: *mut AppineVtRender, full: bool) -> bool;
    fn appine_vt_frame_end(render: *mut AppineVtRender, len: *mut usize) -> *const u8;
    fn appine_vt_image(
        vt: *mut AppineVt,
        id: u32,
        generation: u64,
        out: *mut u8,
        width: u32,
        height: u32,
        stride: usize,
    ) -> bool;
    #[allow(clippy::too_many_arguments)]
    fn appine_vt_key(
        vt: *mut AppineVt,
        key: i32,
        mods: u16,
        consumed: u16,
        action: i32,
        text: *const u8,
        text_len: usize,
        unshifted: u32,
        out: *mut u8,
        cap: usize,
    ) -> isize;
    fn appine_vt_paste(vt: *mut AppineVt, data: *const u8, len: usize, allow_unsafe: bool) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn appine_vt_mouse(
        vt: *mut AppineVt,
        action: i32,
        button: i32,
        mods: u16,
        x: f32,
        y: f32,
        pressed: bool,
        out: *mut u8,
        cap: usize,
    ) -> isize;
    fn appine_vt_mouse_shift_capture(vt: *mut AppineVt) -> bool;
    fn appine_vt_focus(vt: *mut AppineVt, gained: bool, out: *mut u8, cap: usize) -> isize;
    fn appine_vt_gesture_press(
        vt: *mut AppineVt,
        behavior: i32,
        x: u16,
        y: u16,
        px: f64,
        py: f64,
    ) -> bool;
    fn appine_vt_gesture_drag(vt: *mut AppineVt, x: u16, y: u16, px: f64, py: f64) -> bool;
    fn appine_vt_gesture_end(vt: *mut AppineVt);
    fn appine_vt_mouse_press(
        vt: *mut AppineVt,
        x: u16,
        y: u16,
        px: f64,
        py: f64,
        time_ns: u64,
        interval_ns: u64,
        output: bool,
    ) -> i32;
    fn appine_vt_mouse_drag(
        vt: *mut AppineVt,
        x: u16,
        y: u16,
        px: f64,
        py: f64,
        rectangle: bool,
    ) -> i32;
    fn appine_vt_mouse_release(vt: *mut AppineVt, x: i32, y: i32) -> i32;
    fn appine_vt_select_context(vt: *mut AppineVt, x: u16, y: u16) -> bool;
    fn appine_vt_select_grab(vt: *mut AppineVt, end: bool) -> bool;
    fn appine_vt_select_to(vt: *mut AppineVt, x: u16, y: u16) -> bool;
    fn appine_vt_select_adjust(vt: *mut AppineVt, adjustment: i32) -> bool;
    fn appine_vt_select_rectangle(vt: *mut AppineVt, on: bool) -> bool;
    fn appine_vt_select_all(vt: *mut AppineVt) -> bool;
    fn appine_vt_output_at(vt: *mut AppineVt, x: u16, y: u16) -> bool;
    fn appine_vt_select_output(vt: *mut AppineVt) -> bool;
    fn appine_vt_select_clear(vt: *mut AppineVt);
    fn appine_vt_copy(vt: *mut AppineVt, len: *mut usize) -> *const u8;
    fn appine_vt_link(vt: *mut AppineVt, x: u16, y: u16, len: *mut usize) -> *const u8;
    fn appine_vt_prompt_click(vt: *mut AppineVt, x: u16, y: u16) -> bool;
    fn appine_vt_search(vt: *mut AppineVt, needle: *const u8, len: usize) -> bool;
    fn appine_vt_search_select(vt: *mut AppineVt, older: bool) -> bool;
    fn appine_vt_search_rows(vt: *mut AppineVt, len: *mut usize, selected: *mut i64) -> *const u32;
    fn appine_vt_search_end(vt: *mut AppineVt);
    fn appine_vt_clear(vt: *mut AppineVt) -> i32;
    fn appine_vt_reset(vt: *mut AppineVt, clipboard_generation: *mut u64) -> bool;
    fn appine_vt_take_title_changed(vt: *mut AppineVt) -> bool;
    fn appine_vt_take_effects(vt: *mut AppineVt, out: *mut RawEffects);
    fn appine_vt_title(vt: *mut AppineVt, len: *mut usize) -> *const u8;
    fn appine_vt_message(vt: *mut AppineVt, text: *const u8, len: usize) -> bool;
    fn appine_vt_transcript(vt: *mut AppineVt, len: *mut usize) -> *const u8;
    fn appine_vt_snapshot(
        vt: *mut AppineVt,
        out: *mut *mut u8,
        len: *mut usize,
        seq: *mut u64,
    ) -> i32;
    fn appine_vt_snapshot_committed(vt: *mut AppineVt, seq: u64);
    fn appine_vt_free_snapshot(data: *mut u8, len: usize);
    fn appine_vt_version(len: *mut usize) -> *const u8;
    fn appine_vt_compress_wanted(vt: *mut AppineVt) -> bool;
    fn appine_vt_compress_step(vt: *mut AppineVt, may_wait: bool) -> i32;
    fn appine_vt_compress_all(vt: *mut AppineVt);
    fn appine_vt_drop_images(vt: *mut AppineVt);
}

/// `AndroidBitmapInfo` (`<android/bitmap.h>`).
#[repr(C)]
struct BitmapInfo {
    width: u32,
    height: u32,
    stride: u32,
    format: i32,
    flags: u32,
}

/// `ANDROID_BITMAP_FORMAT_RGBA_8888`, a `Bitmap.Config.ARGB_8888` bitmap's pixels: R, G, B, A
/// bytes, premultiplied.
const BITMAP_RGBA_8888: i32 = 1;

// The NDK's bitmap access (libjnigraphics, a system library on every version)
#[link(name = "jnigraphics")]
unsafe extern "C" {
    fn AndroidBitmap_getInfo(
        env: *mut jni::sys::JNIEnv,
        bitmap: jobject,
        info: *mut BitmapInfo,
    ) -> i32;
    fn AndroidBitmap_lockPixels(
        env: *mut jni::sys::JNIEnv,
        bitmap: jobject,
        pixels: *mut *mut std::ffi::c_void,
    ) -> i32;
    fn AndroidBitmap_unlockPixels(env: *mut jni::sys::JNIEnv, bitmap: jobject) -> i32;
}

/// Owns one vt.c terminal (`.0`) and an optional foreground-process fallback title (`.1`, used
/// while a command runs under busybox ash or an unmarked shell and has set no OSC 0/2 title).
struct Term(*mut AppineVt, Option<String>);

// SAFETY: the terminal is only used under the tab's lock (module docs)
unsafe impl Send for Term {}

impl Term {
    fn prompt_state(&self) -> PromptState {
        unsafe {
            PromptState {
                at_prompt: appine_vt_at_prompt(self.0),
                alternate: appine_vt_is_alternate(self.0),
                mode: appine_vt_prompt_mode(self.0),
            }
        }
    }

    /// Feeds bytes and returns the replies they produced. `background`: the console's foreground
    /// process group did not write them (`Machine::read_console_run`).
    fn feed(&mut self, data: &[u8], background: bool) -> Vec<u8> {
        unsafe { appine_vt_feed(self.0, data.as_ptr(), data.len(), background) };
        self.take_replies()
    }

    /// The bytes the terminal wrote for the console since the last call (replies, a paste).
    fn take_replies(&mut self) -> Vec<u8> {
        let mut len = 0;
        let p = unsafe { appine_vt_take_replies(self.0, &mut len) };
        if len == 0 {
            return Vec::new();
        }
        // SAFETY: vt.c returns len valid bytes, kept until the next feed
        unsafe { std::slice::from_raw_parts(p, len) }.to_vec()
    }

    /// Takes the pending effects and copies their payloads before releasing the terminal lock.
    fn take_effects(&mut self) -> Effects {
        let mut raw = RawEffects {
            bells: 0,
            clipboard: 0,
            clip: std::ptr::null(),
            clip_len: 0,
            notified: false,
            title: std::ptr::null(),
            title_len: 0,
            body: std::ptr::null(),
            body_len: 0,
            progress_state: -1,
            progress: -1,
            statuses: std::ptr::null(),
            statuses_len: 0,
            clipboard_reads: 0,
            clipboard_read_kind: 0,
            clipboard_reset: false,
            clipboard_generation: 0,
            command_finished: false,
            command_has_exit: false,
            command_exit: 0,
            command_ms: 0,
            tmux_detached: false,
        };
        unsafe { appine_vt_take_effects(self.0, &mut raw) };
        /// The `len` bytes vt.c returned at `p`, which it keeps until the next feed.
        fn bytes<'a>(p: *const u8, len: usize) -> &'a [u8] {
            if p.is_null() || len == 0 {
                return &[];
            }
            // SAFETY: vt.c keeps len bytes at p until the next feed, which needs the lock the
            // caller holds while it reads them
            unsafe { std::slice::from_raw_parts(p, len) }
        }
        let text = |p: *const u8, len: usize| String::from_utf8_lossy(bytes(p, len)).into_owned();
        Effects {
            bell: raw.bells > 0,
            clipboard: match raw.clipboard {
                CLIPBOARD_TEXT => Some(Some(text(raw.clip, raw.clip_len))),
                CLIPBOARD_CLEAR => Some(None),
                _ => None,
            },
            notification: raw
                .notified
                .then(|| (text(raw.title, raw.title_len), text(raw.body, raw.body_len))),
            progress: (raw.progress_state >= 0).then_some((raw.progress_state, raw.progress)),
            statuses: StatusReport::decode(bytes(raw.statuses, raw.statuses_len)),
            clipboard_generation: raw.clipboard_generation,
            clipboard_reset: raw.clipboard_reset,
            clipboard_reads: (raw.clipboard_reads > 0)
                .then_some((raw.clipboard_reads, raw.clipboard_read_kind)),
            command: raw.command_finished.then_some((
                raw.command_has_exit.then_some(raw.command_exit),
                raw.command_ms,
            )),
            tmux_detached: raw.tmux_detached,
        }
    }

    /// Text vt.c returned (`len` bytes at `p`, kept until its next text call) as a Java string;
    /// null for a null `p`. Called with the lock held.
    fn text(&self, env: &mut JNIEnv<'_>, p: *const u8, len: usize) -> jstring {
        if p.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: vt.c keeps len bytes at p until its next text call, which needs the lock
        let text = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, len) });
        env.new_string(text)
            .map_or(std::ptr::null_mut(), JString::into_raw)
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        unsafe { appine_vt_free(self.0) };
    }
}

/// Owns one vt.c render state and frame buffers, locked independently from [`Term`].
struct Render(*mut AppineVtRender);

// SAFETY: the render state is only used under the tab's render lock (module docs)
unsafe impl Send for Render {}

impl Drop for Render {
    fn drop(&mut self) {
        unsafe { appine_vt_render_free(self.0) };
    }
}

/// What programs asked of the app in one read of the console: the bell (any number of BELs
/// counts once), a clipboard write (`Some(None)` clears it), a notification (title, body), the
/// last progress report (OSC 9;4: libghostty-vt's state and the percentage, -1 for none), the
/// program status reports (OSC 7501), in order, clipboard reads (OSC 52 "?": how many, and the
/// clipboard the last named, `c`, `p` or `s`), which the app answers once the user agrees, the
/// last command the shell's prompt marks (OSC 133) saw finish (its exit code when the shell
/// reported one, and how long it ran in milliseconds), and the end of tmux's control mode, which
/// vt.c detached as it started.
struct Effects {
    bell: bool,
    clipboard: Option<Option<String>>,
    notification: Option<(String, String)>,
    progress: Option<(i32, i32)>,
    statuses: Vec<StatusReport>,
    /// Shared by the last RIS and all subsequent clipboard reads in this batch.
    clipboard_generation: u64,
    clipboard_reset: bool,
    clipboard_reads: Option<(u32, u8)>,
    command: Option<(Option<i32>, u64)>,
    tmux_detached: bool,
}

/// A program status report (OSC 7501), as vt.c queues it: libghostty-vt's state and kind, the
/// percentage (-1 for none), and the record's id, title and message.
struct StatusReport {
    state: i32,
    kind: i32,
    progress: i32,
    id: String,
    title: String,
    message: String,
}

impl StatusReport {
    /// The reports vt.c queued (`STATUS_HEADER_BYTES` in vt.c has the layout).
    fn decode(mut bytes: &[u8]) -> Vec<StatusReport> {
        let mut reports = Vec::new();
        while bytes.len() >= STATUS_HEADER_BYTES {
            let id = usize::from(bytes[3]);
            let title = usize::from(bytes[4]);
            let message = usize::from(u16::from_le_bytes([bytes[5], bytes[6]]));
            let end = STATUS_HEADER_BYTES + id + title + message;
            let Some(text) = bytes.get(STATUS_HEADER_BYTES..end) else {
                break;
            };
            let string = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            reports.push(StatusReport {
                state: i32::from(bytes[0]),
                kind: i32::from(bytes[1]),
                progress: i32::from(bytes[2] as i8),
                id: string(&text[..id]),
                title: string(&text[id..id + title]),
                message: string(&text[id + title..]),
            });
            bytes = &bytes[end..];
        }
        reports
    }
}

fn deliver_command_finished(
    env: &mut JNIEnv<'_>,
    session: &JObject<'_>,
    exit: Option<i32>,
    ms: u64,
) -> bool {
    let args = [
        JValue::Bool(u8::from(exit.is_some())),
        JValue::Int(exit.unwrap_or(0)),
        JValue::Long(i64::try_from(ms).unwrap_or(i64::MAX)),
    ];
    env.call_method(session, "onCommandFinished", "(ZIJ)V", &args)
        .is_ok()
}

fn clipboard_generation(generation: u64) -> jlong {
    (generation & i64::MAX as u64) as jlong
}

impl Effects {
    /// Whether a program reported its progress or status, which lasts while its process group
    /// keeps the foreground ([`pump`]).
    fn reported(&self) -> bool {
        self.progress.is_some() || !self.statuses.is_empty()
    }

    /// Hands them to the tab's `VtSession` (`onBell`, `onClipboard`, `onNotification`,
    /// `onProgress`, `onStatus` for each status report, `onClipboardReset`, `onClipboardRead`,
    /// `onCommandFinished`, `onTmuxDetached`). Returns false when a call threw. The strings
    /// are local references, deleted after each call: the pump stays in native code for the tab's
    /// whole life, so they would otherwise pile up.
    fn deliver(self, env: &mut JNIEnv<'_>, session: &JObject<'_>) -> bool {
        if self.bell && env.call_method(session, "onBell", "()V", &[]).is_err() {
            return false;
        }
        if let Some(clip) = self.clipboard {
            let text = match clip.map(|t| env.new_string(t)) {
                Some(Ok(s)) => JObject::from(s),
                Some(Err(_)) => return false,
                None => JObject::null(),
            };
            let sig = "(Ljava/lang/String;)V";
            let called = env.call_method(session, "onClipboard", sig, &[JValue::Object(&text)]);
            let _ = env.delete_local_ref(text);
            if called.is_err() {
                return false;
            }
        }
        if let Some((title, body)) = self.notification {
            let (Ok(title), Ok(body)) = (env.new_string(title), env.new_string(body)) else {
                return false;
            };
            let sig = "(Ljava/lang/String;Ljava/lang/String;)V";
            let args = [JValue::Object(&title), JValue::Object(&body)];
            let called = env.call_method(session, "onNotification", sig, &args);
            let _ = env.delete_local_ref(title);
            let _ = env.delete_local_ref(body);
            if called.is_err() {
                return false;
            }
        }
        if let Some((state, percent)) = self.progress {
            let args = [JValue::Int(state), JValue::Int(percent)];
            if env
                .call_method(session, "onProgress", "(II)V", &args)
                .is_err()
            {
                return false;
            }
        }
        for report in self.statuses {
            let (Ok(id), Ok(title), Ok(message)) = (
                env.new_string(report.id),
                env.new_string(report.title),
                env.new_string(report.message),
            ) else {
                return false;
            };
            let sig = "(IIILjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V";
            let args = [
                JValue::Int(report.state),
                JValue::Int(report.kind),
                JValue::Int(report.progress),
                JValue::Object(&id),
                JValue::Object(&title),
                JValue::Object(&message),
            ];
            let called = env.call_method(session, "onStatus", sig, &args);
            let _ = env.delete_local_ref(id);
            let _ = env.delete_local_ref(title);
            let _ = env.delete_local_ref(message);
            if called.is_err() {
                return false;
            }
        }
        let generation = JValue::Long(clipboard_generation(self.clipboard_generation));
        if self.clipboard_reset
            && env
                .call_method(session, "onClipboardReset", "(J)V", &[generation])
                .is_err()
        {
            return false;
        }
        if let Some((count, kind)) = self.clipboard_reads {
            let args = [
                JValue::Int(i32::from(kind)),
                JValue::Int(count as i32),
                generation,
            ];
            if env
                .call_method(session, "onClipboardRead", "(IIJ)V", &args)
                .is_err()
            {
                return false;
            }
        }
        if let Some((exit, ms)) = self.command
            && !deliver_command_finished(env, session, exit, ms)
        {
            return false;
        }
        if self.tmux_detached
            && env
                .call_method(session, "onTmuxDetached", "()V", &[])
                .is_err()
        {
            return false;
        }
        true
    }
}

struct Tab {
    /// This tab's handle in [`TABS`], by which a compression pass is scheduled.
    id: jlong,
    /// The kernel's handle in the crate root's table ([`machine`]).
    machine: jlong,
    console: u32,
    term: Mutex<Term>,
    /// Separate from `term` so row encoding and deferred style work run without holding the
    /// terminal lock. Lock order: `render` before `term` before `COMPRESS` / `frame_gate`.
    render: Mutex<Render>,
    /// Output changed the terminal since the last frame. The pump tells the view only when it sets
    /// this, so a burst of output asks for one frame; `frame` clears it before capturing.
    dirty: AtomicBool,
    /// Terminal or viewport state changed since the last frame capture, or a pending hold/search/
    /// animation requires another capture. Checked lock-free by incremental `VtNative.frame` calls
    /// so pure UI redraws (cursor blink, pixel scroll, preedit) avoid locking `render` and `term`.
    frame_dirty: AtomicBool,
    /// Set by `frame` on the UI thread while waiting for `term`, so `vt-pump` and `vt-compress`
    /// yield instead of re-acquiring `term` ahead of the frame on an unfair mutex.
    frame_waiting: AtomicBool,
    /// Leaf condition variable that wakes `vt-pump` as soon as `frame` acquires `term`. Never
    /// acquired while holding `COMPRESS`, and never held while locking `term` or `render`.
    frame_gate: (Mutex<()>, Condvar),
    /// Monotonic millisecond timestamp (`monotonic_ms()`) of the last console output run fed on this
    /// tab, or `0` before any output.
    last_output_ms: AtomicU64,
    /// Bumped under `term` whenever `VtNative.reset` clears `Term.1` outside `vt-pump`, so
    /// `vt-pump` can cache the last synchronized fallback title and skip re-locking `term` on
    /// unchanged steady-state output.
    title_reset_epoch: AtomicU64,
}

impl Tab {
    /// Writes input to the console of `m` (this tab's kernel) until all of it is taken; false once
    /// the console is gone.
    fn write(&self, m: &Machine, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            match m.write_console(self.console, data) {
                Ok(n) => data = &data[n..],
                Err(_) => return false,
            }
        }
        true
    }

    /// The terminal, locked until the guard goes; letting it go schedules a compression pass when
    /// the call left work for one.
    fn term(&self) -> TermGuard<'_> {
        TermGuard {
            tab: self,
            term: self.term.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }

    /// Yields `vt-pump` briefly when the UI thread is waiting to acquire `term` for a frame,
    /// avoiding unfair mutex barging during continuous high-throughput output. Must be called with
    /// no locks held.
    fn yield_for_frame(&self) {
        if !self.frame_waiting.load(Ordering::Acquire) {
            return;
        }
        let mut g = self
            .frame_gate
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while self.frame_waiting.load(Ordering::Acquire) {
            let (next, res) = self
                .frame_gate
                .1
                .wait_timeout(g, FRAME_YIELD_TIMEOUT)
                .unwrap_or_else(PoisonError::into_inner);
            g = next;
            if res.timed_out() {
                break;
            }
        }
    }

    /// Records that console output arrived on this tab right now.
    fn note_output(&self) {
        self.last_output_ms.store(monotonic_ms(), Ordering::Release);
    }

    /// Marks that terminal or viewport state changed so the next incremental `frame` runs.
    fn mark_frame_dirty(&self) {
        self.frame_dirty.store(true, Ordering::Release);
    }

    /// Whether console output arrived on this tab within the last `within_ms` milliseconds.
    fn recently_active(&self, within_ms: u64) -> bool {
        let last = self.last_output_ms.load(Ordering::Acquire);
        last != 0 && monotonic_ms().saturating_sub(last) <= within_ms
    }

    /// The kernel, for the duration of one call; None once it is stopped.
    fn machine(&self) -> Option<Arc<Machine>> {
        machine(self.machine)
    }

    /// Feeds a non-empty console output run into the terminal. Foreground runs feed in
    /// [`PUMP_FEED_CHUNK`] slices under one lock acquisition while no frame is waiting, releasing
    /// `term` and yielding on `frame_gate` between slices as soon as `frame` sets `frame_waiting`.
    /// Replies are drained before every unlock so `paste`/`resize`/`promptClick` see an empty
    /// buffer.
    fn feed_run(
        &self,
        data: &[u8],
        background: bool,
        password_input: bool,
    ) -> (Vec<u8>, bool, Effects, PromptState) {
        debug_assert!(!data.is_empty());
        self.note_output();
        let mut off = 0;
        let mut replies = Vec::new();
        loop {
            self.yield_for_frame();
            let mut term = self.term();
            if off == 0 {
                unsafe { appine_vt_set_password_input(term.0, password_input) };
            }
            loop {
                let end = if background {
                    data.len()
                } else {
                    (off + PUMP_FEED_CHUNK).min(data.len())
                };
                let chunk_replies = term.feed(&data[off..end], background);
                self.mark_frame_dirty();
                if !chunk_replies.is_empty() {
                    if replies.is_empty() {
                        replies = chunk_replies;
                    } else {
                        replies.extend_from_slice(&chunk_replies);
                    }
                }
                off = end;
                if off >= data.len() || self.frame_waiting.load(Ordering::Acquire) {
                    break;
                }
            }
            if off >= data.len() {
                let titled = unsafe { appine_vt_take_title_changed(term.0) };
                let effects = term.take_effects();
                let prompt = term.prompt_state();
                return (replies, titled, effects, prompt);
            }
        }
    }

    /// One step of this tab's scheduled compression pass, which `may_wait` for the terminal to be
    /// idle: the delay before the next one, None once the pass is over.
    fn compress_step(&self, may_wait: bool) -> Option<Duration> {
        if self.frame_waiting.load(Ordering::Acquire) {
            return Some(COMPRESS_STEP_GAP);
        }
        // Not through term(), whose guard would schedule this very pass
        let term = self.term.lock().unwrap_or_else(PoisonError::into_inner);
        match unsafe { appine_vt_compress_step(term.0, may_wait) } {
            COMPRESS_STEP => {
                if self.recently_active(COMPRESS_IDLE.as_millis() as u64) {
                    Some(COMPRESS_ACTIVE_STEP_GAP)
                } else {
                    Some(COMPRESS_STEP_GAP)
                }
            }
            COMPRESS_WAIT => Some(COMPRESS_IDLE),
            _ => None,
        }
    }
}

/// Sets [`Tab::frame_waiting`] on entry and clears it (waking any yielding `vt-pump`) once `frame`
/// acquires `term` or unwinds.
struct FrameWait<'a>(&'a Tab);

impl<'a> FrameWait<'a> {
    fn enter(tab: &'a Tab) -> Self {
        tab.frame_waiting.store(true, Ordering::Release);
        Self(tab)
    }
}

impl Drop for FrameWait<'_> {
    fn drop(&mut self) {
        self.0.frame_waiting.store(false, Ordering::Release);
        let _g = self
            .0
            .frame_gate
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.0.frame_gate.1.notify_all();
    }
}

/// A tab's locked terminal ([`Tab::term`]). Every call into vt.c goes through one, so when the
/// lock goes, vt.c can tell whether the call made compression work (output moved rows into the
/// scrollback, a resize, a read that restored compressed pages) and the pass is scheduled then.
struct TermGuard<'a> {
    tab: &'a Tab,
    term: MutexGuard<'a, Term>,
}

impl Deref for TermGuard<'_> {
    type Target = Term;

    fn deref(&self) -> &Term {
        &self.term
    }
}

impl DerefMut for TermGuard<'_> {
    fn deref_mut(&mut self) -> &mut Term {
        &mut self.term
    }
}

impl Drop for TermGuard<'_> {
    fn drop(&mut self) {
        // Still under the tab's lock; the schedule's lock is only ever taken after it
        if unsafe { appine_vt_compress_wanted(self.term.0) } {
            compress_later(self.tab.id);
        }
    }
}

static TABS: Mutex<BTreeMap<jlong, Arc<Tab>>> = Mutex::new(BTreeMap::new());
static NEXT_TAB: AtomicI64 = AtomicI64::new(1);

/// Creates the terminal of an open console; returns the tab handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_create<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
    cols: jint,
    rows: jint,
    cell_width: jint,
    cell_height: jint,
) -> jlong {
    guarded!("VtNative.create", 0, {
        if machine(handle).is_none() {
            throw(&mut env, "the machine is stopped");
            return 0;
        }
        let (cols, rows, cw, ch) = size(cols, rows, cell_width, cell_height);
        let raw = unsafe { appine_vt_new(cols, rows, cw, ch) };
        if raw.is_null() {
            throw(&mut env, "cannot create a terminal");
            return 0;
        }
        let Some(id) = register(handle, console, raw) else {
            throw(&mut env, "cannot create a terminal");
            return 0;
        };
        id
    })
}

/// Creates the terminal of an open console from a tab's saved `snapshot` ([`snapshot`]), settled
/// for a new shell (vt.c's `appine_vt_restore`); returns the tab handle, 0 when the snapshot
/// cannot be decoded.
///
/// [`snapshot`]: Java_io_github_mthli_appine_VtNative_snapshot
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_restore<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
    snapshot: JByteArray<'l>,
    cols: jint,
    rows: jint,
    cell_width: jint,
    cell_height: jint,
) -> jlong {
    guarded!("VtNative.restore", 0, {
        if machine(handle).is_none() {
            throw(&mut env, "the machine is stopped");
            return 0;
        }
        let Ok(data) = env.convert_byte_array(&snapshot) else {
            return 0;
        };
        let (cols, rows, cw, ch) = size(cols, rows, cell_width, cell_height);
        let raw = unsafe { appine_vt_restore(data.as_ptr(), data.len(), cols, rows, cw, ch) };
        if raw.is_null() {
            return 0;
        }
        register(handle, console, raw).unwrap_or(0)
    })
}

/// Registers a new terminal of kernel `machine`'s `console` in [`TABS`]; returns its handle, or
/// None when the render state cannot be allocated (freeing `raw`).
fn register(machine: jlong, console: jint, raw: *mut AppineVt) -> Option<jlong> {
    let term = Term(raw, None);
    let render_raw = unsafe { appine_vt_render_new() };
    if render_raw.is_null() {
        return None;
    }
    let id = NEXT_TAB.fetch_add(1, Ordering::Relaxed);
    let tab = Tab {
        id,
        machine,
        console: console as u32,
        term: Mutex::new(term),
        render: Mutex::new(Render(render_raw)),
        dirty: AtomicBool::new(false),
        frame_dirty: AtomicBool::new(true),
        frame_waiting: AtomicBool::new(false),
        frame_gate: (Mutex::new(()), Condvar::new()),
        last_output_ms: AtomicU64::new(0),
        title_reset_epoch: AtomicU64::new(0),
    };
    TABS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, Arc::new(tab));
    Some(id)
}

/// Sets the cursor's default shape (`style`, libghostty-vt's `GhosttyCursorStyle`) and whether it
/// blinks, the user's setting; shown at once unless a program chose its own cursor.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_setCursor<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    style: jint,
    blink: jboolean,
) {
    guarded!("VtNative.setCursor", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_set_cursor(term.0, style, blink != 0) };
            tab.mark_frame_dirty();
        }
    })
}

/// Applies the terminal's light or dark theme: default colours and palette, the answer to colour
/// scheme queries, and any mode 2031 report for a program that enabled it. Returns queued terminal
/// replies (empty when none, null when the tab is gone) so the caller can write them to the
/// console at once rather than waiting for the pump's next read.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_setTheme<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    light: jboolean,
) -> jbyteArray {
    guarded!("VtNative.setTheme", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let replies = {
            let mut term = tab.term();
            unsafe { appine_vt_set_theme(term.0, light != 0) };
            tab.mark_frame_dirty();
            term.take_replies()
        };
        bytes_array(&mut env, &replies)
    })
}

/// Shows bytes from the app itself (not the program) as if the console had printed them; replies
/// are dropped.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_print<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    data: JByteArray<'l>,
) {
    guarded!("VtNative.print", (), {
        let Some(tab) = tab(handle) else { return };
        let Ok(data) = env.convert_byte_array(&data) else {
            return;
        };
        let mut term = tab.term();
        term.feed(&data, false);
        tab.mark_frame_dirty();
        // The app's own text asks nothing of it
        term.take_effects();
    })
}

/// Sanitizes a foreground process command line (falling back to `comm`) for use as a fallback tab
/// title: replaces control characters with `?` and truncates cleanly at 256 bytes. Returns `None`
/// for Appine's own `login.sh` startup wrapper.
fn sanitize_fg_title(fg: &ConsoleForeground) -> Option<String> {
    if fg
        .cmdline
        .starts_with("sh -c # Login for an Appine terminal tab")
        || fg.cmdline.contains(" appine-login ")
    {
        return None;
    }
    let src = if fg.cmdline.is_empty() || fg.cmdline.contains('\n') {
        fg.comm.as_str()
    } else {
        fg.cmdline.as_str()
    };
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_BYTES: usize = 256;
    let mut out = String::with_capacity(trimmed.len().min(MAX_BYTES));
    for ch in trimmed.chars() {
        let c = if ch.is_control() { '?' } else { ch };
        if out.len() + c.len_utf8() > MAX_BYTES {
            break;
        }
        out.push(c);
    }
    (!out.is_empty()).then_some(out)
}

struct PromptState {
    at_prompt: bool,
    alternate: bool,
    mode: i32,
}

impl PromptState {
    fn idle_shell(&self, fg: &ConsoleForeground) -> bool {
        !self.alternate
            && fg.interactive_shell
            && (self.mode == PROMPT_NONE || (self.mode == PROMPT_ASH && !fg.canonical_input))
    }
}

/// A pump iteration after feeding console output, or after a probe timeout (no effects).
struct PumpRead {
    prompt: PromptState,
    effects: Option<Effects>,
    titled: bool,
    foreground_newline: bool,
}

struct FallbackTracker {
    command: Option<(i32, Instant)>,
    explicit_title: bool,
    // Index into FG_PROBE_DELAYS. At the end the next read waits indefinitely.
    probe_step: usize,
}

#[derive(Default)]
struct FallbackUpdate {
    // None keeps the current title. Some(None) clears it.
    title: Option<Option<String>>,
    finished_ms: Option<u64>,
}

impl FallbackTracker {
    fn new() -> Self {
        Self {
            command: None,
            explicit_title: false,
            probe_step: FG_PROBE_DELAYS.len(),
        }
    }

    fn update(&mut self, read: &PumpRead, fg: Option<&ConsoleForeground>) -> FallbackUpdate {
        if read.effects.is_none() {
            self.probe_step += 1;
        }
        let mut update = FallbackUpdate::default();
        if read.prompt.at_prompt || read.prompt.mode == PROMPT_FULL {
            *self = Self::new();
            update.title = Some(None);
            return update;
        }
        if read.titled {
            self.explicit_title = true;
            update.title = Some(None);
        }
        match fg {
            Some(fg) if !fg.interactive_shell => {
                self.probe_step = FG_PROBE_DELAYS.len();
                if self.command.is_none_or(|(pgid, _)| pgid != fg.pgid) {
                    self.command = Some((fg.pgid, Instant::now()));
                    self.explicit_title = read.titled;
                }
                if !self.explicit_title {
                    update.title = Some(sanitize_fg_title(fg));
                }
            }
            Some(fg) if read.prompt.idle_shell(fg) => {
                if let Some((_, start)) = self.command.take() {
                    self.explicit_title = false;
                    update.title = Some(None);
                    if read.effects.as_ref().is_none_or(|e| e.command.is_none()) {
                        update.finished_ms = Some(start.elapsed().as_millis() as u64);
                    }
                }
                if read.foreground_newline {
                    self.probe_step = 0;
                }
            }
            Some(_) if !read.prompt.alternate => {
                // Ash may still be running a canonical builtin or about to resume raw input.
                // Only new output rearms the probes. The final timeout clears a stale title.
                if read.prompt.mode == PROMPT_ASH && self.command.is_some() {
                    if read.effects.is_some() {
                        self.probe_step = 0;
                    } else if self.probe_step >= FG_PROBE_DELAYS.len() {
                        *self = Self::new();
                        update.title = Some(None);
                    }
                } else if read.foreground_newline {
                    self.probe_step = 0;
                }
            }
            _ => self.probe_step = FG_PROBE_DELAYS.len(),
        }
        update
    }
}

/// Caches the console's [`ConsoleForeground`] by its lightweight [`ConsoleForegroundKey`] across
/// pump reads so steady-state output skips repeated BKL acquisitions and guest `mm.args` reads.
struct FgCache {
    cached: Option<(ConsoleForegroundKey, ConsoleForeground)>,
    transient: Option<ConsoleForeground>,
}

impl FgCache {
    fn new() -> Self {
        Self {
            cached: None,
            transient: None,
        }
    }

    fn resolve(
        &mut self,
        m: &Machine,
        console: u32,
        need_fg: bool,
        timeout: bool,
        fg_key: Option<ConsoleForegroundKey>,
    ) -> Option<&ConsoleForeground> {
        self.transient = None;
        if !need_fg {
            return None;
        }
        if timeout {
            self.cached = None;
            self.transient = m.console_foreground_process(console).ok();
            return self.transient.as_ref();
        }
        let Some(key) = fg_key else {
            self.cached = None;
            return None;
        };
        if self.cached.as_ref().is_some_and(|(k, _)| *k == key) {
            return self.cached.as_ref().map(|(_, f)| f);
        }
        let Ok(fresh) = m.console_foreground_process(console) else {
            self.cached = None;
            return None;
        };
        if fresh.pgid == key.pgid
            && fresh.pid == key.pid
            && fresh.canonical_input == key.canonical_input
        {
            self.cached = Some((key, fresh));
            self.cached.as_ref().map(|(_, f)| f)
        } else {
            self.cached = None;
            self.transient = Some(fresh);
            self.transient.as_ref()
        }
    }
}

/// Caches the last fallback title synchronized into `Term.1` alongside `Tab::title_reset_epoch`,
/// so `vt-pump` skips re-locking `Tab::term` on steady-state chunks when the title is unchanged.
struct TitleSync {
    last: Option<Option<String>>,
    reset_epoch: u64,
}

impl TitleSync {
    fn new(tab: &Tab) -> Self {
        Self {
            last: None,
            reset_epoch: tab.title_reset_epoch.load(Ordering::Acquire),
        }
    }

    /// Synchronizes `next` into `tab.term().1`, returning whether `Term.1` changed.
    fn sync(&mut self, tab: &Tab, next: Option<String>) -> bool {
        let epoch = tab.title_reset_epoch.load(Ordering::Acquire);
        if epoch == self.reset_epoch && self.last.as_ref() == Some(&next) {
            return false;
        }
        let mut term = tab.term();
        let changed = term.1 != next;
        if changed {
            term.1 = next.clone();
        }
        self.last = Some(next);
        self.reset_epoch = tab.title_reset_epoch.load(Ordering::Acquire);
        changed
    }
}

/// Moves the console's output into the terminal until the session ends or the console is closed;
/// calls `session.onOutput()` whenever the screen changed after the last frame was taken,
/// `session.onTitle()` when a program or foreground-process fallback changed the title, `onBell`,
/// `onClipboard`, `onNotification`, `onProgress`, `onStatus`, `onClipboardReset`, `onClipboardRead`,
/// `onCommandFinished` and `onTmuxDetached` for what programs asked of the app and what the
/// shell's prompt marks (or foreground-process fallback) told ([`Effects`]), and `onForeground()`
/// once the process group that was in the foreground when progress or a status was last reported
/// no longer is.
///
/// vt.c expires transient reports at a command end or primary prompt. The foreground group
/// supplies a fallback for shells without marks (progress/status expiry, command titles, busy
/// state and command-completion timing) and for busybox ash's missing preexec command titles.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_pump<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    session: JObject<'l>,
) {
    guarded!("VtNative.pump", (), {
        let Some(tab) = tab(handle) else { return };
        let mut buf = vec![0u8; 64 * 1024];
        // The foreground process group when progress or a status was last reported, while that
        // report lasts.
        let mut reporter = None;
        let mut fallback = FallbackTracker::new();
        let mut fg_cache = FgCache::new();
        let mut title_sync = TitleSync::new(&tab);
        loop {
            // Looked up again for every read, so the kernel is not kept once the service stops it.
            let Some(m) = tab.machine() else { break };
            let timeout = FG_PROBE_DELAYS.get(fallback.probe_step).copied();
            let (read, fg_pgrp, fg_key) =
                match m.read_console_run_state(tab.console, &mut buf, timeout) {
                    Ok(Some(r)) if r.len == 0 => break,
                    Err(_) => break,
                    Ok(Some(r)) => {
                        // Password input, foreground group and foreground identity were sampled
                        // under the same BKL acquisition as the read. Feed the run, then unlock
                        // before writing replies.
                        let (replies, titled, effects, prompt) =
                            tab.feed_run(&buf[..r.len], r.background, r.password_input);
                        if !replies.is_empty() && !tab.write(&m, &replies) {
                            break;
                        }
                        (
                            PumpRead {
                                prompt,
                                effects: Some(effects),
                                titled,
                                foreground_newline: !r.background && buf[..r.len].contains(&b'\n'),
                            },
                            r.fg_pgrp,
                            r.fg_key,
                        )
                    }
                    Ok(None) => (
                        PumpRead {
                            prompt: tab.term().prompt_state(),
                            effects: None,
                            titled: false,
                            foreground_newline: false,
                        },
                        None,
                        None,
                    ),
                };

            let need_fg = !(read.prompt.at_prompt || read.prompt.mode == PROMPT_FULL);
            let fg = fg_cache.resolve(&m, tab.console, need_fg, read.effects.is_none(), fg_key);
            drop(m);

            let mut gave_back = false;
            if let Some(effects) = &read.effects {
                let pgid = fg.map(|f| f.pgid).or(fg_pgrp);
                if effects.reported() {
                    reporter = pgid;
                } else if reporter.is_some() && reporter != pgid {
                    reporter = None;
                    gave_back = true;
                }
            }
            let update = fallback.update(&read, fg);
            let mut title_notify = read.titled;
            if let Some(next_title) = update.title
                && title_sync.sync(&tab, next_title)
            {
                title_notify = true;
            }

            let output = read.effects.is_some() && !tab.dirty.swap(true, Ordering::AcqRel);
            if (output && env.call_method(&session, "onOutput", "()V", &[]).is_err())
                || (title_notify && env.call_method(&session, "onTitle", "()V", &[]).is_err())
                || !read.effects.is_none_or(|e| e.deliver(&mut env, &session))
                || !update
                    .finished_ms
                    .is_none_or(|ms| deliver_command_finished(&mut env, &session, None, ms))
                || (gave_back
                    && env
                        .call_method(&session, "onForeground", "()V", &[])
                        .is_err())
            {
                let _ = env.exception_clear();
                break;
            }
        }
    })
}

/// The title a program set (OSC 0/2), or the foreground-process fallback title while a command
/// runs without setting one under busybox ash or an unmarked shell; null when none.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_title<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jstring {
    guarded!("VtNative.title", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let term = tab.term();
        if let Some(title) = &term.1 {
            return env
                .new_string(title)
                .map_or(std::ptr::null_mut(), JString::into_raw);
        }
        let mut len = 0;
        let p = unsafe { appine_vt_title(term.0, &mut len) };
        term.text(&mut env, p, len)
    })
}

/// Whether the shell is at its prompt (or the input typed at it), as its prompt marks (OSC 133)
/// tell; false without them, on the alternate screen, or when the tab is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_atPrompt<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jboolean {
    guarded!("VtNative.atPrompt", 0, {
        tab(handle).is_some_and(|tab| unsafe { appine_vt_at_prompt(tab.term().0) }) as jboolean
    })
}

/// Whether closing the tab would interrupt a running command: false at an OSC 133 prompt, or (for
/// unmarked shells and busybox ash whose PS1 lost its marks) when the primary screen's foreground
/// process is an interactive shell waiting for input.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_busy<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jboolean {
    guarded!("VtNative.busy", 0, {
        let Some(tab) = tab(handle) else {
            return 0;
        };
        let prompt = tab.term().prompt_state();
        if prompt.at_prompt {
            return 0;
        }
        if prompt.alternate || prompt.mode == PROMPT_FULL {
            return 1;
        }
        let idle = tab
            .machine()
            .and_then(|m| m.console_foreground_process(tab.console).ok())
            .is_some_and(|fg| prompt.idle_shell(&fg));
        jboolean::from(!idle)
    })
}

/// Captures a frame (vt.c's format) of the rows that changed, or of all rows with `full`. The
/// buffer stays valid until the next call, which only the main thread makes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_frame<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    full: jboolean,
) -> jobject {
    guarded!("VtNative.frame", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let was_dirty = tab.frame_dirty.swap(false, Ordering::AcqRel);
        if full == 0 && !was_dirty {
            return std::ptr::null_mut();
        }
        tab.dirty.store(false, Ordering::Release);
        let render = tab.render.lock().unwrap_or_else(PoisonError::into_inner);
        let ok = {
            let wait = FrameWait::enter(&tab);
            let term = tab.term();
            drop(wait);
            unsafe { appine_vt_frame_begin(term.0, render.0, full != 0) }
        };
        if !ok {
            tab.mark_frame_dirty();
            return std::ptr::null_mut();
        }
        let mut len = 0;
        let p = unsafe { appine_vt_frame_end(render.0, &mut len) };
        if !p.is_null() && len >= 64 {
            // SAFETY: vt.c writes a 64-byte frame header at `p` while `render` is held.
            let hdr = unsafe { std::slice::from_raw_parts(p, 64) };
            let flags = hdr[27];
            let animation_ms = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);
            // Keep frame_dirty armed while search catch-up, resize settling, synchronized output
            // hold, or Kitty animations require subsequent frame captures.
            if (flags & 0xc0) != 0 || animation_ms > 0 {
                tab.mark_frame_dirty();
            }
        }
        drop(render);
        if p.is_null() {
            tab.mark_frame_dirty();
            return std::ptr::null_mut();
        }
        // SAFETY: vt.c keeps the frame until the next appine_vt_frame_end call (above)
        match unsafe { env.new_direct_byte_buffer(p as *mut u8, len) } {
            Ok(b) => b.into_raw(),
            Err(_) => {
                tab.mark_frame_dirty();
                std::ptr::null_mut()
            }
        }
    })
}

/// Copies the pixels of the Kitty image `id` at `generation`, as a frame named it, into `bitmap`
/// (mutable, `ARGB_8888`, the image's size); false when the image is no longer that generation or
/// size (a later frame names the new one), its pixels have not all arrived, or the bitmap does not
/// fit.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_image<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    id: jint,
    generation: jlong,
    bitmap: JObject<'l>,
) -> jboolean {
    guarded!("VtNative.image", 0, {
        let Some(tab) = tab(handle) else {
            return 0;
        };
        let raw = env.get_raw();
        let bitmap = bitmap.as_raw();
        let mut info = BitmapInfo {
            width: 0,
            height: 0,
            stride: 0,
            format: 0,
            flags: 0,
        };
        // SAFETY: a live JNIEnv of this thread and a Bitmap reference Kotlin passed
        if unsafe { AndroidBitmap_getInfo(raw, bitmap, &mut info) } != 0
            || info.format != BITMAP_RGBA_8888
        {
            return 0;
        }
        let mut pixels = std::ptr::null_mut();
        // SAFETY: as above; the pixels stay put until they are unlocked below
        if unsafe { AndroidBitmap_lockPixels(raw, bitmap, &mut pixels) } != 0 || pixels.is_null() {
            return 0;
        }
        let copied = unsafe {
            appine_vt_image(
                tab.term().0,
                id as u32,
                generation as u64,
                pixels.cast(),
                info.width,
                info.height,
                info.stride as usize,
            )
        };
        // SAFETY: locked above; unlocking also tells the bitmap its pixels changed
        unsafe { AndroidBitmap_unlockPixels(raw, bitmap) };
        copied as jboolean
    })
}

/// Whether the console reads a password now (lines without echo), noted for the frames' cursor;
/// the pump notes it at every read, and the view asks again while it shows the lock, since a
/// program may turn echo back on without printing anything after (sudo prints its line break
/// first). False when the tab or its console is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_passwordInput<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jboolean {
    guarded!("VtNative.passwordInput", 0, {
        let Some(tab) = tab(handle) else {
            return 0;
        };
        let password = tab
            .machine()
            .is_some_and(|m| m.console_password_input(tab.console).unwrap_or(false));
        let term = tab.term();
        unsafe { appine_vt_set_password_input(term.0, password) };
        tab.mark_frame_dirty();
        password as jboolean
    })
}

/// Resizes the terminal and then the console (whose foreground group gets SIGWINCH); returns the
/// replies the terminal has for the console, such as the in-band size report a program asked for
/// with mode 2048 (empty when there are none, null when the tab is gone), for the caller to write
/// after the resize: the pump would send them only after its next read.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_resize<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    cols: jint,
    rows: jint,
    cell_width: jint,
    cell_height: jint,
) -> jbyteArray {
    guarded!("VtNative.resize", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let (cols, rows, cw, ch) = size(cols, rows, cell_width, cell_height);
        let replies = {
            let mut term = tab.term();
            unsafe { appine_vt_resize(term.0, cols, rows, cw, ch) };
            tab.mark_frame_dirty();
            term.take_replies()
        };
        if let Some(m) = tab.machine() {
            let _ = m.resize_console(tab.console, rows, cols);
        }
        bytes_array(&mut env, &replies)
    })
}

fn size(cols: jint, rows: jint, cell_width: jint, cell_height: jint) -> (u16, u16, u32, u32) {
    (
        cols.clamp(1, 0xffff) as u16,
        rows.clamp(1, 0xffff) as u16,
        cell_width.max(1) as u32,
        cell_height.max(1) as u32,
    )
}

/// Encodes a key for the program in the terminal's current modes (cursor keys, keypad, Kitty
/// keyboard protocol); null when it fails. `text` is what the key types without Ctrl and Alt.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_key<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    key: jint,
    mods: jint,
    consumed: jint,
    action: jint,
    text: JString<'l>,
    unshifted: jint,
) -> jbyteArray {
    guarded!("VtNative.key", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let text = if text.is_null() {
            String::new()
        } else {
            string(&mut env, &text).unwrap_or_default()
        };
        let mut out = [0u8; 128];
        let n = unsafe {
            appine_vt_key(
                tab.term().0,
                key,
                mods as u16,
                consumed as u16,
                action,
                if text.is_empty() {
                    std::ptr::null()
                } else {
                    text.as_ptr()
                },
                text.len(),
                unshifted as u32,
                out.as_mut_ptr(),
                out.len(),
            )
        };
        encoded(&mut env, &out, n)
    })
}

/// Pastes clipboard text as the terminal's modes ask (bracketed paste, line breaks, unsafe
/// control bytes); returns the bytes for the console, or null when the text could run commands
/// and `allow_unsafe` is false (the view asks first and tries again). An empty array when it
/// failed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_paste<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    text: JString<'l>,
    allow_unsafe: jboolean,
) -> jbyteArray {
    guarded!("VtNative.paste", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let Some(text) = string(&mut env, &text) else {
            return std::ptr::null_mut();
        };
        let bytes = {
            let mut term = tab.term();
            match unsafe { appine_vt_paste(term.0, text.as_ptr(), text.len(), allow_unsafe != 0) } {
                0 => term.take_replies(),
                1 => return std::ptr::null_mut(),
                _ => Vec::new(),
            }
        };
        bytes_array(&mut env, &bytes)
    })
}

/// Encodes a mouse event at pixel (`x`, `y`) of the grid; empty when the program does not take
/// it, null when encoding failed. `action`: 0 press, 1 release, 2 motion; `button`: 0 none,
/// 1 left, 2 right, 3 middle, 4 and 5 the wheel up and down, 6 and 7 left and right.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_mouse<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    action: jint,
    button: jint,
    mods: jint,
    x: jfloat,
    y: jfloat,
    pressed: jboolean,
) -> jbyteArray {
    guarded!("VtNative.mouse", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let mut out = [0u8; 64];
        let n = unsafe {
            appine_vt_mouse(
                tab.term().0,
                action,
                button,
                mods as u16,
                x,
                y,
                pressed != 0,
                out.as_mut_ptr(),
                out.len(),
            )
        };
        encoded(&mut env, &out, n)
    })
}

/// Whether the program wants mouse events with Shift held, as set by XTSHIFTESCAPE (`CSI > Ps s`).
/// False when the tab is gone or the program has not requested it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_mouseShiftCapture<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jboolean {
    guarded!("VtNative.mouseShiftCapture", 0, {
        tab(handle).is_some_and(|tab| unsafe { appine_vt_mouse_shift_capture(tab.term().0) })
            as jboolean
    })
}

/// Encodes focus gained or lost; empty when the program did not ask for focus events.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_focus<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    gained: jboolean,
) -> jbyteArray {
    guarded!("VtNative.focus", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let mut out = [0u8; 16];
        let n = unsafe { appine_vt_focus(tab.term().0, gained != 0, out.as_mut_ptr(), out.len()) };
        encoded(&mut env, &out, n)
    })
}

/// The first `n` bytes of an encoder's output, null when it failed (`n` < 0).
fn encoded(env: &mut JNIEnv<'_>, out: &[u8], n: isize) -> jbyteArray {
    match usize::try_from(n).ok().and_then(|n| out.get(..n)) {
        Some(bytes) => bytes_array(env, bytes),
        None => std::ptr::null_mut(),
    }
}

fn bytes_array(env: &mut JNIEnv<'_>, bytes: &[u8]) -> jbyteArray {
    env.byte_array_from_slice(bytes)
        .map_or(std::ptr::null_mut(), JByteArray::into_raw)
}

/// Scrolls the viewport by `delta` rows (negative: back); 0 returns to the bottom.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_scroll<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    delta: jint,
) {
    guarded!("VtNative.scroll", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_scroll(term.0, delta) };
            tab.mark_frame_dirty();
        }
    })
}

/// Scrolls the viewport by `delta` prompts (negative: back), as the shell's prompt marks
/// (OSC 133) find them; nothing without them.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_jumpPrompt<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    delta: jint,
) {
    guarded!("VtNative.jumpPrompt", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_jump_prompt(term.0, delta) };
            tab.mark_frame_dirty();
        }
    })
}

/// Starts a selection gesture at viewport cell (`x`, `y`), pixel (`px`, `py`) from the grid's
/// corner: selects the word or the line there (`behavior`, libghostty-vt's
/// `GhosttySelectionGestureBehavior`); false when there is none (the selection is then cleared).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_gesturePress<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    behavior: jint,
    x: jint,
    y: jint,
    px: jfloat,
    py: jfloat,
) -> jboolean {
    guarded!("VtNative.gesturePress", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe {
                appine_vt_gesture_press(term.0, behavior, cell(x), cell(y), px.into(), py.into())
            };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Drags the selection gesture on to viewport cell (`x`, `y`), pixel (`px`, `py`), extending the
/// selection by words or lines; false when the selection stays as it was.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_gestureDrag<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
    px: jfloat,
    py: jfloat,
) -> jboolean {
    guarded!("VtNative.gestureDrag", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok =
                unsafe { appine_vt_gesture_drag(term.0, cell(x), cell(y), px.into(), py.into()) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Ends the selection gesture, keeping its selection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_gestureEnd<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("VtNative.gestureEnd", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_gesture_end(term.0) };
            tab.mark_frame_dirty();
        }
    })
}

/// A mouse's left button pressed at viewport cell (`x`, `y`), pixel (`px`, `py`), at `time_ns`:
/// a timed press of the selection gesture, which counts the clicks (`interval_ns` apart at most).
/// Returns the click count, 0 when it failed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_mousePress<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
    px: jfloat,
    py: jfloat,
    time_ns: jlong,
    interval_ns: jlong,
    output: jboolean,
) -> jint {
    guarded!("VtNative.mousePress", 0, {
        tab(handle).map_or(0, |tab| {
            let term = tab.term();
            let n = unsafe {
                appine_vt_mouse_press(
                    term.0,
                    cell(x),
                    cell(y),
                    px.into(),
                    py.into(),
                    time_ns.max(0) as u64,
                    interval_ns.max(0) as u64,
                    output != 0,
                )
            };
            tab.mark_frame_dirty();
            n
        })
    })
}

/// The held left button dragged on to viewport cell (`x`, `y`), pixel (`px`, `py`): 1 with a
/// selection, 0 without, -1 when no press is under way.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_mouseDrag<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
    px: jfloat,
    py: jfloat,
    rectangle: jboolean,
) -> jint {
    guarded!("VtNative.mouseDrag", -1, {
        tab(handle).map_or(-1, |tab| {
            let term = tab.term();
            let n = unsafe {
                appine_vt_mouse_drag(
                    term.0,
                    cell(x),
                    cell(y),
                    px.into(),
                    py.into(),
                    rectangle != 0,
                )
            };
            tab.mark_frame_dirty();
            n
        })
    })
}

/// The left button released at viewport cell (`x`, `y`) (out of the grid: moved away): the click
/// count, negated after a drag, 0 without a press.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_mouseRelease<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) -> jint {
    guarded!("VtNative.mouseRelease", 0, {
        tab(handle).map_or(0, |tab| {
            let term = tab.term();
            let n = unsafe { appine_vt_mouse_release(term.0, x, y) };
            tab.mark_frame_dirty();
            n
        })
    })
}

/// A right-click at viewport cell (`x`, `y`): keeps a selection holding it, else selects the word
/// there; true when there is a selection afterwards.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectContext<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) -> jboolean {
    guarded!("VtNative.selectContext", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_context(term.0, cell(x), cell(y)) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Starts dragging the handle of the selection's last cell (`end`) or first cell: the other
/// end becomes the anchor. False when there is no selection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectGrab<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    end: jboolean,
) -> jboolean {
    guarded!("VtNative.selectGrab", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_grab(term.0, end != 0) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Extends the selection from its anchor to viewport cell (`x`, `y`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectTo<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) -> jboolean {
    guarded!("VtNative.selectTo", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_to(term.0, cell(x), cell(y)) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Moves the selection's end by `adjustment` (libghostty-vt's `GhosttySelectionAdjust`) and
/// scrolls the viewport to show it; false without a selection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectAdjust<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    adjustment: jint,
) -> jboolean {
    guarded!("VtNative.selectAdjust", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_adjust(term.0, adjustment) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// A viewport coordinate from Kotlin, clamped to the grid's range (vt.c clamps to the grid).
fn cell(v: jint) -> u16 {
    v.clamp(0, 0xffff) as u16
}

/// Makes the selection a rectangle (`on`) with its ends at opposite corners, or linear again;
/// false when there is no selection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectRectangle<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    on: jboolean,
) -> jboolean {
    guarded!("VtNative.selectRectangle", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_rectangle(term.0, on != 0) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Selects everything, scrollback included.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectAll<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jboolean {
    guarded!("VtNative.selectAll", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_all(term.0) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Whether viewport cell (`x`, `y`) is in a command's output, as the shell's prompt marks
/// (OSC 133) delimit it; if so, [`selectOutput`] selects that output.
///
/// [`selectOutput`]: Java_io_github_mthli_appine_VtNative_selectOutput
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_outputAt<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) -> jboolean {
    guarded!("VtNative.outputAt", 0, {
        tab(handle)
            .is_some_and(|tab| unsafe { appine_vt_output_at(tab.term().0, cell(x), cell(y)) })
            as jboolean
    })
}

/// Selects the whole output the last [`outputAt`] found and anchors drags to it; false when it is
/// gone.
///
/// [`outputAt`]: Java_io_github_mthli_appine_VtNative_outputAt
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectOutput<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jboolean {
    guarded!("VtNative.selectOutput", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_select_output(term.0) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// Clears the selection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_selectClear<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("VtNative.selectClear", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_select_clear(term.0) };
            tab.mark_frame_dirty();
        }
    })
}

/// The selection as plain text (soft wraps joined, trailing blanks trimmed); null when there is
/// no selection or it is empty.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_copy<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jstring {
    guarded!("VtNative.copy", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let term = tab.term();
        let mut len = 0;
        let p = unsafe { appine_vt_copy(term.0, &mut len) };
        term.text(&mut env, p, len)
    })
}

/// The link at viewport cell (`x`, `y`): its OSC 8 URI, else an http or https URL in the text
/// there; null when there is none.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_link<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) -> jstring {
    guarded!("VtNative.link", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let term = tab.term();
        let mut len = 0;
        let p = unsafe { appine_vt_link(term.0, cell(x), cell(y), &mut len) };
        term.text(&mut env, p, len)
    })
}

/// A tap on viewport cell (`x`, `y`) at the shell's prompt: the bytes that move the shell's cursor
/// there (arrow keys, or a mouse press for a shell that places it itself), empty when it need not
/// move; null when the tap is no prompt's (the prompt declared no way to move the cursor, the
/// cursor is not at the prompt, the cell is above it) or the tab is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_promptClick<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) -> jbyteArray {
    guarded!("VtNative.promptClick", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let bytes = {
            let mut term = tab.term();
            if !unsafe { appine_vt_prompt_click(term.0, cell(x), cell(y)) } {
                return std::ptr::null_mut();
            }
            term.take_replies()
        };
        bytes_array(&mut env, &bytes)
    })
}

/// Searches the screen and its scrollback for `needle` (ASCII letters in either case), restarting
/// when it changed; empty finds nothing. The frames that follow find the matches and carry their
/// count and marks. False when the search cannot be made.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_search<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    needle: JString<'l>,
) -> jboolean {
    guarded!("VtNative.search", 0, {
        let (Some(tab), Some(needle)) = (tab(handle), string(&mut env, &needle)) else {
            return 0;
        };
        let term = tab.term();
        let ok = unsafe { appine_vt_search(term.0, needle.as_ptr(), needle.len()) };
        tab.mark_frame_dirty();
        ok as jboolean
    })
}

/// Selects the next match towards older output (`older`) or newer, going round, and scrolls the
/// viewport to it when needed; false when there is none.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_searchSelect<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    older: jboolean,
) -> jboolean {
    guarded!("VtNative.searchSelect", 0, {
        tab(handle).is_some_and(|tab| {
            let term = tab.term();
            let ok = unsafe { appine_vt_search_select(term.0, older != 0) };
            tab.mark_frame_dirty();
            ok
        }) as jboolean
    })
}

/// The scroll bar rows the search's matches start on, for marks along it: the selected match's
/// first (-1 for none), then each row a match starts on once, newest first (none without a
/// search); null without the tab.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_searchRows<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jintArray {
    guarded!("VtNative.searchRows", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let term = tab.term();
        let mut len = 0usize;
        let mut selected = -1i64;
        let p = unsafe { appine_vt_search_rows(term.0, &mut len, &mut selected) };
        let mut rows = Vec::with_capacity(len + 1);
        rows.push(i32::try_from(selected).unwrap_or(-1));
        if !p.is_null() {
            // SAFETY: vt.c keeps len rows at p until its next call, which needs the lock held here
            let found = unsafe { std::slice::from_raw_parts(p, len) };
            rows.extend(found.iter().map(|&r| i32::try_from(r).unwrap_or(i32::MAX)));
        }
        drop(term);
        let Ok(size) = i32::try_from(rows.len()) else {
            return std::ptr::null_mut();
        };
        let Ok(array) = env.new_int_array(size) else {
            return std::ptr::null_mut();
        };
        if env.set_int_array_region(&array, 0, &rows).is_err() {
            return std::ptr::null_mut();
        }
        array.into_raw()
    })
}

/// Ends the search; the next frame takes its marks away.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_searchEnd<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("VtNative.searchEnd", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_search_end(term.0) };
            tab.mark_frame_dirty();
        }
    })
}

/// Clears the screen and the scrollback as Ghostty's clear_screen does: 1 when it cleared at the
/// shell's prompt (the caller sends the shell a form feed to draw it again), 0 when it cleared
/// elsewhere, -1 on the alternate screen or without the tab, where nothing changes.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_clear<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jint {
    guarded!("VtNative.clear", -1, {
        tab(handle).map_or(-1, |tab| {
            let term = tab.term();
            let r = unsafe { appine_vt_clear(term.0) };
            tab.mark_frame_dirty();
            r
        })
    })
}

/// Returns the new clipboard generation, positive at a shell prompt, negative otherwise.
/// Zero means the tab is gone.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_reset<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jlong {
    guarded!("VtNative.reset", 0, {
        let Some(tab) = tab(handle) else { return 0 };
        let mut term = tab.term();
        term.1 = None;
        tab.title_reset_epoch.fetch_add(1, Ordering::Release);
        let mut generation = 0;
        let prompt = unsafe { appine_vt_reset(term.0, &mut generation) };
        tab.mark_frame_dirty();
        let generation = clipboard_generation(generation).max(1);
        if prompt { generation } else { -generation }
    })
}

/// Shows a yellow line of app notice above the cursor's line; false on the alternate screen.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_message<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    text: JString<'l>,
) -> jboolean {
    guarded!("VtNative.message", 0, {
        let (Some(tab), Some(text)) = (tab(handle), string(&mut env, &text)) else {
            return 0;
        };
        let term = tab.term();
        let ok = unsafe { appine_vt_message(term.0, text.as_ptr(), text.len()) };
        if ok {
            tab.mark_frame_dirty();
        }
        ok as jboolean
    })
}

/// The primary screen's text with its scrollback (soft wraps joined, trailing blanks trimmed);
/// null on the alternate screen, when nothing changed the screen since the last transcript (whose
/// text the caller keeps), or on failure.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_transcript<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jstring {
    guarded!("VtNative.transcript", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let term = tab.term();
        let mut len = 0;
        let p = unsafe { appine_vt_transcript(term.0, &mut len) };
        term.text(&mut env, p, len)
    })
}

/// A snapshot of the whole terminal for saving the tab, which [`restore`] brings back; null when
/// nothing changed since the last one (whose bytes the caller keeps) or the tab is gone, empty
/// when none can be taken of the terminal as it is (vt.c's `appine_vt_snapshot`).
///
/// [`restore`]: Java_io_github_mthli_appine_VtNative_restore
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_snapshot<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jbyteArray {
    guarded!("VtNative.snapshot", std::ptr::null_mut(), {
        let Some(tab) = tab(handle) else {
            return std::ptr::null_mut();
        };
        let mut data = std::ptr::null_mut();
        let mut len = 0;
        let mut seq = 0;
        let taken = unsafe { appine_vt_snapshot(tab.term().0, &mut data, &mut len, &mut seq) };
        match taken {
            0 => std::ptr::null_mut(),
            1 => {
                // SAFETY: vt.c returned len bytes at data, ours until freed below
                let array = bytes_array(&mut env, unsafe { std::slice::from_raw_parts(data, len) });
                unsafe { appine_vt_free_snapshot(data, len) };
                if !array.is_null() {
                    unsafe { appine_vt_snapshot_committed(tab.term().0, seq) };
                }
                array
            }
            _ => bytes_array(&mut env, &[]),
        }
    })
}

/// The version saved snapshots are recorded with: libghostty-vt's. A snapshot from another version
/// is not decoded: the snapshot format is versioned apart from the library and is not covered by
/// its ABI promise.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_version<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
) -> jstring {
    guarded!("VtNative.version", std::ptr::null_mut(), {
        let mut len = 0;
        let p = unsafe { appine_vt_version(&mut len) };
        let lib = if p.is_null() {
            String::new()
        } else {
            // SAFETY: vt.c returns len bytes of libghostty-vt's static version string
            String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, len) }).into_owned()
        };
        env.new_string(lib)
            .map_or(std::ptr::null_mut(), JString::into_raw)
    })
}

/// Whether console output arrived on `handle` within the last `within_ms` milliseconds (lock-free,
/// without touching `Tab.term` or the kernel BKL); false for a missing handle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_recentlyActive<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    within_ms: jlong,
) -> jboolean {
    guarded!("VtNative.recentlyActive", 0, {
        let within = u64::try_from(within_ms).unwrap_or(0);
        tab(handle).is_some_and(|tab| tab.recently_active(within)) as jboolean
    })
}

/// Compresses the cold scrollback of every tab at once, idle or not (the app trimming its memory),
/// skipping `exclude` when nonzero so foreground memory pressure does not freeze an active visible
/// tab (whose cold pages stay covered by incremental `vt-compress`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_compressAll<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    exclude: jlong,
) {
    guarded!("VtNative.compressAll", (), {
        let tabs: Vec<Arc<Tab>> = TABS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|tab| exclude == 0 || tab.id != exclude)
            .cloned()
            .collect();
        for tab in tabs {
            // Not through term(): the pass leaves nothing to schedule
            let term = tab.term.lock().unwrap_or_else(PoisonError::into_inner);
            unsafe { appine_vt_compress_all(term.0) };
        }
    })
}

/// Cuts a tab's Kitty images down to a few MiB per screen, the oldest going first (the app trimming
/// its memory under pressure, for a tab not shown).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_dropImages<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("VtNative.dropImages", (), {
        if let Some(tab) = tab(handle) {
            let term = tab.term();
            unsafe { appine_vt_drop_images(term.0) };
            tab.mark_frame_dirty();
        }
    })
}

/// Forgets a tab; its terminal is freed once a running pump has returned too.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_VtNative_destroy<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("VtNative.destroy", (), {
        let removed = TABS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&handle);
        drop(removed);
    })
}

fn tab(handle: jlong) -> Option<Arc<Tab>> {
    TABS.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&handle)
        .cloned()
}

/// Tabs with a compression pass scheduled, by handle.
static COMPRESS: Mutex<BTreeMap<jlong, Due>> = Mutex::new(BTreeMap::new());
static COMPRESS_WAKE: Condvar = Condvar::new();
static COMPRESSOR: Mutex<bool> = Mutex::new(false);

/// A scheduled compression pass: when [`compressor`] looks at it next, and when it was scheduled.
#[derive(Clone, Copy)]
struct Due {
    at: Instant,
    since: Instant,
}

/// Schedules tab `id`'s compression pass an idle interval from now; starts the `vt-compress`
/// thread on demand and retries if a previous spawn failed. vt.c has marked the pass scheduled, so
/// this comes once per pass.
fn compress_later(id: jlong) {
    {
        let mut started = COMPRESSOR.lock().unwrap_or_else(PoisonError::into_inner);
        if !*started {
            match thread::Builder::new()
                .name("vt-compress".into())
                .spawn(compressor)
            {
                Ok(_) => *started = true,
                Err(e) => eprintln!("appine: cannot start the scrollback compressor: {e}"),
            }
        }
    }
    let now = Instant::now();
    let due = Due {
        at: now + COMPRESS_IDLE,
        since: now,
    };
    COMPRESS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, due);
    COMPRESS_WAKE.notify_one();
}

/// The `vt-compress` thread (vt.c's "Scrollback compression"): takes the scheduled tab due first
/// and runs one step of its pass, which waits for the terminal to stay unchanged for
/// [`COMPRESS_IDLE`] (for at most [`COMPRESS_MAX_WAIT`]) and then compresses in bounded steps
/// [`COMPRESS_STEP_GAP`] apart, releasing the tab's lock between them. The schedule's lock is not
/// held during a step, so scheduling, which happens under a tab's lock, never waits for one.
fn compressor() {
    let mut due = COMPRESS.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let Some((id, next)) = due
            .iter()
            .min_by_key(|&(_, next)| next.at)
            .map(|(&id, &next)| (id, next))
        else {
            due = COMPRESS_WAKE
                .wait(due)
                .unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if next.at > now {
            due = COMPRESS_WAKE
                .wait_timeout(due, next.at - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            continue;
        }
        due.remove(&id);
        drop(due);
        let may_wait = now - next.since < COMPRESS_MAX_WAIT;
        // A tab closed meanwhile is dropped from the schedule
        let again = tab(id).and_then(|tab| tab.compress_step(may_wait));
        due = COMPRESS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(delay) = again {
            let at = Instant::now() + delay;
            due.insert(id, Due { at, ..next });
        }
    }
}
