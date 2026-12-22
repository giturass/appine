# Appine vs. PRoot Performance Benchmark (Route A: ARM64 Linux)

> **Date**: 2026-12-13
> **Branch / Appine revision**: `develop` at `cde1581f` (release build)
> **Harness**: `scripts/bench-proot` + `tests/bench/proot/{Dockerfile,run.py,sysbench.c,timed.c}`
> **Raw data**: `target/proot-bench/results.json`

## Executive Summary

Appine (same-ISA Tier 1 DBT + in-process user-space kernel + SQLite-backed inode store) and PRoot 5.4.0 (native CPU execution + `seccomp mode 2` / `ptrace` syscall interception) sit on **opposite sides of the compute vs. syscall/filesystem trade-off**:

| Workload Category | Native | Appine (Tier 1) | PRoot 5.4.0 (seccomp) | PRoot 5.4.0 (`-l`, link2symlink) | Winner |
|---|---:|---:|---:|---:|---|
| **Pure CPU & Compute** (9 tests, geomean) | 1.00× | 1.63× | 1.06× | **1.05×** | **PRoot (~1.5× faster)** |
| **Syscalls & Process Spawning** (9 tests, geomean) | 1.00× | **0.73×** | 4.57× | 4.70× | **Appine (~6.3× faster)** |
| **Filesystem, Trees & Git** (8 tests, geomean) | 1.00× | **1.72×** | 7.44× | 8.43× | **Appine (~4.3× faster; 10–34× on `tar`/`git`/`find`)** |
| **Compute-Heavy Dev Builds** (7 tests, geomean) | 1.00× | 2.53× | **1.14×** | 1.14× | **PRoot (~2.2× faster)** |
| **Cold Process Startup** (3 tests, geomean) | 1.00× | 12.52× | 2.60× | **2.43×** | **PRoot (~4.8× faster)** |

**Key takeaways:**
1. **PRoot wins on pure CPU and compute-dominated compilation (`gcc`, `sqlite`, `lua`, `gzip`, `node`, `java`)** by **1.5×–2.9×**, because guest instructions execute natively on the ARM64 CPU while `seccomp mode 2` bypasses non-path syscalls. Tight ALU/table-lookup loops (`bench-sha256`, `bench-crc32`) are near native parity (`1.04×`).
2. **Appine wins decisively on syscall-heavy, path-heavy, shell-spawning, and file-tree workloads** — often by **4× to 319×** (`sys-stat` **319×**, `find /usr` **33.9×**, `git status` **22.3×**, `sys-open-close` **17.3×**, `tar + cp -r + rm -rf` **10.4×**, shell spawning **4.3×**). Even with `seccomp mode 2`, PRoot must trap every path-bearing syscall via `ptrace`, causing tens to hundreds of thousands of voluntary context switches.
3. **Appine beats native Linux on fast-path syscalls, pipes, CoW fork, and in-session shell spawning** (`sys-getpid` **0.34×**, `sys-clock` **0.45×**, `sys-pipe-rw` **0.49×**, `sys-stat` **0.50×**, `sys-fork-cow` **0.54×**, `sh-spawn-100` **0.87×**), because fast-path syscalls, lock-free `stat` cache hits, and in-process pipe/process operations never cross the EL0→EL1 kernel boundary.
4. **Compatibility advantages observed**: Upstream PRoot 5.4.0 failed `go build` (Go 1.26.9 `vfork` + `exec` returned `ENOENT` on `compile`/`asm`) and crashed with `SIGBUS` on freestanding ELF binaries containing a `FileSiz=0` `.bss`-only `PT_LOAD` segment; Appine ran both cleanly.

---

## Testbed & Methodology

