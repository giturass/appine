# Guest vDSO images (kernel/vdso) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/vdso"`
>
> Last distilled: 2026-12-02 (HEAD = 44857822)
>
> Decisions on kernel/vdso made before it was split from kernel/signal keep their `kernel/signal` tags and live in `.agents/decisions/kernel/signal.md`: D2, D4 and the vDSO portion of D12.

## Active

### D1: vDSO construction owns the host-process image cache

- **What**: kernel/vdso owns vdso.rs image discovery, validation and construction plus the host-process OnceLock lifetime, while mapping and dispatch remain outside.
- **Why**: The extracted subsystem needs a focused architecture reference with explicit integration boundaries.
- **Tradeoffs**: Pre-split decisions remain in the parent snapshot and related changes may require several maps.
- **Watch out**: The split preserves inherited verification and open issues; it is not a fresh full audit.
- **Source**: 60790c14; 39e55b4b

### D2: Host vDSO validation supports GNU hash tables and a readable arm64 stack frame

- **What**: Advertise Linux 6.12.0 in the version note, use `DT_GNU_HASH` when `DT_HASH` is absent, and give the clock probe a readable, aligned stack frame.
- **Why**: Debian arm64 6.12.115 uses only GNU hashing, and its clock code reads from the stack during a counter barrier.
- **Tradeoffs**: Supporting the host image requires parsing the GNU hash buckets and chains to determine the symbol count.
- **Watch out**: Reject an out-of-bounds GNU hash table and use the built-in vDSO.
- **Source**: f4ad3cf3

### D3: The guest vDSO hides `__kernel_getrandom` and falls back to the syscall

- **What**: Keep sigreturn and the three clock functions callable in the host copy, and hide other functions by setting both their section index to `SHN_UNDEF` and their value to zero.
- **Why**: glibc can resolve an undefined symbol with a nonzero address, and on arm64 6.15+ the RNG data lies beyond a hole that the guest’s single readable vvar prefix cannot represent.
- **Tradeoffs**: Each guest `getrandom` call enters the kernel and remains visible to seccomp and ptrace.
- **Watch out**: Live glibc checks covered 4 KiB arm64 Linux 6.12.115, with 16 KiB Android, 6.15+ layouts and Go 1.24 fallback covered by source review and unit tests.
- **Source**: 6fc665e4
