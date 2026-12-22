# Synthetic /sys filesystem (kernel/sysfs) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/sysfs"`
>
> Last distilled: 2026-12-20 (HEAD = 3870be97)
>
> Decisions on kernel/sysfs made before it was split from kernel/procfs keep their `kernel/procfs` tags and live in `.agents/decisions/kernel/procfs.md`: D14, D29, D42 and the sysfs parts of D2, D3, D9, D25 and D31.

## Active

### D1: The synthetic /sys filesystem has a dedicated module

- **What**: kernel/sysfs owns `SYS_GPU`, `SYS_STATIC`, `SYS_*_DIR`, `*_FILES`, `CGROUP_POINT`, `PseudoNode::Sys*`, the `sysfs` section and the sysfs dispatch arms in `core/kernel/src/pseudo.rs`, independently source-verified in `.agents/maps/kernel/sysfs.md`. The overlay redirect_always_follow parameter reports N.
- **Why**: The `/sys` hierarchy (CPU topology, `/sys/class/net`, `/sys/block/loop<n>`, overlay parameters and conditional DRM render-node paths) needed a boundary separate from procfs.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/kernel/procfs.md`, and section/variant ownership inside `pseudo.rs` lives in `.agents/MODULES.md`.
- **Watch out**: Changes to CPU counts, loop/net/GPU sysfs views, `CGROUP_POINT` mounting or `missing_path` exclusions require reading `kernel/sysfs` together with `kernel/procfs`, `kernel/mount`, `kernel/loop` or `kernel/netns` (the `SysBlock` `EISDIR` bug confirmed in `5980ca1d` was resolved in D8).
- **Source**: e0719858, 6fcaff37, 5980ca1d

### D2: Sysfs network views belong to their network namespace

- **What**: Give noninitial namespaces their own sysfs devices, virtual interface statistics and queue defaults, and scope busy checks to the matching instance.
- **Why**: Host interface state and mount identity must not leak into unrelated namespaces.
- **Tradeoffs**: Device mappings need collection with dead namespaces.
- **Watch out**: The initial namespace retains the boot sysfs device.
- **Source**: b51818cf, 014c5dfd

### D3: Loop device links under sysfs exist independently of GPU support

- **What**: Place dev/block in the static sysfs tree and link device numbers to the corresponding loop node.
- **Why**: Device-number lookup is needed even without a renderer.
- **Tradeoffs**: The links are synthesized.
- **Watch out**: Avoid duplicate dev entries when a GPU is present.
- **Source**: 3e95c96a

### D4: Sysfs exposes synthetic rootfs block entries and `/sys/dev/block` links for `8:0` and `8:1`

- **What**: Derive `ROOT_BLOCK_DEV` from `ROOT_DEV`, expose `/sys/block/sda` (`8:0`, disk with `queue/*`) and `/sys/block/sda/sda1` (`8:1`, partition sized from `Store::fs_stats`) via `SYS_STATIC` and `root_block_file`, and generalize `PseudoNode::SysDevBlock(major, minor)` to link both loop (`7:<n>`) and rootfs (`8:0`, `8:1`) devices.
- **Why**: Probes for `/sys/dev/block/8:1` previously failed with `ENOENT` even though the inode store reports device `8:1`.
- **Tradeoffs**: No `/dev/sda` or `/dev/sda1` device nodes exist (loop devices remain the only openable block devices), and `sda`/`sda1` live directly under `/sys/block/` rather than symlinking into `/sys/devices/`.
- **Watch out**: Tools that discover `DEVNAME=sda1` from `/sys/dev/block/8:1/uevent` and attempt to open `/dev/sda1` still find no device node.
- **Source**: b9497c7e

### D5: sched_ext reports a disabled scheduler

- **What**: Expose read-only `/sys/kernel/sched_ext/state` and `enable_seq` with the newline-terminated values `disabled` and `0`, respectively.
- **Why**: Scheduler tools read these attributes to discover whether an extension scheduler is active.
- **Tradeoffs**: Rust unit tests cover the values because the Debian 13 comparison kernel disables `CONFIG_SCHED_CLASS_EXT`.
- **Watch out**: Keep the paths in lexicographic order in `SYS_STATIC` so binary search can find and list them.
- **Source**: 3dbd72b8

### D6: `/sys/class/net` lookups use targeted `netdev` index, existence, and name helpers

- **What**: Remove `View::interface` and route `SYS_NET_DIR` lookups, `SysNet` existence checks, and `SysNet`/`SysBrif` naming and `readlink` through `netdev`'s `interface_index_by_name`, `has_interface`, and `interface_name_by_index`.
- **Why**: Looking up and naming files under `/sys/class/net/<iface>/` previously invoked `View::interface`, cloning and sorting every interface in the namespace on each file access.
- **Tradeoffs**: Relies on three focused `netdev` lookup entry points rather than one generic `Interface`-cloning helper.
- **Watch out**: Non-UTF-8 virtual bridge port names in `SysBrif` now preserve raw bytes directly in symlink targets instead of lossy UTF-8 formatting.
- **Source**: b0e174f1

### D7: Host CPU sysfs file visibility is cached per guest CPU in a process-wide tri-state table

- **What**: Cache per-`(guest CPU, HOST_CPU_FILES index)` visibility as `UNKNOWN`/`ABSENT`/`PRESENT` `AtomicU8` entries in `HOST_CPU_PRESENT` via binary search over `HOST_CPU_FILES`, probing each entry at most once through `appine_hal::cpu_sysfs_readable`.
- **Why**: Walking `/sys/devices/system/cpu/cpu<n>/` previously ran uncached host probes for all 68 `HOST_CPU_FILES` entries during both `readdir` and follow-up `lookup` calls.
- **Tradeoffs**: Assumes host CPU sysfs attribute presence and SELinux readability remain unchanged for the lifetime of the process.
- **Watch out**: Hot-plugged CPUs whose `cpufreq/` files appear or disappear at runtime retain their first-probed visibility until restart.
- **Source**: 870c9810

### D8: Stale open loop sysfs descriptors return `ENOENT` via `Loops::sysfs_read` and `pseudo::gone`

- **What**: Propagate `Result<String, Errno>` from `Loops::sysfs_read` in `pseudo::content` and mark absent non-directory `SysBlock` nodes in `pseudo::gone` so already-open `/sys/block/loop<n>/*` descriptors return `ENOENT` after loop removal or unbinding (matching `uevent`), while directory descriptors still return `EISDIR`.
- **Why**: Reading an already-open non-`uevent` loop sysfs descriptor after loop removal or unbinding previously mapped `None` to `EISDIR` in `pseudo::content` and failed to invalidate cached open-time snapshots on first offset-0 reads.
- **Tradeoffs**: `pseudo::gone` queries `k.loops.sysfs_exists` on offset-0 reads of non-directory `SysBlock` nodes.
- **Watch out**: Keep `SysBlock` directory paths (`""`, `queue/`, `loop/`) excluded from `pseudo::gone` so directory descriptors continue returning `EISDIR`.
- **Source**: efe5bddb

### D9: Sysfs splits shared `SYS_PLATFORM` from `SYS_GPU` and exposes conditional `SYS_AUDIO` sound paths

- **What**: Extract `SYS_PLATFORM` (`bus/`, `bus/platform/`, `dev/char/`, gated on `k.gpu.is_some() || k.audio.is_some()`) from `SYS_GPU` and add `SYS_AUDIO` exposing `/sys/class/sound/{card0,controlC0,pcmC0D0p,timer}/*` and `/sys/dev/char/116:{0,16,33}` symlinks when `k.audio.is_some()`.
- **Why**: PulseAudio (`module-alsa-card`) and PipeWire (`spa-alsa`) enumerate sound cards through `/sys/class/sound` and `/sys/dev/char/116:*` when `udevd` is absent, and GPU and audio both need `/sys/bus/platform` and `/sys/dev/char` without duplicate `readdir` entries.
- **Tradeoffs**: Slightly increases static sysfs table lookups in `pseudo.rs` when audio is enabled.
- **Watch out**: Keep `SYS_STATIC`, `SYS_PLATFORM`, `SYS_GPU`, and `SYS_AUDIO` strictly disjoint so directory listings never emit duplicate names.
- **Source**: becaa503

## Superseded

- ~~Returning `ENOENT` for `/sys/dev/block/8:1` (D3's tradeoff, 3e95c96a)~~ → replaced by **D4** in b9497c7e (2026-11-26)
