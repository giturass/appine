# Differential and upstream suites (harness/diff) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: harness/diff"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Decisions on harness/diff made before it was split from harness keep their `harness` tags and live in `.agents/decisions/harness.md`: D1–D3, D5, D9, D11–D14, D17–D20, D23, D27, D29, D31, D33, D34 and D36–D41.

## Active

### D1: Differential suites own runners, cases and recorded deviations

- **What**: `harness/diff` owns differential and upstream runners, case inputs and recorded test deviations (full-refreshed in `.agents/maps/harness/diff.md` on `2026-12-16` with 10 claims verified: 9 confirmed, 1 partial patched, `20,647 B` → `5,792 B`), while implementation policy remains in the kernel maps.
- **Why**: The extracted subsystem needs a focused architecture reference with explicit integration boundaries, and its `2026-11-15` split-only baseline had drifted across 16 commits adding gVisor/Starnix cases and Linux 6.12 changes.
- **Tradeoffs**: Pre-split decisions remain in the parent snapshot, related changes may require several maps, and the refreshed map summarizes skip categories and suite builders concisely rather than enumerating individual test lists.
- **Watch out**: Suite case counts drift quickly when upstream test sets expand, so keep structural contracts primary.
- **Source**: 60790c14; 39e55b4b; f4140be4

### D2: Cgroup watch tests avoid registering an event-file reader

- **What**: Test inherited freeze with separate file and directory watches, then retain a directory watch across pids enable and re-enable and require IN_MODIFY after each denied fork.
- **Why**: Opening an event file for reading could mask a broken watch lifetime or missing controller registration.
- **Tradeoffs**: The directory cases use O_PATH to pin the child dentry for comparison with native Linux.
- **Watch out**: A never-looked-up dentry can behave differently on Linux 6.8, and a notification delayed beyond two seconds fails the pids case.
- **Source**: 0f5c5132, b65799c8

### D3: The gtest runner dumps `gtest.out` diagnostics on unexpected `exit 0` or `exit 1`

- **What**: `tests/diff/gtest/run.sh` prints `out: file=<bytes>B cap=<len>B` and the first 30 lines of `gtest.out` (mapping NUL bytes to `?`) when a test produces `exit 0` or `exit 1` without a gtest result line.
- **Why**: Discarding `gtest.out` hid whether intermittent `exit 0`/`exit 1` CI failures came from an empty or truncated file versus command-substitution read loss.
- **Tradeoffs**: Assumes legitimate crashes exit via signal codes rather than `0` or `1`, and truncates long outputs to 30 lines.
- **Watch out**: If a future gtest legitimately exits `0` or `1` without a standard gtest status line on both sides, differing diagnostic output could cause a mismatch.
- **Source**: 45495baf

### D4: Difftest store creation retries initial `apk add` up to three times

- **What**: `scripts/difftest` wraps its initial `apk add -q` in a 3-attempt loop with a 5-second pause between retries before failing.
- **Why**: A single transient DNS failure against `dl-cdn.alpinelinux.org` aborted an entire `Full tests` shard before any test ran.
- **Tradeoffs**: Adds up to 10 seconds before failing when offline while keeping the existing partial-store check on final failure.
- **Watch out**: Mirror outages longer than the retry window still fail store creation and leave a partial store that must be removed on local reruns.
- **Source**: 166dd6ee

### D5: Legacy Starnix and gVisor skip filters narrow only after verifying individual gtest outcomes

- **What**: Restore Starnix and gVisor cases after individual passes on native Linux and both Appine tiers, including 35 Linux 6.12 cases, five more for mounts, `linkat` and `eventfd`, and 124 further `gvisor.filters` cases across seven programs while keeping `FuseTest.CloneFromUnconnectedDeviceFails` and `ProcSelfAuxv.EntryValues` excluded.
- **Why**: Per-group pass counts expose identical failures on both sides, and naming multicast exclusions individually admits new cases by default.
- **Tradeoffs**: Memfd, link-count and `O_TMPFILE` checks use tmpfs, mount-ID, trusted-xattr and cross-namespace socket checks use sys-admin, the `CAP_DAC_READ_SEARCH` link case runs in devices, and adding 64 netfilter and 53 procfs cases extends `gvisor-devices` and `gvisor-syscalls` runtime (especially Tier 0 `gvisor-devices`).
- **Watch out**: Keep guest coverage for hosted musl auxv and Debian’s disabled anonymous VMA names, account for three Starnix overlay failures caused by missing helpers, and watch hosted 7.x CI for `Compat*` netfilter or `proc_test` divergence from Linux 6.12.115.
- **Source**: b5673c4c, fc3d5c51, f6a8240a, aeaffd4b, 74584914, 68b70897, 93a9b204, 37051c60, 865d24c1, ced93039, 231480cb, e8ac8ebf, 9123f950, cbae4705, f4ad3cf3, 9c1d5dd7, 44857822, cf6c168e

