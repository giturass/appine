# kernel/route Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/route.md` for the paired decision history (decisions from before the split are D4 and the routing parts of D3, D9 and D12 in `.agents/decisions/kernel/net.md`).
>
> Verified: 2026-12-17 (full refresh: 10 claims independently verified — 10 confirmed, 0 partial, 0 refuted)

## Responsibilities

`kernel/route` owns `core/kernel/src/route.rs`, synthesizing and querying guest routing tables and default FIB rules:

- assembling main and local routing tables from `Machine::set_routes`, host `/proc/net/route` and `/proc/net/ipv6_route`, or interface-address synthesis, merged with virtual-device routes;
- answering `RTM_GETROUTE` (`ip route get`, input and output lookups) and encoding `RTM_NEWROUTE` and `RTM_NEWRULE` netlink payloads plus strict/relaxed netlink attribute parsing;
- formatting `/proc/net/route` and `/proc/net/ipv6_route`.

`Machine::set_routes` storage stays in `machine.rs` (`kernel/process`), netlink transport and `message`/`attr` encoding in `kernel/netlink`, virtual-device route generation and namespace caching in `kernel/netns`, legacy `SIOCADDRT`/`SIOCDELRT` ioctls and `outgoing_source` in `kernel/net`, and host queries in `hal`.

## Key types

- `Entry` (`pub(crate)`) — single routing-table entry (`family`, `table`, `ty`, `proto`, `scope`, `dst`, `prefix`, `prefsrc`, `gateway`, `iface`, `index`, `metric`, `flags`, and `host: bool` marking host-interface routes where the host chooses source addresses on output).
- `NamespaceRoutes` (`pub(crate)`) — namespace route snapshot (`entries: Vec<Entry>`, `loopback: String` used for implicit IPv6 reject routes in `/proc/net/ipv6_route`).
- `Attr<'a>` (`pub(crate)`) — `(u16, &'a [u8])` parsed netlink `(nla_type & 0x3fff, payload)` pair.
- `RT_TABLE_DEFAULT` (`253`), `RT_TABLE_MAIN` (`254`), `RT_TABLE_LOCAL` (`255`) (`pub(crate) const u8`).

## Public entry points

- `host_routes(k: &Kernel) -> Option<Vec<Route>>` (`pub(crate)`) — returns `k.host_routes` if set, else reads host routes via `appine_hal::net::routes()`.
- `tables(ifaces: &[Interface], host: Option<Vec<Route>>) -> Vec<Entry>` (`pub(crate)`) — builds IPv4 main, IPv4 local, IPv6 main, and IPv6 local tables in Linux FIB dump order.
- `merge(a: Vec<Entry>, b: Vec<Entry>) -> Vec<Entry>` (`pub(crate)`) — merges host and virtual-device routes sorted by family (IPv4 before IPv6), `table`, and `order()`, preserving relative order on ties.
- `route_message(e: &Entry) -> Vec<u8>` (`pub(crate)`) — encodes one `rtmsg` + attributes (`RTA_TABLE`, `RTA_DST`, `RTA_PRIORITY`, `RTA_PREFSRC`, `RTA_GATEWAY`, `RTA_OIF`, plus IPv6 `RTA_CACHEINFO`/`RTA_PREF`).
- `get(...) -> Result<Vec<u8>, (i32, Option<&'static str>)>` (`pub(crate)`) — resolves `RTM_GETROUTE` (`ip route get`) queries with family-specific netlink extack errors.
- `rule_messages(family: i32) -> Vec<Vec<u8>>` (`pub(crate)`) — encodes default FIB rules for `family` (or all 7 when `family == 0`).
- `attrs(b: &[u8]) -> Vec<Attr<'_>>` and `attrs_strict(b: &[u8]) -> Result<Vec<Attr<'_>>, (i32, &'static str)>` (`pub(crate)`) — parse NLA streams (shared across `kernel/netlink`, `kernel/netns`, and `kernel/nft`).
- `network(addr: &[u8], prefix: u8) -> Vec<u8>` (`pub(crate)`) — masks `addr` to `prefix` bits.
- `proc_route(tables: &NamespaceRoutes) -> String` and `proc_ipv6_route(tables: &NamespaceRoutes) -> String` (`pub(crate)`) — render `/proc/net/route` and `/proc/net/ipv6_route`.
- `Machine::set_routes` (in `machine.rs`) — stores Android `LinkProperties` routes (or `None` to revert to host reads) and invalidates cached host interfaces.

