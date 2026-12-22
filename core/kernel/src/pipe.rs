//! In-process pipes (the kernel/pipe map): pipe2's anonymous pipes and the store's named pipes
//! (FIFOs; all opens of one inode share one pipe object).
//!
//! The buffer size defaults to 64 KiB as on Linux and can be changed with `F_SETPIPE_SZ`; writes
//! of at most `PIPE_BUF` are atomic.
//! The read and write ends each count their open files: after the last write end closes, the read
//! end reads EOF; after the last read end closes, writes fail and raise SIGPIPE. Blocking and
//! waking go through the common wait mechanism of [`crate::kernel`].

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak as SyncWeak};
use std::time::Duration;

use crate::cell::RefCell;
use crate::kernel::{FastPipeGate, bkl_holder, request_wake_object};
use crate::mm::Mm;
use crate::uaccess::UserSlice;
use crate::vfs::store::Ino;
use appine_engine::{PAGE_SIZE, prot};

/// The default capacity of a pipe.
pub const PIPE_CAPACITY: usize = 64 * 1024;
/// The default of `/proc/sys/fs/pipe-max-size`: the maximum pipe capacity without
/// `CAP_SYS_RESOURCE`.
pub const PIPE_MAX_SIZE: usize = 1024 * 1024;
/// Writes up to this length are never interleaved with other writes.
pub const PIPE_BUF: usize = 4096;

/// Device number anonymous pipes report (pipefs).
pub(crate) const PIPE_DEV: u64 = 0xd;

const POLLIN: i16 = 0x001;
const POLLOUT: i16 = 0x004;
const POLLERR: i16 = 0x008;
const POLLHUP: i16 = 0x010;
const POLLNVAL: i16 = 0x020;
const POLLRDNORM: i16 = 0x040;
const POLLWRNORM: i16 = 0x100;

/// Bit in [`FastPipe::poll_state`] indicating BKL readiness is required (FIFO, external source,
/// or dropped pipe).
const FAST_PIPE_DYNAMIC: u32 = 1 << 31;

struct ExternalPoll {
    any_readable: bool,
    all_hup: bool,
    pruned: bool,
    wait: Vec<(i32, i16, i16)>,
}

/// A vmsplice source page. Its token expires even if a remap reuses the same host address.
#[derive(Clone)]
struct VmSource {
    mm: Weak<RefCell<Mm>>,
    // CoreSlot::start supplies the current offset, including after a partial read or transfer.
    page: u64,
    mapping: appine_engine::PageWatch,
}

impl VmSource {
    fn read(&self, offset: usize, out: &mut [u8]) -> bool {
        let Some(mm) = self.mm.upgrade() else {
            return false;
        };
        let Ok(mm) = mm.try_borrow() else {
            return false;
        };
        let addr = self.page + offset as u64;
        // A missing PTE uses the snapshot without faulting or queuing a FUSE fill on the reader.
        self.mapping.is_current()
            && mm.mmu().translate(addr, prot::READ).is_some()
            && mm.read(UserSlice::new(addr, out.len()), out).is_ok()
    }
}

/// One occupied pipe buffer. Consuming its prefix does not make the page tail longer.
struct CoreSlot {
    start: usize,
    end: usize,
    mergeable: bool,
}

/// A single translated guest page range for direct copy without imposing `&mut [u8]` exclusivity.
pub(crate) struct PipeUserPage<'a> {
    ptr: NonNull<u8>,
    len: usize,
    _marker: PhantomData<&'a ()>,
}

impl PipeUserPage<'_> {
    pub(crate) fn fits(addr: u64, len: usize) -> bool {
        (1..=PIPE_BUF).contains(&len)
            && addr.checked_add(len as u64).is_some()
            && (addr % PAGE_SIZE) as usize + len <= PAGE_SIZE as usize
    }

    /// SAFETY: the caller must hold a valid translation of the entire range, with the
    /// appropriate permissions, for the lifetime of the result (BKL or in_guest).
    pub(crate) unsafe fn translated<'a>(host: NonNull<u8>, len: usize) -> PipeUserPage<'a> {
        PipeUserPage {
            ptr: host,
            len,
            _marker: PhantomData,
        }
    }
}

/// Power-of-two ring buffer for pipe bytes supporting direct raw-pointer writes from guest memory
/// without creating a shared `&[u8]` reference over live guest pages.
pub struct PipeBytes {
    buf: Vec<MaybeUninit<u8>>,
    head: usize,
    len: usize,
}

impl PipeBytes {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            head: 0,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slices(&self) -> (&[u8], &[u8]) {
        self.prefix_slices(self.len)
    }

    #[inline]
    fn prefix_slices(&self, limit: usize) -> (&[u8], &[u8]) {
        let len = self.len.min(limit);
        if len == 0 {
            return (&[], &[]);
        }
        let cap = self.buf.len();
        let first_len = len.min(cap - self.head);
        let second_len = len - first_len;
        // SAFETY: `self.len` bytes starting at `self.head` (wrapping mod `cap`) are initialized.
        unsafe {
            let base = self.buf.as_ptr().cast::<u8>();
            (
                std::slice::from_raw_parts(base.add(self.head), first_len),
                std::slice::from_raw_parts(base, second_len),
            )
        }
    }

