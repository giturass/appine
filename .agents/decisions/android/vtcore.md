# Native terminal implementation (android/vtcore) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/vtcore"`
>
> Last distilled: 2026-12-17 (HEAD = a60d888f)
>
> Decisions made before android/vtcore was split from android/vt retain their `android/vt` tags in `.agents/decisions/android/vt.md`: D1, D3, D4 and the parsing side of D5–D7; earlier `android/terminal` decisions remain in `.agents/decisions/android/terminal.md`: D2, D5, D6, D8, D16, D17, D32, D33, D35–D39 and D42–D49.

## Active

### D1: Native state, locking and terminal protocols stay together

- **What**: android/vtcore owns VtNative.kt, all vt.rs and vt.c except registered interaction and frame/rendering sections, keeping prompt parsing, snapshots and compression beside shared terminal state.
- **Why**: Native implementation needs an explicit owner distinct from Kotlin session lifecycle.
- **Tradeoffs**: The map remains large because another split would duplicate shared-state and locking contracts; native runtime integration belongs to android/native and build configuration to android/build.
- **Watch out**: Assign every new vt.c section explicitly and preserve inherited device/protocol verification gaps; the 2026-11-11 mapping is inherited through android/vt, not independently repeated.
- **Source**: 81f60bef; d053be24; 60790c14; 39e55b4b

### D2: Resize output settles only after quiet parser-ground capture

- **What**: Grid changes mark output pending and subsequent nonempty feeds refresh its timestamp, with frame capture clearing it only after 32 ms of quiet at parser ground and without a synchronized-output hold.
- **Why**: A nonempty read can be a cursor update or incomplete synchronized-output prefix rather than a complete repaint.
- **Tradeoffs**: Settling adds a short delay without postponing resize or SIGWINCH.
- **Watch out**: Quiet time is a heuristic and later delayed output can follow an apparently settled burst.
- **Source**: 2e73a06a; 39e55b4b

### D3: Oversized vtcore map sections are refreshed and condensed in place rather than splitting `vt.c` further

- **What**: Full-refresh and trim `android/vtcore.md` in place against `VtNative.kt`, `vt.rs`, and `vt.c` (from 34,690 B to 15,189 B / 33.0%, 15 claims verified, 3 confirmed bugs and debt items, 2 runtime/device residuals) instead of splitting `vt.c` further.
- **Why**: `android/vtcore.md` reached 81.6% of the single-read budget and accumulated 30.4% line / 68.1% byte drift across its in-place condensation and the `libghostty-vt` 1.1.0 upgrade while `vt.c` was already partitioned across four modules and shared 68% co-change with `VtNative.kt`/`vt.rs`.
- **Tradeoffs**: Halves map size and replaces the `2026-11-26` baseline by summarizing fields and invariants concisely rather than enumerating every symbol exhaustively.
- **Watch out**: Three confirmed bugs/debt items and two device residuals remain tracked in `android/vtcore.md`, and future scrollback or snapshot growth pushing the map back toward 80% may require extracting persistence concerns.
- **Source**: e0719858, 5980ca1d, f4140be4

### D4: Native command marks drive status expiry

- **What**: Queue expiry at command completion and primary prompt start, retaining foreground sampling for unmarked shells.
- **Why**: Status needs the same boundary in native code and the Kotlin queue.
- **Tradeoffs**: Shells without marks depend on sampling.
- **Watch out**: Keep expiry markers aligned with queued status events.
- **Source**: 568b6a48

### D5: Ash prompt taps follow the row where input resumed

- **What**: Distinguish a same-row resume from a new row after background output and reject taps above the resumed input row.
- **Why**: Background writes can move the cursor without creating editable prompt text.
- **Tradeoffs**: The parser retains the resumed row.
- **Watch out**: Clear the marker on prompt and reset transitions.
- **Source**: acc5a7a0

### D6: Foreground sampling supplies busy state for partially marked shells

