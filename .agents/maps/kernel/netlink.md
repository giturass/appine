# kernel/netlink Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/netlink.md` for the paired decision history (pre-split decisions remain in `.agents/decisions/kernel/net.md`: D3, D24, D26, and the netlink halves of D19 and D23).
>
> Verified: 2026-12-20 (full refresh: 4 research concerns, 14 claims independently verified — 13 confirmed, 1 partial patched, 0 refuted)

## Responsibilities

The guest's `AF_NETLINK` transport runs in process: assigning ports, validating socket options, dispatching kernel requests across `NETLINK_ROUTE`, `NETLINK_GENERIC`, `NETLINK_NETFILTER`, `NETLINK_SOCK_DIAG`, and `NETLINK_KOBJECT_UEVENT`, delivering peer unicast datagrams, and queuing replies, resumable dumps, and multicast notifications.

Root: the netlink sections (`NetlinkSocket`, `NetlinkItem`, `NetlinkDump`, `DumpMessages`, `route_request`, `generic_request`, `sock_diag_request`, `configure_host_link`, `Snapshot`, `NotifyCause`, `RtnlNote`, `message`/`attr`) in `core/kernel/src/net.rs`, plus the `netlink_*` functions, `rtnl_*`/`nft_notify`/`notify_netlink`/`CHANGING_IOCTLS`/`KernelHost`, and `Socket::Netlink` dispatch arms in `core/kernel/src/syscall/net.rs` (alongside the `write_proc` `disable_ipv6` hook in `core/kernel/src/syscall/fs.rs`, poll integration in `core/kernel/src/syscall/poll.rs`, and `mq_notify` integration in `core/kernel/src/syscall/mqueue.rs`).

Outside the module: shared socket syscall dispatch, ioctl implementation, `SockOpts`, and the `net.rs` unit-test module (`kernel/net`); virtual devices, address/route configuration, and `nsid` (`kernel/netns`); host routes, `route_message`, `route::get`, and `rule_messages` (`kernel/route`); nftables transactions and `SetElemDump` (`kernel/nft`); `mq_notify` timers/queues (`kernel/ipc`); `appine_hal::net` (`hal`).

## Key types

- `NetlinkSocket` (`net.rs`) — stores `protocol`, `ty` (`SOCK_RAW` or `SOCK_DGRAM`), `pid` (0 until bound/autobound), `dst_pid`, `dst_group` (1-based, 0 none), creation `net: Option<Rc<NetNs>>`, `uid`/`gid`, `groups: Option<u64>`, `flags: u32` (`SOL_NETLINK` bits), `ext_ack`/`cap_ack`, `passcred`, `filter: Option<Vec<u8>>` + `filter_locked`, `opts: SockOpts`, `rcvtimeo`/`sndtimeo`, FIFO `queue: VecDeque<NetlinkItem>`, `queued_bytes`, `arrivals`, and `overrun: Cell<bool>`.
- `NetlinkItem` & `NetlinkDump` (`net.rs`) — `Datagram(Vec<u8>, u32)` (payload + multicast group) or `Dump(NetlinkDump::{Messages(DumpMessages), SetElems(nft::SetElemDump)})`.
- `Kernel::rtnl_sockets` (`kernel.rs`) — `Vec<Weak<RefCell<Socket>>>` across all five netlink protocols, shared by port lookup, `rtnl_watched`, `rtnl_notify`, and `nft_notify`.
- `KernelHost` (`syscall/net.rs`) — implements `Host` with `net`, `cred`, `pid_ns`, `fds`, `proc_pid`, `comm`, `watched`, and staged `RtnlNote`/`NftNote` buffers; `Link` pairs base host interfaces or virtual `netdev::View`s with optional peer NSID.
- `Snapshot`, `NotifyCause`, `RtnlNote`, & `ConfigureResult` (`net.rs`) — encoded link/address/route snapshots, request cause metadata (`wants_echo`), `(group, msg, echo)` diffs, and configuration result carrying sender echoes.

## Public entry points

