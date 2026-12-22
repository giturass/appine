//! Virtual ALSA PCM playback device (`/dev/snd/pcmC0D0p`).

use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::control::fill_pcm_info;
use super::hw_params::HwParams;
use super::*;
use crate::audio::{AudioCard, AudioStream, SharedRing, add_ptr, pcm_state, sub_ptr, tstamp_type};
use crate::cell::RefCell;
use crate::errno::Errno;
use crate::kernel::{Cx, request_wake_object, wake};
use crate::syscall::{SysResult, get, put};
use crate::uaccess::UserSlice;

type StreamHandle = Arc<dyn AudioStream>;

struct PcmInner {
    access: u32,
    ring: Option<Arc<SharedRing>>,
    stream: Option<StreamHandle>,
    start_threshold: u64,
    tstamp_mode: u32,
    tstamp_type: u32,
    period_step: u32,
    user_pversion: u32,
    wake_gen: u64,
}

pub(crate) struct AlsaPcmFile {
    card: Arc<AudioCard>,
    substream: usize,
    inner: RefCell<PcmInner>,
}

impl Drop for AlsaPcmFile {
    fn drop(&mut self) {
        let stream = {
            let mut inner = self.inner.borrow_mut();
            if let Some(ring) = &inner.ring {
                ring.state()
                    .state
                    .store(pcm_state::DISCONNECTED, Ordering::Release);
                ring.state().signal_wake();
            }
            inner.stream.take()
        };
        self.card.release_substream(self.substream);
        if let Some(stream) = stream {
            // Defer host AudioStream::close until the BKL is released so AAudio Binder IPC never
            // runs under the BKL.
            crate::mm::defer_audio_close(stream);
        }
    }
}

pub(in crate::syscall) fn open_pcm_playback(
    cx: &Cx<'_>,
    nonblock: bool,
) -> Result<Rc<AlsaPcmFile>, Errno> {
    let card = cx.kr().audio.clone().ok_or(Errno::ENXIO)?;
    let Some(substream) = card.alloc_substream(None, cx.task.tgid) else {
        return Err(if nonblock {
            Errno::EAGAIN
        } else {
            Errno::EBUSY
        });
    };
    Ok(Rc::new(AlsaPcmFile {
        card,
        substream,
        inner: RefCell::new(PcmInner {
            access: SNDRV_PCM_ACCESS_RW_INTERLEAVED,
            ring: None,
            stream: None,
            start_threshold: 1,
            tstamp_mode: 0,
            tstamp_type: tstamp_type::GETTIMEOFDAY,
            period_step: 1,
            user_pversion: SNDRV_PCM_VERSION,
            wake_gen: 0,
        }),
    }))
}

impl AlsaPcmFile {
    pub(crate) fn wake_object(&self) -> wake::Object {
        wake::of(&self.inner)
    }

    pub(crate) fn wake_raw_fd(&self) -> Option<RawFd> {
        self.inner
            .borrow()
            .ring
            .as_ref()
            .map(|r| r.state().wake_raw_fd())
    }

    pub(crate) fn drain_wake(&self) {
        if let Some(ring) = &self.inner.borrow().ring {
            ring.state().drain_wake();
        }
    }

    pub(crate) fn wake_gen(&self) -> u64 {
        let inner = self.inner.borrow();
        let ring_gen = inner
            .ring
            .as_ref()
            .map_or(0, |r| r.state().wake_gen.load(Ordering::Acquire));
        inner.wake_gen.wrapping_add(ring_gen)
    }

    fn note_guest_change(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.wake_gen = inner.wake_gen.wrapping_add(1);
        drop(inner);
        request_wake_object(self.wake_object());
    }

    /// Computes ALSA playback poll readiness without blocking.
    pub(crate) fn readiness(&self) -> i16 {
        let inner = self.inner.borrow();
        let Some(ring) = &inner.ring else {
            return POLLOUT | POLLWRNORM | POLLERR;
        };
        let state = ring.state().state.load(Ordering::Acquire);
        match state {
            pcm_state::PREPARED | pcm_state::RUNNING => {
                let avail_min = ring.state().avail_min.load(Ordering::Relaxed).max(1);
                if ring.playback_avail() >= avail_min {
                    POLLOUT | POLLWRNORM
                } else {
                    0
                }
            }
            pcm_state::PAUSED | pcm_state::DRAINING => 0,
            _ => POLLOUT | POLLWRNORM | POLLERR,
        }
    }