    fn reserve(&mut self, additional: usize) {
        let need = self
            .len
            .checked_add(additional)
            .expect("pipe buffer overflow");
        if need <= self.buf.len() {
            return;
        }
        let new_cap = need.max(64).next_power_of_two();
        let mut next: Vec<MaybeUninit<u8>> = Vec::with_capacity(new_cap);
        let (a, b) = self.as_slices();
        // SAFETY: `next` has capacity `new_cap >= a.len() + b.len()`, and MaybeUninit<u8>
        // requires no initialization for the remaining tail slots.
        unsafe {
            let dst = next.as_mut_ptr().cast::<u8>();
            if !a.is_empty() {
                std::ptr::copy_nonoverlapping(a.as_ptr(), dst, a.len());
            }
            if !b.is_empty() {
                std::ptr::copy_nonoverlapping(b.as_ptr(), dst.add(a.len()), b.len());
            }
            next.set_len(new_cap);
        }
        self.buf = next;
        self.head = 0;
    }

    /// SAFETY: `src` must be valid for reading `n` bytes and must not overlap `self.buf`.
    unsafe fn extend_from_raw(&mut self, src: *const u8, n: usize) {
        if n == 0 {
            return;
        }
        self.reserve(n);
        let cap = self.buf.len();
        let tail = (self.head + self.len) & (cap - 1);
        let first = n.min(cap - tail);
        // SAFETY: `tail + first <= cap` and `n - first <= head` because `self.len + n <= cap`.
        unsafe {
            let dst = self.buf.as_mut_ptr().cast::<u8>();
            std::ptr::copy_nonoverlapping(src, dst.add(tail), first);
            if n > first {
                std::ptr::copy_nonoverlapping(src.add(first), dst, n - first);
            }
        }
        self.len += n;
    }

    fn extend_slice(&mut self, data: &[u8]) {
        // SAFETY: `data` is a valid non-overlapping byte slice.
        unsafe { self.extend_from_raw(data.as_ptr(), data.len()) };
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    fn drain_front(&mut self, n: usize) {
        assert!(n <= self.len);
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        } else {
            self.head = (self.head + n) & (self.buf.len() - 1);
        }
    }

    fn copy_range_into(&self, start: usize, len: usize, dst: &mut PipeBytes) {
        assert!(start.checked_add(len).is_some_and(|end| end <= self.len));
        if len == 0 {
            return;
        }
        let (a, b) = self.as_slices();
        if start < a.len() {
            let first = len.min(a.len() - start);
            dst.extend_slice(&a[start..start + first]);
            if len > first {
                dst.extend_slice(&b[..len - first]);
            }
        } else {
            let off = start - a.len();
            dst.extend_slice(&b[off..off + len]);
        }
    }
}

pub struct Pipe {
    core: Arc<FastPipe>,
    /// Aligned with the occupied slots only while at least one slot has a live source.
    vm_sources: VecDeque<Option<VmSource>>,
    /// Non-blocking host pipe read ends feeding this guest pipe (e.g. host-to-guest Wayland
    /// clipboard paste via `SCM_RIGHTS`). BKL-only; presence sets `PipeCore::has_external_source`
    /// so the BKL-free fast path falls back safely.
    external_sources: Vec<OwnedFd>,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // Release the buffers under the BKL even if a fast caller still owns the core.
        self.buf = PipeBytes::new();
        self.slots = VecDeque::new();
        self.external_sources.clear();
        self.has_external_source = false;
        self.core
            .poll_state
            .store(FAST_PIPE_DYNAMIC, Ordering::Release);
    }
}

pub(crate) struct FastPipe {
    kernel_id: usize,
    lock: Mutex<()>,
    /// Lock-free readiness snapshot for BKL-free `ppoll`: low 16 bits hold read-end events,
    /// bits 16..30 hold write-end events, and [`FAST_PIPE_DYNAMIC`] forces BKL fallback.
    poll_state: AtomicU32,
    inner: UnsafeCell<PipeCore>,
}

// SAFETY: BKL accesses go through RefCell<Pipe>. The owning kernel's gate excludes
// them for the entire fast operation, and the pipe mutex serializes fast entrants.
// PipeCore contains only Send data. All Rc/Weak vmsplice metadata stays in Pipe.
unsafe impl Sync for FastPipe {}

impl FastPipe {
    fn with_core<T>(
        &self,
        gate: &FastPipeGate<'_>,
        f: impl FnOnce(&mut PipeCore) -> Option<T>,
    ) -> Option<T> {
        if self.kernel_id != gate.kernel_id() {
            return None;
        }
        // Never block while holding FastPipeGate (which would delay BKL acquisition).
        let _lock = self.lock.try_lock().ok()?;
        // SAFETY: the matching gate excludes the BKL, and _lock excludes other fast callers.
        let core = unsafe { &mut *self.inner.get() };
        if core.fifo.is_some() || core.splicing || core.vm_slots != 0 || core.has_external_source {
            return None;
        }
        f(core)
    }

    /// Lock-free poll readiness for an anonymous pipe without taking the BKL or `FastPipeGate`.
    /// Returns `None` when BKL readiness is required (FIFO, external source, or dropped pipe).
    pub(crate) fn fast_readiness(&self, read: bool, write: bool) -> Option<i16> {
        let state = self.poll_state.load(Ordering::Acquire);
        if state & FAST_PIPE_DYNAMIC != 0 {
            return None;
        }
        let mut ev = 0i16;
        if read {
            ev |= state as u16 as i16;
        }
        if write {
            ev |= ((state >> 16) & 0x7fff) as u16 as i16;
        }
        Some(ev)
    }

