//! Virtual ALSA global system timer device (`/dev/snd/timer`).

use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use super::*;
use crate::errno::Errno;
use crate::kernel::{Cx, request_wake_object, wake};
use crate::syscall::{SysResult, get, put};

pub(crate) struct AlsaTimerFile {
    timerfd: OwnedFd,
    selected: Cell<bool>,
    tread: Cell<bool>,
    running: Cell<bool>,
    ticks: Cell<u32>,
    params_flags: Cell<u32>,
    queue_size: Cell<u32>,
    filter: Cell<u32>,
    wake_gen: Cell<u64>,
}

pub(in crate::syscall) fn open_timer(cx: &Cx<'_>) -> Result<Rc<AlsaTimerFile>, Errno> {
    if cx.kr().audio.is_none() {
        return Err(Errno::ENXIO);
    }
    let fd = unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(Errno::EMFILE.0);
        return Err(Errno(err));
    }
    let timerfd = unsafe { OwnedFd::from_raw_fd(fd) };
    Ok(Rc::new(AlsaTimerFile {
        timerfd,
        selected: Cell::new(false),
        tread: Cell::new(false),
        running: Cell::new(false),
        ticks: Cell::new(1),
        params_flags: Cell::new(0),
        queue_size: Cell::new(128),
        filter: Cell::new(0),
        wake_gen: Cell::new(0),
    }))
}

impl AlsaTimerFile {
    pub(crate) fn host_fd(&self) -> RawFd {
        self.timerfd.as_raw_fd()
    }

    pub(crate) fn wake_object(&self) -> wake::Object {
        wake::of_value(self)
    }

    pub(crate) fn readiness(&self) -> i16 {
        let mut pfd = [(self.timerfd.as_raw_fd(), POLLIN, 0)];
        if appine_hal::poll(&mut pfd, Some(Duration::ZERO)).is_ok() && (pfd[0].2 & POLLIN) != 0 {
            POLLIN | POLLRDNORM
        } else {
            0
        }
    }

    pub(crate) fn wake_gen(&self) -> u64 {
        self.wake_gen.get()
    }

    fn arm(&self, ticks: u32) -> Result<(), Errno> {
        let total_ns = (ticks.max(1) as u64).saturating_mul(SYSTEM_TIMER_RESOLUTION_NS);
        let ts = libc::timespec {
            tv_sec: (total_ns / 1_000_000_000) as libc::time_t,
            tv_nsec: (total_ns % 1_000_000_000) as libc::c_long,
        };
        let spec = libc::itimerspec {
            it_interval: ts,
            it_value: ts,
        };
        if unsafe {
            libc::timerfd_settime(self.timerfd.as_raw_fd(), 0, &spec, std::ptr::null_mut())
        } < 0
        {
            let err = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(Errno::EIO.0);
            return Err(Errno(err));
        }
        self.running.set(true);
        self.wake_gen.set(self.wake_gen.get().wrapping_add(1));
        request_wake_object(self.wake_object());
        Ok(())
    }

    fn disarm(&self) {
        let spec: libc::itimerspec = unsafe { std::mem::zeroed() };
        unsafe {
            let _ = libc::timerfd_settime(self.timerfd.as_raw_fd(), 0, &spec, std::ptr::null_mut());
        }
        self.running.set(false);
        self.wake_gen.set(self.wake_gen.get().wrapping_add(1));
        request_wake_object(self.wake_object());
    }
}

pub(in crate::syscall) fn timer_read(
    cx: &mut Cx<'_>,
    timer: &AlsaTimerFile,
    nonblock: bool,
    buf: &mut [u8],
) -> Result<usize, Errno> {
    let rec_size = if timer.tread.get() { 32 } else { 8 };
    if buf.len() < rec_size {
        return Err(Errno::EINVAL);
    }
    loop {
        let mut raw = [0u8; 8];
        let rc = unsafe { libc::read(timer.timerfd.as_raw_fd(), raw.as_mut_ptr().cast(), 8) };
        if rc == 8 {
            let expirations = u64::from_ne_bytes(raw);
            let ticks = expirations
                .saturating_mul(timer.ticks.get().max(1) as u64)
                .min(u32::MAX as u64) as u32;
            if timer.tread.get() {
                let (sec, nsec) =
                    appine_hal::clock_gettime(libc::CLOCK_MONOTONIC).unwrap_or((0, 0));
                buf[..32].fill(0);
                w_u32(buf, 0, SNDRV_TIMER_EVENT_TICK);
                w_i64(buf, 8, sec);
                w_i64(buf, 16, nsec);
                w_u32(buf, 24, ticks);
            } else {
                w_u32(buf, 0, SYSTEM_TIMER_RESOLUTION_NS as u32);
                w_u32(buf, 4, ticks);
            }
            return Ok(rec_size);
        }
        let err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(Errno::EIO.0);
        if err != Errno::EAGAIN.0 {
            return Err(Errno(err));
        }
        if nonblock {
            return Err(Errno::EAGAIN);
        }
        if cx.interrupted() {
            return Err(Errno::ERESTARTSYS);
        }
        let mut pfd = [(timer.timerfd.as_raw_fd(), POLLIN, 0)];
        cx.wait_objects(None, &mut pfd, wake::FILE, &[timer.wake_object()])?;
    }
}

fn check_system_timer_id(raw: &[u8]) -> Result<(), Errno> {
    let dev_class = r_i32(raw, 0);
    let device = r_i32(raw, 12);
    if dev_class != SNDRV_TIMER_CLASS_GLOBAL || device != SNDRV_TIMER_GLOBAL_SYSTEM {
        return Err(Errno::ENODEV);
    }
    Ok(())
}

