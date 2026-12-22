# kernel/vdso Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/vdso.md` for the paired decision history (pre-split decisions D2, D4 and the vDSO portion of D12 stay in `.agents/decisions/kernel/signal.md`).
>
> Verified: 2026-12-17 (full refresh: 10 claims independently verified — 10 confirmed, 0 partial, 0 refuted)

## Responsibilities

`kernel/vdso` owns `core/kernel/src/vdso.rs`: discovering and validating a host vDSO image, building a minimal fallback ELF shared object when the host image is unusable or on non-arm64 hosts, providing the fixed arm64 signal-return trampoline, and classifying clock-stub syscalls. The selected `Image` is cached in a process-wide `OnceLock` for the lifetime of the host process.

Mapping the image into guest memory and populating `AT_SYSINFO_EHDR` stay in `kernel/exec` and `kernel/mm`, time-namespace transitions in `kernel/ns`, clock syscalls in `kernel/time`, fast-path dispatch in `kernel/process`, and signal frame construction and sigreturn validation in `kernel/signal`.

## Key types

- `Image` (private, cached in static `OnceLock<Image>`) — holds `bytes` (chosen guest vDSO ELF), `svc` (copy of `bytes` with clock function entries overwritten by `svc` stubs; identical to `bytes` for the built image), `sigreturn` offset (`u64`), `clocks: [(u64, u32); 3]` (function offsets paired with Linux syscall numbers), and `vvar: Option<Vvar>`.
- `Vvar` (`pub(crate)`) — describes the host `[vvar]` mapping placed directly below `[vdso]`: total region `len` (`u64`), host base address `host` (`usize`), and readable prefix `data` (`u64`, one host page normally or two when the host itself runs inside a time namespace).
- `Tables` (private) — ELF dynamic symbol/hash/version table offsets (`strings`, `syms`, `nsyms`, `versym`, `verdef`) parsed via `PT_LOAD` load bias and `PT_DYNAMIC`.

## Public entry points

- `image() -> &'static [u8]` — default guest vDSO bytes mapped at `execve` (`AT_SYSINFO_EHDR`).
- `svc_image() -> &'static [u8]` — vDSO bytes with clock entries patched to `svc` stubs (used after `MADV_DONTNEED` once a time namespace with offsets is active).
- `host() -> bool` — whether the cached image came from the host kernel (`vvar.is_some()`).
- `sigreturn_offset() -> u64` — offset of `__kernel_rt_sigreturn` within the image.
- `vvar() -> Option<Vvar>`, `clocks() -> [(u64, u32); 3]`, `svc_bytes(nr: u32) -> [u8; 12]` (`pub(crate)`) — vvar layout, clock entry offsets/numbers, and `movz x8, #nr; svc #0; ret` stub encoding for `kernel/exec` and `kernel/mm`.
- `clock_stub(cx, cpu, nr) -> bool` and `clock_stub_at((vdso, svc), pc, nr, clock) -> bool` (`pub(crate)`) — identify whether an `svc` came from a patched vDSO clock stub for a clock that arm64 Linux reads in userspace.

## Data flow / lifecycle

### Host image discovery and validation

On first call to `get()`, `from_host()` runs on `aarch64` targets (returning `None` on other architectures) and queries `appine_hal::host_vdso()`. It rejects images whose `vdso_len > 16 * PAGE_SIZE` or whose `vvar_len` (`vdso - vvar`) is under one host page or not a multiple of the host page size.

Symbol lookup (`Tables::of` and `lookup`) walks `PT_LOAD` (for `p_offset - p_vaddr` load bias) and `PT_DYNAMIC` (`DT_STRTAB`, `DT_SYMTAB`, `DT_HASH` or `DT_GNU_HASH`, `DT_VERSYM`, `DT_VERDEF`), counting symbols from `DT_HASH` or `gnu_symbol_count` (scanning buckets for the highest index and walking its chain to the low-bit terminator) and matching defined symbols (`STT_NOTYPE|OBJECT|FUNC|COMMON`, `STB_GLOBAL|WEAK|GNU_UNIQUE`, `st_shndx != 0`) with version `LINUX_2.6.39`. `__kernel_rt_sigreturn` must begin with `mov x8, #139; svc #0`, and `__kernel_clock_gettime` (113), `__kernel_gettimeofday` (169), and `__kernel_clock_getres` (114) must each have symbol size `>= 12` bytes.

Before testing execution, `hide_others()` iterates dynamic symbols (`1..nsyms`), skipping `SHN_UNDEF` (`0`) and reserved indices (`>= 0xff00`, e.g., `SHN_ABS`), and zeroes `st_shndx` (`SHN_UNDEF`) and `st_value` for every symbol outside the four ABI exports (including `__kernel_getrandom`), preventing musl, glibc, and Go from resolving hidden functions. `set_version_note()` rewrites any `PT_NOTE` entry named `"Linux\0"` with type `0` and 4-byte description to `0x0006_0c00` (`6.12.0`).

`from_host()` reads the host vvar clock-mode word at `host.vvar + 4` (`read_volatile`); when equal to `i32::MAX as u32` (`VDSO_CLOCKMODE_TIMENS`), `Vvar::data` becomes `2 * page` (namespace page plus real clock page), otherwise `page`, rejecting `vvar_len < data`.

