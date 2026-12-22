//! In-process PTYs and the line discipline (the kernel/tty map).
//!
//! One [`Tty`] is the whole state of a PTY pair: the slave's termios, the window size, the input
//! queue (organized by lines in canonical mode), the output queue, and the session and foreground
//! process group job control needs. What the master writes is "keyboard input", which goes
//! through the line discipline (ICRNL, echo, line editing, ISIG) into the input queue; data the
//! slave writes goes through output processing (ONLCR) into the output queue, from which the
//! master reads it.
//!
//! Only plain data structures and the line discipline live here; blocking, signals and job
//! control checks are done in the syscall layer.
//!
//! The line discipline follows the rules of Linux's n_tty. Its echo queue (`Echo` and
//! `commit_echoes`), erasing (`erase`, `echo_erased`) and output processing (`output_char`) are
//! adapted from the line discipline of Fuchsia's Starnix (`src/starnix/lib/line_discipline` at
//! commit 86962cb40d56e1a2bc033ead5b4c89bb02c34ca2), under its BSD-style license:
//!
//! ```text
//! Copyright 2025-2026 The Fuchsia Authors. All rights reserved.
//! Use of this source code is governed by a BSD-style license that can be
//! found in android/licenses/fuchsia-LICENSE.
//! ```

use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak as SyncWeak};
use std::time::Instant;

use appine_hal::Event;

use crate::cell::RefCell;
use crate::kernel::{FastPipeGate, Tid, bkl_holder, request_wake_object, wake};
use crate::process::Signal;
use crate::terminal::ConsoleForegroundKey;

/// The major number of PTY slaves (`/dev/pts/<n>`).
pub const PTS_MAJOR: u32 = 136;

/// The tty group: `gid=5` when devpts is mounted (also written so in mountinfo); every new
/// terminal belongs to it.
pub const TTY_GID: u32 = 5;

/// The device number of the devpts instance mounted at `/dev/pts` at boot
/// ([`crate::vfs::Fs::dev`]), which is also its id.
pub(crate) const BOOT_PTS: u64 = 0x18;
/// The most terminals one devpts instance can have (`NR_UNIX98_PTY_MAX`).
pub(crate) const PTY_MAX: u32 = 1 << 20;

/// Mount options of a devpts instance (Linux's `pts_mount_opts`): the owner and group of new
/// terminals (when not given, the fsuid and fsgid of the process creating it) and their mode, the
/// mode of ptmx, and the limit on the number of terminals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PtsOptions {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub mode: u32,
    pub ptmxmode: u32,
    pub max: u32,
}

impl PtsOptions {
    /// The boot instance: the same as docker mounts for containers
    /// (`gid=5,mode=620,ptmxmode=666`).
    pub const BOOT: PtsOptions = PtsOptions {
        uid: None,
        gid: Some(TTY_GID),
        mode: 0o620,
        ptmxmode: 0o666,
        max: PTY_MAX,
    };

    /// Parses mount(2) options (`devpts_parse_param`): uid and gid are decimal and must be
    /// mappable in the caller's user namespace (`uid_in` converts to kernel IDs), mode and
    /// ptmxmode are octal; `newinstance` has had no effect since 4.7; anything else, or a bad
    /// format, is EINVAL. Options not given take the defaults (`mode=600,ptmxmode=000`).
    pub fn parse(
        data: &[u8],
        uid_in: impl Fn(u32) -> Option<u32>,
        gid_in: impl Fn(u32) -> Option<u32>,
    ) -> Result<PtsOptions, crate::errno::Errno> {
        use crate::errno::Errno;
        let mut o = PtsOptions {
            uid: None,
            gid: None,
            mode: 0o600,
            ptmxmode: 0,
            max: PTY_MAX,
        };
        let num = |v: &[u8], radix: u32| {
            std::str::from_utf8(v)
                .ok()
                .and_then(|s| u32::from_str_radix(s, radix).ok())
                .ok_or(Errno::EINVAL)
        };
        for opt in data.split(|&b| b == b',').filter(|o| !o.is_empty()) {
            let (key, value) = match opt.iter().position(|&b| b == b'=') {
                Some(i) => (&opt[..i], Some(&opt[i + 1..])),
                None => (opt, None),
            };
            match (key, value) {
                (b"uid", Some(v)) => o.uid = Some(uid_in(num(v, 10)?).ok_or(Errno::EINVAL)?),
                (b"gid", Some(v)) => o.gid = Some(gid_in(num(v, 10)?).ok_or(Errno::EINVAL)?),
                (b"mode", Some(v)) => o.mode = num(v, 8)? & 0o7777,
                (b"ptmxmode", Some(v)) => o.ptmxmode = num(v, 8)? & 0o7777,
                (b"max", Some(v)) => {
                    o.max = num(v, 10)?;
                    if o.max > PTY_MAX {
                        return Err(Errno::EINVAL);
                    }
                }
                (b"newinstance", None) => {}
                _ => return Err(Errno::EINVAL),
            }
        }
        Ok(o)
    }

    /// The superblock options in mountinfo (`devpts_show_options`).
    pub fn show(&self) -> String {
        let mut s = String::new();
        if let Some(u) = self.uid {
            s += &format!(",uid={u}");
        }
        if let Some(g) = self.gid {
            s += &format!(",gid={g}");
        }
        s += &format!(",mode={:03o},ptmxmode={:03o}", self.mode, self.ptmxmode);
        if self.max < PTY_MAX {
            s += &format!(",max={}", self.max);
        }
        s
    }
}
/// The line discipline's input buffer (Linux's `N_TTY_BUF_SIZE`): one byte always stays free,
/// except for the terminator of a canonical line.
pub const INPUT_MAX: usize = 4096;
/// Master writes the line discipline has not taken yet wait in the PTY's buffer up to this much
/// (Linux's flip buffer, `TTYB_DEFAULT_MEM_LIMIT`); master writes block once it is full.
pub const UNPROCESSED_MAX: usize = 64 * 1024;
/// The output queue capacity: once the slave has filled it, writes block until the master reads.
pub const OUTPUT_MAX: usize = 64 * 1024;
/// The most echoes waiting for room in the output queue (n_tty's 4096-byte echo buffer).
const ECHO_MAX: usize = 4096;
/// How much of the slave's output the master side has taken on Linux: its own line discipline
/// buffers [`INPUT_MAX`] bytes less the free one, and the rest is still in the PTY's buffer, where
/// TCOFLUSH on the slave drops it.
const PASSED_ON: usize = INPUT_MAX - 1;

/// termios flag bits (asm-generic values).
pub mod flags {
    /// Mark parity errors; a 0xff byte is read doubled.
    pub const PARMRK: u32 = 0o10;
    /// Strip the 8th bit.
    pub const ISTRIP: u32 = 0o40;
    /// Translate NL to CR.
    pub const INLCR: u32 = 0o100;
    /// Ignore CR.
    pub const IGNCR: u32 = 0o200;
    /// Translate CR to NL.
    pub const ICRNL: u32 = 0o400;
    /// Map upper case to lower case (with IEXTEN).
    pub const IUCLC: u32 = 0o1000;
    /// ^S/^Q flow control.
    pub const IXON: u32 = 0o2000;
    /// Any character restarts output stopped by ^S.
    pub const IXANY: u32 = 0o4000;
    /// Input is UTF-8 (erase deletes by character).
    pub const IUTF8: u32 = 0o40000;

    /// Output processing.
    pub const OPOST: u32 = 0o1;
    /// Map lower case to upper case on output.
    pub const OLCUC: u32 = 0o2;
    /// Translate NL to CR NL on output.
    pub const ONLCR: u32 = 0o4;
    /// Translate CR to NL on output.
    pub const OCRNL: u32 = 0o10;
    /// No CR output at column 0.
    pub const ONOCR: u32 = 0o20;
    /// NL also returns the carriage.
    pub const ONLRET: u32 = 0o40;
    /// The tab delay bits; all set (`XTABS`, `TAB3`) expands tabs to spaces.
    pub const TABDLY: u32 = 0o14000;
    pub const XTABS: u32 = 0o14000;

    /// The character size bits.
    pub const CSIZE: u32 = 0o60;
    /// 8-bit characters.
    pub const CS8: u32 = 0o60;
    /// Enable the receiver.
    pub const CREAD: u32 = 0o200;
    /// Parity.
    pub const PARENB: u32 = 0o400;
    /// The output speed bits: the low 4 bits are B0–B38400, and with `CBAUDEX` 15 more steps from
    /// B57600.
    pub const CBAUD: u32 = 0o10017;
    /// The extension bit within `CBAUD`.
    pub const CBAUDEX: u32 = 0o10000;
    /// `CBAUDEX` alone means the speed is given separately in `c_ospeed` (in `c_ispeed` for the
    /// input speed bits).
    pub const BOTHER: u32 = 0o10000;
    /// The input speed is at `CBAUD` shifted left by this many bits (`CIBAUD`); 0 means the same as
    /// the output.
    pub const IBSHIFT: u32 = 16;
    /// The address bit (RS-485), changeable only through the driver.
    pub const ADDRB: u32 = 0o4000000000;
    /// Baud rate 38400.
    pub const B38400: u32 = 0o17;

    /// INTR, QUIT and SUSP generate signals.
    pub const ISIG: u32 = 0o1;
    /// Canonical mode (line editing).
    pub const ICANON: u32 = 0o2;
    /// Echo.
    pub const ECHO: u32 = 0o10;
    /// ERASE echoes as backspace.
    pub const ECHOE: u32 = 0o20;
    /// Echo a newline after KILL.
    pub const ECHOK: u32 = 0o40;
    /// Echo NL even when ECHO is off.
    pub const ECHONL: u32 = 0o100;
    /// Do not flush the queues when generating signals.
    pub const NOFLSH: u32 = 0o200;
    /// Background processes writing the terminal get SIGTTOU.
    pub const TOSTOP: u32 = 0o400;
    /// Echo control characters as `^X`.
    pub const ECHOCTL: u32 = 0o1000;
    /// Echo erased characters between `\` and `/` (for printing terminals).
    pub const ECHOPRT: u32 = 0o2000;
    /// KILL erases the whole line character by character.
    pub const ECHOKE: u32 = 0o4000;
    /// Extended functions (LNEXT, WERASE, REPRINT).
    pub const IEXTEN: u32 = 0o100000;
    /// Line editing is done externally (on the master side).
    pub const EXTPROC: u32 = 0o200000;
}

/// The status bytes the master reads in packet mode (TIOCPKT) (`TIOCPKT_*`).
pub mod pkt {
    /// Data follows.
    pub const DATA: u8 = 0;
    /// The slave's input was flushed.
    pub const FLUSHREAD: u8 = 1;
    /// The slave's output was flushed.
    pub const FLUSHWRITE: u8 = 2;
    /// The slave's output was stopped (^S, TCOOFF).
    pub const STOP: u8 = 4;
    /// Restarted.
    pub const START: u8 = 8;
    /// No longer ^S/^Q flow control.
    pub const NOSTOP: u8 = 16;
    /// Changed to ^S/^Q flow control.
    pub const DOSTOP: u8 = 32;
    /// termios changed while EXTPROC is set.
    pub const IOCTL: u8 = 64;
}

/// Indices into `c_cc`.
pub mod cc {
    pub const VINTR: usize = 0;
    pub const VQUIT: usize = 1;
    pub const VERASE: usize = 2;
    pub const VKILL: usize = 3;
    pub const VEOF: usize = 4;
    pub const VTIME: usize = 5;
    pub const VMIN: usize = 6;
    pub const VSTART: usize = 8;
    pub const VSTOP: usize = 9;
    pub const VSUSP: usize = 10;
    pub const VEOL: usize = 11;
    pub const VREPRINT: usize = 12;
    pub const VWERASE: usize = 14;
    pub const VLNEXT: usize = 15;
    pub const VEOL2: usize = 16;
    /// The length of `c_cc` (asm-generic's `NCCS`).
    pub const NCCS: usize = 19;
}

use cc::*;
use flags::*;

/// The kernel's `ktermios`, that is asm-generic's `struct termios2` (44 bytes): `struct termios`
/// (36 bytes, used by TCGETS and TCSETS) followed by the input and output speeds (used by TCGETS2
/// and TCSETS2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub line: u8,
    pub cc: [u8; NCCS],
    pub ispeed: u32,
    pub ospeed: u32,
}

impl Default for Termios {
    /// The initial settings of a PTY slave, the same as Linux's `tty_std_termios`.
    fn default() -> Self {
        let mut c = [0u8; NCCS];
        c[..17].copy_from_slice(
            b"\x03\x1c\x7f\x15\x04\x00\x01\x00\x11\x13\x1a\x00\x12\x0f\x17\x16\x00",
        );
        Termios {
            iflag: ICRNL | IXON,
            oflag: OPOST | ONLCR,
            cflag: B38400 | CS8 | CREAD,
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            cc: c,
            ispeed: 38400,
            ospeed: 38400,
        }
    }
}

