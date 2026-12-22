# kernel/netns Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/netns.md` for the paired decision history (including pre-split decisions for `kernel/nft`).
>
> Verified: 2026-12-20 (full refresh: 4 research concerns, 15 claims independently verified — 12 confirmed, 3 partial patched, 0 refuted)

## Responsibilities

`kernel/netns` emulates Linux network namespaces without a separate TCP/IP stack: guest sockets remain host sockets and namespace isolation, addressing, virtual interfaces, packet filtering, and external DNAT forwarding are applied at the syscall boundary. It provides:

- network namespaces backed by allocated `127.a.b.0/24` host loopback blocks with bidirectional guest<->host address translation and `HostMap` (`127.255.x.y`) initial-namespace virtual IPv4 mapping;
- namespace-local `Bindings` conflict checks, host-port separation, ephemeral port allocation, listener resolution (`ECONNREFUSED` / silent UDP drops), connected-UDP `vconn` tracking, and 10 s `LINGER` reverse lookup;
- virtual devices (`bridge`, `veth`, `dummy`) with addresses, routes, live renames, carrier/SLAAC, ioctls, a 100 ms `HOST_INTERFACES` cache with zero-clone lookups, and `NetConf` sysctls;
- namespace-path hook routing (`OUTPUT`, `PREROUTING`, `INPUT`, `FORWARD`, `bridge-nf-call-iptables`, `init_dnated` hairpin mark isolation) into `kernel/nft`;
- a BKL-free host port forwarder (`forward::Forwarder`) for published DNAT ports with `OUTSIDE` (`127.254.x.y`) real-client identity.

Root: `core/kernel/src/netns.rs`, `core/kernel/src/netdev.rs`, `core/kernel/src/forward.rs`, and `core/kernel/src/netconf.rs`.

Outside the module: socket syscall dispatch, host interfaces, and initial-ns low-port mapping (`kernel/net`); routing tables and trie/fib6 merge (`kernel/route`); `AF_NETLINK` transport and notifications (`kernel/netlink`); nftables rulesets and expression evaluation (`kernel/nft`); namespace creation/entry and `/proc/<pid>/ns` (`kernel/ns`); `/proc/net`, `/proc/sys/net`, and `/sys/class/net` (`kernel/procfs`, `kernel/sysctl`, `kernel/sysfs`); host sockets (`hal`).

## Key types

- `NetNs` & `Loopback` (`nsproxy.rs`) — `id`, `owner: Rc<UserNs>`, `host_net: Option<[u8; 2]>` (`None` for initial ns), `lo` (`up`, `name`, labeled `v4`, `v6`, `mtu`, `self_udp`), `devs: RefCell<Devices>`, `nft: RefCell<Nft>`, `listeners: RefCell<Bindings>`.
- `World`, `Use`, `Mapped`, & `Role` (`netns.rs`) — per-call view of live namespaces (initial first); `Use::{Bind, Reach}`; `Mapped` (translated host addr, `target`, `source`, `isolated` flag); `Role::{Peer, Local}`.
- `Bindings`, `Binding`, `NewBinding`, `BindAddr`, & `BindReq` (`netns.rs`) — per-namespace TCP/MPTCP/UDP registry indexed by `entries` (`u64` ID), insertion-ordered `PortIndex` buckets (`by_guest_port`, `by_host_port`), `udp_host_ips` (per-UDP-port effective host-IP uniqueness), and a 10 s `LINGER` map pruned by a FIFO `released` queue.
- `Devices`, `Dev`, `View`, `Rt`, & `HostMap` (`netdev.rs`) — per-namespace virtual devices (`Bridge`, `Veth`, `Dummy`, `Weak` peer/master/ns), routes, nsids, `NetConf`, and initial-ns bidirectional `HostMap` (`127.255.0.1..=127.255.255.254`, `MAX_SLOT = 0xfffe`, FIFO `free` recycling).
- `NetConf` & `Conf` (`netconf.rs`) — `V4` (`33` items), `V6` (`62` items), lazy `other` host/lo confs, `SYSCTLS` (`159` entries), `bridge_call_iptables`, `somaxconn`, `port_range`, `prot_sock`, and `ping_group`.
- `forward::Forwarder`, `Shared`, `Target`, `Handle`, `PortEntry`, `Conn`, `Relay`, & `OUTSIDE` (`forward.rs`) — per-kernel host forwarding thread and `127.254.x.y` external client identity table.
- `NatPacket`, `NatResult`, `Flow`, & `Step` (`netns.rs`) — synthetic packet/path evaluation wrappers over `kernel/nft`.

