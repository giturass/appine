# kernel/net Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/net.md` for the paired decision history; it still holds pre-split decisions for `kernel/netlink`, `kernel/rawicmp`, and `kernel/route`.
>
> Verified: 2026-12-16 (full mapping, 15 claims independently verified; 9 confirmed bugs, 2 open questions, 2 external-verification residuals)

## Responsibilities

Implements the guest internet socket layer and shared socket syscall dispatch over nonblocking, close-on-exec host fds (`core/hal/src/net.rs`): ABI validation, blocking/timeout emulation, lock-free fast-path state (`FastInet`), socket options/filters, ioctls and legacy route ioctls, DNS stub interception, low-port mapping, inbound DNAT forwarding hooks, interface/protocol traffic accounting, `/proc/net` views, and `SO_ORIGINAL_DST`.

Root: `core/kernel/src/{portmap,traffic,origdst}.rs`, non-netlink sections of `core/kernel/src/net.rs`, and `core/kernel/src/syscall/net.rs` (excluding `netlink_*`, netlink section, `Socket::Netlink` arms, and `kernel/rawicmp`'s `raw_recv`/`take_errors`).

## Key types

- `Socket::{Inet, Netlink, Unix}` — stored in `FileKind::Socket` as `SocketRef` (`Rc<RefCell<Socket>>`); socket, `OpenFile`, and `FdEntry` hold inode uid/gid, `O_NONBLOCK`/`O_ASYNC`, and `CLOEXEC` respectively.
- `FastInet` — `Arc<FastInet>` owning/closing host fd on drop (declared before `lease`), carrying atomic bitflags (`NONBLOCK`/`ASYNC`/`EPOLL`/`NO_POLL`/`RCVLOWAT`/`LISTENING`) backing BKL-free `ppoll`, `recvfrom` (`EAGAIN`), and `getpeername` (`ENOTCONN`).
- `InetSocket` — host `fd`/`ty`, `fast: Arc<FastInet>`, `family`/`proto`/`raw`, `peer`/`guest_peer`, DNS stub (`stub_peer`, `answers`, `answered`), timeouts, `passpidfd`, `route`, `opening`, `net`, `bound`/`any`/`vaddr`/`wide`/`vconn`, `track: Option<Box<Track>>` (NAT/verdict/seen/blocked/mark/orig_dst), `fwd`, `listening`, `rd_shut`, `listener`, `euid`/`uid`/`gid`, `self_port`, `v6only`, `icmp`/`ttl_set`/`guest_recverr`/`udp_tap`/`icmp_err`/`pending_err`, `lease`/`local_map`/`peer_map`, `filter`, `deferred` (`DeferredListen`/`ForwardListener`), `bound_dev_if`.
- `Routed` (`route()` output), `SockOpts` (Unix/netlink `SOL_SOCKET`, defaults `212992`, floors `4608`/`2304`), `MsgHdr`, `Message`, `RecvSink::{Scatter, Collect}`, `RecvErr::{Sock, Scatter}`, and thread-local `NetScratch` (`Cell<Vec<u8>>`, 4 KiB–256 KiB cap).
- `PortMap` (live/released `Lease`, `ListenEvent` cap 32), `Traffic` (`IfStats`, addr cache, `Protocols`), and `origdst::Table` (host 4-tuple -> per-ns original destination, cap 4096).

## Public entry points

- Syscalls: `socket`, `socketpair`, `bind`, `listen`, `accept4`/`accept`, `connect`, `getsockname`, `getpeername`, `sendto`, `recvfrom`, `setsockopt`, `getsockopt`, `shutdown`, `sendmsg`, `recvmsg`, `recvmmsg`, `sendmmsg`.
- BKL-free fast paths (`syscall/fast.rs`): `Fast::ppoll`, `Fast::recvfrom`, `Fast::getpeername`.
- File/poll/kernel/procfs hooks: `syscall::net::{rw, send, recv, ioctl, readiness, wake_objects, arrivals}`, `deliver_dns`, `unmap_addr`, `Machine::{take_listens, port_mappings, poll}`, `Traffic::{account, get}`, `traffic::outgoing_source`, `net::{proc_listing, sockstat, proc_snmp, proc_netstat, PROC_ARP}`.

## Data flow / lifecycle

### Creation and descriptors

- Creation rejects flags outside type nibble, `NONBLOCK`, `CLOEXEC` (`EINVAL`); HAL sockets are nonblocking CLOEXEC. Stream/dgram proto 0 defaults to TCP/UDP; MPTCP stays 262. Raw protocols 1–255 need family-matching ICMP/ICMPv6 + netns `CAP_NET_RAW` (`EPERM`); others validate on host. Raw ICMP opens a host ping dgram, configures options, syncs `rcvbuf`, registers namespace tap, and wakes timer. `AF_UNIX` sets dgram qlen; `AF_NETLINK` accepts raw/dgram for `ROUTE`/`GENERIC`/`KOBJECT_UEVENT`/`NETFILTER`/`SOCK_DIAG` (`EPROTONOSUPPORT`/`ESOCKTNOSUPPORT`); others return `EAFNOSUPPORT`. Creators set `fsuid`/`fsgid` (`euid` on `InetSocket`).
- `socketpair` creates pairs only for `AF_UNIX` (closing fds on install/copyout errors); inet checks type (`>= 11` `EINVAL`, else `ESOCKTNOSUPPORT`), proto match (`EPROTONOSUPPORT`), raw `CAP_NET_RAW` (`EPERM`), then returns `EOPNOTSUPP`; netlink returns `EOPNOTSUPP`. `socket_of` pins `FileRef` across waits and rejects `O_PATH` (`EBADF`) / non-sockets (`ENOTSOCK`). `install` creates `O_RDWR | NONBLOCK` below `RLIMIT_NOFILE` / `nr_open`.

### Bind

- Sockaddrs `> 128` B give `EINVAL`; IPv4 needs `>= 16` B (`AF_INET`, `AF_UNSPEC` wildcard, or any raw family rewritten to `AF_INET`), IPv6 `>= 24` B (`AF_INET6`, else raw `EINVAL`/nonraw `EAFNOSUPPORT`).
- Connected raw bind gives `EINVAL` pre-translation; `bind_raw` reuses same host IP or allocates/binds a replacement ping fd (copying buffer/IP/priority/device/filter/lock opts), drains errors, calls `rawicmp::replace_source`, swaps `s.fd` and `s.fast.replace_fd`, resyncs `rcvbuf`, and drops old `FastInet`.
- Nonraw binds translate first, check `< ip_unprivileged_port_start` (default 1024) against netns `CAP_NET_BIND_SERVICE` (`EACCES`), bind new-ns port-0 non-ICMPv6 wildcards on host wildcard (`wide`), and reject new-ns `v6only` mapped binds or bound rebinds (`EINVAL`). New-ns explicit ports run `bind_conflict` + `shared_host_port`/`claim_ephemeral` + `add_binding`; initial-ns low ports use `PortMap`. UDP binds register `forward_socket` (and `forward_all` on new-ns explicit bind with init PREROUTING NAT).

### Listen and deferred queues

- `listen` calls `ensure_bound` (`implicit_bind`), then `listen_conflict` (`EADDRINUSE`). Retained `DROP_TCP` (`defer_listen`) reserves the port with host `SO_REUSEADDR = 0` (`IP_BIND_ADDRESS_NO_PORT` -> `EOPNOTSUPP`) and updates `DeferredListen`/`ForwardListener`; otherwise `listen` publishes `FastInet` `listening = true` before host `listen` (restoring via `sync_fast` on error), marks ns binding, calls `forward_socket`, and enqueues non-loopback `ListenEvent`.
- `activate_listener` enables host `SO_REUSEADDR`, shuts down `ForwardListener`, listens with saved backlog (restoring private listener on failure), restores guest `reuse_addr`, updates `sync_fast`/`forward_socket`, and wakes waiters.

### Connect and names

- Retained `DROP_TCP` rejects `connect` (`EOPNOTSUPP`); stub `127.0.0.53:53` sets `stub_peer`, clears `peer_map`, and best-effort connects host fd. `route` runs OUTPUT NAT, `netns::to_host`, bridge/endpoint PREROUTING NAT (port-only bridge DNAT preserves L2 `via`), and `path_filter`. Isolated targets yield `ECONNREFUSED` (stream), `blocked = Some(0)` + host disconnect keeping port (UDP), or `ENETUNREACH`; blocked streams return `Reject` errno or connect to `blackhole` (`ETIMEDOUT` if unavailable); missing new-ns stream listeners yield `ECONNREFUSED`.
- `ensure_bound` binds ns src (`self_udp` on own vaddr) or leaves wide/autobind; wide dgrams connecting to mapped peers save `vconn` (`AF_UNSPEC` clears). Host `Ok`/`EINPROGRESS` claims ephemeral port, counts active opens, and registers `origdst` pre-wait. Blocking `EINPROGRESS`/`EALREADY` wait on `POLLOUT` (`SO_SNDTIMEO` returns progress errno; signal gives `ERESTARTSYS` without timeout, `EINTR` with one), then read `SO_ERROR` and re-call host `connect`. `connected_peer`/`sockname`/`inet_name` handle v4-on-v6, wildcards, stub, tapped/blocked UDP, `vconn`, `guest_peer`, `outside_peer`, `unmap_addr`, `translate_peer`, and raw protocol-as-port.

### Accept, shutdown and release

- `accept4` checks fd (`EBADF`), flags (`EINVAL`), reserves slot (`EMFILE`), then resolves socket (`ENOTSOCK`). `accept_host` snapshots socket metadata, loops on host `accept` (or `EAGAIN` on `deferred`), waits on `POLLIN` + wake object (wake object only if `deferred`), clones filter, sets accepting `fsuid`/`fsgid`, claims `origdst`, counts passive opens, captures `outside_peer` for `127.254.0.0/16` forwarder clients, registers non-listening new-ns `accepted` binding, calls `record_opener`, and releases child/slot on copyout or FUSE-retry failure.
- `deferred` `SHUT_WR` is a no-op; `SHUT_RD`/`SHUT_RDWR` restores `reuse_addr`, drops `deferred`/`fwd`, clears `listening`, sets `rd_shut`, calls `sync_fast()`, and wakes waiters. Normal inet calls host `shutdown` and records `rd_shut`/clears `listening`/wakes even on `ENOTCONN`. Drop cleans `self_udp`/ns listener before `fast` closes host fd before `lease` drops.

### Send, receive and BKL-free fast paths

- `read_msghdr` reads 56 B (`> 1024` iovecs -> `EMSGSIZE`), rejects `< 0` lengths (`EINVAL`) and `> 2^48` extents (`EFAULT`), and clamps to `MAX_RW_COUNT`; ancillary caps at 4096 B. `recv_into` rejects `MSG_SOCK_DEVMEM` (`EOPNOTSUPP`); sends strip it.
- Hot-page `SOCK_STREAM` without `icmp`/`udp_tap`/`pending_err` uses `try_direct_send_inet` (forbidding `MSG_FASTOPEN`/dest addrs/controls) and `try_direct_recv_inet` (forbidding `MSG_PEEK`/`MSG_ERRQUEUE`/`MSG_TRUNC`/`MSG_WAITALL`/queued `answers`/`vconn`, forwarding `want_addr`/`control_len`) over `<= 64` mapped soft-MMU spans via `hal::net::{sendmsg,recvmsg}_iov`, falling back to `NetScratch` on cold/CoW/FUSE/unmapped pages.
- `inet_send_addr` validates nonstream/`FASTOPEN` dests pre-routing (`EINVAL`/`EAFNOSUPPORT`/`ENETUNREACH`). Address-less UDP honors `Track::blocked` and `update_udp_peer` (skipping host verify when `peer_map` matches, `!ttl_set`, and `unique_udp_host_ip`). Addressed dgrams return `EPERM` on OUTPUT block, drop silently on later block/isolated/missing ns UDP, track `<= 16` `nat_back` entries, and append `IP_PKTINFO`/`IPV6_PKTINFO` for wide/wildcard srcs. Raw/tapped UDP run `rawicmp::before_io` + `take_errors` (retrying host ICMP once). Blocking stream sends wait on `POLLOUT`, return partial counts after progress, and raise `SIGPIPE` on initial `EPIPE` unless `MSG_NOSIGNAL`; dgram send claims ephemeral port.
- Ordinary inet `recv_with` checks `s.answers`, `pending_err` (non-`MSG_ERRQUEUE`), then UDP tap errors, using `hal::net::recvmsg_opt` and `RecvSink::Scatter` (`RecvErr::Sock` vs `Scatter`). `vconn` drops foreign dgrams; `translate_recv_addr` reverses mappings and tracks `<= 16` `seen` peers. On `EAGAIN`, rechecks `s.answers`, returns 0 for blocking dgram with `rd_shut`, else waits on `POLLIN`. Stream `MSG_WAITALL` loops (`wait_peek` raises `SO_RCVLOWAT` after `mark_rcvlowat()`; `recv_rest` handles `> 1 MiB` non-peek), saving later host errors to `pending_err`.
- BKL-free fast paths (`syscall/fast.rs`): `Fast::ppoll` (`<= 64` fds, no `sigmask`, matching `fast_epoch`/`fd_epoch`, `poll_allowed()`, zero-timeout `hal::poll`), `Fast::recvfrom` (`SOCK_STREAM`, `len > 0`, `addr == 0`, `flags & !MSG_DONTWAIT == 0`, `recv_eagain_allowed()`, zero-timeout `POLLIN` == 0 -> `EAGAIN`), and `Fast::getpeername` (`SOCK_STREAM`, `sockname(fd, true) == ENOTCONN` -> `ENOTCONN`).

### File I/O, batches and copy faults

- `rw` reads once; socket writes gather `<= 1 MiB`/message (empty scalar write sends empty dgram; stream `rw` loops in `1 MiB` pieces with `MSG_NOSIGNAL` after first; record gather faults fail message). `sendmmsg`/`recvmmsg` handle `<= 1024` 64 B records (`recvmmsg` rereads `nonblocking`, applies `MSG_DONTWAIT` on `MSG_WAITFORONE`, checks timeout per record). `scatter_received`/`copy_result`/`retry_user_pages` preserve consumed data across FUSE fills; failed control copy drops `rights` and sets `MSG_CTRUNC`; `SCM_RIGHTS` installs only after header writes succeed (`MSG_CMSG_CLOEXEC`).

### Socket options and ioctls

- Setters/getters cap at 256 B except `TCP_AO_*` (38–42) at 512 B (`TCP_AO_GET_KEYS` calls `hal::net::get_ao_keys`, 1 MiB cap -> `ENOBUFS`); `SO_DEVMEM_DONTNEED` reads fail `ENOPROTOOPT`. `SO_RCVTIMEO`/`SO_SNDTIMEO`/`*_NEW` validate 16 B `timeval` (`usec` `0..999999` `EDOM`, `< 0` sec -> immediate, `0` or `>= KTIME_MAX` -> unlimited).
- `SockOpts` (Unix/netlink) uses 212992 default, doubles plain sets (cap 212992, floors 4608/2304), checks initial-userns `CAP_NET_ADMIN` for `FORCE`/`SO_DEBUG`, netns `CAP_NET_RAW`/`NET_ADMIN` for priority `> 6`. Inet/netlink store `SO_PASSPIDFD` (`ENODATA` for `SO_PEERPIDFD`). Inet `SO_*BUFFORCE` check init-userns `CAP_NET_ADMIN`; `SO_RCVLOWAT` calls `FastInet::mark_rcvlowat()`; raw/tap opts precede filter checks; host `SO_RCVBUF` resyncs `RawIcmp::sync_rcvbuf`.
- `SO_ATTACH_BPF`/`EBPF` reject guest fds (`EBADF`/`EINVAL`); plain TCP `SO_ATTACH_FILTER` (`16` B `fprog`, `!filter_locked`, `1..=4096` insns) falls back on host `EPERM`, `bug::host_refuses_tcp_filters()`, or `deferred` via scratch UDP fd for exact `DROP_TCP` (`RET 0` on `TCP_CLOSE` without `SO_REUSEPORT`) or straight-line load-plus-`RET UINT_MAX` programs (`passes_all_tcp`) with no prior host filter (`SO_GET_FILTER` takes and returns **instruction counts** in `optlen` while copying instructions; `SO_DETACH_FILTER` checks `>= 4` B and `!filter_locked`). `SO_MARK` needs netns `CAP_NET_RAW`/`NET_ADMIN`; new-ns `AF_INET6` tracks `IPV6_V6ONLY` locally; `SO_BINDTODEVICE`/`IFINDEX` resolve in own ns (`ENODEV`, `CAP_NET_RAW` on rebind/clear); `SO_ERROR` drains tap + `icmp_err` + `pending_err` before host; `SO_TYPE` returns `SOCK_RAW` when `s.raw`.
- File ioctls (`F_SETFL`/`FIONBIO`/`FIOASYNC`) sync `FastInet`; netlink's 15 `CHANGING_IOCTLS` snapshot watched namespaces; inet `FIONREAD` checks `s.answers` front first. Interface ioctls check virtual devices -> ns loopback -> host (`SIOCGIF*`, `SIOCGIFCONF` 64 KiB cap; 9 setters read 40 B before `EPERM`); unhandled reach `stub::ioctl` -> `ENOTTY`. `SIOCADDRT`/`DELRT` parse 120 B `rtentry` / 80 B `in6_rtmsg` before netns `CAP_NET_ADMIN` (`EPERM`) and dispatch `RTM_NEWROUTE`/`DELROUTE` (`RTPROT_BOOT`) via `netdev::request`.

### DNS stub, low ports, forwarding, traffic, procfs and origdst

- VFS seeds `/etc/resolv.conf` (`127.0.0.53`, 0644) if `/etc` lacks it. `stub_capable` (init-ns nonraw UDP without `icmp`) intercepts `127.0.0.53:53` (v4/mapped-v4) up to `128` inflight queries via `hal::net::submit_dns` (Android single-thread `"dns-stub"` over `android_res_nsend` / 30 s poll `POLLIN|POLLHUP|POLLERR`; Linux per-query thread UDP/TCP; `servfail` on error). `deliver_dns` drains answers into `s.answers` (dropping only if queued bytes `> SO_RCVBUF`), calls `sync_fast()`, and wakes socket.
- `PortMap` maps init-ns low ports `1..1023` (default offset 10000; `STICKY` 120 s, `LINGER` 10 s, `ListenEvent` cap 32) and backs `map_dest` / `translate_peer` (on local host addrs). `forward_target`/`forward_socket`/`forward_all` wire init/new-ns listeners and bound UDP with PREROUTING NAT.
- `Traffic::account` counts init-ns payload (`IfStats` 5 s TTL / 1 s miss refresh, `mss = mtu - 52`) and `Protocols` (IPv4/mapped-v4, UDP, ICMP, TCP/MPTCP opens & `AttemptFails`). `proc_listing` renders `/proc/<pid>/net/{tcp,udp,icmp,raw}{,6}`; `sockstat`/`proc_snmp`/`proc_netstat`/`PROC_ARP` report live TCP/MPTCP/UDP/raw counts and Linux 6.12 `TcpExt`/`MPTcpExt` zeroed fields + `IpExt`.
- `origdst::Table` keys `(host_local, host_dest)` on connect (`120 s`, max 4096), claimed by `accept_host` for `SOL_IP`/`SOL_IPV6` `SO_ORIGINAL_DST` on TCP/MPTCP streams (`ENOENT` on miss, `optlen` unchanged).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process` (syscalls, `Fast::{ppoll, recvfrom, getpeername}`, `Machine::{port_mappings, take_listens, poll}`), `kernel/files` (`OpenFile::sync_fast_flags`, `FdTable::fast_inets`), `kernel/fileio` & `kernel/pipe` (socket `rw`/`send`/`recv`), `kernel/poll` (`readiness`, `arrivals`, `wake_objects`, `mark_epoll`), `kernel/time` (`deliver_dns`), `kernel/procfs` & `kernel/sysfs` (`/proc/<pid>/net/*`, `Traffic::get`), `kernel/route` (`traffic::outgoing_source`, attrs), `kernel/netlink` & `kernel/unix` (`SockOpts`, `Message`, `put_cmsg`, classic filters, `timeval`, `SO_PEERPIDFD`, `CHANGING_IOCTLS`), `kernel/rawicmp` (`sync_socket_state`/`sync_fast`, `traffic.account`).

### Outbound

- `appine_hal::net`, `kernel/netns`, `kernel/nft`, `kernel/rawicmp`, `kernel/process`, `kernel/files`, `kernel/fuse`, `kernel/signal`, `kernel/bug`, `kernel/sysctl`.

## Invariants and gotchas

- `InetSocket::fast` MUST stay declared before `lease` so `FastInet::drop` closes host fd before `Lease::drop` releases the port mapping.
- Every mutation to `icmp`, `udp_tap`, `deferred`, `answers`, `pending_err`, `listening`, or `OpenFile::flags` (`O_NONBLOCK`/`O_ASYNC`) MUST resync `FastInet` (`debug_assert_eq!` in `net::readiness`); `listen` publishes `listening` before host `listen`, and `SO_RCVLOWAT` / `wait_peek` call `mark_rcvlowat()` before host `setsockopt`.
- `try_direct_send_inet`/`try_direct_recv_inet` rely on BKL-held `Mm` borrow + `SOCK_NONBLOCK` host fds; `NetScratch` uses `Cell::take` to stay wait/FUSE-retry safe; release `SocketRef` borrows before `rawicmp` tap drains; keep `DeferredListen`/`ForwardListener` queues isolated from guest `accept4`; `wait_peek` exposes temporary host `SO_RCVLOWAT` to concurrent pollers.

## Confirmed bugs / technical debt

- `SockOpts` keeps fixed `BUF_DEFAULT` (212992) limits after guest core buffer sysctl writes.
- `sendmmsg` re-resolves numeric `fd` per record (post-send `msg_len` fault hides earlier progress and FUSE retry can repeat output); `recvmmsg` installs `SCM_RIGHTS` before outer `msg_len` store (unrecoverable fault leaks fds).
- On inet stream `MSG_WAITALL`, unrecoverable `recv_rest` scatter fault leaves piece consumed/uncounted; continuing drops earlier `control`/`flags`.
- `wait_peek` unconditionally restores saved `SO_RCVLOWAT` across an unlocked wait, risking clobbering concurrent updates.
- `connect` writes `guest_peer` before host `connect` (`EISCONN` makes `getpeername` return the rejected target).
- DNS stub `connect` ignores host `connect` errors; `recv_with` checks `s.answers` before `MSG_ERRQUEUE` (can consume a DNS reply).
- External DNAT relay (`forward.rs`) registers no `origdst::Table` entry (`SO_ORIGINAL_DST` loses pre-DNAT destination).
- Passthrough `SO_*BUFFORCE`, real-device `SO_BINDTODEVICE`, and clearing host binding ignore host errors / credential mismatches.
- `DeferredListen` (`DROP_TCP`) binds without host `listen` (immediate `ECONNREFUSED`), reuse-addr conflict can fail activation, packet-dependent/active-drop/`SO_REUSEPORT` filters exceed fallback, and `blackhole()` leaks host fds for process lifetime.

## Open questions

- Should UDP DNS queries from a new namespace have a route to `127.0.0.53:53` and traverse nftables?
- Which creation errno should `AF_PACKET` expose without `CAP_NET_RAW` (`EAFNOSUPPORT` vs Linux `EPERM`)?

## To verify

- Target Android kernels: privileged passthrough options, host TCP cBPF acceptance, and MPTCP `TCP_INFO` availability.
- Physical device: reachability of guest loopback listeners from other apps and `android_res_nsend` behavior across Private DNS and VPN changes.