impl Termios {
    /// Encodes as the guest's `struct termios2`; the first 36 bytes are `struct termios`.
    pub fn encode(&self) -> [u8; 44] {
        let mut b = [0u8; 44];
        for (i, v) in [self.iflag, self.oflag, self.cflag, self.lflag]
            .iter()
            .enumerate()
        {
            b[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b[16] = self.line;
        b[17..36].copy_from_slice(&self.cc);
        b[36..40].copy_from_slice(&self.ispeed.to_le_bytes());
        b[40..].copy_from_slice(&self.ospeed.to_le_bytes());
        b
    }

    /// Decodes from the guest's `struct termios2`.
    pub fn decode(b: &[u8; 44]) -> Termios {
        let word = |i: usize| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
        let mut c = [0u8; NCCS];
        c.copy_from_slice(&b[17..36]);
        Termios {
            iflag: word(0),
            oflag: word(1),
            cflag: word(2),
            lflag: word(3),
            line: b[16],
            cc: c,
            ispeed: word(9),
            ospeed: word(10),
        }
    }

    /// Fills in both speeds from `CBAUD` and `CIBAUD` (what Linux's `set_termios` does before
    /// applying the settings, `tty_termios_baud_rate`, `tty_termios_input_baud_rate`): the speed
    /// fields are always usable even when set the old `Bxxx` way, and with `BOTHER` the values in
    /// the fields are kept. When the input speed bits are 0 it is the same as the output.
    pub fn load_speeds(&mut self) {
        let ospeed = baud(self.cflag & CBAUD, self.ospeed);
        let input = (self.cflag >> IBSHIFT) & CBAUD;
        self.ispeed = if input == 0 {
            ospeed
        } else {
            baud(input, self.ispeed)
        };
        self.ospeed = ospeed;
    }

    fn l(&self, f: u32) -> bool {
        self.lflag & f != 0
    }

    fn i(&self, f: u32) -> bool {
        self.iflag & f != 0
    }

    /// Whether `c` is a given special character (`_POSIX_VDISABLE`, i.e. 0, means disabled).
    fn is(&self, c: u8, which: usize) -> bool {
        self.cc[which] != 0 && self.cc[which] == c
    }
}

/// The speeds of the `CBAUD` steps (Linux's `baud_table`, not the sparc one): B0–B38400, then
/// `CBAUDEX` plus 1–15.
const BAUD_TABLE: [u32; 31] = [
    0, 50, 75, 110, 134, 150, 200, 300, 600, 1200, 1800, 2400, 4800, 9600, 19200, 38400, 57600,
    115200, 230400, 460800, 500000, 576000, 921600, 1000000, 1152000, 1500000, 2000000, 2500000,
    3000000, 3500000, 4000000,
];

/// The speed for a set of `CBAUD` bits; `other` for `BOTHER`.
fn baud(cbaud: u32, other: u32) -> u32 {
    if cbaud == BOTHER {
        return other;
    }
    let i = if cbaud & CBAUDEX != 0 {
        (cbaud & !CBAUDEX) + 15
    } else {
        cbaud
    };
    BAUD_TABLE.get(i as usize).copied().unwrap_or(0)
}

/// The window size (`struct winsize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Winsize {
    pub rows: u16,
    pub cols: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

impl Default for Winsize {
    /// The 24×80 the console uses when the host terminal's size is unknown.
    fn default() -> Self {
        Winsize {
            rows: 24,
            cols: 80,
            xpixel: 0,
            ypixel: 0,
        }
    }
}

impl Winsize {
    /// Encodes as the guest's `struct winsize`.
    pub fn encode(&self) -> [u8; 8] {
        let mut b = [0u8; 8];
        for (i, v) in [self.rows, self.cols, self.xpixel, self.ypixel]
            .iter()
            .enumerate()
        {
            b[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    /// Decodes from the guest's `struct winsize`.
    pub fn decode(b: &[u8; 8]) -> Winsize {
        let h = |i: usize| u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
        Winsize {
            rows: h(0),
            cols: h(1),
            xpixel: h(2),
            ypixel: h(3),
        }
    }
}

/// One line completed in canonical mode.
struct Line {
    data: Vec<u8>,
    /// Ended by VEOF, which Linux keeps after the data as a `__DISABLED_CHAR` (0) that a read takes
    /// without returning it: a line with no data is end of file.
    eof: bool,
    /// The end of file the host console hands the program when its input ends
    /// ([`Tty::inject_eof`]): leaving canonical mode turns it into the VEOF character, not a NUL.
    injected: bool,
}

/// An echo waiting to be written to the output (Linux's echo buffer). Echoes are formatted, and
/// the cursor column followed, only when they are committed at the end of a batch of input, so a
/// signal character later in the batch discards them; while output is stopped they wait.
#[derive(Clone, Copy, Debug)]
enum Echo {
    /// A character through output processing (`echo_char_raw`); 0xff goes out as it is (Linux's
    /// escaped `ECHO_OP_START`).
    Char(u8),
    /// A control character shown as `^X` (ECHOCTL): two columns, no output processing.
    Ctrl(u8),
    /// Backspaces over an erased tab (`ECHO_OP_ERASE_TAB`): `columns` taken by the characters
    /// after the previous tab, or after the start of the line when there is none (`after_tab`
    /// false), which then counts from the column the line started at.
    EraseTab { columns: usize, after_tab: bool },
    /// The canonical line starts at the current column (`ECHO_OP_SET_CANON_COL`).
    SetCanonColumn,
    /// One column back (`ECHO_OP_MOVE_BACK_COL`, for each extra byte of a multibyte character that
    /// ECHOPRT shows).
    MoveBackColumn,
}

struct InputByte {
    byte: u8,
    /// Lookahead already acted on this byte as VSTART or VSTOP.
    flow_handled: bool,
}

/// Lightweight host-console metadata cached inside [`TtyOutput`] and invalidated whenever
/// [`crate::kernel::Shared::console_meta_epoch`] advances.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CachedConsoleMeta {
    pub password_input: bool,
    pub fg_pgrp: Option<Tid>,
    pub fg_key: Option<ConsoleForegroundKey>,
}

/// Outcome of one lock-free host console read ([`TtyOutput::read_blocking`]).
pub(crate) enum ConsoleDrain {
    Data {
        len: usize,
        background: bool,
        meta: Option<CachedConsoleMeta>,
        wake_guest: bool,
    },
    Eof {
        meta: Option<CachedConsoleMeta>,
    },
    Closed,
    Timeout,
}

/// Decoupled PTY output ring and host-console wakeup channel.
///
/// Lock order: **BKL -> `TtyOutput::state`** always. Non-BKL callers (`Machine::read_console*`
/// and `Fast::tty_write`) must never acquire the BKL while holding `state`, and must signal
/// `host_wake` only after dropping `state` (and any `FastPipeGate`).
pub(crate) struct TtyOutput {
    kernel_id: usize,
    host_wake: Option<Arc<Event>>,
    state: Mutex<TtyOutputState>,
}

/// RAII cleanup for `TtyOutput::read_blocking` if waiting unwinds.
struct HostWaitGuard<'a>(&'a TtyOutput, bool);

impl Drop for HostWaitGuard<'_> {
    fn drop(&mut self) {
        if self.1 {
            let mut st = self.0.lock_state();
            st.host_waiters = st.host_waiters.saturating_sub(1);
            st.host_signaled = false;
        }
    }
}

#[derive(Default)]
struct TtyOutputState {
    buf: VecDeque<u8>,
    /// Cumulative bytes taken from `buf` so far: origin for `background` ranges.
    taken: u64,
    /// Parts of `buf` written by a non-foreground process group (`take_output_run`).
    background: VecDeque<std::ops::Range<u64>>,
    /// Cursor column tracked by output processing (Linux's `ldata->column`).
    column: usize,
    /// Column where the canonical line being edited started (`ECHO_OP_SET_CANON_COL`).
    canon_column: usize,
    /// Number of output arrivals (contributes to master `EPOLLET` arrivals).
    arrivals: u64,
    /// Mirrored BKL-owned flags checked by BKL-free `Fast::tty_write`.
    oflag: u32,
    iflag: u32,
    stopped: bool,
    echoes_pending: bool,
    fg: Option<Tid>,
    masters: usize,
    slaves: usize,
    hung_up: bool,
    slave_vhangup: u32,
    /// Host-console session lifecycle and wakeup coordination.
    console_attached: bool,
    console_ended: bool,
    console_closed: bool,
    host_waiters: usize,
    host_signaled: bool,
    guest_waiting: bool,
    meta_epoch: u64,
    cached_meta: Option<CachedConsoleMeta>,
    /// Coalesced 8-second-granularity mtime stamped by `Fast::tty_write`.
    fast_mtime_sec: Option<i64>,
}

impl TtyOutputState {
    fn new(termios: Termios) -> Self {
        Self {
            oflag: termios.oflag,
            iflag: termios.iflag,
            ..Self::default()
        }
    }

    fn cached_meta_if_current(
        &self,
        need_meta: bool,
        meta_epoch: &impl Fn() -> u64,
    ) -> Option<CachedConsoleMeta> {
        if !need_meta {
            return None;
        }
        let epoch = meta_epoch();
        (self.meta_epoch == epoch)
            .then_some(self.cached_meta)
            .flatten()
    }

    fn take_host_wake(&mut self, host_wake: &Option<Arc<Event>>) -> Option<Arc<Event>> {
        if self.host_waiters > 0 && !self.host_signaled {
            self.host_signaled = true;
            host_wake.clone()
        } else {
            None
        }
    }

    fn force_host_wake(&mut self, host_wake: &Option<Arc<Event>>) -> Option<Arc<Event>> {
        if self.host_waiters > 0 {
            self.host_signaled = true;
            host_wake.clone()
        } else {
            None
        }
    }

    fn processed_len(&self, oflag: u32, c: u8) -> usize {
        match c {
            _ if oflag & OPOST == 0 => 1,
            b'\n' if oflag & ONLCR != 0 => 2,
            b'\r' if oflag & ONOCR != 0 && self.column == 0 => 0,
            b'\t' if oflag & TABDLY == XTABS => 8 - self.column % 8,
            _ => 1,
        }
    }

    fn continuation(iflag: u32, c: u8) -> bool {
        iflag & IUTF8 != 0 && c & 0xc0 == 0x80
    }

    /// One byte of output (Linux's `do_output_char`), following the cursor column: with OPOST, NL
    /// becomes CR NL (ONLCR) and returns the carriage (ONLRET), CR is dropped at column 0 (ONOCR)
    /// or becomes NL (OCRNL), tabs expand to spaces (XTABS), and other printable characters go
    /// upper case (OLCUC); a UTF-8 continuation byte (IUTF8) takes no column, a control character
    /// none. Without OPOST it goes out as it is.
    fn output_char(&mut self, oflag: u32, iflag: u32, mut c: u8) {
        if oflag & OPOST == 0 {
            self.buf.push_back(c);
            return;
        }
        match c {
            b'\n' => {
                if oflag & ONLRET != 0 {
                    self.column = 0;
                }
                if oflag & ONLCR != 0 {
                    self.column = 0;
                    self.canon_column = 0;
                    self.buf.extend(b"\r\n");
                    return;
                }
                self.canon_column = self.column;
            }
            b'\r' => {
                if oflag & ONOCR != 0 && self.column == 0 {
                    return;
                }
                if oflag & OCRNL != 0 {
                    c = b'\n';
                    if oflag & ONLRET != 0 {
                        self.column = 0;
                        self.canon_column = 0;
                    }
                } else {
                    self.column = 0;
                    self.canon_column = 0;
                }
            }
            b'\t' => {
                let spaces = 8 - self.column % 8;
                self.column += spaces;
                if oflag & TABDLY == XTABS {
                    self.buf.extend(std::iter::repeat_n(b' ', spaces));
                    return;
                }
            }
            b'\x08' => self.column = self.column.saturating_sub(1),
            _ if !is_ctrl(c) => {
                if oflag & OLCUC != 0 {
                    c = to_upper(c);
                }
                if !Self::continuation(iflag, c) {
                    self.column += 1;
                }
            }
            _ => {}
        }
        self.buf.push_back(c);
    }

    fn write_output_inner(&mut self, data: &[u8], oflag: u32, iflag: u32) -> (usize, bool) {
        if oflag & OPOST == 0 {
            let n = data.len().min(OUTPUT_MAX.saturating_sub(self.buf.len()));
            if n > 0 {
                self.buf.extend(&data[..n]);
                self.arrivals += 1;
            }
            return (n, n > 0);
        }
        let before = self.buf.len();
        let consumed = if oflag & OLCUC == 0 {
            // Without OLCUC, printable ASCII (0x20..=0x7e) never translates, never counts as a
            // UTF-8 continuation byte, takes 1 output byte and 1 column, and leaves canon_column
            // untouched, so contiguous runs can be bulk-extended.
            let onlcr = oflag & ONLCR != 0;
            let mut consumed = 0;
            while consumed < data.len() {
                let room = OUTPUT_MAX.saturating_sub(self.buf.len());
                if room > 0 {
                    let scan = &data[consumed..consumed + (data.len() - consumed).min(room)];
                    let run = scan
                        .iter()
                        .position(|&b| !(0x20..0x7f).contains(&b))
                        .unwrap_or(scan.len());
                    if run > 0 {
                        self.buf.extend(&scan[..run]);
                        self.column += run;
                        consumed += run;
                        continue;
                    }
                }
                let c = data[consumed];
                if onlcr && c == b'\n' {
                    if room < 2 {
                        break;
                    }
                    self.column = 0;
                    self.canon_column = 0;
                    self.buf.extend(b"\r\n");
                    consumed += 1;
                    continue;
                }
                // Even when `room == 0`, zero-output bytes (e.g. CR dropped by ONOCR at col 0)
                // still have `processed_len(c) == 0` and must be consumed.
                if self.processed_len(oflag, c) > room {
                    break;
                }
                self.output_char(oflag, iflag, c);
                consumed += 1;
            }
            consumed
        } else {
            self.write_output_bytewise(data, oflag, iflag)
        };
        let produced = self.buf.len() > before;
        if produced {
            self.arrivals += 1;
        }
        (consumed, produced)
    }

    fn write_output_bytewise(&mut self, data: &[u8], oflag: u32, iflag: u32) -> usize {
        let mut consumed = 0;
        for &c in data {
            if self.processed_len(oflag, c) > OUTPUT_MAX.saturating_sub(self.buf.len()) {
                break;
            }
            self.output_char(oflag, iflag, c);
            consumed += 1;
        }
        consumed
    }

    /// Whether the entire `data` slice fits into `buf` without blocking under `(oflag, iflag)`
    /// (with `OLCUC` already excluded). Never mutates `self`.
    fn can_fit_all(&self, data: &[u8]) -> bool {
        let room = OUTPUT_MAX.saturating_sub(self.buf.len());
        if self.oflag & OPOST == 0 {
            return data.len() <= room;
        }
        let xtabs = self.oflag & TABDLY == XTABS;
        if !xtabs && data.len().saturating_mul(2) <= room {
            return true;
        }
        let mut need = 0usize;
        let mut col = self.column;
        let onlcr = self.oflag & ONLCR != 0;
        let onlret = self.oflag & ONLRET != 0;
        let onocr = self.oflag & ONOCR != 0;
        let ocrnl = self.oflag & OCRNL != 0;
        for &c in data {
            let add = match c {
                b'\n' => {
                    if onlret || onlcr {
                        col = 0;
                    }
                    if onlcr { 2 } else { 1 }
                }
                b'\r' => {
                    if onocr && col == 0 {
                        0
                    } else {
                        if !ocrnl || onlret {
                            col = 0;
                        }
                        1
                    }
                }
                b'\t' => {
                    let spaces = 8 - col % 8;
                    col += spaces;
                    if xtabs { spaces } else { 1 }
                }
                b'\x08' => {
                    col = col.saturating_sub(1);
                    1
                }
                _ if !is_ctrl(c) => {
                    if !Self::continuation(self.iflag, c) {
                        col += 1;
                    }
                    1
                }
                _ => 1,
            };
            need += add;
            if need > room {
                return false;
            }
        }
        true
    }

    fn take_output_vec(&mut self, max: usize) -> Vec<u8> {
        let n = max.min(self.buf.len());
        self.taken += n as u64;
        while self.background.front().is_some_and(|b| b.end <= self.taken) {
            self.background.pop_front();
        }
        self.buf.drain(..n).collect()
    }

    fn take_output_into(&mut self, dst: &mut [u8]) -> usize {
        let n = dst.len().min(self.buf.len());
        if n == 0 {
            return 0;
        }
        let (front, back) = self.buf.as_slices();
        let first = n.min(front.len());
        dst[..first].copy_from_slice(&front[..first]);
        if n > first {
            dst[first..n].copy_from_slice(&back[..n - first]);
        }
        self.buf.drain(..n);
        self.taken += n as u64;
        while self.background.front().is_some_and(|b| b.end <= self.taken) {
            self.background.pop_front();
        }
        n
    }

    fn run_limit(&self, max: usize) -> (usize, bool) {
        let (run, background) = match self.background.front() {
            Some(b) if b.start <= self.taken => (b.end - self.taken, true),
            Some(b) => (b.start - self.taken, false),
            None => (u64::MAX, false),
        };
        (
            max.min(usize::try_from(run).unwrap_or(usize::MAX)),
            background,
        )
    }

    #[cfg(test)]
    fn take_output_run_vec(&mut self, max: usize) -> (Vec<u8>, bool) {
        let (limit, background) = self.run_limit(max);
        (self.take_output_vec(limit), background)
    }

    fn take_output_run_into(&mut self, dst: &mut [u8]) -> (usize, bool) {
        let (limit, background) = self.run_limit(dst.len());
        (self.take_output_into(&mut dst[..limit]), background)
    }

    fn clip_background(&mut self) {
        let end = self.taken + self.buf.len() as u64;
        self.background.retain_mut(|b| {
            b.end = b.end.min(end);
            b.start < b.end
        });
    }
}

impl TtyOutput {
    fn new(termios: Termios, console: bool) -> Arc<Self> {
        let host_wake = console
            .then(|| Arc::new(Event::new().expect("cannot create an eventfd for the console")));
        Arc::new(Self {
            kernel_id: bkl_holder(),
            host_wake,
            state: Mutex::new(TtyOutputState::new(termios)),
        })
    }

    fn lock_state(&self) -> MutexGuard<'_, TtyOutputState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn is_console(&self) -> bool {
        self.host_wake.is_some()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock_state().buf.len()
    }

    pub(crate) fn mark_console_closed(&self) {
        let wake = {
            let mut st = self.lock_state();
            st.console_closed = true;
            st.force_host_wake(&self.host_wake)
        };
        if let Some(ev) = wake {
            ev.signal();
        }
    }

    #[cfg(any(debug_assertions, feature = "test-hooks"))]
    pub(crate) fn wake_host(&self) {
        let wake = self.lock_state().force_host_wake(&self.host_wake);
        if let Some(ev) = wake {
            ev.signal();
        }
    }

    pub(crate) fn update_cached_meta(&self, epoch: u64, meta: CachedConsoleMeta) {
        let mut st = self.lock_state();
        st.meta_epoch = epoch;
        st.cached_meta = Some(meta);
    }

    /// Lock-free host console read path used by `Machine::read_console*`. Copies directly into
    /// `buf` and waits on `host_wake` without acquiring the BKL.
    pub(crate) fn read_blocking(
        &self,
        buf: &mut [u8],
        run_mode: bool,
        need_meta: bool,
        deadline: Option<Instant>,
        meta_epoch: impl Fn() -> u64,
        is_shutting_down: impl Fn() -> bool,
    ) -> ConsoleDrain {
        let mut waited = false;
        loop {
            let mut st = self.lock_state();
            if waited {
                st.host_waiters = st.host_waiters.saturating_sub(1);
                st.host_signaled = false;
                waited = false;
            }
            if crate::bug::host_call_armed() {
                drop(st);
                crate::bug::trap(crate::bug::Trap::HostCall, crate::bug::HOST);
                continue;
            }
            if st.console_closed || is_shutting_down() {
                return ConsoleDrain::Closed;
            }
            if !st.buf.is_empty() && !buf.is_empty() {
                let (len, background) = if run_mode {
                    st.take_output_run_into(buf)
                } else {
                    (st.take_output_into(buf), false)
                };
                let wake_guest = std::mem::take(&mut st.guest_waiting);
                let meta = st.cached_meta_if_current(need_meta, &meta_epoch);
                // If another host reader is also parked and unread bytes remain, wake it too.
                let wake_other = if !st.buf.is_empty() {
                    st.take_host_wake(&self.host_wake)
                } else {
                    None
                };
                drop(st);
                if let Some(ev) = wake_other {
                    ev.signal();
                }
                return ConsoleDrain::Data {
                    len,
                    background,
                    meta,
                    wake_guest,
                };
            }
            if st.console_ended && st.buf.is_empty() {
                let meta = st.cached_meta_if_current(need_meta, &meta_epoch);
                let wake_other = st.force_host_wake(&self.host_wake);
                drop(st);
                if let Some(ev) = wake_other {
                    ev.signal();
                }
                return ConsoleDrain::Eof { meta };
            }
            let remaining = match deadline {
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return ConsoleDrain::Timeout;
                    }
                    Some(d - now)
                }
                None => None,
            };
            let Some(wake) = self.host_wake.as_ref() else {
                return ConsoleDrain::Closed;
            };
            st.host_waiters += 1;
            st.host_signaled = false;
            drop(st);
            let mut guard = HostWaitGuard(self, true);
            let woke = wake.wait(remaining).unwrap_or(true);
            if woke {
                wake.clear();
            }
            guard.1 = false;
            waited = true;
        }
    }

    /// BKL-free foreground slave write used by `syscall::fast`. Never blocks while holding
    /// `FastPipeGate`; falls back cleanly (`None`) on any contention, edge-case flag, background
    /// writer, or buffer-full condition without mutating state.
    pub(crate) fn try_fast_write(
        &self,
        gate: &FastPipeGate<'_>,
        pgid: Tid,
        born: u32,
        data: &[u8],
    ) -> Option<(usize, Option<Arc<Event>>)> {
        if self.kernel_id == 0 || self.kernel_id != gate.kernel_id() || data.is_empty() {
            return None;
        }
        let mut st = self.state.try_lock().ok()?;
        if st.masters == 0
            || st.hung_up
            || st.slave_vhangup != born
            || st.stopped
            || st.echoes_pending
            || st.fg.is_some_and(|fg| fg != pgid)
            || st.oflag & OLCUC != 0
            || !st.can_fit_all(data)
        {
            return None;
        }
        let (oflag, iflag) = (st.oflag, st.iflag);
        let (consumed, produced) = st.write_output_inner(data, oflag, iflag);
        debug_assert_eq!(consumed, data.len());
        let sec = wall_ns().div_euclid(NS);
        if st.fast_mtime_sec.is_none_or(|prev| (sec ^ prev) & !7 != 0) {
            st.fast_mtime_sec = Some(sec);
        }
        let wake = if produced {
            st.take_host_wake(&self.host_wake)
        } else {
            None
        };
        Some((consumed, wake))
    }
}

