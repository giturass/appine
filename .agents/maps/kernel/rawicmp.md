# kernel/rawicmp Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/rawicmp.md` for the paired decision history (decisions from before the split are D2, D22 and the raw-ICMP parts of D9, D12, D18 and D19 in `.agents/decisions/kernel/net.md`).
>
> Verified: 2026-12-16 (full mapping, 10 claims independently verified; 6 confirmed, 3 partial + 1 refuted patched)

## Responsibilities

Emulates guest `SOCK_RAW` `IPPROTO_ICMP` and `IPPROTO_ICMPV6` sockets over unprivileged host `SOCK_DGRAM` ping sockets in `core/kernel/src/rawicmp.rs` + `raw_recv`/`take_errors` in `syscall/net.rs`: socket options (`ICMP_FILTER`/`ICMPV6_FILTER`, `IP_RECVTTL`, `IP_PKTINFO`, `IP_RECVERR`/`IPV6_RECVERR`, `IPV6_CHECKSUM`, `SO_RCVBUF` cap), per-netns `Tap` epoll aggregation, wire echo sequence rewriting (`Echoes`) and guest ID/seq/checksum restoration, lazy TTL-UDP probe tapping (`before_io`/`untap`), full ICMP/ICMPv6 error packet reassembly and fan-out, and blocking/error-queue receives.

## Key types

- `rawicmp::RawIcmp` — per-raw-socket options (`family`, `filter: [u8; 32]`, `recvttl`, `pktinfo`, `recverr`, `checksum` default 2, `rcvbuf` default `212_992`, `tap: Rc<RefCell<Tap>>`).
- `rawicmp::Tap` — per-`NetNs` `Watch` epoll (`Kernel::icmp_taps` weak refs), `echoes: Echoes`, `sources: Vec<Source>`, `receivers: Vec<Receiver>`.
- `rawicmp::{Source, Receiver, Item, ErrItem, Arrival}` — host fd watch (`udp` watches errors only), queued reply/error rings (`errors` max 64), and traffic accounting record.
- `rawicmp::Echoes` — 65,536-entry ring mapping wire sequences back to `(family, host_id, guest_id, guest_seq)`.

## Public entry points

- `rawicmp`: `tap_for`, `register`, `replace_source`, `udp_setsockopt`, `udp_getsockopt`, `before_io`, `untap`, `take_error`, `from_icmp`, `take_err`, `take`, `fit_control`, `has_errors`, `queued`, `check_taps`, `account`, `dispatch`, plus `RawIcmp` methods.
- `syscall::net`: `raw_recv`, `take_errors` (used by `socket`, `bind_raw`, `setsockopt`, `getsockopt`, `send`, `recv`, `readiness`, `arrivals`).

## Data flow / lifecycle

### Creation, rebind, options and UDP probe tapping

- `socket` opens host `SOCK_DGRAM` ping fd (netns `CAP_NET_RAW`), applies `RawIcmp::host_options`, registers `Tap`, syncs `rcvbuf` and `s.sync_fast()`, wakes timer. `bind_raw` rejects connected raw (`EINVAL`), zeroes port, rebinds in place or allocates/binds a replacement ping fd (copying socket/IP opts), drains errors, calls `replace_source`, swaps `s.fd` + `s.fast.replace_fd`, syncs `rcvbuf`.
- `RawIcmp` handles `ICMP{,V6}_FILTER`, `IP_RECVTTL`, `IP_PKTINFO`, `IP{,V6}_RECVERR`, `IPV6_CHECKSUM` (`SOL_RAW` set only; `EINVAL` on `SOL_IPV6`), `SO_RCVBUF`/`FORCE` sync, `SO_ERROR` (`before_io` + `take_errors`, consuming `icmp_err` first).
- `RawIcmp::send` rewrites echo sequences and pushes to `Echoes` only on send success. TTL-setting UDP sockets (`udp_setsockopt`) lazily attach to `Tap` on `before_io` while `has_receivers(family)` and `!guest_recverr` (enabling host `RECVERR`, calling `sync_fast()`), and `untap` when raw sockets disappear or guest enables `RECVERR`. Host `from_icmp` send/recv errors drain `take_errors` and retry once.

### Dispatch, error reassembly and receiving

- `dispatch` (with no `Socket` borrowed) drains `MSG_ERRQUEUE` (`SO_EE_ORIGIN_ICMP{,6}` only), restores echo ID/seq/checksum in quoted requests, and rebuilds full ICMP/ICMPv6 error packets (`error_v4`/`error_v6`, resolving wildcard source via `hal::net::source_for`). Pushes to `rx.errors` (max 64) when `RawIcmp::recverr` is true; sets `s.icmp_err` on `recverr` (or UDP `guest_recverr`) or `hard(...)` from `same_peer`. For non-UDP sources, drains replies, restores echoes (`0xffff` handling), records `Arrival`, and fans out to matching `Receiver`s passing `ICMP_FILTER` and `rcvbuf` (empty queue admits one).
- `raw_recv`: `MSG_ERRQUEUE` is nonblocking (`EAGAIN` empty, `err_control` strips host `IP_TTL`/`IP_PKTINFO`, `netns::from_host` peer translation); normal recv runs `dispatch` + `account` at the top of every loop iteration before checking `take_error`, consumes `Item` (prepending 20 B IPv4 header + cmsgs via `present`), or blocks on `tap.fd()` (`rd_shut` -> 0). `InetSocket::fast_no_poll()` keeps raw ICMP and `udp_tap` sockets off `syscall::fast`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/net` (`syscall::net`, `InetSocket`, `readiness`, `arrivals`), `kernel/time` (timer thread `check_taps`), `kernel/poll`.

### Outbound

- `appine_hal` (`Watch`, `appine_hal::net`), `kernel/{net,netns,ns,process}`.

## Invariants and gotchas

- Never hold any `Socket` `RefCell` borrow across `rawicmp::dispatch` (`deliver` borrows all receivers).
- `Echoes` is one 65,536-entry ring per `Tap`; delayed replies past 65,536 subsequent sends across that tap overwrite and wrap on `(family, host_id)`.
- `InetSocket::drop` does not call `untap`; `Tap` prunes dead `Weak` sockets, while `before_io` and `setsockopt` detach live UDP probes (`fast_no_poll()` + `sync_fast()` keep tapped sockets off `syscall::fast`).
- `replace_source` adds `new_fd` to `Watch` before removing `old_fd` so failure keeps the old watch.

## Open questions

None.