- **Syscall handlers (`syscall/net.rs`, `net.rs`)**: `netlink_bind`, `netlink_connect`, `netlink_setsockopt`, `netlink_getsockopt`, `netlink_send`, `NetlinkSocket::{enqueue, enqueue_item, dequeue, handle, readiness, arrivals, wake_objects}`.
- **Route/device helpers & broadcasters (`net.rs`, `syscall/net.rs`)**: `configure_host_link`, `message`, `attr`, `rtnl_watched`, `rtnl_notify`, `rtnl_snapshot_ns`, `rtnl_notify_ns`, `nft_notify`, `CHANGING_IOCTLS`.

## Data flow / lifecycle

### Creation, port ownership, and socket names

- `socket` accepts `SOCK_RAW` or `SOCK_DGRAM` with `NETLINK_ROUTE`, `NETLINK_GENERIC`, `NETLINK_NETFILTER`, `NETLINK_SOCK_DIAG`, or `NETLINK_KOBJECT_UEVENT` (unknown type flags -> `EINVAL`, unsupported base types -> `ESOCKTNOSUPPORT`, unsupported protocols on valid types -> `EPROTONOSUPPORT`), sets `uid`/`gid` and `net` (`None` for boot ns), prunes dead `Kernel::rtnl_sockets`, and registers weakly. `listen`, `accept4`, `shutdown`, and `socketpair` return `EOPNOTSUPP`; `FIONREAD` returns `ENOTTY`.
- `netlink_bind` requires `>= 12`-byte `AF_NETLINK` address (`EINVAL`), rejects explicit held ports in `(net, protocol)` (`EADDRINUSE`), and requires rebinds to repeat the exact bound `pid` (even `0` fails `EINVAL` once bound). Unbound zero `pid` and `netlink_autobind` call `netlink_alloc_pid`, trying the caller's PID-ns TGID before a shared descending atomic `ROVER` starting at `-4097`. Nonzero `NETFILTER` masks and `ROUTE` groups `30`/`31` require ns-owner `CAP_NET_ADMIN`; binding `0` keeps `s.groups == None`, while nonzero masks replace the low 32 bits preserving groups `33–36` on `ROUTE`. `getsockname` reports `(pid, low32_groups)`.
- `netlink_connect` handles a 2-byte `AF_UNSPEC` disconnect (`dst_pid = 0, dst_group = 0`) without autobinding; otherwise `netlink_dst` checks `>= 12` bytes/`AF_NETLINK`, selects the lowest 1-based group bit (`0` if empty), requires ns-owner `CAP_NET_ADMIN` when `pid != 0 || group != 0`, autobinds, and saves `(dst_pid, dst_group)`. `getpeername` encodes `dst_pid` and `1 << (dst_group - 1)` (or `0, 0`).

### Socket options

- **`SOL_SOCKET` (`syscall/net.rs`, `net.rs`)**:
  - Reports `SO_TYPE`, `SO_PROTOCOL`, `SO_DOMAIN`, `SO_ACCEPTCONN` (`0`), `SO_PEERCRED` (`0, -1, -1`), `SO_PEERPIDFD` (`ENODATA`), `SO_PASSCRED` (`>= 4` B on set), `SO_PASSPIDFD` (stored in `SockOpts`, emits no ancillary data), and `SO_ERROR` (consumes `s.overrun.take()` as positive `ENOBUFS`).
  - `SO_ATTACH_FILTER` validates classic BPF on a temporary host `AF_INET`/`SOCK_DGRAM` socket without capabilities and retains `s.filter`; `SO_GET_FILTER` treats `optlen` as instruction count (`0` queries count, `0 < room < n` -> `EINVAL`, else `n * 8` B); `SO_DETACH_FILTER` clears or returns `ENOENT`; `SO_LOCK_FILTER` permanently blocks attach/detach/unlock/`SO_ATTACH_BPF` (`EPERM`); `SO_ATTACH_BPF` validates `len == 4` and open guest fd (`EBADF`) before returning `EINVAL`.
  - `SO_RCVTIMEO`/`SO_SNDTIMEO` (plus `*_NEW`) map `<= 0` seconds `< 0` -> `Some(Duration::ZERO)` (immediate expiry, reads back `0`), zero or `>= KTIME_MAX` -> `None`. `SO_RCVBUF` defaults to `212,992` B (`BUF_DEFAULT`), capping plain unsigned input at `212,992` before doubling and flooring at `2,304` (`SO_RCVBUFFORCE` requires init-ns `CAP_NET_ADMIN`, uncapped). Generic/unknown options require `>= 4` B on set before `ENOPROTOOPT`.
