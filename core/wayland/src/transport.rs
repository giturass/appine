//! Non-blocking BKL-safe transport queue implementing [`DisplayConnection`].
//!
//! All [`DisplayConnection`] methods may be called while the kernel holds the BKL, so they acquire
//! only the short leaf mutex inside [`ClientTransport`] and [`WorkerWake`]—never the compositor
//! state lock and never invoking [`DisplaySink`] callbacks.

use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use appine_kernel::display::{DisplayConnection, HostFd, HostMessage};
use appine_kernel::errno::Errno;

/// Maximum buffered client-to-server bytes before applying `EAGAIN` backpressure.
const C2S_MAX_BYTES: usize = 256 * 1024;
/// Maximum buffered client-to-server fds before applying `EAGAIN` backpressure.
const C2S_MAX_FDS: usize = 128;
/// Maximum buffered server-to-client bytes for a stalled client before resetting its connection.
const S2C_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Maximum buffered server-to-client messages for a stalled client before resetting its connection.
const S2C_MAX_MSGS: usize = 8192;
/// Maximum buffered server-to-client fds for a stalled client before resetting its connection.
const S2C_MAX_FDS: usize = 256;

const POLLIN: i16 = libc::POLLIN;
const POLLOUT: i16 = libc::POLLOUT;
const POLLERR: i16 = libc::POLLERR;
const POLLHUP: i16 = libc::POLLHUP;
const POLLRDNORM: i16 = libc::POLLRDNORM;
const POLLWRNORM: i16 = libc::POLLWRNORM;
const POLLRDHUP: i16 = libc::POLLRDHUP;

pub(crate) fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Condvar wake signal for the `appine-wayland` compositor worker thread.
pub(crate) struct WorkerWake {
    state: Mutex<WorkerWakeState>,
    cvar: Condvar,
}

struct WorkerWakeState {
    pending: bool,
    stopped: bool,
}

impl WorkerWake {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WorkerWakeState {
                pending: false,
                stopped: false,
            }),
            cvar: Condvar::new(),
        })
    }

    pub(crate) fn notify(&self) {
        let mut s = lock_unpoisoned(&self.state);
        s.pending = true;
        self.cvar.notify_one();
    }

    pub(crate) fn stop(&self) {
        let mut s = lock_unpoisoned(&self.state);
        s.stopped = true;
        s.pending = true;
        self.cvar.notify_all();
    }

    /// Waits until notified or stopped. Returns `false` once stopped and drained.
    pub(crate) fn wait(&self) -> bool {
        let mut s = lock_unpoisoned(&self.state);
        while !s.pending && !s.stopped {
            s = self.cvar.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.pending = false;
        !s.stopped
    }
}

struct TransportInner {
    c2s_bytes: VecDeque<u8>,
    c2s_fds: VecDeque<HostFd>,
    s2c_msgs: VecDeque<HostMessage>,
    s2c_unread: usize,
    s2c_fds: usize,
    guest_shut_wr: bool,
    guest_closed: bool,
    server_eof: bool,
    server_reset: bool,
}

/// Per-client stream bridging the kernel's `Link::HostStream` to the Wayland compositor worker.
pub(crate) struct ClientTransport {
    pub(crate) client_id: u64,
    inner: Mutex<TransportInner>,
    wake: OwnedFd,
    in_gen: AtomicU64,
    out_gen: AtomicU64,
    worker_wake: Arc<WorkerWake>,
}

impl TransportInner {
    fn clear_s2c(&mut self) {
        self.s2c_msgs.clear();
        self.s2c_unread = 0;
        self.s2c_fds = 0;
    }
}

impl ClientTransport {
    pub(crate) fn new(client_id: u64, worker_wake: Arc<WorkerWake>) -> Result<Arc<Self>, Errno> {
        let wake = appine_hal::eventfd_nonblock().map_err(Errno)?;
        Ok(Arc::new(Self {
            client_id,
            inner: Mutex::new(TransportInner {
                c2s_bytes: VecDeque::with_capacity(4096),
                c2s_fds: VecDeque::new(),
                s2c_msgs: VecDeque::new(),
                s2c_unread: 0,
                s2c_fds: 0,
                guest_shut_wr: false,
                guest_closed: false,
                server_eof: false,
                server_reset: false,
            }),
            wake,
            in_gen: AtomicU64::new(0),
            out_gen: AtomicU64::new(0),
            worker_wake,
        }))
    }

