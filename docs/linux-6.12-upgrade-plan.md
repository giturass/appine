# Linux 6.1 to 6.12 Engineering Upgrade Plan

This document synthesizes the codebase audit and authoritative Linux `v6.12` ABI analysis for upgrading Appine's guest-visible kernel contract from `6.1.0-appine` to `6.12.0-appine` on `aarch64` (`EM_AARCH64`), executing on Linux (`glibc`) and Android (`bionic`, `minSdk = 30`..`targetSdk = 37`) hosts.

> **Branch status (`linux-6.12-lts`):** **Phase 0** (`d2a4e202`), **Phase 1** (`9123f950`..`f4ad3cf3`, 9 commits), **Phase 2 P1 + `.agents/MODULES.md` hygiene** (`6dfc05ec`, `c3903020`, `aefa542d`, `730d8a89`), **Gate ② A-class & B-class fixes** (`0483e1a0`, `c8a9ac64`, `843b2111`, `c0c517ac`, `6ee31f08`, `e40b0937`, `6962ba38`), **Phase 2 P2 + Phase 3 + cross-branch refactor** (`6fc665e4`, `9c358a3b`, `390d1d60`, `12dc46be`, `3dbd72b8`, `ef32d35f`, `3caca004`), and **post-CI semantic-gap, map-audit & gVisor follow-up** (`9c1d5dd7`, `44857822`, `7d5944a3`, `e82eaa8d`, `380ff224`, `cf6c168e`) are **complete** and verified locally against real arm64 Linux `6.12.115+deb13.1-arm64` (`DOCKER_CONTEXT=lima-linux612`). Guest `uname` and all 6 version-pinning sites report `6.12.0-appine`; workspace tests pass **1088/1088** at `380ff224` (`appine-kernel` **820/820**), **164** additional gVisor syscall cases were enabled and verified on Tier 1 and Tier 0 (`9c1d5dd7` +35, `44857822` +5, `cf6c168e` +124), and all **23/23** Stage 4 workload surveys passed (13/13 glibc at `3d7b4f8a`, 5/5 Podman and 5/5 Docker at `f3e3165b`, 0 Appine internal errors). Hosted CI (all 13 full-suite jobs) passed at `66ed0f15` (pre-rebase `3bc8bfa3`, §5) and Android Gradle + NDK CI clippy passed through `bf58b501` (pre-rebase `435d4d9a`). **Re-running hosted CI (`ci.yml`/`android.yml`/`full.yml`) after `9c1d5dd7`..`cf6c168e`** and **Android instrumentation (`connectedAndroidTest`)** remain open (with `FUSE_PASSTHROUGH` and `__kernel_getrandom` vDSO exposure explicitly deferred).

---

## 1. Executive Summary & Target Contract

### 1.1 Scope and Architectural Premise

Appine emulates an `aarch64` Linux user-space ABI (`core/kernel/src/loader.rs:30`, `core/kernel/src/syscall/mod.rs:4`) on top of an arbitrary host kernel spanning Android 11 (`4.14`/`4.19`/`5.4` at `minSdk = 30`, `android/app/build.gradle.kts:41-42` for `minSdk = 30`..`targetSdk = 37`) through `android16-6.12` (4 KiB and 16 KiB host pages) and modern Linux `aarch64` CI/dev runners (`6.8`–`7.0`). Because the host kernel may be **older or newer** than `6.12`, two invariants govern the upgrade:

1. **Guest ABI is defined by `core/kernel` and `core/engine`, never assumed from the host.** `core/hal` primitives (`cachestat` via `mincore`, `sendfile` instead of `copy_file_range` on older Android seccomp, synthesized `adjtimex_query`) must continue working on 4.14+ hosts.
2. **Host hardening still affects `core/hal`.** Hardened Linux `6.12` and Android 15/16 hosts with `vm.memfd_noexec = 2` reject `memfd_create` calls lacking `MFD_EXEC` or `MFD_NOEXEC_SEAL`, making `core/hal/src/lib.rs:754-762` a blocking **P0** host fix *(landed in Phase 0, `d2a4e202`)*.

### 1.2 Post-6.1 Behaviors Already Adopted Before Cutover

Several Linux `6.2`–`6.12` interfaces already existed on `6.1` and reduced migration scope:

- `cachestat` (`#451`, Linux 6.5): `core/kernel/src/syscall/mod.rs`, `core/kernel/src/syscall/fs.rs` (empirically verified on `6.12.115` to return `0` / `[0; 5]` — **not** `ESPIPE` — on pipes/FIFOs/sockets/non-pagecache fds; `EBADF -> EFAULT -> EINVAL` ordering and wrapping page math aligned in `9123f950`).
- `may_mount_on` `/proc/<pid>/fd` & `fdinfo` `ENOENT` (`mount08`, Linux 6.12): `core/kernel/src/syscall/mount.rs`.
- `vdso::hide_others` masking `__kernel_getrandom` (Linux 6.11/6.12): `core/kernel/src/vdso.rs`, paired with `hal::host_vdso` multi-`[vvar*` prefix loop (`core/hal/src/lib.rs`); extended with `DT_GNU_HASH` lookup and a readable probe stack frame (`buf - 16`) for Debian 13 `6.12` host vDSO images in `f4ad3cf3`.
- `memfd_create` `MFD_NOEXEC_SEAL` / `MFD_EXEC` and `F_SEAL_EXEC` (Linux 6.3): `core/kernel/src/syscall/fs.rs`.
- `AT_HANDLE_FID` (Linux 6.5) and `RWF_NOAPPEND` (`0x20`, Linux 6.9): `core/kernel/src/syscall/fs.rs`.
- `setattr_should_drop_sgid` (Linux 6.2+): `core/kernel/src/vfs/store.rs`.
- `NFT_MSG_DESTROY*` (Linux 6.3) and `6.8` `nft` / `nlctrl` `CTRL_CMD_GETPOLICY` formats: `core/kernel/src/nft.rs`, `core/kernel/src/net.rs`.
- `recycled::MAX_DISCARD = 2 << 20` (prevents 6.18–7.x arm64 PMD minor page-fault livelock): `core/kernel/src/mm.rs`.
- TCP `SO_ATTACH_FILTER` `CAP_NET_ADMIN` check (`5d39580f68e6`): `core/kernel/src/syscall/net.rs`.

### 1.3 Module Impact Summary Across All Registered Modules (`.agents/MODULES.md`)

`.agents/MODULES.md` registers **69 structural modules** (43 `core/kernel`, 2 `core/engine`, 1 `core/hal`, 19 `android/*`, 3 `harness*`, 1 `website`) plus 1 cross-cutting concern (`knowledge-loop`):

| Priority | Count | Modules | Primary Scope & Status |
|---|---|---|---|
| **P0** (Blocking) | 13 | `hal`, `kernel/signal`, `kernel/vdso`, `kernel/process`, `kernel/vfs`, `kernel/files`, `kernel/cgroup`, `kernel/tty`, `kernel/procfs`, `kernel/sysctl`, `kernel/oom`, `harness/cli`, `harness` | **Phase 0/1 Done** (`d2a4e202`, `9123f950`..`f4ad3cf3`): `hal::memfd` `MFD_NOEXEC_SEAL`, all 6 version-pinning sites + `vdso` `DT_GNU_HASH`/probe frame, `#452..#458`/`#462` dispatch (`#453 => ENOSYS`), `fchmodat2`, `O_CREAT\|O_DIRECTORY`, `F_DUPFD_QUERY`/`F_CREATED_QUERY`, `bpf_attr` `144→152`, `memory.peak` writable + `Oom::reset_peak`, `TIOCSTI` `dev.tty.legacy_tiocsti`, `rootfs_programs.rs`/`linux61.c`→`linux612.c`/`crashlog.c`/`tiocsti.c`. (`FUSE_DEV_IOC_CLONE` `EINVAL` and `loop` `512..=4096` matched real `6.12.115` with no P0 change.) |
| **P1** (High Parity) | 12 | `kernel/exec`, `kernel/ns`, `kernel/futex`, `kernel/fileio`, `kernel/mount`, `kernel/aio`, `kernel/netns`, `kernel/unix`, `kernel/poll`, `kernel/mm`, `kernel/fuse`, `harness/diff` | **Phase 1 + Phase 2 P1 + Gate ② A-class Done** (`9123f950`..`f4ad3cf3`, `6dfc05ec`, `c3903020`, `730d8a89`, `843b2111`, `c0c517ac`): `PR_MDWE_NO_INHERIT` `execve`/`fork` clear, `futex_{wake,wait,requeue}` (U32-only), `PIDFD_THREAD`/`POLLHUP`/`PIDFD_GET_*_NAMESPACE`/`NS_GET_MNTNS_ID`, `timerfd`/`signalfd` `read_iter` + AIO, `statmount`/`listmount`/`MOVE_MOUNT_BENEATH`/`fsopen..fspick` (plus all 8 `mount`/`poll` LTP fixes, 19/19 PASS), `SO_PEERPIDFD`/`SO_PASSPIDFD`/`SCM_PIDFD`, `netdev` live rename, `mseal`, `PR_SET_MDWE`/`PR_GET_AUXV`, `MAP_DROPPABLE`, `PROCMAP_QUERY`, `syslog` `CAP_SYS_ADMIN` removal, zombie `mm_access` `ESRCH`, `kernel/fuse` `7.41`/`flags2` (`FUSE_INIT_EXT`), PID-ns `vm.memfd_noexec`, `/proc/cpuinfo` 64-entry `HWCAP2_NAMES`, 7 new `*-612.sh` difftests + `fuse.sh` INIT handshakes + unskipped suites. Hosted CI passed at `66ed0f15`. |
| **P2** (Standard Parity) | 12 | `kernel/cred`, `kernel/overlay`, `kernel/loop`, `kernel/inotify`, `kernel/xattr`, `kernel/sysfs`, `kernel/ipc`, `kernel/net`, `kernel/nft`, `kernel/netlink`, `kernel/cow`, `kernel/hostmem` | **Phase 2 P2 Done** (`cbae4705`, `d72bdef7`, `0483e1a0`, `c8a9ac64`, `6ee31f08`, `e40b0937`, `6962ba38`, `390d1d60`, `12dc46be`, `3dbd72b8`, `ef32d35f`, `3caca004`): `cred` `setres*`/`lsm_*`, `cow` `fork` flags, `xattr` size-0 POSIX ACL removal, `inotify` `O_TRUNC` `IN_OPEN`-before-`IN_MODIFY` & verified FUSE `IN_CREATE`-before-`IN_OPEN`, `hostmem`+`oom` `MAP_DROPPABLE` reclaim, `overlay` `verity=`/`uuid=auto\|null`/`lowerdir+`/`datadir+` (`override_creds` kept `EINVAL` = Linux 6.15), `fuse` `FUSE_HAS_EXPIRE_ONLY`/`FUSE_STATX` (`FUSE_PASSTHROUGH` deferred), `loop` single-opener `Lo_rundown`, `sysfs` `sched_ext/*`, `ipc`/`sysctl` mapped-root ownership, `net` `MSG_SOCK_DEVMEM`/`SO_DEVMEM_DONTNEED`/`TCP_AO_*`+`TCPAO*`, `netns` `netconf` 6.2–6.12 sysctls, `nft` `"inner"`/`NFT_TABLE_F_PERSIST = 0x4` (`OWNER = 0x2` `EOPNOTSUPP`), `netlink` `RTM_GETRULE` `NLMSG_DONE` coalescing, `ns` PID/mount-ns ioctls, `poll` `EPIOC{S,G}PARAMS`, `cgroup` `memory.swap.peak`/`cpuset.cpus.exclusive`/`core_sched.force_idle_usec`/`zswap`, `mm`/`procfs` `PAGEMAP_SCAN`/`MEMBARRIER_CMD_GET_REGISTRATIONS`/`PR_{SET,GET}_MEMORY_MERGE`/`PR_SET_VMA_ANON_NAME`/`meminfo`/`KSM`, `process` `IOPRIO_PRIO_HINT`/`SCHED_EXT`, `signal` `klog` `1024` B/`coredump` `%C`, plus 4 new portable `p2-*-612.sh` difftests. |
| **P3** (Zero-Delta / Deferred) | 32 | `kernel/time`, `kernel/boot`, `kernel/bug`, `kernel/ptrace`, `kernel/store`, `kernel/locks`, `kernel/pipe`, `kernel/rawicmp`, `kernel/route`, `kernel/mmu`, `engine`, `engine/dbt`, all 19 `android/*`, `website` | **Phase 3 Done** (`6fc665e4`, `9c358a3b`, `390d1d60`, `3dbd72b8`, `ef32d35f`): `store` nullable `inodes.btime_ns` + `STATX_BTIME`, `PR_SET_VMA_ANON_NAME`, `NETSTAT_TCP` `TCPPLBRehash`/`TCPAO*`, `vdso` `st_value == 0` fix for glibc 2.41+ (keeping `__kernel_getrandom` hidden), editorial `Linux 6.1` → `Linux 6.12` comments across `engine`/`tests/guest`/`rootfs_programs.rs`; verified no-ops (`android/*`, `route` `EXDEV`, `locks`, `pipe`, `time`, `boot`, `bug`, `ptrace`, `mmu`). Deferred: `__kernel_getrandom` vDSO exposure and `FUSE_PASSTHROUGH`. |

*(Note: Modules spanning multiple priority tiers — e.g., `kernel/process` [P0/P1/P2/P3], `kernel/procfs` [P0/P1/P2], `kernel/sysctl` [P0/P1/P2], `kernel/oom` [P0/P2], `kernel/fuse` [P1/P2], `kernel/exec` [P1/P3], `harness/cli` [P0/P1/P2], `harness` [P0/P1] — are counted once at their highest priority tier, totaling `13 + 12 + 12 + 32 = 69` structural modules plus `knowledge-loop`.)*

### 1.4 Strict Linux 6.12 vs. 6.13+ Boundary Table

Because Appine's CI runner (`ubuntu-24.04-arm`, ~7.0 kernel) runs post-6.12 kernels, differential test observations often mix 6.12 behavior with 6.13–7.0 changes. The following features **must NOT** be imported into the Linux 6.12 target contract (empirically verified against real arm64 Linux `6.12.115+deb13.1-arm64` during Phase 1):

| Feature / Symbol | Actual Merge Version | Required 6.12 Contract in Appine |
|---|---|---|
| `STATMOUNT_FS_SUBTYPE` (`0x100`), `STATMOUNT_SB_SOURCE` (`0x200`), `STATMOUNT_OPT_ARRAY` (`0x400`), `STATMOUNT_OPT_SEC_ARRAY` (`0x800`) | **Linux 6.13** | Exclude from `v6.12` `statmount`; `v6.12` defines ONLY bits `0x01..0x80` (`STATMOUNT_SB_BASIC`..`STATMOUNT_MNT_OPTS`). |
| `STATMOUNT_SUPPORTED_MASK` (`0x1000`) | **Linux 6.15** | Exclude from `v6.12` `statmount` mask validation. |
| `struct mnt_id_req.mnt_ns_fd` (**Linux 6.18**) & `STATMOUNT_BY_FD` / `mnt_fd` union (**Linux 7.0**) | **Linux 6.18 / 7.0** | Exclude both; `v6.12` `struct mnt_id_req` (`MNT_ID_REQ_SIZE_VER0 = 24`, `MNT_ID_REQ_SIZE_VER1 = 32`) has `__u32 spare` at offset 4 (**must be `0`, returning `-EINVAL` if non-zero**), `__u64 mnt_id`, `__u64 param`, and `__u64 mnt_ns_id` (foreign mount-ns queries use `__u64 mnt_ns_id`). |
| `FUTEX2_NUMA` (`0x04`) & non-U32 `futex2` sizes (`U8`/`U16`/`U64`) | **Linux 6.16** (`NUMA`) / unsupported in `6.12` | Exclude from `v6.12` `futex2` scope; real `6.12.115` supports `FUTEX2_SIZE_U32` (`2`) only (`FUTEX2_VALID_MASK` = `0x83`), returning `-EINVAL` for `U8`/`U16`/`U64` and `FUTEX2_NUMA` (`0x04`) (`894f6e83`). |
| `FUSE_DEV_IOC_CLONE` unattached `EPERM` (was `EINVAL`) | **Post-6.12** | Keep `EINVAL` on unattached `/dev/fuse` clone in `syscall/fuse.rs` (empirically verified on `6.12.115`); retained in `tests/guest/linux612.c` and skipped in `tests/diff/fuse.sh` for 6.12 vs CI ~7.0 portability (`f4ad3cf3`). |
| `loop` `LOOP_SET_BLOCK_SIZE` `> 4096` (`8192..=65536`, commit `47dd67532303`) | **Linux 6.15** | Keep `512..=4096` (`PAGE_SIZE`) in `syscall/loopdev.rs` (real `6.12.115` returns `EINVAL` for `8192..=65536`); retained in `tests/guest/linux612.c` and skipped in `tests/diff/loop.sh` (`f4ad3cf3`). |
| `bpf_attr` `fd_array_cnt` (> 152 B) & SHA-256 `bpf_prog_calc_tag` | **Linux 6.14+ / 2025** | `v6.12` `ATTR_SIZE` is `152` bytes; `INFO_SIZE` stays `232`; `bpf_prog_calc_tag` remains **SHA-1** (`core/kernel/src/syscall/bpf.rs`, `26c46ff5`). |
| `epoll_pwait` `fdget` (`EBADF`) before `access_ok` (`EFAULT`) | **Linux 6.13+** | Keep `EFAULT` before `EBADF` (`core/kernel/src/syscall/poll.rs`) — matches `v6.12` `fs/eventpoll.c` (retained in `tests/guest/linux612.c`). |
| `ip_route_input_rcu` `EXDEV` → `EINVAL` on down/unaddressed `iif` | **Linux 6.13** | Keep `Err(EXDEV)` in `core/kernel/src/route.rs` — matches `v6.12` `net/ipv4/route.c`. |
| `RTNLGRP_IPV4_MCADDR` (`37`) / `RTNLGRP_IPV6_MCADDR` (`38`) | **Linux 6.13 / 6.14** | Keep `RTM_MAX = 123`, `RTNLGRP_MAX = 36` (`ngroups() == 36`), `AF_MAX = 46` (`core/kernel/src/net.rs`). |
| `setxattrat` (`463`), `getxattrat` (`464`), `listxattrat` (`465`), `removexattrat` (`466`) | **Linux 6.13** | Keep `-ENOSYS`; `v6.12` `asm-generic/unistd.h` ends at `#462` (`mseal`). |
| ARM64 GCS (`CONFIG_ARM64_GCS`, `PR_*_SHADOW_STACK_STATUS`, `map_shadow_stack` `#453` on arm64) | **Linux 6.13** | `#453` is x86_64-only in `6.6`–`6.12`; return `-ENOSYS` on `6.12` `aarch64` (`9123f950`) and `PR_*_SHADOW_STACK_STATUS` `74..=76` → `-EINVAL` (`d72bdef7`). |
| `AT_HWCAP3` / `AT_HWCAP4` (`HWCAP3_MTE_FAR`, etc.) | **Linux 6.13+** | `HWCAP2_POE` (`1UL << 63`) filled `AT_HWCAP2` in `6.12`; do not emit `AT_HWCAP3`/`4`. |
| `MADV_GUARD_INSTALL`, `MADV_GUARD_REMOVE` | **Linux 6.13** | Keep rejected with `EINVAL` in `syscall/mem.rs` (`d72bdef7`). |
| `PIDFD_GET_INFO` ioctl / `NS_GET_ID` (`0xb70d`) | **Linux 6.13+** | Keep `PIDFD_GET_*_NAMESPACE` (`6.11`, `b184f51c`), `NS_GET_MNTNS_ID` (`6.11`, `fa4ebff0`), `NS_GET_*_PIDNS` & `NS_MNT_GET_*` (`6.12`, `12dc46be`); exclude `PIDFD_GET_INFO` and `NS_GET_ID` (`ENOTTY`). |
| `tmpfs` `casefold` mount option | **Linux 6.13** | Keep rejected (`EINVAL`); `starnix-fs.sh:32` skip remains valid against CI. |
| `FAN_MNT_ATTACH` / `FAN_MNT_DETACH` / `FAN_PRE_ACCESS` | **Linux 6.14** | Excluded (`fanotify` stays `ENOSYS`). |
| `SECBIT_EXEC_RESTRICT_FILE` / `SECBIT_EXEC_DENY_INTERACTIVE` | **Linux 6.14** | Excluded from `cred.rs` `secbit`. |
| `FUSE_OVER_IO_URING` (minor `7.42`) | **Linux 6.14** | Target `FUSE` minor `7.41` (`v6.12`), not `7.42`. |
| `TAINT_FWCTL` (bit 19, `'J'`) | **Linux 6.15** | Exclude from `core/kernel/src/signal.rs`; `v6.12` `include/linux/panic.h` defines 19 taint flags (`0..=18`, verified on `6.12.115` with regression test in `3dbd72b8`). |
| `overlay` `override_creds=on\|off` mount option | **Linux 6.15** | Keep rejected with `EINVAL` in `core/kernel/src/vfs/overlay.rs` (empirically verified `Unknown parameter 'override_creds'` on `6.12.115`, `ef32d35f`). |
| `PTRACE_SET_SYSCALL_INFO` (`0x4212`) | **Linux 6.16** | Excluded (`core/kernel/src/syscall/ptrace.rs` stops at `PTRACE_GET_SYSCALL_INFO = 0x420e`; note `0x420f` in `v6.12` is `PTRACE_GET_RSEQ_CONFIGURATION`). |
| `uretprobe` syscall (`#335`) | **Linux 6.11 (x86_64 only)** | Absent from `aarch64` / `asm-generic/unistd.h` in `v6.12`. |

---

## 2. Version Identity, ABI Contract & Cross-Cutting Interfaces

### 2.1 All Runtime Version-Pinning Sites *(Done — `f4ad3cf3`)*

Six distinct locations in `core/kernel` expose the emulated kernel release or `LINUX_VERSION_CODE`; all were updated atomically in `f4ad3cf3`:

| # | File | Symbol / Path | Prior `6.1` Value | Landed `6.12` Value | Module | Status |
|---|---|---|---|---|---|---|
| 1 | `core/kernel/src/syscall/misc.rs` | `RELEASE` (`uname(2)` `#160`) | `b"6.1.0-appine"` | `b"6.12.0-appine"` | `kernel/signal` | **Done** (`f4ad3cf3`) |
| 2 | `core/kernel/src/signal.rs` | `show_unhandled` (`arm64_show_signal` klog) | `" {} 6.1.0-appine #1\n"` | `" {} 6.12.0-appine #1\n"` | `kernel/signal` | **Done** (`f4ad3cf3`) |
| 3 | `core/kernel/src/vdso.rs` | `VERSION_CODE` in `set_version_note` (`PT_NOTE` `"Linux"`) | `6 << 16 \| 1 << 8` (`0x0006_0100`) | `6 << 16 \| 12 << 8` (`0x0006_0c00`) | `kernel/vdso` | **Done** (`f4ad3cf3`) |
| 4 | `core/kernel/src/pseudo.rs` | `Global::Version` (`/proc/version`) | `"Linux version 6.1.0-appine ..."` | `"Linux version 6.12.0-appine ..."` | `kernel/procfs` | **Done** (`f4ad3cf3`) |
| 5 | `core/kernel/src/pseudo.rs` | `Static(b"sys/kernel/osrelease")` (`/proc/sys/kernel/osrelease`) | `"6.1.0-appine\n"` | `"6.12.0-appine\n"` | `kernel/sysctl` | **Done** (`f4ad3cf3`) |
| 6 | `core/kernel/src/pseudo.rs` | `Static(b"sys/kernel/version")` (`/proc/sys/kernel/version`) | `"#1 SMP PREEMPT appine\n"` | `"#1 SMP PREEMPT appine\n"` (kept) | `kernel/sysctl` | **Done** (unchanged) |