## Data flow / lifecycle

### Main and local table synthesis

`tables(ifaces, host)` builds `main` from `host`: when `Some(routes)` (provided by `Machine::set_routes` or `appine_hal::net::routes()`), each route becomes `RTN_UNICAST` in `RT_TABLE_MAIN` (`RTPROT_KERNEL` + `prefsrc` for IPv4 if `gateway.is_none()` and the destination matches an interface address subnet, else `RTPROT_BOOT`; `RT_SCOPE_LINK` for IPv4 without gateway, else `RT_SCOPE_UNIVERSE`); an empty `Vec` leaves `main` empty. When `host` is `None`, `tables` synthesizes one `main` subnet route per non-loopback `IFF_UP` interface address with `prefix < 32/128` (`RT_SCOPE_LINK` + `prefsrc` for IPv4, `metric = 256` for IPv6) plus a `RTPROT_BOOT` default route per family on `default_iface` (resolved via `crate::traffic::outgoing_source(family)`).

`local` is synthesized from `IFF_UP` interfaces: for IPv4, one `RTN_LOCAL` `/32` (`RT_SCOPE_HOST`) per address, plus loopback subnet `RTN_LOCAL` when `IFF_LOOPBACK && prefix < 32`, and `RTN_BROADCAST` (`RT_SCOPE_LINK`) when `prefix < 31`; for IPv6, one `RTN_LOCAL` `/128` per address and one `ff00::/8` (`metric = 256`) `RTN_MULTICAST` entry per non-loopback interface with an IPv6 address. Each `(family, table)` slice is sorted by `order()` (IPv4 destination ascending then longer prefix first; IPv6 fib6 bit-prefix post-order then longer prefix first) and deduplicated by `(ty, dst, prefix, index)`. `merge()` combines host tables with virtual-device routes from `kernel/netns`.

### Lookups and netlink replies

`get()` validates header `family` (`AF_INET` or `AF_INET6`, else `EOPNOTSUPP`) and `flags` (at least 28 bytes, else `EINVAL` with `"ipv4/ipv6: Invalid header for route get request"`). Attribute parsing enforces `nla_policy`: short `RTA_DST`/`RTA_SRC` returns `ERANGE` (`"Attribute failed policy validation"`) for IPv4 and `EINVAL` for IPv6; short `< 4` `RTA_IIF` (nonzero selects input lookup), `RTA_OIF`/`RTA_PRIORITY`/`RTA_TABLE`/`RTA_MARK`/`RTA_UID`/`(AF_INET, RTA_FLOW)` or `< len` `RTA_GATEWAY`/`RTA_PREFSRC` return `BAD_ATTR`; `RTA_SPORT` `len != 2` returns `EINVAL` (`"invalid attribute length"`).

When `RTA_IIF` is nonzero, `get_input()` requires `in_dev` (`ENODEV`):
- IPv4 requires `RTA_SRC` (`EINVAL`), rejects martian `0/8` src/dst, multicast or `255.255.255.255` src, and `127/8` src/dst unless `route_localnet(in_dev.index)` (`EINVAL`), requires `in_dev` `IFF_UP` with an IPv4 address (`EXDEV`), routes local/broadcast hits via `lo` (`RTCF_LOCAL` / `RTCF_BROADCAST | RTCF_LOCAL`), otherwise requires `ip_forward(in_dev.index)` (`EHOSTUNREACH`) and matches `RT_TABLE_MAIN` (`ENETUNREACH`), returning `route_message` on `RTM_F_FIB_MATCH` or an `RT_TABLE_MAIN` + `RTM_F_CLONED` cache entry with `RTA_IIF` and `RTA_CACHEINFO(2)` without `RTA_PREFSRC`/`RTA_UID`.
- IPv6 rejects `::1` on non-loopback `iif` (`ENETUNREACH`), routes local hits via `lo` or matches `RT_TABLE_MAIN` (`ENETUNREACH`), and emits `RTA_IIF` (including under `RTM_F_FIB_MATCH`) without `RTA_PREFSRC`.