### D6: Legacy gVisor coverage adds `gvisor-mm` and `gvisor-io` after native and Appine trials

- **What**: Legacy gVisor coverage adds `gvisor-mm` (seven memory and cross-process transfer programs with the verified SharedAnon case restored) and `gvisor-io` (three file I/O programs without exclusions) after native and Appine trials.
- **Why**: These previously omitted gVisor programs exercise partial transfers, memory mappings, and file I/O behaviors beyond the existing differential suites.
- **Tradeoffs**: Regular comparisons build ten additional gVisor programs and add roughly 1.5 s locally for the initial `gvisor-mm` pair.
- **Watch out**: The CI runner executes against a different native Linux kernel than the local trial environment.
- **Source**: 54ce6b50, 48f1c17e, 74584914

### D7: Selected gVisor filter groups enforce expected pass counts and refresh stale lane clones

- **What**: `scripts/build-gvisor-tests` builds from both legacy scripts and `tests/diff/gtest/gvisor.filters`, `tests/diff/gtest/selected.sh` and `run.sh` require each selected row to reach its expected `exit 0` pass count before comparing outputs, and `scripts/difftest` refreshes lane clones when their image ID changes.
- **Why**: Plain output comparison alone could treat identical failures, skips, teardown errors, or empty selections on native Linux and Appine as passing runs.
- **Tradeoffs**: Updating upstream gVisor requires re-checking both the filter rows and their expected pass counts.
- **Watch out**: Native kernel-version differences and socket timing can shift native test outcomes across environments.
- **Source**: 231480cb

### D8: The differential output lock survives parent exit

- **What**: Acquire an output-directory lock in host Perl before the legacy PID lock and inherit its descriptor in the lanes.
- **Why**: Several waiters could race while taking over a stale PID link.
- **Tradeoffs**: A surviving lane can keep the output busy.
- **Watch out**: The lock must precede legacy PID cleanup.
- **Source**: cd5ea85d

### D9: Differential cases compare externally visible syscall contracts

- **What**: Extend the existing identity, mapping, wait, pipe and credential cases with Unix pidfds, syslog permissions, netdev renames, `TcpExt`, sysctl ranges, nftables rules and netlink dump boundaries.
- **Why**: Counters, credentials, event order and state after a call expose errors that its return value alone can miss.
- **Tradeoffs**: The network probes support both TCP-AO configurations, while Rust tests cover device-memory rejections and Linux 6.12’s short `SO_PEERPIDFD` result.
- **Watch out**: Capture errors before later calls, restrict normalization to observed differences and recheck sysctl bounds when the native kernel changes.
- **Source**: 45035024, 515ecd7f, b421eac0, 576501d3, 25b0f2a0, 71790fde, bb31dbda, cbae4705, 390d1d60

### D10: Native-version differences use portable assertions and dedicated guest checks

- **What**: Restore the Linux 6.12 zombie, PTY, timerfd/signalfd I/O and procfd mount comparisons, parse GNU-hash vDSOs and request overlay metacopy explicitly.
- **Why**: The hosted arm64 runner has different overlay defaults and reports different errors for an undersized mount-info ioctl and a worker pidfd opened without `PIDFD_THREAD`.
- **Tradeoffs**: Only those calls accept alternate errors (`EINVAL`/`ENOTTY` for nsfs and `EINVAL`/`ENOENT` for the pidfd), while Rust tests enforce the 6.12 results.
- **Watch out**: Retain the unlocked-target `mremap` and portable TCP checks, and keep guest coverage for down-iif, FUSE clone and loop block sizes.
- **Source**: f7ddba97, 06fc2277, 298da10e, 14caa5c4, f4ad3cf3, 66ed0f15

### D11: Differential test harnesses deduplicate repeated check loops with local helpers