- **`SOL_NETLINK` (`syscall/net.rs`)**: Setters default `< 4` B values to `0`; all 7 flag getters require `room >= 4` (`EINVAL`).
  - `NETLINK_ADD_MEMBERSHIP`/`DROP_MEMBERSHIP` allocate `s.groups.get_or_insert(0)` *before* checking `1..=ngroups()` (`36` for `ROUTE`, `32` else; `EINVAL`) and `ADD`'s admin check on `ROUTE` groups `30`/`31`; `NETLINK_LIST_MEMBERSHIPS` reports `0` before allocation and `8` (`ROUTE`) or `4` bytes thereafter even when `room == 0`.
  - `NETLINK_PKTINFO`, `NO_ENOBUFS`, `CAP_ACK`, `EXT_ACK`, `GET_STRICT_CHK`, `BROADCAST_ERROR`, and `LISTEN_ALL_NSID` (requires ns-owner `CAP_NET_BROADCAST` to set or clear) update socket flags/booleans.

### Send, receive queue, dumps, and poll

- `netlink_send` caps `sendto`/`sendmsg`/`rw` payloads at `MSG_MAX = 1 MiB` (`sendmsg` copies up to `4,096` control bytes beforehand so bad `msg_control` faults), resolves nonempty `addr` via `netlink_dst` or reuses connected `(dst_pid, dst_group)`, autobinds, and routes:
  1. `dst_group != 0` -> silently consumes (`Ok(len)`), even if `dst_pid != 0`.
  2. `dst_pid != 0` -> enqueues `(data, 0)` directly (self) or onto peer (`ECONNREFUSED` if missing; drops silently if peer queue full while still waking peer).
  3. `dst_pid == 0 && dst_group == 0` -> `ROUTE`/`GENERIC`/`SOCK_DIAG` split messages on `len.next_multiple_of(4)` (stopping on `len < 16` or past end); `NETFILTER` receives the whole datagram; `KOBJECT_UEVENT` silently consumes.
- `enqueue_item` charges `256 B` (`SKB_OVERHEAD`) overhead, skips empty dumps (queuing 0-byte `Datagram`s), admits the first item on an empty FIFO above `SO_RCVBUF`, else drops over-budget items and latches `overrun` unless `NETLINK_NO_ENOBUFS` is active, incrementing `arrivals` on enqueue.
- `NetlinkSocket::dequeue(max, peek)` returns full `Datagram`s (clearing charge on `!peek`), packs `DumpMessages` up to `min(max, 32768)` through section end (always `>= 1` message), or packs `SetElemDump` elements up to `min(max, 3776)` (sharing empty `NEWSETELEM` + 20 B `NLMSG_DONE` when fitting `max`). Partial dump reads release consumed bytes and bump `arrivals` (`EPOLLET`); final drain pops and clears overhead without bumping `arrivals`; `peek` preserves cursor, charge, and `arrivals`.
- `recv_with`/`recv_into` check `s.overrun.take()` (`ENOBUFS`) *before* `dequeue` (even on `MSG_PEEK`), set `MSG_TRUNC` when truncated and return full selected length when input `MSG_TRUNC` is set (`0`-byte `MSG_PEEK | MSG_TRUNC` sizes the first unit), emit PID `0` source + `NETLINK_PKTINFO` + `SCM_CREDENTIALS` (`0`, `uid_out(0)`, `gid_out(0)`), and set `MSG_CTRUNC` on cmsg truncation/fault. `MSG_DONTWAIT`/`MSG_ERRQUEUE` force nonblocking; empty blocking reads fix deadline once and wait via `Cx::wait_objects`. `readiness` = `POLLOUT | (POLLIN if queued) | (POLLERR if overrun)`; `arrivals` = `[s.arrivals, 0]`.
- `mq_notify(SIGEV_THREAD)` stores `(sock, 32 B cookie)` (`syscall/mqueue.rs`); `mq_timedsend` consumes the one-shot registration before calling `send_cookie`, which ignores `enqueue` failure while unconditionally calling `request_wake_object`.