For output lookups, `RTN_LOCAL` routes via `lo` (`RTCF_LOCAL`) and `RTN_BROADCAST` via `e.index` (`RTCF_BROADCAST | RTCF_LOCAL`). If `!host_ok` or the longest `RT_TABLE_MAIN` match has `!e.host`, `get` uses that route and `select_source()` (`ENETUNREACH` on miss). Otherwise it takes `RTA_SRC` or `appine_hal::net::source_for(&dst)`, finds `owner(ifaces, &saddr)`, prefers a main match on that interface (falling back to any main match, or a synthetic `RTPROT_BOOT` default on `out` for 464xlat stacks where Android omits stacked link routes; `ENETUNREACH` if none), sets `RTCF_MULTICAST` (`| RTCF_LOCAL` on `224.0.0.1`) for IPv4 multicast, and emits either `route_message(&route)` (`RTM_F_FIB_MATCH`), an `RT_TABLE_MAIN` + `RTM_F_CLONED` IPv4 answer with `RTA_UID` and `RTA_CACHEINFO(2)`, or an IPv6 answer carrying `route.table`, `RTA_CACHEINFO(2)`, and `RTA_PREF(0)`.

`rule_messages(family)` emits up to 7 default `FR_ACT_TO_TBL` rules: `AF_INET` (`255@0`, `254@32766`, `253@32767`), `RTNL_FAMILY_IPMR` (`128`: `253@32767`), `RTNL_FAMILY_IP6MR` (`129`: `254@32767`), and `AF_INET6` (`255@0`, `254@32766`), omitting `FRA_PRIORITY` when priority is 0.

### `/proc/net` rendering

`proc_route()` formats IPv4 `RT_TABLE_MAIN` `RTN_UNICAST` entries with little-endian hex addresses and space-pads every line (including the header) to 127 characters plus newline. `proc_ipv6_route()` prints IPv6 `RT_TABLE_MAIN` then `RT_TABLE_LOCAL` entries (refcount `00000001`), appending an implicit `::/0` reject route (`ffffffff` metric, `RTF_NONEXTHOP | RTF_REJECT` = `00200200`) on `tables.loopback` to each table lacking a `prefix == 0` route.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/netlink`: calls `tables`, `route_message`, `get`, `rule_messages`, `attrs`, `attrs_strict`, and `RT_TABLE_*` for `RTM_GETROUTE`/`RTM_GETRULE` and rtnetlink diffs/notifications.
- `kernel/netns`: calls `tables`, `merge`, `host_routes`, `attrs`, `network`, `Entry`, and `NamespaceRoutes` for per-namespace route tables and virtual devices.
- `kernel/procfs`: calls `host_routes`, `proc_route`, and `proc_ipv6_route` for `/proc/<pid>/net/{route,ipv6_route}`.
- `kernel/net`: calls `host_routes` (`syscall/net.rs`) for default-interface resolution.
- `kernel/nft`: calls `attrs` for `NETLINK_NETFILTER` attribute decoding.
- `android/service` and `android/native` (via `Machine::set_routes`): push Android default-network `LinkProperties` routes.

### Outbound

- `hal`: `appine_hal::net::{routes, source_for, Interface, Route}`.
- `kernel/netlink`: `crate::net::attr`.
- `kernel/net`: `crate::net::{AF_INET, AF_INET6}` and `crate::traffic::outgoing_source`.
- `kernel/process`: `crate::kernel::Kernel::host_routes`.

## Invariants and gotchas

- Passing `Some(Vec::new())` via `Machine::set_routes` yields an empty `main` table rather than falling back to interface-address synthesis (`None` triggers host reads and synthesis).
- Deterministic Linux FIB dump ordering (`order()` and `merge()` with main before local) is relied on by `kernel/netlink` rtnetlink route-change diffing.
- IPv4 `ip route get` answers without `RTM_F_FIB_MATCH` always report `RT_TABLE_MAIN` (local and main merged without custom rules), whereas `RTM_F_FIB_MATCH` and IPv6 answers report the matched entry's own `route.table`.
- `/proc/net/ipv6_route` emits the implicit loopback reject route per table whenever no `prefix == 0` entry is present, even when loopback is down.

## Open questions

None.