- **Host VM**: Linux `6.8.0-117-generic` `aarch64`, 8 vCPUs (Apple Silicon host, `CPU implementer: 0x61`), Docker container with `--privileged --ulimit nice=40:40`.
- **Storage**: Dedicated VM-local Docker volume `appine-proot-bench` (`/bench`, ext4 — not macOS virtiofs).
- **Identical Rootfs**: Exported once from `appine-difftest:latest` (Alpine 3.24 with `gcc`, `musl-dev`, `git`, `python3`, `lua5.4`, `nodejs`, `go 1.26.9`, `openjdk21-jdk`, `sqlite3`, `busybox`) plus `/benchdata` (static benchmark binaries, 14 real C source files from `core/engine/src/c/` totaling 16,231 LOC, an 890-file git repository, a 16 MiB semi-compressible binary blob, and benchmark scripts). Imported into `/bench/appine` and extracted to `/bench/rootfs` from the exact same tarball.
- **Measured Configurations**:
  - `native`: `chroot /bench/rootfs` (1.00× baseline on the same kernel and filesystem).
  - `appine`: `target/linux-arm64/release/appine-run --tier 1 --rootfs /bench/appine`.
  - `proot`: Static Alpine PRoot `5.4.0` (`process_vm = yes, seccomp_filter = yes`, verified `ptrace acceleration (seccomp mode 2) enabled`), invoked with `-r /bench/rootfs -0 -b /dev -b /proc -b /sys -w /`.
  - `proot-l`: Same as `proot` plus `-l` (`--link2symlink`), reflecting Android/Termux `proot-distro` requirements where hard links are forbidden.
  - `proot-noseccomp`: Same as `proot` with `PROOT_NO_SECCOMP=1` (measured on `sysbench` to quantify the impact of seccomp filtering).
- **Warm vs. Cold**: Group 0 alternates fresh host invocations (`5` runs). Groups 1–4 run inside a single session (`1` warmup + `3` or `5` measured runs) via a static C `CLOCK_MONOTONIC` harness (`/benchdata/bin/timed` or internal clocks in `sysbench`/`fsbench`), verifying byte-for-byte identical stdout hashes against `native`. Medians are reported.

---

## Detailed Results

### Group 0: Cold Start (Fresh Host Process per Run)

| Benchmark | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Comparison |
|---|---:|---:|---:|---:|---|
| `cold-true` (`/bin/true`) | 0.6 ms | 13.6 ms (23.01×) | 2.0 ms (3.42×) | 1.9 ms (3.17×) | PRoot 6.7× faster |
| `cold-sh` (`/bin/sh -c 'echo ok'`) | 0.6 ms | 12.6 ms (22.89×) | 2.1 ms (3.84×) | 1.9 ms (3.50×) | PRoot 6.0× faster |
| `cold-node` (`node -e 'console.log(1+1)'`) | 32.5 ms | 121.0 ms (3.73×) | 43.7 ms (1.34×) | 42.1 ms (1.30×) | PRoot 2.8× faster |
| **Geomean** | **1.00×** | **12.52×** | **2.60×** | **2.43×** | **PRoot 4.8× faster** |

*Note*: Appine's ~13 ms cold floor is paid once per `appine-run` startup (opening the SQLite store and initializing the kernel and Tier 1 cache). On Android, the app is a single persistent process, so in-session latency (Groups 1–4) reflects normal usage.

---

### Group 1: Pure CPU & Compute (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Comparison |
|---|---|---:|---:|---:|---:|---|
| `bench-sha256` | 32-bit ALU (`4000` rounds) | 297.8 ms | 309.1 ms (1.04×) | 301.0 ms (1.01×) | 297.7 ms (1.00×) | PRoot 1.03× faster |
| `bench-lz` | Loads, stores, branches (`160`) | 239.6 ms | 458.6 ms (1.91×) | 245.3 ms (1.02×) | 246.0 ms (1.03×) | PRoot 1.87× faster |
| `bench-sort` | Unpredictable branches (`24`) | 321.9 ms | 480.1 ms (1.49×) | 314.5 ms (0.98×) | 326.2 ms (1.01×) | PRoot 1.53× faster |
| `bench-crc32` | Table lookups (`2000`) | 316.8 ms | 329.6 ms (1.04×) | 324.7 ms (1.03×) | 318.4 ms (1.01×) | PRoot 1.02× faster |
| `bench-vm` | Indirect branches (`8M`) | 297.5 ms | 537.4 ms (1.81×) | 301.4 ms (1.01×) | 298.4 ms (1.00×) | PRoot 1.78× faster |
| `gzip-16m` | `busybox gzip -c` (16 MiB) | 122.2 ms | 216.6 ms (1.77×) | 121.3 ms (0.99×) | 121.6 ms (0.99×) | PRoot 1.79× faster |
| `python-loop` | Python 3 sieve + JSON | 34.4 ms | 74.8 ms (2.17×) | 45.6 ms (1.33×) | 45.1 ms (1.31×) | PRoot 1.64× faster |
| `lua-loop` | Lua 5.4 sieve + `table.sort` | 72.9 ms | 141.3 ms (1.94×) | 73.0 ms (1.00×) | 74.0 ms (1.02×) | PRoot 1.94× faster |
| `node-compute` | V8 JIT sieve + JSON | 63.6 ms | 125.5 ms (1.97×) | 74.9 ms (1.18×) | 72.1 ms (1.13×) | PRoot 1.67× faster |
| **Geomean** | | **1.00×** | **1.63×** | **1.06×** | **1.05×** | **PRoot 1.54× faster** |