Updating `uname` (`RELEASE`) in lockstep with `vdso.rs` (`VERSION_CODE`) keeps glibc's `_dl_discover_osversion()` consistent.

### 2.2 `auxv`, `AT_HWCAP*`, and `/proc/cpuinfo` Coordination

`core/kernel/src/loader.rs:722-744` (`load_prepared`) emits 20 `auxv` entries using `appine_engine::guest_hwcap()` (`AT_HWCAP`) and `appine_engine::guest_hwcap2()` (`AT_HWCAP2`).

- **Engine masking (`core/engine/src/c/features.c:57-83`):** `detect()` intersects host `getauxval(AT_HWCAP)` / `getauxval(AT_HWCAP2)` strictly against `IMPLEMENTED | INTEGER` (`features.c:19-34`, `IMPLEMENTED2 = I8MM | BF16 | FRINT`, `INTEGER2 = FLAGM2 | DCPODP | ECV`). Every Linux `6.2`–`6.12` `AT_HWCAP2` bit (`20..63`, from `AFP`/`SME`/`CSSC`/`MOPS`/`HBC` through `FPMR`/`LUT`/`POE` at bit `63`) is masked to `0`, and `CRm=2..7` EL0 `MRS` ID registers outside `MIDR`/`MPIDR`/`REVIDR`/`PFR0`/`ISAR0`/`ISAR1` return `0` (RAZ, `features.c:126-207`).
- **`/proc/cpuinfo` (`core/kernel/src/pseudo.rs`) *(Done — `c3903020`)*:** Extended `HWCAP2_NAMES` from 20 to all 64 entries (`"dcpodp"`..`"poe"`, bits `0..63`) matching `v6.12` `arch/arm64/kernel/cpuinfo.c` (`hwcap_str`), using `1u64 << i` in `named_hwcaps` so any future feature enabled in `features.c` automatically formats in `/proc/cpuinfo`.
- **Optional `auxv` tags:** `AT_RSEQ_FEATURE_SIZE` (`27`) and `AT_RSEQ_ALIGN` (`28`, Linux 6.3) are emitted on Linux only when `CONFIG_RSEQ` is active; since `rseq` (`#293`) remains `-ENOSYS`, omitting them matches `!CONFIG_RSEQ`. `AT_HWCAP3`/`AT_HWCAP4` are 6.13+ and excluded.

### 2.3 vDSO Contract (`core/kernel/src/vdso.rs` & `core/hal/src/lib.rs`)

- **Hiding `__kernel_getrandom` *(Verified & fixed — `6fc665e4`)*:** Linux 6.12 enabled `__kernel_getrandom` on `aarch64`, backed by a vvar RNG state page and `MAP_DROPPABLE`. Probing Debian arm64 `6.12.115` showed an 8 KiB `[vvar]` where page 0 holds real clock + RNG metadata (`+0x1e0`/`+0x1e8`) and page 1 faults with `SIGBUS` in the initial time namespace, whereas upstream arm64 `6.15+` moved RNG data to page 2 beyond that page-1 `SIGBUS` hole (incompatible with `Mm::map_vvar`'s single readable prefix across 4.14–7.x hosts). `vdso.rs` (`hide_others`) therefore keeps `__kernel_getrandom` hidden and now clears **both `st_shndx` (`SHN_UNDEF`) and `st_value` (`0`)** — previously `glibc 2.41` still resolved `__kernel_getrandom` because `_dl_vdso_vsym` passes `type_class = 0` and checks `st_value == 0` (verified live on glibc 2.41 Tier 0/1 under seccomp). With both cleared, `musl`, `Go 1.24+`, and `glibc 2.41+` all skip hidden exports and fall back cleanly to `SYS_getrandom` (`#278`).
- **Debian 13 `6.12` host vDSO validation *(Done — `f4ad3cf3`)*:** Debian 13 `6.12.115` arm64 host vDSO images emit `DT_GNU_HASH` (`0x6fff_fef5`) without SysV `DT_HASH` and touch caller stack space during probing. Adding `gnu_symbol_count` (`DT_GNU_HASH` fallback in `Tables::of`) and a readable aligned probe stack frame (`sp = buf - 16` in `host_works`) in `vdso.rs` — plus `DT_GNU_HASH` parsing in `tests/diff/vdso.sh` — restored host vDSO adoption (`the_host_vdso_is_used` passes).
- **Host `[vvar*` discovery:** `core/hal/src/lib.rs` (`host_vdso`) walks backwards across `[vvar*` segments. Retaining `hide_others` ensures `vdso.rs` (`Vvar`) only maps the clock data page(s) with `VDSO_CLOCKMODE_TIMENS`.
- **Symbol version:** `LINUX_2.6.39` (`vdso.rs`) remains standard on `v6.12` `aarch64`.

### 2.4 Syscall Dispatch Table (`#430..#433`, `#451..#462`, and Key Unimplemented Slots)

In `core/kernel/src/syscall/mod.rs`, Phase 1 and Wave 2 wired `#430..#433` and `#452..#462` alongside `#451`; unhandled syscalls record `Stub::Syscall(nr)` and return `Err(Errno::ENOSYS)` (except explicit `453 => Err(Errno::ENOSYS)`).

| Syscall Nr | Name (`aarch64` `v6.12`) | Linux Version | Owning Module | 6.12 Action & Status |
|---|---|---|---|---|
| `425..427` | `io_uring_{setup,enter,register}` | 5.1 | `kernel/process` / `kernel/sysctl` | Keep `-ENOSYS` (`!CONFIG_IO_URING`, `P3`); `kernel.io_uring_{disabled,group}` intentionally kept omitted (`3dbd72b8`). |
| `430..433` | `fsopen`, `fsconfig`, `fsmount`, `fspick` | 5.2 | `kernel/mount` | **Done (`fa4ebff0`, P1):** `FileKind::FsContext` + `syscall/mount/context.rs`. |
| `451` | `cachestat` | 6.5 | `kernel/fileio` | **Done (`9123f950`, P1):** Empirical `6.12.115` returns `0` (`[0; 5]`, **not** `ESPIPE`) on pipes/FIFOs/sockets/non-pagecache fds, validates `EBADF` (incl. `O_PATH`) `-> EFAULT -> EINVAL`, and wraps `(off + len - 1) >> 12`. |
| `452` | `fchmodat2` | 6.6 | `kernel/vfs` | **Done (`9123f950`, P0):** `AT_SYMLINK_NOFOLLOW`, `AT_EMPTY_PATH`, `EROFS` before `S_IFLNK => EOPNOTSUPP`. |
| `453` | `map_shadow_stack` | 6.6 (x86) / 6.13 (arm64) | `kernel/process` / `kernel/mm` | **Done (`9123f950`, P1):** Explicit `453 => Err(Errno::ENOSYS)` without `Stub::Syscall` noise (ARM64 GCS is 6.13). |
| `454..456` | `futex_wake`, `futex_wait`, `futex_requeue` | 6.7 | `kernel/futex` | **Done (`894f6e83`, P1):** Shared `Futexes`; real `6.12.115` supports `FUTEX2_SIZE_U32` only (`U8`/`U16`/`U64` and `FUTEX2_NUMA = 0x04` return `EINVAL`). |
| `457..458` | `statmount`, `listmount` | 6.8–6.11 | `kernel/mount` | **Done (`fa4ebff0`, P1):** `syscall/mount/query.rs` strictly enforces `v6.12` `struct mnt_id_req` (`VER0 = 24`, `VER1 = 32`, `spare == 0`), `LSMT_ROOT`, `LISTMOUNT_REVERSE`, and `STATMOUNT_*` `0x01..0x80` ONLY. |
| `459..461` | `lsm_get_self_attr`, `lsm_set_self_attr`, `lsm_list_modules` | 6.8 | `kernel/cred` | **Done (`e40b0937`, P2):** Capability-only LSM (`[LSM_ID_CAPABILITY = 100]` from `lsm_list_modules`; exact v6.12 validation/size writeback + `EOPNOTSUPP` on get/set). |
| `462` | `mseal` | 6.10 | `kernel/mm` | **Done (`d72bdef7`, P1):** `Vma::sealed` (`VM_SEALED`), `can_modify` checks, and `smaps` `"sl"` flag. |
| `463..466` | `*xattrat` | **6.13** | `kernel/xattr` | **Excluded** — keep `-ENOSYS` for `v6.12`. |

### 2.5 Nuanced Cross-Workstream Reconciliations

1. **`TIOCSTI` (`dev.tty.legacy_tiocsti`, Linux 6.2+) *(Done — `f4ad3cf3`)*:** Added `/proc/sys/dev/tty/legacy_tiocsti` (mode `0644`, `proc_dobool`, default `0`) backed by `Kernel::legacy_tiocsti`, returning `Errno::EIO` when `!legacy_tiocsti && !capable(CAP_SYS_ADMIN)` (preserving `EPERM` when enabled on master/non-ctty), and updated `tests/guest/tiocsti.c` and `tests/diff/pty.sh` (`P0`).
2. **`hal::memfd` (`core/hal/src/lib.rs`) *(Done — `d2a4e202`)*:** Passes `libc::MFD_CLOEXEC | MFD_NOEXEC_SEAL` (`0x0008`) with `EINVAL`-only fallback to `libc::MFD_CLOEXEC` for pre-6.3 hosts, fixing `EACCES` on Linux 6.12 / Android 16 hosts with `vm.memfd_noexec = 2` (`P0`).
3. **`io_uring` (`425..427`) *(Resolved — `3dbd72b8`)*:** Remains `-ENOSYS` (`!CONFIG_IO_URING`). `/proc/sys/kernel/io_uring_{disabled,group}` are intentionally kept omitted to stay consistent with Linux `6.12` `!CONFIG_IO_URING` (`kernel/signal` D10; stale 6.1 comment in `tests/diff/starnix-proc.sh` updated and documented in `.agents/maps/kernel/sysctl.md`).

---

## 3. Complete Module-by-Module Gap Analysis & Engineering Plan

### 3.1 `core/kernel`: Core Process, Time, Boot, Bug, Exec, NS, Futex, Signal, Ptrace, vDSO, Cred (11 Modules)

#### 1. `kernel/process` (**P0/P1**, High Compat Risk)
- **Sources:** `task.rs`, `process.rs`, `kernel.rs`, `cell.rs`, `machine.rs`, `syscall/{mod.rs, proc.rs, fast.rs, sched.rs, misc.rs}`.
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`9123f950`, `fa4ebff0`, `894f6e83`, `d72bdef7`, `e40b0937`):** Wired `#430..#433` and `#452..#462` dispatch arms in `syscall/mod.rs` with explicit `453 => Err(Errno::ENOSYS)` and Linux `v6.12` `u32` width truncation for `#459..#461` (`lsm_*`).
  - **Done (`d72bdef7`, `3dbd72b8`):** Added `PR_GET_AUXV` (`0x41555856`), `PR_SET_MDWE`/`PR_GET_MDWE` (`65`/`66`, with `PR_MDWE_REFUSE_EXEC_GAIN=1`, `PR_MDWE_NO_INHERIT=2`), `PR_SET_MEMORY_MERGE`/`PR_GET_MEMORY_MERGE` (`67`/`68`, any non-zero enables, inherited across `fork` and preserved across `execve`), `PR_SET_VMA_ANON_NAME` (`PR_SET_VMA = 0x53564d41`, `0`), and guarded `EINVAL` for `74..=76` (`PR_*_SHADOW_STACK_STATUS`).
  - **Done (`b184f51c`):** Supported `PIDFD_THREAD` (`O_EXCL` = `0o200`) and `CLONE_PIDFD | CLONE_THREAD` in `pidfd_open`/`clone` (tracking task `Weak<Task>` alongside `ThreadGroup`, leader-only `waitid(P_PIDFD)`, reap wakeups, sole-worker `execve` takeover), plus `FileKind::Pidfd` `PIDFD_GET_*_NAMESPACE` ioctl dispatch in `syscall/fs.rs`.
  - **Done (`cbae4705`):** Verified and fixed `setresuid`/`setresgid` no-op preserving `fsuid`/`fsgid` (`tests/diff/starnix-process.sh` unskipped and passing in `f4ad3cf3`).
  - **Done (`3dbd72b8`):** Updated `ioprio_check` (`syscall/sched.rs`) to accept 10-bit `IOPRIO_PRIO_HINT` (`(ioprio >> 3) & 0x3ff`, requiring level 0 for `IOPRIO_CLASS_NONE`, stripping hints before host `set_thread_ioprio` for older Android hosts; `tests/diff/ioprio-klog.sh` updated), and added `SCHED_EXT = 7` (`sched_priority_range` → `0`, `set_policy`/`sched_setattr` → `EINVAL`).

#### 2. `kernel/time` (**P3**, No Compat Risk)
- **Sources:** `itimer.rs`, `syscall/posix_timer.rs`, `loadavg.rs`, `machine.rs` (`timers`), `kernel.rs`, `syscall/{mod.rs, misc.rs}`.
- **Baseline & Assessment:** Verified `v6.12` `include/uapi/linux/time.h` and `kernel/time/posix-timers.c` introduce **zero** new `CLOCK_*` IDs or `timer_*`/`itimer`/`nanosleep` UAPI changes (`timerfd` `read_iter` belongs to `kernel/poll` / `kernel/aio`). **No changes required.**

#### 3. `kernel/boot` (**P3**, No Compat Risk)
- **Sources:** `inittab.rs`, `kernel.rs` (`INIT`), `syscall/misc.rs` (`reboot`), `machine.rs` (lifecycle).
- **Baseline & Assessment:** `include/uapi/linux/reboot.h` in `v6.12` is identical to `6.1`. **No changes required.**

#### 4. `kernel/bug` (**P3**, No Compat Risk)
- **Sources:** `bug.rs`, `watchdog.rs`, `kernel.rs` (`Hold*`), `machine.rs` (`take_kills`/`stall`), `syscall/mod.rs` (`0xa991`).
- **Baseline & Assessment:** Appine-internal panic containment, `KillReport`, BKL watchdog, and `test-hooks` fault injector with no guest Linux UAPI surface. **No changes required.**

#### 5. `kernel/exec` (**P1/P3**, Low Compat Risk)
- **Sources:** `loader.rs`, `syscall/proc.rs` (`execve`/`execveat`).
- **Status:** **Phase 1 Done (`d72bdef7`).** `loader.rs` populates 20 `auxv` entries and caches `mm.auxv` (consumed by `PR_GET_AUXV`). `syscall/proc.rs::exec` now applies `mm.mdwe = cx.mm().inherited_mdwe()` at the point of no return (preserving `PR_MDWE_REFUSE_EXEC_GAIN` across `execve` unless `PR_MDWE_NO_INHERIT` is set). `execveat` flags and ELF segment alignment already match `v6.12` (**P3**); `AT_RSEQ_*` remains omitted while `rseq` is `-ENOSYS`.

#### 6. `kernel/ns` (**P1**, Medium Compat Risk)
- **Sources:** `nsproxy.rs`, `pidns.rs`, `syscall/ns.rs`, `syscall/proc.rs` (`unshare`), `syscall/misc.rs` (timens), `cred.rs` (`UserNs`).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`fa4ebff0`):** Implemented `NS_GET_MNTNS_ID` (`_IOR(0xb7, 5, __u64)`, Linux 6.11) returning 64-bit `MntNs::unique_ns_id` (`-EINVAL` on non-mnt nsfd; post-6.12 `NS_GET_ID` returns `-ENOTTY`).
  - **Done (`b184f51c`):** Implemented `open_ns_fd`, per-thread `setns`, and all ten `PIDFD_GET_*_NAMESPACE` (`_IO(0xFF, 1..=10)`, Linux 6.11) ioctls with `may_ptrace` checks (keeping post-6.12 `PIDFD_GET_INFO` returning `-ENOTTY`).
  - **Done (`c3903020`):** Added PID-namespace `vm.memfd_noexec` state (`PidNs::memfd_noexec_scope` ancestor max + `set_memfd_noexec_scope` parent-floor enforcement, matching `v6.12` `kernel/pid_sysctl.h`, with host-spawned groups sharing `k.pid_ns_of(INIT)` in `machine.rs`).
  - **Done (`12dc46be`):** Implemented `NS_GET_{PID,TGID}_{FROM,IN}_PIDNS` (`0x8004_b706..=0x8004_b709`, value-passed `pid_t`, `ESRCH` on `<= 0`/missing/invisible, worker TIDs and unreaped leaders) and extensible `NS_MNT_GET_{INFO,NEXT,PREV}` (`0xb70a..=0xb70c`, `MNT_NS_INFO_SIZE_VER0 = 16`, upfront `may_see_all_namespaces` `EPERM` on `NEXT`/`PREV`, tail-preserving copyout, leak-free `reserve_fd`/`unreserve`, `Vfs::adjacent_ns` skipping anonymous namespaces). Post-6.12 `NS_GET_ID` (`13`) and `PIDFD_GET_INFO` stay `ENOTTY`.

#### 7. `kernel/futex` (**P1**, Medium–High Compat Risk)
- **Sources:** `futex.rs`, `syscall/{misc.rs, fast.rs}`.
- **6.1 → 6.12 Deltas & Status:** **Done (`894f6e83`).**
  - Implemented `#454` `futex_wake`, `#455` `futex_wait`, and `#456` `futex_requeue` (Linux 6.7) sharing `Futexes` with classic `futex(98)` and `futex_waitv(449)`, plus `futex_waitv` full-vector validation alignment.
  - **Empirical `6.12.115` correction:** Real Linux `6.12.115` supports **`FUTEX2_SIZE_U32` (`2`) only** (`FUTEX2_VALID_MASK = 0x83`); `FUTEX2_SIZE_{U8,U16,U64}` and Linux 6.16 `FUTEX2_NUMA` (`0x04`) all return `-EINVAL`.

#### 8. `kernel/signal` (**P0**, High Compat Risk)
- **Sources:** `signal.rs`, `syscall/sig.rs`, `coredump.rs`, `klog.rs`, `stub.rs`, `errno.rs`, `debug.rs`, `fd.rs` (`SignalFd`), `syscall/{mod.rs, misc.rs}`, `task.rs`.
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`f4ad3cf3`):** Updated `RELEASE` (`misc.rs`) and `show_unhandled` (`signal.rs`) to `6.12.0-appine`.
  - **Done (`b184f51c`):** Implemented `PIDFD_SIGNAL_THREAD` (`1`), `PIDFD_SIGNAL_THREAD_GROUP` (`2`), and `PIDFD_SIGNAL_PROCESS_GROUP` (`4`) in `pidfd_send_signal` (`sig.rs`, Linux 6.9) with PID-namespace visibility checks.
  - **Done (`cbae4705`):** Removed `CAP_SYS_ADMIN` fallback + `sys_admin_warned` in `check_syslog_permissions` (`misc.rs`, `klog.rs`, Linux 6.8/6.9) so `!CAP_SYSLOG` returns `EPERM`.
  - **Done (`3dbd72b8`):** Raised `klog::LOG_LINE_MAX` `992 -> 1024` and `PRINTK_MESSAGE_MAX = 2048` (`klog.rs`, `tests/diff/kmsg.sh` updated); added `%C` (CPU ID) in `coredump.rs`; **strict 6.12 finding:** omitted `TAINT_FWCTL` (bit 19 `'J'` landed in **Linux 6.15**, not `6.12.115` `include/linux/panic.h` which has 19 flags `0..=18`; added regression test in `signal.rs`).

#### 9. `kernel/ptrace` (**P3**, No Compat Risk)
- **Sources:** `ptrace.rs`, `syscall/ptrace.rs`.
- **Baseline & Assessment:** `regset_shape` (`syscall/ptrace.rs:425-438`) returns `EINVAL` for unadvertised `NT_ARM_*` regsets. Since `core/engine` does not advertise SME2 (`NT_ARM_ZT` `0x40d`, 6.3), FPMR (`NT_ARM_FPMR` `0x40e`, 6.9), or POE (`NT_ARM_POE` `0x40f`, 6.12), returning `EINVAL` already matches Linux `v6.12`. (`PTRACE_SET_SYSCALL_INFO` `0x4212` is Linux 6.16, excluded; `0x420f` in `v6.12` is `PTRACE_GET_RSEQ_CONFIGURATION`, and `syscall/ptrace.rs:50` stops at `PTRACE_GET_SYSCALL_INFO = 0x420e`.) **No changes required.**