    pub(crate) fn try_fast_read(
        &self,
        gate: &FastPipeGate<'_>,
        dst: PipeUserPage<'_>,
    ) -> Option<usize> {
        self.with_core(gate, |core| {
            if core.readers == 0 || core.buf.is_empty() {
                return None;
            }
            let n = core.copy_to_page(dst);
            core.consume_core(n, false);
            core.fast_atime_ns = Some(crate::tty::wall_ns());
            self.poll_state
                .store(core.compute_poll_state(), Ordering::Release);
            Some(n)
        })
    }

    pub(crate) fn try_fast_write(
        &self,
        gate: &FastPipeGate<'_>,
        src: PipeUserPage<'_>,
    ) -> Option<usize> {
        self.with_core(gate, |core| {
            if core.writers == 0 {
                return None;
            }
            let n = core.write_page(src)?;
            core.writes += 1;
            core.fast_mtime_ns = Some(crate::tty::wall_ns());
            self.poll_state
                .store(core.compute_poll_state(), Ordering::Release);
            Some(n)
        })
    }
}

impl Deref for Pipe {
    type Target = PipeCore;

    fn deref(&self) -> &PipeCore {
        // SAFETY: the BKL excludes fast accesses and RefCell excludes BKL writers.
        unsafe { &*self.core.inner.get() }
    }
}

impl DerefMut for Pipe {
    fn deref_mut(&mut self) -> &mut PipeCore {
        // SAFETY: the BKL excludes fast accesses and the Pipe is exclusively borrowed.
        unsafe { &mut *self.core.inner.get() }
    }
}

pub struct PipeCore {
    buf: PipeBytes,
    slots: VecDeque<CoreSlot>,
    vm_slots: usize,
    /// Slots claimed by a splice reading its input without the BKL.
    pub reserved: usize,
    /// Capacity in bytes, a multiple of the guest page size.
    pub capacity: usize,
    /// Number of open read ends.
    pub readers: usize,
    /// Number of open write ends.
    pub writers: usize,
    /// The inode number fstat reports.
    pub ino: u64,
    /// A named pipe's inode in the store; None for anonymous pipes.
    pub fifo: Option<Ino>,
    /// How many times the read and write ends have been opened: opening a FIFO waits for the other
    /// end, and these show that the other end has come (even if it has closed again).
    pub reader_opens: u64,
    pub writer_opens: u64,
    /// Number of writes of data: as on Linux, every write makes the read end's `EPOLLET` fire
    /// again.
    pub writes: u64,
    /// Write-side wakeups observed by edge-triggered pollers.
    pub room: u64,
    /// A splice is writing out data it takes from the pipe only once written: every other
    /// consumer waits until it is done, as Linux's hold the pipe's lock across the write, so the
    /// bytes it then removes are still the ones it wrote.
    pub splicing: bool,
    /// Sampled at fast I/O completion. A later BKL read or write supersedes its own
    /// pending time. Attribute access flushes both to the anonymous inode.
    fast_atime_ns: Option<i64>,
    fast_mtime_ns: Option<i64>,
    /// True while [`Pipe::external_sources`] is non-empty; disables the BKL-free fast path.
    has_external_source: bool,
}

impl Pipe {
    fn new(ino: u64, fifo: Option<Ino>, capacity: usize) -> Rc<RefCell<Pipe>> {
        let core = PipeCore {
            vm_slots: 0,
            buf: PipeBytes::new(),
            capacity,
            readers: 0,
            writers: 0,
            ino,
            fifo,
            reader_opens: 0,
            writer_opens: 0,
            slots: VecDeque::new(),
            reserved: 0,
            writes: 0,
            room: 0,
            splicing: false,
            fast_atime_ns: None,
            fast_mtime_ns: None,
            has_external_source: false,
        };
        let poll_state = core.compute_poll_state();
        Rc::new(RefCell::new(Pipe {
            vm_sources: VecDeque::new(),
            external_sources: Vec::new(),
            core: Arc::new(FastPipe {
                kernel_id: bkl_holder(),
                lock: Mutex::new(()),
                poll_state: AtomicU32::new(poll_state),
                inner: UnsafeCell::new(core),
            }),
        }))
    }

    pub(crate) fn sync_poll_state(&self) {
        self.core
            .poll_state
            .store(self.compute_poll_state(), Ordering::Release);
    }

    #[cfg(debug_assertions)]
    pub(crate) fn fast_readiness(&self, read: bool, write: bool) -> Option<i16> {
        self.core.fast_readiness(read, write)
    }

    pub(crate) fn set_capacity(&mut self, size: usize) {
        self.capacity = size;
        self.sync_poll_state();
    }

    /// Attaches a non-blocking host pipe read end as an external write source for this pipe.
    ///
    /// Disables the BKL-free fast path on this pipe until all external sources reach EOF.
    pub fn attach_external_source(&mut self, fd: OwnedFd) {
        self.external_sources.push(fd);
        self.has_external_source = true;
        self.writer_opens += 1;
        self.sync_poll_state();
    }

    /// Whether any host external source is currently attached to this pipe.
    pub fn has_external_sources(&self) -> bool {
        !self.external_sources.is_empty()
    }