    /// Returns the mmap backing for `mmap(2)` at `offset`.
    ///
    /// Offset `0` maps the page-aligned `SharedRing`; `SNDRV_PCM_MMAP_OFFSET_STATUS` and
    /// `SNDRV_PCM_MMAP_OFFSET_CONTROL` return `ENXIO` so `alsa-lib` uses `SYNC_PTR`.
    pub(crate) fn mapping(
        &self,
        offset: u64,
        len: u64,
    ) -> Result<Arc<dyn crate::gpu::Mapping>, Errno> {
        if offset == SNDRV_PCM_MMAP_OFFSET_STATUS || offset == SNDRV_PCM_MMAP_OFFSET_CONTROL {
            return Err(Errno::ENXIO);
        }
        if offset != SNDRV_PCM_MMAP_OFFSET_DATA {
            return Err(Errno::EINVAL);
        }
        let ring = self.inner.borrow().ring.clone().ok_or(Errno::ENXIO)?;
        if len == 0 || len > ring.mapped_len() as u64 {
            return Err(Errno::EINVAL);
        }
        Ok(ring)
    }

    fn sync_card_slot(&self) {
        let inner = self.inner.borrow();
        self.card.update_substream(
            self.substream,
            inner.access,
            inner.ring.clone(),
            inner.start_threshold,
            inner.tstamp_mode,
            inner.period_step,
        );
    }

    fn ring_and_stream(&self) -> Result<(Arc<SharedRing>, Option<StreamHandle>), Errno> {
        let inner = self.inner.borrow();
        let ring = inner.ring.clone().ok_or(Errno::EBADFD)?;
        Ok((ring, inner.stream.clone()))
    }

    fn maybe_auto_start(&self, cx: &mut Cx<'_>, ring: &Arc<SharedRing>) -> Result<(), Errno> {
        let start_threshold = self.inner.borrow().start_threshold;
        if ring.state().state.load(Ordering::Acquire) == pcm_state::PREPARED
            && start_threshold > 0
            && ring.playback_buffered() >= start_threshold
        {
            self.ensure_started(cx)?;
        }
        Ok(())
    }

