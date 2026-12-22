# Futexes (kernel/futex) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/futex"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Futex decisions made before kernel/futex was split from kernel/process keep their `kernel/process` tags and live in `.agents/decisions/kernel/process.md`: D26, D44 and the futex halves of D32, D33 and D37.

## Active

### D1: kernel/futex is split out of kernel/process
- **What**: kernel/futex owns `futex.rs`, the futex and robust-list handlers in `syscall/misc.rs` and the futex call of `syscall/fast.rs` (keys, the shared BKL/fast-path waiter queue, classic and Linux 6.12 futex2 commands, PI locks and exit hand-over, and robust lists with every kernel futex write going through `writable_word`), independently full-refreshed in `.agents/maps/kernel/futex.md` on `2026-12-12` (10/10 claims confirmed, 16,907 B).
- **Why**: The process map was still 52.4 KB after exec and ns left, futexes are self-contained like Linux's `kernel/futex`, and 9 commits of drift (39.4% line drift) past the `2026-11-11` split-only baseline required an independently verified baseline.
- **Tradeoffs**: Fast-path waits and deadline handover stay in kernel/process while expiry and clock jumps belong to kernel/time, and the refreshed map grew from 11,051 B to 16,907 B to capture Linux 6.12 futex2 and fast-path contracts in full.
- **Watch out**: No source bugs were found at refresh; future futex2 flag or PI changes must preserve fast-path and BKL parity.
- **Source**: b320f8e; 8a17e4a9; d053be24; 39e55b4b; 5980ca1d

### D2: Exec releases PI ownership under the retiring task identity

- **What**: Pass the released tid to the PI-owner exit scan during exec takeover.
- **Why**: The task can still be present when its old ownership ends.
- **Tradeoffs**: The exit scan accepts an explicit retiring owner.
- **Watch out**: Owner-death handoff must still cover absent tasks and zero owners.
- **Source**: 15347732

### D3: Fast-path `FUTEX_PRIVATE_FLAG` operations skip `shared_maps` lookup

- **What**: `Fast::dispatch` short-circuits `!self.in_shared_map(a[0])` whenever `FUTEX_PRIVATE_FLAG` is set, avoiding `shared_maps.read()` on private futex calls while retaining the shared-mapping check for non-private calls.
- **Why**: Checking `in_shared_map` unconditionally acquired `shared_maps.read()` on private futex operations even though `Mm::futex_key` always maps them to `Key::Private`.
- **Tradeoffs**: Relies on `Mm::futex_key` continuing to map `FUTEX_PRIVATE_FLAG` operations in shared mappings to `Key::Private { mm, addr, shared: false }`.
- **Watch out**: Keep `syscall::fast` synchronized if `Mm::futex_key` ever changes how `FUTEX_PRIVATE_FLAG` keys shared mappings.
- **Source**: a1fe8a19

### D4: Futex waiters are sharded across 256 buckets with per-waiter woken tracking and a lock-free PI skip

- **What**: `Futexes` shards waiters across 256 cache-line-aligned `Mutex<Vec<Entry>>` buckets locked in ascending index order, tracks each waiter's woken state and current bucket in an `Arc<WaiterSlot>` so `Enqueued::leave` skips locking once woken, and uses an `AtomicUsize` `pi_count` to skip locking on exit when no PI waiters exist.
- **Why**: A single global `Mutex<Futexes>` over a flat waiter vector serialized unrelated futex traffic and forced woken threads and exiting threads with no PI waiters to re-acquire the lock.
- **Tradeoffs**: Each kernel allocates a 16 KiB bucket array and each blocking wait allocates one `Arc<WaiterSlot>` when parking.
- **Watch out**: Every multi-bucket operation must acquire bucket locks in strictly ascending bucket-index order and update `WaiterSlot::bucket` while holding both locks across moves.
- **Source**: 8c591916

### D5: Linux 6.12 futex2 calls share the classic waiter buckets

- **What**: `futex_wake`, `futex_wait` and `futex_requeue` use the classic buckets, and `futex_waitv` validates every entry's flags and 32-bit value before looking up any key.
- **Why**: A futex2 call must find waiters on the same key even when a classic wait enqueued them on the fast path.
- **Tradeoffs**: The new calls take the BKL and share validation for U32 words with optional `FUTEX2_PRIVATE`, rejecting other sizes and `FUTEX2_NUMA`.
- **Watch out**: A zero wake count wakes nobody and a negative count wakes at most one, while waits use absolute deadlines and return `ERESTARTSYS` on interruption.
- **Source**: 894f6e83