    /// Raw fds of all currently attached host external sources (for `FIONREAD` / diagnostics).
    pub fn external_source_raw_fds(&self) -> Vec<i32> {
        self.external_sources
            .iter()
            .map(AsRawFd::as_raw_fd)
            .collect()
    }

    /// Probes attached host external sources without blocking and prunes any that are at pure EOF
    /// (`POLLHUP` with no unread bytes). Returns `(any_readable, all_hup)`.
    pub fn probe_external(&mut self) -> (bool, bool) {
        if self.external_sources.is_empty() {
            return (false, true);
        }
        let Some(poll) = self.poll_external_sources(false) else {
            return (false, false);
        };
        (poll.any_readable, poll.all_hup)
    }

    /// Returns `(pfds, ready_now)` for waiting on attached external sources, pruning any pure-EOF
    /// sources first. When `ready_now` is true (data arrived or the last external source reached
    /// EOF), the caller must re-check without sleeping.
    pub fn external_wait_fds(&mut self) -> (Vec<(i32, i16, i16)>, bool) {
        if self.external_sources.is_empty() {
            return (Vec::new(), false);
        }
        let Some(poll) = self.poll_external_sources(true) else {
            let fallback = self
                .external_sources
                .iter()
                .map(|fd| (fd.as_raw_fd(), POLLIN, 0))
                .collect();
            return (fallback, false);
        };
        let ready_now = poll.any_readable || (poll.pruned && self.external_sources.is_empty());
        (poll.wait, ready_now)
    }

    /// Zero-timeout poll over `external_sources`, pruning any pure-EOF (`POLLHUP` without
    /// `POLLIN`) fds. Returns `None` if host `poll()` failed.
    fn poll_external_sources(&mut self, collect_wait: bool) -> Option<ExternalPoll> {
        let mut pfds: Vec<(i32, i16, i16)> = self
            .external_sources
            .iter()
            .map(|fd| (fd.as_raw_fd(), POLLIN, 0))
            .collect();
        appine_hal::poll(&mut pfds, Some(Duration::ZERO)).ok()?;
        let mut out = ExternalPoll {
            any_readable: false,
            all_hup: true,
            pruned: false,
            wait: Vec::new(),
        };
        let mut i = 0;
        for &(fd, _, revents) in &pfds {
            let readable = revents & POLLIN != 0;
            let hup = revents & (POLLHUP | POLLERR | POLLNVAL) != 0;
            if readable {
                out.any_readable = true;
            }
            if !hup {
                out.all_hup = false;
            }
            if hup && !readable {
                self.external_sources.remove(i);
                out.pruned = true;
            } else {
                if collect_wait && !hup {
                    out.wait.push((fd, POLLIN, 0));
                }
                i += 1;
            }
        }
        self.has_external_source = !self.external_sources.is_empty();
        self.sync_poll_state();
        Some(out)
    }

    /// Drains non-blocking bytes from attached host external sources into the guest pipe buffer
    /// (called only when the guest buffer is empty). Prunes sources that reach EOF (`Ok(0)`).
    pub fn pull_external(&mut self, max_bytes: usize) -> usize {
        const EAGAIN: i32 = 11;
        if self.external_sources.is_empty() {
            return 0;
        }
        let cap = max_bytes
            .min(self.free_slots().saturating_mul(PIPE_BUF))
            .min(64 * 1024);
        if cap == 0 {
            return 0;
        }
        let mut stack_buf = [0u8; PIPE_BUF];
        let mut heap_buf;
        let buf: &mut [u8] = if cap <= PIPE_BUF {
            &mut stack_buf[..cap]
        } else {
            heap_buf = vec![0u8; cap];
            &mut heap_buf
        };
        let mut i = 0;
        while i < self.external_sources.len() {
            let fd = self.external_sources[i].as_raw_fd();
            match appine_hal::read(fd, buf) {
                Ok(0) => {
                    self.external_sources.remove(i);
                    self.has_external_source = !self.external_sources.is_empty();
                    self.sync_poll_state();
                }
                Ok(n) => {
                    self.push_pages(&buf[..n], 0, false);
                    self.writes += 1;
                    return n;
                }
                Err(e) if e == EAGAIN => {
                    i += 1;
                }
                Err(_) => {
                    self.external_sources.remove(i);
                    self.has_external_source = !self.external_sources.is_empty();
                    self.sync_poll_state();
                }
            }
        }
        0
    }

    pub(crate) fn fast_weak(&self) -> SyncWeak<FastPipe> {
        Arc::downgrade(&self.core)
    }

    pub(crate) fn has_vm_sources(&self) -> bool {
        self.vm_slots != 0
    }

    /// The pipe object of named pipe `ino`, with no ends yet.
    pub fn fifo(ino: Ino, capacity: usize) -> Rc<RefCell<Pipe>> {
        Pipe::new(ino, Some(ino), capacity)
    }

    /// Adds new slots split at source page boundaries. Spliced buffers cannot merge with writes.
    pub fn push_pages(&mut self, data: &[u8], offset: usize, mergeable: bool) {
        self.push_slots(data, offset, mergeable, |_| None);
    }

    /// Keeps a live source for each guest page alongside its vmsplice-time snapshot.
    pub fn push_vmsplice(&mut self, data: &[u8], offset: usize, mm: &Rc<RefCell<Mm>>, addr: u64) {
        let source = mm.borrow();
        self.push_slots(data, offset, false, |done| {
            let page = (addr + done as u64) & !(PIPE_BUF as u64 - 1);
            Some(VmSource {
                mm: Rc::downgrade(mm),
                page,
                mapping: source.mmu().watch_readable_page(page)?,
            })
        });
    }