## Public entry points

- **Namespaces & translation (`netns.rs`)**: `Kernel::new_net_ns`, `Kernel::world`, `FIRST_BLOCK`, `to_host`, `init_to_host`, `is_foreign_loopback`, `from_host`, `from_host_peer`, `from_self`, `toward_self`, `implicit_bind`, `local_toward`, `entering`, `owner_of_host`, `host_ipv4`, `with_host_endpoint`, `set_host_endpoint`, `matches_host_endpoint`, `set_up`, `configure`, `interface_ioctl`, `ifconf`.
- **Bindings & listeners (`netns.rs`)**: `bind_conflict`, `listen_conflict`, `shared_host_port`, `add_binding`, `add_ephemeral`, `remove_binding`, `set_listening`, `set_reuse`, `set_bound_dev`, `resolve_target`, `lookup_host`, `Bindings::unique_udp_host_ip`.
- **Devices & sysctls (`netdev.rs`, `netconf.rs`)**: `Devices::for_new_ns`, `request`, `configure_host_link` (`net.rs`), `link_message`, `addr_messages`, `addr4_messages`, `nsid`, `nsid_alloc`, `ioctl`, `ifconf`, `views`, `interfaces`, `base`, `host_interfaces`, `invalidate_host_interfaces`, `has_interface`, `interface_index_by_name`, `interface_name_by_index`, `tables`, `entries`, `local_v4`, `route_v4`, `routes_v6`, `first_v4`, `conf_dirs`, `conf_dir_by_name`, `conf_dir_name`, `conf_read`, `conf_write`, `ip_forward`, `parse_ping_group`, `write_reserved_ports`, `sysctl_read`, `sysctl_write`.
- **Hooks & forwarding (`netns.rs`, `forward.rs`, `syscall/net.rs`)**: `output_nat`, `prerouting_nat`, `path_filter`, `external_nat`, `external_filter`, `forward_target`, `forward_socket`, `forward_all`, `Forwarder::add`, `forward::run`, `outside_peer`.

## Data flow / lifecycle

### Namespaces and address translation