/// A PTY pair.
pub struct Tty {
    /// `/dev/pts/<index>`.
    pub index: u32,
    /// The devpts instance it is in (its device number, [`PtsOptions`]).
    pub fs: u64,
    pub termios: Termios,
    pub winsize: Winsize,
    /// Master writes the line discipline has not taken yet (Linux's flip buffer): taken as it
    /// gets room, when the slave reads or termios changes.
    unprocessed: VecDeque<InputByte>,
    /// Prefix of `unprocessed` already scanned for VSTART and VSTOP under IXON.
    lookahead: usize,
    /// The line being edited in canonical mode.
    editing: Vec<u8>,
    /// Lines completed in canonical mode and ready to be read.
    lines: VecDeque<Line>,
    /// Bytes ready to be read in non-canonical mode (and with EXTPROC).
    raw: VecDeque<u8>,
    /// Echoes not written to the output yet ([`Echo`]).
    echoes: Vec<Echo>,
    /// Output queue, cursor column, background ranges and host-console wakeup channel.
    output: Arc<TtyOutput>,
    /// The next character is entered literally (LNEXT).
    lnext: bool,
    /// An ECHOPRT erase (`\` and the erased characters) is open; the next character typed closes
    /// it with `/`.
    erasing: bool,
    /// Signals generated by input, for the caller to send to the foreground process group.
    signals: Vec<Signal>,
    /// The slave's output is stopped (^S or TCOOFF, Linux's `flow.stopped`): slave writes block
    /// and echoes wait.
    stopped: bool,
    /// The output was stopped by TCOOFF: ^Q cannot restart it, TCOON is needed (Linux's
    /// `flow.tco_stopped`).
    tco_stopped: bool,
    /// The master's output is stopped by TCOOFF: master writes wait until TCOON. The master's
    /// termios has no IXON, so only TCXONC can stop it.
    pub master_stopped: bool,
    /// The master is in packet mode (TIOCPKT): each read first returns a status byte ([`pkt`]),
    /// then data.
    pub packet: bool,
    /// Status not yet read in packet mode (Linux records it in the slave's `ctrl.pktstatus`).
    pub pktstatus: u8,
    /// The session that has it as controlling terminal.
    pub session: Option<Tid>,
    /// The foreground process group.
    pub fg: Option<Tid>,
    /// The numbers of open masters and slaves.
    pub masters: usize,
    pub slaves: usize,
    /// The slave has been opened and now all its ends are closed (Linux's `TTY_OTHER_CLOSED`):
    /// master reads are EIO and poll includes POLLHUP; cleared when a slave is opened again. A
    /// slave never opened does not count, and master reads block as usual.
    pub slave_closed: bool,
    /// TIOCEXCL on the slave and master respectively.
    pub exclusive: [bool; 2],
    /// Whether the slave is still locked (unlockpt).
    pub locked: bool,
    /// All masters are closed and it has been hung up (`syscall::tty::hang_up`): open slaves
    /// read 0, writes and ioctls are EIO, and poll is always ready with POLLERR and POLLHUP
    /// (Linux's `hung_up_tty_fops`).
    pub hung_up: bool,
    /// How many times the slave and master sides were hung up by vhangup or TIOCVHANGUP
    /// (`syscall::tty::vhangup`): files opened before that are hung up ([`Tty::hung`]), those
    /// opened later work as usual.
    pub vhangups: [u32; 2],
    /// This side has not been reopened since its hangup (Linux's `TTY_HUPPED`): hanging it up
    /// again does nothing.
    pub hupped: [bool; 2],
    /// The owner, group and mode of `/dev/pts/<index>`: opening ptmx takes them from the devpts
    /// instance's [`PtsOptions`] (`syscall::tty::new_pty`; without uid or gid options, the
    /// opener's fsuid and fsgid), and console terminals keep the default root:tty 0620; chown and
    /// chmod can change them, and the change lasts until the terminal is closed.
    pub owner: (u32, u32),
    pub mode: u32,
    /// Input arrivals (slave `EPOLLET`) and packet-status arrivals (added to `TtyOutput::arrivals`
    /// for master `EPOLLET`).
    pub arrivals: [u64; 2],
    /// The access, modification and status change times of `/dev/pts/<index>` (nanoseconds): the
    /// idle time of w and who comes from the access time ([`Tty::touch`]).
    pub atime_ns: i64,
    mtime_ns: i64,
    pub ctime_ns: i64,
}

impl Tty {
    /// Creates a PTY pair with neither end open yet.
    pub fn new(index: u32) -> Tty {
        Self::new_with_console(index, false)
    }

    /// Creates a host-console PTY pair with its own lock-free output wakeup channel.
    pub(crate) fn new_console(index: u32) -> Tty {
        Self::new_with_console(index, true)
    }

    fn new_with_console(index: u32, console: bool) -> Tty {
        let now = wall_ns();
        let fs = BOOT_PTS;
        let termios = Termios::default();
        Tty {
            index,
            termios,
            // All 0, as for a terminal newly allocated by Linux; the console sets it separately
            // once created (`terminal::open`)
            winsize: Winsize {
                rows: 0,
                cols: 0,
                xpixel: 0,
                ypixel: 0,
            },
            unprocessed: VecDeque::new(),
            lookahead: 0,
            editing: Vec::new(),
            lines: VecDeque::new(),
            raw: VecDeque::new(),
            echoes: Vec::new(),
            output: TtyOutput::new(termios, console),
            lnext: false,
            erasing: false,
            signals: Vec::new(),
            stopped: false,
            tco_stopped: false,
            master_stopped: false,
            packet: false,
            pktstatus: 0,
            session: None,
            fg: None,
            masters: 0,
            slaves: 0,
            slave_closed: false,
            exclusive: [false; 2],
            locked: true,
            hung_up: false,
            vhangups: [0; 2],
            hupped: [false; 2],
            owner: (0, TTY_GID),
            mode: 0o620,
            fs,
            arrivals: [0; 2],
            atime_ns: now,
            mtime_ns: now,
            ctime_ns: now,
        }
    }