    fn push_slots(
        &mut self,
        data: &[u8],
        mut offset: usize,
        mergeable: bool,
        source: impl Fn(usize) -> Option<VmSource>,
    ) {
        let mut left = data.len();
        while left != 0 {
            let n = left.min(PIPE_BUF - offset);
            self.push_slot(
                CoreSlot {
                    start: offset,
                    end: offset + n,
                    mergeable,
                },
                source(data.len() - left),
            );
            left -= n;
            offset = 0;
        }
        self.buf.extend_slice(data);
        self.sync_poll_state();
    }

    fn push_slot(&mut self, slot: CoreSlot, source: Option<VmSource>) {
        if source.is_some() {
            if self.vm_slots == 0 {
                let existing = self.slots.len();
                self.vm_sources.resize(existing, None);
            }
            self.vm_slots += 1;
        }
        if self.vm_slots != 0 {
            self.vm_sources.push_back(source);
        }
        self.slots.push_back(slot);
    }

    /// Copies the current contents without consuming any slots.
    pub fn copy_out(&self, out: &mut [u8]) -> usize {
        let (first, second) = self.buf.prefix_slices(out.len());
        let total = first.len() + second.len();
        out[..first.len()].copy_from_slice(first);
        out[first.len()..total].copy_from_slice(second);
        let mut pos = 0;
        for (slot, vm) in self.slots.iter().zip(&self.vm_sources) {
            if pos == total {
                break;
            }
            let n = (slot.end - slot.start).min(total - pos);
            if let Some(vm) = vm {
                vm.read(slot.start, &mut out[pos..pos + n]);
            }
            pos += n;
        }
        total
    }

    /// Owned copy for consumers that may release the BKL before committing a read.
    pub fn snapshot(&self, len: usize) -> Vec<u8> {
        let mut data = vec![0; len.min(self.buf.len())];
        self.copy_out(&mut data);
        data
    }

    pub fn write(&mut self, data: &[u8], first: bool) -> usize {
        let n = self.prepare_write(data.len(), first);
        self.buf.extend_slice(&data[..n]);
        self.align_vm_sources();
        self.sync_poll_state();
        n
    }

    pub(crate) fn write_user_page(&mut self, page: PipeUserPage<'_>) -> Option<usize> {
        let n = self.write_page(page)?;
        self.align_vm_sources();
        self.sync_poll_state();
        Some(n)
    }

    fn align_vm_sources(&mut self) {
        if self.vm_slots != 0 {
            let slots = self.slots.len();
            self.vm_sources.resize(slots, None);
        }
    }

    /// Copies up to one destination slot per source slot. Only a whole slot moved by splice
    /// carries its merge flag. The caller consumes the transferred bytes on a move.
    pub fn transfer(&self, dst: &mut Pipe, len: usize, take: bool) -> usize {
        let mut done = 0;
        let mut page = std::cell::LazyCell::new(|| [0; PIPE_BUF]);
        for (i, slot) in self.slots.iter().take(dst.free_slots()).enumerate() {
            if done == len {
                break;
            }
            let n = (slot.end - slot.start).min(len - done);
            let source = self.vm_sources.get(i).and_then(Option::as_ref);
            dst.push_slot(
                CoreSlot {
                    start: slot.start,
                    end: slot.start + n,
                    mergeable: take && slot.mergeable && slot.start + n == slot.end,
                },
                source.cloned(),
            );
            if let Some(vm) = source
                && vm.read(slot.start, &mut page[..n])
            {
                dst.buf.extend_slice(&page[..n]);
            } else {
                self.buf.copy_range_into(done, n, &mut dst.buf);
            }
            done += n;
        }
        if done != 0 {
            dst.sync_poll_state();
        }
        done
    }

    /// Ordinary reads wake writers of a full pipe. A pipe-to-pipe splice also wakes them
    /// whenever it moves a whole slot, even if the pipe was already writable.
    #[cfg(test)]
    pub(crate) fn consume(&mut self, n: usize, splice_move: bool) {
        if self.consume_no_wake(n, splice_move) {
            request_wake_object(crate::kernel::wake::of_value(self));
        }
    }

    pub(crate) fn consume_no_wake(&mut self, n: usize, splice_move: bool) -> bool {
        let wake = self.consume_core(n, splice_move);
        if self.vm_slots != 0 {
            let removed = self.vm_sources.len() - self.slots.len();
            let sources = self.vm_sources.drain(..removed).flatten().count();
            self.vm_slots -= sources;
            if self.vm_slots == 0 {
                self.vm_sources.clear();
            }
        }
        self.sync_poll_state();
        wake
    }
}

impl PipeCore {
    fn compute_poll_state(&self) -> u32 {
        if self.fifo.is_some() || self.has_external_source {
            return FAST_PIPE_DYNAMIC;
        }
        let mut read_ev = 0i16;
        if !self.buf.is_empty() {
            read_ev |= POLLIN | POLLRDNORM;
        }
        if self.writers == 0 {
            read_ev |= POLLHUP;
        }
        let mut write_ev = 0i16;
        if self.writable() {
            write_ev |= POLLOUT | POLLWRNORM;
        }
        if self.readers == 0 {
            write_ev |= POLLERR;
        }
        u32::from(read_ev as u16) | (u32::from(write_ev as u16) << 16)
    }
    /// Buffered snapshots in slot order, used for byte counts and readiness.
    pub fn bytes(&self) -> &PipeBytes {
        &self.buf
    }