#### 10. `kernel/vdso` (**P0**, High Compat Risk)
- **Sources:** `vdso.rs`.
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`f4ad3cf3`):** Updated `VERSION_CODE` to `6 << 16 | 12 << 8` (`0x0006_0c00`) and unit tests; added `DT_GNU_HASH` (`0x6fff_fef5`) symbol-count fallback (`gnu_symbol_count`) and readable probe stack frame (`sp = buf - 16`) in `host_works` so Debian 13 `6.12.115` host vDSO images validate (`the_host_vdso_is_used` passes).
  - **Done (`6fc665e4`):** Probed arm64 `6.12.115` (`[vvar]` 8 KiB) vs upstream `6.15+` (page-2 RNG beyond page-1 `SIGBUS` hole, incompatible with `Mm::map_vvar`'s single readable prefix), kept `__kernel_getrandom` hidden, and fixed `hide_others` to clear both `st_shndx` (`SHN_UNDEF`) and `st_value` (`0`) so `glibc 2.41+` skips hidden symbols (`_dl_vdso_vsym` checks `st_value == 0`; verified live on glibc 2.41 Tier 0/1 under seccomp). Exposing `__kernel_getrandom` remains deferred.

#### 11. `kernel/cred` (**P2**, Low–Medium Compat Risk)
- **Sources:** `cred.rs` (excluding `UserNs`), `syscall/cred.rs`, `seccomp.rs`.
- **Baseline & Status:** `CAP_LAST_CAP` remains `40` in `v6.12` (Linux 6.14 `SECBIT_EXEC_*` excluded); `seccomp::CACHED_NRS = 512` covers `#451..#462`. **Done (`cbae4705`, `e40b0937`):** Preserved `fsuid`/`fsgid` on `setresuid`/`setresgid` no-ops, and implemented `#459` `lsm_get_self_attr`, `#460` `lsm_set_self_attr`, and `#461` `lsm_list_modules` (Linux 6.8, `include/uapi/linux/lsm.h` & `security/lsm_syscalls.c`: `[LSM_ID_CAPABILITY = 100]` from `lsm_list_modules`, exact `v6.12` validation order, `*size` writeback, and `EOPNOTSUPP` on get/set; LTP `lsm_list_modules01` PASS, other 5 `lsm_*` legitimately `CONF` without `securityfs`/MAC LSM).

---

### 3.2 `core/kernel`: VFS, File I/O, Mounts, Overlay, FUSE, Locks, Pipes, Xattr, Inotify, AIO, Loop & Store (13 Modules)

#### 12. `kernel/vfs` (**P0**, High Compat Risk)
- **Sources:** `vfs/{mod.rs, dev.rs}`, `syscall/fs.rs` (VFS), `syscall/mount.rs` (`parse_tmpfs`).
- **6.1 → 6.12 Deltas & Status:** **Phase 1 Complete (`9123f950`, `fa4ebff0`).**
  - **Done (`9123f950`):** Implemented `fchmodat2` (`#452`, `AT_SYMLINK_NOFOLLOW`/`AT_EMPTY_PATH`, `EROFS` before `S_IFLNK => EOPNOTSUPP`); rejected `O_CREAT | O_DIRECTORY` with `EINVAL` in `openat`/`openat2` and removed plain `O_DIRECTORY` from `openat2` `RESOLVE_CACHED` `busy` mask; permitted `O_DIRECT` on `Fs::Tmpfs` regular files and `open_tmpfile`; added `tmpfs` `noswap` (`TmpfsParams::noswap`: init-userns `CAP_SYS_ADMIN`, fixed at mount, emitted in `mountinfo`). **Empirical `6.12.115` finding:** `quota`/`usrquota`/`grpquota` remain `EINVAL` matching Debian 13 `6.12.115` `!CONFIG_TMPFS_QUOTA`.
  - **Done (`fa4ebff0`, `ef32d35f`, `3caca004`):** Implemented `STATX_MNT_ID_UNIQUE` (`0x4000`, Linux 6.8) in `statx` using 64-bit `Mount::unique_id` (falling back from `Fast::statx`, clearing `STATX_MNT_ID` when `STATX_MNT_ID_UNIQUE` is requested, and leaving `STATX_SUBVOL`/`STATX_WRITE_ATOMIC` clear); added `StatxExtra` and `STATX_BTIME`/`stx_btime` encoding across store, tmpfs, overlay, and FUSE (omitted on synthetic `/proc`/`/sys`), passing `Stat::btime_ns` through lockless `Fast::statx` and sharing `with_blksize` with `syscall/fuse.rs`.

#### 13. `kernel/files` (**P0**, High Compat Risk)
- **Sources:** `fd.rs`, `gpu.rs`, `syscall/gpu.rs`, `syscall/fs.rs` (`open*`/`close*`/`dup*`/`fcntl`/`ioctl`/`memfd_create`/`name_to_handle_at`).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`9123f950`):** Implemented `F_DUPFD_QUERY` (`1027`, incl. `O_PATH`, `Rc::ptr_eq`) and `F_CREATED_QUERY` (`1028`, via `OpenFile::created`). **Empirical `6.12.115` finding:** `F_CREATED_QUERY` is allowed on `O_PATH` (`0`), returns `1` only on newly created named `O_CREAT` (store, overlay, FUSE, mqueue), and returns `0` on `O_TMPFILE`/`memfd`/reopen/existing files.
  - **Done (`fa4ebff0`, `b184f51c`):** Implemented `AT_HANDLE_MNT_ID_UNIQUE` (`0x001`), `FileKind::FsContext`, and thread-scoped `Pidfd` identity + ioctl dispatch.
  - **Done (`c3903020`):** Wired `memfd_create` (`fs.rs`) to PID-namespace `vm.memfd_noexec` (`0`/`1`/`2`, Linux 6.3, matching all 21 flag/scope combinations and `EINVAL -> EACCES -> EFAULT` order on `6.12.115`) and deferred `MEMFD_NOEXEC` snapshot generation in `open_pseudo`.
  - Keep `syscall/gpu.rs` Venus DRM render-node ioctls unchanged (`VIRTGPU_*` core ABI unchanged in `v6.12`).

#### 14. `kernel/fileio` (**P1**, Medium Compat Risk)
- **Sources:** `syscall/fs.rs` (I/O, seek, clone, truncate, fallocate, sync, `cachestat` — `.agents/MODULES.md:22` synced in `aefa542d`).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`f4ad3cf3`, `c3903020`, `730d8a89`):** Added `read_iter`-style vectored scatter across iovecs for `IoPath::TimerFd`, `IoPath::SignalFd`, and offset-0 `vm.memfd_noexec` in `syscall/fs.rs` (preserving whole-record fault atomicity on `signalfd` via `read_signal_records` and `IovCursor::copy_out`, and checking `euid == 0` before copying in `write_sysctl_iov`).
  - **Done (`9123f950`):** Aligned `cachestat` (`#451`) with **empirical `6.12.115` semantics**: returns `0` (`[0; 5]`, **not** `ESPIPE`) on pipes/FIFOs/sockets/non-pagecache fds, checks `EBADF` (incl. `O_PATH`) `-> EFAULT -> EINVAL`, and wraps `(off + len - 1) >> 12` (returning `[0; 5]` when `end_page < start_page` and querying the single page on intra-page wrap).
  - `pvectored` already handles `RWF_NOAPPEND` (`0x20`); `RWF_ATOMIC` (`0x40`, Linux 6.11) returning `EOPNOTSUPP` is already covered by `RWF_SUPPORTED` (**P3**).

#### 15. `kernel/mount` (**P1**, High Compat Risk)
- **Sources:** `syscall/mount.rs`, `syscall/mount/{context.rs, query.rs}`, `vfs/mod.rs` (mount table, `Mount`, `MntNs`).
- **6.1 → 6.12 Deltas & Status:** **Phase 1 + Gate ② Complete (`fa4ebff0`, `843b2111`).**
  - **Done (`fa4ebff0`, `843b2111`):** Added monotonic 64-bit `Mount::unique_id` (plus reserved `ANON_MOUNT_UNIQUE_ID`) and `MntNs::unique_ns_id`; implemented `statmount` (`457`) and `listmount` (`458`) in `syscall/mount/query.rs` strictly per `v6.12` (`VER0 = 24`/`VER1 = 32`, `spare == 0`, `LSMT_ROOT`, `LISTMOUNT_REVERSE`, `STATMOUNT_*` `0x01..0x80` ONLY, foreign `mnt_ns_id` checks, plus `843b2111` fixes for `EPERM` vs `ENOENT`, `mnt_id == 0`/invalid `param` `EINVAL`, and stacked-root `umount("/")`); implemented `MOVE_MOUNT_BENEATH` (`0x200`) with peer propagation; implemented `fsopen` (`430`), `fsconfig` (`431`), `fsmount` (`432`), `fspick` (`433`) in `syscall/mount/context.rs` (`FileKind::FsContext`, plus `843b2111` `tmpfs` `source`/reconfigure and `invalid-fd` fixes — all 18 `statmount`/`listmount`/`fsconfig`/`fspick` LTP tests PASS). `may_mount_on` already matched `6.12` `mount08` `ENOENT`.

#### 16. `kernel/aio` (**P1**, Medium Compat Risk)
- **Sources:** `syscall/aio.rs`.
- **Status:** **Done (`f4ad3cf3`).** Updated `has_iter` for `FileKind::TimerFd(_)` and `FileKind::SignalFd(_)` to `!write` (`IOCB_CMD_PREAD`/`PREADV` succeed, `PWRITE`/`PWRITEV` return `EINVAL`) matching Linux 6.10 `.read_iter()` + `FMODE_NOWAIT`, with `tests/diff/aio.sh` unskipped and passing.

#### 17. `kernel/fuse` (**P1/P2**, Medium Compat Risk)
- **Sources:** `vfs/fuse.rs`, `syscall/fuse.rs`.
- **Empirical `6.12.115` Finding (`f4ad3cf3`):** Real Linux `6.12.115` returns **`EINVAL`** (not `EPERM`) on `FUSE_DEV_IOC_CLONE` from an unattached `/dev/fuse`; `EPERM` landed post-6.12 (recorded in Table 1.4). Kept `EINVAL` in `syscall/fuse.rs`, retained the assertion in `tests/guest/linux612.c`, and kept `tests/diff/fuse.sh` skipping unattached clone for 6.12 vs CI ~7.0 portability.
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`6dfc05ec`, `730d8a89`):** Bumped `KERNEL_MINOR` (`vfs/fuse.rs`) from `37` to **`41`** (`v6.12`; Linux 6.14's `7.42` / `FUSE_OVER_IO_URING` excluded), widened `init::*`/`Conn::flags` to `u64` with `FUSE_INIT_EXT` (`1 << 30`) offered and unimplemented `flags2` bits left `0`, matched `6.12.115` short-reply zero-fill / `minor < 5` `max_write = 4096` / `minor < 6` zero-flags / oversized-or-payload-error INIT consumption rules, added unit tests + 9 portable `fz.py` INIT handshakes in `tests/diff/fuse.sh`, and synced `.agents/MODULES.md:31` (`aefa542d`) + `.agents/maps/kernel/fuse.md`.
  - **Done (`ef32d35f`, `3caca004`):** Offered `FUSE_HAS_EXPIRE_ONLY` (`1 << 35`, `flags2` bit 3) in `FUSE_INIT` and implemented `expire_entry` (stales parent attrs and clears deadline/token without detaching dentry or marking `/proc/self/fd` deleted, calling `syscall::dentry_unlinked` on regular `INVAL_ENTRY`/`DELETE`); implemented opcode `52` `FUSE_STATX` (`7.39`, 24 B `fuse_statx_in`, 288 B `fuse_statx_out`, `Query::Statx`, `STATX_REPLY`, `no::STATX` `ENOSYS` fallback to `FUSE_GETATTR`, `minor >= 39` gate, shared `update_attr` auto-invalidation). **Deferred:** `FUSE_PASSTHROUGH` (`7.40`, bit 37 remains `0` and `FUSE_DEV_IOC_BACKING_{OPEN,CLOSE}` stay `ENOTTY`).

#### 18. `kernel/overlay` (**P2**, Medium Compat Risk)
- **Sources:** `vfs/overlay.rs`, `vfs/mod.rs`, `syscall/{fs.rs, mount.rs}`.
- **6.1 → 6.12 Status (`ef32d35f`, `3caca004`):** **Done.** Added `verity=` (`off` accepted/omitted in `mountinfo`, `on`/`require` → `EOPNOTSUPP` without `CONFIG_FS_VERITY`, invalid → `EINVAL`) and `uuid=auto|null|on|off`; added unified `lowerdir+`, `datadir+`, and `lowerdir=l1::d1` parsing/validation across both `mount(2)` and `fsopen`/`fsconfig` via shared `split_lowerdir`/`append_layer` helpers (borrowing slices in `split_escaped`), exact `6.12.115` ordering and `metacopy=on` rules, and `lowerdir+=`/`datadir+=` `mountinfo` formatting (fixing `escape_option` not to escape `=`). **Strict 6.12 finding:** Kept `override_creds=on|off` returning `EINVAL` (empirically verified `Unknown parameter 'override_creds'` on `6.12.115`; merged in **Linux 6.15**, Table 1.4). Kept upstream `6.12` default `redirect_dir=off`/`follow` (CI `ubuntu-24.04-arm` sets `CONFIG_OVERLAY_FS_REDIRECT_DIR=y`).

#### 19. `kernel/loop` (**P2**, Low–Medium Compat Risk)
- **Sources:** `syscall/loopdev.rs`.
- **Empirical `6.12.115` Finding (`f4ad3cf3`):** Upstream commit `47dd67532303` ("block/bdev: lift block size restrictions to 64k") landed in **Linux 6.15**, not 6.10; real Linux `6.12.115` (`PAGE_SIZE = 4096`) returns **`EINVAL`** for `LOOP_SET_BLOCK_SIZE` `8192..=65536` (recorded in Table 1.4). Kept `valid_block_size` at `512..=4096` in `syscall/loopdev.rs`, retained `8192 -> EINVAL` in `tests/guest/linux612.c`, and kept `tests/diff/loop.sh` skipping `8192` for 6.12 vs CI ~7.0 portability.
- **6.1 → 6.12 Status (`ef32d35f`):** **Done.** Implemented single-opener `LOOP_CLR_FD` `Lo_rundown` deferred unbind matching `6.12.115` (`ENXIO` on `open`/status/config/clear/resize ioctls, `EBUSY` on `LOOP_SET_FD`/`LOOP_CONFIGURE`/`LOOP_CTL_REMOVE`, `EIO` on `read`/`write`/`BLKZEROOUT`, retaining size & `diskseq` until `LoopOpen::drop` clears & bumps `diskseq`), expanded `tests/diff/loop.sh`, and aligned `tests/guest/{fs_io_regressions,mount_proc_sys}.c`.

#### 20. `kernel/inotify` (**P2**, Low Compat Risk)
- **Sources:** `syscall/inotify.rs`.
- **Status & Assessment:** **Done (`0483e1a0`, `6962ba38`, `ef32d35f`).** Aligned truncating opens (`open_notify`, `open_by_handle_at`, and `inotify::host_change`) to emit `IN_OPEN` before `IN_MODIFY` matching Linux `do_open` (`gvisor-fs` `Inotify.OpenWithTruncGeneratesModify` PASS), and exposed `inotify::unlinked` as `syscall::dentry_unlinked` for non-`EXPIRE_ONLY` FUSE invalidations. **Empirical `6.12.115` finding (`ef32d35f`):** Probing custom `FUSE_CREATE`/`MKNOD` daemons and `sshfs` on real `6.12.115` confirmed `IN_CREATE` is emitted **before** `IN_OPEN` (matching Appine; the reversed order was a Linux 6.8 quirk); kept Appine's order and tightened `tests/diff/fuse-tools.sh` to assert exact order without sorting. `inotify` UAPI is unchanged across `6.1`–`6.12` (`fanotify` `262..263` stays `ENOSYS`; `FAN_MNT_*` is 6.14).

#### 21. `kernel/store` (**P3**, Low Compat Risk)
- **Sources:** `vfs/{store.rs, import.rs, browse.rs}`, `lib.rs`.
- **Status (`ef32d35f`):** **Done.** `setattr_should_drop_sgid` (6.2+) was already present, and `tmpfs` `O_DIRECT` needed no schema change. Implemented Phase 3 nullable `inodes.btime_ns INTEGER` with backward-compatible O(1) `ALTER TABLE` migration (legacy rows retain `None` and omit `STATX_BTIME`), immutable creation-time recording across all inode types, and `Stat`/`Cache` propagation to `statx`.

#### 22. `kernel/locks` (**P3**, Low Compat Risk)
- **Sources:** `locks.rs`, `syscall/lease.rs`, `syscall/fs.rs` (`flock`/fcntl locks).
- **Assessment:** No `6.1` → `6.12` UAPI, flag, or `/proc/locks` format changes in `fs/locks.c`. **No changes required.**

#### 23. `kernel/pipe` (**P3**, Low Compat Risk)
- **Sources:** `pipe.rs`, `syscall/fs.rs` (`pipe2`, `splice`, `tee`, `vmsplice`, FIFO).
- **Assessment:** No `6.1` → `6.12` UAPI changes (`/dev/zero` and `/dev/full` splice already match `6.8+`, `kernel/pipe.md` D2). **No changes required.**

#### 24. `kernel/xattr` (**P2**, Low–Medium Compat Risk)
- **Sources:** `syscall/xattr.rs`, `vfs/acl.rs`.
- **6.1 → 6.12 Status (`0483e1a0`):** **Done.** `*xattrat` (`#463..#466`) landed in **Linux 6.13** and remain `-ENOSYS` (Table 1.4). Implemented Linux 6.2+ zero-length POSIX ACL removal (`acl_value_entries` treating `b""` and empty 4-byte v2 headers as `vfs_remove_acl`, aligning ext4/tmpfs/overlay mode/SGID/ctime rules and FUSE `FUSE_REMOVEXATTR` delegation; `gvisor-devices` `All/PosixACLTest.RemoveACLOnFileNotCopiedUp/OverlayLower` PASS).

---

### 3.3 `core/kernel`: Procfs, Sysctl, Sysfs, Cgroups, TTY & IPC (6 Modules)

#### 25. `kernel/procfs` (**P0/P1/P2**, High Compat Risk)
- **Sources:** `pseudo.rs` (excluding sysctl/sysfs sections).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`f4ad3cf3`):** Updated `/proc/version` to `6.12.0-appine`; matched real `6.12.115` zombie `open()` `mm_access` semantics by returning **`ESRCH` for all 5 files (`mem`, `pagemap`, `environ`, `auxv`, `smaps_rollup`)** on single-thread zombies and multi-thread zombie leaders + `task/<leader>/*`, while keeping `maps`/`smaps`/`cmdline` open->EOF and pre-opened fds reading EOF.
  - **Done (`d72bdef7`, `b184f51c`, `c3903020`):** Implemented `PROCMAP_QUERY` (`_IOWR('f', 17, struct procmap_query)`) on `Entry::Maps` with GNU build-id inspection, emitted `sl`/`dp` `VmFlags` in `smaps`, updated `pidfd` `fdinfo` `Pid`/`NSpid` via `Pidfd::target_pid`, and extended `HWCAP2_NAMES` (`pseudo.rs`) from 20 to all 64 Linux `v6.12` arm64 entries (`dcpodp`..`poe`, bits `0..63`, excluding `AT_HWCAP3`/`4`).
  - **Done (`3dbd72b8`):** Implemented `PAGEMAP_SCAN` (`0xc060_6610`, Linux 6.7) on `Entry::Pagemap` (borrow-free ioctl dispatch using open-time weak `Mm`, 128-region bounded batch copyout with `retry_user_pages`, `Mm::mapped_ranges`, `PM_SCAN_CHECK_WPASYNC => EPERM` on mapped VMAs / `0` on unmapped, `PM_SCAN_WP_MATCHING` skipping non-UFFD-WP VMAs, `PAGE_IS_WRITTEN`, `walk_end` writeback); added `Zswap: 0 kB`, `Zswapped: 0 kB`, `SecPageTables: 0 kB` in `/proc/meminfo`, `KSM: 0 kB` (Linux 6.6) in `smaps`/`smaps_rollup`, `mg` `VmFlags` for `PR_SET_MEMORY_MERGE`, and `[anon:...]` / `[anon_shmem:...]` names in `maps`/`smaps`/`PROCMAP_QUERY`.

#### 26. `kernel/sysctl` (**P0/P1/P2**, Medium–High Compat Risk)
- **Sources:** `pseudo.rs` (`STATIC`, `RECORDED`, `NetConf`, `NetSysctl`, `NetStatic`, `IpcSysctl`, `UtsSysctl`, `PidSysctl`, `SysctlKind`, `ns_root_owner` — `.agents/MODULES.md:33` synced in `aefa542d` & `3dbd72b8`).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`f4ad3cf3`):** Updated `sys/kernel/osrelease` to `"6.12.0-appine\n"` (`CAP_LAST_CAP` stays `40`), and added `sys/dev/tty/legacy_tiocsti` (mode `0644`, `proc_dobool`, default `0`).
  - **Done (`c3903020`):** Added PID-namespace-scoped `/proc/sys/vm/memfd_noexec` (mode `0644`, default `0`, ancestor max effective scope, local writes from parent floor through `2`, active-PID-ns read/write on held fds, `euid == 0` + `ns_capable(&pid_ns.owner, CAP_SYS_ADMIN)` checks, and `proc_dointvec_minmax` parsing/offset semantics verified on `6.12.115`).
  - **Done (`3dbd72b8`):** **Empirical `6.12.115` finding for `IpcSysctl`:** Linux `ipc_permissions`/`mq_permissions` + `set_ownership` map `stat` uid/gid and open permission checks to the pinned IPC namespace's mapped root UID/GID (`uid 0` in child `user_ns`+`ipc_ns` succeeds even without caps, while non-root `uid 1` with `CAP_SYS_RESOURCE`, child `user_ns` without `NEWIPC`, and init-root in child `ipc_ns` get `EACCES`); refactored `sysctl_kind` to `SysctlKind` + `ns_root_owner`. Kept `sys/kernel/io_uring_{disabled,group}` omitted to align with Linux 6.12 `!CONFIG_IO_URING` (`ENOSYS`).

#### 27. `kernel/sysfs` (**P2**, Medium Compat Risk)
- **Sources:** `pseudo.rs` (`SYS_*`, `SYS_DEV_BLOCK_DIR`, `ROOT_BLOCK_DEV`, `ROOT_PART_START`, `SysDevBlock`, `BLOCK_FILES`, `NET_FILES`, `CPU_FILES`, `HOST_CPU_FILES` — `.agents/MODULES.md:34` synced in `aefa542d`).
- **6.1 → 6.12 Status (`3dbd72b8`):** **Done.** Added `/sys/kernel/sched_ext/{state,enable_seq}` (`"disabled\n"`, `"0\n"`, `0444`, Linux 6.12) to `SYS_STATIC`.

#### 28. `kernel/cgroup` (**P0**, High Compat Risk)
- **Sources:** `cgroup.rs`, `bpf.rs`, `syscall/bpf.rs`.
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`26c46ff5`):** Changed `memory.peak` from `0o444` to `0o644` with write-to-reset (`reset_memory_peak` + `Oom::reset_peak` for root, keeping `EPERM` under `nsdelegate`; **caveat:** child resets update the cgroup's shared `mem_peak` rather than Linux 6.12's per-open-fd local watermark, documented in `.agents/maps/kernel/cgroup.md`). Bumped `bpf_attr` `ATTR_SIZE` from `144` to **`152`** (`log_true_size` writeback, `BPF_LOG_FIXED`, `BPF_F_TOKEN_FD`, `BPF_TOKEN_CREATE => EOPNOTSUPP`) while keeping `INFO_SIZE = 232` and `bpf::sha1` (`fd_array_cnt` and SHA-256 are 6.14+).
  - **Done (`88ce4487`):** Added `pids.peak` (`0o444`, bottom-up tentative watermark matching `pids_try_charge`), `pids.events.local` + hierarchical `pids.events` (with `POLLPRI`/`IN_MODIFY` notifications), and `cgroup.stat` `nr_subsys_<name>` / `nr_dying_subsys_<name>` for Appine's 4 available controllers (`cpuset`, `cpu`, `memory`, `pids`).
  - **Done (`12dc46be`):** Added `memory.swap.peak` (`0o644`, child resettable including empty/non-UTF-8, root/`ns_root` `EPERM`), `cpuset.cpus.exclusive` (`0o644`, canonical range formatting, `EINVAL` on syntax/sibling conflict, `ERANGE` out-of-range, 64-CPU shift cap in unified `parse_cpu_mask`), `cpu.stat` `core_sched.force_idle_usec 0` after `system_usec`, and `memory.stat` `zswap`/`zswapped` right after `shmem` (alongside verified existing `oom_group_kill`, `anon_thp`, `file_thp`).

#### 29. `kernel/tty` (**P0**, High Compat Risk)
- **Sources:** `tty.rs`, `syscall/tty.rs`, `terminal.rs`.
- **Status:** **Done (`f4ad3cf3`).** Added `Kernel::legacy_tiocsti: bool` (default `false` = `0`) backed by `/proc/sys/dev/tty/legacy_tiocsti`, returning `Err(Errno::EIO)` on `TIOCSTI` when `!legacy_tiocsti && !capable(CAP_SYS_ADMIN)` before the `EPERM` controlling-terminal check. `termios2` and `n_tty` are unchanged in `v6.12`.

#### 30. `kernel/ipc` (**P2**, Low–Medium Compat Risk)
- **Sources:** `ipc.rs`, `syscall/{ipc.rs, mqueue.rs}`.
- **6.1 → 6.12 Status (`3dbd72b8`):** **Done.** Core SysV IPC and POSIX mqueue syscalls, limits, and `/proc/sysvipc/*` formats are unchanged in `6.1`–`6.12`; `IpcSysctl` ownership/permissions now follow Linux 6.12's mapped-root `user_ns`+`ipc_ns` rules (`SysctlKind` + `ns_root_owner`).

---

### 3.4 `core/kernel`: Networking & Multiplexing (8 Modules)