    fn lock_output(&self) -> MutexGuard<'_, TtyOutputState> {
        self.output.lock_state()
    }

    pub(crate) fn output(&self) -> &Arc<TtyOutput> {
        &self.output
    }

    pub(crate) fn fast_output_weak(&self) -> SyncWeak<TtyOutput> {
        Arc::downgrade(&self.output)
    }

    pub(crate) fn is_console(&self) -> bool {
        self.output.is_console()
    }

    /// Updates `self.fg` and mirrors it into [`TtyOutput`].
    pub(crate) fn set_fg(&mut self, fg: Option<Tid>) {
        self.fg = fg;
        self.lock_output().fg = fg;
    }

    /// Updates `self.session` and `self.fg` and mirrors `fg` into [`TtyOutput`].
    pub(crate) fn set_session_fg(&mut self, session: Option<Tid>, fg: Option<Tid>) {
        self.session = session;
        self.set_fg(fg);
    }

    /// Updates host-console `attached` state and wakes any host reader if the session has ended.
    pub(crate) fn set_console_attached(&self, attached: bool) {
        let wake = {
            let mut st = self.lock_output();
            st.console_attached = attached;
            let ended = attached && st.slaves == 0;
            let newly_ended = ended && !st.console_ended;
            st.console_ended = ended;
            if newly_ended {
                st.force_host_wake(&self.output.host_wake)
            } else {
                None
            }
        };
        if let Some(ev) = wake {
            ev.signal();
        }
    }

    /// Marks the terminal hung up and clears `session`/`fg`, mirroring to [`TtyOutput`].
    pub(crate) fn mark_hung_up(&mut self) -> (Option<Tid>, Option<Tid>) {
        self.hung_up = true;
        let session = self.session.take();
        let fg = self.fg.take();
        let mut st = self.lock_output();
        st.hung_up = true;
        st.fg = None;
        (session, fg)
    }

    /// Advances the `vhangup` generation for `master` or slave and mirrors slave `vhangup` to
    /// [`TtyOutput`].
    pub(crate) fn bump_vhangup(&mut self, master: bool) {
        let side = master as usize;
        self.vhangups[side] = self.vhangups[side].wrapping_add(1);
        if !master {
            self.lock_output().slave_vhangup = self.vhangups[0];
        }
    }

    // ---- Input: master writes through the line discipline ----

    /// How many more bytes master writes can hand over now: they wait for the line discipline in
    /// [`Tty::unprocessed`]. None while TCOOFF stops the master's output.
    pub fn input_room(&self) -> usize {
        if self.master_stopped {
            return 0;
        }
        UNPROCESSED_MAX.saturating_sub(self.unprocessed.len())
    }

    /// A master write (input from the terminal); returns the signals to send to the foreground
    /// process group. The caller keeps `data` within [`Tty::input_room`].
    pub fn write_input(&mut self, data: &[u8]) -> Vec<Signal> {
        self.unprocessed.extend(data.iter().map(|&byte| InputByte {
            byte,
            flow_handled: false,
        }));
        self.process_input();
        self.take_signals()
    }

    /// TIOCSTI on the slave: the byte goes to the line discipline directly, ahead of input not
    /// taken yet, and is dropped when there is no room (Linux's `tiocsti` calls `receive_buf`).
    pub fn inject_input(&mut self, c: u8) -> Vec<Signal> {
        if self.ldisc_room() > 0 {
            self.input_char(c, false);
            self.commit_echoes();
            self.arrivals[0] += 1;
        }
        self.take_signals()
    }

    /// The end of file the host console sends when its input has ended and the program has read
    /// everything before it (`terminal::send_eof`): VEOF, as util-linux's script sends it. With
    /// nothing being edited in canonical mode it is an empty line ended by VEOF, which reads as end
    /// of file; marked so that if the program leaves canonical mode before reading it, it arrives
    /// as the VEOF character, which a shell's line editor takes as end of file. Linux would leave a
    /// NUL there instead, which the line editor inserts into its line (script has that problem).
    /// Otherwise it is VEOF typed as input. Nothing when VEOF is disabled.
    pub fn inject_eof(&mut self) -> Vec<Signal> {
        let eof = self.termios.cc[VEOF];
        if eof == 0 {
            return Vec::new();
        }
        if self.canonical() && self.editing.is_empty() && self.unprocessed.is_empty() {
            self.lines.push_back(Line {
                data: Vec::new(),
                eof: true,
                injected: true,
            });
            self.arrivals[0] += 1;
            return Vec::new();
        }
        self.write_input(&[eof])
    }

    /// Takes the signals input has generated since the last call (also by input taken when the
    /// slave read or termios changed).
    pub fn take_signals(&mut self) -> Vec<Signal> {
        std::mem::take(&mut self.signals)
    }

    /// Whether input is waiting for the slave: readable now, or not taken by the line discipline
    /// yet.
    pub fn input_pending(&self) -> bool {
        self.readable() || !self.unprocessed.is_empty()
    }

    /// Hands as much unprocessed input to the line discipline as it has room for, then commits the
    /// echoes (Linux's `flush_to_ldisc` into `n_tty_receive_buf`).
    fn process_input(&mut self) {
        let mut taken = false;
        while !self.unprocessed.is_empty() && self.ldisc_room() > 0 {
            let input = self.unprocessed.pop_front().unwrap();
            self.lookahead = self.lookahead.saturating_sub(1);
            self.input_char(input.byte, input.flow_handled);
            taken = true;
        }
        self.commit_echoes();
        // Linux scans the raw flip-buffer bytes that could not enter the line discipline.
        // Keep them for quoting, input mapping and the termios in effect when room opens up.
        if self.termios.i(IXON) {
            for i in self.lookahead..self.unprocessed.len() {
                let c = self.unprocessed[i].byte;
                if self.flow_char(c, false) {
                    self.unprocessed[i].flow_handled = true;
                }
            }
            self.lookahead = self.unprocessed.len();
        }
        if taken {
            self.arrivals[0] += 1;
        }
    }

    /// Room in the line discipline's buffer (Linux's `n_tty_receive_buf_common`): one byte stays
    /// free; in canonical mode with no complete line one byte is always taken, so a full line
    /// still lets its terminator or an erase through (other characters are dropped).
    fn ldisc_room(&self) -> usize {
        let free = INPUT_MAX.saturating_sub(self.pending_input());
        // n_tty allows for a three-byte parity mark before reserving its last slot.
        let slots = if self.termios.i(PARMRK) {
            free.div_ceil(3)
        } else {
            free
        };
        let room = slots.saturating_sub(1);
        if room == 0 && self.canonical() && self.lines.is_empty() {
            1
        } else {
            room
        }
    }

    /// Bytes in the line discipline's buffer, counting a VEOF kept at the end of a line.
    fn pending_input(&self) -> usize {
        let lines: usize = self
            .lines
            .iter()
            .map(|l| l.data.len() + l.eof as usize)
            .sum();
        self.editing.len() + lines + self.raw.len()
    }

    /// One byte of input (Linux's `n_tty_receive_buf_standard`): ISTRIP and IUCLC first; after
    /// VLNEXT the byte is literal, with EXTPROC it is queued as it is, and otherwise characters
    /// that may be special ([`Tty::special`]) are told apart from ordinary ones.
    fn input_char(&mut self, c: u8, flow_handled: bool) {
        let t = self.termios;
        let c = if t.i(ISTRIP) { c & 0x7f } else { c };
        let c = if t.i(IUCLC) && t.l(IEXTEN) {
            to_lower(c)
        } else {
            c
        };
        if std::mem::take(&mut self.lnext) {
            self.receive(c);
        } else if t.l(EXTPROC) {
            self.raw.push_back(c);
        } else if self.special(c) {
            self.receive_special(c, flow_handled);
        } else {
            self.receive(c);
        }
    }

    /// Whether `c` may need special handling under the current termios (Linux's `char_map`):
    /// CR and NL when translated, the editing and line-end characters in canonical mode, the flow
    /// control characters with IXON and the signal characters with ISIG. NUL never is.
    fn special(&self, c: u8) -> bool {
        let t = &self.termios;
        let any = |which: &[usize]| which.iter().any(|&i| t.cc[i] == c);
        c != 0
            && (c == b'\r' && (t.i(IGNCR) || t.i(ICRNL))
                || c == b'\n' && t.i(INLCR)
                || t.l(ICANON)
                    && (c == b'\n'
                        || any(&[VERASE, VKILL, VEOF, VEOL])
                        || t.l(IEXTEN)
                            && (any(&[VWERASE, VLNEXT, VEOL2]) || t.l(ECHO) && any(&[VREPRINT])))
                || t.i(IXON) && any(&[VSTART, VSTOP])
                || t.l(ISIG) && any(&[VINTR, VQUIT, VSUSP]))
    }

    /// Handles IXANY, echo and queueing for an ordinary character (Linux's `n_tty_receive_char`).
    /// With ECHO, even a character discarded on canonical overflow is echoed.
    fn receive(&mut self, c: u8) {
        self.restart_on_any();
        if self.termios.l(ECHO) {
            self.finish_erasing();
            self.mark_line_start();
            self.echo_char(c);
        }
        self.put(c);
    }

    /// A character that may be special (Linux's `n_tty_receive_char_special`), in this order: flow
    /// control (IXON), signal characters (ISIG), IXANY, CR and NL translation, then in canonical
    /// mode erasing, VLNEXT, VREPRINT and the line ends. Remaining characters follow ordinary
    /// queue limits. When echoed, a newline is shown as itself even with ECHOCTL.
    fn receive_special(&mut self, mut c: u8, flow_handled: bool) {
        let t = self.termios;
        if t.i(IXON) && self.flow_char(c, flow_handled) {
            return;
        }
        if t.l(ISIG) {
            let sig = [
                (VINTR, Signal::INT),
                (VQUIT, Signal::QUIT),
                (VSUSP, Signal::TSTP),
            ]
            .into_iter()
            .find(|&(i, _)| t.is(c, i));
            if let Some((_, sig)) = sig {
                self.signal_char(sig, c);
                return;
            }
        }
        self.restart_on_any();
        if c == b'\r' {
            if t.i(IGNCR) {
                return;
            }
            if t.i(ICRNL) {
                c = b'\n';
            }
        } else if c == b'\n' && t.i(INLCR) {
            c = b'\r';
        }
        if t.l(ICANON) {
            if t.is(c, VERASE) || t.is(c, VKILL) || t.l(IEXTEN) && t.is(c, VWERASE) {
                self.erase(c);
                return;
            }
            if t.l(IEXTEN) && t.is(c, VLNEXT) {
                self.lnext = true;
                if t.l(ECHO) {
                    self.finish_erasing();
                    if t.l(ECHOCTL) {
                        self.echoes.extend([Echo::Char(b'^'), Echo::Char(b'\x08')]);
                    }
                }
                return;
            }
            if t.l(IEXTEN) && t.l(ECHO) && t.is(c, VREPRINT) {
                self.finish_erasing();
                self.echo_char(c);
                self.echoes.push(Echo::Char(b'\n'));
                for b in self.editing.clone() {
                    self.echo_char(b);
                }
                return;
            }
            if c == b'\n' {
                if t.l(ECHO) || t.l(ECHONL) {
                    self.echoes.push(Echo::Char(b'\n'));
                }
                self.end_line(Some(c));
                return;
            }
            if t.is(c, VEOF) {
                self.end_line(None);
                return;
            }
            // VEOL and VEOL2 are echoed like ordinary characters, without closing an ECHOPRT
            // erase
            if t.is(c, VEOL) || t.l(IEXTEN) && t.is(c, VEOL2) {
                if t.l(ECHO) {
                    self.mark_line_start();
                    self.echo_char(c);
                }
                if c == 0xff && t.i(PARMRK) {
                    self.editing.push(c);
                }
                self.end_line(Some(c));
                return;
            }
        }
        if t.l(ECHO) {
            self.finish_erasing();
            if c == b'\n' {
                self.echoes.push(Echo::Char(b'\n'));
            } else {
                self.mark_line_start();
                self.echo_char(c);
            }
        }
        self.put(c);
    }

    /// A signal character (Linux's `n_tty_receive_signal_char` and `isig`): unless NOFLSH, the
    /// echoes not written yet, the output the master has not read and the input are discarded
    /// (reported in packet mode); output stopped by ^S restarts (IXON); the character is echoed.
    ///
    /// Linux drops only the output the master side has not taken from the PTY's buffer yet, which
    /// a workqueue moves on asynchronously; a signal character typed right after other input
    /// catches its echoes still there, as the recorded scenarios show, so all unread output goes.
    fn signal_char(&mut self, sig: Signal, c: u8) {
        self.signals.push(sig);
        if !self.termios.l(NOFLSH) {
            if !self.echoes.is_empty() {
                self.echoes.clear();
                self.lock_output().echoes_pending = false;
            }
            self.clear_output();
            self.flush_input();
            self.report_flush(true, true);
        }
        if self.termios.i(IXON) {
            self.start();
        }
        if self.termios.l(ECHO) {
            self.echo_char(c);
        }
    }

    /// IXANY: any character restarts output stopped by ^S.
    fn restart_on_any(&mut self) {
        if self.termios.i(IXON) && self.termios.i(IXANY) {
            self.start();
        }
    }

    /// Recognizes a flow character under IXON. Lookahead acts on the raw byte once, and
    /// normal input processing consumes a matching special character when the slave makes room.
    fn flow_char(&mut self, c: u8, flow_handled: bool) -> bool {
        if self.termios.is(c, VSTART) {
            if !flow_handled {
                self.start();
            }
        } else if self.termios.is(c, VSTOP) {
            if !flow_handled {
                self.stop();
            }
        } else {
            return false;
        }
        true
    }

    /// Queues `c` (Linux's `put_tty_queue`): to the line being edited in canonical mode, readable
    /// at once otherwise; with PARMRK a 0xff is queued twice.
    fn put(&mut self, c: u8) {
        let n = if c == 0xff && self.termios.i(PARMRK) {
            2
        } else {
            1
        };
        if self.canonical() {
            // Canonical overflow still echoes normally. Store only the bytes that fit
            // before the terminator, including a partial PARMRK pair at the boundary.
            let room = (INPUT_MAX - 1).saturating_sub(self.editing.len());
            self.editing.extend(std::iter::repeat_n(c, n.min(room)));
        } else {
            self.raw.extend(std::iter::repeat_n(c, n));
        }
    }

    /// Completes the canonical line, ended by `end` (kept in the line) or by VEOF (None).
    fn end_line(&mut self, end: Option<u8>) {
        let mut data = std::mem::take(&mut self.editing);
        data.extend(end);
        self.lines.push_back(Line {
            data,
            eof: end.is_none(),
            injected: false,
        });
    }

    /// Erases from the line being edited (Linux's `eraser`), with the matching echo: one character
    /// for VERASE, a word for VWERASE (back over one run of letters, digits and underscores, Latin-1
    /// included, after any other characters: BSD's ALTWERASE), the whole line for VKILL. With IUTF8
    /// a character is all its bytes, and a stray continuation byte is not erased. VKILL without
    /// ECHO, or without all of ECHOK, ECHOKE and ECHOE, empties the line at once and echoes the
    /// character itself (and a newline with ECHOK).
    fn erase(&mut self, c: u8) {
        #[derive(PartialEq)]
        enum Kind {
            Char,
            Word,
            Line,
        }
        let t = self.termios;
        if self.editing.is_empty() {
            return;
        }
        let kind = if t.cc[VERASE] == c {
            Kind::Char
        } else if t.cc[VWERASE] == c {
            Kind::Word
        } else {
            if !t.l(ECHO) {
                self.editing.clear();
                return;
            }
            if !t.l(ECHOK) || !t.l(ECHOKE) || !t.l(ECHOE) {
                self.editing.clear();
                self.finish_erasing();
                self.echo_char(t.cc[VKILL]);
                if t.l(ECHOK) {
                    self.echoes.push(Echo::Char(b'\n'));
                }
                return;
            }
            Kind::Line
        };
        let mut seen_alnums = 0;
        while !self.editing.is_empty() {
            let mut head = self.editing.len() - 1;
            while head > 0 && self.continuation(self.editing[head]) {
                head -= 1;
            }
            let first = self.editing[head];
            if self.continuation(first) {
                break;
            }
            if kind == Kind::Word {
                if is_alnum(first) || first == b'_' {
                    seen_alnums += 1;
                } else if seen_alnums > 0 {
                    break;
                }
            }
            let erased = self.editing.split_off(head);
            if t.l(ECHO) {
                self.echo_erased(&erased, kind == Kind::Char);
            }
            if kind == Kind::Char {
                break;
            }
        }
        if self.editing.is_empty() && t.l(ECHO) {
            self.finish_erasing();
        }
    }

    /// The echo for an erased character (all its bytes in `erased`): with ECHOPRT the character
    /// itself after an opening `\`; for a single VERASE without ECHOE the erase character; for a
    /// tab, backspaces back to where it started; otherwise a backspace-space-backspace for each
    /// column it took (none for a control character echoed without ECHOCTL).
    fn echo_erased(&mut self, erased: &[u8], single: bool) {
        let t = self.termios;
        let c = erased[0];
        if t.l(ECHOPRT) {
            if !self.erasing {
                self.echoes.push(Echo::Char(b'\\'));
                self.erasing = true;
            }
            self.echo_char(c);
            for &b in &erased[1..] {
                self.echoes.extend([Echo::Char(b), Echo::MoveBackColumn]);
            }
        } else if single && !t.l(ECHOE) {
            self.echo_char(t.cc[VERASE]);
        } else if c == b'\t' {
            let (mut columns, mut after_tab) = (0, false);
            for &b in self.editing.iter().rev() {
                if b == b'\t' {
                    after_tab = true;
                    break;
                }
                if is_ctrl(b) {
                    columns += if t.l(ECHOCTL) { 2 } else { 0 };
                } else if !self.continuation(b) {
                    columns += 1;
                }
            }
            self.echoes.push(Echo::EraseTab { columns, after_tab });
        } else {
            let width = match (is_ctrl(c), t.l(ECHOCTL)) {
                (true, true) => 2,
                (true, false) => 0,
                (false, _) => 1,
            };
            for _ in 0..width {
                self.echoes
                    .extend([Echo::Char(b'\x08'), Echo::Char(b' '), Echo::Char(b'\x08')]);
            }
        }
    }

    /// Echoes `c` (Linux's `echo_char`): with ECHOCTL a control character other than tab shows as
    /// `^X`.
    fn echo_char(&mut self, c: u8) {
        let echo = if self.termios.l(ECHOCTL) && is_ctrl(c) && c != b'\t' {
            Echo::Ctrl(c)
        } else {
            Echo::Char(c)
        };
        self.echoes.push(echo);
    }

    /// Closes an open ECHOPRT erase with `/`.
    fn finish_erasing(&mut self) {
        if std::mem::take(&mut self.erasing) {
            self.echoes.push(Echo::Char(b'/'));
        }
    }

    /// Before echoing the first character of a canonical line: the line starts at the column the
    /// cursor will then be at.
    fn mark_line_start(&mut self) {
        if self.canonical() && self.editing.is_empty() {
            self.echoes.push(Echo::SetCanonColumn);
        }
    }

    /// Writes the waiting echoes to the output unless output is stopped (Linux's
    /// `process_echoes`). Returns whether any output bytes were produced.
    fn commit_echoes(&mut self) -> bool {
        // n_tty's echo buffer holds 4096 bytes and drops the oldest echoes when full
        if self.echoes.len() > ECHO_MAX {
            self.echoes.drain(..self.echoes.len() - ECHO_MAX);
        }
        if self.stopped || self.echoes.is_empty() {
            if !self.echoes.is_empty() {
                self.lock_output().echoes_pending = true;
            }
            return false;
        }
        // __process_echoes: echoes go out only while the output queue has room for each whole;
        // the rest wait for the next commit
        let (oflag, iflag) = (self.termios.oflag, self.termios.iflag);
        let (produced, wake) = {
            let mut st = self.output.lock_state();
            let before = st.buf.len();
            let mut done = 0;
            while let Some(&echo) = self.echoes.get(done) {
                let need = match echo {
                    Echo::Char(0xff) => 1,
                    Echo::Char(c) => st.processed_len(oflag, c),
                    Echo::Ctrl(_) => 2,
                    Echo::EraseTab { columns, after_tab } => {
                        let columns = columns + if after_tab { 0 } else { st.canon_column };
                        8 - columns % 8
                    }
                    Echo::SetCanonColumn | Echo::MoveBackColumn => 0,
                };
                if need > OUTPUT_MAX.saturating_sub(st.buf.len()) {
                    break;
                }
                done += 1;
                match echo {
                    Echo::Char(0xff) => {
                        st.buf.push_back(0xff);
                        st.column += 1;
                    }
                    Echo::Char(c) => st.output_char(oflag, iflag, c),
                    Echo::Ctrl(c) => {
                        st.buf.extend([b'^', c ^ 0x40]);
                        st.column += 2;
                    }
                    Echo::EraseTab { columns, after_tab } => {
                        let columns = columns + if after_tab { 0 } else { st.canon_column };
                        for _ in 0..8 - columns % 8 {
                            st.buf.push_back(b'\x08');
                            st.column = st.column.saturating_sub(1);
                        }
                    }
                    Echo::SetCanonColumn => st.canon_column = st.column,
                    Echo::MoveBackColumn => st.column = st.column.saturating_sub(1),
                }
            }
            self.echoes.drain(..done);
            st.echoes_pending = !self.echoes.is_empty();
            let produced = st.buf.len() != before;
            let wake = if done > 0 {
                st.arrivals += 1;
                st.take_host_wake(&self.output.host_wake)
            } else {
                None
            };
            (produced, wake)
        };
        if let Some(ev) = wake {
            ev.signal();
        }
        produced
    }

    // ---- Slave reads ----

    /// Whether the slave has data to read now (in canonical mode a complete line is needed).
    pub fn readable(&self) -> bool {
        if self.canonical() {
            !self.lines.is_empty()
        } else {
            !self.raw.is_empty()
        }
    }

    /// Whether poll reports the slave readable (Linux's `input_available_p` for poll): in
    /// non-canonical mode with VTIME 0 and VMIN above 0, only once VMIN bytes have arrived, the
    /// amount a blocking read waits for; otherwise as [`readable`](Self::readable).
    pub fn poll_readable(&self) -> bool {
        let (vmin, vtime) = (self.termios.cc[VMIN] as usize, self.termios.cc[VTIME]);
        if self.canonical() || vtime != 0 || vmin == 0 {
            self.readable()
        } else {
            self.raw.len() >= vmin
        }
    }

    /// The number of bytes that have arrived in non-canonical mode (for VMIN).
    pub fn raw_len(&self) -> usize {
        self.raw.len()
    }

    /// One slave read: at most one line in canonical mode, returning 0 at EOF. Returns None when
    /// there is no data. The room it makes lets waiting input in ([`Tty::take_signals`]).
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        let n = if self.canonical() {
            let line = self.lines.front_mut()?;
            let n = buf.len().min(line.data.len());
            buf[..n].copy_from_slice(&line.data[..n]);
            line.data.drain(..n);
            // The VEOF ending a line goes with the last of its data when the buffer has room for
            // it too (Linux's `canon_copy_from_read_buf`); otherwise the next read returns 0
            if line.data.is_empty() && (!line.eof || n < buf.len()) {
                self.lines.pop_front();
            }
            n
        } else {
            if self.raw.is_empty() {
                return None;
            }
            let n = buf.len().min(self.raw.len());
            for (d, s) in buf.iter_mut().zip(self.raw.drain(..n)) {
                *d = s;
            }
            n
        };
        self.process_input();
        Some(n)
    }

    // ---- Output: slave writes ----

    /// How many more bytes the output queue can take: none while output is stopped (Linux's
    /// `pty_write_room`).
    #[cfg(test)]
    pub fn output_room(&self) -> usize {
        if self.stopped {
            return 0;
        }
        OUTPUT_MAX.saturating_sub(self.lock_output().buf.len())
    }

    /// Like [`Tty::output_room`], and atomically marks `guest_waiting` when the output queue is
    /// full so a host console drain wakes `poll`/`epoll` waiters expecting `POLLOUT`.
    pub(crate) fn output_room_watch(&self) -> usize {
        if self.stopped {
            return 0;
        }
        let mut st = self.lock_output();
        let room = OUTPUT_MAX.saturating_sub(st.buf.len());
        if room == 0 {
            st.guest_waiting = true;
        }
        room
    }

    /// Before a slave write's data: echoes still waiting for room go out first, as
    /// `n_tty_write` starts with `process_echoes`. Whether any output was added.
    pub fn echoes_before_write(&mut self) -> bool {
        if self.echoes.is_empty() || self.stopped {
            return false;
        }
        self.commit_echoes()
    }

    /// A slave write: goes through output processing into the output queue while each byte's
    /// expanded output (e.g. `ONLCR` or `XTABS`) fits within [`OUTPUT_MAX`]. Returns how many
    /// input bytes were consumed.
    pub fn write_output(&mut self, data: &[u8]) -> usize {
        self.write_output_with(data, false)
    }

    /// A slave write by a process group that is not the terminal's foreground one: as
    /// [`Tty::write_output`], and remembers which bytes of the output queue it added.
    pub fn write_background(&mut self, data: &[u8]) -> usize {
        self.write_output_with(data, true)
    }

    fn write_output_with(&mut self, data: &[u8], background: bool) -> usize {
        if self.stopped {
            return 0;
        }
        let (oflag, iflag) = (self.termios.oflag, self.termios.iflag);
        let (consumed, wake) = {
            let mut st = self.lock_output();
            let from = st.taken + st.buf.len() as u64;
            let (consumed, produced) = st.write_output_inner(data, oflag, iflag);
            if background {
                let to = st.taken + st.buf.len() as u64;
                match st.background.back_mut() {
                    Some(last) if last.end == from => last.end = to,
                    _ if to > from => st.background.push_back(from..to),
                    _ => {}
                }
            }
            if consumed < data.len() {
                st.guest_waiting = true;
            }
            let wake = if produced {
                st.take_host_wake(&self.output.host_wake)
            } else {
                None
            };
            (consumed, wake)
        };
        if let Some(ev) = wake {
            ev.signal();
        }
        consumed
    }

    /// Whether `c` is a UTF-8 continuation byte, which IUTF8 treats as part of the character before.
    fn continuation(&self, c: u8) -> bool {
        TtyOutputState::continuation(self.termios.iflag, c)
    }

    // ---- Master reads ----

    /// The status byte one master read returns in packet mode; takes it.
    pub fn take_pktstatus(&mut self) -> Option<u8> {
        if self.packet && self.pktstatus != 0 {
            Some(std::mem::take(&mut self.pktstatus))
        } else {
            None
        }
    }

    /// Whether the master has output to read.
    pub fn has_output(&self) -> bool {
        !self.lock_output().buf.is_empty()
    }

    /// One master read: takes output.
    pub fn take_output(&mut self, max: usize) -> Vec<u8> {
        let mut st = self.lock_output();
        let out = st.take_output_vec(max);
        if !out.is_empty() {
            st.guest_waiting = false;
        }
        out
    }

    /// One read by the host console: takes output up to where its writer changes between the
    /// foreground process group (or the line discipline's echo) and another, and says whether
    /// another wrote it, so the app's terminal can tell a background job's output at the shell's
    /// prompt from the shell's own (the android/vtcore map).
    #[cfg(test)]
    pub fn take_output_run(&mut self, max: usize) -> (Vec<u8>, bool) {
        let mut st = self.lock_output();
        let (out, background) = st.take_output_run_vec(max);
        if !out.is_empty() {
            st.guest_waiting = false;
        }
        (out, background)
    }

    // ---- ioctl helpers ----

    /// Changes termios; returns the signals generated by input it lets in. The address bit stays
    /// (Linux's `tty_set_termios`), and a PTY is always 8 bits, without parity, with the receiver
    /// enabled (`pty_set_termios`). As Linux's `n_tty_set_termios` does: switching ICANON or EXTPROC
    /// ends LNEXT and an ECHOPRT erase, and input already queued changes queue: from canonical
    /// mode the lines become raw data, a VEOF in it a NUL (the host console's end of file the VEOF
    /// character instead, [`Tty::inject_eof`]); into canonical mode all of it becomes
    /// one line, readable at once, with a final NUL taken as its VEOF. Clearing IXON restarts
    /// output that ^S stopped.
    pub fn set_termios(&mut self, mut t: Termios) -> Vec<Signal> {
        t.cflag ^= (t.cflag ^ self.termios.cflag) & ADDRB;
        t.cflag = t.cflag & !(CSIZE | PARENB) | CS8 | CREAD;
        // In packet mode report ^S/^Q flow control being switched, and with EXTPROC report that
        // termios changed (`pty_set_termios`)
        let flow = |t: &Termios| t.i(IXON) && t.cc[VSTOP] == 0o23 && t.cc[VSTART] == 0o21;
        let (old_flow, new_flow) = (flow(&self.termios), flow(&t));
        let extproc = (self.termios.lflag | t.lflag) & EXTPROC != 0;
        if old_flow != new_flow {
            let set = if new_flow { pkt::DOSTOP } else { pkt::NOSTOP };
            self.report(set, pkt::DOSTOP | pkt::NOSTOP);
        }
        if extproc {
            self.report(pkt::IOCTL, 0);
        }
        let (old, was) = (self.termios, self.canonical());
        self.termios = t;
        {
            let mut st = self.lock_output();
            st.oflag = t.oflag;
            st.iflag = t.iflag;
        }
        if (old.lflag ^ t.lflag) & (ICANON | EXTPROC) != 0 {
            self.lnext = false;
            self.erasing = false;
        }
        match (was, self.canonical()) {
            (true, false) => {
                for line in std::mem::take(&mut self.lines) {
                    self.raw.extend(line.data);
                    if line.eof {
                        self.raw
                            .push_back(if line.injected { old.cc[VEOF] } else { 0 });
                    }
                }
                self.raw.extend(self.editing.drain(..));
            }
            (false, true) if !self.raw.is_empty() => {
                let mut data: Vec<u8> = self.raw.drain(..).collect();
                let eof = data.last() == Some(&0);
                if eof {
                    data.pop();
                }
                self.lines.push_back(Line {
                    data,
                    eof,
                    injected: false,
                });
            }
            _ => {}
        }
        if old.i(IXON) && !t.i(IXON) {
            self.start();
        }
        self.process_input();
        self.take_signals()
    }

    /// Flushes the line discipline's input (TCIFLUSH, TCSETSF, signal characters; Linux's
    /// `n_tty_flush_buffer`) and an open ECHOPRT erase. Input not taken by the line discipline yet
    /// stays ([`Tty::discard_unprocessed`]).
    pub fn flush_input(&mut self) {
        self.editing.clear();
        self.lines.clear();
        self.raw.clear();
        self.erasing = false;
    }

    /// Discards master writes not taken by the line discipline yet (TCIFLUSH on the slave, TCOFLUSH
    /// on the master: Linux's `tty_buffer_flush` of the slave's flip buffer).
    pub fn discard_unprocessed(&mut self) {
        self.unprocessed.clear();
        self.lookahead = 0;
    }

    /// TCOFLUSH on the slave (Linux's `pty_flush_buffer`): drops only the output the master side
    /// has not taken yet ([`PASSED_ON`]).
    pub fn flush_output(&mut self) {
        let mut st = self.lock_output();
        st.buf.truncate(PASSED_ON);
        st.clip_background();
    }

    /// TCIFLUSH on the master, a hangup of the master side and signal characters: all output the
    /// master has not read.
    pub fn clear_output(&mut self) {
        let mut st = self.lock_output();
        st.buf.clear();
        st.clip_background();
    }

    /// In packet mode, reports a flush on the slave side (Linux's `n_tty_packet_mode_flush` for
    /// input, `pty_flush_buffer` for output). Flushes on the master side are not reported.
    pub fn report_flush(&mut self, input: bool, output: bool) {
        let set = if input { pkt::FLUSHREAD } else { 0 } | if output { pkt::FLUSHWRITE } else { 0 };
        if set != 0 {
            self.report(set, 0);
        }
    }

    /// TCOOFF on the slave.
    pub fn stop_output(&mut self) {
        if !self.tco_stopped {
            self.tco_stopped = true;
            self.stop();
        }
    }

    /// TCOON on the slave: output stopped by ^S restarts too.
    pub fn start_output(&mut self) {
        if self.tco_stopped {
            self.tco_stopped = false;
        }
        self.start();
    }

    /// Stops the slave's output (^S, Linux's `__stop_tty`; `pty_stop` reports STOP).
    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.lock_output().stopped = true;
            self.report(pkt::STOP, pkt::START);
        }
    }

    /// Restarts the slave's output (^Q, IXANY, signal characters, clearing IXON; Linux's
    /// `__start_tty`, `pty_start` reports START) and writes the echoes that waited; output stopped
    /// by TCOOFF is left alone.
    fn start(&mut self) {
        if self.stopped && !self.tco_stopped {
            self.stopped = false;
            self.lock_output().stopped = false;
            self.report(pkt::START, pkt::STOP);
            self.commit_echoes();
        }
    }

    /// TCIOFF and TCION on the slave send the STOP or START character to the master (Linux's
    /// `tty_send_xchar`): output stopped by ^S restarts for that one character and stops again
    /// (reported in packet mode); while TCOOFF holds it the character is lost.
    pub fn send_xchar(&mut self, c: u8) {
        // A full output queue drops it (pty_write takes what fits)
        if self.tco_stopped {
            return;
        }
        let wake = {
            let mut st = self.lock_output();
            if st.buf.len() >= OUTPUT_MAX {
                return;
            }
            st.buf.push_back(c);
            st.arrivals += 1;
            st.take_host_wake(&self.output.host_wake)
        };
        if self.stopped {
            self.report(pkt::STOP, pkt::START);
        }
        if let Some(ev) = wake {
            ev.signal();
        }
    }

    /// TIOCSTI on the master: the byte is added to what the master reads (Linux's `tiocsti` feeds
    /// the master's own line discipline).
    pub fn inject_output(&mut self, c: u8) {
        let wake = {
            let mut st = self.lock_output();
            st.buf.push_back(c);
            st.arrivals += 1;
            st.take_host_wake(&self.output.host_wake)
        };
        if let Some(ev) = wake {
            ev.signal();
        }
    }

    /// In packet mode, records status `set` and removes `clear`, which makes the master's readers
    /// ready (Linux records it only when the master is in packet mode).
    fn report(&mut self, set: u8, clear: u8) {
        if self.packet {
            self.pktstatus = self.pktstatus & !clear | set;
            self.arrivals[1] += 1;
        }
    }

    // ---- Accessors ----

    /// The number of readable bytes in the input queue (FIONREAD), without the VEOF ending a line.
    pub fn input_len(&self) -> usize {
        if self.canonical() {
            self.lines.iter().map(|l| l.data.len()).sum()
        } else {
            self.raw.len()
        }
    }

    /// Bytes taken by the master's line discipline (master FIONREAD excludes packet headers).
    pub fn master_readable_len(&self) -> usize {
        self.lock_output().buf.len().min(PASSED_ON)
    }

    /// Arrival counter for `EPOLLET` (`master`: output + packet status; slave: input).
    pub fn arrivals_of(&self, master: bool) -> u64 {
        if master {
            self.arrivals[1] + self.lock_output().arrivals
        } else {
            self.arrivals[0]
        }
    }

    /// Effective modification time of `/dev/pts/<index>`, folding in any coalesced 8-second
    /// timestamp from BKL-free writes.
    pub fn mtime_ns(&self) -> i64 {
        fold_fast_mtime(self.mtime_ns, self.lock_output().fast_mtime_sec)
    }

    /// Explicitly sets `mtime_ns` (e.g. `utimensat`), discarding any earlier fast-write timestamp.
    pub fn set_mtime_ns(&mut self, ns: i64) {
        self.mtime_ns = ns;
        self.lock_output().fast_mtime_sec = None;
    }

    /// Whether input is read line by line: canonical mode (ICANON) without EXTPROC, which hands
    /// line editing to the master and makes input readable at once.
    pub fn canonical(&self) -> bool {
        self.termios.l(ICANON) && !self.termios.l(EXTPROC)
    }

    /// Whether a file opened after this side's `born`-th vhangup (on the master when `master`) has
    /// been hung up: for the slave once all masters have closed, and for either side when it was
    /// hung up again by vhangup or TIOCVHANGUP after the open.
    pub fn hung(&self, master: bool, born: u32) -> bool {
        (!master && self.hung_up) || self.vhangups[master as usize] != born
    }

    /// The slave read data (`mtime` false) or wrote data: as with Linux 6.1's `tty_update_time`,
    /// only the seconds change, and only when they differ from the old value by 8 seconds or more;
    /// the exact moment would leak the rhythm of someone's typing.
    pub fn touch(&mut self, mtime: bool) {
        let sec = wall_ns().div_euclid(NS);
        if mtime {
            let fast = self.lock_output().fast_mtime_sec.take();
            self.mtime_ns = fold_fast_mtime(self.mtime_ns, fast);
        }
        let t = if mtime {
            &mut self.mtime_ns
        } else {
            &mut self.atime_ns
        };
        if (sec ^ t.div_euclid(NS)) & !7 != 0 {
            *t = sec * NS + t.rem_euclid(NS);
        }
    }

    /// The owner, mode or times were changed (chmod, chown, utimensat): the status change time
    /// is now.
    pub fn changed(&mut self) {
        self.ctime_ns = wall_ns();
    }
}

