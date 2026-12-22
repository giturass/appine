# Socket layer (kernel/net) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/net"`
>
> Last distilled: 2026-12-17 (HEAD = a60d888f). D1–D8 were seeded by hand from the retired design doc
> §10 and the round records in `docs/rounds/`, so their sources cite rounds; later entries cite
> commits.

## Constraint index (compressed active decisions)

> Full text of D1–D4, D6–D8, D10, D12–D13, D16–D17, D19, D21 and D23–D26: `git show 1ea0c1ef9d686d7126bec2029fc928d4f6fdfc6b:.agents/decisions/kernel/net.md`

- **D1** — Guest TCP/UDP sockets pass through to nonblocking host sockets with kernel-emulated interruptible blocking and timeouts (no tun device), so host privilege limits apply and every guest-facing address path must undo namespace, port, NAT and DNS-stub rewrites (design review 2026-10-24, rounds 06, 180)
- **D2** — Raw ICMP/ICMPv6 is emulated on unprivileged host ping sockets with a per-namespace aggregation point that rebuilds IPv4 headers, echo IDs and ICMP errors for echo requests only, and the timer thread must keep polling those taps so raw sockets become readable (rounds 125, 128)
- **D3** — Netlink is answered in process (`NETLINK_ROUTE`, `NETLINK_GENERIC` `nlctrl`, `NETLINK_KOBJECT_UEVENT`, `NETLINK_SOCK_DIAG`), unimplemented protocols return `EPROTONOSUPPORT`, host interfaces/routes stay unchangeable, and single non-dump `RTM_GETLINK`/`RTM_GETROUTE` requests must be answered (rounds 06, 83, 91, 101; 39ea702, 7a13dd2)
- **D4** — Main and local routing tables are synthesized like Linux from `Machine::set_routes` (Android `LinkProperties`) or host `/proc/net/route` with `ip route get` using host source selection, and an empty route list empties the main table rather than falling back to synthesis (round 98)
- **D6** — Binding a port below 1024 tries the real port first, then fixed offsets (+10000, +20000, +30000, ephemeral), hiding the remap from the guest, notifying the app on the first non-loopback listen, and keeping a released port's host mapping for 120 s so `TIME_WAIT` surfaces as `EADDRINUSE` (rounds 156, 208)
- **D7** — Guest socket payload bytes and packets are counted per interface and protocol for `/proc/net/dev`, sysfs `statistics/`, netlink stats and `/proc/net/snmp` on both send and receive paths, skipping `MSG_PEEK` and the error queue (round 90)
- **D8** — `SO_ORIGINAL_DST` is answered for TCP (no TPROXY) from records keyed by the host 4-tuple registered before releasing the BKL so the peer cannot accept first, while `SO_MARK` is stored only for nftables (round 180)
- **D10** — `SO_RCVTIMEO` and `SO_SNDTIMEO` values of at least `KTIME_MAX` mean no timeout and read back as 0 to avoid deadline overflow, shared with `kernel/unix` (96cd8bd)
- **D12** — Socket Rust files read in a socket's life order (callers before helpers, `IPPROTO_*` above their first user, `/proc/net` last), so appending new code at the end of a file drifts from the layout (412ffba)
- **D13** — `net::rw` executes socket read/readv as one receive and write/writev as one message send or successive 1 MiB stream sends, suppressing `SIGPIPE` on later pieces and returning partial progress on subsequent `EPIPE` (b295644; 211a5867; 20137e4c; d053be24; 39e55b4b)
- **D16** — Blocking `connect` joins the wait on host `EALREADY`, honours `SO_SNDTIMEO` (returning `EINPROGRESS`/`EALREADY` on timeout), and returns `ERESTARTSYS` without a timeout or `EINTR` with one (5296a0a)
- **D17** — `PortMap` marks a mapped listen as reported only after confirming room in the 32-event queue so dropped events can be reported on a later listen (6adbd6c)
- **D19** — Link, address and route dumps pack into 3776-byte datagrams (one family per run, `NLMSG_DONE` alone), and `SHUT_RD`/`SHUT_RDWR` sets guest-side `InetSocket::rd_shut` (even on host `ENOTCONN`) so blocking datagram receives return 0 when empty (b3e134a)
- **D21** — After a refused blocking connect fails, the failure branch connects the host socket once more (ignoring `ECONNABORTED`) so the guest's next connect sends a fresh SYN (f6a82cc)
- **D23** — `SockOpts`, netlink options/autobind/pktinfo/creds, `SO_*TIMEO_NEW`, `getpeername`, `socketpair` errnos and `CAP_NET_ADMIN` checks on rtnetlink changes follow Linux rules, rejecting unknown netlink levels with `ENOPROTOOPT` (5d7b936, 7a13dd2)
- **D24** — `NETLINK_SOCK_DIAG` opens and answers like a 6.1 kernel without diag modules (`EOPNOTSUPP` for `TCPDIAG`/`DCCPDIAG`, `EINVAL` or `ENOENT` for `SOCK_DIAG_BY_FAMILY`/`SOCK_DESTROY`), honoring `NETLINK_CAP_ACK` and `NLM_F_ACK` (39ea702)
- **D25** — Unhandled `interface_ioctl` and `netns_ioctl` requests are counted in `kernel/signal`'s unimplemented-path table, while netlink `FIONREAD` stays uncounted because its `ENOTTY` matches Linux (99b4216)
- **D26** — Rtnetlink link, address and route changes notify subscribed groups (1, 5, 7, 9, 11) via pre/post namespace snapshot diffs (quadratic on large batches, deterministic dump encoding required, 1024-datagram `ENOBUFS` cap unless `NETLINK_NO_ENOBUFS`) on weakly registered `Kernel::rtnl_sockets` (7a13dd2)

