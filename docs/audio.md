# Guest Audio Support Design

> **Status**: Proposed (2026-12-12).
>
> **Scope**: Native virtual ALSA playback in `core/kernel` (`/dev/snd/*`, `/proc/asound/*`, `/sys/class/sound/*`) paired with an in-process NDK AAudio backend in `hosts/android` (`android/native`), leaving extension points for future microphone capture.
>
> **Key references**: `core/kernel/src/{gpu.rs,fd.rs,mm.rs,machine.rs,pseudo.rs}`, `core/kernel/src/vfs/dev.rs`, `core/kernel/src/syscall/{gpu.rs,fs.rs,mem.rs,poll.rs}`, `hosts/android/src/{lib.rs,gpu.rs}`, `hosts/android/build.rs`, `docs/mobile-gpu.md`, and `.agents/maps/{kernel/files,kernel/vfs,kernel/mm,kernel/hostmem,kernel/poll,kernel/procfs,kernel/sysfs,android/native,android/service}.md`.

---

## Summary of Design Decisions

| Area | Decision | Rationale |
| --- | --- | --- |
| **Direction and scope** | Playback first; reserve capture extension points | Covers `aplay`, `mpv`, `ffmpeg`, TTS, and audio libraries with zero new Android permissions or foreground service types. Keeping `Direction` in the kernel trait and device layout lets `pcmC0D0c` slot in later without redesigning the ABI. |
| **Guest interface** | Native virtual ALSA devices (`/dev/snd/*`, `/proc/asound/*`, `/sys/class/sound/*`) | Matches Appine's user-space kernel model (parallel to `/dev/dri/renderD128` for GPU). Works with unmodified Alpine and Debian programs without a guest daemon, custom `.so` plugins, or `PULSE_SERVER` setup. |
| **Host coverage** | Real backend on Android only; mock backend for tests; `appine-run` CLI disabled by default | Matches GPU host scoping. Keeps CI and the Docker dev container free of host audio dependencies while letting kernel tests inspect rendered PCM frames directly. |
| **Android backend** | Direct NDK `libaaudio` (`AAUDIO_SHARING_MODE_SHARED`), in-process | `minSdk` is 30 (Android 11), where NDK 29 ships stable AAudio with system resampling and native mixing. Avoids third-party C++ dependencies, extra notice maintenance, JNI data copies, and a separate helper process. |
| **Concurrency and transfer** | 16 concurrent playback substreams; `RW_INTERLEAVED` and `MMAP_INTERLEAVED` (with `SYNC_PTR`) | Each open playback substream binds its own `SHARED` AAudio stream so Android's AudioFlinger mixes multiple guest processes natively. Supporting `MMAP_INTERLEAVED` alongside `RW_INTERLEAVED` enables `mpv`, `dmix`, PulseAudio, and PipeWire. |
| **Formats and mixer** | Native `U8`, `S16_LE`, `S24_LE`, `S24_3LE`, `S32_LE`, `FLOAT_LE`; 1–2 channels; 8–192 kHz; internal software Master volume and mute | Accepting common PCM formats directly lets `hw:0,0` and `default` work without modifying `/etc/asound.conf`. Software Master gain and mute stay scoped to Appine and never mutate Android's system media volume. |
| **Daemon compatibility** | Full ALSA scheduling semantics, control events + TLV, and `/dev/snd/timer` | Supports guest-installed PulseAudio or PipeWire using the virtual card as an ALSA sink (`stop_threshold >= boundary`, `REWIND`/`FORWARD`, monotonic timestamps, dB TLV, control `poll`/`read`, and system timer). |
| **Performance mode** | Adaptive: `NONE` by default, `LOW_LATENCY` when requested period/buffer <= 10 ms | Keeps battery usage low and absorbs Tier 1 DBT compilation jitter during media playback while granting low latency to interactive clients that ask for short periods. |
| **Settings and lifecycle** | Enabled by default, lazy AAudio open, no Settings toggle | Opening AAudio streams only when a guest prepares playback costs zero idle resources and requires no permissions, so no toggle is needed in Settings. |
| **Focus, routing, background** | `USAGE_MEDIA` without grabbing AudioFocus; automatic route-change reconnect; continues in background and under Privacy Mode lock | Short chimes and TTS do not pause other music apps. Bluetooth/headset changes reconnect transparently in AAudio's error handler. Background playback follows existing `RunPolicy` and stops cleanly on kernel shutdown or restart. |
| **Guest permissions** | `/dev/snd/*` mode `0666` (`0:0`); no `/etc/asound.conf` edits or bundled packages | Unprivileged UID 1000 shells play audio out of the box without group changes, matching `/dev/dri/renderD128`. |