- **What**: Keep atPrompt tied to OSC 133 and probe the foreground process after a newline for ash and unmarked shells, giving explicit titles priority.
- **Why**: A replaced PS1 can hide shell command boundaries.
- **Tradeoffs**: Short commands can evade sampling and fallback completion lacks an exit code.
- **Watch out**: Release the terminal lock before acquiring the BKL.
- **Source**: 6e0c0f16

### D7: Native terminal reset invalidates outstanding clipboard reads

- **What**: Advance a generation under the terminal lock and discard buffered reads on both RIS and explicit reset.
- **Why**: A queued response could otherwise cross a reset boundary.
- **Tradeoffs**: JNI and Kotlin carry the native generation.
- **Watch out**: Cancel unfinished escape sequences on explicit reset.
- **Source**: 565f4a4e

### D8: `vt-pump` batches console run-state reads, caches foreground lookups, and truncates transcripts in C

- **What**: `on_render_hold` records only `held` and `held_since`, `vt-pump` reads output plus password/foreground identity in one `Machine::read_console_run_state` call with `FgCache::resolve` (using `fg_pgrp` for status expiry and skipping or caching `console_foreground_process`), and `appine_vt_transcript` formats a bounded tail (`format_transcript_tail`, `utf8_tail_offset`, `keep_text_slice`) truncated to 256 Ki UTF-16 code units before JNI.
- **Why**: Per-read console polling took four BKL locks and queried guest `mm.args` even for OSC 133 shells, `on_render_hold` allocated a full render state under `Tab.term`, and `appine_vt_transcript` decompressed and copied up to 10 MiB across JNI only for Kotlin to keep the tail.
- **Tradeoffs**: `FgCache` misses in ash or unmarked shells still query `console_foreground_process` once per foreground transition, and sparse short-line scrollback falls back to full formatting after testing the tail window.
- **Watch out**: A guest process mutating its own `argv` memory in place without `execve` or `PR_SET_NAME` keeps the cached fallback title until a foreground change or probe timeout.
- **Source**: 2f321b12

### D9: Native theme changes initialize the light palette once and return pending replies

- **What**: Generate the shared light palette with `pthread_once` and drain queued replies before `VtNative.setTheme` returns.
- **Why**: Concurrent calls could race during palette setup, and idle programs could wait indefinitely for a mode 2031 report.
- **Tradeoffs**: The JNI method now returns a nullable byte array for the session to write.
- **Watch out**: Verify on a device that an idle program subscribed to mode 2031 receives the report.
- **Source**: 3ddcc3bb

### D10: The light terminal uses Catppuccin Latte

- **What**: Use Latte’s background (`#eff1f5`), foreground (`#4c4f69`) and 16 ANSI colours, generate the extended palette with `harmonious = false`, and keep the built-in dark palette on black.
- **Why**: Latte gives the light terminal a softer background than pure white.
- **Tradeoffs**: Some pastel ANSI colours have contrast ratios of only 1.6–3.0 to 1, and 256-colour and truecolour output have no minimum contrast guarantee.
- **Watch out**: Check yellow, pink, white and faint text on a phone display.
- **Source**: 6bf21519

### D11: Frame captures take priority over foreground feeds and active-tab compression

- **What**: `Tab` adds `frame_waiting`, leaf `frame_gate` (lock order `render -> term -> frame_gate`), and `last_output_ms` so `Tab::feed_run` yields between 8 KiB foreground slices (draining replies before unlocking) and `vt-compress` yields and paces active-tab steps at 25 ms whenever `FrameWait::enter` signals a waiting frame, while exposing lock-free `VtNative.recentlyActive` and `VtNative.compressAll(excludeTab)`.
- **Why**: 64 KiB `appine_vt_feed` holds, unfair bionic mutex barging, 1 ms active-tab `vt-compress` steps, and foreground `compressAll` could starve UI frames under high-throughput console output.
- **Tradeoffs**: `Tab` grows slightly and foreground reads split into 8 KiB feed calls when a frame arrives mid-burst, while uncontended reads still complete in one lock hold.
- **Watch out**: On-device frame pacing under heavy continuous output and Android < 14 memory pressure has been verified by builds and unit tests only and still needs physical-device profiling.
- **Source**: 870c9810