- `CLONE_NEWNET` (`CAP_SYS_ADMIN` in new cred's userns, `Ucounts`) allocates `[a, b]` from `FIRST_BLOCK = 2..=65535` (reserving `127.0.0.0/24` and `127.0.1.0/24` for init-ns loopback, `a == 254` for `OUTSIDE`, and `a == 255` for `HostMap`; `ENOMEM` if full). `NetConf::for_new_ns` inherits init IPv4 `all4`/`dflt4` (clearing `set` flags and `mtu6`), initializes `ping_group = (1, 0)` and `lo` down, and tracks `Weak<NetNs>` in `Kernel::net_nss`. Threads' nsproxies, sockets (retaining creation `NetNs` across `setns`), namespace files, and procfs `PinnedNet` hold `Rc<NetNs>`; dead veth peers prune lazily in `Devices::prune`.
- **New-namespace translation (`to_host`)**:
  - `Use::Bind`: wildcard/`::`/`::ffff:0.0.0.0` -> `127.a.b.1` (`any = true`); `127.0.0.1..=253` maps 1:1 to `127.a.b.1..=253` (permitted even with `lo` down); other `127.0.0.0/8` (incl. `127.a.b.x`), own virtual IPv4s, and `::ffff:127.0.0.1` collapse onto `127.a.b.1` recording `vaddr`; `::` maps to `::ffff:127.a.b.1`; `::1` requires `lo.up && lo.v6` (ICMPv6 keeps native `::1`); other IPv4/virtual-IPv6 binds fail `EADDRNOTAVAIL`. Wildcard UDP bind to port 0 sets `wide = true` on a real host wildcard.
  - `Use::Reach`: `127/8` requires `lo.up` and covering `lo.v4` (`127.0.0.1..=253` -> `127.a.b.1..=253`, others -> `127.a.b.1`); own virtual IPv4 -> `127.a.b.1` with source `127.a.b.254` (`SELF_VIA_VADDR`); another namespace's virtual IPv4 (via `route_v4`) -> that target namespace's `127.c.d.1` (or `HostMap` `127.255.x.y`); unowned gateway-routed IPv4 passes unchanged (`ENETUNREACH` without route, `EHOSTUNREACH` on-link miss); IPv6 matching main-table `routes_v6` hands off unchanged to host.
- **Initial-namespace translation (`init_to_host`, `is_foreign_loopback`)**: Active container `127.a.b.x` blocks (`w.by_block(a, b)`) fail `Bind` (`EADDRNOTAVAIL`) and mark `Reach` as `Mapped::isolated` (`SOCK_STREAM` connect/`MSG_FASTOPEN` -> `ECONNREFUSED`, UDP `sendto` drops silently and `connect` sets `blocked = Some(0)`, raw -> `ENETUNREACH`, `forward_target` returns `None`). Own virtual IPv4s allocate/reuse `HostMap` `127.255.0.1..=127.255.255.254` (retrying after `Devices::prune()` before `EADDRNOTAVAIL`).
- **Reverse translation (`from_host`, `from_host_peer`)**: Translates `127.254.x.y` via `OUTSIDE` (real outside client), preserves exact `BindAddr::V4` guest IPs sharing `127.a.b.1` via `owner_of_host` + `lookup_host`, maps `127.a.b.254` (`SELF_VIA_VADDR`) / `from_self` -> `local_v4(me).first()`, translates cross-ns `127.c.d.1` via `facing(m, me)` / `init_guest`, and uses `source(me, peer)` (`local_toward`) for non-loopback local ends. `/proc/<pid>/net` lists sockets pinned to creation `NetNs`.

### Ports and listeners in a namespace

- `Bindings` enforces Linux 6.1 `bind_conflict` (`addrs_overlap`, `bound_dev_if`, `SO_REUSEADDR` except TCP `listening`, `SO_REUSEPORT` matching `euid`) before host `bind()` and `listen_conflict` before TCP `listen()`. Distinct guest targets on `127.a.b.1` bind separate host ports; only exact non-`wide`, non-`accepted` targets with compatible reuse flags share (`shared_host_port`). `IPV6_V6ONLY` refuses IPv4-mapped binds and post-bind changes (`EINVAL`, keeping host sockets dual-stack). `shutdown(SHUT_RD|SHUT_RDWR)` clears `listening` without releasing the port.
- `add_ephemeral` probes `host_port`, then `ip_local_port_range` (from clamped `host_port`), `>= 1024`, `< 1024`, and fallback `host_port`. `remove_binding` drains expired 10 s `LINGER` entries from FIFO `released` (matching `l.released == released`) before pushing newly freed host endpoints.
- `resolve_target` checks exact guest addresses first (prioritizing matching `bound_dev_if`), then branches by destination family: IPv4 searches `(AnyV4, _) | (AnyV6, false)`, while pure IPv6 searches `(AnyV6, true)` then any `AnyV6`. Connected UDP (`vconn` for `wide` sockets, `Track::udp_target` otherwise) re-resolves target host endpoints on address-less sends, updating `vconn` in place or skipping `sockname`/`connect` when `peer_map` matches `!ttl_set && unique_udp_host_ip` (else reconnecting and propagating errors). Accepted TCP children inherit `local_map`, `vaddr`, `euid`, `v6only`, and `net`, registering `accepted: true, listening: false` bindings.

### Virtual devices, routes, cache, and sysctls

- `bridge`, `veth`, and `dummy` (`EOPNOTSUPP` else; bridges unmovable) validate 6-byte unicast MAC and kind MTU ranges, allocate indexes above host max (init) or from `2` (`new_ns`), and execute `do_setlink` in order (keeping earlier steps on error): ns move -> MAC -> MTU (`< 1280` tears down IPv6) -> group -> live rename -> alias -> flags -> master (`ELOOP` / `EOPNOTSUPP`) -> carrier (dummy only) -> txqlen. Live rename preserves index and flags, updates IPv4 labels (`:2` within 15 B; `SIOCSIFNAME` slices 15 B while netlink rejects `>= 16` B with `ERANGE`).
- Carrier (`Dummy` true, `Veth` both up, `Bridge` `!selected` or forwarding port) triggers IPv6 `v6_config` (`ff00::/8`, `fe80::/64`, EUI-64 link-local unless `addr_gen_mode == 1`, no DAD; removed on down unless `keep_addr_on_down > 0`). `configure_host_link` accepts only no-op host-link updates.
- `netdev::request` routes allow table `<= 255`, apply `rtm_ipv4_policy` / `rtm_ipv6_policy` (`ERANGE` vs `EINVAL`, zero-padding IPv6 `RTA_DST`), treat all-zero `RTA_GATEWAY` as none, validate `RTNH_F_ONLINK` (up dev, IPv4 scope `< LINK` and non-special/non-local gw), accept IPv6 link-local gw with explicit up `oif` without table lookup, and return `EOPNOTSUPP` on missing init-ns delete vs `ESRCH` elsewhere. `tables()` preserves live-renamed `lo` name.
- `HOST_INTERFACES` snapshots `appine_hal::net::interfaces()` for `100 ms` behind an epoch-guarded mutex (`Machine::set_routes` calls `invalidate_host_interfaces`), while `has_interface`, `interface_index_by_name`, `interface_name_by_index`, and `conf_dir_by_name` query without cloning.
- `NetConf` defines `33` IPv4 and `62` IPv6 per-interface settings plus `SYSCTLS: [_; 159]` (incl. Linux 6.12 controls, fixed `udp_hash_entries = -4096`), validates all `tcp_rmem` slots (`4096..=i32::MAX`) atomically before storing, maps `ping_group_range` through writer credentials, and parses `ip_local_reserved_ports` via a unified `1024`-u64 bitmap (`truncated` page-boundary prefix stop).

### nftables integration and external forwarding

- `output_nat`, `prerouting_nat`, `path_filter`, `external_nat`, and `external_filter` build `NatPacket`/`Flow` and run hooks: sender `OUTPUT` nat -> `bridge_hop` `PREROUTING` nat (if `bridge-nf-call-iptables`) -> entered namespace `PREROUTING` nat -> IPv4 `OUTPUT` filter -> per-hop `PREROUTING` filter (split around `PRI_NAT_DST = -100`) and `INPUT`/`FORWARD` filter. Only direct first-hop local delivery (`idx == 0 && Rc::ptr_eq(ns, me)`, requiring `!init_dnated`) keeps `out_mark`; all namespace crossings (including hairpins via `init`) reset `mark = 0`. `tracks()` gates `SO_ORIGINAL_DST`; `Routed::verdict` routes TCP drops to `blackhole()`, TCP rejects immediately, and UDP blocks to `EPERM` (`OUTPUT`) or silent drops.
- `forward::Forwarder` runs on a BKL-free `"forward"` thread (`MAX_CONNS = 256`, `MAX_UDP_RELAYS = 256`, `UDP_IDLE = 120 s`, `CONNECT_TIMEOUT = 10 s`, `ACCEPT_BACKOFF = 1 s`, `POLL_BACKOFF = 100 ms`, `BUFFER = 64 KiB`), binds `127.254.x.y` in `OUTSIDE` for non-loopback IPv4 TCP clients (`track.outside_peer` surviving `CLOSE_WAIT`), falls back to IPv4 DNAT probes on dual-stack `AF_INET6` wildcards, preserves established TCP across `Handle::update(None)`/`Drop` and active UDP relays across `Handle::update(None)` (closing UDP relays when `Handle::drop` closes the guest socket), and runs separate `ForwardListener`s for deferred `RET 0` listeners.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/net` (`bind`, `listen`, `connect`, `accept`, `send`, `recv`, `getsockname`/`getpeername`, `forward_target`/`forward_socket`/`forward_all`, `SO_ORIGINAL_DST`, `SIOCADDRT`/`SIOCDELRT` via `netdev::request`), `kernel/netlink` (device config, `configure_host_link`, `Snapshot`), `kernel/ns` (`clone`/`unshare`/`setns`), `kernel/procfs`/`kernel/sysctl`/`kernel/sysfs` (`/proc/net`, `/proc/sys/net`, `/sys/class/net`), `kernel/boot` (`Forwarder`, `invalidate_host_interfaces`).

### Outbound

- `appine_hal::net` (host sockets, interfaces, poll, dup, events), `kernel/net` (`portmap`), `kernel/route` (`route::merge`, `attrs`), `kernel/netlink` (`message`, `attr`), `kernel/nft` (`Nat`/`Filter` hooks and `tracks()`), `kernel/cred` (`ns_capable`), `kernel/process`.

## Invariants and gotchas

- Isolation is guest-side only: initial-ns guests are blocked from container `127.a.b.x` blocks (`init_to_host`/`is_foreign_loopback`), but other host apps can connect to host loopback sockets directly.
- Every address returned to userspace must translate relative to the viewing socket's namespace; distinct guest binds sharing `127.a.b.1` rely on separate host ports in `Bindings`.
- `View` snapshots temporarily pin veth peers' namespaces, whereas `Dev` links stay `Weak`. `Forwarder` never takes the BKL.
- `all6/keep_addr_on_down > 0` overrides negative per-device values; `Bindings::udp_host_ips` retains entries for the `NetNs` lifetime; `HOST_INTERFACES` lags non-`set_routes` host changes by up to `100 ms`.

## Confirmed bugs / technical debt

- **No TUN/TAP device**: `/dev/net/tun` is absent (`pasta`/`slirp4netns` fail; rootless podman defaults to `--network host` via `android/setup`).
- **Guest-side-only container isolation, IPv6/nft gaps**: Host apps can still reach container loopback sockets directly; virtual-device IPv6 is unmapped and on-link IPv6 goes to host; `kernel/nft` omits `POSTROUTING`/`SNAT`/`MASQUERADE`.
- **Minor addressing/socket edge cases**: Post-bind `IPV6_V6ONLY` is not rejected on `SOCK_DGRAM` `IPPROTO_ICMPV6` (`listener == None`); `/proc/<pid>/net/{udp,udp6}` omits `local_toward` for `vconn` and passes `self_peer = false`; `from_self` / `SELF_VIA_VADDR` returns `local_v4(me).first()` when multiple virtual IPv4s exist; `resolve_target` `dev_ok` allows device-bound listeners when `dst_if == None`; `take_outside` allows `127.254.255.255` (`u16::MAX`); `RTNH_F_ONLINK` omits subnet-directed broadcast checks.

## Open questions

None.

## To verify

- Docker listeners with and without `docker-proxy`, and Podman listeners, on a real Android device with IPv4 DNAT and a dual-stack wildcard listener.