*Compatibility note*: The freestanding `bench-*` programs originally failed under PRoot 5.4.0 with `SIGBUS` due to PRoot's ELF loader mishandling a `FileSiz=0` `.bss`-only `PT_LOAD` segment; adding a 4-byte initialized `.data` pad and `-Wl,-z,max-page-size=4096` resolved the PRoot crash without making `.text` writable. Standalone `appine-bench --skip-tier0 --runs 3` on the same revision measured a `1.41×` geometric mean across the 5 integer benchmarks (`sha256` `1.05×`, `lz` `1.89×`, `sort` `1.49×`, `crc32` `1.02×`, `vm` `1.83×`).

---

### Group 2: Syscalls & Process Spawning (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | PRoot (no seccomp) | Appine vs. PRoot |
|---|---|---:|---:|---:|---:|---:|---|
| `sys-getpid` | 200k raw `SYS_getpid` | 25.7 ms | **8.8 ms (0.34×)** | 29.6 ms (1.15×) | 29.9 ms (1.16×) | 8735.4 ms (340.0×) | **Appine 3.36× faster** |
| `sys-clock` | 200k raw `clock_gettime` | 32.6 ms | **14.7 ms (0.45×)** | 36.6 ms (1.12×) | 37.3 ms (1.14×) | 8932.1 ms (273.8×) | **Appine 2.49× faster** |
| `sys-stat` | 50k `fstatat` | 18.7 ms | **9.3 ms (0.50×)** | 2959.2 ms (158.3×) | 3159.1 ms (169.0×) | 2903.4 ms (155.3×) | **Appine 318.8× faster** |
| `sys-open-close` | 20k `openat` + `close` | 13.1 ms | **36.3 ms (2.77×)** | 626.2 ms (47.8×) | 654.4 ms (50.0×) | 1587.4 ms (121.3×) | **Appine 17.3× faster** |
| `sys-pipe-rw` | 50k 64 B pipe write+read | 18.9 ms | **9.3 ms (0.49×)** | 21.0 ms (1.11×) | 21.2 ms (1.12×) | 4488.4 ms (237.3×) | **Appine 2.27× faster** |
| `sys-spawn` | 200× `posix_spawn(/bin/true)` | 27.7 ms | **28.4 ms (1.03×)** | 112.7 ms (4.07×) | 129.2 ms (4.66×) | 283.4 ms (10.2×) | **Appine 3.97× faster** |
| `sys-fork-cow` | 100× `fork` (16 MiB dirty) | 21.2 ms | **11.5 ms (0.54×)** | 29.1 ms (1.37×) | 29.4 ms (1.39×) | 58.2 ms (2.7×) | **Appine 2.53× faster** |
| `sh-spawn-100` | 100× `/bin/true` in `sh` | 19.9 ms | **17.3 ms (0.87×)** | 74.4 ms (3.74×) | 73.2 ms (3.68×) | — | **Appine 4.29× faster** |
| `sh-pipe-50` | 50× `cat /etc/services \| wc -l` | 19.8 ms | **23.3 ms (1.18×)** | 75.5 ms (3.81×) | 74.5 ms (3.76×) | — | **Appine 3.24× faster** |
| **Geomean** | | **1.00×** | **0.73×** | **4.57×** | **4.70×** | — | **Appine 6.26× faster** |

---