    /// Readiness observes published slots. An input read in flight can still be short or fail.
    pub fn writable(&self) -> bool {
        self.slots.len() < self.capacity / PIPE_BUF
    }

    /// Occupied or reserved page buffers, including partially consumed ones.
    pub fn used_slots(&self) -> usize {
        self.slots.len() + self.reserved
    }

    pub fn free_slots(&self) -> usize {
        self.capacity / PIPE_BUF - self.used_slots()
    }

    /// Linux pipe_write merges the initial partial page only if it fits entirely in the tail.
    pub fn merge_len(&self, len: usize) -> usize {
        let tail = len % PIPE_BUF;
        if self
            .slots
            .back()
            .is_some_and(|s| s.mergeable && s.end + tail <= PIPE_BUF)
        {
            tail
        } else {
            0
        }
    }

    /// Publishes the slot boundaries shared by ordinary and fast writes.
    fn prepare_write(&mut self, len: usize, first: bool) -> usize {
        let tail = if first { self.merge_len(len) } else { 0 };
        if tail != 0 {
            self.slots.back_mut().unwrap().end += tail;
        }
        let n = (len - tail).min(self.free_slots() * PIPE_BUF);
        for start in (0..n).step_by(PIPE_BUF) {
            self.slots.push_back(CoreSlot {
                start: 0,
                end: (n - start).min(PIPE_BUF),
                mergeable: true,
            });
        }
        tail + n
    }

    pub(crate) fn clear_fast_io_time(&mut self, write: bool) {
        if write {
            self.fast_mtime_ns = None;
        } else {
            self.fast_atime_ns = None;
        }
    }

    pub(crate) fn take_fast_io_time(&mut self) -> (Option<i64>, Option<i64>) {
        (self.fast_atime_ns.take(), self.fast_mtime_ns.take())
    }

    fn write_page(&mut self, src: PipeUserPage<'_>) -> Option<usize> {
        let len = src.len;
        if !(1..=PIPE_BUF).contains(&len) || self.readers == 0 {
            return None;
        }
        // At most PIPE_BUF bytes either merge in full or need one free slot.
        // When neither fits, prepare_write returns zero without changing the pipe.
        let n = self.prepare_write(len, true);
        if n == 0 {
            return None;
        }
        // SAFETY: PipeUserPage guarantees the readable single-page guest range stays mapped
        // while this copy runs; extend_from_raw copies via raw pointer without constructing &[u8].
        unsafe { self.buf.extend_from_raw(src.ptr.as_ptr(), n) };
        Some(n)
    }

    pub(crate) fn copy_to_page(&self, dst: PipeUserPage<'_>) -> usize {
        let (a, b) = self.buf.prefix_slices(dst.len);
        // SAFETY: PipeUserPage guarantees the writable single-page guest range stays mapped,
        // and raw copy_nonoverlapping avoids creating a &mut [u8] alias to guest memory.
        unsafe {
            std::ptr::copy_nonoverlapping(a.as_ptr(), dst.ptr.as_ptr(), a.len());
            if !b.is_empty() {
                std::ptr::copy_nonoverlapping(b.as_ptr(), dst.ptr.as_ptr().add(a.len()), b.len());
            }
        }
        a.len() + b.len()
    }

    fn consume_core(&mut self, n: usize, splice_move: bool) -> bool {
        let full = self.free_slots() == 0;
        let slots = self.slots.len();
        let writable = self.writable();
        if n == self.buf.len() {
            self.buf.clear();
            self.slots.clear();
        } else {
            self.buf.drain_front(n);
            let mut left = n;
            while left != 0 {
                let first = self.slots.front_mut().unwrap();
                let used = (first.end - first.start).min(left);
                first.start += used;
                left -= used;
                if first.start == first.end {
                    self.slots.pop_front();
                }
            }
        }
        if self.slots.len() == slots {
            return false;
        }
        if !writable || splice_move {
            self.room += 1;
        }
        full || splice_move
    }
}

/// One end of a pipe, held by an open file. A FIFO opened read-write is both a read end and a
/// write end.
pub struct PipeEnd {
    /// The pipe.
    pub pipe: Rc<RefCell<Pipe>>,
    /// Whether this is a read end.
    pub read: bool,
    /// Whether this is a write end.
    pub write: bool,
    /// When a FIFO is opened read-only with `O_NONBLOCK` and there is no write end yet: records
    /// how many times write ends had been opened, and POLLHUP is reported for no write end only
    /// after some write end has opened since (Linux's `f_version` of the read end, `pipe_poll`).
    pub hup_after: Option<u64>,
}

impl PipeEnd {
    /// Creates an anonymous pipe of capacity `capacity` and returns (read end, write end).
    pub fn pair(capacity: usize) -> (PipeEnd, PipeEnd) {
        static NEXT_INO: AtomicU64 = AtomicU64::new(1);
        let pipe = Pipe::new(NEXT_INO.fetch_add(1, Ordering::Relaxed), None, capacity);
        (
            PipeEnd::open(&pipe, true, false),
            PipeEnd::open(&pipe, false, true),
        )
    }