    fn signal_guest(&self) {
        let _ = appine_hal::write(self.wake.as_raw_fd(), &1u64.to_ne_bytes());
    }

    /// Enqueues a Wayland event message from the compositor to the guest client.
    ///
    /// If a stalled client exceeds the server-to-client byte, message, or fd caps, its outbound
    /// queue is dropped and the connection is reset so a misbehaving reader cannot OOM or exhaust
    /// host file descriptors for healthy clients.
    pub(crate) fn push_event(&self, data: Vec<u8>, fds: Vec<HostFd>) {
        if data.is_empty() && fds.is_empty() {
            return;
        }
        let mut s = lock_unpoisoned(&self.inner);
        if s.guest_closed || s.server_eof {
            return;
        }
        let next_bytes = s.s2c_unread.saturating_add(data.len());
        let next_msgs = s.s2c_msgs.len() + 1;
        let next_fds = s.s2c_fds.saturating_add(fds.len());
        if next_bytes > S2C_MAX_BYTES || next_msgs > S2C_MAX_MSGS || next_fds > S2C_MAX_FDS {
            s.clear_s2c();
            s.server_eof = true;
            s.server_reset = true;
            self.in_gen.fetch_add(1, Ordering::AcqRel);
            self.out_gen.fetch_add(1, Ordering::AcqRel);
            drop(s);
            self.signal_guest();
            self.worker_wake.notify();
            return;
        }
        s.s2c_unread = next_bytes;
        s.s2c_fds = next_fds;
        s.s2c_msgs.push_back(HostMessage { data, fds });
        self.in_gen.fetch_add(1, Ordering::AcqRel);
        drop(s);
        self.signal_guest();
    }

    /// Marks the server end closed (clean EOF after queued error/events are read).
    pub(crate) fn close_from_server(&self, reset: bool) {
        let mut s = lock_unpoisoned(&self.inner);
        s.server_eof = true;
        if reset {
            s.server_reset = true;
        }
        self.in_gen.fetch_add(1, Ordering::AcqRel);
        self.out_gen.fetch_add(1, Ordering::AcqRel);
        drop(s);
        self.signal_guest();
    }

    /// Drains all queued client-to-server bytes and fds into the compositor's per-client inbox.
    /// Returns `true` if the connection is closed or reset from either side (guest closed/shut
    /// down write end, or server closed/reset the connection, e.g. on `s2c` cap overflow).
    pub(crate) fn drain_incoming(
        &self,
        dst_bytes: &mut Vec<u8>,
        dst_fds: &mut VecDeque<HostFd>,
    ) -> bool {
        let mut s = lock_unpoisoned(&self.inner);
        let had_data = !s.c2s_bytes.is_empty() || !s.c2s_fds.is_empty();
        if !s.c2s_bytes.is_empty() {
            let (a, b) = s.c2s_bytes.as_slices();
            dst_bytes.extend_from_slice(a);
            dst_bytes.extend_from_slice(b);
            s.c2s_bytes.clear();
        }
        while let Some(fd) = s.c2s_fds.pop_front() {
            dst_fds.push_back(fd);
        }
        let disconnected = s.guest_closed || s.guest_shut_wr || s.server_eof || s.server_reset;
        if had_data {
            self.out_gen.fetch_add(1, Ordering::AcqRel);
            drop(s);
            self.signal_guest();
        }
        disconnected
    }
}

impl DisplayConnection for ClientTransport {
    fn send(&self, data: &[u8], fds: &mut Vec<HostFd>) -> Result<usize, Errno> {
        let mut s = lock_unpoisoned(&self.inner);
        if s.server_eof || s.server_reset || s.guest_closed {
            return Err(Errno::EPIPE);
        }
        let avail_bytes = C2S_MAX_BYTES.saturating_sub(s.c2s_bytes.len());
        let avail_fds = C2S_MAX_FDS.saturating_sub(s.c2s_fds.len());
        if (!data.is_empty() && avail_bytes == 0) || (!fds.is_empty() && fds.len() > avail_fds) {
            return Err(Errno::EAGAIN);
        }

        let n = data.len().min(avail_bytes);
        s.c2s_bytes.extend(&data[..n]);
        for fd in std::mem::take(fds) {
            s.c2s_fds.push_back(fd);
        }
        drop(s);
        self.worker_wake.notify();
        Ok(n)
    }