## Active (full detail)

### D5: DNS goes through a stub at 127.0.0.53 answered asynchronously via HAL `submit_dns`
- **What**: The initial namespace intercepts only UDP DNS at 127.0.0.53, submits queries asynchronously through `appine_hal::net::submit_dns` (multiplexed on Android, host backend on Linux) retaining weak socket IDs, answer queues, SERVFAIL mapping, and timer wakes, connects or autobinds the host socket for a real local endpoint, caps in-flight queries at 128, and drops queued answers once `SO_RCVBUF` is exceeded.
- **Why**: Going through the system resolver preserves Android Private DNS, VPNs, and per-network routing while callback dispatch through HAL avoids per-query Android host threads and preserves socket and kernel completion boundaries.
- **Tradeoffs**: A closed socket's pending query can remain in flight until completion or timeout, answers can arrive out of order, overload drops queries for resolver timeout, payload lengths approximate skb accounting, and TCP/container DNS is not intercepted.
- **Watch out**: Never route a late reply by a reused socket number, preserve edited `resolv.conf` files, keep resolver backends independent of kernel lifetime, and leave raw/ping traffic to the host rather than the DNS stub.
- **Source**: rounds 06 (`06-m4`), 07 (`07-m5`); fe4bb2b; 73127176; 20137e4c; d053be24; 39e55b4b; f14ba567; c2cc3357

### D9: kernel/net covers internet sockets and socket syscalls; netlink, raw ICMP and routes are split out
- **What**: kernel/net covers `net.rs` (excluding netlink), `syscall/net.rs` (excluding netlink and `raw_recv`/`take_errors`), `portmap.rs`, `traffic.rs` and `origdst.rs` (keeping portmap and legacy route ioctls rather than splitting them out, with `kernel/net.md` tightened in place to 18,780 B), while netlink sockets belong to `kernel/netlink`, raw ICMP to `kernel/rawicmp` and routing tables to `kernel/route`.
- **Why**: Splitting netlink, raw ICMP, and routing tables brought `kernel/net.md` under budget, and a subsequent full source-verified refresh restored ~59% headroom while keeping tightly co-changing `portmap.rs`/`traffic.rs`/`origdst.rs` in one map.
- **Tradeoffs**: Changes spanning socket dispatch and netlink, raw ICMP or route lookups consult two maps, pre-split child decisions remain here (referenced by `kernel/netlink`, `kernel/rawicmp` and `kernel/route`), and nftables rules/evaluation stay in `kernel/nft`.
- **Watch out**: Socket option, send/recv, readiness and traffic default-route hooks must stay aligned with `kernel/rawicmp` and `kernel/route`, changing socket ioctls must run between `kernel/netlink`'s `rtnl_watched` and `rtnl_notify`, and nine confirmed socket bugs remain tracked in `kernel/net.md`.
- **Source**: c3df5d3 (bug list since updated by 58ce3df, 4e64e74, ce8a9ce, 5d23297, 5d7b936 and 7a13dd2); 0c1b416 (full refresh and the netlink split); 52dcc177; 211a5867; 20137e4c; d053be24; 60790c14; 39e55b4b; e0719858; f4140be4

