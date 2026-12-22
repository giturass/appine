# Raw ICMP sockets (kernel/rawicmp) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/rawicmp"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Decisions on kernel/rawicmp made before it was split from kernel/net keep their `kernel/net` tags and live in `.agents/decisions/kernel/net.md`: D2, D22 and the raw-ICMP parts of D9, D12, D18 and D19.

## Active

### D1: Raw ICMP ping-socket emulation has a dedicated module

- **What**: kernel/rawicmp owns `core/kernel/src/rawicmp.rs` plus `raw_recv` and `take_errors` in `core/kernel/src/syscall/net.rs` (with socket-syscall dispatch and `InetSocket` fields in `kernel/net` and periodic tap polling in `kernel/time`), independently full-refreshed in `.agents/maps/kernel/rawicmp.md` on `2026-12-16` (5,229 B / 11.3%, 10 claims verified with 4 stale claims patched).
- **Why**: The 1,353-line raw ICMP ping-socket emulation layer needed a focused map independent of general internet socket passthrough, and 4 commits of drift (25.9% line / 38.6% byte drift) past its split-only baseline required independent verification.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/kernel/net.md`, and the full refresh condensed per-option prose from 8,566 B to 5,229 B while fixing stale claims.
- **Watch out**: Changes touching `InetSocket` raw-ICMP fields, UDP TTL tapping, socket dispatch or timer-thread tap polling require reading `kernel/rawicmp` together with `kernel/net` or `kernel/time`.
- **Source**: e0719858, f4140be4

### D2: Ping-socket emulation preserves raw receive, rebind and packet identity

- **What**: Track successful request sequences, restore guest headers and checksums, honor cached receive-buffer limits and preserve options across eligible rebinds.
- **Why**: The host rewrites identifiers and has different bind and queue semantics.
- **Tradeoffs**: An empty queue may admit one packet above its normal budget.
- **Watch out**: Read shutdown must wake blocked readers, and replies must match the request that was actually sent.
- **Source**: a1fd0beb, 4309ef58, 515ecd7f, 11cb85a0

### D3: Raw ICMP and tapped UDP mutations synchronize `InetSocket::sync_fast()`

- **What**: Call `s.sync_fast()` in `rawicmp::before_io`, `rawicmp::untap`, and the raw-ICMP test helper whenever `InetSocket::udp_tap` or `InetSocket::icmp` changes.
- **Why**: Tapped UDP sockets deliver synthetic ICMP errors via `InetSocket::udp_tap` and must opt out of BKL-free `ppoll` and `recvfrom` fast paths while tapped.
- **Tradeoffs**: Introduces lightweight coupling from raw-ICMP tap hooks to `InetSocket::sync_fast()`.
- **Watch out**: Any future mutation of `InetSocket::udp_tap` or `InetSocket::icmp` outside these helpers must also call `sync_fast()`.
- **Source**: a956e6b7

## Superseded

- ~~Allowing a repeated raw bind only to the existing address (kernel/net D22)~~ → replaced by **D2** in 11cb85a0 (2026-11-26)
