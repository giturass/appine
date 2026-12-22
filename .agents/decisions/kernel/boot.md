# Machine lifecycle and virtual init (kernel/boot) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/boot"`
>
> Last distilled: 2026-12-20 (HEAD = 3870be97)
>
> Decisions made before kernel/boot was split from kernel/process retain their `kernel/process` tags in `.agents/decisions/kernel/process.md`: D9, D35, D53, the host-stop part of D30 and the host-spawn part of D43; D16 retains the process-reaping contract.

## Active

### D1: Boot owns machine startup, host spawn and virtual init

- **What**: kernel/boot owns machine lifecycle types and methods, inittab, INIT and reboot. Installing descriptors 0 through 2 at host launch observes the new group's fd limit.
- **Why**: Startup, host-launched programs and PID 1 policy have a lifecycle separate from general task execution.
- **Tradeoffs**: Shared kernel state, general reaping, waits, statistics and console behavior stay with their existing owners; host CLI launch integration belongs to harness/cli.
- **Watch out**: Keep spawn registration and worker teardown ordered, and retain the inherited Android poweroff question.
- **Source**: 8a17e4a9; d053be24; 60790c14; 39e55b4b, 576501d3

### D2: Startup installs an optional GPU renderer per machine

- **What**: `Machine` accepts an optional GPU renderer at startup and installs it only after the host probe and mapper succeed.
- **Why**: Guest startup must still succeed on hosts without a usable GPU.
- **Tradeoffs**: Hardware probing adds startup work when GPU mode is enabled.
- **Watch out**: Probe stalls or failures can disable GPU acceleration for that boot.
- **Source**: 87c7d9db

### D3: Host spawn reports lookup and mapping failures separately

- **What**: Propagate missing executables and inittab paths as ENOENT and reject a doomed image before starting its task.
- **Why**: A host launch needs an actionable load result.
- **Tradeoffs**: Host spawn reports a load failure at this boundary.
- **Watch out**: Check the loader's doomed flag even on successful return.
- **Source**: 849bf98a, d5b808e8

### D4: Host-launched processes share PID 1’s initial PID namespace

- **What**: During host spawn, assign the new thread group the PID namespace returned by `k.pid_ns_of(INIT)`.
- **Why**: Independent host-launched sessions must see the same namespace-scoped `vm.memfd_noexec` setting.
- **Tradeoffs**: Sharing the existing namespace adds no per-session state.
- **Watch out**: Test helpers that construct a `ThreadGroup` without PID 1 still create a standalone namespace.
- **Source**: c3903020

### D5: `Machine::start_with_devices` attaches optional audio and display backends and tears them down off-BKL in `kill_all`

- **What**: `Machine::start_with_devices(options, gpu, audio, display)` attaches optional host audio and display backends alongside a GPU renderer (keeping `start` and `start_with_renderer` delegating), pins `Kernel::{display, display_listener}` on `Vfs::display_socket_ino()` at kernel start, and tears down `AudioCard::shutdown()` and `DisplayBackend::shutdown()` off-BKL in `Machine::kill_all` after guest threads exit so `shutdown`, `stop` and `Drop` share one teardown path.
- **Why**: Host callers need to attach optional audio and display backends at machine startup and close active audio streams and compositor threads reliably without deadlocking on the BKL.
- **Tradeoffs**: Widens `start_kernel` and `Machine::start_with_devices` to four parameters, which may warrant a `MachineDevices` struct if more optional host backends are added later.
- **Watch out**: Preserve calling `AudioCard::shutdown()` and `DisplayBackend::shutdown()` only after releasing the BKL and exiting guest threads so compositor or audio threads holding connections cannot deadlock on the BKL.
- **Source**: becaa503, 7ed6797e

### D6: `Machine::drop` joins background DBT cache loaders before flushing pending writes

- **What**: `Drop for Machine` invokes `cache.wait_background_loads()` immediately before `cache.flush_pending()`.
- **Why**: In-flight background `"appine-dbt-load"` validation workers must finish their `persisted`/rejection updates and file mappings before shutdown flushes pending writes and syncs the store.
- **Tradeoffs**: Machine teardown waits for any active `.dbt` validation pass before flushing pending writes.
- **Watch out**: Background workers must never hold `Arc<DbtDiskCache>` or acquire the BKL so `wait_background_loads()` in `Drop for Machine` can never deadlock.
- **Source**: 709bd83d
