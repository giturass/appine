# harness/diff Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/harness/diff.md` for the paired decision history (pre-split decisions D1–D3, D5, D9, D11–D14, D17–D20, D23, D27, D29, D31, D33, D34, D36–D41 stay in `.agents/decisions/harness.md`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 9 confirmed, 1 partial patched)

## Responsibilities

Owns native arm64 Linux vs Appine differential testing (`scripts/difftest`, 130 scripts in `tests/diff/`), gtest and line-discipline runners (`tests/diff/gtest/{run.sh,selected.sh,gvisor.filters}`, `tests/diff/line-discipline/`), and upstream Fuchsia Starnix / gVisor C++ syscall test builders + musl compat shims (`scripts/build-starnix-tests`, `tests/starnix/compat/`, `scripts/build-gvisor-tests`, `tests/gvisor/`).

## Key types

- Case directives: `# docker-run-options:`, `# appine-options:`, `# difftest-files:`.
- Artifacts: `target/difftest/<case>.{native,appine,appine.err}`, `failed/<timestamp>-t<tier>-<case>.*`, `durations-t<tier>.txt`, `flock` + `.lock` symlink, `.slot-<n>`, `<store>-w<n>` (`.cloned`), Docker image `appine-difftest` (`appine.export` label).
- Suite tarballs: `starnix-tests-<commit12>.tar`, `gvisor-tests-<commit12>-<hash>.tar`, `all/gvisor-tests-all-<commit12>.tar` (`bin/`, `BUILT.txt`, `SKIPPED.txt`, `VERSION`, licenses).
- `tests/diff/gtest/gvisor.filters`: 194 tab-delimited rows across 9 groups totaling 9,897 expected passes.

## Public entry points

- `scripts/difftest [-t tier] [-r] [-s store] [-j jobs] [-R] [case...]` (internal `-G <group>` worker).
- `scripts/build-starnix-tests`, `scripts/build-gvisor-tests [--list | --all]`.
- `tests/diff/gtest/run.sh <suite> <skip> <program>...`, `tests/diff/gtest/selected.sh <group>`.

## Data flow / lifecycle

### Store setup, image export and differential execution

- Takes exclusive `perl` `flock` on `target/difftest` (inherited by `-G` workers) + `.lock` symlink. On `Linux aarch64`, `appine-run` runs in `APPINE_IMAGE` (`debian:trixie-slim`, `--security-opt seccomp=unconfined`, caller uid/gid, `--ulimit nice=40:40`) while store installs run on host; elsewhere both use `scripts/dev`. Only `APPINE_DBT_REGS` is forwarded.
- Missing `store` imports newest `alpine-minirootfs-*-aarch64.tar.gz` and installs 22 Alpine packages (`<= 3` `apk add` attempts); top-level runs verify 17 tools + util-linux `nsenter`/`dmesg`, install newer `starnix`/`gvisor` tarballs into `/usr/lib/<suite>-tests`, and export `appine-difftest` image on creation, `-r`, label/version mismatch, or missing image.
- Missing `tests/diff/<name>.sh` fails; gtest cases `SKIP` if suite tarball missing (and `run.sh` pre-checks program presence in tarball/`SKIPPED.txt`); `# difftest-files: <dir>` packs base64 tar into `/tmp/difftest-files/<dir>` (`>= 128 KiB` `MAX_ARG_STRLEN` fails). Native (`docker run --security-opt seccomp=unconfined`) and Appine reset `/root` (`700`) and `/tmp` (`1777`), capture stdout+stderr+`exit <code>`, and require byte-identical output, no `^appine: internal error` in `.appine.err`, and `native_exit == 0` for `selected.sh`. `-j` defaults to 4 (macOS) or 1 (else), clones `<store>-w<n>` (`cp -cR` / `--reflink=auto`), orders slowest-first from `durations-t<tier>.txt`, catches dead lanes, and `-R` retries failures sequentially as `flaky`.

### Upstream builders and differential suites

- `build-starnix-tests` compiles Fuchsia `86962cb40d56e1a2bc033ead5b4c89bb02c34ca2` + googletest `1.17.0` in `alpine:3.24` (`clang`/musl + `tests/starnix/compat/`). `build-gvisor-tests` parses `BUILD` (`parse-build.awk`) for the 209 programs in `gvisor-*.sh` + `gvisor.filters` (or all arm64 `_test`s on `--all`, plus helpers) against gVisor `9ee2906f518e1d0f9fd109e9e1feb2812096418b`, abseil `20260817.0`, gtest `1.18.0`, benchmark `1.10.0`, and `tests/gvisor/compat/`.
- Suites cover 7 `starnix-*` (66 programs), 6 legacy `gvisor-*` (53 programs), 9 `selected.sh` gVisor filter groups (9,897 expected passes under `GTEST_FAILURE_DETAILS=1`), `compat`–`compat12`, `line-discipline` (83 JSON PTY cases), `c-programs` (`DC CVAP`/`DC CVADP` on readable addresses), `loop`, `fuse`/`fuse-tools`, `bpf-devices`, and Linux 6.12 parity cases (`*-612`). `gtest/run.sh` wraps each binary in `timeout -s KILL 60` (`45–50 s` hang `/proc` dump).

## Dependencies (inbound / outbound)

### Inbound

- `.github/workflows/full.yml`, `scripts/bench-proot` (`appine-difftest:latest`).

### Outbound

- `harness/cli` (prebuilt `appine-run`), `harness` (`scripts/dev`, CI), `android/setup` (minirootfs), Docker, host `perl`, upstream git/tarball sources.

## Invariants and gotchas

- `tests/diff/compat*.sh` spans `compat`..`compat12` under `difftest`'s 128 KiB `MAX_ARG_STRLEN` cap; `difftest`'s missing-binary pre-check inspects `run.sh` lines only (missing `selected.sh` binaries fail inside `selected.sh`).
- Both suite builders no-op when their output tarball path exists — delete cached tarballs after editing `tests/{starnix,gvisor}/`.
- `c-programs.sh` skips `PROT_NONE`/unmapped `DC CVAP`/`DC CVADP` (virtualized host NOPs; fault checks moved to `tests/guest/jit.c`); `gvisor-inet-ports` runs fresh before `TIME_WAIT`; `loop.sh` restores host loop autoclear state; Ubuntu 6.8 AppArmor `unconfined` needed for `inet-bind.sh`; `gtest/run.sh` kills via `KILL` into `gtest.out` so lingering children cannot hang pipes; store/lanes preserve `/root` and `/tmp` unless `fresh` is called.

## Open questions

- Should `scripts/difftest` pass `APPINE_ON_BUG` and `APPINE_LOG` through like `APPINE_DBT_REGS`?

## To verify

- Exact built/skipped counts inside generated `starnix` and `gvisor --all` tarballs, and Docker default seccomp differences inside `scripts/dev` vs unconfined Linux `difftest`.