`host_works()` then maps a private `appine_engine::Mmu` and `appine_engine::Cpu` with a `DONE` return page (`SVC0`), an RW stack page, the copied vDSO `TEXT` (`RX`), and `[TEXT - vvar.len, TEXT - vvar.len + vvar.data)` (`READ`), setting `sp = buf - 16` for counter-barrier stack loads and executing up to `100_000` interpreter steps per call. Any fallback `svc` inside the host code is answered via `fall_back()` (`appine_hal::{clock_gettime, clock_getres, timezone}`). It verifies `clock_gettime` on clocks `[0, 1, 4, 5, 6, 7, 11]` against `before <= got <= after` (`nsec < 1_000_000_000`), `gettimeofday` against `clock_gettime(0)` and `timezone()`, and `clock_getres` on clocks `[1, 5]`. On any rejection, `from_host()` logs the reason via `crate::debug::log` and falls back to `build()`. When `host_works()` passes, `svc` is cloned from `bytes` with the three clock entries overwritten by `svc_bytes(nr)`.

### Fallback ELF construction

When `from_host()` returns `None`, `build()` assembles a single-page `ET_DYN` `EM_AARCH64` shared object (`PT_LOAD` RX, `PT_DYNAMIC`, `DT_HASH` with one bucket chaining all 5 symbols, `.dynsym`, `.gnu.version`, `.gnu.version_d` with base soname `linux-vdso.so.1` and `LINUX_2.6.39`, `.dynstr`, and `.text`) containing a leading `NOP` before `__kernel_rt_sigreturn` (`movz x8, #139; svc #0`) and `movz x8, #nr; svc #0; ret` stubs for the three clock symbols (`svc` clones `bytes`).

### Time namespaces and clock-stub classification

When a process enters a time namespace with non-zero offsets, `Mm::vdso_syscalls()` patches the three clock entries in its vDSO pages with `svc_bytes(nr)` and sets `Mm::vdso_svc = true`. `clock_stub` / `clock_stub_at` return `true` only when `svc && vdso != 0`, `pc == vdso + off + 8` and `nr` matches one of the three clock entries, and either `nr == 169` (`gettimeofday`) or `linux_vdso_clock(clock)` (`0..16` bitmask `0x8f3`: clocks `0, 1, 4, 5, 6, 7, 11`, i.e., realtime, monotonic, monotonic raw, realtime/monotonic coarse, boottime, and TAI). Matching calls bypass ptrace syscall stops and seccomp filtering on the fast path; CPU-time clocks, invalid clocks, and syscalls emitted directly by host vDSO code remain observable to ptrace and seccomp.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/exec`: calls `image()`, `vvar()`, and `host()` during ELF loading to map `[vvar]`/`[vdso]` and set `AT_SYSINFO_EHDR`.
- `kernel/mm`: calls `image()`, `svc_image()`, `clocks()`, and `svc_bytes()` to restore `MADV_DONTNEED`-discarded vDSO pages and patch clock entries (`Mm::vdso_syscalls`).
- `kernel/signal`: calls `sigreturn_offset()` to build signal return frames (and `syscall/misc` tests read `image()`).
- `kernel/process`: calls `clock_stub()` in `syscall::dispatch` and `clock_stub_at()` in `Fast::seccomp_allows`.
- `kernel/ptrace` and `kernel/cred`: call `clock_stub()` to skip ptrace syscall stops and seccomp filtering on stubbed userspace clock reads.

### Outbound

- `hal`: `appine_hal::{host_vdso, page_size, map_anonymous, unmap, clock_gettime, clock_getres, timezone}`.
- `engine` and `engine/mmu`: `appine_engine::{Cpu, Exit, Mmu, PAGE_SIZE, prot}` for `host_works()`.
- `kernel/signal` (`crate::debug::log`) and `kernel/process` (`crate::kernel::Cx` in `clock_stub`).

## Invariants and gotchas

- `hide_others()` clears both `st_shndx` (`SHN_UNDEF`) and `st_value` (`0`) on hidden symbols including `__kernel_getrandom`; leaving `st_value` non-zero can cause glibc to resolve the hidden address, whereas clearing both forces `SYS_getrandom` fallback (visible to seccomp and ptrace).
- `Vvar::data` exposes only a single contiguous readable prefix (`page` or `2 * page`) below `[vdso]`, with accesses beyond `data` raising `SIGBUS` (`Mm::map_vvar`) so host kernels whose RNG vvar state sits past a `SIGBUS` hole cannot leak partial mappings.
- Host time-namespace detection checks the clock-mode `u32` at offset 4 of the first host `vvar` page (`VDSO_CLOCKMODE_TIMENS == i32::MAX as u32`, Linux 5.6+).
- `__kernel_rt_sigreturn` must keep exact bytes `mov x8, #139; svc #0` (with a preceding `NOP` in the built image) because `kernel/signal` frames and libgcc unwinders match those instructions.
- `clock_stub_at` checks `pc == vdso + off + 8` (the instruction immediately after `svc #0` in `movz x8, #nr; svc #0; ret`), so `svc_entry()` layout and `Mm::vdso_syscalls` patching must stay aligned.

## Open questions

None.