---

## End-to-End Architecture

```text
Guest processes (aplay, mpv, ffmpeg, sox, PipeWire, PulseAudio)
  │  open / ioctl / mmap / read / write / poll / epoll
  ▼
core/kernel
  ├─ /dev/snd/controlC0 (116:0)  ──► Card info, software Master volume/mute, TLV, chmap, ctl events
  ├─ /dev/snd/pcmC0D0p (116:16)  ──► Up to 16 independent playback substreams (RW + MMAP + SYNC_PTR)
  ├─ /dev/snd/timer    (116:33)  ──► System clock timer for dmix / audio daemons
  ├─ /proc/asound/* & /sys/class/sound/* & /sys/dev/char/116:*
  └─ AudioBackend / AudioStream traits (lock-free atomic ring + host eventfd wakeup)
        │
        ├─ Tests: MockAudioBackend (in-memory frame capture, deterministic clock step)
        └─ Android (hosts/android/src/audio.rs): NDK libaaudio
              ├─ Main/syscall thread: open/prepare/start/pause/drop/close streams off the BKL
              ├─ AAudio RT callback: lock-free ring read -> format convert -> atomic gain -> write out
              │                      -> update hw_ptr & monotonic tstamp -> signal eventfd
              └─ Reconnect worker: handles AAUDIO_ERROR_DISCONNECTED on Bluetooth/headset switch
```

---

## Architecture by Module

### 1. Host Audio Interface (`core/kernel/src/audio.rs`)

Define a host-agnostic backend trait in `core/kernel`, following the same boundary pattern as `core/kernel/src/gpu.rs`. No guest pointer crosses the host interface.

```rust
pub enum Direction {
    Playback,
    // Reserved for future pcmC0D0c capture support.
}

pub enum SampleFormat {
    U8,
    S16Le,
    S24Le,
    S24_3Le,
    S32Le,
    FloatLe,
}

pub enum LatencyHint {
    Default,
    LowLatency,
}

pub struct StreamParams {
    pub direction: Direction,
    pub format: SampleFormat,
    pub channels: u32,
    pub rate: u32,
    pub period_frames: u32,
    pub buffer_frames: u32,
    pub latency: LatencyHint,
}
```

#### Shared Ring Buffer and Atomic State

Each prepared PCM substream allocates one page-aligned shared ring buffer (`SharedRing`) backed by an anonymous host memory mapping (or `memfd` mapping compatible with `kernel/hostmem` and `Mm::mmap_gpu`-style foreign/shared mappings):

- **Ring payload**: Guest writes interleaved frames into the ring either via `SNDRV_PCM_IOCTL_WRITEI_FRAMES` / `write(2)` (kernel copies from user memory) or directly through `mmap(2)` (`MAP_SHARED`, offset `0`).
- **Atomic control block** (`Arc<RingState>`): Shared between the kernel substream and the host audio callback, holding only atomics (`Acquire`/`Release` ordering):
  - `appl_ptr: AtomicU64` (monotonic frame count written by the guest, modulo `boundary` in ALSA ABI)
  - `hw_ptr: AtomicU64` (monotonic frame count consumed by the host callback)
  - `tstamp_sec: AtomicI64`, `tstamp_nsec: AtomicI64` (`CLOCK_MONOTONIC` / `CLOCK_MONOTONIC_RAW` snapshot at the last `hw_ptr` update)
  - `state: AtomicU32` (`OPEN`, `SETUP`, `PREPARED`, `RUNNING`, `XRUN`, `DRAINING`, `PAUSED`, `DISCONNECTED`)
  - `stop_threshold: AtomicU64`, `avail_min: AtomicU64`, `silence_threshold: AtomicU64`, `silence_size: AtomicU64`
  - `delay_frames: AtomicU32` (extra host pipeline latency reported by `AAudioStream_getTimestamp` or burst size)
  - `master_gain: AtomicU32` (card-wide reference to the linear `f32` gain bits derived from Master volume + mute switch)
  - `wake_fd: RawFd` (non-blocking host `eventfd` signaled when `avail` crosses `avail_min`, a period finishes, drain completes, or `XRUN` triggers)

#### Backend Traits

- `AudioBackend: Send + Sync`:
  - `open_playback(&self, params: &StreamParams, ring: Arc<SharedRing>) -> Result<Arc<dyn AudioStream>, Errno>`
  - `shutdown(&self)` (closes active streams immediately during machine teardown)
- `AudioStream: Send + Sync`:
  - `start(&self) -> Result<(), Errno>`
  - `stop(&self)` (immediate drop)
  - `pause(&self, paused: bool) -> Result<(), Errno>`
  - `close(&self)` (idempotent teardown, joins or detaches reconnect work)