- **What**: `peeksiginfo.c` embedded in `tests/diff/ptrace.sh` extracts a `print_peek` helper for its private, offset and shared queue checks without changing any output bytes.
- **Why**: Repeating the same peek-and-print loop three times added boilerplate to the differential test case.
- **Tradeoffs**: Individual queue checks read through a small local helper instead of inline loops.
- **Watch out**: Helper extractions in differential cases must preserve exact output bytes across native Linux and Appine.
- **Source**: 8a839900

### D12: Filesystem and mount comparisons exercise shared Linux 6.12 behavior

- **What**: Compare open and direct-I/O behavior, mount ID relationships, overlay layers, FUSE expiry and statx, loop rundown, inotify order and birth time.
- **Why**: Earlier exclusions and event sorting hid differences in file behavior, mount relationships and notification order.
- **Tradeoffs**: Rust tests pin release-specific rejections that newer native kernels may accept.
- **Watch out**: Use the 6.12 reference VM, compare mount IDs by relationship and keep host-dependent overlay defaults out of expected results.
- **Source**: 9123f950, fa4ebff0, ef32d35f

### D13: Cgroup cases read peak and event counters directly

- **What**: Check `memory.peak` resets through the same open file, exercise the 152-byte BPF load and token flags, and verify PID peaks, local and hierarchical events, and two-level inotify delivery.
- **Why**: The old event fallback and controller filters could hide a missing counter or notification.
- **Tradeoffs**: Native comparisons require `nsdelegate,memory_recursiveprot`, while Rust tests pin the BPF size boundary and token-create rejection.
- **Watch out**: Match the `max` event and the cpuset, cpu, memory and pids subsystem counts so new native keys do not change the comparison.
- **Source**: 26c46ff5, 88ce4487

### D14: Futex2 comparisons cover wait, wake and requeue across interfaces

- **What**: Compare validation order, wake counts, bitsets, absolute deadlines, signal restart and requeue across aliases, `futex_waitv` and classic futexes.
- **Why**: Both Linux 6.12 and newer hosted kernels can exercise these synchronization behaviors.
- **Tradeoffs**: Rust tests pin 6.12 rejection of NUMA and memory-policy flags and unsupported operand sizes.
- **Watch out**: Recheck validation order and the unknown flag `0x1000` if a later kernel assigns it a meaning.
- **Source**: 894f6e83

### D15: Pidfd and namespace cases check identity, lifetime and privileges

- **What**: Follow thread pidfds through exec and reap, exercise signal scopes and namespace ioctls, and compare PID translations, epoll parameter sharing and child cgroup controls.
- **Why**: Native comparisons expose which task, namespace or open file owns the state across these operations.
- **Tradeoffs**: Docker runs the native process in a child PID namespace, so Rust tests cover successful mount-namespace traversal.
- **Watch out**: Keep the unprivileged and child-namespace traversal failures in the differential suite when checking a newer runner.
- **Source**: b184f51c, 12dc46be

### D16: Memory and procfs comparisons use stable fields and feature checks

- **What**: Compare `mseal`, MDWE inheritance, auxv, droppable mappings and VMA queries alongside pagemap scans, memory merging, membarrier registrations, procfs counters, IPC permissions, I/O hints and printk limits.
- **Why**: The 6.12 reference kernel and newer hosted kernels expose different optional features and mapping flags.
- **Tradeoffs**: Rust tests cover anonymous VMA names, sched_ext sysfs files and rejection of later memory features on the 6.12 ABI.
- **Watch out**: Match individual `VmFlags` tokens, give the VMA-query fixture a build ID and accept the scheduler result for either `SCHED_EXT` configuration.
- **Source**: d72bdef7, 3dbd72b8

### D17: Optional gtests require an exact test name and skip reason

- **What**: Report `ok or unsupported` for a listed test that passes or exits zero with the configured upstream skip reason.
- **Why**: Five thread-pidfd notification tests require Linux 6.15 and two Starnix scheduler tests require utilization clamping.
- **Tradeoffs**: A pass and a qualifying skip share one label, so each kernel can exercise the assertions whenever it supports the feature.
- **Watch out**: Match the whole reason line and preserve failures, unexpected skips and nonzero exits as distinct results.
- **Source**: f4ad3cf3

### D18: Memfd execution-policy probes isolate writes in a child PID namespace

