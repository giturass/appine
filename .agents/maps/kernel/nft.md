# kernel/nft Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/nft.md` for the paired decision history (pre-split decisions D4, D5, D8–D11 and the nftables half of D13 remain in `.agents/decisions/kernel/netns.md`).
>
> Verified: 2026-12-20 (full refresh: 4 research concerns, 14 claims independently verified — 12 confirmed, 2 partial patched, 0 refuted)

## Responsibilities

`core/kernel/src/nft.rs` owns per-namespace nftables rulesets (`NetNs::nft`), `NETLINK_NETFILTER` transaction batches, queries, notifications, and synthetic-packet expression/hook evaluation. Namespace routing and socket layers (`kernel/netns`, `kernel/net`) select hooks and apply verdicts; `kernel/netlink` delivers transport datagrams and multicast broadcasts.

## Key types

- `Nft` — per-namespace ruleset holding `generation` (starts at `1`), `table_handle`, `tables`, shared per-namespace `recent: HashMap<Vec<u8>, Rc<RefCell<RecentList>>>`, and weak `hashlimits: HashMap<(u8, Vec<u8>), Weak<RefCell<HashLimit>>>`. `Table` owns `chains` and `sets`; `Chain` owns `rules` and optional `Base` (`hooknum`, `priority`, `ty`, `policy`, `counters`).
- `Rule` — expression bytes, optional userdata, positional `rates`, strong `RecentMatch`/`HashLimit` references, and xt bindings.
- `Set`, `SetElement`, & `DynamicElement` — initial elements in wire order plus `HashMap<Vec<u8>, DynamicElement>` dynamic members, each storing normalized `wire` attributes (`SET_ELEM_EXPIRATION` stripped) and `expires: Option<Instant>`, plus per-key shared `rates` on `DynamicElement`.
- `Peer`, `Events`, `NftEvent`, `NftNote`, & `HandleResult` — caller/socket metadata (`pid`, `ext_ack`, `cap_ack`, `proc_pid`, `comm`), staged uncommitted events, reply items separated from multicast notes (`echo: bool`).
- `Packet`, `Iif`, `Eval`, & `Outcome` — synthetic packet (`src`, `dst`, `original_dst`, `proto`, `sport`, `dport`, `uid`, `gid`, `hook`, `iif`, `ct_state`, `mark`, `addr_type`/`oif` callbacks), 80-byte overlapping registers (`regs`), mark/DNAT/reject state, and `Accept | Drop | Reject(i32) | Dnat(Vec<u8>, Option<u16>)`.
- `SetElemDump` — streaming `GETSETELEM` cursor encoding live initial then dynamic members into `Dump` receives.

## Public entry points

- **Control plane (`nft.rs`)**: `handle_with_notes`, `handle` (replies-only wrapper), `SetElemDump::{is_empty, remaining_bytes, next_datagram}`, `NFNLGRP_NFTABLES` (`7`).
- **Evaluation & queries (`nft.rs`)**: `Nft::{has_nat, has_filter, nat, filter_with_mark, filter_prerouting, tracks, generation}`, `addr_type` (test-only `Nft::{filter, is_empty}`).

## Data flow / lifecycle

### Datagram and batch boundaries

`handle_with_notes` walks 4-byte-aligned netlink messages via `split`, stopping on `len < 16` or truncated length; an empty prefix returns no reply. `Cred::ns_capable(&ns.owner, cap::NET_ADMIN)` gates all reads and writes (denial replies `EPERM` only to the first message). Only a leading `NFNL_MSG_BATCH_BEGIN` selects `batch`; otherwise every message uses `single` (`BATCH_BEGIN`/`END` with `NLM_F_REQUEST` give `EINVAL`, without `NLM_F_REQUEST` are ignored, and `single` ignores `NLM_F_ACK` on non-request or `< 0x10` messages).

| Batch stage | Behavior |
| --- | --- |
| Begin | `NFNL_MSG_BATCH_BEGIN` needs no `NLM_F_REQUEST`. Length `< 20` or `res_id >= NFNL_SUBSYS_COUNT` (`13`) gives `EINVAL`; `res_id != NFNL_SUBSYS_NFTABLES` (`10`) gives `EOPNOTSUPP`; nonzero `NFNL_BATCH_GENID` mismatched against `ns.nft.generation` gives `ERESTART` (`85`). Errors reply only to `begin`. |
| Stage | Clones `Nft`, ACKs `begin` if `NLM_F_ACK`, and runs inner ops sequentially on the clone. Checks `NLM_F_REQUEST` (`EINVAL`) *before* `BATCH_BEGIN`/`END` dispatch, requires `NFNL_SUBSYS_NFTABLES`, and queues all requested ACKs and errors while continuing after errors. |
| End | Request-flagged `NFNL_MSG_BATCH_END` stops parsing regardless of `res_id` (trailing messages ignored) and ACKs only if `!failed && NLM_F_ACK`. |
| Abort | On error or missing `BATCH_END`, discards cloned `Nft` and `events`, returning accumulated `acks`. A request-flagged nested `BATCH_BEGIN` discards all batch replies (`HandleResult::default()`); unflagged queues `EINVAL` and continues. |
| Commit | Advances `generation = wrapping_add(1).max(1)` iff `changed` (`r.msg != NEWTABLE \|\| events.len() > prev`), clears batch `id`s, prunes unreferenced `recent` lists and `strong_count() == 0` `hashlimits` (note: old `Nft` drops immediately after swap), replaces `*ns.nft.borrow_mut()`, and runs `Events::finish`. |