    /// Opens one end of a pipe (a FIFO's open, or a reopen through `/proc/<pid>/fd/<n>`).
    pub fn open(pipe: &Rc<RefCell<Pipe>>, read: bool, write: bool) -> PipeEnd {
        {
            let mut p = pipe.borrow_mut();
            if read {
                p.readers += 1;
                p.reader_opens += 1;
            }
            if write {
                p.writers += 1;
                p.writer_opens += 1;
            }
            p.sync_poll_state();
        }
        // Threads waiting for the other end while opening the FIFO can go on
        request_wake_object(object(pipe));
        PipeEnd {
            pipe: pipe.clone(),
            read,
            write,
            hup_after: None,
        }
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let mut p = self.pipe.borrow_mut();
        if self.read {
            p.readers -= 1;
            if p.readers == 0 && p.fifo.is_none() && !p.external_sources.is_empty() {
                // No guest reader can ever read an anonymous pipe again; close host pipe read ends
                // immediately so any host writer observes EPIPE instead of stalling.
                p.external_sources.clear();
                p.has_external_source = false;
            }
        }
        if self.write {
            p.writers -= 1;
        }
        p.sync_poll_state();
        // Threads waiting at the other end must see EOF or EPIPE
        request_wake_object(object(&self.pipe));
    }
}