`Machine::start_with_devices` (generalizing `Machine::start_with_renderer` in `core/kernel/src/machine.rs`) accepts both `gpu: Option<Arc<dyn Renderer>>` and `audio: Option<Arc<dyn AudioBackend>>`. `Kernel` holds `audio: Option<Arc<AudioCard>>` where `AudioCard` owns the card-wide mixer state, control event queues, substream slot table (16 playback slots), and `Arc<dyn AudioBackend>`.

---

### 2. Device Nodes, `/proc/asound`, and `/sys/class/sound`

Affected modules: `kernel/vfs`, `kernel/files`, `kernel/procfs`, `kernel/sysfs`.

#### `/dev/snd/*` Registration (`core/kernel/src/vfs/dev.rs`)

When `audio.is_some()`, boot devtmpfs population creates `/dev/snd` (`0755`, `0:0`) using Linux's classic static ALSA minor layout (major `116`, `CONFIG_SND_DYNAMIC_MINORS=n`):

| Device path | Major:Minor | Mode | Owner | Purpose |
| --- | --- | --- | --- | --- |
| `/dev/snd/controlC0` | `116:0` | `0666` | `0:0` | Card 0 control and mixer interface |
| `/dev/snd/pcmC0D0p` | `116:16` | `0666` | `0:0` | Card 0, device 0 playback PCM (16 substreams) |
| `/dev/snd/timer` | `116:33` | `0666` | `0:0` | ALSA global timer |
| *(`/dev/snd/pcmC0D0c`)* | *(`116:24`)* | *(`0666`)* | *(`0:0`)* | *Reserved for future capture support* |

When `audio` is `None` (CLI default or tests without audio), none of `/dev/snd/*`, `/proc/asound/*`, or `/sys/class/sound/*` exist, and opening a manually `mknod`ed major `116` node returns `ENXIO`.

#### `/proc/asound` (`core/kernel/src/pseudo.rs`, `kernel/procfs`)

Expose read-only synthetic files queried by `aplay -l`, `alsa-lib`, `amixer`, PulseAudio, and PipeWire:

- `/proc/asound/version`: `Advanced Linux Sound Architecture Driver Version k6.12.0.`
- `/proc/asound/cards`:
  ```text
   0 [Appine         ]: Appine - Appine Virtual Audio
                        Appine Virtual Audio
  ```
- `/proc/asound/devices`: lists control (`0-0`), playback (`0-0`), and timer (`33`).
- `/proc/asound/pcm`: `00-00: Appine PCM : Appine PCM : playback 16`
- `/proc/asound/timers`: `G0: system timer : 1000.000us (10000000 ticks)`
- `/proc/asound/Appine` -> symlink to `card0`
- `/proc/asound/card0/id`: `Appine\n`
- `/proc/asound/card0/pcm0p/info` and `/proc/asound/card0/pcm0p/sub<0..15>/{info,status,hw_params,sw_params}`

#### `/sys/class/sound` and `/sys/dev/char` (`core/kernel/src/pseudo.rs`, `kernel/sysfs`)

PulseAudio (`module-alsa-card` / `acp`) and PipeWire (`spa-alsa`) inspect sysfs to enumerate sound cards without `udevd`:

- `/sys/class/sound/card0/{id,number,uevent}` (and `device` / `subsystem` symlinks matching the conditional platform pattern used by `SYS_GPU`)
- `/sys/class/sound/controlC0/{dev,uevent}` (`116:0`)
- `/sys/class/sound/pcmC0D0p/{dev,uevent}` (`116:16`)
- `/sys/class/sound/timer/{dev,uevent}` (`116:33`)
- `/sys/dev/char/116:{0,16,33}` symlinks pointing to the corresponding `/sys/class/sound/*` nodes

---

### 3. Virtual ALSA Subsystems (`core/kernel/src/syscall/audio.rs`)

Add `FileKind::AlsaControl`, `FileKind::AlsaPcm`, and `FileKind::AlsaTimer` to `core/kernel/src/fd.rs`. All ALSA structs use exact Linux 6.12 `aarch64` ABI layouts (`include/uapi/sound/asound.h`).

#### A. Control Device (`/dev/snd/controlC0`)

Supports enumeration, software mixer controls, dB TLV metadata, channel maps, and event subscriptions:

- **Core ioctls**:
  - `SNDRV_CTL_IOCTL_PVERSION` (`0x00020009`, ALSA control protocol 2.0.9)
  - `SNDRV_CTL_IOCTL_CARD_INFO` (card `0`, id `"Appine"`, driver `"Appine"`, name `"Appine Virtual Audio"`, longname `"Appine Virtual Audio"`, mixername `"Appine Mixer"`)
  - `SNDRV_CTL_IOCTL_PCM_NEXT_DEVICE` (returns `0`, then `-1`)
  - `SNDRV_CTL_IOCTL_PCM_INFO` (playback device `0`, `subdevices_count = 16`, live `subdevices_avail`, `SNDRV_PCM_STREAM_PLAYBACK`; returns `ENOENT` for capture stream until implemented)
  - `SNDRV_CTL_IOCTL_PCM_PREFER_SUBDEVICE` (records per-fd preferred subdevice, `-1` for auto)
  - `SNDRV_CTL_IOCTL_ELEM_LIST`, `ELEM_INFO`, `ELEM_READ`, `ELEM_WRITE`, `TLV_READ`
  - `SNDRV_CTL_IOCTL_SUBSCRIBE_EVENTS`
- **Exposed mixer elements**:
  1. `Master Playback Volume` (`SNDRV_CTL_ELEM_IFACE_MIXER`, `INTEGER`, 1 channel, range `0..=100`, default `100`):
     - `TLV_READ` returns `SNDRV_CTL_TLVT_DB_MINMAX_MUTE` (`-6000` to `0` cB, i.e., `-60 dB` to `0 dB`, mute at `0`) so `alsamixer`, PulseAudio, and PipeWire map percentage steps to perceptual dB accurately.
     - Linear gain conversion (`10^(dB / 20)`, `0.0` at `0` or muted) stores atomically in `AudioCard::master_gain` and takes effect on the next AAudio callback burst with zero glitch.
  2. `Master Playback Switch` (`SNDRV_CTL_ELEM_IFACE_MIXER`, `BOOLEAN`, 1 channel, default `1` / unmuted).
  3. `Playback Channel Map` (`SNDRV_CTL_ELEM_IFACE_PCM`, device `0`, `INTEGER`, 2 values): exposes `[SNDRV_CHMAP_FL, SNDRV_CHMAP_FR]` (and `[SNDRV_CHMAP_MONO]` via `TLV_READ` `SNDRV_CTL_TLVT_CHMAP_FIXED` container) so `alsa-lib`, `mpv`, PulseAudio, and PipeWire detect mono/stereo speaker maps without fallback warnings.
- **Control events**:
  - When a client enables `SUBSCRIBE_EVENTS`, writes to `Master Playback Volume` or `Master Playback Switch` append a `struct snd_ctl_event` (`SNDRV_CTL_EVENT_ELEM`, `SNDRV_CTL_EVENT_MASK_VALUE`) to every subscribed control fd's bounded queue and wake `kernel/poll` (`POLLIN | POLLRDNORM`).
  - `read(2)` drains queued `snd_ctl_event` records (blocking or returning `EAGAIN` according to `O_NONBLOCK`).

#### B. PCM Playback Device (`/dev/snd/pcmC0D0p`)

Each `open("/dev/snd/pcmC0D0p", ...)` allocates a free substream slot (`0..16`). If all 16 slots are busy, `open` returns `EAGAIN` (with `O_NONBLOCK`) or `EBUSY`. Closing the last fd reference to an open file description stops the host stream and releases the slot.

- **Hardware parameter space (`SNDRV_PCM_IOCTL_HW_REFINE` / `HW_PARAMS`)**:
  - Access masks: `SNDRV_PCM_ACCESS_RW_INTERLEAVED`, `SNDRV_PCM_ACCESS_MMAP_INTERLEAVED`
  - Format masks: `U8`, `S16_LE`, `S24_LE`, `S24_3LE`, `S32_LE`, `FLOAT_LE`
  - Subformat: `SNDRV_PCM_SUBFORMAT_STD`
  - Channels: `1..=2`
  - Rate: `8000..=192000` Hz (continuous range; AAudio resamples in shared mode)
  - Period size: `64..=16384` frames (constrained by period time `2 ms..=500 ms`)
  - Periods: `2..=16`
  - Buffer size: `128..=131072` frames (page-rounded allocation for `mmap`)
  - `info` flags: `SNDRV_PCM_INFO_MMAP | SNDRV_PCM_INFO_MMAP_VALID | SNDRV_PCM_INFO_INTERLEAVED | SNDRV_PCM_INFO_BLOCK_TRANSFER | SNDRV_PCM_INFO_PAUSE | SNDRV_PCM_INFO_RESUME | SNDRV_PCM_INFO_NO_PERIOD_WAKEUP`
  - Constraint solver: implements the standard ALSA interval refinement rules (`rate * period_time == period_size`, `buffer_size == period_size * periods`, `frame_bits == sample_bits * channels`, `period_bytes`, `buffer_bytes`, `tick_time`) so `alsa-lib`'s `snd_pcm_hw_params_set_*` convergence loop succeeds identically to mainline Linux.