Generation starts at `1`, skips `0`, and increments on any successful commit where `changed` holds (empty batches and unchanged `NEWTABLE` declarations preserve it, whereas no-op mutations `!= NEWTABLE` such as empty flush, duplicate non-exclusive elements, or `DESTROY*` misses increment `generation` without emitting events or `NEWGEN`). Boot-namespace generation changes trigger `forward_all(cx.kr())` in `syscall/net.rs::netlink_send`.

### Object declarations and references

#### Tables and flushes

Except table flush below, `Nft::apply` checks `valid_family` (`inet` 1, `ip` 2, `arp` 3, `netdev` 5, `bridge` 7, `ip6` 10; else `EAFNOSUPPORT`). Names require `1..=255` bytes. Table handles increment on `Nft::table_handle`; chains, rules, and sets share `Table::hgen`.

- `NEWTABLE` accepts `TABLE_F_DORMANT` (`0x1`) and `TABLE_F_PERSIST` (`0x4`); `TABLE_F_OWNER` (`0x2`) and unknown bits give `EOPNOTSUPP`. Existing tables reject `NLM_F_EXCL` (`EEXIST`) and `NLM_F_REPLACE` (`EOPNOTSUPP`), allow toggling `DORMANT` while preserving `PERSIST`, forbid `PERSIST` changes (`EOPNOTSUPP`), ignore omitted/identical flags, and report creation-time `userdata` and `TABLE_USE` (`chains.len() + sets.len()`).
- `DELTABLE` / `DESTROYTABLE` run `Nft::flush` before `valid_family` when `family == 0` **or** both `TABLE_NAME` and `TABLE_HANDLE` are absent (ignoring handles and `NLM_F_NONREC`, succeeding on empty match). Targeted deletion prefers name to handle; `NLM_F_NONREC` rejects non-empty tables (`EBUSY`). `DESTROY*` suppresses `ENOENT` and truncates staged events from that call.
- `remove_table` stages per deleted table: all `DELRULE` -> all `DELSET` (no per-element events) -> clears rules/sets -> all `DELCHAIN` -> clears chains -> `DELTABLE` (`0` use counts).

#### Chains, rules, and expressions

- Base chains validate hook (`filter` `0..=5`, `route` `3`, `nat` `0 | 1 | 3 | 4`; unknown type `ENOENT`, invalid hook `EOPNOTSUPP`), signed priority, `policy` (`0` drop or `1` accept, else `EINVAL`; rejected on regular chains with `EOPNOTSUPP`), and `CHAIN_COUNTERS` presence (emits zero counters). Redeclaring hooks checks equality (`EEXIST` on regular -> base, `EOPNOTSUPP` on mismatch). `CHAIN_HANDLE` + new `CHAIN_NAME` renames in place, updating `immediate` rules and live initial `elems` (omitting `dynamic`).
- `CHAIN_USE` sums `rules.len() + jumps_to` (`immediate` + live initial `elems`, omitting `dynamic`). Deletion rejects incoming references (`EBUSY`) and `NLM_F_NONREC` non-empty chains (`EBUSY`).
- `NEWRULE` resolves `RULE_CHAIN` before `RULE_CHAIN_ID`, inserts around `RULE_POSITION` / `NLM_F_APPEND`, and replaces by `RULE_HANDLE` (`NLM_F_REPLACE` required, preserving handle and emitting `DELRULE` then `NEWRULE` with `NLM_F_APPEND`). `DELRULE` deletes by handle or clears chain/table rules. Both clean unused `NFT_SET_ANONYMOUS` sets (`DELSET`).
- `check_exprs` enforces the `40`-name `EXPRS` whitelist (`EINVAL` missing name, `ENOENT` unlisted), strips `NLA_F_NESTED`, resolves `lookup`/`dynset` `SET_ID` -> name and `immediate`/`SET_ELEM_DATA` `VERDICT_CHAIN_ID` -> name (forbidding base-chain jumps with `EOPNOTSUPP`), and runs `Table::reaches` on rules (not set elements) to return `EMLINK` on cycles up to `depth > JUMP_STACK (16)` (returning `false` beyond depth 16, so non-cyclic chains > 16 hops and cycles >= 19 hops pass install and drop at runtime in `run_chain`).