/// One end of a PTY, held by an open file; opening and closing maintain the counts of both ends.
pub struct PtyEnd {
    pub tty: Rc<RefCell<Tty>>,
    /// The opened device node's store inode when opened through `/dev/tty` (5:0) or
    /// `/dev/console` (5:1): `fstat`, attribute syscalls, `fstatfs`, `/proc/<pid>/fd` and
    /// `fdinfo` see that device node instead of the underlying devpts slave.
    pub(crate) dev_ino: Option<crate::vfs::store::Ino>,
    /// The opened device node's lock key. Direct devpts opens use the instance and inode instead.
    pub(crate) lock_ino: Option<crate::vfs::store::Ino>,
    /// Whether this is the master.
    pub master: bool,
    /// The devpts mount it was opened through (where the terminal's instance is mounted): the
    /// slave's path (the fd's link, what TIOCGPTPEER opens) is computed from it.
    pub mnt: crate::vfs::MountId,
    /// The open file is in that mount (opened through a path in devpts, or by TIOCGPTPEER): while
    /// it is open, the mount cannot be unmounted (EBUSY). Opening through a device node elsewhere
    /// does not count.
    pub pin: bool,
    /// How many times this side had been vhangup'd at open ([`Tty::hung`]).
    pub born: u32,
}