### D12: `vt-pump` caches synced fallback titles across chunks using a reset epoch

- **What**: `Tab` adds `title_reset_epoch: AtomicU64` (bumped under `term` when `VtNative_reset` clears `Term.1`) and `TitleSync` caches the last synchronized fallback title per pump so unchanged `update.title` values skip re-locking `Tab::term` under both `PROMPT_FULL` and `PROMPT_ASH`.
- **Why**: `VtNative_pump` previously re-acquired `Tab::term` on every 64 KiB output chunk to compare `term.1` against `update.title` even when steady-state output produced the same fallback title.
- **Tradeoffs**: Adds one atomic field on `Tab` and one `Acquire` load per output chunk whenever `update.title` is `Some`.
- **Watch out**: Any future code path that clears or mutates `Term.1` outside `TitleSync::sync` must also bump `Tab::title_reset_epoch` while holding `term`, or `vt-pump` can skip re-syncing `Term.1`.
- **Source**: 52f254c5

### D13: Lock-free frame dirty tracking, retryable compression startup, and post-copy snapshot commits harden native terminal entrypoints

- **What**: Arm `Tab::frame_dirty: AtomicBool` on every terminal-mutating entrypoint so clean incremental `VtNative.frame` calls return `null` without locking, switch `COMPRESSOR` from `Once` to `Mutex<bool>`, clear `command_start`/`was_at_prompt` in `reset_prompt_state`, check `buf_reserve` before arming `tmux_control`, and commit `SNAPSHOT_TAKEN` via `appine_vt_snapshot_committed` only after the JNI `byte[]` copy succeeds.
- **Why**: Pure UI redraws were taking native locks for unchanged frames, a single compressor thread spawn error permanently disabled compression, resets left stale prompt-timing state, tmux control armed before buffer-space checks, and failed JNI snapshot copies could mark snapshots as taken.
- **Tradeoffs**: Every future terminal-mutating JNI entrypoint in `vt.rs` must call `tab.mark_frame_dirty()`.
- **Watch out**: Omitting `mark_frame_dirty()` on a new mutator delays rendering until the next output or full frame capture.
- **Source**: 0dbe5b03

### D14: libghostty-vt 1.1.0 delegates mouse last-cell tracking, exposes XTSHIFTESCAPE via JNI, and extends settle() resets

- **What**: Enable `GHOSTTY_MOUSE_ENCODER_OPT_TRACK_LAST_CELL` in `wrap()`, remove manual `vt->mouse_x`/`vt->mouse_y` fields, expose `appine_vt_mouse_shift_capture` / `VtNative.mouseShiftCapture` (52 JNI entry points), and reset `XTSHIFTESCAPE` (`CSI > 0 s`) plus private mode 9001 (`CSI ? 9001 l`) in `settle()` on snapshot restore.
- **Why**: `libghostty-vt` 1.1.0 exposes `XTSHIFTESCAPE`, preserves mode 9001 across `DECSTR`, and fixes mouse-encoder last-cell tracking across unchanged terminal or size calls.
- **Tradeoffs**: Adds one JNI entry point queried only on mouse `ACTION_DOWN` with Shift held during tracking instead of expanding or repurposing `VtFrame` header bytes.
- **Watch out**: Snapshots saved under 1.0.0 fall back once to transcript replay on upgrade, and on-device snapshot restore under 1.1.0 still needs hardware verification.
- **Source**: 73fd1427

## Superseded

- ~~Counting ash prompt rows above the input resumed after background output (android/vt D6)~~ → replaced by **D5** in acc5a7a0 (2026-11-25)
- ~~Condensing `android/vtcore.md` in place on its `2026-11-26` verification baseline (D3 in e0719858, 5980ca1d)~~ → replaced by **D3**'s full source-verified refresh in f4140be4 (2026-12-16, implicit refinement)