#### Sets, elements, timeouts, and unsupported ops

- `NEWSET` checks `valid_name` (`1..=255` B) **before** `%d` expansion, requires `1..=64` key bytes, stores `flags`, validates `SET_TIMEOUT` (`NFT_SET_TIMEOUT`, `!NFT_SET_ANONYMOUS`, `< u64::MAX / 1_000_000` `ERANGE`), and skips duplicate non-`NLM_F_EXCL` declarations.
- `NEWSETELEM` / `DELSETELEM` / `DESTROYSETELEM` prefer `SET_ELEM_LIST_SET_ID` over `SET_ELEM_LIST_SET`, prune expired entries, match initial members by `(key, flags)` and dynamic members by `key` (`DELSETELEM` fails `ENOENT` on missing/expired keys; `DESTROYSETELEM` skips them), drain live initial then dynamic members when `SET_ELEM_LIST_ELEMENTS` is omitted, and run `Set::sync_interval_ends` when `NFT_SET_INTERVAL | NFT_SET_TIMEOUT` are set so interval ends inherit their start's deadline while omitting `SET_ELEM_EXPIRATION` from snapshots/events. `NEWOBJ` and `NEWFLOWTABLE` return `EOPNOTSUPP`; unhandled batch opcodes return `EINVAL`.

### Queries, echoes, and multipart dumps

All nft query replies set `res_id = (generation & 0xffff) as u16`. Dumps match `family == 0 || t.family == family`; single gets require exact `r.family`.

| Request | Reply & behavior |
| --- | --- |
| `GETGEN` | `NEWGEN` (`GEN_ID`, `GEN_PROC_PID`, `GEN_PROC_NAME`). |
| `GETTABLE`, `GETCHAIN`, `GETSET` | Dumps emit `NLM_F_MULTI` via `DumpMessages`; single gets match exact family + names. |
| `GETRULE` | Dumps emit `NLM_F_MULTI \| NLM_F_APPEND` with predecessor handle in `RULE_POSITION`; single gets always omit `RULE_POSITION`. |
| `GETSETELEM` | Dump-only (`EOPNOTSUPP` if `!dump`); snapshots live initial then dynamic members into `SetElemDump`, emitting remaining ms `SET_ELEM_EXPIRATION` (except interval ends), chunking up to `min(max, 3776)` bytes (`>= 1` element), ending with empty `NEWSETELEM` + 20 B `NLMSG_DONE` (shared if fitting `max`, else separate). |
| `GETOBJ`, `GETFLOWTABLE`, `CTNETLINK*` | Empty dump (`DONE` only) on dump; `ENOENT` (`OBJ`/`FLOWTABLE`) or `EOPNOTSUPP` (`CTNETLINK*`) on single get. |
| `nft_compat` | Matches `(name, ty == 1)` in `52`-entry `XT` table, replying with `min(rev, max)`. |

Ordinary dumps use `DumpMessages` (`min(max, 32768)` bytes, separate `NLMSG_DONE` section). `ack` frames `NLMSG_ERROR` with `NLM_F_CAPPED` on success or `NETLINK_CAP_ACK`, attaching `NLMSGERR_ATTR_OFFS` (`NLM_F_ACK_TLVS`) when `NETLINK_EXT_ACK` is enabled. On commit with `!events.0.is_empty()`, `Events::finish` appends `NFT_MSG_NEWGEN`, emits unicast `NLM_F_ECHO` messages (and `NEWGEN` if `begin` or any staged event echoed) *before* batch ACKs, and emits `NftNote`s (`echo` skips sender during `NFNLGRP_NFTABLES` multicast).

### Packet evaluation and stateful expressions