### D11: Noninitial namespace binding policy lives with the namespace

- **What**: Keep low-port translation for the initial namespace and delegate guest overlap, v6-only and reuse policy to namespace bindings with the socket creator's euid.
- **Why**: Host port assignment alone cannot enforce guest bind semantics.
- **Tradeoffs**: Binding state is split between initial and virtual namespaces.
- **Watch out**: Both TCP listen and bind must consult the same guest identity.
- **Source**: ea08993, 3a90a0ef, 7fad509d

### D14: MSG_WAITALL waits for the whole length on TCP
- **What**: recv keeps reading and waiting between pieces until it has the length or meets nonblocking, a timeout, a signal, end of file or a host error, a peek re-reads from the head with the host's `SO_RCVLOWAT` raised for the wait, and recvfrom and recvmsg continue past 1 MiB piece by piece; MSG_TRUNC keeps the received length without copying payload, including continued MSG_WAITALL reads. After partial MSG_WAITALL progress, retain a consumed socket error for the next observation.
- **Why**: Fixed-size readers using MSG_WAITALL got short reads, and `MSG_PEEK|MSG_WAITALL` returned corrupted data, once data arrived in more than one piece.
- **Tradeoffs**: A peek that cannot fit in the receive buffer returns a prefix where Linux blocks, and AF_UNIX has its own receive path.
- **Watch out**: Another thread polling the socket sees the raised `SO_RCVLOWAT` while a peek waits, and a fault on a later piece loses that piece's data.
- **Source**: 58ce3df; 211a5867; 20137e4c; d053be24; 39e55b4b, a1fd0beb