### Group 3: Filesystem, Directory Trees & Git (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Appine vs. PRoot |
|---|---|---:|---:|---:|---:|---|
| `fsbench-create` | Create 500× 4 KiB files | 4.0 ms | **10.0 ms (2.50×)** | 18.0 ms (4.50×) | 26.0 ms (6.50×) | **Appine 1.80× faster** (2.6× vs `-l`) |
| `fsbench-replace` | 500× temp write + `rename` | 12.0 ms | **30.0 ms (2.50×)** | 73.0 ms (6.08×) | 74.0 ms (6.17×) | **Appine 2.43× faster** |
| `fsbench-fsync` | 500× write + `fsync` | 125.0 ms | 304.0 ms (2.43×) | **132.0 ms (1.06×)** | 133.0 ms (1.06×) | PRoot 2.30× faster |
| `fsbench-rm` | Unlink 1000 files | 7.0 ms | **8.0 ms (1.14×)** | 36.0 ms (5.14×) | 58.0 ms (8.29×) | **Appine 4.50× faster** (7.3× vs `-l`) |
| `find-usr` | `find /usr -type f \| wc -l` | 25.2 ms | **26.0 ms (1.03×)** | 881.2 ms (34.94×) | 856.1 ms (33.94×) | **Appine 33.9× faster** |
| `tar-cp-rm` | `tar cf+xf`, `cp -r`, `rm -rf` (890 files) | 140.4 ms | **307.9 ms (2.19×)** | 3201.6 ms (22.80×) | 3437.7 ms (24.49×) | **Appine 10.4× faster** |
| `git-status` | `git status` (890-file repo) | 2.4 ms | **3.8 ms (1.57×)** | 84.9 ms (35.06×) | 88.7 ms (36.64×) | **Appine 22.3× faster** |
| `git-grep` | `git grep -c "fn "` (890-file repo) | 21.1 ms | **26.6 ms (1.26×)** | 48.0 ms (2.27×) | 50.0 ms (2.37×) | **Appine 1.81× faster** |
| **Geomean** | | **1.00×** | **1.72×** | **7.44×** | **8.43×** | **Appine 4.33× faster** |

*Note on `fsbench-fsync`*: `seccomp` bypasses `fsync`, keeping PRoot at ~1.06× native, while Appine (`2.43×`) flushes both the backing object file and the SQLite WAL for crash consistency.

---

### Group 4: Real-World Mixed Developer Workloads (Warm Session)

| Benchmark | Workload | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) | Comparison |
|---|---|---:|---:|---:|---:|---|
| `gcc-compile-j1` | `gcc -O2 -c` 14 C files (16k LOC), serial | 6933.4 ms | 19292.0 ms (2.78×) | 7413.2 ms (1.07×) | **7185.1 ms (1.04×)** | PRoot 2.60× faster |
| `gcc-compile-j4` | Same, `xargs -P4` | 1996.0 ms | 5544.3 ms (2.78×) | **2043.4 ms (1.02×)** | 2054.4 ms (1.03×) | PRoot 2.71× faster |
| `gcc-compile-j8` | Same, `xargs -P8` | 1919.7 ms | 5673.5 ms (2.96×) | 1958.4 ms (1.02×) | **1947.4 ms (1.01×)** | PRoot 2.90× faster |
| `go-build` | Cold `go build` (`net/http`, `json`, `sha256`) | 3864.5 ms | **10200.3 ms (2.64×)** | **ERR** (`ENOENT`) | **ERR** (`ENOENT`) | **Appine only** |
| `node-startup` | `node -e 'console.log(1+1)'` | 33.4 ms | 63.5 ms (1.90×) | **40.7 ms (1.22×)** | 41.0 ms (1.23×) | PRoot 1.56× faster |
| `sqlite-mem` | SQLite 15k rows + index + queries (`:memory:`) | 15.2 ms | 35.7 ms (2.34×) | **16.7 ms (1.10×)** | 16.9 ms (1.11×) | PRoot 2.14× faster |
| `sqlite-file` | Same, file-backed DB | 20.1 ms | 43.8 ms (2.18×) | 24.9 ms (1.23×) | **24.7 ms (1.23×)** | PRoot 1.76× faster |
| `java-startup` | OpenJDK 21 `Hello` | 25.6 ms | 72.9 ms (2.85×) | 34.9 ms (1.36×) | **34.7 ms (1.35×)** | PRoot 2.09× faster |
| **Geomean (excl. `go-build`)** | | **1.00×** | **2.53×** | **1.14×** | **1.14×** | **PRoot 2.22× faster** |

*`go-build` failure analysis*: Under upstream PRoot 5.4.0 (both with and without seccomp), Go 1.26.9's `go build` fails when spawning `/usr/lib/go/pkg/tool/linux_arm64/compile` and `asm` (`no such file or directory`), even though invoking `compile -V` directly under PRoot succeeds. This stems from Go's `vfork` + child stack handling colliding with PRoot's stack-based path rewriting.

---

### Group 5: Host Resource Usage & Attribution (`GNU /usr/bin/time -v` + `--stats`)