### Route queries, strict validation, and notifications

- `KernelHost::links` merges `netdev::base` (`txqlen` via hal, `1,000` fallback; `65,536`/`1,500` fixed MTU) and `netdev::views`, allocating cross-ns peer NSIDs via `netdev::nsid_alloc`. `netdev::tables` merges virtual and host/`lo` routes.
- `ROUTE` requires `NLM_F_REQUEST` and `ty >= 16` (`RTM_MAX = 123`, `RTNLGRP_MAX = 36`; unimplemented non-GET types in `16..=123` return `EPERM` without `CAP_NET_ADMIN`, else `EOPNOTSUPP`), treats *either* `NLM_F_DUMP` bit as dump, and invokes `KernelHost::configure` -> `netdev::request` first (`configure_host_link` accepts no-op `IFLA_IFNAME`/`IFLA_MTU`/`CHANGEABLE`-delta-0 on boot host links, rejecting real changes with `EOPNOTSUPP`). `NLMSG_ERROR` caps (`NLM_F_CAPPED`) ACKs and `NETLINK_CAP_ACK` errors and attaches `NLMSGERR_ATTR_MSG`/`OFFS` under `NETLINK_EXT_ACK`.
- **Dumps & single queries**: Link/addr/route/empty-neigh dumps put `NLMSG_DONE` in a trailing section (`NLM_F_DUMP_FILTERED` on strict filtered `GETADDR` / active strict `GETROUTE`, unmarked on `GETLINK`), while `RTM_GETRULE` uses `DumpMessages::with_done` to pack `DONE` with the final rules (`AF_MAX = 46`). Strict walkers (`route::attrs_strict`) reject nonzero padding/header fields and leftover attr bytes:
  - **Links**: filters `IFLA_MASTER` + `IFLA_LINKINFO` kind; single `GETLINK` checks `index > 0` before `IFLA_IFNAME`.
  - **Addresses**: strict `IFA_TARGET_NETNSID` validated (`u32`) and discarded; single `GETADDR` IPv6-only (`IFA_LOCAL` > `IFA_ADDRESS`).
  - **Routes**: strict dump (`RTA_TABLE`/`RTA_OIF`/`RTM_F_CLONED`) sets `NLM_F_DUMP_FILTERED` on all strict records and checks missing `OIF` (`-ENODEV`) / missing table (`-ENOENT`); single `route::get` uses `ERANGE` on short IPv4 `RTA_DST`/`RTA_SRC` vs `EINVAL` on IPv6 (`ERANGE` on short `GATEWAY`/`PREFSRC`/`IIF` in both).
  - **NSIDs & Neighbours**: `RTM_GETNSID` prefers `PID` > `FD` (`KernelHost::net_of`, read-only `netdev::nsid`, `-1` if unassigned, `TARGET_NSID` rejected with `EINVAL`); `GETNEIGH` dump returns `DONE(0)`, while single `GETNEIGH` validates `16..28` header (`EINVAL` compatibility exception) and `NDA_DST` before `EAFNOSUPPORT`, ending in `ENOENT`.
- **Notifications**: `rtnl_watched` deduplicates namespaces with `NETLINK_ROUTE` members of groups `1, 5, 7, 9, 11`. `Snapshot::changes` emits `NEWLINK` (ignoring `IFLA_STATS*`), `DELADDR`/`NEWADDR` (`addr_identity`), `DELROUTE`/`NEWROUTE` (`route_identity`; `NLM_F_REPLACE` / `CREATE|APPEND` / `CREATE|EXCL` flags), and `DELLINK`. Only direct IPv4-addr and route changes carry `(seq, port, echo)` (links, IPv6 addrs, and indirect changes have zero seq/port and no echo). `rtnl_notify` and `nft_notify` share `notify_netlink` (pruning `rtnl_sockets`, dropping borrows before `request_wake_object`). `CHANGING_IOCTLS` (15 ioctls) wraps `socket_ioctl`, and `write_proc` wraps `NetConf` `disable_ipv6` via `rtnl_snapshot_ns`/`rtnl_notify_ns` (`seq = 0, port = 0`).

### nftables, generic netlink, and `SOCK_DIAG`