- **Software parameters (`SNDRV_PCM_IOCTL_SW_PARAMS`)**:
  - `tstamp_mode` (`NONE` / `ENABLE`), `tstamp_type` (`GETTIMEOFDAY`, `MONOTONIC`, `MONOTONIC_RAW`)
  - `period_step`, `avail_min`, `start_threshold`, `stop_threshold`, `silence_threshold`, `silence_size`
  - `boundary`: largest power-of-two multiple of `buffer_size` fitting in `i64::MAX / 2` (matching Linux `snd_pcm_sw_params`), returned in `sw_params.boundary` so `stop_threshold = boundary` disables XRUN cleanly for PulseAudio and PipeWire.
- **Memory mapping (`mmap` + `SYNC_PTR`)**:
  - `mmap` at offset `0` (PCM data ring buffer): maps the substream's page-aligned `SharedRing` into the guest address space using `kernel/mm` / `kernel/hostmem` (`MAP_SHARED`, read/write), retaining an `Arc` to the host backing until all guest VMAs unmap (surviving `fork` and `close`, matching GPU buffer lifetimes). Buffer allocation size rounds up to the host page size (`4 KiB` or `16 KiB` on 16 KiB-page Android devices).
  - `mmap` at `SNDRV_PCM_MMAP_OFFSET_STATUS` (`0x80000000`) or `SNDRV_PCM_MMAP_OFFSET_CONTROL` (`0x81000000`): returns `ENXIO`. On arm64 Linux, `alsa-lib` treats `ENXIO` on status/control mmap as the standard signal to use `SNDRV_PCM_IOCTL_SYNC_PTR` for pointer synchronization.
  - `SNDRV_PCM_IOCTL_SYNC_PTR`: atomically exchanges `appl_ptr` and `avail_min` (per `SNDRV_PCM_SYNC_PTR_APPL` / `AVAIL_MIN` flags) and returns live `state`, `hw_ptr`, `tstamp`, and `suspended_state` (triggering auto-start when `state == PREPARED` and buffered frames reach `start_threshold`).
- **PCM control and data ioctls**:
  - `PVERSION` (`0x00020011`, PCM protocol 2.0.17), `INFO`, `TTSTAMP`, `USER_PVERSION`
  - `HW_REFINE`, `HW_PARAMS`, `HW_FREE`, `SW_PARAMS`
  - `PREPARE`, `START`, `DROP`, `DRAIN`, `PAUSE`, `RESET`, `RESUME`
  - `STATUS` / `STATUS_EXT`, `HWSYNC`, `DELAY`, `SYNC_PTR`
  - `WRITEI_FRAMES` (and `write(2)`), `REWIND`, `FORWARD`
  - `CHANNEL_INFO` (returns `offset = 0`, `first = ch * sample_bits`, `step = frame_bits` for interleaved mmap)
- **Auto-start, drain, pause, and XRUN rules**:
  - **Auto-start**: In `PREPARED` state, when `buffered >= start_threshold` (via `WRITEI_FRAMES`, `write`, or `SYNC_PTR` advancing `appl_ptr`), the substream calls `AudioStream::start()` (outside the BKL) and enters `RUNNING`.
  - **XRUN vs freewheeling**: In `RUNNING` state, when `avail >= stop_threshold` (underrun when `stop_threshold <= buffer_size`), the callback transitions `state` to `XRUN`, outputs silence, and signals `wake_fd`. When `stop_threshold >= boundary`, the callback outputs silence on underrun without entering `XRUN`, letting PulseAudio and PipeWire rewind and refill without XRUN recovery.
  - **Rewind / Forward**: `REWIND` moves `appl_ptr` backward by up to the unconsumed buffered frames (clamped so it never crosses `hw_ptr`); `FORWARD` moves `appl_ptr` forward by up to available space.
  - **Drain**: `DRAIN` sets `state = DRAINING` (starting the stream first if `PREPARED` with buffered frames) and waits (releasing the BKL while blocked, interruptible by signals unless non-blocking) until `hw_ptr >= appl_ptr`, then stops the stream and enters `SETUP`.
  - **Pause**: `PAUSE(1)` pauses the AAudio stream and preserves `hw_ptr`/`appl_ptr`; `PAUSE(0)` resumes playback.

#### C. Poll and Epoll Integration (`core/kernel/src/syscall/poll.rs`)