impl PtyEnd {
    pub fn new(tty: Rc<RefCell<Tty>>, master: bool) -> PtyEnd {
        let born = {
            let mut t = tty.borrow_mut();
            if master {
                t.masters += 1;
            } else {
                t.slaves += 1;
                t.slave_closed = false;
                // After a reopen it can be hung up again (Linux's tty_open clears TTY_HUPPED)
                t.hupped[0] = false;
            }
            let (masters, slaves) = (t.masters, t.slaves);
            {
                let mut st = t.lock_output();
                st.masters = masters;
                st.slaves = slaves;
                if !master {
                    st.console_ended = false;
                }
            }
            t.vhangups[master as usize]
        };
        PtyEnd {
            tty,
            dev_ino: None,
            master,
            mnt: crate::vfs::PTS_MOUNT,
            pin: false,
            lock_ino: None,
            born,
        }
    }

    /// Opened through a controlling-terminal device node (`/dev/tty` or `/dev/console`) in the
    /// store (or behind an overlay node).
    pub fn with_device(mut self, ino: crate::vfs::store::Ino) -> PtyEnd {
        self.dev_ino = Some(ino);
        self
    }

    /// Opened through devpts mount `mnt`; with `pin`, the open file is in that mount.
    pub fn via(mut self, mnt: crate::vfs::MountId, pin: bool) -> PtyEnd {
        self.mnt = mnt;
        self.pin = pin;
        self
    }
}

impl Drop for PtyEnd {
    fn drop(&mut self) {
        let (closed, wake) = {
            let mut t = self.tty.borrow_mut();
            if self.master {
                t.masters -= 1;
            } else {
                t.slaves -= 1;
                t.slave_closed = t.slaves == 0;
            }
            let (masters, slaves, hung_up) = (t.masters, t.slaves, t.hung_up);
            let wake = {
                let mut st = t.lock_output();
                if self.master {
                    st.masters = masters;
                    None
                } else {
                    st.slaves = slaves;
                    let ended = st.console_attached && slaves == 0;
                    let newly_ended = ended && !st.console_ended;
                    st.console_ended = ended;
                    if newly_ended {
                        st.force_host_wake(&t.output.host_wake)
                    } else {
                        None
                    }
                }
            };
            (self.master && masters == 0 && !hung_up, wake)
        };
        if let Some(ev) = wake {
            ev.signal();
        }
        if closed {
            CLOSED.with_borrow_mut(|c| c.push(Rc::downgrade(&self.tty)));
        }
        // The other end must see the hangup
        request_wake_object(wake::of(&self.tty));
    }
}

thread_local! {
    /// Terminals whose masters are all closed but which are not hung up yet. Open files are
    /// closed in Drop, which cannot reach the kernel, so the thread releasing the BKL hangs them
    /// up before releasing it ([`take_closed`]).
    #[allow(clippy::missing_const_for_thread_local)] // already const; Android clippy false positive
    static CLOSED: std::cell::RefCell<Vec<Weak<RefCell<Tty>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether this thread closed any terminal's last master since the last [`take_closed`].
#[inline]
pub(crate) fn has_closed() -> bool {
    CLOSED.with_borrow(|c| !c.is_empty())
}

/// Takes the terminals whose last master this thread closed and which are not hung up yet
/// (recorded by [`PtyEnd`]), for `syscall::tty::hang_up_closed` to hang up.
pub(crate) fn take_closed() -> Vec<Rc<RefCell<Tty>>> {
    if CLOSED.with_borrow(Vec::is_empty) {
        return Vec::new();
    }
    let closed = CLOSED.with_borrow_mut(std::mem::take);
    closed.iter().filter_map(Weak::upgrade).collect()
}

/// Nanoseconds per second.
const NS: i64 = 1_000_000_000;

/// The current wall-clock time (nanoseconds).
pub(crate) fn wall_ns() -> i64 {
    appine_hal::clock_gettime(0)
        .map(|(s, ns)| s * NS + ns)
        .unwrap_or(0)
}

/// Folds a coalesced 8-second fast-write second stamp into `mtime_ns`, preserving subseconds.
fn fold_fast_mtime(mtime_ns: i64, fast_sec: Option<i64>) -> i64 {
    if let Some(sec) = fast_sec
        && (sec ^ mtime_ns.div_euclid(NS)) & !7 != 0
    {
        sec * NS + mtime_ns.rem_euclid(NS)
    } else {
        mtime_ns
    }
}

/// A control character (the kernel's `iscntrl`): C0 and DEL. ECHOCTL shows them as `^X`, tab
/// excepted, and output processing gives them no column.
fn is_ctrl(c: u8) -> bool {
    c < 0x20 || c == 0x7f
}

/// The kernel's `isalnum` (`lib/ctype.c`, Latin-1): digits, letters, and Latin-1 letters except
/// the multiplication and division signs.
fn is_alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, 0xc0..=0xd6 | 0xd8..=0xf6 | 0xf8..=0xff)
}