- **What**: Fork into a new PID namespace before writing `vm.memfd_noexec` and install the user namespace ID maps from the privileged parent.
- **Why**: This exercises inheritance, permission checks and all 21 flag and scope combinations without changing the host PID namespace setting.
- **Tradeoffs**: The nested PID and user namespace probes require a privileged native container.
- **Watch out**: Map outer IDs 0 and 1000 before testing permissions so a runner setup failure cannot masquerade as a syscall result.
- **Source**: c3903020, 66ed0f15

### D19: FUSE INIT probes negotiate the protocol version

- **What**: Exercise nine INIT handshakes covering version 7.41 or later in major 7, extended-flag masking, short replies, a major mismatch and daemon refusal.
- **Why**: The same negotiation cases run on 6.12.115 and newer native kernels that offer a later protocol minor.
- **Tradeoffs**: Rust tests assert Appine’s exact minor 41 and zero upper-word offer.
- **Watch out**: Wait for the asynchronous RELEASE acknowledgment before detaching the mount.
- **Source**: 6dfc05ec

### D20: Differential BPF device tests verify `BPF_PROG_TYPE_CGROUP_SKB` probe loads portably

- **What**: `tests/diff/bpf-devices.sh` tests `BPF_PROG_TYPE_CGROUP_SKB` bad `expected_attach_type`, probe load, `BPF_OBJ_GET_INFO_BY_FD` program type, and cross-type `BPF_CGROUP_DEVICE` attach rejection against native Linux while leaving Appine-only `BPF_CGROUP_INET_INGRESS` attach refusal to Rust unit tests.
- **Why**: Asserting `BPF_CGROUP_INET_INGRESS` attach rejection in the differential suite would diverge from native Linux, where attaching cgroup-skb programs succeeds.
- **Tradeoffs**: Refusal of `BPF_CGROUP_INET_INGRESS` attachment is pinned by unit tests rather than differential comparison.
- **Watch out**: All four added differential checks depend only on standard Linux 4.10+ behavior and must not add Appine-only cgroup-skb attach assertions.
- **Source**: b277501e

### D21: `c-programs` restricts `DC CVAP`/`DC CVADP` differential checks to readable mapped pages

- **What**: `ext2.c` in `tests/diff/c-programs.sh` executes `DC CVAP` and `DC CVADP` only on a readable mapped page, moving `PROT_NONE` and unmapped fault checks to `tests/guest/jit.c` (`harness/cli` D15) and recording the Azure arm64 native NOP quirk in `.agents/maps/harness/diff.md`.
- **Why**: Newer Azure `ubuntu-24.04-arm` runners (`southcentralus`, `westus2`, `westus3`) advertise `DCPOP`/`DCPODP` yet execute `DC CVAP` and `DC CVADP` on `PROT_NONE` and unmapped pages without raising `SIGSEGV` natively, causing deterministic differential mismatches against Appine.
- **Tradeoffs**: `c-programs` no longer compares `DC CVAP`/`DC CVADP` fault codes directly against native Linux on hosts that do raise Stage 1 faults.
- **Watch out**: Adding future differential `DC CVAP`/`DC CVADP` fault comparisons against native Linux will break again on the affected Azure arm64 regions.
- **Source**: a7eb46ac

## Superseded

- ~~Letting waiters take over the output directory using only a PID link (harness D29)~~ → replaced by **D8** in cd5ea85d (2026-11-24)
- ~~Excluding OverlayLower from the ACL ctime checks~~ → replaced by **D5** in aeaffd4b (2026-11-24)
- ~~Excluding SharedAnon from the gVisor mremap group~~ → replaced by **D6** in 74584914 (2026-11-24)
- ~~Skipping zombie `mem` and `pagemap` for Linux 6.1~~ → replaced by **D10** in f4ad3cf3 (2026-11-29)
- ~~Deferring thread-pidfd gtests until the ABI cutover~~ → replaced by **D17** in f4ad3cf3 (2026-11-29)
- ~~Keeping five mount, `linkat` and `eventfd` cases excluded after the first 35 restorations~~ → replaced by **D5** in 44857822 (2026-12-02)
- ~~Relying on the inherited `2026-11-15` split-only verification baseline in D1 (60790c14, 39e55b4b)~~ → replaced by **D1**'s full source-verified refresh in f4140be4 (2026-12-16, implicit refinement)