### D15: recvmsg and sendmsg check iovecs in `import_iovec`'s order
- **What**: A negative length is `EINVAL`, an iovec reaching past 2^48 (arm64's `TASK_SIZE_MAX`) is `EFAULT`, and the total is cut to `MAX_RW_COUNT` by shortening the iovec that reaches it. Pin the original description across waits and batched receives, retry faulting copyouts for that socket and return the count of completed records on interruption.
- **Why**: recvmsg summed the guest's iovec lengths unchecked and accepted negative lengths.
- **Tradeoffs**: `TASK_SIZE_MAX` is fixed at 48-bit addresses, where a 52-bit Linux accepts up to 2^52.
- **Watch out**: sendmsg shares `read_msghdr` and returns the same new errors.
- **Source**: 09188ec, 849bf98a, 4309ef58, 11816722

### D18: Inet binds check their family before the host sees it
- **What**: `inet_bind_addr` checks every inet bind first: a sockaddr shorter than the family's is `EINVAL`, IPv4 takes `AF_INET`, or `AF_UNSPEC` with `INADDR_ANY` rewritten to `AF_INET`, and otherwise `EAFNOSUPPORT`, raw IPv4 ignores the family, and IPv6 takes only `AF_INET6` (`EINVAL` for raw, `EAFNOSUPPORT` otherwise), so the host only ever sees `AF_INET` or `AF_INET6`. Validate sendto's guest destination before routing or forwarding to the host, and retain the selected bound address for wildcard connections.
- **Why**: An `AF_UNSPEC` bind passed to the host oopsed the development VM's kernel and hung Appine, and other bogus families got the host's (AppArmor's) error instead of Linux 6.1's.
- **Tradeoffs**: Rebinding a raw socket to a different address requires a replacement host ping socket (D22), and sendto's destination checks must track Linux's family rules.
- **Watch out**: Programs relying on the host accepting an odd bind family now get Linux's error, and differential cases that bind with `AF_UNSPEC` need an unconfined native side, since a confined one can still hit the AppArmor oops.
- **Source**: 0b2c3c8, a1fd0beb

### D20: accept4 installs only a complete socket, and socket timeouts are parsed strictly
- **What**: accept4 checks fd and flags, reserves an fd before resolving and waiting on the listener, writes the address before installation, releases reservations on errors, inherits timeouts and v6only, and returns EINTR for interrupted timed accepts while retaining strict timeout parsing. Reserve a bounded slot before accepting, honoring both RLIMIT_NOFILE and nr_open.
- **Why**: accept4 installed the fd before writing the address and took a connection before finding no free fd, accepted sockets lost the listener's timeouts, and the lenient parser let a negative timeout block forever.
- **Tradeoffs**: A supplied address with a NULL length is EFAULT, including recvfrom after consuming data, and a kernel panic between reserve and fill can leave a reservation until the process ends.
- **Watch out**: Other wait-then-install paths still choose slots without reserving them; preserve the existing short-timeout EINVAL, invalid-microseconds EDOM and negative-seconds-as-zero rules.
- **Source**: 5d23297; 4e01f78b; 20137e4c; d053be24; 39e55b4b, 576501d3, 661d5f01

### D22: Raw ICMP rebinds preserve socket options and connected-state checks

- **What**: Route each send attempt through the raw helper and replace the host ping fd when an eligible guest rebind changes the address.
- **Why**: A host ping socket cannot directly reproduce repeated guest raw binds.
- **Tradeoffs**: Rebinding may create and configure a replacement descriptor.
- **Watch out**: Check connected state before translation and restore option ordering.
- **Source**: dcacfb6, 515ecd7f, 11cb85a0

### D27: Socket filters retain Linux checks even when the host refuses TCP attachment
- **What**: Inet and Netlink share classic-filter import, validation and instruction-count readback, with inet using `hal::net::get_filter` for host-installed programs and passing retained filters to accepted sockets.
- **Why**: `SO_GET_FILTER` counts instructions, while newer hosts can refuse TCP filter attachment and disrupt Docker's published ports.
- **Tradeoffs**: Validation can require a scratch UDP socket, a retained TCP drop filter defers listening with a private DNAT queue until detach or a pass filter, and Unix returns `ENOPROTOOPT` for `SO_GET_FILTER`.
- **Watch out**: Check capabilities, option length, the inet host filter lock and program validity in Linux order, read at most 4096 instructions before byte-capped dispatch, keep `SO_ATTACH_REUSEPORT_CBPF` on its direct host path, and use test hook 14 to force TCP refusal.
- **Source**: c65da9d (recorded in 0c1b416); 52dcc177; 20137e4c; d053be24; 39e55b4b, a1fd0beb, f7ddba97, c8a9ac64

### D28: Legacy route ioctls translate into namespace route requests

- **What**: SIOCADDRT and SIOCDELRT decode arm64 IPv4/IPv6 structures, check namespace CAP_NET_ADMIN, translate Linux’s masks, metrics, labels and gateway rules, and reuse `netdev::request` with rtnetlink notifications.
- **Why**: BusyBox and net-tools route use these ioctls rather than rtnetlink.
- **Tradeoffs**: Only virtual-device routes change, unreachable and IPv6 source routes are refused, and MTU/window/IRTT flags are ignored.
- **Watch out**: Structure offsets are arm64-specific, and IPv4 unicast classification approximates the local table from interface addresses.
- **Source**: 29e59fd3; 20137e4c; d053be24; 39e55b4b

### D29: Device binding is resolved in the socket's network namespace

- **What**: Store the bound interface index on the socket and accepted children and forward only eligible real host-device bindings.
- **Why**: Virtual and host interface indices need not identify the same device.
- **Tradeoffs**: The guest maintains its own bound-device state.
- **Watch out**: Resolve names and indices against the socket's namespace.
- **Source**: 76da8eff

### D30: MPTCP sockets are counted with TCP in `/proc/net/snmp` and `/proc/net/sockstat`

- **What**: `Traffic::account`, `proc_snmp`, `sockstat`, `connect` and `accept_host` match both `IPPROTO_TCP` and `IPPROTO_MPTCP` while keeping `InetSocket::proto == IPPROTO_MPTCP` intact for `SO_PROTOCOL` and socket options.
- **Why**: Strict `IPPROTO_TCP` checks omitted MPTCP sockets (used by default by Go 1.24+ listeners) from SNMP and sockstat counters, disagreeing with Linux 6.1 and `/proc/net/tcp`.
- **Tradeoffs**: Each TCP-MIB site must accept MPTCP explicitly, and multi-subflow MPTCP connections are approximated as one TCP connection per guest socket.
- **Watch out**: `tcp_state()` relies on host `IPPROTO_TCP` `TCP_INFO` support on MPTCP sockets, and hosts without `IPPROTO_MPTCP` skip the live guest test path.
- **Source**: 0bc5207a

### D31: Connected-UDP sends evaluate `world()` lazily and fast-path `update_udp_peer` via cached `peer_map`

- **What**: Evaluate `cx.kr().world()` lazily in `syscall::net::send`, skip `implicit_bind`/`ensure_bound` when already bound, and update `vconn` in place in `update_udp_peer` without a host `getpeername` when `peer_map` matches, `!ttl_set`, and `unique_udp_host_ip` holds (clearing `peer_map` on DNS stub connect or reconnect failure).
- **Why**: Address-less sends on connected UDP sockets targeting a non-initial network namespace allocated `Vec<Rc<NetNs>>` via `world()` and executed a host `getpeername` syscall on every datagram.
- **Tradeoffs**: Mixed-IP shared UDP ports and `ttl_set` (traceroute) sockets still take the host `getpeername` fallback.
- **Watch out**: Any path rebinding a UDP host socket outside `connect` or `update_udp_peer` must clear `peer_map` to avoid keeping a stale cached peer endpoint.
- **Source**: b38371ff

### D32: Socket I/O reuses per-thread `NetScratch` with `RecvSink::Scatter` and direct hot-page `SOCK_STREAM` iovecs

- **What**: Reuse a per-thread 256 KiB-capped `NetScratch` RAII buffer across `recv`, `sendto`, `sendmsg`, and `rw`, scatter inet receives directly into guest iovecs via `RecvSink::Scatter`, and bypass scratch copies on hot-page `SOCK_STREAM` transfers via `translate_iovecs` and `hal::net::{sendmsg,recvmsg}_iov` with no `RefCell` borrows held across waits.
- **Why**: `syscall/net.rs` previously allocated and zero-filled up to 1 MiB per socket I/O call (even on nonblocking `EAGAIN`) and allocated a second `Message::data` buffer on every receive.
- **Tradeoffs**: Retains up to 256 KiB per thread doing socket I/O, requires callers to read only overwritten `[..got]` bytes, and falls back to `NetScratch` for cold, CoW, FUSE, or >64-span stream transfers.
- **Watch out**: Never cache translated host page pointers across `wait_host` or omit `need_addr` for `vconn`, UDP `seen`, or `Traffic::account` paths.
- **Source**: 4dd64f02

### D33: Listen events capture the host bind address

- **What**: At listen time, record the host bind IP, dual-stack wildcard status and bound interface index in `ListenEvent`.
- **Why**: A port number alone cannot tell the notification which address another device can use to reach the listener.
- **Tradeoffs**: Each queued event carries the socket's address and interface metadata.
- **Watch out**: Deduplication by port pair can leave the first address visible after a rebind.
- **Source**: 118e3d96

### D34: The port-mapping list comes from live leases

- **What**: List each live mapping once, including original-port binds and shared leases, sorted by protocol, host port and guest port.
- **Why**: Listen notifications can outlive a binding or omit sockets that share it.
- **Tradeoffs**: The registry covers low ports in the initial network namespace.
- **Watch out**: Exclude released mappings during the 120-second reuse interval so closed services disappear immediately.
- **Source**: 46f3f5e5

### D35: The shared socket layer handles peer pidfd options

- **What**: Inet and Netlink store `SO_PASSPIDFD` locally, and the shared `SO_PEERPIDFD` getter returns `ENODATA` for non-Unix or peerless sockets or reserves a Unix peer fd and installs it after successful copyout.
- **Why**: Local handling gives older hosts Linux 6.12 option semantics and prevents a failed copyout from leaving an installed fd.
- **Tradeoffs**: The guest owns the pass flag and rejects writes to the read-only peer option with `ENOPROTOOPT`.
- **Watch out**: Linux 6.12 permits short peer-fd reads and accepts the pass flag on Inet and Netlink, both of which later kernels restrict.
- **Source**: cbae4705

### D36: Linux 6.12 socket options and TcpExt counters

- **What**: Reject `MSG_SOCK_DEVMEM` on receive with `EOPNOTSUPP`, strip it on host sends, raise the option buffer to 512 bytes only for TCP-AO options 38–42, and append `TCPPLBRehash` and the five `TCPAO*` counters as zeros in `/proc/net/netstat`.
- **Why**: Linux 6.12 TCP-AO records exceed the ordinary 256-byte buffer, and guests expect the Linux 6.12 TcpExt field order.
- **Tradeoffs**: Guests get consistent device-memory errors across hosts, with `ENOPROTOOPT` for `SO_DEVMEM_DONTNEED` reads on all families and writes on Inet even where Linux accepts a no-op.
- **Watch out**: Route `TCP_AO_GET_KEYS` through `hal::net::get_ao_keys` to preserve the caller's selectors and record stride.
- **Source**: 390d1d60

### D37: Local-address checks reuse `netdev`'s cached host interface snapshot

- **What**: `is_local` queries `crate::netdev::host_interfaces()` instead of calling `appine_hal::net::interfaces()` directly, reusing the 100 ms host interface snapshot.
- **Why**: Direct HAL calls in `is_local` bypassed `netdev`'s host interface cache and repeated host `getifaddrs` queries.
- **Tradeoffs**: Inherits the 100 ms host interface freshness window on non-Android hosts.
- **Watch out**: Newly assigned host IP addresses on Linux hosts without `set_routes` callbacks can take up to 100 ms to be recognized as local.
- **Source**: b0e174f1

### D38: `FastInet` owns the host socket fd and mirrors atomic state for BKL-free fast paths

- **What**: Own and close the host fd in `Arc<FastInet>` on `InetSocket::fast` (declared before `lease`) with `Weak<FastInet>` in per-thread `Fast` snapshots and an atomic `NONBLOCK|ASYNC|EPOLL|NO_POLL|RCVLOWAT|LISTENING` bitmask synced via `InetSocket::{fast_no_poll, sync_fast, set_pending_err, take_pending_err}` and `FastInet::{sync_file_flags, sync_socket_state, mark_epoll, mark_rcvlowat, replace_fd}`, publishing `LISTENING` before host `listen()` and `RCVLOWAT` before host `setsockopt(SO_RCVLOWAT)`.
- **Why**: Lock-free `ppoll`, `recvfrom`, and `getpeername` need safe host-fd access and socket-state filtering without borrowing `Rc<RefCell<Socket>>` or delaying host-fd closure past `close()`.
- **Tradeoffs**: Every BKL mutator of `icmp`, `udp_tap`, `deferred`, `answers`, `pending_err`, or `listening` must resync `FastInet`, and `mark_epoll` and `mark_rcvlowat` are sticky for the socket's lifetime.
- **Watch out**: Missing a `sync_fast()` call on a new BKL-only socket state path risks stale fast-path hits (checked by `debug_assert_eq!` in `net::readiness`), and reordering `InetSocket::fast` after `lease` would release port-map leases before closing the host fd.
- **Source**: a956e6b7

## Superseded

- ~~DNS stub queries are resolved synchronously in the sending thread (rounds 06, 07)~~ → replaced by **D5** in fe4bb2b (2026-11-05)
- ~~Internet and netlink sockets are one kernel/net module (D9, c3df5d3)~~ → replaced by **D9** and kernel/netlink **D1** in 0c1b416 (2026-11-11)
- ~~D9 combined ownership of raw ICMP and routing tables in kernel/net (0c1b416)~~ → replaced by **D9**, kernel/rawicmp **D1** and kernel/route **D1** in e0719858 (2026-11-22)
- ~~A socket error consumed after a partial MSG_WAITALL read is lost, and sendto destinations reach routing unchecked~~ → replaced by **D14** and **D18** in a1fd0beb (2026-11-23)
- ~~Retaining a host-refused filter solely for readback~~ → replaced by **D27** in f7ddba97 (2026-11-24)
- ~~A bound raw socket can rebind only to the same host address~~ → replaced by **D22** in 11cb85a0 (2026-11-26)
- ~~Per-query Android host threads in the DNS stub (D5 in part, fe4bb2b)~~ → replaced by **D5** in f14ba567 (2026-12-13)