- Each PCM substream holds a non-blocking host `eventfd` (`EFD_NONBLOCK | EFD_CLOEXEC`).
- In `poll.rs`, `readiness()` computes the ALSA event mask directly from the substream's atomic state without blocking:
  - `PREPARED` / `RUNNING`: `POLLOUT | POLLWRNORM` when `avail >= avail_min`
  - `XRUN` / `DISCONNECTED` / `OPEN` / `SETUP`: `POLLOUT | POLLWRNORM | POLLERR`
  - `PAUSED` / `DRAINING`: `0` (not writable until resumed/drained)
- Because `eventfd` reports host `POLLIN` while ALSA playback wants guest `POLLOUT`, `poll.rs` registers the `eventfd` for wakeup in `Epoll::host_epoll` (or `ppoll` host wait) and re-evaluates ALSA `readiness()` upon wakeup (draining the `eventfd` counter when re-arming). This keeps `ppoll`, `pselect6`, and level/edge-triggered `epoll` accurate without ever translating host `POLLIN` into guest `POLLIN`.

#### D. Timer Device (`/dev/snd/timer`)

Implements Linux's global system timer (`SNDRV_TIMER_CLASS_GLOBAL`, `SNDRV_TIMER_SCLASS_NONE`, `SNDRV_TIMER_GLOBAL_SYSTEM`) required by `alsa-lib` `dmix` and audio daemons:

- Ioctls: `SNDRV_TIMER_IOCTL_PVERSION` (`0x00020007`), `NEXT_DEVICE`, `TREAD` / `TREAD64`, `GINFO`, `GPARAMS`, `GSTATUS`, `SELECT`, `INFO`, `PARAMS`, `STATUS`, `START`, `STOP`, `CONTINUE`, `PAUSE`.
- Backed by a host `timerfd` (`CLOCK_MONOTONIC`, `TFD_NONBLOCK | TFD_CLOEXEC`) armed on `START` with the requested `ticks * resolution` interval and monitored directly by `kernel/poll` (`POLLIN | POLLRDNORM`). `read(2)` returns `struct snd_timer_read` (or `struct snd_timer_tread` when `TREAD` is enabled).

---

### 4. Android AAudio Backend (`hosts/android/src/audio.rs`, `hosts/android/build.rs`)

#### Build and Linking

- Link NDK `libaaudio` directly (`println!("cargo:rustc-link-lib=aaudio");` in `hosts/android/build.rs`).
- Zero third-party crates, zero C++ runtime dependencies, zero new entries in `android/app/src/main/assets/notices/`.
- Minimum API level is already 30 (`AAudio` stabilized in API 26; `AAudioStreamBuilder_setFormat(PCM_I32)` is API 31+, so on API 30 we open `AAUDIO_FORMAT_PCM_FLOAT` or `AAUDIO_FORMAT_PCM_I16` and convert all guest formats cleanly in the callback).

#### Stream Configuration

When `open_playback` runs (outside the BKL, lazily on `PREPARE` / `START`):

- `direction`: `AAUDIO_DIRECTION_OUTPUT`
- `sharingMode`: `AAUDIO_SHARING_MODE_SHARED` (enables AudioFlinger multi-stream mixing and hardware/system sample-rate conversion)
- `usage`: `AAUDIO_USAGE_MEDIA`
- `contentType`: `AAUDIO_CONTENT_TYPE_MUSIC`
- `format`: `AAUDIO_FORMAT_PCM_FLOAT` (simplifies uniform conversion and software gain scaling across `U8`/`S16_LE`/`S24_LE`/`S24_3LE`/`S32_LE`/`FLOAT_LE` with headroom and clamping; fallback to `AAUDIO_FORMAT_PCM_I16` if a device rejects float)
- `sampleRate`: guest requested rate (`8000..=192000`)
- `channelCount`: guest requested channels (`1` or `2`)
- `performanceMode`:
  - `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY` when guest requested period duration `<= 10 ms` (or buffer `<= 20 ms`)
  - `AAUDIO_PERFORMANCE_MODE_NONE` otherwise
- No `AudioManager.requestAudioFocus()` call: Appine mixes into Android media output without pausing other audio apps.

#### Lock-Free Real-Time Data Callback

The AAudio data callback executes on Android's high-priority audio thread and obeys strict real-time invariants:

1. **Zero BKL, zero mutexes, zero heap allocations, zero blocking syscalls.**
2. Reads `state`, `appl_ptr`, `hw_ptr`, `stop_threshold`, `avail_min`, `silence_threshold`, `silence_size`, and `master_gain` with atomics.
3. If `state != RUNNING && state != DRAINING`: fills the AAudio output buffer with zeros and returns `AAUDIO_CALLBACK_RESULT_CONTINUE` (or `STOP` once closed/paused).
4. Computes `available_to_read = appl_ptr.wrapping_sub(hw_ptr)` (clamped to `buffer_frames`):
   - Reads `min(num_frames, available_to_read)` frames from the shared ring buffer, converts from `StreamParams::format` to `f32`, multiplies by `master_gain` (soft-clamped to `[-1.0, 1.0]`), and writes into AAudio's output buffer.
   - If `available_to_read < num_frames`: fills the remaining frames with silence.
     - In `DRAINING` state: once `hw_ptr == appl_ptr`, transitions `state` to `SETUP`, signals `wake_fd`, and returns `AAUDIO_CALLBACK_RESULT_STOP`.
     - In `RUNNING` state: if post-advance free space `>= stop_threshold` (with `stop_threshold < boundary`), transitions `state` to `XRUN`, signals `wake_fd`, and returns `AAUDIO_CALLBACK_RESULT_STOP`. Otherwise (freewheeling mode for PulseAudio/PipeWire), continues advancing `hw_ptr`.
   - Honors ALSA `silence_threshold` / `silence_size` by zeroing consumed ring slots when configured.
5. Updates `hw_ptr`, reads `CLOCK_MONOTONIC` (and `AAudioStream_getTimestamp` delta for `delay_frames`), stores `tstamp_sec`/`tstamp_nsec`, and writes `1u64` to `wake_fd` (`libc::write` on `EFD_NONBLOCK` `eventfd`, ignoring `EAGAIN`) whenever `avail >= avail_min`, a period boundary crossed, drain finished, or `XRUN` occurred.

#### Route-Change Recovery (`AAudioStream_errorCallback`)

When Bluetooth headphones connect/disconnect or wired audio routing changes, Android invalidates the active AAudio stream and invokes `errorCallback` with `AAUDIO_ERROR_DISCONNECTED`:

- The error callback never calls `AAudioStream_close` on the callback thread (forbidden by AAudio's threading rules). Instead, it signals a lightweight per-backend reconnect worker thread (or dedicated per-stream reconnect task) holding a weak/owned stream handle.
- The reconnect worker closes the disconnected `AAudioStream`, builds and starts a fresh `AAudioStream` with the same `StreamParams` attached to the **same** `Arc<SharedRing>`, and resumes draining frames from the current `hw_ptr`.
- While reconnecting (typically 20–80 ms), the guest ring keeps its `RUNNING` state and pointers intact; playback resumes without returning `EIO` or `ENODEV` to the guest.
- If reopening fails after bounded retries (for example, when `audioserver` is unavailable), the worker logs a warning, marks `state = DISCONNECTED`, and wakes `wake_fd` so the guest receives `ENODEV` instead of hanging.

#### Android Service Lifecycle, Privacy, and Wake Locks

- **Machine start (`hosts/android/src/lib.rs`)**: `Native.start` always constructs `AndroidAudioBackend` and passes it to `Machine::start_with_devices`. No JNI signature change is required in `Native.kt` or `TerminalService.kt` because audio is always enabled and lazy.
- **Shutdown / Stop / Restart**: `Machine::shutdown`, `Machine::stop`, and `Machine::drop` call `AudioBackend::shutdown()`, which closes every open `AAudioStream` (outside the BKL) and terminates any pending reconnect worker before releasing shared ring mappings.
- **Background, lock screen, and Privacy Mode**:
  - Active playback continues in the background and while the screen is off.
  - Wake locks continue to follow `Settings.runPolicy` (`SLEEP` / `BUSY` / `ALWAYS`) unchanged; under `BUSY`, active audio decoding/playback registers guest CPU time and keeps the wake lock alive until 30 s after playback stops.
  - Privacy Mode locking (`Privacy.locked`) shields UI, clipboard, notifications, and file access without muting or interrupting guest audio streams.

---

## Key Invariants and Edge Cases

1. **BKL isolation**: `AudioBackend::open_playback`, `AudioStream::start/stop/pause/close`, and `DRAIN` waits all run **outside** the Big Kernel Lock. Calling AAudio Binder IPC under the BKL would trigger the 2 s BKL watchdog during audio routing changes or audioserver stalls.
2. **Shared mapping lifetime**: A guest process can `mmap` `/dev/snd/pcmC0D0p`, `fork`, `close` the fd, or call `HW_FREE` while the VMA stays mapped. `SharedRing` owns its backing host allocation behind an `Arc`; `HW_FREE` detaches the stream from the card while existing VMAs stay backed until `munmap` or `Mm::release`.
3. **16 KiB host page alignment**: On 16 KiB-page Android devices, `SharedRing`'s backing allocation rounds up to the host page size (`hal::page_size()`) so `mmap` satisfies host and guest page-alignment invariants without partial-page exposure.
4. **Non-blocking and signal interruption**: Blocking `WRITEI_FRAMES` / `write` / `DRAIN` sleeps use Appine's standard interruptible wait loop (`EINTR` / `ERESTARTSYS` handling) and re-check `state` on wakeup so `Ctrl-C` stops `aplay` or `mpv` without delay.
5. **Substream cleanup on process kill**: When a guest process dies (`SIGKILL` or OOM kill), closing its fd table drops `FileKind::AlsaPcm`, stops its AAudio stream, and frees its substream slot without leaking audio threads or hardware sessions.

---

## Testing and Verification

### 1. Kernel Unit and Integration Tests (`scripts/dev cargo test --workspace`)

Implement a deterministic `MockAudioBackend` in `core/kernel` tests that captures rendered PCM samples in memory and steps `hw_ptr` on demand:

- **Device & discovery**: `/dev/snd/{controlC0,pcmC0D0p,timer}`, `/proc/asound/*`, and `/sys/class/sound/*` appear only when an `AudioBackend` is attached; absent in default `Machine::start`.
- **Control & mixer**: `CARD_INFO`, `PCM_INFO`, `ELEM_LIST`/`INFO`/`READ`/`WRITE`, `TLV_READ` dB bounds, `Playback Channel Map`, `SUBSCRIBE_EVENTS` + `poll`/`read` delivery across two control fds, and Master volume/mute scaling verified directly against captured samples.
- **PCM RW and MMAP**: `HW_REFINE`/`HW_PARAMS` constraint convergence, `S16_LE`/`S32_LE`/`FLOAT_LE`/`U8`/`S24_LE`/`S24_3LE` sine-wave round-trip fidelity, `MMAP_INTERLEAVED` + `SYNC_PTR` (`ENXIO` on status/control mmap), `POLLOUT` readiness, `DRAIN`, `DROP`, `PAUSE`/`RESUME`, `XRUN` (`EPIPE` recovery), freewheeling (`stop_threshold == boundary`) + `REWIND`/`FORWARD`, and 16 concurrent substreams + 17th `EBUSY`.
- **Lifecycle**: `SIGKILL` mid-playback, `fork` with mmapped ring buffer, and `Machine::shutdown` close all mock streams with zero leaks.
- **Timer**: `/dev/snd/timer` system timer `START`/`STOP`/`poll`/`read` ticks.

### 2. Android Device Verification (Alpine 3.24 and Debian 13)

Test on physical ARM64 hardware (including Bluetooth/headset route changes and background playback) across both distributions as UID 1000:

| Workload | Packages (Alpine / Debian) | What it verifies |
| --- | --- | --- |
| `aplay -l`, `aplay -L`, `aplay` (WAV) | `alsa-utils` | Card discovery, `/proc/asound`, `/sys/class/sound`, `RW_INTERLEAVED`, `DRAIN` |
| `speaker-test -t sine -c 2` and `speaker-test -M` | `alsa-utils` | Continuous playback, both RW and `MMAP_INTERLEAVED` + `SYNC_PTR` |
| `amixer`, `alsamixer` | `alsa-utils` | Master volume dB curve, mute toggle, live control event updates, system volume untouched |
| Concurrent playback (`aplay` + `speaker-test` together) | `alsa-utils` | Multi-substream AudioFlinger mixing without `EBUSY` |
| `mpv --ao=alsa`, `ffmpeg -f alsa default`, `sox` | `mpv`, `ffmpeg`, `sox` | Real decoders, arbitrary sample rates, seeking (`DROP`/`PREPARE`), `PAUSE`, `DELAY` |
| Guest PulseAudio / PipeWire sink | `pulseaudio` / `pipewire` + `wireplumber` | Daemon ALSA discovery, `stop_threshold >= boundary`, `REWIND`, monotonic timestamps, `/dev/snd/timer`, control events |
| Route switch & lifecycle | Physical Bluetooth/USB-C headset | Seamless playback across route disconnect/reconnect, background/lockscreen playback, clean stream release on `Exit all` and restart |

---

## Out of Scope / Future Work

- **Microphone capture (`/dev/snd/pcmC0D0c`, minor `24`)**: Extends `AudioBackend` with `open_capture`, adds `RECORD_AUDIO` runtime permission and Android 14+ microphone foreground-service handling, and exposes capture mixer controls on `controlC0`.
- **Linux CLI (`appine-run`) audio**: Adding an opt-in `--audio` flag backed by host ALSA or PipeWire/PulseAudio.
- **Terminal bell (`\x07`)**: Stays on existing foreground haptics and background notifications.
- **MIDI (`/dev/snd/seq`, `/dev/snd/midi*`)**: Not planned in this design.