    fn ensure_started(&self, cx: &mut Cx<'_>) -> Result<(), Errno> {
        let (ring, existing_stream) = {
            let inner = self.inner.borrow();
            let ring = inner.ring.clone().ok_or(Errno::EBADFD)?;
            let st = ring.state().state.load(Ordering::Acquire);
            if st != pcm_state::PREPARED {
                return match st {
                    pcm_state::XRUN => Err(Errno::EPIPE),
                    pcm_state::DISCONNECTED => Err(Errno::ENODEV),
                    pcm_state::SUSPENDED => Err(Errno::ESTRPIPE),
                    _ => Err(Errno::EBADFD),
                };
            }
            (ring, inner.stream.clone())
        };
        let stream = match existing_stream {
            Some(s) => s,
            None => {
                let backend = self.card.backend().clone();
                let params = *ring.params();
                let ring_clone = ring.clone();
                let opened = cx.unlocked(move || backend.open_playback(&params, ring_clone))?;
                let mut inner = self.inner.borrow_mut();
                if inner.ring.as_ref().is_none_or(|r| !Arc::ptr_eq(r, &ring)) {
                    drop(inner);
                    cx.unlocked(move || opened.close());
                    return Err(Errno::EBADFD);
                }
                inner.stream = Some(opened.clone());
                opened
            }
        };
        ring.state()
            .state
            .store(pcm_state::RUNNING, Ordering::Release);
        ring.state().record_trigger_tstamp();
        ring.state().update_tstamp();
        let start_res = cx.unlocked(|| stream.start());
        if let Err(e) = start_res {
            let _ = ring.state().state.compare_exchange(
                pcm_state::RUNNING,
                pcm_state::PREPARED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            return Err(e);
        }
        self.note_guest_change();
        Ok(())
    }
}

fn check_pcm_active_state(state: u32, allow_draining: bool) -> Result<(), Errno> {
    match state {
        pcm_state::PREPARED | pcm_state::RUNNING | pcm_state::PAUSED => Ok(()),
        pcm_state::DRAINING if allow_draining => Ok(()),
        pcm_state::XRUN => Err(Errno::EPIPE),
        pcm_state::DISCONNECTED => Err(Errno::ENODEV),
        pcm_state::SUSPENDED => Err(Errno::ESTRPIPE),
        _ => Err(Errno::EBADFD),
    }
}

/// Shared playback write loop used by both `SNDRV_PCM_IOCTL_WRITEI_FRAMES` and `write(2)`.
fn pcm_write_loop(
    cx: &mut Cx<'_>,
    pcm: &AlsaPcmFile,
    nonblock: bool,
    ring: &Arc<SharedRing>,
    frames: u64,
    max_chunk_frames: u64,
    mut write_chunk: impl FnMut(&mut Cx<'_>, u64, u64, u64) -> Result<(), Errno>,
) -> Result<u64, Errno> {
    let buf_frames = ring.buffer_frames() as u64;
    let boundary = ring.state().boundary.load(Ordering::Relaxed);
    let mut written = 0u64;

    while written < frames {
        let state = ring.state().state.load(Ordering::Acquire);
        if let Err(e) = check_pcm_active_state(state, false) {
            return if written > 0 { Ok(written) } else { Err(e) };
        }

        let avail = if state == pcm_state::PAUSED {
            0
        } else {
            ring.playback_avail().min(buf_frames)
        };
        if avail > 0 {
            let chunk = (frames - written).min(avail).min(max_chunk_frames);
            let appl = ring.state().appl_ptr.load(Ordering::Acquire);
            if let Err(e) = write_chunk(cx, appl, written, chunk) {
                return if written > 0 { Ok(written) } else { Err(e) };
            }
            ring.state()
                .appl_ptr
                .store(add_ptr(appl, chunk, boundary), Ordering::Release);
            written += chunk;
            pcm.maybe_auto_start(cx, ring)?;
            continue;
        }

        if nonblock {
            return if written > 0 {
                Ok(written)
            } else {
                Err(Errno::EAGAIN)
            };
        }
        if cx.interrupted() {
            return if written > 0 {
                Ok(written)
            } else {
                Err(Errno::ERESTARTSYS)
            };
        }

        // Drain wakeup eventfd, then re-check before parking so no callback wakeup is lost.
        ring.state().drain_wake();
        let st_now = ring.state().state.load(Ordering::Acquire);
        if st_now != pcm_state::PAUSED
            && (st_now != pcm_state::RUNNING || ring.playback_avail() > 0)
        {
            continue;
        }
        let mut pfd = [(ring.state().wake_raw_fd(), POLLIN, 0)];
        cx.wait_objects(None, &mut pfd, wake::FILE, &[pcm.wake_object()])?;
    }

    Ok(written)
}

/// Transfers `frames` interleaved PCM frames from guest memory `user_buf` into `pcm`'s ring.
fn pcm_write_frames(
    cx: &mut Cx<'_>,
    pcm: &AlsaPcmFile,
    nonblock: bool,
    user_buf: u64,
    frames: u64,
) -> Result<u64, Errno> {
    let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
    if frames == 0 {
        return Ok(0);
    }
    let fb = ring.frame_bytes();
    if fb == 0 {
        return Err(Errno::EINVAL);
    }
    let max_chunk_frames = (65_536usize / fb).max(1) as u64;
    let mut scratch = Vec::new();
    pcm_write_loop(
        cx,
        pcm,
        nonblock,
        &ring,
        frames,
        max_chunk_frames,
        |cx, appl, written, chunk| {
            let byte_len = (chunk as usize).checked_mul(fb).ok_or(Errno::EINVAL)?;
            let byte_off = (written as usize).checked_mul(fb).ok_or(Errno::EFAULT)?;
            let src_addr = user_buf.checked_add(byte_off as u64).ok_or(Errno::EFAULT)?;
            scratch.resize(byte_len, 0);
            cx.read_user(UserSlice::new(src_addr, byte_len), &mut scratch)?;
            ring.write_frames(appl, &scratch);
            Ok(())
        },
    )
}

pub(in crate::syscall) fn pcm_write_slice(
    cx: &mut Cx<'_>,
    pcm: &AlsaPcmFile,
    nonblock: bool,
    data: &[u8],
) -> Result<usize, Errno> {
    let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
    let fb = ring.frame_bytes();
    if fb == 0 || data.len() < fb {
        return Err(Errno::EINVAL);
    }
    let frames = (data.len() / fb) as u64;
    let written = pcm_write_loop(
        cx,
        pcm,
        nonblock,
        &ring,
        frames,
        frames,
        |_cx, appl, written, chunk| {
            let byte_off = (written as usize) * fb;
            let byte_len = (chunk as usize) * fb;
            ring.write_frames(appl, &data[byte_off..byte_off + byte_len]);
            Ok(())
        },
    )?;
    Ok((written as usize) * fb)
}

fn encode_pcm_status(pcm: &AlsaPcmFile) -> [u8; 152] {
    let mut out = [0u8; 152];
    let inner = pcm.inner.borrow();
    let Some(ring) = &inner.ring else {
        w_u32(&mut out, 0, pcm_state::OPEN);
        return out;
    };
    let st = ring.state();
    let state = st.state.load(Ordering::Acquire);
    let trig_s = st.trigger_sec.load(Ordering::Relaxed);
    let trig_ns = st.trigger_nsec.load(Ordering::Acquire);
    let ts_s = st.tstamp_sec.load(Ordering::Relaxed);
    let ts_ns = st.tstamp_nsec.load(Ordering::Acquire);
    let appl = st.appl_ptr.load(Ordering::Acquire);
    let hw = st.hw_ptr.load(Ordering::Acquire);
    let delay = ring.playback_delay();
    let avail = ring.playback_avail();
    let avail_max = st.avail_max.load(Ordering::Relaxed);

    w_u32(&mut out, 0, state);
    w_i64(&mut out, 8, trig_s);
    w_i64(&mut out, 16, trig_ns);
    w_i64(&mut out, 24, ts_s);
    w_i64(&mut out, 32, ts_ns);
    w_u64(&mut out, 40, appl);
    w_u64(&mut out, 48, hw);
    w_i64(&mut out, 56, delay);
    w_u64(&mut out, 64, avail);
    w_u64(&mut out, 72, avail_max);
    w_u64(&mut out, 80, 0); // overrange
    w_u32(&mut out, 88, pcm_state::OPEN); // suspended_state
    w_u32(&mut out, 92, 0); // audio_tstamp_data
    w_i64(&mut out, 96, ts_s);
    w_i64(&mut out, 104, ts_ns);
    w_i64(&mut out, 112, ts_s);
    w_i64(&mut out, 120, ts_ns);
    w_u32(&mut out, 128, 0); // audio_tstamp_accuracy
    out
}

pub(in crate::syscall) fn pcm_ioctl(
    cx: &mut Cx<'_>,
    pcm: &AlsaPcmFile,
    nonblock: bool,
    cmd: u32,
    arg: u64,
) -> SysResult {
    match cmd {
        SNDRV_PCM_IOCTL_PVERSION => {
            put(cx, arg, SNDRV_PCM_VERSION.to_le_bytes())?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_INFO => {
            let mut info = [0u8; 288];
            fill_pcm_info(
                &mut info,
                pcm.substream as u32,
                pcm.card.available_substreams(),
            );
            put(cx, arg, info)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_TSTAMP => {
            let _ = i32::from_le_bytes(get(cx, arg)?);
            Ok(0)
        }
        SNDRV_PCM_IOCTL_TTSTAMP => {
            let mode = u32::from_le_bytes(get(cx, arg)?);
            if mode > tstamp_type::MONOTONIC_RAW {
                return Err(Errno::EINVAL);
            }
            let mut inner = pcm.inner.borrow_mut();
            inner.tstamp_type = mode;
            if let Some(ring) = &inner.ring {
                ring.state().tstamp_type.store(mode, Ordering::Relaxed);
            }
            Ok(0)
        }
        SNDRV_PCM_IOCTL_USER_PVERSION => {
            let ver = u32::from_le_bytes(get(cx, arg)?);
            pcm.inner.borrow_mut().user_pversion = ver;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_HW_REFINE => {
            let mut raw = [0u8; 608];
            cx.read_user(UserSlice::new(arg, raw.len()), &mut raw)?;
            let orig = HwParams::from_bytes(&raw);
            let mut hp = HwParams::from_bytes(&raw);
            hp.refine()?;
            hp.write_to(&mut raw, &orig);
            cx.write_user(UserSlice::new(arg, raw.len()), &raw)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_HW_PARAMS => {
            let mut raw = [0u8; 608];
            cx.read_user(UserSlice::new(arg, raw.len()), &mut raw)?;
            let orig = HwParams::from_bytes(&raw);
            let mut hp = HwParams::from_bytes(&raw);
            let (access, params) = hp.choose()?;
            hp.write_to(&mut raw, &orig);

            let prev_stream = {
                let mut inner = pcm.inner.borrow_mut();
                if let Some(prev_ring) = &inner.ring {
                    let st = prev_ring.state().state.load(Ordering::Acquire);
                    if st == pcm_state::RUNNING
                        || st == pcm_state::DRAINING
                        || st == pcm_state::PAUSED
                    {
                        return Err(Errno::EBADFD);
                    }
                }
                inner.stream.take()
            };
            if let Some(s) = prev_stream {
                cx.unlocked(|| s.close());
            }

            let ring = SharedRing::new(params, pcm.card.master_gain())?;
            {
                let mut inner = pcm.inner.borrow_mut();
                ring.state()
                    .tstamp_type
                    .store(inner.tstamp_type, Ordering::Relaxed);
                ring.state().update_tstamp();
                inner.access = access;
                inner.start_threshold = 1;
                inner.ring = Some(ring);
            }
            pcm.sync_card_slot();
            pcm.note_guest_change();
            cx.write_user(UserSlice::new(arg, raw.len()), &raw)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_HW_FREE => {
            let prev_stream = {
                let mut inner = pcm.inner.borrow_mut();
                if let Some(ring) = &inner.ring {
                    ring.state().state.store(pcm_state::OPEN, Ordering::Release);
                    ring.state().signal_wake();
                }
                inner.ring = None;
                inner.stream.take()
            };
            if let Some(s) = prev_stream {
                cx.unlocked(|| s.close());
            }
            pcm.sync_card_slot();
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_SW_PARAMS => {
            let mut raw: [u8; 136] = get(cx, arg)?;
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            let tstamp_mode = r_u32(&raw, 0);
            let period_step = r_u32(&raw, 4).max(1);
            let avail_min = r_u64(&raw, 16).max(1);
            let start_threshold = r_u64(&raw, 32);
            let stop_threshold = r_u64(&raw, 40);
            let silence_threshold = r_u64(&raw, 48);
            let silence_size = r_u64(&raw, 56);
            let proto = r_u32(&raw, 72);
            let req_tstamp_type = r_u32(&raw, 76);

            if tstamp_mode > 1 {
                return Err(Errno::EINVAL);
            }
            let st = ring.state();
            let boundary = st.boundary.load(Ordering::Relaxed);
            st.avail_min.store(avail_min, Ordering::Relaxed);
            st.stop_threshold.store(
                if stop_threshold == 0 {
                    ring.buffer_frames() as u64
                } else {
                    stop_threshold
                },
                Ordering::Relaxed,
            );
            st.silence_threshold
                .store(silence_threshold, Ordering::Relaxed);
            st.silence_size.store(silence_size, Ordering::Relaxed);
            {
                let mut inner = pcm.inner.borrow_mut();
                inner.tstamp_mode = tstamp_mode;
                inner.period_step = period_step;
                inner.start_threshold = start_threshold;
                if proto >= 0x0002_000c && req_tstamp_type <= tstamp_type::MONOTONIC_RAW {
                    inner.tstamp_type = req_tstamp_type;
                    st.tstamp_type.store(req_tstamp_type, Ordering::Relaxed);
                }
            }
            w_u64(&mut raw, 64, boundary);
            put(cx, arg, raw)?;
            pcm.sync_card_slot();
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_PREPARE => {
            let (ring, prev_stream) = pcm.ring_and_stream()?;
            if let Some(s) = &prev_stream {
                cx.unlocked(|| s.stop());
            }
            let st = ring.state();
            st.appl_ptr.store(0, Ordering::Relaxed);
            st.hw_ptr.store(0, Ordering::Relaxed);
            st.avail_max.store(0, Ordering::Relaxed);
            st.delay_frames.store(0, Ordering::Relaxed);
            ring.zero_frames(0, ring.buffer_frames() as u64);
            st.drain_wake();
            st.state.store(pcm_state::PREPARED, Ordering::Release);
            st.update_tstamp();

            // Lazily open the host stream if none is open yet (or after a disconnect).
            let need_open = prev_stream.is_none();
            if need_open {
                let backend = pcm.card.backend().clone();
                let params = *ring.params();
                let ring_clone = ring.clone();
                let opened = cx.unlocked(move || backend.open_playback(&params, ring_clone));
                match opened {
                    Ok(stream) => {
                        let mut inner = pcm.inner.borrow_mut();
                        if inner.ring.as_ref().is_some_and(|r| Arc::ptr_eq(r, &ring)) {
                            inner.stream = Some(stream);
                        } else {
                            drop(inner);
                            cx.unlocked(|| stream.close());
                        }
                    }
                    Err(e) => {
                        st.state.store(pcm_state::SETUP, Ordering::Release);
                        return Err(e);
                    }
                }
            }
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_RESET => {
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            let st = ring.state();
            st.appl_ptr.store(0, Ordering::Relaxed);
            st.hw_ptr.store(0, Ordering::Relaxed);
            st.avail_max.store(0, Ordering::Relaxed);
            st.delay_frames.store(0, Ordering::Relaxed);
            st.update_tstamp();
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_START => {
            pcm.ensure_started(cx)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_DROP => {
            let (ring, stream) = pcm.ring_and_stream()?;
            ring.state()
                .state
                .store(pcm_state::SETUP, Ordering::Release);
            ring.state().record_trigger_tstamp();
            ring.state().update_tstamp();
            ring.state().signal_wake();
            if let Some(s) = stream {
                cx.unlocked(|| s.stop());
            }
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_DRAIN => {
            let (ring, stream) = pcm.ring_and_stream()?;
            let cur = ring.state().state.load(Ordering::Acquire);
            match cur {
                pcm_state::PREPARED => {
                    if ring.playback_buffered() == 0 {
                        ring.state()
                            .state
                            .store(pcm_state::SETUP, Ordering::Release);
                        pcm.note_guest_change();
                        return Ok(0);
                    }
                    pcm.ensure_started(cx)?;
                    let _ = ring.state().state.compare_exchange(
                        pcm_state::RUNNING,
                        pcm_state::DRAINING,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                }
                pcm_state::RUNNING => {
                    if ring.playback_buffered() == 0 {
                        ring.state()
                            .state
                            .store(pcm_state::SETUP, Ordering::Release);
                        if let Some(s) = stream {
                            cx.unlocked(|| s.stop());
                        }
                        pcm.note_guest_change();
                        return Ok(0);
                    }
                    let _ = ring.state().state.compare_exchange(
                        pcm_state::RUNNING,
                        pcm_state::DRAINING,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                }
                pcm_state::PAUSED => {
                    if let Some(s) = &stream {
                        cx.unlocked(|| s.pause(false))?;
                    }
                    if ring.playback_buffered() == 0 {
                        ring.state()
                            .state
                            .store(pcm_state::SETUP, Ordering::Release);
                        if let Some(s) = stream {
                            cx.unlocked(|| s.stop());
                        }
                        pcm.note_guest_change();
                        return Ok(0);
                    }
                    ring.state()
                        .state
                        .store(pcm_state::DRAINING, Ordering::Release);
                }
                pcm_state::DRAINING => {}
                pcm_state::DISCONNECTED => return Err(Errno::ENODEV),
                pcm_state::SUSPENDED => return Err(Errno::ESTRPIPE),
                _ => return Err(Errno::EBADFD),
            }
            pcm.note_guest_change();
            if nonblock {
                return Ok(0);
            }
            loop {
                let st = ring.state().state.load(Ordering::Acquire);
                if st != pcm_state::DRAINING {
                    let s = (st == pcm_state::SETUP)
                        .then(|| pcm.inner.borrow().stream.clone())
                        .flatten();
                    if let Some(s) = s {
                        cx.unlocked(|| s.stop());
                    }
                    pcm.note_guest_change();
                    return if st == pcm_state::DISCONNECTED {
                        Err(Errno::ENODEV)
                    } else {
                        Ok(0)
                    };
                }
                if cx.interrupted() {
                    return Err(Errno::EINTR);
                }
                ring.state().drain_wake();
                if ring.state().state.load(Ordering::Acquire) != pcm_state::DRAINING {
                    continue;
                }
                let mut pfd = [(ring.state().wake_raw_fd(), POLLIN, 0)];
                cx.wait_objects(None, &mut pfd, wake::FILE, &[pcm.wake_object()])?;
            }
        }
        SNDRV_PCM_IOCTL_PAUSE => {
            // Linux ALSA passes pause enable (0/1) directly by value in `arg`.
            let enable = arg != 0;
            let (ring, stream) = pcm.ring_and_stream()?;
            let st = ring.state().state.load(Ordering::Acquire);
            if enable {
                if st != pcm_state::RUNNING {
                    return Err(Errno::EBADFD);
                }
                ring.state()
                    .state
                    .store(pcm_state::PAUSED, Ordering::Release);
                ring.state().record_trigger_tstamp();
                ring.state().update_tstamp();
                if let Some(s) = stream {
                    cx.unlocked(|| s.pause(true))?;
                }
            } else {
                if st != pcm_state::PAUSED {
                    return Err(Errno::EBADFD);
                }
                ring.state()
                    .state
                    .store(pcm_state::RUNNING, Ordering::Release);
                ring.state().record_trigger_tstamp();
                ring.state().update_tstamp();
                if let Some(s) = stream {
                    cx.unlocked(|| s.pause(false))?;
                }
            }
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_RESUME => {
            let (ring, stream) = pcm.ring_and_stream()?;
            let st = ring.state().state.load(Ordering::Acquire);
            if st == pcm_state::SUSPENDED || st == pcm_state::PAUSED {
                ring.state()
                    .state
                    .store(pcm_state::RUNNING, Ordering::Release);
                ring.state().record_trigger_tstamp();
                ring.state().update_tstamp();
                if let Some(s) = stream {
                    cx.unlocked(|| s.pause(false))?;
                }
                pcm.note_guest_change();
            }
            Ok(0)
        }
        SNDRV_PCM_IOCTL_XRUN => {
            let (ring, stream) = pcm.ring_and_stream()?;
            ring.state().state.store(pcm_state::XRUN, Ordering::Release);
            ring.state().record_trigger_tstamp();
            ring.state().update_tstamp();
            ring.state().signal_wake();
            if let Some(s) = stream {
                cx.unlocked(|| s.stop());
            }
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_STATUS | SNDRV_PCM_IOCTL_STATUS_EXT => {
            if cmd == SNDRV_PCM_IOCTL_STATUS_EXT {
                // Consume input struct to validate guest address before writing back.
                let _: [u8; 152] = get(cx, arg)?;
            }
            let out = encode_pcm_status(pcm);
            put(cx, arg, out)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_HWSYNC => {
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            check_pcm_active_state(ring.state().state.load(Ordering::Acquire), true)?;
            ring.state().update_tstamp();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_DELAY => {
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            check_pcm_active_state(ring.state().state.load(Ordering::Acquire), true)?;
            let delay = ring.playback_delay();
            put(cx, arg, delay.to_le_bytes())?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_SYNC_PTR => {
            let mut raw: [u8; 136] = get(cx, arg)?;
            let flags = r_u32(&raw, 0);
            let ring = pcm.inner.borrow().ring.clone();
            let Some(ring) = ring else {
                raw[8..136].fill(0);
                w_u32(&mut raw, 8, pcm_state::OPEN);
                put(cx, arg, raw)?;
                return Ok(0);
            };
            let st = ring.state();
            if flags & SNDRV_PCM_SYNC_PTR_HWSYNC != 0 {
                st.update_tstamp();
            }
            let boundary = st.boundary.load(Ordering::Relaxed);
            // Linux flag polarity: flag CLEAR = set from user; flag SET = get from kernel.
            if flags & SNDRV_PCM_SYNC_PTR_APPL == 0 {
                let new_appl = r_u64(&raw, 72);
                if new_appl >= boundary {
                    return Err(Errno::EINVAL);
                }
                st.appl_ptr.store(new_appl, Ordering::Release);
                pcm.maybe_auto_start(cx, &ring)?;
            }
            if flags & SNDRV_PCM_SYNC_PTR_AVAIL_MIN == 0 {
                let new_avail_min = r_u64(&raw, 80).max(1);
                st.avail_min.store(new_avail_min, Ordering::Relaxed);
            }

            let state = st.state.load(Ordering::Acquire);
            let hw = st.hw_ptr.load(Ordering::Acquire);
            let ts_s = st.tstamp_sec.load(Ordering::Relaxed);
            let ts_ns = st.tstamp_nsec.load(Ordering::Acquire);
            let appl = st.appl_ptr.load(Ordering::Acquire);
            let avail_min = st.avail_min.load(Ordering::Relaxed);

            raw[8..136].fill(0);
            w_u32(&mut raw, 8, state);
            w_u64(&mut raw, 16, hw);
            w_i64(&mut raw, 24, ts_s);
            w_i64(&mut raw, 32, ts_ns);
            w_u32(&mut raw, 40, pcm_state::OPEN); // suspended_state
            w_i64(&mut raw, 48, ts_s); // audio_tstamp
            w_i64(&mut raw, 56, ts_ns);
            w_u64(&mut raw, 72, appl);
            w_u64(&mut raw, 80, avail_min);
            put(cx, arg, raw)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_CHANNEL_INFO => {
            let mut info: [u8; 24] = get(cx, arg)?;
            let ch = r_u32(&info, 0);
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            let params = ring.params();
            if ch >= params.channels {
                return Err(Errno::EINVAL);
            }
            let sample_bits = params.format.physical_bits();
            let frame_bits = sample_bits * params.channels;
            w_u64(&mut info, 8, 0); // offset = 0 (interleaved)
            w_u32(&mut info, 16, ch * sample_bits); // first
            w_u32(&mut info, 20, frame_bits); // step
            put(cx, arg, info)?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_REWIND => {
            let req = u64::from_le_bytes(get(cx, arg)?);
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            let st = ring.state();
            check_pcm_active_state(st.state.load(Ordering::Acquire), true)?;
            let boundary = st.boundary.load(Ordering::Relaxed);
            let buffered = ring.playback_buffered();
            let actual = req.min(buffered);
            let appl = st.appl_ptr.load(Ordering::Acquire);
            st.appl_ptr
                .store(sub_ptr(appl, actual, boundary), Ordering::Release);
            put(cx, arg, actual.to_le_bytes())?;
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_FORWARD => {
            let req = u64::from_le_bytes(get(cx, arg)?);
            let ring = pcm.inner.borrow().ring.clone().ok_or(Errno::EBADFD)?;
            let st = ring.state();
            check_pcm_active_state(st.state.load(Ordering::Acquire), false)?;
            let boundary = st.boundary.load(Ordering::Relaxed);
            let avail = ring.playback_avail();
            let actual = req.min(avail);
            let appl = st.appl_ptr.load(Ordering::Acquire);
            st.appl_ptr
                .store(add_ptr(appl, actual, boundary), Ordering::Release);
            put(cx, arg, actual.to_le_bytes())?;
            pcm.note_guest_change();
            Ok(0)
        }
        SNDRV_PCM_IOCTL_WRITEI_FRAMES => {
            let xfer: [u8; 24] = get(cx, arg)?;
            let buf = r_u64(&xfer, 8);
            let frames = r_u64(&xfer, 16);
            let written = pcm_write_frames(cx, pcm, nonblock, buf, frames)?;
            put(cx, arg, (written as i64).to_le_bytes())?;
            Ok(0)
        }
        SNDRV_PCM_IOCTL_READI_FRAMES => Err(Errno::EINVAL),
        SNDRV_PCM_IOCTL_UNLINK => Ok(0),
        _ => {
            crate::stub::ioctl(cx, cmd, "alsa_pcm");
            Err(Errno::ENOTTY)
        }
    }
}
