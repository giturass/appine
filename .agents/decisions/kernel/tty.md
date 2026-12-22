# Terminals (kernel/tty) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/tty"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9). D1–D8 were seeded by hand from the retired design doc
> §9 and the round records in `docs/rounds/`, so their sources cite rounds; later entries cite
> commits.

## Constraint index (compressed active decisions)

> Full text of D1–D6, D8, D10, D12 and D14–D21: `git show 89ba8a770027e4ed9a8ee508d3a42604139b5add:.agents/decisions/kernel/tty.md`

- **D1** — Every PTY pair, line discipline and job-control state is emulated in process (never on a host PTY) with Linux's pts `init_termios` defaults, and `TIOCGPTPEER` installs its descriptor under the caller's bound (design review 2026-10-24 §9, round 05; 576501d3)
- **D2** — Closing the last master queues terminal hangup (`SIGHUP`/`SIGCONT` to the session leader, clearing ctty, slave `0`/`EIO`) to run at BKL release via `hang_up_closed`, so every master-close path must queue or run hangup (round 104)
- **D3** — `vhangup(2)` (`CAP_SYS_TTY_CONFIG`) and `TIOCVHANGUP` (`CAP_SYS_ADMIN`) bump a per-side generation to hang up previously opened ends while leaving the node reopenable (round 130)
- **D4** — `TCGETS2`/`TCSETS*2` share the kernel termios2 layout with recorded-only baud rates and speed bits kept consistent with `TCGETS` via `CBAUD` (round 145)
- **D5** — Packet mode (`TIOCPKT`) prepends `TIOCPKT_DATA` or returns pending status bytes alone (waking pollers with `POLLPRI`), with `EXTPROC` reported only (round 146)
- **D6** — New PTYs start with a 0×0 window (consoles take host size) and blocking master reads until at least one slave has opened and all opened slaves close (`EIO`/`POLLHUP`) (round 150)
- **D8** — Host consoles (`appine-run` and app tabs) wait until pending input is read before injecting `VEOF` on host EOF instead of hanging up, keeping queued EOFs intact across mode exits (D16) (rounds 05, 102; 117f927)
- **D10** — On a master fd, `TIOCGPGRP` and `TIOCGSID` bypass the controlling-terminal check and `TIOCNOTTY` always returns `ENOTTY`, while `TIOCSPGRP` and slave calls keep the ctty check (d8136b6)
- **D12** — Terminal source files read in execution/lifecycle order (`tty.rs` data flow, `syscall/tty.rs` lifecycle, `terminal.rs` consoles then bridge), so new code goes where it runs rather than at file ends (688efa0)
- **D14** — `TIOCSCTTY` needs read access (or `CAP_SYS_ADMIN` in the initial user namespace, and argument 1 to steal another session's terminal) and slave opens acquire ctty only when readable (`OpenFile::readable` still admits mode 3) (kernel/vfs D26) (838b5b4)
- **D15** — `tty.rs` module docs keep Starnix's BSD attribution (`86962cb`, `android/licenses/fuchsia-LICENSE`) for the adapted line-discipline items (`Echo`, `commit_echoes`, erasing/`echo_erased`, `output_char`), which must move with that code (f2d3264)
- **D16** — `Tty::inject_eof` marks empty canonical-mode EOFs as `injected` so `set_termios` converts them to the prior `VEOF` byte rather than NUL when leaving canonical mode (117f927)
- **D17** — Non-canonical reads/poll follow Linux `input_available_p` (`POLLIN` waits for `VMIN` only when `VTIME == 0`), and `VTIME` with `VMIN > 0` restarts on raw byte changes as an inter-byte timer (5d23297, ae1b507)
- **D18** — `TCFLSH`, `TCXONC`, `TCSBRK`, `TCSBRKP` and `TIOCSETD` (checking background access before reading its arg and admitting only `N_TTY`) enforce background-job checks, and `release_ctty` on leader exit sends `SIGHUP` alone (5d23297, 6641af3a)
- **D19** — `commit_echoes` enforces the 4096-byte echo queue and output limit, `send_xchar` drops on a full queue, and `slave_write` flushes held echoes via `echoes_before_write` before each pass (5d7b936, d9e1f0c, e5aae61)
- **D20** — Unknown terminal ioctls in `tty::ioctl` are recorded in kernel/signal's stub table before returning `ENOTTY` (excluding hung-up `EIO`/`ENOTTY`) (kernel/signal D24) (99b4216)
- **D21** — `terminal::detach` clears a failed spawn's session and foreground group to restore console state (kernel/process D53), ended console writes return `EIO`, and ctty ops preserve Linux authority and background-check order (143bb86, 13dd5ae4)

## Active (full detail)

### D7: Flow control and flushes follow Linux's directions
- **What**: `TCFLSH` on the master flushes the right queue, and `TCOOFF` stops slave output so slave writes block. Record whether IXON lookahead handled each input byte, preserve canonical overflow echo and model break and queue ioctls with the line discipline's actual accounting.
- **Why**: The reversed direction and non-blocking TCOOFF made CPython's test_termios and test_ioctl hang until their 20-minute timeouts.
- **Tradeoffs**: none
- **Watch out**: Output stopped by `TCOOFF` cannot be restarted by `^Q`.
- **Source**: round 75 (`75-pty-flow`); 8dc166b, ee324af6, ab417943

### D9: PTYs, the line discipline, job control and the host console are one kernel/tty module
- **What**: kernel/tty covers `tty.rs`, `syscall/tty.rs` and `terminal.rs` (PTY pairs, the line discipline, termios2, packet mode, job control and the host console) with setsid/setpgid/exit-time signals in kernel/process and stop rules in kernel/signal, independently full-refreshed in `.agents/maps/kernel/tty.md` on `2026-12-12` (30,829 B / 66.9%, 14 claims verified with 2 partial claims patched for `open_peer` `O_LARGEFILE` and `IXANY`).
- **Why**: The retired design doc's §9 summarised the terminal layer in five bullets that missed its limits and differences from Linux, and 25 commits of drift (37.0% line drift) past the `2026-11-10` baseline required a fresh verified baseline.
- **Tradeoffs**: Job control is split across three modules, host CLI integration belongs to harness/cli and notice packaging to android/build, and the map shrank slightly from 31,221 B to 30,829 B.
- **Watch out**: Confirmed bugs remain tracked in `.agents/maps/kernel/tty.md` (among them slave write output-limit overshoot on expansion, `TIOCSCTTY` returning 0 to a non-leader, `TIOCSPGRP` error codes, console input after session end and `/dev/tty`/`/dev/console` pts device numbers; the `Tty::start_output` `TCOON` bug found at refresh was fixed in D32).
- **Source**: 5d21cc4 (bug list since updated by 24ecd25, 4e64e74, 5d23297, 5d7b936, d9e1f0c, e5aae61 and ae1b507); 60790c14; 39e55b4b; 5980ca1d

### D13: The line discipline is a port of Linux's n_tty
- **What**: Input waits in a 64 KiB `unprocessed` buffer (Linux's flip buffer) and enters the 4095-byte line discipline as it has room, also on slave reads and termios changes, with n_tty's special-character order, ECHOPRT and column-aware erase, output processing with the cursor column, an echo queue committed per batch, lines carrying their VEOF mark, queued input merged on mode switches and TCFLSH as `pty_flush_buffer`.
- **Why**: Starnix's recorded PTY scenarios showed the line discipline differing from Linux in 37 cases (missing ECHOPRT, ONOCR, ONLRET, OLCUC, XTABS, IUCLC, ISTRIP, PARMRK and EXTPROC handling, erase echo without columns, ECHOCTL rules, flushes, packet status, input lost on mode switches).
- **Tradeoffs**: Signal characters discard output Linux may already have passed on, IMAXBEL, HUPCL, VDISCARD and flow-control lookahead stay unimplemented, and master writes now block at 64 KiB of unprocessed input instead of 4096 bytes.
- **Watch out**: Programs that relied on the old leniency (TIOCSTI past a full buffer, TCIOFF under TCOOFF) see Linux's behaviour, and input processed on slave reads sends its signals from the reader's thread.
- **Source**: 24ecd25, 8dc166b

### D22: The app reads a console's foreground group while a program's report lasts
- **What**: `Machine::console_foreground` (`terminal::fg_pgrp`) returns the console's foreground group under the BKL, `ESRCH` when there is none, and a tab's pump calls it only while a progress or status report lasts (android/terminal D39). Foreground reporting includes the live process name, bounded argument data, canonical-input mode and interactive-shell classification for terminal fallback.
- **Why**: The app must know when the program that reported progress or a status has given the terminal back, and prompt marks, which would tell, come only from shells that send them.
- **Tradeoffs**: One more BKL acquisition per console read while a report lasts, and the group id is the kernel's own, not translated into any pid namespace.
- **Watch out**: A tab streaming output while its program reports (an AI CLI at work) contends for the BKL; none was observed.
- **Source**: 22c8ab0, 6e0c0f16

### D23: The app asks whether a console reads a password by its termios
- **What**: `terminal::password_input` (ICANON set, ECHO clear), wrapped by `Machine::console_password_input` under the BKL, tells the app when a tab's console reads a password, for the lock cursor and the IME's password mode (android/terminal D48).
- **Why**: Only the kernel layer knows a console's termios, and Ghostty's rule for its secure-input lock is the same pair of flags.
- **Tradeoffs**: A BKL acquisition per pump read and every 200 ms while a lock shows, and termios changes raise no event, so the app finds them only when it asks.
- **Watch out**: Programs that read passwords in non-canonical mode (masking line editors) show no lock.
- **Source**: 2b04a43

### D24: Host console reads preserve foreground and background writer runs

- **What**: Slave writes record ranges from non-foreground process groups, and `read_console_run` stops at writer changes while treating echoes as foreground; ordinary console and guest-master reads stay unchanged.
- **Why**: Only the kernel can tell a background job’s bytes from shell output at a prompt.
- **Tradeoffs**: Alternating writers shorten host reads and use a deque bounded by the 64 KiB output queue.
- **Watch out**: Jobs without job control share the shell’s group, and a shell writing before reclaiming the terminal is classified as background; native interpretation belongs to android/vtcore.
- **Source**: daab4446; 20137e4c; 81f60bef; d053be24; 39e55b4b

### D25: PTY opens retain node identity and per-end exclusive state

- **What**: Keep the opening filesystem key and attributes on the PTY end, report the opened ptmx or controlling node, and enforce slave exclusivity at open.
- **Why**: Several filesystem paths can reach the same terminal but expose different node identity.
- **Tradeoffs**: Direct devpts and device-node opens require distinct stat handling.
- **Watch out**: Honor the capability and O_PATH exceptions.
- **Source**: d10f2973, 68130f74, 11167386

### D26: `/dev/console` intentionally routes through the caller's controlling terminal

- **What**: Keep `/dev/console` (5:1) routed through `open_ctty` while preserving 5:1 device identity per D25 instead of adding a dedicated system console.
- **Why**: Appine has no single system console (`inittab` logs to `/var/log/boot.log` and tabs own independent PTYs), and tested OpenRC and container workloads do not fail on `ENXIO` without a controlling terminal.
- **Tradeoffs**: Processes without a controlling terminal receive `ENXIO` on `/dev/console`, and processes with a controlling terminal alias their own PTY when opening it.
- **Watch out**: Revisit (for example with a `ttynull`-style sink) only if a concrete guest daemon or init workload fails from `ENXIO` on `/dev/console`.
- **Source**: 8e6c5df1

### D27: `Tty::write_output` batches raw and printable-ASCII output runs

- **What**: `Tty::write_output` bulk-extends directly when `!OPOST`, and when `OPOST && !OLCUC` scans maximal printable ASCII runs (`0x20..=0x7e`) clamped to remaining `OUTPUT_MAX` room with inline `ONLCR` handling while delegating remaining bytes to `processed_len` and `output_char`.
- **Why**: Byte-by-byte processing through `processed_len`, `output_char`, and `push_back` dominated PTY throughput during bulk terminal output.
- **Tradeoffs**: Adds fast-path scanning logic in `Tty::write_output` while keeping the Starnix-derived `output_char` unchanged.
- **Watch out**: Exclude any future `output_char` flag affecting printable ASCII without `OLCUC` from `write_output`'s fast-path guard.
- **Source**: de152464

### D28: Console wake objects stay stack-allocated and foreground identity uses a zero-allocation `ConsoleForegroundKey`

- **What**: `terminal::wake_object` returns a stack `Option<wake::Object>` instead of a heap `Vec`, and `ConsoleRead` carries `password_input`, `fg_pgrp`, and a zero-allocation `ConsoleForegroundKey` (with `take_output_run_state` now `#[cfg(test)]` as production console reads moved lock-free per D30).
- **Why**: The Android terminal pump previously took separate BKL acquisitions for wake objects, output runs, password mode, and foreground process state, and `wake_objects` heap-allocated a one-element `Vec` on every wait.
- **Tradeoffs**: Refreshing `ConsoleForegroundKey` does two `BTreeMap` lookups and copies a 16-byte `comm` under the BKL when metadata is sampled.
- **Watch out**: `ConsoleForegroundKey` detects `execve` and `PR_SET_NAME` via `Rc::as_ptr(&res.mm)`, `mm.args`, and `comm`, so in-place guest `argv` overwrites without `execve` are not detected by the key.
- **Source**: 2f321b12

### D29: TIOCSTI requires CAP_SYS_ADMIN by default

- **What**: Unless `dev.tty.legacy_tiocsti` is enabled, `TIOCSTI` returns `EIO` to callers without `CAP_SYS_ADMIN`, even on their own controlling terminal.
- **Why**: The Linux 6.12 guest ABI follows the modern default that restricts terminal input injection.
- **Tradeoffs**: Restoring legacy behavior lets an unprivileged caller inject input into its own controlling slave.
- **Watch out**: Check the sysctl and capability before the controlling-terminal check (`EPERM`) and before reading the user byte (`EFAULT`).
- **Source**: f4ad3cf3

### D30: `TtyOutput` decouples the output ring for lock-free console reads and BKL-free foreground slave writes

- **What**: Extract `TtyOutput` (`Mutex<TtyOutputState>` + `Option<Arc<Event>>`) from `Tty` for lock-free `TtyOutput::read_blocking` (direct buffer copies, `console_meta_epoch`-keyed `CachedConsoleMeta`, signaling `host_wake` outside the mutex, and `guest_waiting` tracking) and single-pass `TtyOutput::try_fast_write` (with coalesced 8-second `fast_mtime_sec` folding), mirroring BKL-owned flags (`fg`/`oflag`/`iflag`/`stopped`/`echoes_pending`/`masters`/`slaves`/`hung_up`/`slave_vhangup`) under strict BKL -> `TtyOutput::state` lock order.
- **Why**: Keeping the output buffer inside BKL-owned `Tty` serialized every host `vt-pump` read and foreground slave write on the BKL, causing `vt-pump` to spend 52% of its CPU waiting on `Shared::lock`.
- **Tradeoffs**: Mirroring BKL-owned flags adds a short uncontended mutex acquisition on termios, foreground, hangup, and open/close transitions, and `Tty::mtime_ns` folds `fast_mtime_sec` dynamically instead of updating inline.
- **Watch out**: Violating the BKL -> `TtyOutput::state` lock order or signaling `host_wake` while holding `TtyOutput::state` or `FastPipeGate` can deadlock or stall readers, and missing a mirror update on a future `Tty` mutation exposes stale state to `try_fast_write`.
- **Source**: 3fb3c170

### D31: `TtyOutput::read_blocking` checks `bug::host_call_armed()` under lock and drops it before trapping

- **What**: Check `bug::host_call_armed()` inside `TtyOutput::read_blocking` while holding `self.state` (resetting `waited = false` after decrementing `host_waiters` and dropping `st` before calling `bug::trap`) and expose `#[cfg(any(debug_assertions, feature = "test-hooks"))]` `TtyOutput::wake_host`.
- **Why**: A host reader parked in `TtyOutput::read_blocking` could otherwise miss a newly armed `Trap::HostCall` or go back to sleep on wakeup.
- **Tradeoffs**: Adds a `#[cfg]`-gated hook method and an inlineable check in `read_blocking` that compiles away in release builds without `test-hooks`.
- **Watch out**: Calling `bug::trap` while still holding `self.state` would poison the console output mutex on unwind, so `drop(st)` must stay before `bug::trap`.
- **Source**: 9e8077b7

### D32: `TCXONC(TCOON)` unconditionally calls `Tty::start()` after clearing `tco_stopped`

- **What**: Call `self.start()` unconditionally after clearing `self.tco_stopped` in `Tty::start_output` so `TCXONC(TCOON)` restarts both `TCOOFF`-stopped and `^S`-stopped output while `TCOOFF` + `^Q` remains stopped until `TCOON`.
- **Why**: Gating `self.start()` on `if self.tco_stopped` prevented `TCOON` from restarting `^S`-stopped output (`stopped == true, tco_stopped == false`), contradicting its doc comment and Linux `__start_tty`.
- **Tradeoffs**: None; restores Linux parity and matches the existing doc comment.
- **Watch out**: Minimal; calling `TCOON` when output is already running stays a no-op because `self.start()` checks `self.stopped && !self.tco_stopped`.
- **Source**: efe5bddb

## Superseded

- ~~Output stopped by ^S kept in the queue behind a mark (`held_from`, D7 in part, round 75)~~ → replaced by **D13** in 8dc166b (2026-11-07)
- ~~The line-discipline subset described at the module split (5d21cc4)~~ → replaced by **D13** in 8dc166b (2026-11-07)
- ~~The bridge resends `VEOF` when the program left canonical mode before reading it (D8 in part, rounds 05, 102)~~ → replaced by **D16** in 117f927 (2026-11-07)
- ~~`VTIME` with `VMIN` above 0 is a total timer from the first byte (D17's tradeoff, 5d23297)~~ → replaced by **D17** in ae1b507 (2026-11-10, no SUPERSEDES declared)
- ~~Echoes held by a full queue wait for the next input and go out behind a slave write's data (D19's watch-out, 5d7b936, d9e1f0c)~~ → replaced by **D19** in e5aae61 (2026-11-10, no SUPERSEDES declared)
- ~~D11 allowed unprivileged `TIOCSTI` on the caller's controlling slave by default (ef5f836)~~ → replaced by **D29** in f4ad3cf3 (2026-11-29)
- ~~Per-read BKL acquisition and foreground sampling inside `terminal::take_output_run_state` (D28 in part, 2f321b12)~~ → replaced by **D30** in 3fb3c170 (2026-12-05)