/// The kernel's `tolower` (IUCLC): Latin-1 upper case letters too.
fn to_lower(c: u8) -> u8 {
    if c.is_ascii_uppercase() || matches!(c, 0xc0..=0xd6 | 0xd8..=0xde) {
        c + 0x20
    } else {
        c
    }
}

/// The kernel's `toupper` (OLCUC): Latin-1 lower case letters too, ß and ÿ included (which it
/// maps to 0xbf and 0xdf).
fn to_upper(c: u8) -> u8 {
    if c.is_ascii_lowercase() || matches!(c, 0xdf..=0xf6 | 0xf8..=0xff) {
        c - 0x20
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// devpts options: defaults, the various spellings, errors, and the mountinfo form, as on
    /// Linux.
    #[test]
    fn devpts_options() {
        let id = |x: u32| Some(x);
        let parse = |d: &[u8]| PtsOptions::parse(d, id, id);
        let o = parse(b"").unwrap();
        assert_eq!(o.show(), ",mode=600,ptmxmode=000");
        let o = parse(b"newinstance,ptmxmode=0666,mode=0620,gid=5").unwrap();
        assert_eq!(o.show(), ",gid=5,mode=620,ptmxmode=666");
        let o = parse(b"uid=7,gid=8,max=1").unwrap();
        assert_eq!((o.uid, o.gid, o.max), (Some(7), Some(8), 1));
        assert_eq!(o.show(), ",uid=7,gid=8,mode=600,ptmxmode=000,max=1");
        for bad in [
            &b"mode=xyz"[..],
            b"bogus",
            b"gid=abc",
            b"max=1048577",
            b"mode",
        ] {
            assert!(parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        // A uid unmappable in the user namespace
        assert!(PtsOptions::parse(b"uid=7", |_| None, id).is_err());
        assert_eq!(PtsOptions::BOOT.show(), ",gid=5,mode=620,ptmxmode=666");
    }

    fn read_all(t: &mut Tty) -> Vec<u8> {
        let mut buf = [0u8; 256];
        let n = t.read(&mut buf).unwrap_or(0);
        buf[..n].to_vec()
    }

    #[test]
    fn canonical_mode_edits_lines_and_echoes() {
        let mut t = Tty::new(0);
        assert!(t.write_input(b"helo\x7flo wor\x17world\r").is_empty());
        assert!(t.readable());
        assert_eq!(read_all(&mut t), b"hello world\n");
        assert_eq!(
            t.take_output(1024),
            b"helo\x08 \x08lo wor\x08 \x08\x08 \x08\x08 \x08world\r\n"
        );
        // ^D at the start of a line is EOF, ^D in the middle of a line hands over what is there
        t.write_input(b"ab\x04\x04");
        assert_eq!(read_all(&mut t), b"ab");
        assert_eq!(t.read(&mut [0; 8]), Some(0));
        assert!(!t.readable());
        // ^U erases the whole line, ^V makes the next character literal
        t.write_input(b"junk\x15\x16\x03\n");
        assert_eq!(read_all(&mut t), b"\x03\n");
    }

    #[test]
    fn canonical_overflow_echoes_input_and_reserves_the_terminator() {
        const IMAXBEL: u32 = 0o20000;
        for bell in [0, IMAXBEL] {
            for echo in [0, ECHO] {
                let mut t = Tty::new(0);
                t.termios.iflag |= bell | PARMRK;
                t.termios.lflag = t.termios.lflag & !ECHO | echo;
                t.termios.oflag |= OLCUC;
                t.write_input(&[b'a'; INPUT_MAX - 2]);
                t.take_output(OUTPUT_MAX);
                t.write_input(b"\xffz\n");
                let expected_echo: &[u8] = if echo != 0 { b"\xffZ\r\n" } else { b"" };
                assert_eq!(t.take_output(10), expected_echo);
                let mut line = [0; INPUT_MAX];
                assert_eq!(t.read(&mut line), Some(INPUT_MAX));
                assert_eq!(line[..INPUT_MAX - 2], [b'a'; INPUT_MAX - 2]);
                assert_eq!(&line[INPUT_MAX - 2..], b"\xff\n");
            }
        }
    }

    #[test]
    fn parmrk_leaves_room_for_a_mark_in_noncanonical_input() {
        let mut t = Tty::new(0);
        t.termios.lflag &= !(ICANON | ECHO);
        t.termios.iflag |= PARMRK;
        t.write_input(&[b'a'; INPUT_MAX - 4]);
        t.write_input(b"\xffz");
        assert_eq!(t.input_len(), INPUT_MAX - 2);
        let mut buf = [0; INPUT_MAX];
        assert_eq!(t.read(&mut buf), Some(INPUT_MAX - 2));
        assert_eq!(&buf[INPUT_MAX - 4..INPUT_MAX - 2], b"\xff\xff");
        assert_eq!(read_all(&mut t), b"z");
    }

    #[test]
    fn hupcl_round_trips_and_vdiscard_is_ordinary_input() {
        const HUPCL: u32 = 0o2000;
        const FLUSHO: u32 = 0o10000;
        let mut t = Tty::new(0);
        assert_eq!(t.termios.cflag & HUPCL, 0);
        let mut settings = t.termios;
        settings.cflag |= HUPCL;
        t.set_termios(settings);
        assert_eq!(t.termios.cflag & HUPCL, HUPCL);
        t.write_input(b"x\x0fy\n");
        assert_eq!(t.termios.lflag & FLUSHO, 0);
        assert_eq!(read_all(&mut t), b"x\x0fy\n");
        assert_eq!(t.take_output(16), b"x^Oy\r\n");
        settings.cflag &= !HUPCL;
        settings.lflag |= FLUSHO;
        t.set_termios(settings);
        assert_eq!(t.termios.cflag & HUPCL, 0);
        t.write_output(b"out");
        assert_eq!(t.take_output(16), b"out");
    }

    // A completed line fills the line discipline in both canonical and noncanonical mode.
    const FULL_LINE: [u8; INPUT_MAX - 1] = {
        let mut line = [b'x'; INPUT_MAX - 1];
        line[INPUT_MAX - 2] = b'\n';
        line
    };

    #[test]
    fn flow_lookahead_stops_and_starts_before_the_slave_reads() {
        for canon in [0, ICANON] {
            for any in [0, IXANY] {
                let mut t = Tty::new(0);
                t.termios.lflag = t.termios.lflag & !(ICANON | ECHO) | canon;
                t.termios.iflag |= any;
                t.packet = true;

                t.write_input(&FULL_LINE);
                t.write_input(b"\x13");
                assert_eq!(t.take_pktstatus(), Some(pkt::STOP));
                assert_eq!(t.write_output(b"blocked"), 0);
                t.write_input(b"a");
                assert_eq!(t.take_pktstatus(), None);
                t.write_input(b"\x11");
                assert_eq!(t.take_pktstatus(), Some(pkt::START));
                assert_eq!(t.write_output(b"ok"), 2);
                t.write_input(b"\x13");
                assert_eq!(t.take_pktstatus(), Some(pkt::STOP));

                // Only the ordinary byte can restart output during the drain (IXANY).
                let mut buf = [0; INPUT_MAX];
                assert_eq!(t.read(&mut buf), Some(FULL_LINE.len()));
                assert_eq!(&buf[..FULL_LINE.len()], &FULL_LINE);
                assert_eq!(t.take_pktstatus(), (any != 0).then_some(pkt::START));
                assert_eq!(t.output_room() > 0, any != 0);
                t.write_input(b"\n");
                assert_eq!(read_all(&mut t), b"a\n");
            }
        }
    }

    #[test]
    fn lookahead_keeps_input_for_quoting_termios_changes_and_flushes() {
        let mut t = Tty::new(0);
        t.termios.lflag &= !ECHO;
        t.packet = true;

        t.write_input(&FULL_LINE);
        t.write_input(b"\x16\x13\n");
        assert_eq!(t.take_pktstatus(), Some(pkt::STOP));
        let mut buf = [0; INPUT_MAX];
        t.read(&mut buf);
        assert_eq!(read_all(&mut t), b"\x13\n");
        t.write_input(&FULL_LINE);
        t.write_input(b"\x11\n");
        assert_eq!(t.take_pktstatus(), Some(pkt::START));
        let mut settings = t.termios;
        settings.cc[VSTART] = b'q';
        t.set_termios(settings);
        t.read(&mut buf);
        assert_eq!(read_all(&mut t), b"\x11\n");

        t.write_input(&FULL_LINE);
        t.write_input(b"abc");
        t.discard_unprocessed();
        t.write_input(b"\x13");
        assert_eq!(t.output_room(), 0);
    }

    #[test]
    fn lookahead_ignores_disabled_flow_chars_and_tracks_ixon_enable() {
        let mut t = Tty::new(0);
        t.termios.lflag &= !ECHO;
        t.packet = true;

        // Disabled VSTOP/VSTART (0) must never match NUL bytes waiting in unprocessed.
        let mut settings = t.termios;
        settings.cc[VSTOP] = 0;
        settings.cc[VSTART] = 0;
        t.set_termios(settings);
        t.take_pktstatus();
        t.write_input(&FULL_LINE);
        t.write_input(b"\x00\n");
        assert_eq!(t.take_pktstatus(), None);
        assert!(t.output_room() > 0);
        let mut buf = [0; INPUT_MAX];
        assert_eq!(t.read(&mut buf), Some(FULL_LINE.len()));
        assert_eq!(read_all(&mut t), b"\x00\n");

        // Bytes queued while IXON is off must still trigger flow control if IXON turns on.
        let mut t = Tty::new(0);
        t.termios.lflag &= !ECHO;
        t.termios.iflag &= !IXON;
        t.packet = true;
        t.write_input(&FULL_LINE);
        t.write_input(b"\x13");
        assert!(t.output_room() > 0);
        let mut on = t.termios;
        on.iflag |= IXON;
        t.set_termios(on);
        assert_eq!(t.output_room(), 0);
        assert_eq!(t.take_pktstatus(), Some(pkt::DOSTOP | pkt::STOP));
        assert_eq!(t.read(&mut buf), Some(FULL_LINE.len()));
        assert_eq!(t.take_pktstatus(), None);
    }

    #[test]
    fn signals_flush_input_and_echo() {
        let mut t = Tty::new(0);
        t.write_input(b"partial");
        t.take_output(1024);
        assert_eq!(t.write_input(b"\x03"), vec![Signal::INT]);
        assert_eq!(t.take_output(1024), b"^C");
        assert_eq!(t.write_input(b"\x1a\x1c"), vec![Signal::TSTP, Signal::QUIT]);
        t.write_input(b"x\n");
        assert_eq!(read_all(&mut t), b"x\n");
        // With ISIG off, ^C is an ordinary character
        let mut raw = t.termios;
        raw.lflag &= !(ISIG | ICANON | ECHO);
        t.set_termios(raw);
        assert!(t.write_input(b"\x03\r").is_empty());
        assert_eq!(read_all(&mut t), b"\x03\n");
    }

    #[test]
    fn switching_modes_keeps_pending_input() {
        let mut t = Tty::new(0);
        t.write_input(b"one\ntw");
        let mut raw = t.termios;
        raw.lflag &= !ICANON;
        t.set_termios(raw);
        assert_eq!(read_all(&mut t), b"one\ntw");
        let mut buf = [0u8; 4];
        t.write_input(b"abcdef");
        assert_eq!(t.read(&mut buf), Some(4));
        assert_eq!(t.raw_len(), 2);
    }

    #[test]
    fn output_processing_and_flow_control() {
        let mut t = Tty::new(0);
        t.write_output(b"a\nb");
        assert_eq!(t.take_output(16), b"a\r\nb");
        t.write_input(b"\x13");
        assert_eq!(t.output_room(), 0);
        t.write_input(b"x");
        assert!(!t.has_output());
        t.write_input(b"\x11");
        assert_eq!(t.take_output(16), b"x");
    }

    /// Output processing follows the cursor column: tabs expand to the next multiple of 8
    /// (XTABS), CR at column 0 is dropped (ONOCR), and erasing a tab moves back to where it
    /// started, counting from the column the line started at (the prompt).
    #[test]
    fn output_and_tab_erase_follow_the_column() {
        let mut t = Tty::new(0);
        let mut tio = t.termios;
        tio.oflag |= XTABS | ONOCR;
        t.set_termios(tio);
        t.write_output(b"ab\tc\n\r$ ");
        assert_eq!(t.take_output(64), b"ab      c\r\n$ ");
        tio.oflag &= !XTABS;
        t.set_termios(tio);
        t.write_input(b"x\t\x7f\x7f\t\x7f");
        // The line starts at column 2: the tab after x took 5 columns, the one at the start 6
        assert_eq!(
            t.take_output(64),
            b"x\t\x08\x08\x08\x08\x08\x08 \x08\t\x08\x08\x08\x08\x08\x08"
        );
    }

    /// The host console reads output in runs by who wrote it: a background write is told apart
    /// from the foreground's and from echoes around it, read in pieces or not, and output dropped
    /// from the queue takes its marks along.
    #[test]
    fn output_runs_follow_their_writers() {
        let mut t = Tty::new(0);
        t.write_output(b"$ ");
        t.write_background(b"one\n");
        t.write_background(b"two\n");
        t.write_input(b"x");
        t.write_output(b"y");
        assert_eq!(t.take_output_run(64), (b"$ ".to_vec(), false));
        assert_eq!(t.take_output_run(3), (b"one".to_vec(), true));
        assert_eq!(t.take_output_run(64), (b"\r\ntwo\r\n".to_vec(), true));
        assert_eq!(t.take_output_run(64), (b"xy".to_vec(), false));
        assert_eq!(t.take_output_run(64), (Vec::new(), false));
        // A plain master read passes over the marks
        t.write_background(b"a");
        t.write_output(b"b");
        t.write_background(b"c");
        assert_eq!(t.take_output(2), b"ab");
        assert_eq!(t.take_output_run(64), (b"c".to_vec(), true));
        // Dropped output is no longer marked
        t.write_background(b"gone");
        t.clear_output();
        t.write_output(b"kept");
        assert_eq!(t.take_output_run(64), (b"kept".to_vec(), false));
    }

    /// Echo and erase rules of n_tty: ECHOCTL shows a newline taken literally as `^J`, ECHOPRT
    /// shows erased characters between `\` and `/`, VWERASE stops at punctuation, and without
    /// ECHOE an erase echoes the erase character.
    #[test]
    fn echoes_follow_linux() {
        let mut t = Tty::new(0);
        t.write_input(b"a\x16\nb\n");
        assert_eq!(t.take_output(64), b"a^\x08^Jb\r\n");
        assert_eq!(read_all(&mut t), b"a\nb\n");
        let mut tio = t.termios;
        tio.lflag |= ECHOPRT;
        t.set_termios(tio);
        t.write_input(b"abc\x7f\x7fd\n");
        assert_eq!(t.take_output(64), b"abc\\cb/d\r\n");
        read_all(&mut t);
        tio.lflag &= !(ECHOPRT | ECHOE);
        t.set_termios(tio);
        t.write_input(b"x.yz\x17\x7f\n");
        assert_eq!(read_all(&mut t), b"x\n");
        assert_eq!(t.take_output(64), b"x.yz\x08 \x08\x08 \x08^?\r\n");
    }

    /// Master writes beyond the line discipline's room wait, and are taken (signal characters
    /// included) as the slave reads; a signal character drops the output not read yet and the
    /// echoes of the same batch, while TCOFLUSH keeps what the master side has taken.
    #[test]
    fn input_waits_for_room_and_signals_flush_like_linux() {
        let mut t = Tty::new(0);
        let mut raw = t.termios;
        raw.lflag &= !(ICANON | ECHO);
        t.set_termios(raw);
        let mut data = vec![b'A'; INPUT_MAX - 1];
        data.push(3);
        assert!(t.write_input(&data).is_empty());
        let mut buf = vec![0u8; INPUT_MAX];
        assert_eq!(t.read(&mut buf), Some(INPUT_MAX - 1));
        assert_eq!(t.take_signals(), vec![Signal::INT]);
        let mut t = Tty::new(0);
        t.write_output(b"unread");
        assert_eq!(t.write_input(b"abc\x03"), vec![Signal::INT]);
        assert_eq!(t.take_output(64), b"^C");
        t.write_output(&vec![b'x'; PASSED_ON + 10]);
        t.flush_output();
        assert_eq!(t.output.len(), PASSED_ON);
    }

    #[test]
    fn fionread_counts_data_in_each_line_discipline() {
        let mut t = Tty::new(0);
        t.termios.lflag &= !ECHO;
        t.packet = true;
        t.write_input(b"line\x04partial");
        assert_eq!(t.input_len(), 4);
        assert_eq!(t.master_readable_len(), 0);
        t.write_input(b"\x13\x11");
        assert_eq!(t.pktstatus, pkt::START);
        for size in [10, 5000, 20000] {
            t.write_output(&vec![b'x'; size]);
            assert_eq!(t.master_readable_len(), size.min(PASSED_ON));
            t.take_output(size - 3);
            assert_eq!(t.master_readable_len(), 3);
            t.take_output(3);
        }
        t.set_termios(Termios {
            lflag: 0,
            ..t.termios
        });
        t.write_input(&[b'x'; INPUT_MAX]);
        assert_eq!(t.input_len(), INPUT_MAX - 1);
    }

    #[test]
    fn reads_and_writes_touch_the_times_every_8_seconds() {
        let mut t = Tty::new(0);
        let sec = wall_ns().div_euclid(NS);
        // A time long ago: changed to the current second, nanoseconds unchanged
        t.atime_ns = 100 * NS + 123;
        t.touch(false);
        assert!((t.atime_ns.div_euclid(NS) - sec).abs() <= 1);
        assert_eq!(t.atime_ns.rem_euclid(NS), 123);
        // Unchanged within the same 8 seconds
        t.mtime_ns = (sec & !7) * NS + 456;
        let before = t.mtime_ns;
        if wall_ns().div_euclid(NS) & !7 == sec & !7 {
            t.touch(true);
            assert_eq!(t.mtime_ns, before);
        }
    }

    #[test]
    fn stopped_output_blocks_the_slave_but_keeps_what_was_written() {
        let mut t = Tty::new(0);
        t.write_output(b"ab");
        t.write_input(b"\x13");
        // What was written before the stop can still be read, the slave cannot write any more,
        // and later echoes wait until restart
        assert_eq!(t.output_room(), 0);
        assert_eq!(t.take_output(1), b"a");
        t.write_input(b"x");
        assert_eq!(t.take_output(16), b"b");
        assert!(!t.has_output());
        t.write_input(b"\x11");
        assert!(t.output_room() > 0);
        assert_eq!(t.take_output(16), b"x");
        // A character sent by TCIOFF passes output stopped by ^S, but is lost under TCOOFF; ^Q
        // cannot restart output stopped by TCOOFF, TCOON is needed
        t.write_input(b"\x13");
        t.send_xchar(0x13);
        assert_eq!(t.take_output(16), b"\x13");
        t.write_input(b"\x11");
        t.stop_output();
        t.write_input(b"\x11");
        assert_eq!(t.output_room(), 0);
        t.send_xchar(0x13);
        assert!(!t.has_output());
        t.start_output();
        assert!(t.output_room() > 0);
    }

    #[test]
    fn tcoon_restarts_xoff_stopped_output_and_tcooff_ignores_xon() {
        let mut t = Tty::new(0);
        t.packet = true;

        // ^S stops output and defers echoes; TCOON (start_output) restarts it, emits
        // TIOCPKT_START, and flushes deferred echoes.
        t.write_input(b"\x13");
        assert_eq!(t.output_room(), 0);
        assert!(t.output.state.lock().unwrap().stopped);
        assert_eq!(t.take_pktstatus(), Some(pkt::STOP));
        t.write_input(b"hi");
        assert!(!t.has_output());
        t.start_output();
        assert!(t.output_room() > 0);
        assert!(!t.output.state.lock().unwrap().stopped);
        assert_eq!(t.take_pktstatus(), Some(pkt::START));
        assert_eq!(t.take_output(16), b"hi");
        // Calling TCOON while already running is a no-op.
        t.start_output();
        assert_eq!(t.take_pktstatus(), None);

        // TCOOFF + ^Q keeps output stopped and echoes deferred until TCOON.
        t.stop_output();
        assert_eq!(t.output_room(), 0);
        assert!(t.output.state.lock().unwrap().stopped);
        assert_eq!(t.take_pktstatus(), Some(pkt::STOP));
        t.write_input(b"z\x11");
        assert_eq!(t.output_room(), 0);
        assert!(!t.has_output());
        assert_eq!(t.take_pktstatus(), None);
        t.start_output();
        assert!(t.output_room() > 0);
        assert!(!t.output.state.lock().unwrap().stopped);
        assert_eq!(t.take_pktstatus(), Some(pkt::START));
        assert_eq!(t.take_output(16), b"z");
    }

    #[test]
    fn utf8_erase_removes_whole_characters() {
        let mut t = Tty::new(0);
        let mut tio = t.termios;
        tio.iflag |= IUTF8;
        t.set_termios(tio);
        t.write_input("aé\x7f\n".as_bytes());
        assert_eq!(read_all(&mut t), b"a\n");
    }

    #[test]
    fn speeds_follow_the_baud_bits() {
        let mut t = Termios::default();
        t.load_speeds();
        assert_eq!((t.ispeed, t.ospeed), (38400, 38400));
        // B115200 (CBAUDEX plus 2) output, B1200 input
        t.cflag = t.cflag & !CBAUD & !(CBAUD << IBSHIFT) | 0o10002 | (0o11 << IBSHIFT);
        t.load_speeds();
        assert_eq!((t.ispeed, t.ospeed), (1200, 115200));
        // BOTHER uses the speed in the field; with B0 it is 0 too
        t.cflag = t.cflag & !CBAUD & !(CBAUD << IBSHIFT) | BOTHER | (BOTHER << IBSHIFT);
        (t.ispeed, t.ospeed) = (12345, 54321);
        t.load_speeds();
        assert_eq!((t.ispeed, t.ospeed), (12345, 54321));
        t.cflag &= !CBAUD & !(CBAUD << IBSHIFT);
        t.load_speeds();
        assert_eq!((t.ispeed, t.ospeed), (0, 0));
    }

    #[test]
    fn pty_keeps_eight_bits_and_the_address_bit() {
        let mut tty = Tty::new(0);
        let mut t = tty.termios;
        t.cflag = t.cflag & !(CSIZE | CREAD) | PARENB | ADDRB;
        tty.set_termios(t);
        assert_eq!(
            tty.termios.cflag & (CSIZE | CREAD | PARENB | ADDRB),
            CS8 | CREAD
        );
    }

    #[test]
    fn termios_round_trip() {
        let t = Termios::default();
        assert_eq!(Termios::decode(&t.encode()), t);
        assert_eq!(t.cc[VINTR], 3);
        assert_eq!(t.cc[VMIN], 1);
        let w = Winsize {
            rows: 50,
            cols: 132,
            xpixel: 0,
            ypixel: 0,
        };
        assert_eq!(Winsize::decode(&w.encode()), w);
    }

    #[test]
    fn slave_write_clamps_onlcr_and_xtabs_to_output_max() {
        let mut t = Tty::new(0);
        // ONLCR: each '\n' expands to "\r\n" (2 bytes), so at most OUTPUT_MAX / 2 newlines fit.
        let nls = vec![b'\n'; OUTPUT_MAX];
        let consumed = t.write_output(&nls);
        assert_eq!(consumed, OUTPUT_MAX / 2);
        assert_eq!(t.output.len(), OUTPUT_MAX);
        assert_eq!(t.write_output(b"\n"), 0);
        assert_eq!(t.output.len(), OUTPUT_MAX);

        // With 1 byte left, a '\n' (needs 2 bytes) must not overshoot OUTPUT_MAX.
        t.take_output(1);
        assert_eq!(t.output.len(), OUTPUT_MAX - 1);
        assert_eq!(t.write_output(b"\n"), 0);
        assert_eq!(t.output.len(), OUTPUT_MAX - 1);
        assert_eq!(t.write_output(b"x"), 1);
        assert_eq!(t.output.state.lock().unwrap().buf.len(), OUTPUT_MAX);

        // XTABS: each '\t' from column 0 expands to 8 spaces, so at most OUTPUT_MAX / 8 tabs fit.
        t.clear_output();
        let mut tio = t.termios;
        tio.oflag |= XTABS;
        t.set_termios(tio);
        t.write_output(b"\r");
        t.clear_output();
        let tabs = vec![b'\t'; OUTPUT_MAX];
        let consumed = t.write_output(&tabs);
        assert_eq!(consumed, OUTPUT_MAX / 8);
        assert_eq!(t.output.state.lock().unwrap().buf.len(), OUTPUT_MAX);
        t.take_output(7);
        assert_eq!(t.write_output(b"\t"), 0);
        assert_eq!(t.output.state.lock().unwrap().buf.len(), OUTPUT_MAX - 7);
    }

    #[test]
    fn write_output_bulk_paths_match_byte_by_byte_output_char() {
        // Reference implementation matching the original byte-by-byte loop.
        fn write_reference(t: &mut Tty, data: &[u8]) -> usize {
            if t.stopped {
                return 0;
            }
            let (oflag, iflag) = (t.termios.oflag, t.termios.iflag);
            let mut st = t.output.state.lock().unwrap();
            let before = st.buf.len();
            let consumed = st.write_output_bytewise(data, oflag, iflag);
            if st.buf.len() > before {
                st.arrivals += 1;
            }
            consumed
        }

        let payloads: &[&[u8]] = &[
            b"",
            b"plain printable ASCII run 0123456789 ~!@#$%^&*()",
            b"line1\nline2\r\n\tindented\x08back\x1b[31mred\x1b[0m\x7f\x00end\n",
            "hello 世界 naïve café\n\r\t🦀\n".as_bytes(),
            b"\r\r\nabc\r\n",
        ];
        let oflags = [
            0,
            OPOST,
            OPOST | ONLCR,
            OPOST | ONLCR | ONLRET,
            OPOST | ONLCR | OCRNL,
            OPOST | ONLCR | ONOCR,
            OPOST | ONLCR | XTABS,
            OPOST | ONLCR | OLCUC,
            OPOST | OCRNL | ONOCR | ONLRET | XTABS,
            OPOST | ONLCR | OCRNL | ONOCR | ONLRET | XTABS | OLCUC,
        ];
        let iflags = [0, IUTF8];

        for &oflag in &oflags {
            for &iflag in &iflags {
                for &prefill in &[0usize, OUTPUT_MAX - 10, OUTPUT_MAX - 1, OUTPUT_MAX] {
                    for &init_col in &[0usize, 5] {
                        for &payload in payloads {
                            let mut fast = Tty::new(0);
                            let mut slow = Tty::new(0);
                            for t in [&mut fast, &mut slow] {
                                t.termios.oflag = oflag;
                                t.termios.iflag = iflag;
                                let mut st = t.output.state.lock().unwrap();
                                st.buf.extend(std::iter::repeat_n(b'A', prefill));
                                st.column = init_col;
                                st.canon_column = 3;
                            }
                            let c_fast = fast.write_output(payload);
                            let c_slow = write_reference(&mut slow, payload);
                            let fs = fast.output.state.lock().unwrap();
                            let ss = slow.output.state.lock().unwrap();
                            assert_eq!(
                                (c_fast, fs.column, fs.canon_column, fs.arrivals, &fs.buf),
                                (c_slow, ss.column, ss.canon_column, ss.arrivals, &ss.buf),
                                "oflag={oflag:#o} iflag={iflag:#o} prefill={prefill} col={init_col}"
                            );
                        }
                    }
                }
            }
        }
    }
}