#### 31. `kernel/net` (**P2**, Low–Medium Compat Risk)
- **Sources:** `net.rs`, `syscall/net.rs`, `portmap.rs`, `traffic.rs`, `origdst.rs`.
- **Status (`cbae4705`, `390d1d60`):** **Done.** Fixed `SockOpts::set` to return `ENOPROTOOPT` for unknown options and wired `SO_PASSPIDFD`/`SO_PEERPIDFD` across inet/unix/netlink; rejected `MSG_SOCK_DEVMEM` (`0x0200_0000`) on `recv_into` with `EOPNOTSUPP` (stripped from host send paths) and `SO_DEVMEM_DONTNEED` (`80`) on `getsockopt` (all families) and inet `setsockopt` with `ENOPROTOOPT`; lifted the sockopt cap to 512 B for `IPPROTO_TCP` `TCP_AO_*` (`38..=42`) with bounded `hal::net::get_ao_keys` for stride-based `TCP_AO_GET_KEYS`; appended `TCPPLBRehash TCPAORequired TCPAOBad TCPAOKeyNotFound TCPAOGood TCPAODroppedIcmps` to `NETSTAT_TCP` matching `6.12.115` `/proc/net/netstat`. `SOCK_MIN_SNDBUF` (`4608`) / `SOCK_MIN_RCVBUF` (`2304`) are unchanged in `v6.12`.

#### 32. `kernel/rawicmp` (**P3**, No Compat Risk)
- **Sources:** `rawicmp.rs`, `syscall/net.rs` (`raw_recv`, `take_errors`).
- **Assessment:** `net/ipv4/ping.c`, `ICMP_FILTER`, `ICMPV6_FILTER`, and `IP_RECVERR` saw no UAPI changes in `6.2`–`6.12`. **No changes required.**

#### 33. `kernel/route` (**P3**, Low Compat Risk)
- **Sources:** `route.rs`.
- **Assessment:** `get_input` (`route.rs:645-647`) returns `EXDEV` on down/unaddressed `iif`, which **still matches Linux `v6.12`** (`EXDEV → EINVAL` landed in **6.13**). Do **not** alter `route.rs:646`. (`cbae4705` propagated live loopback rename names into `NamespaceRoutes`.) **No further changes required.**

#### 34. `kernel/netlink` (**P2**, Low Compat Risk)
- **Sources:** `net.rs` & `syscall/net.rs` (netlink sections).
- **Status (`c8a9ac64`, `390d1d60`):** **Done.** Restored netlink classic BPF filter socket options (`SO_ATTACH_FILTER`, `SO_DETACH_FILTER`, `SO_GET_FILTER`, `SO_LOCK_FILTER`, `SO_ATTACH_BPF`, fixing `gvisor-sys-admin` `NetlinkUeventTest.AttachFilter`), and added `DumpMessages::with_done` so `RTM_GETRULE` coalesces `NLMSG_DONE` with rules (matching `6.12.115` `fib_nl_dumprule` and `GENL_ID_CTRL`) while keeping `RTM_GETLINK`/`RTM_GETADDR`/`RTM_GETROUTE` `NLMSG_DONE` separate. `RTM_MAX = 123`, `ngroups() = 36` (`RTNLGRP_MAX`), and `AF_MAX = 46` match `v6.12` (`RTNLGRP_IPV4_MCADDR` is 6.13/6.14); `nlctrl` already implements 6.8 `CTRL_CMD_GETPOLICY`.

#### 35. `kernel/netns` (**P1**/**P2**, Medium Compat Risk)
- **Sources:** `netns.rs`, `netdev.rs`, `forward.rs`, `netconf.rs`.
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`cbae4705`):** Removed the `IFF_UP` `EBUSY` guard in `netdev::rename` to allow live renaming of active virtual devices and namespace loopback interfaces (with `inetdev_changename` IPv4 label updates and route name propagation, Linux 6.2).
  - **Done (`390d1d60`):** Added 4 IPv6 conf entries (`accept_ra_min_lft`, `ra_honor_pio_life`, `ra_honor_pio_pflag`, `regen_min_advance`; 58 → 62), 14 per-netns IPv4 sysctls (`fib_multipath_hash_seed`, `icmp_msgs_*`, `tcp_backlog_ack_defer`, `tcp_plb_*`, `tcp_rto_min_us`, `tcp_shrink_window`, `tcp_syn_linear_timeouts`, `udp_*_hash_entries`; 145 → 159), and per-slot min/max validation including `ipv4/tcp_rmem >= 4096`.

#### 36. `kernel/nft` (**P2**, Low Compat Risk)
- **Sources:** `nft.rs`.
- **Status (`c8a9ac64`, `390d1d60`):** **Done.** Already implements `6.3` `NFT_MSG_DESTROY*` and `6.8` dumps; aligned `nft::handle_with_notes` and `nft::batch` with Linux 6.12 batch ACK/genid/abort ordering (`gvisor-devices` 76/76 + `gvisor-sys-admin` 3/3 `socket_netlink_netfilter_test` PASS); added `"inner"` to `EXPRS` (39 → 40); and supported **`NFT_TABLE_F_PERSIST` (`0x4`, verified in `6.12.115` `nf_tables.h`; `NFT_TABLE_F_OWNER = 0x2` stays `EOPNOTSUPP`)** with immutable-on-update validation, dormant toggling, and no-op `NEWTABLE` generation preservation.

#### 37. `kernel/unix` (**P1**, High Compat Risk)
- **Sources:** `unix.rs`, `syscall/unix.rs`.
- **Status:** **Done (`cbae4705`).** Implemented `PeerPid`, `SO_PASSPIDFD` (`76`), `SO_PEERPIDFD` (`77`), and `SCM_PIDFD` delivery (with `accept` inheritance, autobind, stream-read splitting, and atomic fd rollback on copyout faults), fixed `SockOpts::set` to stop silently accepting unknown options, and rejected `setsockopt(SO_PEERPIDFD)` with `ENOPROTOOPT`. (`collect_once` cycle GC already satisfies 6.10 SCC semantics.)

#### 38. `kernel/poll` (**P1**, High Compat Risk)
- **Sources:** `syscall/{poll.rs, timerfd.rs}` (+ `syscall/{fs.rs, aio.rs}` touchpoints).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`b184f51c`):** Emit `POLLIN | POLLRDNORM | POLLHUP` on reaped / non-leader-exited `FileKind::Pidfd` (`wake::CHILD | wake::EXITED`, Linux 6.9).
  - **Done (`f4ad3cf3`, `c0c517ac`):** Supported `read_iter` vectored `readv` and native AIO reads on `TimerFd` (Linux 6.10), and rejected `FileKind::FsContext(_)` in `epoll_ctl` with `EPERM` (LTP `epoll_ctl06` PASS).
  - **Done (`12dc46be`):** Implemented `EPIOCSPARAMS` (`0x4008_8a01`) and `EPIOCGPARAMS` (`0x8008_8a02`) with shared `EpollParams` on `Epoll` and borrow-free `ioctl` dispatch (`__pad == 0`, `busy_poll_usecs <= S32_MAX`, `prefer_busy_poll <= 1` `EINVAL` before initial-userns `CAP_NET_ADMIN` `EPERM` for `busy_poll_budget > 64`).
  - Kept `epoll_pwait` `access_ok` (`EFAULT`) before `fdget` (`EBADF`) — matches `v6.12`.

---

### 3.5 `core/kernel`: Memory Management (5 Modules)

#### 39. `kernel/mm` (**P1**, Medium–High Compat Risk)
- **Sources:** `mm.rs`, `syscall/mem.rs`, `uaccess.rs`, `task.rs` (page fault).
- **6.1 → 6.12 Deltas & Status:**
  - **Done (`d72bdef7`):** Implemented `mseal` (`#462`, `Vma::sealed`, atomic pre-checks in `mseal`/`munmap`/`MAP_FIXED`/`mremap`/`brk` shrink, per-VMA checks in `mprotect` and discarding `madvise` on non-writable private anon VMAs, `"sl"` in `smaps`); enforced `PR_SET_MDWE` / `PR_GET_MDWE` in `mmap`/`mprotect`/`attach_shm`; implemented `MAP_DROPPABLE` (`0x08`, anon-only, no `MAP_LOCKED`, `noreserve` + `wipeonfork` + `dontdump`, skip `mlock*`/`MCL_FUTURE`, reject `MADV_KEEPONFORK`/`MADV_DODUMP`, `"dp"` in `smaps`); implemented `PROCMAP_QUERY` (`_IOWR('f', 17, struct procmap_query)`) on `/proc/<pid>/maps`.
  - **Done (`3dbd72b8`):** Implemented `PAGEMAP_SCAN` (`0xc060_6610`, 6.7) on `/proc/<pid>/pagemap` (`Mm::mapped_ranges`), `MEMBARRIER_CMD_GET_REGISTRATIONS` (`1 << 9`, 6.3) in `syscall/misc.rs`, `PR_SET_MEMORY_MERGE`/`PR_GET_MEMORY_MERGE` (`67`/`68`, 6.4, `mg` in `smaps`), and `PR_SET_VMA_ANON_NAME` (`PR_SET_VMA = 0x53564d41`, `0`, 79-char printable ASCII validation, `can_merge` + `brk_extend` + `update_range` no-op split avoidance).
  - Keep `userfaultfd` (`#282`), `process_madvise` (`#440`), `pkey_*` (`#288..#290`), and `MADV_COLLAPSE` (`25`) as `ENOSYS`/`EINVAL` (**P3**); exclude `MADV_GUARD_*` (6.13).

#### 40. `kernel/cow` (**P2**, Low Compat Risk)
- **Sources:** `mm.rs` (`fork` & `Copy-on-write` sections).
- **Status:** **Done (`d72bdef7`).** `Vma::clone` propagates `sealed`, `droppable`, `noreserve`, `wipeonfork`, and `dontdump` (automatically zeroing child `MAP_DROPPABLE` pages without CoW lending or commit accounting), and `Mm::fork` copies `child.mdwe = self.inherited_mdwe()` (clearing to `0` on both `fork` and `execve` when `PR_MDWE_NO_INHERIT` is set, matching probed `6.12.115`).

#### 41. `kernel/hostmem` (**P2**, Low Compat Risk)
- **Sources:** `mm.rs` (`Host backing` section & `mmap_gpu`).
- **Status:** **Done (`d72bdef7`, `6ee31f08`).** `MAP_DROPPABLE` VMAs allocate private anonymous `MAP_NORESERVE` host backing (`new_anonymous(..., false)`) across all 4.14–7.x hosts and discard resident pages explicitly via `discard_host` in `Mm::reclaim_droppable` (skipping `HostRegion::has_io_write_pins()`, keeping `recycled` pool classes uniform and avoiding asynchronous host drops from invalidating Tier 1 translations or `PageWatch`es). Existing `MAX_DISCARD = 2 MiB` and 16 KiB host alignment remain valid.

#### 42. `kernel/mmu` (**P3**, Low Compat Risk)
- **Sources:** `core/engine/src/c/{mmu.c, cpu.c, internal.h}`, `core/engine/tests/mmu.rs`, `mm.rs` (`Consistency and code`).
- **Assessment:** Keep `HWCAP2_POE` unadvertised (`features.c`) and `pkey_*` (`#288..#290`) as `-ENOSYS` (`!CONFIG_ARM64_POE`). `TCR_EL1.TBI0=1, TBID0=0` (`internal.h:164`) is unchanged in `v6.12`. **No changes required.**

#### 43. `kernel/oom` (**P0/P2**, Low–Medium Compat Risk)
- **Sources:** `oom.rs`, `mm.rs` (`resident_*`, `Mm::release`), `syscall/mem.rs` (`process_mrelease`).
- **Status:** **Done (`26c46ff5`, `6ee31f08`).** Added `Oom::reset_peak` (backed by `reset_peak_with`) for root `memory.peak` reset (`P0`), and implemented `Mm::reclaim_droppable` + `oom::reclaim_droppable`/`reclaim_over_limit` across app-wide `ROOT` pressure (after `reclaim_dbt_memory`), child `memory.max`, `memory.high`, and direct `out_of_memory` lowering (including `INIT`, `oom_score_adj == -1000`, and sealed VMAs while skipping `has_io_write_pins()`; LTP `mmap22` PASS). `oom_badness`, `task_will_free_mem`, and `process_mrelease` UAPI are unchanged in `v6.12`.

---

### 3.6 `core/engine` & `core/hal` (3 Modules)

1. **`engine`** (`core/engine/` except `mmu.c` and `dbt*`, **P3** — **Done `9c358a3b`**): `features.c:57-83` masks `AT_HWCAP`/`AT_HWCAP2` strictly via `IMPLEMENTED | INTEGER`, blocking all 6.2–6.12 `AT_HWCAP2` bits `20..63`, and `appine_id_register` (`features.c:126-207`) cleanly returns RAZ for newer `CRm=2..7` ID registers. Updated stale `"Linux 6.1"` comments (`features.c`, `internal.h`, `tests/interp.rs`, `.agents/maps/engine.md`) to `"Linux 6.12"`.
2. **`engine/dbt`** (`core/engine/src/c/dbt*.c`, `emit.h`, **P3** — **Done `9c358a3b`**): `TBI0=1, TBID0=0` (`dbt_routines.c:324`) is invariant in `v6.12`; updated stale comment to `Linux 6.12`.
3. **`hal`** (`core/hal/src/{lib.rs, net.rs}`, **P0/P2** — **Done `d2a4e202`, `390d1d60`**): Updated `memfd()` (`lib.rs`) to pass `libc::MFD_CLOEXEC | MFD_NOEXEC_SEAL` (`0x0008`) with `EINVAL`-only fallback to `libc::MFD_CLOEXEC` so Linux 6.12 / Android 16 hosts with `vm.memfd_noexec = 2` do not fail with `EACCES`, and added bounded `hal::net::get_ao_keys` (`net.rs`) for `TCP_AO_GET_KEYS` read-write sockopt queries. All other HAL wrappers (`cachestat`, `pagemap`, `copy_file`, `host_vdso`, `ClockWatch`, `Event`, `adjtimex_query`) already work across `4.14`–`7.x` hosts.

---

### 3.7 `hosts/`, `android/*`, `website`, and `knowledge-loop`