| Workload | Metric | Native | Appine (Tier 1) | PRoot (seccomp) | PRoot (`-l`) |
|---|---|---:|---:|---:|---:|
| `bench-lz` | User / Sys CPU | 0.24s / 0.00s | 0.46s / 0.00s | 0.24s / 0.00s | 0.24s / 0.00s |
| | Voluntary CS / Max RSS\* | 1 / 1.2 MB | 112 / 9.8 MB | 45 / 0.8 MB | 45 / 0.8 MB |
| `sys-stat` (50k) | User / Sys CPU | 0.00s / 0.01s | 0.00s / 0.00s | 0.35s / 1.50s | 0.36s / 1.63s |
| | Voluntary CS / Max RSS\* | 1 / 1.2 MB | 83 / 9.9 MB | **200,040** / 0.8 MB | **200,036** / 0.8 MB |
| `tar-cp-rm` | User / Sys CPU | 0.01s / 0.12s | 0.21s / 0.17s | 0.40s / 1.83s | 0.44s / 2.00s |
| | Voluntary CS / Max RSS\* | 13 / 1.2 MB | 270 / 17.7 MB | **162,139** / 1.1 MB | **174,917** / 1.0 MB |
| `gcc-compile-j4` | User / Sys CPU | 5.82s / 1.60s | 19.90s / 1.69s | 5.81s / 1.76s | 5.57s / 1.64s |
| | Voluntary CS / Max RSS\* | 177 / 110.7 MB\* | 26,776 / 359.6 MB\* | 13,799 / 111.0 MB\* | 13,651 / 110.5 MB\* |
| `git-status` (20×) | User / Sys CPU | 0.01s / 0.03s | 0.06s / 0.01s | 0.22s / 0.83s | 0.21s / 0.90s |
| | Voluntary CS / Max RSS\* | 41 / 3.4 MB | 199 / 23.5 MB | **93,399** / 3.4 MB | **93,438** / 3.4 MB |

*\*RSS caveat*: Linux `getrusage(RUSAGE_CHILDREN)` reports the maximum RSS of the **single largest child process**, not the aggregate across concurrent children. On `gcc-compile-j4`, Appine's `359.6 MB` is the **combined** peak RSS of all 4 parallel `gcc` processes plus Appine's code cache and SQLite store inside one host process, whereas Native (`110.7 MB`) and PRoot (`111.0 MB`) only report the peak of a single `gcc` worker. On single-process workloads (`bench-lz`), Appine carries an ~8–9 MB baseline overhead for the runtime, code cache, and store.

**Why each side behaves this way:**
- **PRoot's bottleneck**: Every path-bearing syscall triggers `ptrace` entry/exit stops (`~4` voluntary context switches per `stat()` → `200,040` switches for 50k `stat` calls, burning `1.50s` kernel + `0.35s` tracer user CPU vs `<0.01s` total in Appine). Adding `-l` (`--link2symlink`) adds extra `lstat`/symlink checks on `unlink`/`stat`, worsening `fsbench-rm` from `5.1×` to `8.3×`.
- **Appine's bottleneck**: `appine-run --stats` shows `0.0%` Tier 0 fallback on `bench-lz`, `python-loop`, and `git-status`, confirming the `1.6×–3.0×` compute slowdown comes almost entirely from **inline soft-MMU TLB checks** (`28.0%` of translated guest instructions in `python-loop` are inline memory operations, with `10.6%` sharing grouped checks, alongside fast loops and trace hoisting) and branch/indirect-jump dispatch overhead.

---

## Implications for Real Android Devices (Route B)

Route A was measured on an Apple Silicon VM (`aarch64` Linux 6.8). On real Android phones, two opposing shifts apply:
1. **Narrower mobile cores (Cortex-A715/A720/X3/X4)** widen Appine's DBT/soft-MMU compute slowdown slightly compared to Apple Silicon (for example, earlier `appine-bench` measurements were `1.85×` on Apple Silicon vs `2.37×` on Neoverse N2 in `docs/milestones.md`; the current revision measures `1.41×` on Apple Silicon).
2. **Android kernel & runtime environment** hurts PRoot significantly more than Linux Docker:
   - Mandatory `--link2symlink` and SELinux path checks amplify PRoot's filesystem/package-manager penalty.
   - big.LITTLE scheduling frequently places PRoot's tracer and tracee on different clusters, magnifying every `ptrace` context-switch round trip.
   - Android's **Phantom Process Killer** (default 32 child-process cap) threatens multi-process workloads (`make -j8`, `npm`, `cargo`, Docker/Podman) under PRoot, whereas Appine remains a single host process.

---

## Reproducing

```sh
scripts/dev cargo build --release -p appine-run -p appine-bench
scripts/bench-proot                    # full suite (~10–15 min)
scripts/bench-proot --quick            # reduced iterations (~4–5 min)
scripts/bench-proot --only filesystem  # single category
```