- `KernelHost::netfilter` supplies `proc_pid` and NUL-trimmed `comm` to `nft::handle_with_notes`, triggering `forward_all` when boot-ns `nft.generation` changes and broadcasting `NftNote`s on `NFNLGRP_NFTABLES` (group `7`) via `nft_notify`.
- `generic_request` requires *both* `NLM_F_DUMP` bits, models `nlctrl` (`ID = 16`, `version = 2`, `2` ops, `notify` group), resolves `name` before `ID` on `GETFAMILY` and `ID` before `name` on dump-only `GETPOLICY` (`NLMSGERR_ATTR_OFFS` on unknown op), validates numeric prefixes/16 B names (`ERANGE`), and packs `DONE` via `DumpMessages::with_done`.
- `sock_diag_request` rejects `TCPDIAG_GETSOCK`/`DCCPDIAG_GETSOCK` (`EOPNOTSUPP`), returns `EINVAL` on `SOCK_DIAG_BY_FAMILY`/`SOCK_DESTROY` with `< 18 B` or `family >= AF_MAX (46)` else `ENOENT`, and honors `CAP_ACK` without extack.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/net` (socket dispatch, ioctl brackets, legacy route ioctl builders), `kernel/poll` (`readiness`, `arrivals`, `wake_objects`), `kernel/fileio` (`write_proc` `disable_ipv6`), `kernel/sysfs` (`operstate`), `kernel/ipc` (`mq_notify(SIGEV_THREAD)` cookie delivery), `kernel/netns` (`configure_host_link`, `attr`), `kernel/route` (`attr`), `kernel/nft` (`message`, `attr`, `NetlinkItem`/`DumpMessages`).

### Outbound

- `kernel/net` (`SockOpts`, `timeval`, `traffic`, `forward_all`), `kernel/route` (`attrs`, `attrs_strict`, `host_routes`, `route_message`, `get`, `rule_messages`), `kernel/netns` (`netdev::{request, base, views, tables, interfaces, nsid, nsid_alloc}`, link/addr encoders, `forwarding_v4`/`route_localnet_v4`), `kernel/nft` (`handle_with_notes`, `SetElemDump`, `NFNLGRP_NFTABLES`), `kernel/cred` / `kernel/pidns` / `kernel/process` / `hal`.

## Invariants and gotchas

- `Kernel::rtnl_sockets` indexes all 5 netlink protocols (`notify_netlink` must drop each socket borrow before `request_wake_object` and `notify_proto` returns `true` on group match even if queue admission drops the message).
- Failed `ADD_MEMBERSHIP`/`DROP_MEMBERSHIP` leaves `s.groups = Some(0)`, switching `NETLINK_LIST_MEMBERSHIPS` size from `0` to `4`/`8`; `Snapshot::changes` collapses intermediate steps and deduplicates `kept` by `route_identity`; strict `RTM_GETROUTE` dumps mark all records `NLM_F_DUMP_FILTERED` even when unfiltered while `DONE` checks `f.active()`.

## Confirmed bugs / technical debt

- Group sends (`dst_group != 0`) return `Ok(len)` without delivering; peer unicast delivers with kernel metadata (`pid = 0`, `uid_out(0)`, `gid_out(0)`).
- Only `ROUTE` groups `{1, 5, 7, 9, 11}` and `NFNLGRP_NFTABLES` produce events (`neigh`/`rule`/`NETCONF`/`NSID`/conntrack/hotplug absent; `disable_ipv6` omits `NETCONF` and `IFLA_AF_SPEC`).
- `link_message` omits `IFLA_AF_SPEC` and HAL hardcodes host MTU (`65,536`/`1,500`); strict link/addr dumps validate `TARGET_NETNSID` and ignore it; header-only single `GETNEIGH` keeps its pinned `EINVAL` exception.
- Classic BPF socket filters validate and read back via `SO_ATTACH_FILTER`/`SO_GET_FILTER`/`SO_LOCK_FILTER`, but receive paths never execute `s.filter`.
- `mq_notify(SIGEV_THREAD)` consumes the one-shot registration even when `n.enqueue` drops the cookie on a full queue.

## Open questions

None.

## To verify

Full link/address wire parity across target interfaces needs native captures (`tests/diff/compat.sh` checks selected attributes and strips `cstamp`/`tstamp`).