- **`hosts/cli` (`harness/cli`)**: `hosts/cli/src/main.rs` has zero `6.1` dependencies; test updates are tracked in §3.8.
- **`android/setup`, `android/native`, `android/build`, and 16 other `android/*` modules** (`android/service`, `android/reports`, `android/settings`, `android/documents`, `android/terminal`, `android/tabbar`, `android/keys`, `android/file-import`, `android/privacy`, `android/licenses`, `android/vt`, `android/vtcore`, `android/vtview`, `android/vtgestures`, `android/vtrender`, `android/tests`): **No code changes required** for the guest 6.1 → 6.12 upgrade (`Rootfs.kt`, `build.gradle.kts`, `open-url.c`, `Native.kt`, `androidTest/` have zero `6.1.0-appine` assumptions; Android 16 `vm.memfd_noexec = 2` is handled by `hal::memfd`).
- **`website`**: Static homepage/privacy policy; **zero impact** (**P3**).
- **`knowledge-loop` (`AGENTS.md`, `.agents/MODULES.md`, `.agents/maps/`)**: All Phase 0, Phase 1, Phase 2 (P1 + Gate ② + P2), and Phase 3 invalidated `.agents/maps/` files were refreshed in their respective commits, `.agents/MODULES.md:16` (`kernel/signal`) was updated to `Linux 6.12 ABI` (`f4ad3cf3`), and **Done (`aefa542d`, `3dbd72b8`):** fixed all `.agents/MODULES.md` inventory entries (`kernel/fileio` `cachestat`; `kernel/sysctl` `NetStatic`/`IpcSysctl`/`UtsSysctl`/`PidSysctl`/`SysctlKind`/`ns_root_owner`; `kernel/sysfs` `SYS_DEV_BLOCK_DIR`/`ROOT_BLOCK_DEV`/`ROOT_PART_START`/`SysDevBlock`; `kernel/fuse` Linux 6.12's `fs/fuse`).

---

### 3.8 `tests/`, `scripts/` & CI Migration (`harness` [**P0/P1**], `harness/cli` [**P0/P1/P2**], `harness/diff` [**P1**])

- **Module tier attribution:** `harness/cli` owns `hosts/cli/tests/rootfs_programs.rs` and `tests/guest/` (**P0** version-cutover tests, **P1** zombie `ESRCH`, **P2** comment updates); `harness` owns `.github/workflows/ci.yml` (the blocking Phase 1 `cargo test --workspace` gate, **P0**) plus `scripts/dev` and `scripts/ltp` (**P1**); `harness/diff` owns `scripts/difftest` and `tests/diff/*.sh` / `starnix-*` / `gvisor-*` (**P1**).

#### A. Direct Verification of `hosts/cli/tests/` and `tests/guest/` (`harness/cli`)
Direct inspection of `hosts/cli/tests/rootfs_programs.rs:238-259` confirms that `"core.sh.6.1"` comes from `core_pattern = 'core.%e.%s.%d'` on `kill -ABRT $$` (`%e = sh`, `%s = SIGABRT = 6`, `%d = dumpable = 1`) — **it is NOT a Linux 6.1 version string and was left untouched**.

Status of 6.1-pinned tests:

| File & Location | Test / Check | Prior 6.1 Expectation | 6.12 Migration Action & Status | Priority |
|---|---|---|---|---|
| `hosts/cli/tests/rootfs_programs.rs` | `uname_reports_the_abi_contract` | `"Linux 6.1.0-appine aarch64\n"` | **Done (`f4ad3cf3`):** Updated to `"Linux 6.12.0-appine aarch64\n"`. | **P0** |
| `tests/guest/crashlog.c` | `reported()` dmesg scan | `"CPU: %d PID: %d Comm: crashlog Not tainted 6.1.0-appine #1%n"` | **Done (`f4ad3cf3`):** Updated to `6.12.0-appine`. | **P0** |
| `tests/guest/linux61.c` → `tests/guest/linux612.c` & `rootfs_programs.rs` | `answers_of_linux_6_1_that_newer_kernels_changed` | 5 behaviors: (1) `timerfd` split `readv` `EINVAL`; (2) AIO `timerfd`/`signalfd` `EINVAL`; (3) `epoll_pwait` `EFAULT` before `EBADF`; (4) `FUSE_DEV_IOC_CLONE` unattached `EINVAL`; (5) `LOOP_SET_BLOCK_SIZE` `8192` `EINVAL` | **Done (`f4ad3cf3`):** Renamed to `linux612.c`: inverted (1)+(2) to success (`read_iter`), and **retained** all three empirical `6.12.115` behaviors — (3) `epoll_pwait` `EFAULT` before `EBADF`, (4) `FUSE_DEV_IOC_CLONE` unattached `EINVAL` (post-6.12 `EPERM`), and (5) `LOOP_SET_BLOCK_SIZE` `8192` `EINVAL` (64 KiB lift is Linux 6.15). | **P0** |
| `tests/guest/tiocsti.c` & `rootfs_programs.rs` | `tiocsti_needs_the_controlling_terminal_or_cap_sys_admin` | Unprivileged `TIOCSTI` on own ctty returns `0` | **Done (`f4ad3cf3`):** Updated for `dev.tty.legacy_tiocsti = 0` (`EIO` unprivileged, `0` with `CAP_SYS_ADMIN` or when sysctl set to `1`). | **P0** |
| `tests/guest/mm_mount_pseudo.c` & `tests/guest/stability.c` | `test_proc_pid_net_zombie_leader` & cross-pidns `pidfd_send_signal` | Zombie leader `mem`/`pagemap` return `0` (EOF); cross-pidns `pidfd_send_signal` | **Done (`f4ad3cf3`):** Updated `mm_mount_pseudo.c` for all 5 zombie `mm_access` `open()` `ESRCH` files (`mem`, `pagemap`, `environ`, `auxv`, `smaps_rollup`) + pre-opened EOF, and aligned `stability.c` with Linux `access_pidfd_pidns` `EINVAL` + cross-pidns `si_pid` translation. | **P1** |
| `rootfs_programs.rs`, `tests/guest/{crashlog,fs_io_regressions,fuse_mm_fixes,mm_mount_pseudo,mount_api,net_regressions,posix,stability}.c` | Version comments & `net_regressions.c` `EXDEV` | `"Linux 6.1"` comments; `EXDEV` route check | **Done (`9c358a3b`, `ef32d35f`):** Updated remaining editorial comments to `Linux 6.12` (preserving `EXDEV`, `"core.sh.6.1"`, `linux612.c`, and Table 1.4 guardrails), and aligned `fs_io_regressions.c` + `mount_proc_sys.c` loop rundown checks. | **P2** *(Done)* |

#### B. Version-Guarded Differential Tests (`tests/diff/*.sh`, `gvisor.filters`) & `uname`-Gated Upstream Suites
1. **New CI-portable Linux 6.12 differential suites landed across Phase 1 & Phase 2 (11 suites total):**
   - Phase 1 / Phase 2 P1 (7 suites): `tests/diff/vfs-612.sh` (`9123f950`), `tests/diff/mount-612.sh` (`fa4ebff0`), `tests/diff/unix-pidfd-syslog.sh` (`cbae4705`), `tests/diff/pidfd-612.sh` (`b184f51c`), `tests/diff/futex2-612.sh` (`894f6e83`), `tests/diff/mm-612.sh` (`d72bdef7`), and `tests/diff/memfd-noexec-612.sh` (`c3903020`), plus 9 portable `FUSE_INIT` 7.41/`flags2` handshakes in `tests/diff/fuse.sh` (`6dfc05ec`).
   - Phase 2 P2 (4 new suites): `tests/diff/p2-net-612.sh` (`390d1d60`), `tests/diff/p2-ns-poll-612.sh` (`12dc46be`), `tests/diff/p2-proc-mm-612.sh` (`3dbd72b8`), and `tests/diff/p2-fs-612.sh` (`ef32d35f`). Strict 6.12-vs-6.13+ rejections (e.g., `map_shadow_stack`, `tmpfs` quota, `bpf_attr` 148/152B tail, `STATMOUNT_*` 6.13+ bits, `mnt_id_req.spare != 0`, `NS_GET_ID`, `PIDFD_GET_INFO`, `FUTEX2_NUMA` / non-U32 sizes, short `SO_PEERPIDFD` optlen, exact FUSE minor `41` / zero `flags2` offer, `TAINT_FWCTL` bit 19, `overlay` `override_creds` `EINVAL`, `verity=on` `EOPNOTSUPP`) stay in Rust unit tests so differential scripts remain portable across both `6.12.115` and `~7.0` CI kernels.
2. **Upstream `uname`-gated & converged differential suites unskipped in Phase 1 & Phase 2:**
   - Phase 1: `openat2.sh` & `gvisor-fs.sh` (`Openat2Test.DirectoryWithCreate`, `9123f950`); `compat5.sh` (`tmpfs O_DIRECT`, `9123f950`); `cgroup.sh`, `cgroup-limits.sh`, `cgroup-tree.sh`, `bpf-devices.sh` (`memory.peak` `0644`/reset, 152B `bpf_attr`, `pids.peak`, `pids.events.local`, `cgroup.stat` 4-controller `nr_subsys_*`, `26c46ff5` / `88ce4487`); `netdev.sh` (live rename + loopback rename, `cbae4705`); `starnix-signal.sh` (288 `SysAdmin_NoSyslog` cases, `cbae4705`); `compat.sh` (`pidfd` post-reap `POLLHUP`, `b184f51c`); `pty.sh` (`legacy_tiocsti=0` `EIO`, `f4ad3cf3`); `aio.sh` & `vectored-io.sh` (`timerfd`/`signalfd` `read_iter`, `f4ad3cf3`); `compat4.sh` (zombie `mm_access` `ESRCH`, `f4ad3cf3`); `mount.sh` (`mount08` `ENOENT`, `f4ad3cf3`); `vdso.sh` (`DT_GNU_HASH` parsing, `f4ad3cf3`); `starnix-process.sh` (`SetresuidAndSetresgidNoopPreservesFsIds`, zombie `ESRCH`, `pidfd` cases, `f4ad3cf3`); `gvisor-process.sh` (`PidfdTest.PidfdThread*`, with exact-reason `GTEST_OPTIONAL_TESTS` in `tests/diff/gtest/run.sh` for 6.15+/`SCHED_FLAG_UTIL_CLAMP` portability, `f4ad3cf3`).
   - Phase 2: `kmsg.sh` (`1024` B record limit, `3dbd72b8`), `ioprio-klog.sh` (`IOPRIO_PRIO_HINT`, `3dbd72b8`), `starnix-proc.sh` (updated `!CONFIG_IO_URING` comment, `3dbd72b8`), `loop.sh` (single-opener `Lo_rundown`, `ef32d35f`), `fuse-tools.sh` (exact `IN_CREATE`-before-`IN_OPEN` order without sorting, `ef32d35f`), plus Gate ② fixes for `gvisor-sys-admin`, `gvisor-devices`, and `gvisor-fs` (`0483e1a0`, `c8a9ac64`).
   - Post-CI gVisor expansion: enabled **164** additional passing gVisor cases across `gvisor-fs`, `gvisor-net`, `gvisor-devices`, `gvisor-sys-admin`, and `gvisor-syscalls` (`9c1d5dd7` +35, `44857822` +5, `cf6c168e` +124), all verified locally on both Tier 1 and Tier 0 against arm64 Linux `6.12.115`.
3. **Local and hosted verification**
   - All 29 new and affected suites passed on the Appine side on `lima-linux612` at `3caca004`, and the post-CI gVisor expansions passed Tier 1 and Tier 0 locally through `cf6c168e`. The hosted core shards confirmed all five host-dependent cases in §3.8 C and the four repaired Linux 6.12 scripts at `66ed0f15` (pre-rebase `3bc8bfa3`, logs in §5); hosted re-verification after `9c1d5dd7`..`cf6c168e` remains pending.
4. **Differential cases remaining `6.12` (do NOT change to match CI `~7.0`):**
   - `fuse.sh` (`FUSE_DEV_IOC_CLONE` unattached `EINVAL` on 6.12 vs post-6.12 `EPERM`; points to `linux612.c`), `loop.sh` (`LOOP_SET_BLOCK_SIZE` `8192` `EINVAL` on 6.12 vs Linux 6.15+ `0`; points to `linux612.c`), `starnix-fs.sh:32` (`FsCasefold/*/tmpfs` — 6.13), `compat6.sh` (`epoll_wait` order — 6.13+; points to `linux612.c`), `net-fixes.sh:100-101` (`EXDEV` — 6.13), `compat.sh:1569` (`SECBIT_EXEC_*` — 6.14), `bpf-devices.sh` (SHA-1 tag / 152 B `bpf_attr` — 6.14+), `starnix-mm.sh:25-26` (`Mremap` ≥ 6.17), `gvisor-net.sh:33` (`VethAddRefusedPeerNetnsLeavesNothing` ≥ 7.0), `mlock-future.sh:152-155` (`MREMAP_FIXED` 6.17+).

#### C. The `6.8` Dev-VM vs. `6.12` Appine vs. `~7.0` CI Inversion (`scripts/difftest` & `scripts/ltp`)
Upgrading Appine to `6.12` puts Appine **ahead of the `6.8` dev VM** (`Dev VM 6.8 < Appine 6.12 < CI ~7.0`), causing local `scripts/difftest` runs on `6.8` VMs to fail on `6.9`–`6.12` features (`aio.sh`, `vectored-io.sh`, `mount.sh` `mount08`, `starnix-signal.sh` `syslog`, `gvisor-process.sh` `PidfdThread`, `starnix-process.sh` `PIDFD_SIGNAL_THREAD`, `compat.sh` `POLLHUP`, `cgroup.sh` `memory.peak`/`pids.peak`, `starnix-fs.sh` `RWF_NOAPPEND`, plus the 7 new `*-612.sh` suites). **Resolution (`P1`, done):** Keep the default `6.8` Colima VM (`colima` context) untouched for `6.1` branches, and run `6.12` branch tests/difftests against a dedicated Debian 13 `trixie` (`6.12.115+deb13.1-arm64`, `debian-13-generic-arm64`) rootful-Docker Lima instance via `DOCKER_CONTEXT=lima-linux612 scripts/dev ...` and `DOCKER_CONTEXT=lima-linux612 scripts/difftest ...` (giving an exact `6.12` native reference kernel without `6.13+` drift).
- **`lima-linux612` host/Docker caveats (affect 5 difftest suites locally, not Appine bugs):**
  - **`compat3` & `compat6` (2 diffs each):** Debian 13 `6.12.115` enables `CONFIG_ARM64_VA_BITS=52` (so addresses `1 << 48` in `compat3` and `1 << 50` in `compat6` pass native `access_ok` instead of returning `EFAULT` as on 48-bit VA Appine/Colima/CI) and disables `CONFIG_UCLAMP_TASK` (`!CONFIG_UCLAMP_TASK`, so native `sched_setattr` utilization clamps return `EOPNOTSUPP`).
  - **`cgroup`, `cgroup-limits`, `cgroup-tree` (3 suites):** Rootful Docker on Debian 13 `lima-linux612` mounts `/sys/fs/cgroup` without `nsdelegate,memory_recursiveprot`, causing native `cgroup-limits` itself to abort (`AssertionError: namespace root allowed a memory.peak reset`) and root writes to return `EINVAL` instead of `EPERM`. All five suites passed on `ubuntu-24.04-arm` at `66ed0f15`.
- **`scripts/ltp:117-146` (`P1`, Gate ② baseline done at `6db5a362`):** Full LTP `20260930` syscalls run at `uname -r = 6.12.0-appine` completed (`1128 PASS / 348 CONF / 74 FAIL / 0 TIMEOUT / 0 BUG / 2 SKIP`); newly unlocked `6.2`–`6.12` PASS/FAIL/CONF triage is recorded in §5.

---

### 3.9 Guest Rootfs & Userspace Compatibility (`uname -r` = `6.12.x`)

| Guest Distro / Runtime | Relevant `6.2`–`6.12` Probes & Behavior | Verdict at `6.12.0-appine` |
|---|---|---|
| **Alpine 3.24.3** (`musl 1.2.5+`, `openrc 0.63.2`, `bubblewrap 0.12.0`, `procps-ng 4.0.6`, `bash 5.3.9`, `doas 6.8.2`) | `musl` probes syscalls directly via `ENOSYS` fallback (uses `RWF_NOAPPEND` from 6.9, already supported). `openrc`, `bubblewrap`, `procps-ng`, `bash`, `doas` have no `6.12`-exclusive dependencies. | **Safe**. |
| **Debian 13 `trixie` (`glibc 2.41+`)** & **Ubuntu 24.04 (`glibc 2.39`)** | `_dl_discover_osversion()` validates `uname()` + vDSO `PT_NOTE` (`0x0006_0c00`, `f4ad3cf3`). `glibc 2.41+` probes `__kernel_getrandom` in vDSO (and `MAP_DROPPABLE`); with `hide_others`, falls back cleanly to `SYS_getrandom`. | **Safe** (`vdso.rs` `0x0006_0c00` + `DT_GNU_HASH` landed). |
| **Ubuntu 26.04 (`glibc 2.43`, Rust coreutils)** | Same vDSO `getrandom` fallback; uses `TCGETS2`; probes `fchmodat2` (`#452`, `9123f950`) and `mseal` (`#462`, `d72bdef7`). | **Safe** (`#452` & `#462` landed). |
| **Go 1.24+** (`tests/survey/glibc/debian-delve.sh`) | Probes `__kernel_getrandom` in vDSO; falls back cleanly to `SYS_getrandom` when hidden. | **Safe**. |
| **Rust `std`** (`tests/survey/glibc/debian-rust.sh`) | Probes `statx`, `getrandom`, `close_range`, `pidfd_open`; handles `ENOSYS` cleanly. | **Safe**. |
| **Python 3.13+** (`tests/survey/glibc/debian-py.sh`) | Exposes `os.close_range`, `os.pidfd_open`, `fcntl.F_DUPFD_QUERY` (`1027`, `9123f950`). | **Safe** (`F_DUPFD_QUERY` landed). |
| **Chromium / V8** (`tests/survey/glibc/debian-chromium.sh`) | Probes `mseal` (`#462`, `d72bdef7`) in PartitionAlloc/V8 CFI and `PR_SET_MDWE` (`65`, `d72bdef7`). | **Safe** (`mseal` & `PR_SET_MDWE` landed). |
| **`systemd` 255–257+** | Uses `statmount`/`listmount` (`457`/`458`), `PIDFD_THREAD`, `PIDFD_SIGNAL_THREAD`, `F_DUPFD_QUERY`, `F_CREATED_QUERY`, `SO_PEERPIDFD`/`SO_PASSPIDFD`, `fchmodat2`, `PR_SET_MDWE`, `cgroup.kill`, `memory.peak` write. | **Safe** (all Phase 1 interfaces landed). |
| **Container Runtimes** (`dockerd`, `runc`, `crun`, `podman`) | `libseccomp >= 2.6.0` covers `#451..#462`; `runc`/`crun` use `memfd_create`, `statmount`/`mount_setattr`, `openat2`, `PIDFD_*`, `cgroup` `memory.peak`/`pids.events.local`. | **Safe** (`vm.memfd_noexec` sysctl landed in `c3903020`, defaulting to `0`). |

---

## 4. Interface-by-Interface Delta Reference Tables

### 4.1 Syscalls (`aarch64` / `asm-generic/unistd.h`)

| Syscall (Nr) | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change & Status | Priority |
|---|---|---|---|---|---|---|
| `rseq` (`293`) | 4.18 / 6.3 (`node_id`, `mm_cid`) | `syscall/mod.rs`, `stub.rs` (`Stub::Syscall(293)`) | `v6.12` `include/uapi/linux/rseq.h` | `kernel/process`, `kernel/exec` | Keep `-ENOSYS`; glibc/run-times fall back cleanly. | **P3** |
| `pkey_mprotect`/`alloc`/`free` (`288..290`) | 4.9 / 6.12 (`arm64` POE) | `syscall/mod.rs`, `features.c:70` | `v6.12` `arch/arm64/mm/pkey.c` | `kernel/mmu`, `kernel/mm` | Keep `-ENOSYS` while `HWCAP2_POE` is unadvertised. | **P3** |
| `io_uring_{setup,enter,register}` (`425..427`) | 5.1 (6.6–6.12 ops) | `syscall/mod.rs` | `v6.12` `include/uapi/linux/io_uring.h` | `kernel/process` | Keep `-ENOSYS` (`!CONFIG_IO_URING`). | **P3** |
| `fsopen`/`fsconfig`/`fsmount`/`fspick` (`430..433`) | 5.2 (used by 6.12 `mount`/`overlay`) | `syscall/mod.rs`, `syscall/mount/context.rs` | `v6.12` `fs/fsopen.c`, `man2/fsopen.2` | `kernel/mount` | **Done (`fa4ebff0`):** `FileKind::FsContext` wrapping existing FS mounts. | **P1** *(Done)* |
| `process_madvise` (`440`) | 5.10 | `syscall/mod.rs` | `v6.12` `mm/madvise.c` | `kernel/mm` | Keep `-ENOSYS`. | **P3** |
| `cachestat` (`451`) | 6.5 | `syscall/mod.rs`, `syscall/fs.rs` (`cachestat`) | `v6.12` `mm/filemap.c`, `man2/cachestat.2` | `kernel/fileio` | **Done (`9123f950`):** Empirical `6.12.115`: returns `0` (`[0; 5]`, not `ESPIPE`) on pipes/FIFOs/sockets/non-pagecache fds, checks `EBADF -> EFAULT -> EINVAL`, wraps `(off + len - 1) >> 12`. | **P1** *(Done)* |
| `fchmodat2` (`452`) | 6.6 | `syscall/mod.rs`, `syscall/fs.rs` | `v6.12` `fs/open.c`, `man2/fchmodat.2` | `kernel/vfs`, `kernel/process` | **Done (`9123f950`):** Dispatched `452`; validates `AT_SYMLINK_NOFOLLOW \| AT_EMPTY_PATH`, `EROFS` before `S_IFLNK => EOPNOTSUPP`. | **P0** *(Done)* |
| `map_shadow_stack` (`453`) | 6.6 (x86) / **6.13** (arm64) | `syscall/mod.rs` | `v6.12` `scripts/syscall.tbl` | `kernel/process` | **Done (`9123f950`):** Explicit `453 => Err(Errno::ENOSYS)` (no stub noise; arm64 GCS is 6.13). | **P1** *(Done)* |
| `futex_wake` (`454`), `futex_wait` (`455`), `futex_requeue` (`456`) | 6.7 | `syscall/mod.rs`, `futex.rs`, `syscall/misc.rs` | `v6.12` `kernel/futex/syscalls.c`, `uapi/linux/futex.h` | `kernel/futex`, `kernel/process` | **Done (`894f6e83`):** Shared `Futexes` + aligned `futex_waitv`; real `6.12.115` supports `FUTEX2_SIZE_U32` only (`U8`/`U16`/`U64` and `FUTEX2_NUMA = 0x04` return `EINVAL`). | **P1** *(Done)* |
| `statmount` (`457`), `listmount` (`458`) | 6.8–6.11 | `syscall/mod.rs`, `syscall/mount/query.rs` | `v6.12` `include/uapi/linux/mount.h`, `man2/statmount.2` | `kernel/mount`, `kernel/process` | **Done (`fa4ebff0`):** `v6.12` `mnt_id_req` (`VER0`/`VER1`, `spare == 0`) + `STATMOUNT_*` `0x01..0x80` ONLY. | **P1** *(Done)* |
| `lsm_get_self_attr` (`459`), `lsm_set_self_attr` (`460`), `lsm_list_modules` (`461`) | 6.8 | `syscall/mod.rs`, `syscall/cred.rs` | `v6.12` `include/uapi/linux/lsm.h`, `security/lsm_syscalls.c` | `kernel/cred`, `kernel/process` | **Done (`e40b0937`):** Return `[LSM_ID_CAPABILITY = 100]` on list; exact `v6.12` validation/size writeback + `EOPNOTSUPP` on get/set. | **P2** *(Done)* |
| `mseal` (`462`) | 6.10 | `syscall/mod.rs`, `mm.rs` (`Vma::sealed`) | `v6.12` `mm/mseal.c`, `man2/mseal.2` | `kernel/mm`, `kernel/process` | **Done (`d72bdef7`):** `Vma::sealed`, `can_modify` (`EPERM`), `smaps` `"sl"`. | **P1** *(Done)* |
| `*xattrat` (`463..466`), `uretprobe` (`335` x86) | **6.13** / **6.11 (x86)** | `syscall/mod.rs` | `v6.12` `include/uapi/asm-generic/unistd.h` | `kernel/xattr`, `kernel/process` | **Excluded** from `v6.12` contract; remain `-ENOSYS`. | **P3** |

### 4.2 `ioctl` Interfaces

| Ioctl / Magic | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change & Status | Priority |
|---|---|---|---|---|---|---|
| `TIOCSTI` (`0x5412`) | 6.2 (`legacy_tiocsti`) | `syscall/tty.rs`, `kernel.rs` | `v6.12` `drivers/tty/tty_io.c`, `man2/TIOCSTI.2const` | `kernel/tty`, `kernel/sysctl` | **Done (`f4ad3cf3`):** Returns `EIO` without `CAP_SYS_ADMIN` when `dev.tty.legacy_tiocsti == 0`. | **P0** *(Done)* |
| `PIDFD_GET_*_NAMESPACE` (`_IO(0xFF, 1..=10)`) | 6.11 | `syscall/fs.rs`, `syscall/ns.rs` | `v6.12` `include/uapi/linux/pidfd.h` | `kernel/ns`, `kernel/files`, `kernel/process` | **Done (`b184f51c`):** Returns `O_RDONLY \| O_CLOEXEC` `nsfs` fd after `may_ptrace` check (`PIDFD_GET_INFO => ENOTTY`). | **P1** *(Done)* |
| `NS_GET_MNTNS_ID` (`_IOR(0xb7, 5, __u64)`) | 6.11 | `syscall/ns.rs` | `v6.12` `include/uapi/linux/nsfs.h` | `kernel/ns` | **Done (`fa4ebff0`):** Returns 64-bit `MntNs::unique_ns_id` (`EINVAL` if not mnt nsfd; `NS_GET_ID => ENOTTY`). | **P1** *(Done)* |
| `NS_GET_{PID,TGID}_{FROM,IN}_PIDNS` (`0xb7, 6..9`) | 6.12 | `syscall/ns.rs` | `v6.12` `include/uapi/linux/nsfs.h` | `kernel/ns` | **Done (`12dc46be`):** Value-passed `pid_t` translation between caller & target `PidNs` (worker TIDs, unreaped leaders, `ESRCH` on `<= 0`/missing/invisible). | **P2** *(Done)* |
| `NS_MNT_GET_{INFO,NEXT,PREV}` (`0xb7, 10..12`) | 6.12 | `syscall/ns.rs`, `vfs/mod.rs` | `v6.12` `include/uapi/linux/nsfs.h` | `kernel/ns`, `kernel/mount` | **Done (`12dc46be`):** Extensible 16-byte `struct mnt_ns_info` (`MNT_NS_INFO_SIZE_VER0`), upfront `may_see_all_namespaces` `EPERM`, `Vfs::adjacent_ns` skipping anonymous namespaces. | **P2** *(Done)* |
| `PROCMAP_QUERY` (`_IOWR('f', 17, struct procmap_query)`) | 6.11 | `syscall/fs.rs`, `pseudo.rs` (`Entry::Maps`) | `v6.12` `include/uapi/linux/fs.h`, `fs/proc/task_mmu.c` | `kernel/mm`, `kernel/procfs`, `kernel/files` | **Done (`d72bdef7`, `3dbd72b8`):** Binary VMA query on `/proc/<pid>/maps` with GNU build-id inspection (`ENOENT` if no match) and `[anon:...]`/`[anon_shmem:...]` names. | **P1** *(Done)* |
| `PAGEMAP_SCAN` (`_IOWR('f', 16, struct pm_scan_arg)`) | 6.7 | `syscall/fs.rs`, `pseudo.rs` (`Entry::Pagemap`), `mm.rs` | `v6.12` `include/uapi/linux/fs.h`, `man2/ioctl_pagemap_scan.2` | `kernel/mm`, `kernel/procfs` | **Done (`3dbd72b8`):** Borrow-free open-time weak `Mm` scan, 128-region batch copyout, `PM_SCAN_CHECK_WPASYNC => EPERM` on mapped VMAs, `PAGE_IS_WRITTEN`, `walk_end` writeback. | **P2** *(Done)* |
| `EPIOCSPARAMS` (`0x40088a01`), `EPIOCGPARAMS` (`0x80088a02`) | 6.9 | `syscall/fs.rs`, `syscall/poll.rs` | `v6.12` `include/uapi/linux/eventpoll.h`, `man2/ioctl_eventpoll.2` | `kernel/poll`, `kernel/files` | **Done (`12dc46be`):** Shared `EpollParams`, borrow-free ioctl dispatch, `__pad == 0` / range `EINVAL` before `CAP_NET_ADMIN` `EPERM` for `busy_poll_budget > 64`. | **P2** *(Done)* |
| `FUSE_DEV_IOC_CLONE` (`0x8004e500`) | **Post-6.12** (`EPERM`) | `syscall/fuse.rs` | `v6.12` `fs/fuse/dev.c` | `kernel/fuse` | **Already matches `v6.12` (`f4ad3cf3`):** Real `6.12.115` returns `EINVAL` on unattached `/dev/fuse` (post-6.12 `EPERM` moved to Table 1.4; kept `EINVAL` and retained in `tests/guest/linux612.c`). | **P3** *(Keep)* |
| `FUSE_DEV_IOC_BACKING_{OPEN,CLOSE}` (`_IOW(229, 1..2, ...)`) | 6.9 (`7.40`) | `syscall/fuse.rs` | `v6.12` `include/uapi/linux/fuse.h` | `kernel/fuse` | **Deferred (`ef32d35f`):** `FUSE_PASSTHROUGH` bit 37 remains unoffered (`0`); ioctls stay `ENOTTY`. | **P2** *(Deferred)* |
| `LOOP_SET_BLOCK_SIZE` (`0x4C09`) | **6.15** (`> 4096`) | `syscall/loopdev.rs` (`valid_block_size`) | `v6.12` `drivers/block/loop.c`, `include/linux/blkdev.h` | `kernel/loop` | **Already matches `v6.12` (`f4ad3cf3`):** Real `6.12.115` rejects `8192..=65536` with `EINVAL` (64 KiB lift `47dd67532303` is Linux 6.15, Table 1.4; kept `512..=4096` and retained in `tests/guest/linux612.c`). | **P3** *(Keep)* |
| `LOOP_CLR_FD` (`0x4C01`) | 6.2–6.12 | `syscall/loopdev.rs` | `v6.12` `drivers/block/loop.c` | `kernel/loop` | **Done (`ef32d35f`):** Single-opener `Lo_rundown` deferred unbind until `LoopOpen::drop` (`ENXIO`/`EBUSY`/`EIO` + retained size/`diskseq` while held). | **P2** *(Done)* |

### 4.3 `fcntl`, `prctl`, `mmap`, `statx`, `socket`, `futex2` & `bpf` UAPI Constants / Structs

| Interface / Constant | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change & Status | Priority |
|---|---|---|---|---|---|---|
| `F_DUPFD_QUERY` (`1027`) | 6.10 | `syscall/fs.rs` | `v6.12` `include/uapi/linux/fcntl.h` | `kernel/files` | **Done (`9123f950`):** Compares `Rc::ptr_eq` (32-bit fd arg); allowed on `O_PATH`. | **P0** *(Done)* |
| `F_CREATED_QUERY` (`1028`) | 6.12 | `fd.rs`, `syscall/fs.rs` | `v6.12` `include/uapi/linux/fcntl.h` | `kernel/files` | **Done (`9123f950`):** Tracks `OpenFile::created`; allowed on `O_PATH` (`0`), `1` only on newly created named `O_CREAT`, `0` on `O_TMPFILE`/`memfd`/reopen/existing. | **P0** *(Done)* |
| `AT_HANDLE_MNT_ID_UNIQUE` (`0x001`) | 6.12 | `syscall/fs.rs` (`name_to_handle_at`) | `v6.12` `include/uapi/linux/fcntl.h` | `kernel/files` | **Done (`fa4ebff0`):** Writes 64-bit `Mount::unique_id` into `*mount_id`. | **P1** *(Done)* |
| `MOVE_MOUNT_BENEATH` (`0x200`) | 6.5 | `syscall/mount.rs` (`move_flags`, `move_tree`) | `v6.12` `include/uapi/linux/mount.h`, `man2/move_mount.2` | `kernel/mount` | **Done (`fa4ebff0`):** Beneath-stack attachment + peer propagation & cycle checks. | **P1** *(Done)* |
| `STATX_MNT_ID_UNIQUE` (`0x4000`), `SUBVOL` (`0x8000`), `WRITE_ATOMIC` (`0x10000`) | 6.8 / 6.10 / 6.11 | `syscall/fs.rs`, `syscall/fast.rs` | `v6.12` `include/uapi/linux/stat.h`, `man2/statx.2` | `kernel/vfs` | **Done (`fa4ebff0`):** Populates 64-bit `stx_mnt_id` (clearing `STATX_MNT_ID`); keeps `SUBVOL`/`WRITE_ATOMIC` clear. | **P1** *(Done)* |
| `PR_SET_MDWE` (`65`), `PR_GET_MDWE` (`66`) | 6.3 / 6.6 | `syscall/misc.rs`, `syscall/proc.rs`, `mm.rs` | `v6.12` `include/uapi/linux/prctl.h`, `man2/prctl.2` | `kernel/process`, `kernel/mm`, `kernel/exec`, `kernel/cow` | **Done (`d72bdef7`):** Enforces W^X refusal (`EACCES`), sticky (`EPERM`), `NO_INHERIT` clear on both `fork` and `execve` (matching `6.12.115`). | **P1** *(Done)* |
| `PR_GET_AUXV` (`0x41555856`), `PR_{SET,GET}_MEMORY_MERGE` (`67`/`68`), `PR_SET_VMA_ANON_NAME` | 5.17 / 6.4 | `syscall/misc.rs`, `mm.rs`, `pseudo.rs` | `v6.12` `include/uapi/linux/prctl.h`, `man2/prctl.2` | `kernel/process`, `kernel/mm` | **Done (`d72bdef7`, `3dbd72b8`):** `PR_GET_AUXV`, shadow-stack `74..=76 => EINVAL`, `PR_{SET,GET}_MEMORY_MERGE` (`mg` in `smaps`), and `PR_SET_VMA_ANON_NAME` (`[anon:...]`/`[anon_shmem:...]`). | **P1/P2/P3** *(Done)* |
| `MAP_DROPPABLE` (`0x08`) | 6.11 | `syscall/mem.rs`, `mm.rs`, `oom.rs` | `v6.12` `include/uapi/linux/mman.h` | `kernel/mm`, `kernel/cow`, `kernel/hostmem`, `kernel/oom` | **Done (`d72bdef7`, `6ee31f08`):** Anon-only, no `MAP_LOCKED`, `noreserve`+`wipeonfork`+`dontdump`, `smaps` `"dp"`, plus `Mm::reclaim_droppable` OOM/cgroup reclaim via `discard_host` (LTP `mmap22` PASS). | **P1/P2** *(Done)* |
| `MEMBARRIER_CMD_GET_REGISTRATIONS` (`1 << 9`) | 6.3 | `syscall/misc.rs` (`SUPPORTED`) | `v6.12` `include/uapi/linux/membarrier.h` | `kernel/mm` | **Done (`3dbd72b8`):** Advertised in `QUERY`, returns `cx.mm().membarrier` (`flags != 0 => EINVAL`). | **P2** *(Done)* |
| `SO_PASSPIDFD` (`76`), `SO_PEERPIDFD` (`77`), `SCM_PIDFD` | 6.5 | `unix.rs`, `syscall/unix.rs`, `net.rs`, `syscall/net.rs` | `v6.12` `include/uapi/asm-generic/socket.h`, `man7/unix.7` | `kernel/unix`, `kernel/net` | **Done (`cbae4705`):** Peer `pidfd` on `AF_UNIX`, `SCM_PIDFD` delivery, non-silent `SockOpts::set`. | **P1** *(Done)* |
| `MSG_SOCK_DEVMEM` (`0x2000000`), `SO_DEVMEM_DONTNEED` (`80`), `TCP_AO_*` (`38..42`) | 6.5–6.12 | `syscall/net.rs`, `core/hal/src/net.rs` | `v6.12` `uapi/linux/{socket,tcp}.h`, `networking/devmem.html` | `kernel/net`, `hal` | **Done (`390d1d60`):** Reject `MSG_SOCK_DEVMEM` (`EOPNOTSUPP`) and `SO_DEVMEM_DONTNEED` (`ENOPROTOOPT`); lift `TCP_AO_*` sockopt cap to 512 B + `hal::net::get_ao_keys`; append `TCPPLBRehash`/`TCPAO*` to `NETSTAT_TCP`. | **P2/P3** *(Done)* |
| `PIDFD_THREAD` (`O_EXCL`), `PIDFD_SIGNAL_*` (`1`/`2`/`4`) | 6.9 | `fd.rs`, `syscall/proc.rs`, `syscall/sig.rs` | `v6.12` `include/uapi/linux/pidfd.h` | `kernel/process`, `kernel/signal`, `kernel/files` | **Done (`b184f51c`):** Thread-scoped pidfds (`CLONE_PIDFD\|CLONE_THREAD` + `PIDFD_THREAD`) and signal scope flags. | **P1** *(Done)* |
| `union bpf_attr` (`ATTR_SIZE` `144→152`) | 6.4 (`log_true_size`), 6.9 (`prog_token_fd`) | `syscall/bpf.rs` | `v6.12` `include/uapi/linux/bpf.h` | `kernel/cgroup` | **Done (`26c46ff5`):** `ATTR_SIZE = 152`, `log_true_size`, `BPF_LOG_FIXED`, `BPF_F_TOKEN_FD`/`BPF_TOKEN_CREATE`; keeps `INFO_SIZE = 232` and `bpf::sha1`. | **P0** *(Done)* |
| `FUSE_KERNEL_MINOR_VERSION` (`37 → 41`), `FUSE_HAS_EXPIRE_ONLY`, `FUSE_STATX` | 6.2–6.12 | `vfs/fuse.rs`, `syscall/fuse.rs` | `v6.12` `include/uapi/linux/fuse.h` | `kernel/fuse` | **Done (`6dfc05ec`, `730d8a89`, `ef32d35f`):** Bumped to `41` (`FUSE_INIT_EXT`/`flags2`), offered `FUSE_HAS_EXPIRE_ONLY` (`1 << 35`), implemented opcode `52` `FUSE_STATX` (`minor >= 39`, `ENOSYS` fallback); deferred `FUSE_PASSTHROUGH` (bit 37 = `0`). | **P1/P2** *(Done)* |
| `IOPRIO_PRIO_HINT` (bits `3..12`), `SCHED_EXT` (`7`) | 6.5 / 6.12 | `syscall/sched.rs` | `v6.12` `uapi/linux/{ioprio,sched}.h` | `kernel/process` | **Done (`3dbd72b8`):** Accept 10-bit `IOPRIO_PRIO_HINT` (stripped before host `set_thread_ioprio`); recognize `SCHED_EXT = 7` (`sched_priority_range => 0`, `set_policy`/`sched_setattr => EINVAL`). | **P2** *(Done)* |

### 4.4 `/proc`, `/sys`, cgroup v2 & `sysctl` Interfaces

| Path / File | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change & Status | Priority |
|---|---|---|---|---|---|---|
| `/proc/version`, `/proc/sys/kernel/osrelease` | 6.12 | `pseudo.rs` | `v6.12` `UTS_RELEASE` | `kernel/procfs`, `kernel/sysctl` | **Done (`f4ad3cf3`):** Updated to `6.12.0-appine`. | **P0** *(Done)* |
| `/proc/sys/dev/tty/legacy_tiocsti` | 6.2 | `pseudo.rs`, `kernel.rs`, `syscall/tty.rs` | `v6.12` `drivers/tty/tty_io.c` | `kernel/sysctl`, `kernel/tty` | **Done (`f4ad3cf3`):** Added mode `0644` `proc_dobool` sysctl defaulting to `0`. | **P0** *(Done)* |
| `/proc/sys/vm/memfd_noexec` | 6.3 | `pseudo.rs`, `pidns.rs`, `machine.rs`, `syscall/fs.rs` | `v6.12` `mm/memfd.c`, `kernel/pid_sysctl.h`, `admin-guide/sysctl/vm.html` | `kernel/sysctl`, `kernel/files`, `kernel/ns` | **Done (`c3903020`, `730d8a89`):** PID-ns sysctl (`0`/`1`/`2`, default `0`, ancestor max & parent floor) wired into `memfd_create` + `tests/diff/memfd-noexec-612.sh`. | **P1** *(Done)* |
| `/proc/sys/kernel/io_uring_{disabled,group}` | 6.6 | `pseudo.rs`, `starnix-proc.sh` | `v6.12` `admin-guide/sysctl/kernel.html` | `kernel/sysctl` | **Resolved (`3dbd72b8`):** Kept omitted to match Linux 6.12 `!CONFIG_IO_URING` (`ENOSYS`). | **P2** *(Omit)* |
| `/proc/sys/{fs/mqueue,kernel/{msg,sem,shm}}*` | 6.9 | `pseudo.rs`, `syscall/fs.rs` | `v6.12` `ipc/{ipc,mq}_sysctl.c` | `kernel/sysctl`, `kernel/ipc` | **Done (`3dbd72b8`):** Mapped-root ownership (`SysctlKind` + `ns_root_owner`) matching probed `6.12.115` `ipc_permissions`/`mq_permissions`. | **P2** *(Done)* |
| `/proc/cpuinfo` (`HWCAP2_NAMES`) | 6.2–6.12 | `pseudo.rs` | `v6.12` `arch/arm64/kernel/cpuinfo.c` | `kernel/procfs` | **Done (`c3903020`):** Extended `HWCAP2_NAMES` from 20 to all 64 Linux `v6.12` arm64 entries (`dcpodp`..`poe`, bits `0..63`, excluding `AT_HWCAP3`/`4`). | **P1** *(Done)* |
| `/proc/meminfo` & `/proc/<pid>/smaps{,_rollup}` | 6.6–6.12 | `pseudo.rs` | `v6.12` `fs/proc/{meminfo,task_mmu}.c` | `kernel/procfs`, `kernel/mm` | **Done (`d72bdef7`, `3dbd72b8`):** `sl`/`dp`/`mg` `VmFlags`, `Zswap`/`Zswapped`/`SecPageTables` in `meminfo`, `KSM: 0 kB` in `smaps`/`smaps_rollup`. | **P2** *(Done)* |
| `/proc/sys/net/*` (`V6`, `SYSCTLS`) | 6.2–6.12 | `netconf.rs` | `v6.12` `net/{ipv4/sysctl_net_ipv4,ipv6/addrconf}.c` | `kernel/netns`, `kernel/sysctl` | **Done (`390d1d60`):** +4 IPv6 conf entries (58→62), +14 IPv4 per-netns sysctls (145→159), per-slot min/max incl. `tcp_rmem >= 4096`. | **P2** *(Done)* |
| `/sys/kernel/sched_ext/*` | 6.12 | `pseudo.rs` (`SYS_STATIC`) | `v6.12` `docs.kernel.org/scheduler/sched-ext.html` | `kernel/sysfs` | **Done (`3dbd72b8`):** Added `state` (`"disabled\n"`), `enable_seq` (`"0\n"`), mode `0444`. | **P2** *(Done)* |
| cgroup2 `memory.peak` (**P0**), `memory.swap.peak` (**P2**) | 6.12 | `cgroup.rs`, `oom.rs` (`Oom::reset_peak`) | `v6.12` `mm/memcontrol.c` (`memory_peak_write`) | `kernel/cgroup`, `kernel/oom` | **Done (`26c46ff5`, `12dc46be`):** `memory.peak` `0o644` + reset (shared `mem_peak` caveat) and `memory.swap.peak` `0o644` (child resettable, root/`ns_root` `EPERM`). | **P0/P2** *(Done)* |
| cgroup2 `pids.peak`, `pids.events.local`, `cgroup.stat`, `memory.stat`, `cpu.stat`, `cpuset.cpus.exclusive` | 6.2–6.11 | `cgroup.rs` | `v6.12` `admin-guide/cgroup-v2.html`, `kernel/cgroup/cgroup.c` | `kernel/cgroup` | **Done (`88ce4487`, `12dc46be`):** `pids.peak`, `pids.events.local` + hierarchical `pids.events`, `cgroup.stat` `nr_subsys_*`, `memory.stat` `zswap`/`zswapped`/`*_thp`, `oom_group_kill`, `cpu.stat` `core_sched.force_idle_usec`, `cpuset.cpus.exclusive`. | **P1/P2** *(Done)* |

### 4.5 Subsystem Behavioral Semantics

| Behavior | 6.x Origin | Appine Source (`file:line` / symbol) | Authoritative `v6.12` Reference | Appine Module | Concrete Change & Status | Priority |
|---|---|---|---|---|---|---|
| `hal::memfd` under `vm.memfd_noexec = 2` | 6.3+ host | `core/hal/src/lib.rs` (`memfd`) | `v6.12` `mm/memfd.c` | `hal` | **Done (`d2a4e202`):** `MFD_CLOEXEC \| MFD_NOEXEC_SEAL` with `EINVAL` fallback. | **P0** *(Done)* |
| `openat`/`openat2` `O_CREAT \| O_DIRECTORY` | 6.4 | `syscall/fs.rs` | `v6.12` `fs/namei.c`, `man2/open.2` | `kernel/vfs` | **Done (`9123f950`):** Returns `EINVAL` (and allows `RESOLVE_CACHED \| O_DIRECTORY`). | **P0** *(Done)* |
| `timerfd` / `signalfd` `read_iter` (`readv` & AIO) | 6.10 | `syscall/fs.rs`, `syscall/aio.rs` | `v6.12` `fs/{timerfd,signalfd}.c` | `kernel/fileio`, `kernel/aio`, `kernel/poll` | **Done (`f4ad3cf3`):** Vectored scatter on `readv`; `has_iter = !write` for AIO. | **P1** *(Done)* |
| `pidfd` `POLLHUP` after process reap / thread exit | 6.9 | `syscall/poll.rs` | `v6.12` `fs/pidfs.c` | `kernel/poll` | **Done (`b184f51c`):** Emits `POLLIN \| POLLRDNORM \| POLLHUP` once reaped or non-leader exits. | **P1** *(Done)* |
| `netdev` live rename while `IFF_UP` | 6.2 | `netdev.rs`, `netns.rs`, `nsproxy.rs`, `route.rs` | `v6.12` `net/core/dev.c` (`dev_change_name`) | `kernel/netns`, `kernel/route` | **Done (`cbae4705`):** Allows live rename of active virtual devices & namespace loopback + `inetdev_changename` relabeling. | **P1** *(Done)* |
| `syslog(2)` drops `CAP_SYS_ADMIN` fallback | 6.8 / 6.9 | `syscall/misc.rs`, `klog.rs` | `v6.12` `kernel/printk/printk.c` | `kernel/signal` | **Done (`cbae4705`):** Requires `CAP_SYSLOG` only (else `EPERM`). | **P1** *(Done)* |
| `/dev/kmsg` record length `992 → 1024` | 6.2 | `klog.rs`, `syscall/fs.rs` | `v6.12` `kernel/printk/printk.c` (`PRINTKRB_RECORD_MAX`) | `kernel/signal`, `kernel/procfs` | **Done (`3dbd72b8`):** Raised `LOG_LINE_MAX` to `1024` and `PRINTK_MESSAGE_MAX = 2048` (`tests/diff/kmsg.sh` updated). | **P2** *(Done)* |
| `tmpfs` `O_DIRECT`, `noswap`, `quota` | 6.4 / 6.6 | `syscall/fs.rs`, `syscall/mount.rs`, `vfs/mod.rs` | `v6.12` `mm/shmem.c`, `man5/tmpfs.5` | `kernel/vfs` | **Done (`9123f950`):** Allowed `O_DIRECT` on `Fs::Tmpfs` & `noswap` (init-userns `CAP_SYS_ADMIN`, fixed at mount, in `mountinfo`); kept `quota`/`usrquota`/`grpquota` `EINVAL` matching Debian 13 `6.12.115` `!CONFIG_TMPFS_QUOTA`. | **P1** *(Done)* |
| Zombie `/proc/<pid>/*` `open()` `ESRCH` | 6.8 | `pseudo.rs`, `tests/guest/mm_mount_pseudo.c`, `compat4.sh`, `starnix-process.sh` | `v6.12` `fs/proc/base.c` (`mm_access`) | `kernel/procfs`, `kernel/mm` | **Done (`f4ad3cf3`):** Real `6.12.115` returns `ESRCH` for all 5 `mm_access` files (`mem`, `pagemap`, `environ`, `auxv`, `smaps_rollup`) on single-thread zombie and multi-thread zombie leader + `task/<leader>/*`, while `maps`/`smaps`/`cmdline` open->EOF and pre-opened fds read EOF. | **P1** *(Done)* |
| `setxattr` size-0 `"system.posix_acl_access"` removal | 6.2 | `syscall/xattr.rs`, `vfs/acl.rs` | `v6.12` `fs/posix_acl.c` (`vfs_remove_acl`) | `kernel/xattr` | **Done (`0483e1a0`):** Unified `acl_value_entries` treating `b""` and empty 4-byte v2 headers as `vfs_remove_acl` (`ENODATA` on uncopied overlay lower files unless SGID clears; FUSE `FUSE_REMOVEXATTR` delegation; `gvisor-devices` `PosixACLTest.RemoveACLOnFileNotCopiedUp/OverlayLower` PASS). Keep `*xattrat` `#463..#466` excluded (6.13). | **P2** *(Done)* |
| `/proc/<pid>/fd{,info}` mount `ENOENT` (`mount08`) | 6.12 | `syscall/mount.rs` (`may_mount_on`) | `v6.12` `fs/namespace.c` | `kernel/mount` | **Already matches `v6.12`** (unskipped in `tests/diff/mount.sh`, `f4ad3cf3`). | **P3** |
| `epoll_pwait` `EFAULT` before `EBADF`, `route` `EXDEV`, `FUSE_DEV_IOC_CLONE` `EINVAL`, `loop` `512..=4096` | 6.12 | `syscall/poll.rs`, `route.rs`, `syscall/fuse.rs`, `syscall/loopdev.rs` | `v6.12` `fs/eventpoll.c`, `net/ipv4/route.c`, `fs/fuse/dev.c`, `drivers/block/loop.c` | `kernel/poll`, `kernel/route`, `kernel/fuse`, `kernel/loop` | **Already match `v6.12`** (all 4 changed in `6.13`–`6.15+` — Table 1.4; do NOT change). | **P3** |

---

## 5. Prioritized & Sequenced Implementation Roadmap

### Phase 0: Host HAL & Prerequisite Infrastructure *(Done)*
1. **`hal::memfd` hardening (`d2a4e202`, `P0`, done):** Updated `core/hal/src/lib.rs` to pass `MFD_CLOEXEC | MFD_NOEXEC_SEAL` with `EINVAL`-only fallback to `MFD_CLOEXEC`, added unit test `memfd_uses_noexec_seal_and_falls_back_on_einval` (verified on Linux `6.8` and `6.12.115` including `vm.memfd_noexec = 2`, plus Android clippy), and refreshed `.agents/maps/hal.md`.
2. **Difftest runner parity (`P1`, done):** Provisioned a separate Debian 13 `trixie` (`6.12.115+deb13.1-arm64`, `debian-13-generic-arm64`) rootful-Docker Lima VM registered as Docker context `lima-linux612` (`DOCKER_CONTEXT=lima-linux612 scripts/dev ...` / `scripts/difftest ...`), leaving the default `6.8` Colima VM intact for `6.1` branches.

### Phase 1: Version Identity & Blocking `P0`/`P1` ABI *(Done)*
All 9 Phase 1 commits landed on `linux-6.12-lts` (pre-cutover ABI batches followed by the atomic `6.12.0-appine` flip), each refreshing its affected `.agents/maps/` files:

1. **`9123f950` — Batch 1 VFS, open files, file I/O & syscall dispatch:** Wired `#452` `fchmodat2` and explicit `#453 => ENOSYS`; rejected `O_CREAT | O_DIRECTORY` (`EINVAL`) and allowed `openat2` `RESOLVE_CACHED | O_DIRECTORY`; added `F_DUPFD_QUERY` (`1027`) and `F_CREATED_QUERY` (`1028`, allowed on `O_PATH`, `1` only on newly created named `O_CREAT`); permitted `tmpfs` `O_DIRECT` + `noswap` (keeping `quota*` `EINVAL` per Debian 13 `!CONFIG_TMPFS_QUOTA`); aligned `cachestat` (`#451`) with empirical `6.12.115` (`[0; 5]` on pipes/sockets, `EBADF -> EFAULT -> EINVAL`, wrapping page math); added `tests/diff/vfs-612.sh` and unskipped `openat2.sh`/`gvisor-fs.sh`/`compat5.sh`.
2. **`26c46ff5` — Batch 1 cgroup, OOM & BPF:** Widened `bpf_attr` `ATTR_SIZE` `144 -> 152` (`log_true_size`, `BPF_LOG_FIXED`, `BPF_F_TOKEN_FD`, `BPF_TOKEN_CREATE => EOPNOTSUPP`, keeping `INFO_SIZE = 232` and SHA-1); made `memory.peak` writable (`0o644`) with `reset_memory_peak` and `Oom::reset_peak` (shared `mem_peak` reset caveat); updated `cgroup.sh`, `cgroup-limits.sh`, and `bpf-devices.sh`.
3. **`fa4ebff0` — Batch 2 mount API & unique IDs:** Added monotonic 64-bit `Mount::unique_id` and `MntNs::unique_ns_id`; implemented `STATX_MNT_ID_UNIQUE`, `AT_HANDLE_MNT_ID_UNIQUE`, `NS_GET_MNTNS_ID`, `statmount` (`#457`) & `listmount` (`#458`) strictly within `v6.12` (`VER0`/`VER1`, `spare == 0`, `STATMOUNT_*` `0x01..0x80` only), `MOVE_MOUNT_BENEATH`, and `fsopen`/`fsconfig`/`fsmount`/`fspick` (`#430..#433`, `FileKind::FsContext`); added `tests/diff/mount-612.sh`.
4. **`cbae4705` — Batch 2 netdev rename, Unix pidfd, syslog & `setres*`:** Enabled live `IFF_UP` rename (including namespace loopback + `inetdev_changename` relabeling and route propagation); implemented `SO_PASSPIDFD`/`SO_PEERPIDFD`/`SCM_PIDFD` and fixed `SockOpts::set` to reject unknown options with `ENOPROTOOPT`; enforced `CAP_SYSLOG`-only `syslog(2)`; preserved `fsuid`/`fsgid` on `setresuid`/`setresgid` no-ops; added `tests/diff/unix-pidfd-syslog.sh` and updated `netdev.sh`/`starnix-signal.sh`.
5. **`b184f51c` — Batch 2 thread pidfds, `POLLHUP`, signal scopes & namespace ioctls:** Implemented `PIDFD_THREAD` (`O_EXCL`), `CLONE_PIDFD | CLONE_THREAD`, `pidfd` `POLLHUP` after reap/non-leader exit, `PIDFD_SIGNAL_{THREAD,THREAD_GROUP,PROCESS_GROUP}` with pidns visibility checks, all ten `PIDFD_GET_*_NAMESPACE` ioctls (keeping `PIDFD_GET_INFO => ENOTTY`), and `fdinfo` `Pid`/`NSpid`; added `tests/diff/pidfd-612.sh` and updated `compat.sh`.
6. **`894f6e83` — Batch 3 futex2:** Implemented `futex_wake` (`#454`), `futex_wait` (`#455`), and `futex_requeue` (`#456`) sharing `Futexes` with classic `futex` and `futex_waitv` (aligned full-vector validation); enforced empirical `6.12.115` `FUTEX2_SIZE_U32`-only (`U8`/`U16`/`U64` and `FUTEX2_NUMA = 0x04` return `EINVAL`); added `tests/diff/futex2-612.sh`.
7. **`d72bdef7` — Batch 3 MM, procfs & process:** Implemented `mseal` (`#462`, `Vma::sealed`, `smaps` `"sl"`), `PR_SET_MDWE`/`PR_GET_MDWE` (with `PR_MDWE_NO_INHERIT` clearing on both `fork` and `execve`), `PR_GET_AUXV`, arm64 shadow-stack `74..=76 => EINVAL`, `MAP_DROPPABLE` (`smaps` `"dp"`), and `PROCMAP_QUERY` on `/proc/<pid>/maps`; added `tests/diff/mm-612.sh`.
8. **`88ce4487` — Batch 3 cgroup P1 parity:** Added `pids.peak` (`0o444`), `pids.events.local` + hierarchical `pids.events` (with `NOTIFYING`), and `cgroup.stat` `nr_subsys_*`/`nr_dying_subsys_*` for Appine's 4 available controllers; updated `cgroup.sh`, `cgroup-limits.sh`, and `cgroup-tree.sh`.
9. **`f4ad3cf3` — Batch 4 atomic `6.12.0-appine` cutover:** Added `/proc/sys/dev/tty/legacy_tiocsti` (default `0`) + `TIOCSTI` `EIO`; implemented `timerfd`/`signalfd` `read_iter` vectored `readv` & native AIO (`has_iter = !write`); matched `6.12.115` zombie `/proc/<pid>/*` `open()` `ESRCH` across all 5 `mm_access` files (`mem`, `pagemap`, `environ`, `auxv`, `smaps_rollup`); flipped all 6 version-pinning sites to `6.12.0-appine` and fixed Debian 13 host vDSO validation (`DT_GNU_HASH` + readable probe stack frame `buf - 16`); preserved strict `6.12.115` boundaries (`FUSE_DEV_IOC_CLONE` `EINVAL`, `loop` `512..=4096`, `epoll_pwait` `EFAULT`, `route` `EXDEV`); renamed `tests/guest/linux61.c` → `linux612.c`, updated `tiocsti.c`/`crashlog.c`/`mm_mount_pseudo.c`/`stability.c`/`rootfs_programs.rs`, updated `.agents/MODULES.md:16`, and unskipped `pty`/`aio`/`vectored-io`/`compat4`/`mount`/`vdso`/`starnix-process`/`gvisor-process`.

**Verified Phase 1 test results (`DOCKER_CONTEXT=lima-linux612`, `Linux 6.12.115+deb13.1-arm64`):**
- `cargo fmt --check`: pass
- `cargo clippy --workspace --tests -- -D warnings`: pass (0 warnings)
- `APPINE_REQUIRE_ROOTFS=1 APPINE_REQUIRE_MUSL=1 cargo test --workspace`:
  - `appine-kernel`: **706/706** (including `the_host_vdso_is_used` and `large_mappings_build_page_tables_on_demand`)
  - `appine-engine`: **126/126**; `appine-hal`: **13/13**; `appine-lockstep`: **2/2**; `appine-run` unit: **1/1**; `bench_programs`: **1/1**
  - `guest_programs`: **51/51** (Tier 0 + Tier 1)
  - `rootfs_programs`: **74/74** (73/74 in 74-way parallel run + `oom_kills_are_reported_to_the_app` 1/1 standalone)
- `scripts/difftest` on `lima-linux612`: all 6 new portable 6.12 suites (`vfs-612`, `mount-612`, `unix-pidfd-syslog`, `pidfd-612`, `futex2-612`, `mm-612`) plus updated/regression suites (`openat2`, `gvisor-fs`, `compat`, `compat4`, `compat5`, `compat7`, `cgroup`, `cgroup-limits`, `cgroup-tree`, `cgroup-freeze`, `bpf-devices`, `newmount`, `mount`, `mount-locks`, `mount-propagation`, `nsfs`, `tmpfs`, `netdev`, `unix-stream-credentials`, `unix-dgram-opts-ioctl`, `ioprio-klog`, `setns-pidfd`, `wakeups`, `c-programs`, `mlock-future`, `mremap-dup`, `fork`, `pty`, `aio`, `vectored-io`, `fuse`, `loop`, `vdso`, `starnix-signal`, `starnix-process`, `gvisor-process`) passed.

### Phase 2: `P1`/`P2` Feature Parity & Test Migration *(P1, `.agents/MODULES.md` Hygiene, Gate ② Baseline & A-class/B-class Fixes, All P2 Parity, Stage 4 Surveys & Post-CI Audit/gVisor Follow-up Complete Locally; Hosted CI Re-run & Android Instrumentation Remaining)*
1. **Phase 2 P1 & `.agents/MODULES.md` hygiene *(Done — `6dfc05ec`, `c3903020`, `aefa542d`, `730d8a89`)*:**
   - **`6dfc05ec` — `kernel/fuse` 7.41 & `flags2` negotiation:** Bumped `KERNEL_MINOR` `37 -> 41` (excluding Linux 6.14's `7.42` / `FUSE_OVER_IO_URING`), widened `init::*`/`Conn::flags` to `u64` with `FUSE_INIT_EXT` (`1 << 30`) offered and unimplemented `flags2` bits left `0`, matched `6.12.115` short-reply zero-fill / `minor < 5` `max_write = 4096` / `minor < 6` zero-flags / oversized-or-payload-error INIT consumption rules, kept unattached `FUSE_DEV_IOC_CLONE` `EINVAL`, added unit tests + 9 portable `fz.py` INIT handshakes in `tests/diff/fuse.sh`, and refreshed `.agents/maps/kernel/fuse.md`.
   - **`c3903020` — `vm.memfd_noexec` & 64-entry `HWCAP2_NAMES`:** Implemented PID-namespace-scoped `/proc/sys/vm/memfd_noexec` (`0`/`1`/`2`, default `0`, ancestor max effective scope, local writes from parent floor through `2`, active-PID-ns read/write on held fds, `euid == 0` + `ns_capable(&pid_ns.owner, CAP_SYS_ADMIN)`, `proc_dointvec_minmax` parsing/offset rules, wired into `memfd_create` with all 21 flag/scope combinations and `EINVAL -> EACCES -> EFAULT` order, host-spawned groups sharing `k.pid_ns_of(INIT)`); extended `/proc/cpuinfo`'s `HWCAP2_NAMES` from 20 to all 64 Linux `v6.12` arm64 entries (`dcpodp`..`poe`, bits `0..63`, excluding `AT_HWCAP3`/`4`); added unit tests, `tests/diff/memfd-noexec-612.sh`, and refreshed `.agents/maps/kernel/{sysctl,files,fileio,procfs,ns}.md`.
   - **`aefa542d` — `.agents/MODULES.md` hygiene:** Fixed all 3 inventory omissions (`kernel/fileio` `cachestat`, `kernel/sysctl` `NetStatic`/`IpcSysctl`/`UtsSysctl`/`PidSysctl`, `kernel/sysfs` `SYS_DEV_BLOCK_DIR`/`ROOT_BLOCK_DEV`/`ROOT_PART_START`/`SysDevBlock`) and updated `kernel/fuse` to Linux 6.12's `fs/fuse`.
   - **`730d8a89` — focused tidy-up:** Extracted `is_memfd_noexec` in `core/kernel/src/syscall/fs.rs` and bound `orig` once + updated `dev_write` doc comment to Linux 6.12 in `core/kernel/src/vfs/fuse.rs`.

   **Verified Phase 2 P1 test results (`DOCKER_CONTEXT=lima-linux612`, `Linux 6.12.115+deb13.1-arm64`):**
   - `cargo fmt --check`: pass
   - `cargo clippy --workspace --tests -- -D warnings`: pass (0 warnings)
   - `APPINE_REQUIRE_ROOTFS=1 APPINE_REQUIRE_MUSL=1 cargo test --workspace`:
     - `appine-kernel`: **714/714**
     - `appine-engine`: **126/126**; `appine-hal`: **13/13**; `appine-lockstep`: **2/2**; `appine-run` unit: **1/1**; `bench_programs`: **1/1**
     - `guest_programs`: **51/51** (Tier 0 + Tier 1)
     - `rootfs_programs`: **74/74** (73/74 in 74-way parallel run + `oom_kills_are_reported_to_the_app` 1/1 standalone)
   - `scripts/difftest fuse vfs-612 memfd-noexec-612 compat4 namespaces`: all 5 passed (`vfs-612`, `memfd-noexec-612`, `namespaces`, `compat4`, `fuse`).

2. **Gate ② verification baseline *(Recorded at `6db5a362`, native `lima-linux612` = Debian 13 arm64 `6.12.115`)*:**
   - **Full `scripts/difftest -R` (`DOCKER_CONTEXT=lima-linux612`):** **118 PASS / 0 FLAKY / 0 SKIP / 8 FAIL** (126 suites; all 7 new 6.12 suites — `vfs-612`, `mount-612`, `unix-pidfd-syslog`, `pidfd-612`, `futex2-612`, `mm-612`, `memfd-noexec-612` — plus `fuse`, `ioprio-klog`, `kmsg`, `newmount`, `setns-pidfd`, all `starnix-*`, and 7/10 `gvisor-*` passed):
     - **3 suites with real Appine bugs/regressions:**
       1. `gvisor-sys-admin`: `NetlinkUeventTest.AttachFilter` (Phase 1 regression from `cbae4705`: `netlink_setsockopt` at `core/kernel/src/syscall/net.rs:2327` delegates `SO_ATTACH_FILTER`/`SO_DETACH_FILTER` to `SockOpts::set`, now returning `ENOPROTOOPT`) + `socket_netlink_netfilter_test` (3 fails; `core/kernel/src/nft.rs:967-979, 1005-1051` batch ACK/sequence mismatch).
       2. `gvisor-devices`: `socket_netlink_netfilter_test` (76 fails / 60s `recvmsg` hangs from the same `nft::batch` ACK issue) + `All/PosixACLTest.RemoveACLOnFileNotCopiedUp/OverlayLower` (Linux 6.2+ size-0 `setxattr(..., "system.posix_acl_access", "", 0, 0)` must act as `vfs_remove_acl` -> `ENODATA` on uncopied overlay lower files, not `EINVAL` from `acl_entries(b"")` at `core/kernel/src/syscall/xattr.rs:254-256`, `vfs/acl.rs:28`).
       3. `gvisor-fs`: `Inotify.OpenWithTruncGeneratesModify` (deterministic 2/2 failure on Appine while native `6.12.115` passes; `core/kernel/src/syscall/fs.rs:1525-1534`).
     - **5 suites caused by `lima-linux612` host/Docker config differences (not Appine bugs; see §3.8 C):** `compat3` & `compat6` (Debian 13 `6.12.115` `CONFIG_ARM64_VA_BITS=52` + `!CONFIG_UCLAMP_TASK`) and `cgroup`, `cgroup-limits`, `cgroup-tree` (rootful Docker mounts `/sys/fs/cgroup` without `nsdelegate,memory_recursiveprot`).
   - **Full LTP `20260930` (`DOCKER_CONTEXT=lima-linux612 scripts/dev scripts/ltp`):** **1128 PASS / 348 CONF / 74 FAIL / 0 TIMEOUT / 0 BUG / 2 SKIP** (1552 tests; `SKIP`: `sigtimedwait01`, `sigwaitinfo01`):
     - **Newly-unlocked `6.2`–`6.12` PASSes:** `fchmodat2_01..02` (2/2), `mseal01..02` (2/2), `mount08` (1/1), `statmount01..07,09` (8/9), `listmount01` (1/4), `cachestat02,04` (2/2 runnable), `pidfd_*` (9/9), `futex_*` (all runnable, incl. `futex_waitv01..03`, `futex_wake01..03,05`), `fsopen01..02`, `fsmount01..02`, `fsconfig03`, `fspick02`, `move_mount01..03`, `open_tree01..02`, `mount_setattr01..02`, `openat201..03`, `close_range01..02`, `ioctl_ns01..07`, `setns01..02`.
     - **8 Phase 1 `kernel/mount` & `kernel/poll` FAILs (`fa4ebff0`):** `statmount08` & `listmount03` (`query.rs:174, 254, 261`, inaccessible mount returns `ENOENT` instead of `EPERM`); `listmount04` (`query.rs:256-286`, `mnt_id == 0` returns `ENOENT` instead of `EINVAL` and invalid `param` succeeds instead of `EINVAL`); `listmount02` (`listmount` assertions pass, then cleanup `umount("/")` fails `EBUSY` on stacked bind-mounts over `/`); `fsconfig01`, `fsconfig02`, `fspick01` (`context.rs:169-175, 230-357, 460-525`, duplicate `source` on `tmpfs` `FSCONFIG_SET_PATH` -> `EINVAL`, `invalid-fd` returns `EBADF` instead of `EINVAL`, and `FSCONFIG_SET_STRING` on `tmpfs` reconfigure -> `EINVAL`); `epoll_ctl06` (`poll.rs:1680-1692`, `FileKind::FsContext(_)` missing from non-pollable `EPERM` list so `epoll_ctl` on `fspick` fd erroneously succeeds).
     - **1 Phase 2 P2 FAIL:** `mmap22` (`MAP_DROPPABLE did not drop pages within timeout`, OOM killed pid 4 -> `kernel/oom` + `kernel/hostmem` `v.droppable` OOM discard).
     - **6 P2 `lsm_*` CONFs (`#459..#461` `ENOSYS`):** `lsm_get_self_attr01..03`, `lsm_list_modules01..02`, `lsm_set_self_attr01` (plus expected ext4/hugetlbfs CONFs `cachestat01,03`, `futex_wake04`).
     - **65 pre-existing/expected FAILs (zero regressions in existing subsystems):** 17 missing LTP binaries/helpers (exit 127), 11 host wall-clock/`adjtimex` mutation (`EPERM`), 15 musl libc differences (also fail on native Alpine), 5 unsupported eBPF map/prog types (`EINVAL`), 9 loop/block-device/tmpfs harness limits, and 8 out-of-scope/pre-existing subsystems (`keyctl02`/`05`, `ptrace11`, `sendmsg03`, `connect02`, `clone08`/`10`, `sched_setscheduler04`).
   - **Android cross-compile & Gradle verification:**
     - `cd android && ./gradlew assembleDebug lintDebug --console=plain`: **PASS** (`libappine.so` 14 MB `arm64-v8a`, `app-debug.apk` 34 MB, 0 Kotlin/lint warnings).
     - `cd android && ./gradlew testDebugUnitTest --console=plain`: **PASS (51/51)** across 6 suites.
     - Exact CI `cargo ndk -t arm64-v8a --platform 30 clippy --release -p appine-android -p appine-kernel -- -D warnings`: **FAIL (exit 101)** solely on 2 missing `#[allow(clippy::missing_const_for_thread_local)]` attributes (`core/kernel/src/syscall/fs.rs:5396` `IO_SCRATCH` and `hosts/android/src/lib.rs:350` `STORE_SESSIONS` — rustc 1.90 Android TLS false positive; 0 other warnings across `appine-android`, `appine-kernel`, `appine-hal`, `appine-engine`).
   - **Stage 4 workload surveys (`scripts/survey`):** **23/23 PASS** on `lima-linux612` after the original Gate ② Docker permission timeout (13/13 glibc at `3d7b4f8a`, 5/5 Podman and 5/5 Docker at `f3e3165b`).

3. **Phase 2 Gate ② Action Items (Wave 1 A-class, Wave 2 B-class, Surveys & Hosted CI Complete):**
   - **A-class (CI blockers, regressions & Phase 1 bugs — Done in Wave 1: `0483e1a0`, `c8a9ac64`, `843b2111`, `c0c517ac`, plus `6962ba38`):**
     - [x] **Android CI clippy (`0483e1a0`):** Added `#[allow(clippy::missing_const_for_thread_local)]` on `IO_SCRATCH` (`core/kernel/src/syscall/fs.rs`) and `STORE_SESSIONS` (`hosts/android/src/lib.rs`); exact macOS `cargo ndk -t arm64-v8a --platform 30 clippy --release -p appine-android -p appine-kernel -- -D warnings` passes with 0 warnings.
     - [x] **`kernel/netlink` (`c8a9ac64`):** Restored `SO_ATTACH_FILTER`, `SO_DETACH_FILTER`, `SO_GET_FILTER`, `SO_LOCK_FILTER`, and `SO_ATTACH_BPF` on `NetlinkSocket` (`core/kernel/src/{net.rs,syscall/net.rs}`) -> `gvisor-sys-admin` `NetlinkUeventTest.AttachFilter` PASS (3/3).
     - [x] **`kernel/nft` (`c8a9ac64`):** Aligned `nft::handle_with_notes` and `nft::batch` (`core/kernel/src/nft.rs`) with Linux 6.12 batch ACK/genid/abort ordering -> `socket_netlink_netfilter_test` PASS (`gvisor-devices` 76/76, `gvisor-sys-admin` 3/3).
     - [x] **`kernel/xattr` (`0483e1a0`):** Unified `acl_value_entries` for zero-length/empty-v2 POSIX ACL removal (`vfs_remove_acl`) across store/tmpfs/overlay/FUSE while keeping `*xattrat` `#463..#466` excluded -> `gvisor-devices` `PosixACLTest.RemoveACLOnFileNotCopiedUp/OverlayLower` PASS (96/96).
     - [x] **`kernel/inotify` / `kernel/vfs` (`0483e1a0`, `6962ba38`):** Aligned truncating open notification order (`IN_OPEN` before `IN_MODIFY` in `open_notify`, `open_by_handle_at`, and `inotify::host_change`) and updated `files_app_changes_reach_inotify_watchers` -> `gvisor-fs` `Inotify.OpenWithTruncGeneratesModify` PASS.
     - [x] **`kernel/mount` & `kernel/poll` (`843b2111`, `c0c517ac`):** Fixed `statmount08`/`listmount03` (`EPERM` vs `ENOENT`), `listmount04` (`mnt_id == 0`/invalid `param` `EINVAL`), `listmount02` (stacked-root `umount("/")`), `fsconfig01..02`/`fspick01` (`tmpfs` duplicate `source`/reconfigure & `invalid-fd`), and `epoll_ctl06` (reject `FileKind::FsContext(_)` with `EPERM`) -> **19/19 PASS** on `statmount01..09`, `listmount01..04`, `fsconfig01..03`, `fspick01..02`, `epoll_ctl06`.
   - **B-class (LTP-driven P2 priorities — Done in Wave 2: `6ee31f08`, `e40b0937`):**
     - [x] **`kernel/oom` + `kernel/hostmem` + `kernel/mm` (`6ee31f08`):** Implemented `Mm::reclaim_droppable` and `oom::reclaim_droppable`/`reclaim_over_limit` across `ROOT`, child `memory.max`, `memory.high`, and direct `out_of_memory` lowering (keeping private anonymous `MAP_NORESERVE` + explicit `discard_host` across 4.14–7.x hosts, and capping `probe_writes` inheritance at `EAGER_MAX` on `mremap` extensions) -> LTP `mmap22` **PASS** (`MAP_DROPPABLE page reclaimed by kernel`).
     - [x] **`kernel/cred` + `kernel/process` (`e40b0937`):** Wired `#459` `lsm_get_self_attr`, `#460` `lsm_set_self_attr`, and `#461` `lsm_list_modules` in `syscall/mod.rs` and implemented capability-only LSM (`[LSM_ID_CAPABILITY = 100]`) with exact `v6.12` validation order and `*size` writeback in `syscall/cred.rs` (keeping `CAP_LAST_CAP = 40`, `SECBIT_EXEC_*` and `*xattrat` excluded) -> LTP `lsm_list_modules01` **PASS** (4/4 assertions); `lsm_list_modules02`, `lsm_get_self_attr01..03`, and `lsm_set_self_attr01` legitimately **CONF** (`/sys/kernel/security/lsm` not present / capability-only stack).
   - **Verified Wave 1 + Wave 2 test results (`DOCKER_CONTEXT=lima-linux612`, `Linux 6.12.115+deb13.1-arm64` + macOS Android NDK):**
     - `cargo fmt --check`: **PASS**
     - `cargo clippy --workspace --tests -- -D warnings`: **PASS** (0 warnings)
     - macOS Android NDK CI clippy (`cargo ndk -t arm64-v8a --platform 30 clippy --release -p appine-android -p appine-kernel -- -D warnings`): **PASS** (0 warnings)
     - `APPINE_REQUIRE_ROOTFS=1 APPINE_REQUIRE_MUSL=1 cargo test --workspace`: **1010/1010 PASS**
       - `appine-kernel`: **742/742**
       - `appine-engine`: **126/126**; `appine-hal`: **13/13**; `appine-lockstep`: **2/2**; `appine-run` unit: **1/1**; `bench_programs`: **1/1**
       - `guest_programs`: **51/51** (Tier 0 + Tier 1)
       - `rootfs_programs`: **74/74** (73/74 in 74-way parallel run + `oom_kills_are_reported_to_the_app` 1/1 standalone)
     - `scripts/difftest` on `lima-linux612`: `gvisor-fs`, `gvisor-sys-admin`, `gvisor-devices`, `mount-612`, `vfs-612`, `mm-612` all **PASS** (6/6)
     - `scripts/dev scripts/ltp 'mmap22|lsm_.*|statmount0[1-9]|listmount0[1-4]|fsconfig0[1-3]|fspick0[1-2]|epoll_ctl06'`: **21 PASS / 5 CONF / 0 FAIL / 0 BROKEN** (`mmap22`, `lsm_list_modules01`, `statmount01..09`, `listmount01..04`, `fsconfig01..03`, `fspick01..02`, `epoll_ctl06` all PASS; `lsm_list_modules02`, `lsm_get_self_attr01..03`, `lsm_set_self_attr01` legitimately CONF)
   - **Survey & CI follow-up:**
     - [x] Re-run Stage 4 `scripts/survey` on cached glibc stores (`ubuntu26-tools`, all 12 `debian-*` suites): **13/13 PASS** at `3d7b4f8a` (0 internal errors).
     - [x] Run the cached container surveys on `lima-linux612`. All 5 Podman and 5 Docker suites passed at `f3e3165b` with 0 Appine internal errors.
     - [x] Confirmed all five `lima-linux612` host-dependent cases on hosted CI at `66ed0f15`.

4. **Phase 2 P2 parity & Phase 3 completion *(Done — `6fc665e4`, `9c358a3b`, `390d1d60`, `12dc46be`, `3dbd72b8`, `ef32d35f`, `3caca004`)*:**
   - **`390d1d60` — Networking P2 & `TcpExt` counters (`hal`, `kernel/net`, `kernel/netns`, `kernel/nft`, `kernel/netlink`, `harness/diff`):** Rejected `MSG_SOCK_DEVMEM` (`EOPNOTSUPP`) and `SO_DEVMEM_DONTNEED` (`ENOPROTOOPT`), lifted `IPPROTO_TCP` `TCP_AO_*` (`38..=42`) sockopt cap to 512 B with bounded `hal::net::get_ao_keys`, appended `TCPPLBRehash TCPAORequired TCPAOBad TCPAOKeyNotFound TCPAOGood TCPAODroppedIcmps` to `NETSTAT_TCP`; expanded `netconf.rs` (+4 IPv6 conf 58→62, +14 IPv4 per-netns sysctls 145→159, per-slot min/max incl. `tcp_rmem >= 4096`); added `nft` `"inner"` expression (39→40) and **`NFT_TABLE_F_PERSIST = 0x4`** (empirical `6.12.115` `nf_tables.h`; **`NFT_TABLE_F_OWNER = 0x2`** stays `EOPNOTSUPP`); coalesced `NLMSG_DONE` on `RTM_GETRULE` via `DumpMessages::with_done` while keeping `RTM_GETLINK`/`ADDR`/`ROUTE` separate; added portable `tests/diff/p2-net-612.sh` and refreshed affected maps.
   - **`12dc46be` — Namespaces, epoll params & cgroup v2 P2 (`kernel/ns`, `kernel/mount`, `kernel/poll`, `kernel/files`, `kernel/cgroup`, `harness/diff`):** Implemented `NS_GET_{PID,TGID}_{FROM,IN}_PIDNS` (`0x8004_b706..=0x8004_b709`) and extensible `NS_MNT_GET_{INFO,NEXT,PREV}` (`0xb70a..=0xb70c`, `MNT_NS_INFO_SIZE_VER0 = 16`, `Vfs::adjacent_ns` skipping anonymous namespaces, keeping `NS_GET_ID`/`PIDFD_GET_INFO => ENOTTY`); implemented `EPIOCSPARAMS`/`EPIOCGPARAMS` (`0x4008_8a01`/`0x8008_8a02`) with borrow-free ioctl dispatch; added cgroup v2 `memory.swap.peak` (`0o644`), `cpuset.cpus.exclusive` (`0o644`), `cpu.stat` `core_sched.force_idle_usec`, and `memory.stat` `zswap`/`zswapped` (alongside existing `oom_group_kill`/`*_thp`); added portable `tests/diff/p2-ns-poll-612.sh` and refreshed affected maps.
   - **`3dbd72b8` — MM, procfs, process, signal, sysctl & sysfs P2/P3 (`kernel/mm`, `kernel/procfs`, `kernel/process`, `kernel/signal`, `kernel/sysctl`, `kernel/ipc`, `kernel/sysfs`, `kernel/files`, `harness/diff`):** Implemented `PAGEMAP_SCAN` (`0xc060_6610`), `MEMBARRIER_CMD_GET_REGISTRATIONS` (`1 << 9`), `PR_{SET,GET}_MEMORY_MERGE` (`67`/`68`, `mg` in `smaps`), `PR_SET_VMA_ANON_NAME` (`[anon:...]`/`[anon_shmem:...]`), `/proc/meminfo` (`Zswap`/`Zswapped`/`SecPageTables`), `smaps`/`smaps_rollup` `KSM: 0 kB`, 10-bit `IOPRIO_PRIO_HINT` (stripped before host `set_thread_ioprio`), `SCHED_EXT = 7` + `/sys/kernel/sched_ext/{state,enable_seq}`, `klog::LOG_LINE_MAX = 1024` / `PRINTK_MESSAGE_MAX = 2048`, and `coredump` `%C`. **Empirical `6.12.115` findings:** (1) **`TAINT_FWCTL` (bit 19 `'J'`) landed in Linux 6.15**, not `6.12.115` (`0..=18`, regression-tested in `signal.rs`); (2) **`IpcSysctl`** maps `stat` uid/gid and open checks to the pinned IPC namespace's **mapped root** (`SysctlKind` + `ns_root_owner`, matching `ipc_permissions`/`mq_permissions`: uid 0 in child `user_ns`+`ipc_ns` succeeds even without caps, while non-root uid 1 with `CAP_SYS_RESOURCE` gets `EACCES`); (3) kept `kernel.io_uring_{disabled,group}` omitted for `!CONFIG_IO_URING`. Added portable `tests/diff/p2-proc-mm-612.sh`, updated `kmsg.sh`/`ioprio-klog.sh`/`starnix-proc.sh`, and refreshed `.agents/MODULES.md` + 9 module maps.
   - **`ef32d35f` — Overlay, FUSE, loop, inotify & store `btime_ns` P2/P3 (`kernel/overlay`, `kernel/mount`, `kernel/fuse`, `kernel/loop`, `kernel/inotify`, `kernel/store`, `kernel/vfs`, `harness/diff`, `harness/cli`):** Added `overlay` `verity=` (`off`; `on`/`require` → `EOPNOTSUPP`), `uuid=auto|null|on|off`, unified `lowerdir+`/`datadir+`/`lowerdir=::` across `mount(2)` and `fsopen`/`fsconfig` via shared `split_lowerdir`/`append_layer`; offered `FUSE_HAS_EXPIRE_ONLY` (`1 << 35`) + `expire_entry` + `syscall::dentry_unlinked` and implemented opcode `52` `FUSE_STATX` (`7.39`, `minor >= 39`, `ENOSYS` fallback, Android NDK clippy `#[allow(clippy::missing_const_for_thread_local)]` on `STATX_REPLY`); implemented single-opener `LOOP_CLR_FD` `Lo_rundown` deferred unbind (and aligned `tests/guest/{fs_io_regressions,mount_proc_sys}.c` + `tests/diff/loop.sh`); added nullable `inodes.btime_ns` with O(1) `ALTER TABLE` migration and `STATX_BTIME` across store/tmpfs/overlay/FUSE (`Fast::statx` pass-through). **Empirical `6.12.115` findings:** (1) **`overlay` `override_creds` landed in Linux 6.15** (`EINVAL` on `6.12.115`, kept rejected); (2) **FUSE inotify** on `6.12.115` emits **`IN_CREATE` before `IN_OPEN`** (matching Appine; reversed order was a 6.8 quirk; tightened `tests/diff/fuse-tools.sh` without sorting); (3) **`FUSE_PASSTHROUGH` (`7.40`) deferred** (bit 37 unoffered, `FUSE_DEV_IOC_BACKING_{OPEN,CLOSE}` stay `ENOTTY`). Added portable `tests/diff/p2-fs-612.sh` and refreshed 6 module maps.
   - **`3caca004` — Cross-branch code tidying refactor (`kernel/overlay`, `kernel/fuse`, `kernel/vfs`):** Changed `overlay::split_escaped` to yield borrowed `&[u8]` slices (eliminating per-segment `Vec<u8>` allocations), shared `syscall::fs::with_blksize` with `syscall::fuse::stat_fh`, and refreshed stale `6.1` comments.

   **Verified integrated Phase 2 P2 + Phase 3 test results (`3caca004`, `DOCKER_CONTEXT=lima-linux612`, `Linux 6.12.115+deb13.1-arm64` + macOS Android NDK `29.0.14206865`):**
   - `cargo fmt --check`: **PASS**
   - `cargo clippy --workspace --tests -- -D warnings`: **PASS (0 warnings)**
   - Exact macOS Android NDK CI clippy (`cargo ndk -t arm64-v8a --platform 30 clippy --release -p appine-android -p appine-kernel -- -D warnings`): **PASS (0 warnings)**
   - `APPINE_REQUIRE_ROOTFS=1 APPINE_REQUIRE_MUSL=1 cargo test --workspace`: **1048/1048 PASS**
     - `appine-kernel`: **780/780**
     - `appine-engine`: **126/126** (`lib` 3, `dbt` 70, `dbt_loop` 8, `guard` 4, `interp` 32, `mmu` 9)
     - `appine-hal`: **13/13**; `appine-lockstep`: **2/2** (`lockstep` 1, `whitelist` 1); `appine-run` unit: **1/1**; `bench_programs`: **1/1**
     - `guest_programs`: **51/51** (Tier 0 + Tier 1)
     - `rootfs_programs`: **74/74** (73/74 in parallel + `oom_kills_are_reported_to_the_app` 1/1 standalone)
   - `scripts/difftest` on `lima-linux612`: **29/29 PASS** (`vdso`, `kmsg`, `ioprio-klog`, `mm-612`, `p2-proc-mm-612`, `starnix-proc`, `compat4`, `nsfs`, `setns-pidfd`, `pidfd-612`, `p2-ns-poll-612`, `fuse`, `fuse-tools`, `loop`, `mount-612`, `vfs-612`, `p2-fs-612`, `overlay`, `overlay-upper`, `overlay-inotify`, `overlay-sweep`, `inotify`, `netdev`, `net-fixes`, `netsysctl`, `gvisor-net`, `gvisor-devices`, `gvisor-sys-admin`, `p2-net-612`).
   - Fresh Android Gradle verification at `3d7b4f8a` (`./android/gradlew -p android assembleDebug lintDebug testDebugUnitTest --console=plain`): **PASS** (40s; freshly compiled `libappine.so` 14M `arm64-v8a` and packaged `app-debug.apk` 45M; `lintDebug` 0 issues; `testDebugUnitTest` 51/51 across 6 suites).
   - Stage 4 glibc workload surveys at `3d7b4f8a` (`DOCKER_CONTEXT=lima-linux612 scripts/survey`, cached stores `target/glibc/{ubuntu26-store,debian-store}`): **13/13 PASS** (exit 0, **0 internal errors**):
     - `glibc/ubuntu26-tools` (10s; matches native incl. `total 4` & `rows 0; columns 0`)
     - `glibc/debian-c` (13s), `debian-java` (2s), `debian-py` (39s), `debian-node` (28s), `debian-rust` (131s), `debian-sshd` (22s; `w -h` now succeeds cleanly vs prior baseline segfault), `debian-code` (3s), `debian-conda` (26s), `debian-delve` (12s), `debian-lldb` (6s), `debian-valgrind` (9s), `debian-chromium` (37s).
   - Stage 4 container workload surveys at `f3e3165b` on `DOCKER_CONTEXT=lima-linux612` (arm64 Linux `6.12.115+deb13.1-arm64`). Both batches and all ten suites exited 0 with **0 Appine internal errors**.
     - **Podman 5/5 PASS** on `target/survey/podman` (256.59 s wall time). `podman` 29 s, `podman-bridge` 169 s, `podman-overlay` 25 s, `podman-rootless` 23 s, `podman-rootless-overlay` 11 s.
     - **Docker 5/5 PASS** on `target/survey/docker` (331.45 s wall time). `docker` 5 s, `docker-bridge` 288 s, `docker-bridge-netfilter` 18 s, `docker-overlay` 7 s, `docker-rootless-overlay` 13 s.
     - The first `podman-rootless` run reused a cached image whose `/bb` lacked its file capability. Removing that single image on a copy of the store and rerunning the unchanged suite restored the native result (`/bb cap_net_raw=ep`, 32 s, exit 0). The recursive `chown` in `podman-rootless-overlay` cleared the rebuilt layer's capability again on that copy.
     - Bridge port-publishing and isolation probes matched the saved baselines. Rootless Podman's `slirp4netns` probe still lacks `/dev/net/tun`. The rootless Docker build substep still exits 1 with `driver not connecting`, as on native Linux (`80890885`).

5. **Post-CI follow-up, map audit fixes & gVisor expansion *(Done locally — `9c1d5dd7`, `44857822`, `7d5944a3`, `e82eaa8d`, `380ff224`, `cf6c168e`)*:**
   - **`9c1d5dd7` (`harness/diff`):** Enabled 35 newly passing gVisor syscall tests unlocked by Linux 6.12 across `gvisor-fs`, `gvisor-net`, `gvisor-devices`, `gvisor-sys-admin`, and `gvisor-syscalls` (5/5 PASS on both Tier 1 and Tier 0 on `lima-linux612`).
   - **`44857822` (`kernel/mount`, `kernel/vfs`, `kernel/cred`, `kernel/files`, `kernel/poll`, `kernel/mm`, `kernel/procfs`, `kernel/process`, `harness/diff`):** Closed five Linux 6.12 semantic gaps exposed by gVisor (`fsmount` locked-mount visibility deferral + `Phase::Reconfigure` reuse; `linkat(..., AT_EMPTY_PATH)` opener `f_cred` `LOOKUP_LINKAT_EMPTY` alignment; exact 8-byte `eventfd_write` `EINVAL`; `PR_SET_VMA_ANON_NAME` empty string vs `NULL` clear + `/dev/zero (deleted)` shared anonymous mapping label), enabled 5 newly passing CI-safe gVisor cases, and refreshed the five affected module maps (`appine-kernel` 792/792, 14/14 Tier 1 difftests, 3/3 Tier 0 gVisor suites).
   - **`7d5944a3` (`knowledge-loop`):** Distilled all 51 `.agents/decisions/` snapshots with pending Decision blocks through `44857822`.
   - **`e82eaa8d` (`knowledge-loop`):** Full-refreshed the five highest-drift kernel maps (`kernel/{mm,fileio,cgroup,sysctl,nft}`), losslessly condensed `kernel/{mount,fuse}` below 80% of the 46,080 B read budget (0/69 maps over 80%), and registered `syscall/mount/{context,query}.rs` and `ClipboardReads.kt` in `.agents/MODULES.md`.
   - **`380ff224` (`kernel/mm`, `kernel/fileio`, `kernel/fuse`, `kernel/cgroup`, `kernel/process`, `kernel/sysctl`, `kernel/ipc`, `kernel/netns`, `kernel/nft`):** Resolved 15 source bugs confirmed during the kernel map refresh, added focused regression unit tests, and refreshed all 13 affected module maps (`scripts/dev cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` 0 warnings, `cargo test --workspace` **1088/1088** including `appine-kernel` **820/820**).
   - **`cf6c168e` (`harness/diff`):** Enabled 124 additional passing gVisor syscall tests across `devices` (+69), `sys-admin` (+3), and `syscalls` (+52) in `tests/diff/gtest/gvisor.filters` (`gvisor-devices`, `gvisor-sys-admin`, `gvisor-syscalls` 3/3 PASS on both Tier 1 and Tier 0 on `lima-linux612`).

6. **Remaining verification follow-up:**
   - Re-run hosted CI (`ci.yml`, `android.yml`, and `full.yml`) to cover the post-`cc8723d9` kernel fixes (`44857822`, `380ff224`) and 164 newly enabled gVisor cases (`9c1d5dd7`, `44857822`, `cf6c168e`) against hosted runners (`ubuntu-24.04-arm` ~7.0 kernel and Android NDK clippy/APK).
   - Run Android instrumentation (`connectedAndroidTest`) after merge.

### Phase 3: Optional/Deferred `P3` & 6.13+ Guardrails *(Complete; Deferred Items Documented)*
- **Done:**
  - **`6fc665e4` (`kernel/vdso`):** Probed arm64 `6.12.115` `[vvar]` vs upstream `6.15+` page-2 RNG placement beyond the page-1 `SIGBUS` hole; kept `__kernel_getrandom` hidden and fixed `hide_others` to clear both `st_shndx` (`SHN_UNDEF`) and `st_value` (`0`) so `glibc 2.41+` skips hidden host vDSO symbols and falls back cleanly to `SYS_getrandom`.
  - **`9c358a3b` (`engine`, `harness/cli`):** Updated stale `"Linux 6.1"` comments across 14 files (`core/engine`, `.agents/maps/engine.md`, `hosts/cli/tests/rootfs_programs.rs`, `tests/guest/*.c`) while preserving `EXDEV`, `"core.sh.6.1"`, `linux612.c`, and all Table 1.4 guardrails.
  - **`3dbd72b8` / `ef32d35f` / `390d1d60`:** Implemented `PR_SET_VMA_ANON_NAME`, `store` nullable `inodes.btime_ns` + `STATX_BTIME`, and `NETSTAT_TCP` `TCPPLBRehash`/`TCPAO*`; confirmed `TAINT_FWCTL` (bit 19 `'J'`) is Linux 6.15 and omitted it.
- **Explicitly deferred:** Exposing `__kernel_getrandom` in `vdso.rs` + discontiguous `vvar` RNG page mapping (host 6.15+ layout coupling), and `FUSE_PASSTHROUGH` (`7.40`, backing-file I/O + mmap + stacking-depth plumbing).
- **Guardrails retained:** Keep all Table 1.4 `6.13+` items (including `TAINT_FWCTL` = 6.15, `overlay` `override_creds` = 6.15, post-6.12 `FUSE_DEV_IOC_CLONE` `EPERM`, and Linux 6.15 `loop` `LOOP_SET_BLOCK_SIZE` `> 4096`) explicitly gated out until a later kernel bump.

### Verification & Acceptance Gates
1. **Workspace Unit & Integration Suite (Tier 0 + Tier 1) & Android Cross-Compile *(Workspace PASS at `380ff224`; Android Gradle & NDK clippy PASS through `bf58b501`, re-check pending after `44857822`/`380ff224`)*:**
   At `380ff224` via `scripts/dev`: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings), and `cargo test --workspace` (**1088/1088**: `appine-kernel` 820/820, `appine-engine` 126/126, `appine-hal` 13/13, `appine-lockstep` 2/2, `appine-run` unit 1/1, `bench_programs` 1/1, `guest_programs` 51/51, `rootfs_programs` 74/74). Earlier integrated Phase 2/3 baseline (`3caca004` / `3d7b4f8a`) also verified `cargo ndk -t arm64-v8a --platform 30 clippy --release -p appine-android -p appine-kernel -- -D warnings` (**PASS, 0 warnings**) and `./android/gradlew -p android assembleDebug lintDebug testDebugUnitTest --console=plain` (**PASS**: `libappine.so` 14M `arm64-v8a`, `app-debug.apk` 45M, 0 lint issues, 51/51 unit tests across 6 suites).
2. **Differential Test Suite (`scripts/difftest`) *(Local suites passed through `cf6c168e`; hosted suites passed at `66ed0f15`, re-run pending after `9c1d5dd7`..`cf6c168e`)*:**
   All 11 new portable `*-612.sh` suites (`vfs-612`, `mount-612`, `unix-pidfd-syslog`, `pidfd-612`, `futex2-612`, `mm-612`, `memfd-noexec-612`, `p2-net-612`, `p2-ns-poll-612`, `p2-proc-mm-612`, `p2-fs-612`), all 29/29 new & affected suites rerun on `lima-linux612` at `3caca004`, all `starnix-*`, and all 10/10 `gvisor-*` suites pass, including the 164 newly enabled gVisor cases verified on Tier 1 and Tier 0 at `9c1d5dd7`, `44857822`, and `cf6c168e`.

   On 2026-11-30, Linux arm64 CI and all **13/13** full-suite jobs passed on `66ed0f15` (pre-rebase commit `3bc8bfa3c09108e39efff659b1e463ede7a0451b`). The ten differential shards reported **130/130 cases passed**. [CI run 46376801458](https://github.com/mthli/appine/actions/runs/46376801458) · [Full run 46376802534](https://github.com/mthli/appine/actions/runs/46376802534)

   - `core-1` passed `memfd-noexec-612`, `p2-fs-612`, `p2-ns-poll-612`, `pidfd-612`, `compat3`, `cgroup` and `cgroup-limits`. [Core 1 job log](https://github.com/mthli/appine/actions/runs/46376802534/job/141706861789)
   - `core-2` passed `compat6` and `cgroup-tree`. [Core 2 job log](https://github.com/mthli/appine/actions/runs/46376802534/job/141706861907)
   - Android APK passed on parent `bf58b501` (pre-rebase commit `435d4d9a48bea907ad8a42605a42c38f807e1918`). The four difftest script changes fell outside the Android workflow's path filters. [Android run 46371892461](https://github.com/mthli/appine/actions/runs/46371892461)

3. **LTP Suite (`scripts/ltp`) *(All Wave 1 + Wave 2 `6.2`–`6.12` targets green at `6962ba38`)*:**
   Baseline full LTP `20260930` at `6db5a362` recorded 1128 PASS / 348 CONF / 74 FAIL / 0 TIMEOUT / 0 BUG / 2 SKIP (65 pre-existing/expected FAILs, zero regressions). Targeted Wave 1 + Wave 2 rerun (`mmap22|lsm_.*|statmount0[1-9]|listmount0[1-4]|fsconfig0[1-3]|fspick0[1-2]|epoll_ctl06`) at `6962ba38` verified **21 PASS / 5 CONF / 0 FAIL / 0 BROKEN**: all 8 Phase 1 `mount`/`poll` bugs (`statmount08`, `listmount02..04`, `fsconfig01..02`, `fspick01`, `epoll_ctl06`), `mmap22` (`MAP_DROPPABLE` reclaim), and `lsm_list_modules01` now **PASS**, while `lsm_list_modules02`, `lsm_get_self_attr01..03`, and `lsm_set_self_attr01` legitimately **CONF** (`/sys/kernel/security/lsm` not present / capability-only stack).
4. **Workload Surveys & Android Instrumentation (23/23 Stage 4 surveys PASS, device instrumentation pending)**
   On `lima-linux612`, all 13 glibc surveys passed at `3d7b4f8a` and all 10 container surveys passed at `f3e3165b` (5 Podman, 5 Docker), with **0 Appine internal errors** across both revisions. Android `connectedAndroidTest` remains open for `hal::memfd` on Android 15/16, including 16 KiB page devices where available.

---

## 6. Authoritative Linux 6.12 References

- **Release Changelogs (`6.2`–`6.12`):**
  - `https://kernelnewbies.org/Linux_6.2` through `https://kernelnewbies.org/Linux_6.12`
- **Linux `v6.12` Source & UAPI Headers (`elixir.bootlin.com/linux/v6.12`):**
  - Syscall numbers: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/asm-generic/unistd.h`
  - Mount & `statmount`/`listmount`: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/mount.h`
  - `fcntl`, `F_DUPFD_QUERY`, `F_CREATED_QUERY`, `AT_HANDLE_MNT_ID_UNIQUE`: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/fcntl.h`
  - `fs` ioctls (`PROCMAP_QUERY`, `PAGEMAP_SCAN`): `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/fs.h`
  - `nsfs` & `pidfd` ioctls/flags: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/nsfs.h`, `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/pidfd.h`, `https://elixir.bootlin.com/linux/v6.12/source/fs/pidfs.c`
  - `futex2`, `prctl`, `mman` (`MAP_DROPPABLE`), `eventpoll`, `stat`, `lsm`, `bpf`, `fuse`, `sched`, `ioprio`, `memfd`, `membarrier`: `https://elixir.bootlin.com/linux/v6.12/source/include/uapi/linux/{futex,prctl,mman,eventpoll,stat,lsm,bpf,fuse,sched,ioprio,memfd,membarrier}.h`
  - Arm64 `hwcap` & `cpuinfo`: `https://elixir.bootlin.com/linux/v6.12/source/arch/arm64/include/uapi/asm/hwcap.h`, `https://elixir.bootlin.com/linux/v6.12/source/arch/arm64/kernel/cpuinfo.c`, `https://elixir.bootlin.com/linux/v6.12/source/arch/arm64/kernel/cpufeature.c`
  - Core subsystems (`v6.12`): `mm/{mseal,mmap,filemap,memcontrol,shmem,oom_kill}.c`, `fs/{eventpoll,timerfd,signalfd,proc/task_mmu,proc/meminfo,fuse/dev}.c`, `kernel/{panic,printk/printk,cgroup/cgroup}.c`, `ipc/{ipc_sysctl,mq_sysctl}.c`, `net/{core/dev,ipv4/route,ipv4/sysctl_net_ipv4,ipv6/addrconf}.c`, `drivers/{tty/tty_io,block/loop}.c`
- **Kernel Documentation & Man Pages:**
  - `https://www.kernel.org/doc/html/v6.12/arch/arm64/elf_hwcaps.html`
  - `https://www.kernel.org/doc/html/v6.12/admin-guide/cgroup-v2.html`
  - `https://docs.kernel.org/admin-guide/sysctl/vm.html`, `https://docs.kernel.org/scheduler/sched-ext.html`
  - `https://www.kernel.org/doc/html/v6.12/networking/{tcp_ao,devmem}.html`
  - `https://man7.org/linux/man-pages/man2/{statmount,listmount,mseal,cachestat,fchmodat,prctl,pidfd_open,move_mount,statx,ioctl_pagemap_scan,ioctl_eventpoll,TIOCSTI}.2.html` (and `.2const` / `.5` / `.7`: `tmpfs.5`, `core.5`, `unix.7`, `landlock.7`)
  - `https://landlock.io` (Landlock ABI v1–v6 reference) and `https://lwn.net` (`vgetrandom`, `mseal`, `F_CREATED_QUERY`, `syslog` `CAP_SYS_ADMIN` removal)