- `base_chains` selects non-dormant `ip`/`ip6` + `inet` chains for `hook` and `nat` sorted ascending by `priority` (whereas `has_nat`/`has_filter` scan non-dormant chains across all families, and `tracks(v6)` includes dormant tables). `addr_type` matches IPv4/IPv6 multicast and IPv4 `0.0.0.0`/`255.255.255.255` broadcast before calling `local(a)`.
- `headers` builds `20 B` IPv4 / `40 B` IPv6 + `20 B` TCP SYN (`0x02`) / `8 B` UDP headers with zero payload. `Nft::nat` runs NAT chains with fresh registers while propagating `mark` (never returned); `filter_prerouting` splits chains at fixed `PRI_NAT_DST = -100` (`pre` vs `post` when `dnated` is true). `kernel/netns` (`output_nat`, `path_filter`, `filter_steps`) preserves `SO_MARK` -> `out_mark` -> `filter_steps[0]` only on direct local loopback (`idx == 0 && Rc::ptr_eq(ns, me)` when `!init_dnated`), resetting `mark = 0` across every namespace crossing (including published-port hairpins via `init`).
- `run_chain` decrements `budget = 100_000` *before* each attempted rule (accepting on the 100,000th), enforces `JUMP_STACK = 16` (17th nested jump drops), drops when `HashLimit::matches` returns `None`, and tracks overlapping 128-bit/32-bit `regs` (`store` zero-pads to 4 B).
- **Expression coverage (`EXPRS` 40 names)**: `18` evaluate (`immediate`, `payload` breaking on write, `cmp`, `range`, `bitwise`, `meta` reading `skuid`/`skgid` on `HOOK_LOCAL_OUT` only and writing `mark` only, `fib`, `ct`, `lookup`, `nat` DNAT-only / ignoring SNAT, `redir`, `reject`, `queue`, `limit`, `quota`, `dynset`, xt `match`, xt `target`), `8` always continue (`connlimit`, `counter`, `dup`, `last`, `log`, `masq`, `notrack`, `objref`), `14` break (`byteorder`, `exthdr`, `flow_offload`, `fwd`, `hash`, `inner`, `numgen`, `osf`, `rt`, `socket`, `synproxy`, `tproxy`, `tunnel`, `xfrm`).
- **`dynset`**: capacity defaults to `65535`, prunes expired dynamic entries when full, promotes live initial entries calling `sync_interval_ends`, evaluates cloned per-key `limit`/`quota` (`counter` continues), and refreshes `expires` on `op == 1` when `expires.is_some() && timeout != 0`.
- **`xt_recent` & `xt_hashlimit`**: `recent` (revs 0/1) caps `100` addresses per list; `RecentMatch::for_rule` replaces the `Rc` entry in the batch clone on capacity growth (so batch abort keeps live timestamps, while committed growth resets timestamps). `hashlimit` (revs 1–3) shares `(family, name)` tables via weak `Nft::hashlimits` + strong `Rule::hashlimits`, runs GC on each `matches()` access, and drops new keys when `entries.len() >= max`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/netlink` (`NetlinkSocket::handle`, `KernelHost::netfilter`, `nft_notify`, `forward_all`), `kernel/netns` (`output_nat`, `prerouting_nat`, `path_filter`, `external_nat`, `external_filter`, `bridge-nf-call-iptables`), `kernel/net` (`SO_ORIGINAL_DST` via `tracks`, verdict application).

### Outbound

- `kernel/ns` (`NetNs::{nft, owner}`), `kernel/cred` (`Cred::ns_capable`), `kernel/netlink` (`net::{attr, message, NetlinkItem, NetlinkDump, DumpMessages}`), `kernel/route` (`route::attrs`), `kernel/netns` (`addr_type` / `oif` callbacks).

## Invariants and gotchas

- Batch `acks` keep earlier requested success ACKs even if a later error or missing `BATCH_END` aborts the batch; only a request-flagged nested `BATCH_BEGIN` discards replies. `generation` skips `0` so `NFNL_BATCH_GENID = 0` disables stale-gen checks.
- Unicast echoes precede batch ACKs, whereas `NFNLGRP_NFTABLES` multicast runs after `NetlinkSocket` borrow release.
- `has_nat`/`has_filter` skip dormant tables without family filtering; `tracks(v6)` filters family/inet and includes dormant tables; empty NAT chains do not satisfy `tracks`.
- `Table::reaches` stops at `depth > 16` without a visited set, while `run_chain` drops on the 17th jump. `NEWSET` checks `valid_name` before `%d` expansion. `SetElemDump::remaining_bytes` omits per-chunk `base_msg_len` overhead. `nft::single` omits `NLM_F_ACK` on non-request / `< 0x10` messages. `dynset` `op == 1` refreshes `expires` even if nested rate limit/quota failed. `batch` prunes weak `hashlimits` before dropping the old `Nft`.

## Confirmed bugs / technical debt

- Promoting a verdict-map element via `dynset` moves it to `Set::dynamic`, escaping `Table::jumps_to` (`CHAIN_USE` / `DELCHAIN`) and `Table::rename_chain_refs`; `Table::reaches` ignores verdict-map edges and fails to reject >16-deep non-cyclic jumps or >=19-hop cycles.
- `meta skuid`/`meta skgid` use the calling task's effective UID/GID at `connect`/`send` rather than socket creation credentials.
- Header-only packets exclude payload from `meta len`, byte `limit`, `quota`, and `hashlimit`; counters do not accumulate (`0`); POSTROUTING, INPUT NAT, ingress, and `arp`/`bridge`/`netdev` rules do not execute; `SNAT` and masquerade perform no translation.

## Open questions

None.

## To verify

- Linux 6.1 behavior for targeted `DELTABLE | NLM_F_NONREC` on a nonempty table and for generation increments on successful no-op operations other than table updates.