    fn recv(&self, max_bytes: usize, max_fds: usize) -> Result<HostMessage, Errno> {
        let mut s = lock_unpoisoned(&self.inner);
        if s.s2c_msgs.is_empty() {
            if s.server_reset {
                s.server_reset = false;
                return Err(Errno::ECONNRESET);
            }
            if s.server_eof {
                return Ok(HostMessage::default());
            }
            return Err(Errno::EAGAIN);
        }

        if max_bytes == 0 && max_fds == 0 {
            return Ok(HostMessage::default());
        }

        let mut out_data = Vec::new();
        let mut out_fds = Vec::new();

        while let Some(front) = s.s2c_msgs.front_mut() {
            let rem_bytes = max_bytes.saturating_sub(out_data.len());
            let has_fds = !front.fds.is_empty();

            // Keep ancillary fds aligned with their originating message, stopping before an fd-
            // carrying message if we already coalesced earlier bytes or cannot consume any of its
            // payload bytes.
            if has_fds && !out_data.is_empty() {
                break;
            }
            if rem_bytes == 0 && (!front.data.is_empty() || !has_fds || !out_data.is_empty()) {
                break;
            }

            let take_bytes = front.data.len().min(rem_bytes);
            if take_bytes > 0 {
                out_data.extend(front.data.drain(..take_bytes));
            }
            let mut consumed_fds = 0usize;
            if has_fds {
                consumed_fds = front.fds.len();
                let take_fds = consumed_fds.min(max_fds.saturating_sub(out_fds.len()));
                out_fds.extend(front.fds.drain(..take_fds));
                // Drop any excess fds that did not fit into the receiver's control buffer
                // (mirrors Linux AF_UNIX MSG_CTRUNC behavior).
                front.fds.clear();
            }

            let empty_front = front.data.is_empty() && front.fds.is_empty();
            s.s2c_unread = s.s2c_unread.saturating_sub(take_bytes);
            s.s2c_fds = s.s2c_fds.saturating_sub(consumed_fds);
            if empty_front {
                s.s2c_msgs.pop_front();
            }
            if has_fds || out_data.len() >= max_bytes {
                break;
            }
        }

        Ok(HostMessage {
            data: out_data,
            fds: out_fds,
        })
    }

    fn unread(&self) -> usize {
        lock_unpoisoned(&self.inner).s2c_unread
    }

    fn readiness(&self) -> i16 {
        let s = lock_unpoisoned(&self.inner);
        let mut ev = 0i16;
        if !s.s2c_msgs.is_empty() {
            ev |= POLLIN | POLLRDNORM;
        }
        if s.server_eof {
            ev |= POLLIN | POLLRDNORM | POLLRDHUP | POLLHUP;
        } else if s.c2s_bytes.len() < C2S_MAX_BYTES && s.c2s_fds.len() < C2S_MAX_FDS {
            ev |= POLLOUT | POLLWRNORM;
        }
        if s.server_reset {
            ev |= POLLERR;
        }
        ev
    }

    fn wake_raw_fd(&self) -> Option<i32> {
        Some(self.wake.as_raw_fd())
    }

    fn drain_wake(&self) -> bool {
        let mut buf = [0u8; 8];
        match appine_hal::read(self.wake.as_raw_fd(), &mut buf) {
            Ok(8) => u64::from_ne_bytes(buf) != 0,
            _ => false,
        }
    }

    fn wake_gen(&self) -> [u64; 2] {
        [
            self.in_gen.load(Ordering::Acquire),
            self.out_gen.load(Ordering::Acquire),
        ]
    }

    fn shutdown_dir(&self, _read: bool, write: bool) {
        if write {
            let mut s = lock_unpoisoned(&self.inner);
            s.guest_shut_wr = true;
            drop(s);
            self.worker_wake.notify();
        }
    }

    fn close(&self) {
        let mut s = lock_unpoisoned(&self.inner);
        s.guest_closed = true;
        s.clear_s2c();
        drop(s);
        self.worker_wake.notify();
    }
}