/// The object that threads waiting for this pipe register ([`crate::kernel::Cx::wait_object`]).
pub(crate) fn object(pipe: &Rc<RefCell<Pipe>>) -> crate::kernel::wake::Object {
    crate::kernel::wake::of(pipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_vm_slots_remain_aligned_through_partial_reads_and_transfers() {
        let mm = Mm::new().into_shared();
        let base = 0x10000;
        mm.borrow_mut()
            .map_anonymous(base, PIPE_BUF as u64, prot::READ | prot::WRITE)
            .unwrap();
        let src = UserSlice::new(base, 3);
        mm.borrow().write(src, b"old").unwrap();
        let (reader, _writer) = PipeEnd::pair(4 * PIPE_BUF);
        let mut pipe = reader.pipe.borrow_mut();
        pipe.push_pages(b"A", 0, false);
        pipe.push_vmsplice(b"old", 0, &mm, base);
        pipe.push_pages(b"B", 0, false);
        pipe.write(b"C", true);
        assert_eq!((pipe.vm_slots, pipe.vm_sources.len()), (1, 4));

        let (to, _w) = PipeEnd::pair(4 * PIPE_BUF);
        let mut dst = to.pipe.borrow_mut();
        mm.borrow().write(src, b"new").unwrap();
        assert_eq!(pipe.transfer(&mut dst, 6, false), 6);
        assert_eq!(dst.snapshot(6), b"AnewBC");
        for p in [&mut *pipe, &mut *dst] {
            assert!(p.consume_no_wake(2, false));
            assert_eq!((p.vm_slots, p.vm_sources.len(), p.room), (1, 3, 1));
            assert_eq!(p.snapshot(4), b"ewBC");
            assert!(!p.consume_no_wake(2, false));
            assert_eq!((p.vm_slots, p.vm_sources.len()), (0, 0));
            assert_eq!(p.snapshot(2), b"BC");
            assert!(p.consume_no_wake(2, true));
            assert_eq!((p.used_slots(), p.room), (0, 2));
        }
    }

    #[test]
    fn concurrent_fast_writes_preserve_message_boundaries_and_stop_on_close() {
        use crate::kernel::{Kernel, Shared};
        use crate::process::Tier;
        let shared = Shared::new(Kernel::new(Tier::Interpreter));
        let (reader, writer, weak) = {
            let _k = shared.lock();
            let (r, w) = PipeEnd::pair(PIPE_CAPACITY);
            let weak = r.pipe.borrow().fast_weak();
            (r, w, weak)
        };
        let handle = weak.upgrade().unwrap();
        // Contended per-pipe mutex falls back immediately without parking under FastPipeGate.
        {
            let _held = handle.lock.lock().unwrap();
            let gate = shared.try_enter_fast_pipe().unwrap();
            let byte = [0u8; 1];
            let page = unsafe { PipeUserPage::translated(NonNull::from(&byte[0]), 1) };
            assert_eq!(handle.try_fast_write(&gate, page), None);
        }
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for id in 1..=4 {
                let (shared, handle, barrier) = (&shared, &handle, &barrier);
                scope.spawn(move || {
                    let data = [id; 32];
                    barrier.wait();
                    let mut done = 0;
                    while done < 128 {
                        let gate = shared.try_enter_fast_pipe().unwrap();
                        // SAFETY: stack buffer stays live across the call.
                        let page = unsafe {
                            PipeUserPage::translated(NonNull::from(&data[0]), data.len())
                        };
                        if let Some(n) = handle.try_fast_write(&gate, page) {
                            assert_eq!(n, 32);
                            done += 1;
                        } else {
                            drop(gate);
                            std::thread::yield_now();
                        }
                    }
                });
            }
        });
        {
            let _k = shared.lock();
            let pipe = reader.pipe.borrow();
            let data = pipe.snapshot(PIPE_CAPACITY);
            assert_eq!(pipe.writes, 512);
            assert_eq!(data.len(), 512 * 32);
            let mut counts = [0; 4];
            for record in data.chunks_exact(32) {
                assert!(record.iter().all(|v| *v == record[0]));
                counts[(record[0] - 1) as usize] += 1;
            }
            assert_eq!(counts, [128; 4]);
            drop(pipe);
            drop(writer);
        }
        let mut byte = [0u8; 1];
        {
            let gate = shared.try_enter_fast_pipe().unwrap();
            let wpage = unsafe { PipeUserPage::translated(NonNull::from(&byte[0]), 1) };
            let rpage = unsafe { PipeUserPage::translated(NonNull::from(&mut byte[0]), 1) };
            assert_eq!(handle.try_fast_write(&gate, wpage), None);
            assert_eq!(handle.try_fast_read(&gate, rpage), Some(1));
        }
        drop(handle);
        {
            let _k = shared.lock();
            drop(reader);
        }
        // Closing both ends drops the Pipe, frees its heap buffer, and invalidates Weak handles.
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn bkl_waits_for_every_admitted_fast_pipe_caller() {
        use crate::kernel::{Kernel, Shared};
        use crate::process::Tier;
        use std::time::{Duration, Instant};
        let shared = Shared::new(Kernel::new(Tier::Interpreter));
        let first = shared.try_enter_fast_pipe().unwrap();
        let second = shared.try_enter_fast_pipe().unwrap();
        std::thread::scope(|scope| {
            let (entered, check) = std::sync::mpsc::channel();
            let shared = &shared;
            scope.spawn(move || {
                let _k = shared.lock();
                assert!(shared.try_enter_fast_pipe().is_none());
                entered.send(()).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while shared.try_enter_fast_pipe().is_some() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            drop(first);
            assert!(check.try_recv().is_err());
            assert!(shared.try_enter_fast_pipe().is_none());
            drop(second);
            check.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        assert!(shared.try_enter_fast_pipe().is_some());
    }

    #[test]
    fn vmsplice_keeps_the_live_page_across_an_unrelated_unmap() {
        let mm = Mm::new().into_shared();
        let page = PIPE_BUF as u64;
        let base = 0x10000;
        let src = UserSlice::new(base, 3);
        mm.borrow_mut()
            .map_anonymous(base, 2 * page, prot::READ | prot::WRITE)
            .unwrap();
        mm.borrow().write(src, b"old").unwrap();
        let pipe = Pipe::fifo(1, PIPE_CAPACITY);
        let mut pipe = pipe.borrow_mut();
        pipe.push_vmsplice(b"old", 0, &mm, base);
        mm.borrow_mut().munmap(base + page, page).unwrap();
        mm.borrow_mut().sync_except(None);
        mm.borrow().write(src, b"new").unwrap();
        assert_eq!(pipe.snapshot(3), b"new");

        mm.borrow_mut().munmap(base, page).unwrap();
        mm.borrow_mut().sync_except(None);
        mm.borrow_mut()
            .map_anonymous(base, page, prot::READ | prot::WRITE)
            .unwrap();
        mm.borrow().write(src, b"bad").unwrap();
        pipe.push_vmsplice(b"bad", 0, &mm, base);
        assert_eq!(pipe.snapshot(6), b"oldbad");
    }

    #[test]
    fn transfer_preserves_ordinary_slots_and_vmsplice_fallback() {
        let mm = Mm::new().into_shared();
        let base = 0x10000;
        let src = UserSlice::new(base + 2, 3);
        mm.borrow_mut()
            .map_anonymous(base, PIPE_BUF as u64, prot::READ | prot::WRITE)
            .unwrap();
        mm.borrow().write(src, b"old").unwrap();
        let from = Pipe::fifo(1, PIPE_CAPACITY);
        let to = Pipe::fifo(2, PIPE_CAPACITY);
        let (mut from, mut to) = (from.borrow_mut(), to.borrow_mut());
        from.write(b"abc", true);
        from.push_vmsplice(b"old", 2, &mm, src.addr);
        mm.borrow().write(src, b"new").unwrap();
        assert_eq!(from.transfer(&mut to, 5, false), 5);
        assert_eq!(to.snapshot(5), b"abcne");
        assert!(!to.slots[0].mergeable);
        mm.borrow().write(src, b"xyz").unwrap();
        assert_eq!(to.snapshot(5), b"abcxy");
        drop(mm);
        assert_eq!(to.snapshot(5), b"abcne");
        assert_eq!(from.transfer(&mut to, 6, true), 6);
        assert!(to.slots[2].mergeable);
        assert_eq!(to.snapshot(11), b"abcneabcold");
    }

    #[test]
    fn vmsplice_snapshot_survives_a_borrowed_or_dropped_address_space() {
        let mm = Mm::new().into_shared();
        let base = 0x10000;
        let addr = base + PIPE_BUF as u64 - 1;
        mm.borrow_mut()
            .map_anonymous(base, 2 * PIPE_BUF as u64, prot::READ | prot::WRITE)
            .unwrap();
        let src = UserSlice::new(addr, 3);
        mm.borrow().write(src, b"old").unwrap();
        let pipe = Pipe::fifo(1, PIPE_CAPACITY);
        let mut pipe = pipe.borrow_mut();
        pipe.push_vmsplice(b"old", PIPE_BUF - 1, &mm, addr);
        mm.borrow().write(src, b"new").unwrap();
        {
            let _writer = mm.borrow_mut();
            assert_eq!(pipe.snapshot(3), b"old");
        }
        assert_eq!(pipe.snapshot(3), b"new");
        drop(mm);
        assert_eq!(pipe.snapshot(3), b"old");
    }
}
