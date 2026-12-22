# Development

## Build the Android app

Install the required Android, Rust, and Zig toolchains listed in the
[Android build guide](../android/README.md#building), then fetch the build
inputs from the repository root and install a debug build on a connected ARM64
device or emulator:

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked
scripts/fetch-rootfs
scripts/fetch-ghostty
scripts/fetch-virglrenderer
cd android
./gradlew installDebug
```

Run `./gradlew connectedDebugAndroidTest` from `android/` for the
instrumentation tests. See the [Android build guide](../android/README.md#building)
for exact SDK/NDK/CMake/Zig versions, Android Studio setup, release builds,
open-source license notices, and device test flags.

## Build and test the runtime

The primary development host is ARM64 Linux (`rust-toolchain.toml` pins the Rust
toolchain). On macOS, start a Docker-compatible runtime such as Colima,
OrbStack, or Docker Desktop. From the repository root, `scripts/dev` runs each
command in the project's ARM64 Linux container.

```sh
scripts/fetch-rootfs
scripts/dev cargo test --workspace
```

The workspace tests cover the CPU engine, user-space kernel, pure-Rust Wayland
compositor (including deterministic wire/stateful fuzzing), guest programs,
rootfs integration, benchmarks, and virtual ALSA audio.

- The C guest programs in `tests/guest` use `musl-gcc` from `musl-tools`
  (included in the `scripts/dev` container). Without it, or without the Alpine
  minirootfs tarball from `scripts/fetch-rootfs`, those integration tests skip
  with a message unless `APPINE_REQUIRE_MUSL=1` or `APPINE_REQUIRE_ROOTFS=1` is
  set.
- Tests that require internet access run only with `APPINE_NETWORK_TESTS=1`.

## Run guest programs and shells

`appine-run` runs unmodified ARM64 Linux binaries directly from the host (static
binaries with no rootfs) or inside an inode store (`--rootfs`). It defaults to
`--tier 0` (interpreter); pass `--tier 1` for the dynamic binary translator.

Build and run the assembly example in `tests/guest/hello.S`:

```sh
scripts/dev sh -c 'cc -nostdlib -static -no-pie -o /tmp/hello tests/guest/hello.S &&
                   cargo run -q -p appine-run -- --tier 1 /tmp/hello'
```

Import the Alpine minirootfs into a store and run commands in it:

```sh
scripts/fetch-rootfs # downloads and verifies target/rootfs/alpine-minirootfs-*.tar.gz
scripts/dev sh -c 'cargo build -q -p appine-run && run=target/linux-arm64/debug/appine-run &&
                   $run --rootfs target/store --import target/rootfs/alpine-minirootfs-*.tar.gz &&
                   $run --tier 1 --rootfs target/store /bin/busybox ls -l / &&
                   $run --tier 1 --rootfs target/store --env PATH=/bin:/usr/bin /bin/sh -c "ls / | wc -l"'
```

When stdin and stdout are both terminals, `appine-run` gives the guest an
in-process PTY (`--pty` / `--no-pty` override this). The interactive login shell
below supports job control (`Ctrl-C`, `Ctrl-Z`, `fg`) and full-screen programs
such as `vi` and `top`:

```sh
scripts/dev target/linux-arm64/debug/appine-run --tier 1 --rootfs target/store \
    --env TERM=xterm-256color --env HOME=/root /bin/sh -l
```

The guest shares the host's network, so `apk` and `git` work. It sees only the
environment variables passed with `--env`. If the host requires a proxy, pass
its settings through:

```sh
scripts/dev sh -c 'target/linux-arm64/debug/appine-run --tier 1 --rootfs target/store \
    --env PATH=/usr/sbin:/usr/bin:/sbin:/bin --env HOME=/root \
    --env http_proxy=$http_proxy --env https_proxy=$https_proxy \
    /bin/sh -c "apk update && apk add git python3"'
```

To export a store as a backup tarball:

```sh
scripts/dev target/linux-arm64/debug/appine-run --rootfs target/store --export target/backup.tar.gz
```

## Compatibility test suites

### Compare Appine with native Linux (`difftest`)

`scripts/difftest` runs each case in `tests/diff/<name>.sh` in both Appine and a
native ARM64 Docker container (without Docker's seccomp profile, which alters
some syscalls such as `clone3` and `pidfd_getfd`), then compares the combined
output and exit status.

Run these commands on the host. On macOS, `scripts/difftest` invokes
`scripts/dev` automatically and runs 4 lanes in parallel by default (`-j`).

```sh
scripts/fetch-rootfs
scripts/dev cargo build --release -p appine-run
scripts/difftest              # all cases on Tier 1
scripts/difftest -t 0 signals # one case on the interpreter
scripts/difftest -R           # rerun failed cases alone to separate flaky ones
```

The first run needs internet access: it creates `target/difftest/store` from the
minirootfs, installs the test packages (Python 3, GCC, Lua, SQLite, Go, Node.js,
OpenJDK 21, FUSE tools, strace, GDB, and more), exports the store from Appine,
and imports it as the `appine-difftest` Docker image so both sides run identical
files. If you install extra packages into an existing store or delete it to
rebuild, pass `-r` to re-export the image and recreate parallel lane clones.

### Starnix and gVisor syscall suites

The `starnix-*` and `gvisor-*` differential cases report `SKIP` until their
static test binaries are built:

```sh
scripts/build-starnix-tests # builds target/starnix-tests/starnix-tests-*.tar
scripts/build-gvisor-tests  # builds target/gvisor-tests/gvisor-tests-*.tar
```

Once built, `scripts/difftest` automatically installs the tarballs into its
store and re-exports the `appine-difftest` image when their versions change.

### Linux Test Project syscall tests (`ltp`)

Build the [Linux Test Project](https://github.com/linux-test-project/ltp)
syscall tests in an ARM64 Alpine container, then run them. `scripts/ltp` starts
a fresh `appine-run` process per test and builds the release `appine-run` binary
automatically unless `APPINE_RUN` is set.

```sh
scripts/build-ltp                        # builds target/ltp/ltp-<version>.tar (needs Docker)
scripts/dev scripts/ltp -j 8             # all syscall tests; results in target/ltp/results.txt
scripts/dev scripts/ltp 'fcntl.*|mmap.*' # only tests whose name matches
```

### Wayland conformance, real clients, and extended fuzzing

- **WLCS conformance suite**: `scripts/build-wlcs` builds pinned Canonical WLCS
  (`target/wlcs/wlcs-<commit12>/`) in Docker; `scripts/wlcs` runs the curated
  suite in `tests/wlcs/wlcs.filters` (auto-dispatching via `scripts/dev` off
  ARM64 Linux). Pass `--list`, `--all`, or a GoogleTest filter to run subsets.
- **Headless real Wayland/Xwayland clients**: runs real Alpine clients
  (`weston-simple-shm`, `wl-copy`/`wl-paste`, `foot`, and rootful `Xwayland`)
  against `appine-kernel` + `appine-wayland` using a cached store under
  `target/wayland-apps/store`:

  ```sh
  scripts/dev env APPINE_REQUIRE_WAYLAND_APPS=1 \
      cargo test -p appine-run --test wayland_apps -- --nocapture
  ```

- **Extended compositor fuzzing**: override the default CI seed/step budget with
  `APPINE_WAYLAND_FUZZ_SEED` and `APPINE_WAYLAND_FUZZ_STEPS`:

  ```sh
  scripts/dev env APPINE_WAYLAND_FUZZ_SEED=0x5eedcafe12345678 \
      APPINE_WAYLAND_FUZZ_STEPS=20000 \
      cargo test -p appine-wayland --test fuzz -- --nocapture
  ```

### Workload surveys and power-loss tests

- `scripts/survey [-t tier] [-s store] [-n image] [workload…]` runs larger
  real-world scripts under `tests/survey/` with `APPINE_LOG=1` and summarizes
  exit codes, internal errors, and unimplemented syscall/stub hits in
  `target/survey/`.
- `tests/crash/crash.sh <appine|native> <power|kill> [runs] [binary]` tests
  inode store integrity after simulated power loss (`dm-flakey`) or process
  kills; run it as root inside the Linux VM (for example via `colima ssh -- sudo sh …`).

## Benchmarks, tracing, and profiling

### Instruction lockstep and microbenchmarks

Run `appine-lockstep` for extended instruction-by-instruction comparison against
native execution, and `appine-bench` to compare Tier 0 and Tier 1 against native
execution on freestanding workloads:

```sh
scripts/dev cargo run --release -p appine-lockstep -- --iterations 1000000
scripts/dev sh -c 'cargo build --release -p appine-run -p appine-bench &&
                   target/linux-arm64/release/appine-bench'
```

### PRoot comparison benchmark

`scripts/bench-proot` reproduces the native vs. Appine (Tier 1) vs. PRoot 5.4.0
comparison reported in [proot-benchmark.md](proot-benchmark.md). It requires a
release `appine-run` binary and the `appine-difftest:latest` Docker image (built
by `scripts/difftest`).

```sh
scripts/bench-proot                  # full benchmark suite; JSON in target/proot-bench/results.json
scripts/bench-proot --quick          # shorter run
scripts/bench-proot --only developer # one benchmark group
```

### Tracing and profiling

- `APPINE_STRACE=1`: prints each syscall with its arguments and return value
  (also routes fast-path syscalls through the BKL).
- `APPINE_LOG=1`: enables kernel diagnostic logging (including unimplemented
  syscalls and stub paths).
- `APPINE_PERF_MAP=1`: tells Tier 1 to write `/tmp/perf-<pid>.map` so
  `perf record` / `perf report` can attribute samples in translated code to
  guest addresses (`g_<pc>`).
- `--stats`: prints how many blocks the translator compiled and why translated
  code exited. `tier 0 fallback` counts instructions left to the interpreter;
  the `interp` count on the `exits` line records each runtime exit to the
  interpreter, including exits from failed grouped memory checks.

## Failure handling and memory limits

In release builds, if the kernel or engine panics or the engine faults on host
memory, Appine kills only the affected guest process and reports the bug on
stderr. A panic in a `Machine` method called by the host fails only that call.

Debug builds abort `appine-run` so you can inspect the bug where it happened.
Set `APPINE_ON_BUG=kill` or `APPINE_ON_BUG=abort` to override the default.

The BKL watchdog flags lock holds exceeding 10 seconds by default; override the
threshold in whole seconds with `APPINE_BKL_WATCHDOG` (`0` disables it).

If Appine's anonymous memory exceeds `--memory-limit` (half the RAM by default;
pass `none` to disable), Appine sends `SIGKILL` to the guest process using the
most memory, like the Linux OOM killer.

## Further reading

- [Android build guide](../android/README.md#building)
- [Architecture overview](design/README.md#3-overall-architecture) and
  [module index](../.agents/MODULES.md)
- [Module maps](../.agents/maps) and [design decisions](../.agents/decisions)
- [PRoot benchmark report](proot-benchmark.md) and [milestones](milestones.md)
- [AGENTS.md](../AGENTS.md) for coding-agent conventions