pub(in crate::syscall) fn timer_ioctl(
    cx: &mut Cx<'_>,
    timer: &AlsaTimerFile,
    cmd: u32,
    arg: u64,
) -> SysResult {
    match cmd {
        SNDRV_TIMER_IOCTL_PVERSION => {
            put(cx, arg, SNDRV_TIMER_VERSION.to_le_bytes())?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_NEXT_DEVICE => {
            let mut tid: [u8; 20] = get(cx, arg)?;
            let dev_class = r_i32(&tid, 0);
            if dev_class == SNDRV_TIMER_CLASS_NONE {
                w_i32(&mut tid, 0, SNDRV_TIMER_CLASS_GLOBAL);
                w_i32(&mut tid, 4, SNDRV_TIMER_SCLASS_NONE);
                w_i32(&mut tid, 8, -1);
                w_i32(&mut tid, 12, SNDRV_TIMER_GLOBAL_SYSTEM);
                w_i32(&mut tid, 16, 0);
            } else {
                tid.fill(0);
                w_i32(&mut tid, 0, SNDRV_TIMER_CLASS_NONE);
            }
            put(cx, arg, tid)?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_TREAD_OLD | SNDRV_TIMER_IOCTL_TREAD64 => {
            if timer.selected.get() {
                return Err(Errno::EBUSY);
            }
            let on = i32::from_le_bytes(get(cx, arg)?) != 0;
            timer.tread.set(on);
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_GINFO => {
            let mut ginfo: [u8; 248] = get(cx, arg)?;
            check_system_timer_id(&ginfo)?;
            w_u32(&mut ginfo, 20, 0); // flags
            w_i32(&mut ginfo, 24, -1); // card
            w_cstr(&mut ginfo[28..92], b"system");
            w_cstr(&mut ginfo[92..172], b"system timer");
            w_u64(&mut ginfo, 184, SYSTEM_TIMER_RESOLUTION_NS);
            w_u64(&mut ginfo, 192, SYSTEM_TIMER_RESOLUTION_NS);
            w_u64(&mut ginfo, 200, SYSTEM_TIMER_RESOLUTION_NS);
            w_u32(&mut ginfo, 208, 1); // clients
            put(cx, arg, ginfo)?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_GPARAMS => {
            let gparams: [u8; 72] = get(cx, arg)?;
            check_system_timer_id(&gparams)?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_GSTATUS => {
            let mut gstatus: [u8; 80] = get(cx, arg)?;
            check_system_timer_id(&gstatus)?;
            w_u64(&mut gstatus, 24, SYSTEM_TIMER_RESOLUTION_NS);
            w_u64(&mut gstatus, 32, SYSTEM_TIMER_RESOLUTION_NS);
            w_u64(&mut gstatus, 40, 1);
            put(cx, arg, gstatus)?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_SELECT => {
            let sel: [u8; 52] = get(cx, arg)?;
            check_system_timer_id(&sel)?;
            timer.disarm();
            timer.selected.set(true);
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_INFO => {
            if !timer.selected.get() {
                return Err(Errno::EBADFD);
            }
            let mut info = [0u8; 232];
            w_u32(&mut info, 0, 0);
            w_i32(&mut info, 4, -1);
            w_cstr(&mut info[8..72], b"system");
            w_cstr(&mut info[72..152], b"system timer");
            w_u64(&mut info, 160, SYSTEM_TIMER_RESOLUTION_NS);
            put(cx, arg, info)?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_PARAMS => {
            if !timer.selected.get() {
                return Err(Errno::EBADFD);
            }
            let params: [u8; 80] = get(cx, arg)?;
            let flags = r_u32(&params, 0);
            let ticks = r_u32(&params, 4);
            let queue_size = r_u32(&params, 8);
            let filter = r_u32(&params, 16);
            if ticks == 0 {
                return Err(Errno::EINVAL);
            }
            timer.params_flags.set(flags);
            timer.ticks.set(ticks);
            if queue_size > 0 {
                timer.queue_size.set(queue_size);
            }
            timer.filter.set(filter);
            if flags & SNDRV_TIMER_PSFLG_AUTO != 0 || timer.running.get() {
                timer.arm(ticks)?;
            }
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_STATUS => {
            if !timer.selected.get() {
                return Err(Errno::EBADFD);
            }
            let mut status = [0u8; 96];
            let (sec, nsec) = appine_hal::clock_gettime(libc::CLOCK_MONOTONIC).unwrap_or((0, 0));
            w_i64(&mut status, 0, sec);
            w_i64(&mut status, 8, nsec);
            w_u32(&mut status, 16, SYSTEM_TIMER_RESOLUTION_NS as u32);
            w_u32(&mut status, 20, 0); // lost
            w_u32(&mut status, 24, 0); // overrun
            w_u32(&mut status, 28, u32::from(timer.readiness() != 0)); // queue
            put(cx, arg, status)?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_START | SNDRV_TIMER_IOCTL_CONTINUE => {
            if !timer.selected.get() {
                return Err(Errno::EBADFD);
            }
            timer.arm(timer.ticks.get())?;
            Ok(0)
        }
        SNDRV_TIMER_IOCTL_STOP | SNDRV_TIMER_IOCTL_PAUSE => {
            if !timer.selected.get() {
                return Err(Errno::EBADFD);
            }
            timer.disarm();
            Ok(0)
        }
        _ => {
            crate::stub::ioctl(cx, cmd, "alsa_timer");
            Err(Errno::ENOTTY)
        }
    }
}
