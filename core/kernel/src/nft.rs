//! A subset of nftables (docs/rounds/172-nftables.md): tables, chains, rules and sets over
//! `NETLINK_NETFILTER`, and the `nft_compat` that iptables-nft uses (revision queries of xt
//! extensions).
//!
//! Each network namespace owns a ruleset ([`crate::nsproxy::NetNs::nft`]). Object replies and
//! error codes follow Linux 6.8's `nf_tables_api.c`. Batch framing follows Linux 6.12.
//!
//! - Only a leading batch begin selects batch handling. The kernel acknowledges a valid begin and a
//!   successful end when each requests `NLM_F_ACK`. Failed or incomplete batches roll back
//!   and return accumulated ACKs and errors. A request-flagged nested begin discards the batch
//!   and its replies. A commit advances the generation if at least one operation succeeds,
//!   excluding unchanged table declarations. All requests, including queries, need
//!   `CAP_NET_ADMIN` over the network namespace's owner.
//! - Rule expressions are recorded as given and returned as given in dumps (iptables' `-C`
//!   compares dumps); only lookups referring to anonymous sets and jumps by id are rewritten to
//!   names (`__set0`). Table handles come from a counter in the namespace, and those of chains,
//!   rules and sets from a counter in the table; a chain's USE is the number of jumps referring
//!   to it plus the number of rules in it, and a table's USE is the number of its chains and
//!   sets.
//! - Execution ([`Nft::nat`], [`Nft::filter`]; when and where is decided in [`crate::netns`]):
//!   connect and sendto run the nat-type chains on OUTPUT, then on the PREROUTING of a namespace
//!   the connection enters (IPv4), and DNAT replaces the destination address in the socket layer
//!   (the built-in DNS rules docker writes into containers, podman's port forwarding); filter
//!   chains run on OUTPUT and along the path on PREROUTING, INPUT and FORWARD (IPv4). POSTROUTING
//!   and arp, bridge and netdev tables are only recorded, not executed; unknown expressions count
//!   as the rule not matching. `limit`, `quota` and xt's `limit` keep their state with the rule;
//!   a packet's length is that of its headers, as `meta len` gives it.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::cell::RefCell;
use crate::cred::{Cred, cap};
use crate::errno::Errno;
use crate::net::{DumpMessages, NetlinkDump, NetlinkItem, attr, message};
use crate::nsproxy::NetNs;

/// Linux's `NLMSG_GOODSIZE` on 4 KiB pages (`SKB_WITH_OVERHEAD(PAGE_SIZE)`): bounds a single
/// `NFT_MSG_NEWSETELEM` chunk so every multipart set-element message fits inside a page-sized
/// receive buffer (e.g. Go's `syscall.NetlinkRIB`, libmnl).
const DUMP_CHUNK: usize = 3776;

const NFNL_SUBSYS_CTNETLINK: u16 = 1;
const NFNL_SUBSYS_CTNETLINK_EXP: u16 = 2;
const NFNL_SUBSYS_NFTABLES: u16 = 10;
const NFNL_SUBSYS_NFT_COMPAT: u16 = 11;
const NFNL_SUBSYS_COUNT: u16 = 13;
const NFNL_MSG_BATCH_BEGIN: u16 = 16;
const NFNL_MSG_BATCH_END: u16 = 17;
const NFNL_BATCH_GENID: u16 = 1;

const NEWTABLE: u8 = 0;
const GETTABLE: u8 = 1;
const DELTABLE: u8 = 2;
const NEWCHAIN: u8 = 3;
const GETCHAIN: u8 = 4;
const DELCHAIN: u8 = 5;
const NEWRULE: u8 = 6;
const GETRULE: u8 = 7;
const DELRULE: u8 = 8;
const NEWSET: u8 = 9;
const GETSET: u8 = 10;
const DELSET: u8 = 11;
const NEWSETELEM: u8 = 12;
const GETSETELEM: u8 = 13;
const DELSETELEM: u8 = 14;
const NEWGEN: u8 = 15;
const GETGEN: u8 = 16;
const NEWOBJ: u8 = 18;
const GETOBJ: u8 = 19;
const NEWFLOWTABLE: u8 = 22;
const GETFLOWTABLE: u8 = 23;
/// `NFT_MSG_DESTROYTABLE` to `NFT_MSG_DESTROYSETELEM` (since 6.3; table, chain, rule, set and
/// element in that order): like DEL, but also succeeding when the object does not exist.
const DESTROYTABLE: u8 = 26;
const DESTROYSETELEM: u8 = 30;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLM_F_ECHO: u16 = 8;
const NLM_F_DUMP: u16 = 0x300;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLM_F_APPEND: u16 = 0x800;
const NLM_F_NONREC: u16 = 0x100;
/// `NFNLGRP_NFTABLES` (1-based multicast group number on `NETLINK_NETFILTER`).
pub(crate) const NFNLGRP_NFTABLES: u32 = 7;
/// ERESTART: the generation number given at the start of the batch is out of date
/// (`NFNL_BATCH_GENID`).
const ERESTART: i32 = 85;

// Attributes
const TABLE_NAME: u16 = 1;
const TABLE_FLAGS: u16 = 2;
const TABLE_F_DORMANT: u32 = 0x1;
const TABLE_F_OWNER: u32 = 0x2;
const TABLE_F_PERSIST: u32 = 0x4;
const TABLE_USE: u16 = 3;
const TABLE_HANDLE: u16 = 4;
const TABLE_USERDATA: u16 = 6;
const CHAIN_TABLE: u16 = 1;
const CHAIN_HANDLE: u16 = 2;
const CHAIN_NAME: u16 = 3;
const CHAIN_HOOK: u16 = 4;
const CHAIN_POLICY: u16 = 5;
const CHAIN_USE: u16 = 6;
const CHAIN_TYPE: u16 = 7;
const CHAIN_COUNTERS: u16 = 8;
const CHAIN_FLAGS: u16 = 10;
const CHAIN_ID: u16 = 11;
const CHAIN_USERDATA: u16 = 12;
const HOOK_HOOKNUM: u16 = 1;
const HOOK_PRIORITY: u16 = 2;
const RULE_TABLE: u16 = 1;
const RULE_CHAIN: u16 = 2;
const RULE_HANDLE: u16 = 3;
const RULE_EXPRESSIONS: u16 = 4;
const RULE_POSITION: u16 = 6;
const RULE_USERDATA: u16 = 7;
const RULE_CHAIN_ID: u16 = 11;
const SET_TABLE: u16 = 1;
const SET_NAME: u16 = 2;
const SET_FLAGS: u16 = 3;
const SET_KEY_TYPE: u16 = 4;
const SET_KEY_LEN: u16 = 5;
const SET_DATA_TYPE: u16 = 6;
const SET_DATA_LEN: u16 = 7;
const SET_POLICY: u16 = 8;
const SET_DESC: u16 = 9;
const SET_ID: u16 = 10;
const SET_TIMEOUT: u16 = 11;
const SET_GC_INTERVAL: u16 = 12;
const SET_USERDATA: u16 = 13;
const SET_OBJ_TYPE: u16 = 15;
const SET_HANDLE: u16 = 16;
const SET_EXPR: u16 = 17;
const SET_EXPRESSIONS: u16 = 18;
const SET_ELEM_LIST_TABLE: u16 = 1;
const SET_ELEM_LIST_SET: u16 = 2;
const SET_ELEM_LIST_ELEMENTS: u16 = 3;
const SET_ELEM_LIST_SET_ID: u16 = 4;
const SET_ELEM_KEY: u16 = 1;
const SET_ELEM_DATA: u16 = 2;
const SET_ELEM_FLAGS: u16 = 3;
const SET_ELEM_TIMEOUT: u16 = 4;
const SET_ELEM_EXPIRATION: u16 = 5;
const SET_ELEM_EXPR: u16 = 7;
const SET_ELEM_KEY_END: u16 = 10;
const SET_ELEM_EXPRESSIONS: u16 = 11;
const GEN_ID: u16 = 1;
const GEN_PROC_PID: u16 = 2;
const GEN_PROC_NAME: u16 = 3;
const LIST_ELEM: u16 = 1;
const EXPR_NAME: u16 = 1;
const EXPR_DATA: u16 = 2;
const DATA_VALUE: u16 = 1;
const DATA_VERDICT: u16 = 2;
const VERDICT_CODE: u16 = 1;
const VERDICT_CHAIN: u16 = 2;
const VERDICT_CHAIN_ID: u16 = 3;
const IMMEDIATE_DREG: u16 = 1;
const IMMEDIATE_DATA: u16 = 2;
const LOOKUP_SET: u16 = 1;
const LOOKUP_SET_ID: u16 = 4;
const DYNSET_SET_ID: u16 = 2;
const COMPAT_NAME: u16 = 1;
const COMPAT_REV: u16 = 2;
const COMPAT_TYPE: u16 = 3;

const NFT_CHAIN_BASE: u32 = 1;
const NFT_SET_ANONYMOUS: u32 = 1;
const NFT_SET_INTERVAL: u32 = 4;
const NFT_SET_TIMEOUT: u32 = 0x10;
const NFT_SET_ELEM_INTERVAL_END: u32 = 1;
const NFT_JUMP: i32 = -3;
const NFT_GOTO: i32 = -4;
/// Maximum length of a name (`NFT_NAME_MAXLEN`, including the terminating NUL).
const NAME_MAX: usize = 256;

/// The ruleset of one network namespace.
#[derive(Debug, Clone)]
pub(crate) struct Nft {
    /// Generation number (`net->nft.base_seq`): starts at 1 in a new namespace and goes up by one
    /// with every committed change.
    pub generation: u32,
    tables: Vec<Table>,
    /// Table handles (`nft_net->table_handle`): a counter in the namespace; deleted ones are
    /// never reused.
    table_handle: u64,
    recent: RecentLists,
    hashlimits: HashLimits,
}

impl Default for Nft {
    fn default() -> Nft {
        Nft {
            generation: 1,
            tables: Vec::new(),
            table_handle: 0,
            recent: HashMap::new(),
            hashlimits: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct Table {
    family: u8,
    name: Vec<u8>,
    handle: u64,
    flags: u32,
    userdata: Option<Vec<u8>>,
    /// The table's handle counter (`table->hgenerator`): shared by chains, rules and sets.
    hgen: u64,
    chains: Vec<Chain>,
    sets: Vec<Set>,
}

#[derive(Debug, Clone)]
struct Chain {
    name: Vec<u8>,
    handle: u64,
    base: Option<Base>,
    userdata: Option<Vec<u8>>,
    rules: Vec<Rule>,
    /// Id within the batch (`NFTA_CHAIN_ID`): rules in the same batch find the chain by it.
    id: Option<u32>,
}

#[derive(Debug, Clone)]
struct Base {
    hooknum: u32,
    priority: i32,
    ty: Vec<u8>,
    policy: u32,
    /// `NFTA_CHAIN_COUNTERS` was given at creation (dumps include the counters, always 0).
    counters: bool,
}

#[derive(Debug, Clone)]
struct Rule {
    handle: u64,
    /// Contents of `NFTA_RULE_EXPRESSIONS` (a series of `NFTA_LIST_ELEM`).
    exprs: Vec<u8>,
    userdata: Option<Vec<u8>>,
    /// The state of its rate expressions, by their position in the rule; shared with the copies
    /// a batch makes of the rule.
    rates: Rates,
    recent: Vec<(usize, RecentMatch)>,
    hashlimits: Vec<HashMatch>,
}

type RecentLists = HashMap<Vec<u8>, Rc<RefCell<RecentList>>>;

/// An xt_recent match (xt_recent_mtinfo v0/v1). Rules name a common list within their netns.
#[derive(Debug, Clone)]
struct RecentMatch {
    name: Vec<u8>,
    mask: [u8; 16],
    flags: u8,
    invert: bool,
    dest: bool,
    hits: usize,
    seconds: u32,
}

impl RecentMatch {
    const CHECK: u8 = 1;
    const SET: u8 = 2;
    const UPDATE: u8 = 4;
    const REMOVE: u8 = 8;
    const TTL: u8 = 16;
    const REAP: u8 = 32;
    const OPERATIONS: u8 = Self::CHECK | Self::SET | Self::UPDATE | Self::REMOVE;

    fn for_rule(raw: &[u8], lists: &mut RecentLists) -> Result<Vec<(usize, Self)>, Fail> {
        let mut matches = Vec::new();
        for (at, (name, data)) in exprs(raw).into_iter().enumerate() {
            if name != b"match" {
                continue;
            }
            let attrs = crate::route::attrs(&data);
            if get_str(&attrs, 1) != Some(b"recent") {
                continue;
            }
            let m = Self::parse(&attrs)?;
            let capacity = if m.hits == 0 {
                32
            } else {
                m.hits.next_power_of_two()
            };
            let empty = |mask| {
                Rc::new(RefCell::new(RecentList {
                    mask,
                    capacity,
                    entries: VecDeque::new(),
                }))
            };
            let list = lists.entry(m.name.clone()).or_insert_with(|| empty(m.mask));
            // Replace the batch's list so a rejected resize preserves the active history.
            if capacity > list.borrow().capacity {
                let mask = list.borrow().mask;
                *list = empty(mask);
            }
            matches.push((at, m));
        }
        Ok(matches)
    }

    fn parse(a: &[(u16, &[u8])]) -> Result<Self, Fail> {
        let invalid = || fail(Errno::EINVAL);
        let rev = get_be32(a, 2).ok_or_else(invalid)?;
        let info = get(a, 3).ok_or_else(invalid)?;
        let required = match rev {
            0 => 212,
            1 => 228,
            _ => return Err(fail(Errno::ENOENT)),
        };
        if info.len() < required {
            return Err(invalid());
        }
        let seconds = u32::from_ne_bytes(info[..4].try_into().unwrap());
        let hits = u32::from_ne_bytes(info[4..8].try_into().unwrap()) as usize;
        let flags = info[8];
        let op = flags & Self::OPERATIONS;
        let name = &info[10..210];
        let name = &name[..name.iter().position(|&c| c == 0).ok_or_else(invalid)?];
        if flags & !(Self::OPERATIONS | Self::TTL | Self::REAP) != 0
            || op.count_ones() != 1
            || hits >= 256
            || (op == Self::SET || op == Self::REMOVE) && (seconds != 0 || hits != 0 || flags != op)
            || flags & Self::REAP != 0 && seconds == 0
            || name.is_empty()
            || name.contains(&b'/')
            || name == b"."
            || name == b".."
        {
            return Err(invalid());
        }
        Ok(Self {
            name: name.to_vec(),
            mask: if rev == 0 {
                [255; 16]
            } else {
                info[212..228].try_into().unwrap()
            },
            flags,
            invert: info[9] != 0,
            dest: info[210] == 1,
            hits,
            seconds,
        })
    }
}

#[derive(Debug, Clone)]
struct RecentEntry {
    addr: Vec<u8>,
    ttl: u8,
    stamps: VecDeque<Instant>,
}

#[derive(Debug, Clone)]
struct RecentList {
    mask: [u8; 16],
    capacity: usize,
    // Oldest update first. Linux's default ip_list_tot is 100 addresses per named list.
    entries: VecDeque<RecentEntry>,
}

impl RecentList {
    fn matches(&mut self, m: &RecentMatch, p: &Packet<'_>, now: Instant) -> bool {
        let address = if m.dest { p.dst } else { p.src };
        let addr: Vec<_> = address
            .iter()
            .zip(self.mask)
            .map(|(&a, mask)| a & mask)
            .collect();
        let ttl = if p.hook == HOOK_FORWARD { 65 } else { 64 };
        let pos = self
            .entries
            .iter()
            .position(|e| e.addr == addr && (m.flags & RecentMatch::TTL == 0 || e.ttl == ttl));
        let op = m.flags & RecentMatch::OPERATIONS;
        let Some(i) = pos else {
            if op != RecentMatch::SET {
                return m.invert;
            }
            if self.entries.len() == 100 {
                self.entries.pop_front();
            }
            self.entries.push_back(RecentEntry {
                addr,
                ttl,
                stamps: VecDeque::from([now]),
            });
            return !m.invert;
        };
        if op == RecentMatch::REMOVE {
            self.entries.remove(i);
            return !m.invert;
        }
        let in_window = |stamp: &Instant| {
            m.seconds == 0
                || now.duration_since(*stamp) <= std::time::Duration::from_secs(m.seconds.into())
        };
        let hit = op == RecentMatch::SET
            || self.entries[i]
                .stamps
                .iter()
                .rev()
                .take_while(|s| in_window(s))
                .count()
                >= m.hits.max(1);
        let result = hit != m.invert;
        let update = op == RecentMatch::SET || op == RecentMatch::UPDATE && result;
        let reap = m.flags & RecentMatch::REAP != 0
            && !(i == 0 && update)
            && self
                .entries
                .front()
                .and_then(|e| e.stamps.back())
                .is_some_and(|t| !in_window(t));
        if update {
            let mut entry = self.entries.remove(i).unwrap();
            if entry.stamps.len() == self.capacity {
                entry.stamps.pop_front();
            }
            entry.stamps.push_back(now);
            entry.ttl = ttl;
            self.entries.push_back(entry);
        }
        if reap {
            self.entries.pop_front();
        }
        result
    }
}

/// xt_hashlimit tables are named within a family and network namespace. Rules keep the table
/// alive, including across unrelated ruleset transactions.
type HashLimits = HashMap<(u8, Vec<u8>), std::rc::Weak<RefCell<HashLimit>>>;

#[derive(Debug, Clone)]
struct HashMatch {
    at: usize,
    invert: bool,
    table: Rc<RefCell<HashLimit>>,
}

impl HashMatch {
    fn for_rule(raw: &[u8], family: u8, tables: &mut HashLimits) -> Result<Vec<Self>, Fail> {
        let mut matches = Vec::new();
        for (at, (name, data)) in exprs(raw).into_iter().enumerate() {
            if name != b"match" {
                continue;
            }
            let a = crate::route::attrs(&data);
            if get_str(&a, COMPAT_NAME) != Some(b"hashlimit") {
                continue;
            }
            let invalid = || fail(Errno::EINVAL);
            let rev = get_be32(&a, COMPAT_REV).ok_or_else(invalid)?;
            let info = get(&a, 3).ok_or_else(invalid)?;
            let (name_len, mode_at, mask_at) = match rev {
                1 => (16, 16, 44),
                2 => (255, 272, 292),
                3 => (255, 272, 296),
                _ => return Err(fail(Errno::ENOENT)),
            };
            if info.len() < mask_at + 2 {
                return Err(invalid());
            }
            let end = info[..name_len]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(invalid)?;
            let name = &info[..end];
            let word = |i: usize| u32::from_ne_bytes(info[i..i + 4].try_into().unwrap());
            let wide = |i: usize| u64::from_ne_bytes(info[i..i + 8].try_into().unwrap());
            let (avg, burst, size_at) = if rev == 1 {
                (u64::from(word(20)), u64::from(word(24)), 28)
            } else {
                (wide(256), wide(264), 276)
            };
            let mode = word(mode_at);
            let expire = word(size_at + 12);
            let masks = [info[mask_at], info[mask_at + 1]];
            let bits = if family == 2 { 32 } else { 128 };
            if name.is_empty()
                || name.contains(&b'/')
                || masks.iter().any(|&m| m > bits)
                || mode & !127 != 0
                || expire == 0
                || word(size_at + 8) == 0
                || avg == 0
            {
                return Err(invalid());
            }
            let bytes = mode & 32 != 0;
            let policy = if mode & 64 != 0 {
                if rev != 3 || word(292) == 0 || avg > u64::from(u32::MAX) {
                    return Err(invalid());
                }
                let rate = if bytes {
                    (u64::from(u32::MAX) / avg - 1) * 16
                } else {
                    1_000_000 / avg
                };
                let threshold = if bytes {
                    burst.max(1).saturating_mul(rate)
                } else {
                    burst.saturating_add(rate)
                };
                HashPolicy::Window {
                    interval: Duration::from_secs(word(292).into()),
                    rate,
                    threshold,
                    bytes,
                }
            } else if bytes {
                HashPolicy::Bytes {
                    avg: u32::try_from(avg).map_err(|_| invalid())?,
                    burst,
                }
            } else {
                let unit = if rev == 1 { 100_000 } else { 1_000 };
                let cost = avg.checked_mul(unit).ok_or_else(invalid)?;
                let capacity = cost
                    .checked_mul(burst)
                    .filter(|&c| c != 0)
                    .ok_or_else(invalid)?;
                HashPolicy::Packets { cost, capacity }
            };
            let key = (family, name.to_vec());
            let entry = tables.entry(key).or_default();
            let table = entry.upgrade().unwrap_or_else(|| {
                let size = word(size_at);
                let size = if size == 0 { 8192 } else { size.min(1 << 20) };
                let max = word(size_at + 4);
                let max = if max == 0 {
                    size * 8
                } else {
                    max.clamp(size, 1 << 20)
                };
                let table = Rc::new(RefCell::new(HashLimit {
                    mode,
                    masks,
                    policy,
                    max: max as usize,
                    expire: Duration::from_millis(expire.into()),
                    gc_ms: word(size_at + 8),
                    last_gc: Instant::now(),
                    entries: HashMap::new(),
                }));
                *entry = Rc::downgrade(&table);
                table
            });
            matches.push(Self {
                at,
                invert: mode & 16 != 0,
                table,
            });
        }
        Ok(matches)
    }
}

#[derive(Debug)]
enum HashPolicy {
    Packets {
        cost: u64,
        capacity: u64,
    },
    Bytes {
        avg: u32,
        burst: u64,
    },
    Window {
        interval: Duration,
        rate: u64,
        threshold: u64,
        bytes: bool,
    },
}

#[derive(Debug)]
struct HashLimit {
    mode: u32,
    masks: [u8; 2],
    policy: HashPolicy,
    max: usize,
    expire: Duration,
    gc_ms: u32,
    last_gc: Instant,
    entries: HashMap<Vec<u8>, HashEntry>,
}

#[derive(Debug)]
struct HashEntry {
    seen: Instant,
    last: Instant,
    credit: u64,
    refills: u64,
    previous_over: bool,
}

impl HashLimit {
    fn key(&self, packet: &Packet<'_>) -> Vec<u8> {
        const DST_IP: u32 = 1;
        const DST_PORT: u32 = 2;
        const SRC_IP: u32 = 4;
        const SRC_PORT: u32 = 8;
        let mut key = Vec::new();
        for (flag, addr, bits) in [
            (SRC_IP, packet.src, self.masks[0]),
            (DST_IP, packet.dst, self.masks[1]),
        ] {
            if self.mode & flag != 0 {
                for (i, byte) in addr.iter().enumerate() {
                    let keep = (usize::from(bits).saturating_sub(i * 8)).min(8);
                    key.push(byte & (0xff00u16 >> keep) as u8);
                }
            }
        }
        for (flag, port) in [(SRC_PORT, packet.sport), (DST_PORT, packet.dport)] {
            if self.mode & flag != 0 {
                key.extend(port.to_be_bytes());
            }
        }
        key
    }

    fn matches(&mut self, packet: &Packet<'_>, len: u64, now: Instant) -> Option<bool> {
        let key = self.key(packet);
        // Apply the periodic collector up to the last elapsed tick. An idle bucket can
        // still be reused between its expiry and the following collection.
        let elapsed_ms = now.duration_since(self.last_gc).as_millis() as u64;
        let period = u64::from(self.gc_ms);
        if elapsed_ms >= period {
            self.last_gc += Duration::from_millis(elapsed_ms - elapsed_ms % period);
            self.entries.retain(|_, entry| {
                self.last_gc.saturating_duration_since(entry.seen) < self.expire
            });
        }
        if self.entries.len() >= self.max && !self.entries.contains_key(&key) {
            return None;
        }
        let fresh = || {
            let (credit, refills) = match self.policy {
                HashPolicy::Packets { capacity, .. } => (capacity, 0),
                HashPolicy::Bytes { burst, .. } => (1_000_000_000, burst),
                HashPolicy::Window { .. } => (0, 0),
            };
            HashEntry {
                seen: now,
                last: now,
                credit,
                refills,
                previous_over: false,
            }
        };
        let entry = self.entries.entry(key).or_insert_with(fresh);
        entry.seen = now;
        let elapsed = now.duration_since(entry.last);
        let (cost, capacity) = match self.policy {
            HashPolicy::Window {
                interval,
                rate,
                threshold,
                bytes,
            } => {
                if elapsed >= interval {
                    entry.previous_over = u128::from(entry.credit) * interval.as_nanos()
                        > u128::from(rate) * elapsed.as_nanos();
                    entry.credit = 0;
                    entry.last = now;
                }
                entry.credit = entry.credit.saturating_add(if bytes { len } else { 1 });
                return Some(!entry.previous_over && entry.credit <= threshold);
            }
            HashPolicy::Bytes { avg, .. } => {
                let cost = ((u128::from(len / 16 + 1) * u128::from(avg) * 1_000_000_000) >> 32)
                    .min(1_000_000_000) as u64;
                (cost, 1_000_000_000)
            }
            HashPolicy::Packets { cost, capacity } => (cost, capacity),
        };
        entry.credit = entry
            .credit
            .saturating_add(elapsed.as_nanos() as u64)
            .min(capacity);
        entry.last = now;
        if entry.credit < cost && entry.refills > 0 {
            entry.refills -= 1;
            entry.credit = capacity;
        }
        if entry.credit < cost {
            return Some(false);
        }
        entry.credit -= cost;
        Some(true)
    }
}

/// See [`Rule::rates`].
type Rates = Rc<RefCell<HashMap<usize, Rate>>>;

/// The running state of one rate expression.
#[derive(Debug, Clone, Copy)]
enum Rate {
    /// A token bucket (`nft_limit`, xt's `limit_mt`): nanoseconds of credit, and when it was last
    /// topped up.
    Bucket { tokens: u64, last: Instant },
    /// Bytes counted against a quota (`nft_quota`).
    Used(u64),
}

#[derive(Debug, Clone)]
struct Set {
    name: Vec<u8>,
    handle: u64,
    flags: u32,
    key_len: u32,
    id: Option<u32>,
    /// Other attributes (KEY_TYPE, DATA_TYPE, DATA_LEN, POLICY, DESC, TIMEOUT, USERDATA and so
    /// on), returned as given in dumps.
    other: Vec<(u16, Vec<u8>)>,
    /// Netlink elements in insertion order.
    elems: std::cell::RefCell<Vec<SetElement>>,
    dynamic: std::cell::RefCell<HashMap<Vec<u8>, DynamicElement>>,
}

#[derive(Debug, Clone)]
struct SetElement {
    /// Normalized element attributes, without the remaining expiration.
    wire: Vec<u8>,
    expires: Option<Instant>,
}

impl SetElement {
    fn live(&self, now: Instant) -> bool {
        self.expires.is_none_or(|until| now < until)
    }

    fn snapshot(&self, now: Instant) -> Cow<'_, [u8]> {
        let Some(until) = self.expires else {
            return Cow::Borrowed(&self.wire);
        };
        if elem_flags(&self.wire) & NFT_SET_ELEM_INTERVAL_END != 0 {
            return Cow::Borrowed(&self.wire);
        }
        let mut wire = self.wire.clone();
        let remaining = until.saturating_duration_since(now).as_millis() as u64;
        attr(&mut wire, SET_ELEM_EXPIRATION, &be64(remaining));
        Cow::Owned(wire)
    }
}

#[derive(Debug, Clone)]
struct DynamicElement {
    elem: SetElement,
    exprs: Vec<(Vec<u8>, Vec<u8>)>,
    rates: Rates,
}

impl Set {
    fn other(&self, kind: u16) -> Option<&[u8]> {
        self.other
            .iter()
            .find(|(t, _)| *t == kind)
            .map(|(_, d)| d.as_slice())
    }

    fn initial_index(&self, key: &[u8], flags: u32) -> Option<usize> {
        self.elems
            .borrow()
            .iter()
            .position(|e| elem_key(&e.wire).as_deref() == Some(key) && elem_flags(&e.wire) == flags)
    }

    fn sync_interval_ends(&self, elems: &mut [SetElement]) {
        if self.flags & NFT_SET_INTERVAL == 0 || self.flags & NFT_SET_TIMEOUT == 0 {
            return;
        }
        // Keep wire insertion order for dumps. At a shared key the end closes the
        // preceding interval before the start opens the next one.
        let mut endpoints: Vec<_> = elems
            .iter()
            .enumerate()
            .filter_map(|(i, elem)| {
                let attrs = crate::route::attrs(&elem.wire);
                if get(&attrs, SET_ELEM_KEY_END).is_some() {
                    return None;
                }
                let key = data_value(get(&attrs, SET_ELEM_KEY)?)?;
                let is_start =
                    get_be32(&attrs, SET_ELEM_FLAGS).unwrap_or(0) & NFT_SET_ELEM_INTERVAL_END == 0;
                Some((key, is_start, i))
            })
            .collect();
        endpoints.sort_unstable();
        let mut start_deadline = None;
        for (_, is_start, i) in endpoints {
            if is_start {
                start_deadline = elems[i].expires;
            } else {
                elems[i].expires = start_deadline.take();
            }
        }
    }

    fn element_deadline(
        &self,
        attrs: &[(u16, &[u8])],
        now: Instant,
    ) -> Result<Option<Instant>, Fail> {
        let timeout = get(attrs, SET_ELEM_TIMEOUT);
        let expiration = get(attrs, SET_ELEM_EXPIRATION);
        let interval_end =
            get_be32(attrs, SET_ELEM_FLAGS).unwrap_or(0) & NFT_SET_ELEM_INTERVAL_END != 0;
        if self.flags & NFT_SET_TIMEOUT == 0 || interval_end {
            return if timeout.is_some() || expiration.is_some() {
                Err(fail(Errno::EINVAL))
            } else {
                Ok(None)
            };
        }
        let timeout = timeout
            .or_else(|| self.other(SET_TIMEOUT))
            .map(timeout_ms)
            .transpose()?
            .unwrap_or(0);
        if timeout == 0 {
            return if expiration.is_some() {
                Err(fail(Errno::EOPNOTSUPP))
            } else {
                Ok(None)
            };
        }
        let expiration = expiration.map(timeout_ms).transpose()?.unwrap_or(0);
        if expiration > timeout {
            return Err(fail(Errno::ERANGE));
        }
        let ms = if expiration == 0 { timeout } else { expiration };
        now.checked_add(Duration::from_millis(ms))
            .map(Some)
            .ok_or_else(|| fail(Errno::ERANGE))
    }
}

/// nf_msecs_to_jiffies64 checks the range before converting milliseconds to nanoseconds.
fn timeout_ms(data: &[u8]) -> Result<u64, Fail> {
    let ms = u64::from_be_bytes(data.try_into().map_err(|_| fail(Errno::ERANGE))?);
    if ms >= u64::MAX / 1_000_000 {
        return Err(fail(Errno::ERANGE));
    }
    Ok(ms)
}

// ---- Requests ----

/// A failed request: the error code, and the offending attribute (extack's
/// `NLMSGERR_ATTR_OFFS`: nft uses it to mark the offending word in the command).
#[derive(Debug)]
struct Fail {
    errno: i32,
    /// Address within the request of the offending attribute's contents (the slice given by
    /// [`get`]).
    at: Option<usize>,
}

fn fail(e: Errno) -> Fail {
    Fail {
        errno: e.0,
        at: None,
    }
}

/// The offending attribute is `attr` (`NL_SET_BAD_ATTR`).
fn bad(e: Errno, attr: Option<&[u8]>) -> Fail {
    Fail {
        errno: e.0,
        at: attr.map(|a| a.as_ptr() as usize),
    }
}

/// The parts of one request (a whole message).
struct Req<'a> {
    msg: u8,
    flags: u16,
    seq: u32,
    family: u8,
    attrs: Vec<(u16, &'a [u8])>,
}

impl Req<'_> {
    fn dump(&self) -> bool {
        self.flags & NLM_F_DUMP == NLM_F_DUMP
    }

    fn echo(&self) -> bool {
        self.flags & NLM_F_ECHO != 0
    }
}

/// One committed nftables notification (`NLM_F_ECHO` and/or `NFNLGRP_NFTABLES` multicast).
pub(crate) struct NftNote {
    pub msg: Vec<u8>,
    /// True when already queued unicast onto the sending socket via `NLM_F_ECHO`: multicast
    /// broadcast skips the sender so a subscribed sender does not receive a duplicate.
    pub echo: bool,
}

/// Result of handling one `NETLINK_NETFILTER` datagram: items queued on the sender (replies,
/// resumable dumps, `NLM_F_ECHO` notifications, and `NLMSG_ERROR` acks) plus committed multicast
/// notifications for `NFNLGRP_NFTABLES` listeners in the same namespace.
#[derive(Default)]
pub(crate) struct HandleResult {
    pub replies: Vec<NetlinkItem>,
    pub notes: Vec<NftNote>,
}

impl HandleResult {
    fn reply(msg: Vec<u8>) -> Self {
        Self {
            replies: vec![NetlinkItem::reply(msg)],
            notes: Vec::new(),
        }
    }
}

/// One staged notification recorded while applying a batch, finalized with the committed
/// generation only if the whole batch succeeds.
struct NftEvent {
    msg: u8,
    flags: u16,
    seq: u32,
    family: u8,
    attrs: Vec<u8>,
    echo: bool,
}

/// Staged notifications for one batch.
#[derive(Default)]
struct Events(Vec<NftEvent>);

impl Events {
    fn push(&mut self, r: &Req<'_>, msg: u8, flags: u16, attrs: Vec<u8>) {
        self.push_family(r, r.family, msg, flags, attrs);
    }

    fn push_family(&mut self, r: &Req<'_>, family: u8, msg: u8, flags: u16, attrs: Vec<u8>) {
        self.0.push(NftEvent {
            msg,
            flags,
            seq: r.seq,
            family,
            attrs,
            echo: r.echo(),
        });
    }

    fn push_del_rules(&mut self, r: &Req<'_>, family: u8, table: &Table, chain: &Chain) {
        for i in 0..chain.rules.len() {
            self.push_family(r, family, DELRULE, 0, table.rule_attrs(chain, i, false));
        }
    }

    fn push_del_sets(&mut self, r: &Req<'_>, attrs: Vec<Vec<u8>>) {
        for a in attrs {
            self.push(r, DELSET, 0, a);
        }
    }

    fn push_elem(
        &mut self,
        r: &Req<'_>,
        msg: u8,
        flags: u16,
        table: &[u8],
        set: &[u8],
        wire: &[u8],
    ) {
        self.push(r, msg, flags, encode_elems_attrs(table, set, [wire]));
    }

    /// Finalizes staged events for a committed batch: appends trailing `NFT_MSG_NEWGEN`, encodes
    /// every event with `res_id = generation & 0xffff`, and orders `NLM_F_ECHO` replies before
    /// `acks`.
    fn finish(
        mut self,
        generation: u32,
        begin: &Req<'_>,
        peer: &Peer<'_>,
        acks: Vec<NetlinkItem>,
    ) -> HandleResult {
        if !self.0.is_empty() {
            let any_echo = begin.echo() || self.0.iter().any(|e| e.echo);
            let gen_seq = self
                .0
                .iter()
                .find(|e| e.seq != 0)
                .map_or(begin.seq, |e| e.seq);
            let mut p = Vec::new();
            attr(&mut p, GEN_ID, &be32(generation));
            attr(&mut p, GEN_PROC_PID, &be32(peer.proc_pid));
            attr(&mut p, GEN_PROC_NAME, &cstr(peer.comm));
            self.0.push(NftEvent {
                msg: NEWGEN,
                flags: 0,
                seq: gen_seq,
                family: 0,
                attrs: p,
                echo: any_echo,
            });
        }
        let res_id = (generation & 0xffff) as u16;
        let mut replies = Vec::new();
        let mut notes = Vec::new();
        for ev in self.0 {
            let msg = nfmsg(
                nft_type(ev.msg),
                ev.flags,
                ev.seq,
                peer.pid,
                ev.family,
                res_id,
                &ev.attrs,
            );
            if ev.echo {
                replies.push(NetlinkItem::reply(msg.clone()));
            }
            notes.push(NftNote { msg, echo: ev.echo });
        }
        replies.extend(acks);
        HandleResult { replies, notes }
    }
}

/// Where answers go: the socket's `nl_pid`, `NETLINK_EXT_ACK` and `NETLINK_CAP_ACK`, and the
/// requesting process (`PROC_PID` and `PROC_NAME` of `NFT_MSG_NEWGEN`).
pub(crate) struct Peer<'a> {
    pub pid: u32,
    pub ext_ack: bool,
    pub cap_ack: bool,
    pub proc_pid: u32,
    pub comm: &'a [u8],
}

/// Handles one datagram the guest sent on `NETLINK_NETFILTER`, returning only the sender's items.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn handle(ns: &NetNs, cred: &Cred, data: &[u8], peer: &Peer<'_>) -> Vec<NetlinkItem> {
    handle_with_notes(ns, cred, data, peer).replies
}

/// The first header selects standalone or batch dispatch for the entire netfilter datagram.
/// Returns sender replies and committed `NFNLGRP_NFTABLES` notifications. Messages after the
/// batch end are ignored.
pub(crate) fn handle_with_notes(
    ns: &NetNs,
    cred: &Cred,
    data: &[u8],
    peer: &Peer<'_>,
) -> HandleResult {
    let msgs = split(data);
    let Some(first) = msgs.first() else {
        return HandleResult::default();
    };
    // Needs CAP_NET_ADMIN in the namespace's owner (nfnetlink_rcv: only the first message is
    // acknowledged, the rest are dropped)
    if !cred.ns_capable(&ns.owner, cap::NET_ADMIN) {
        return HandleResult::reply(ack(first, Err(fail(Errno::EPERM)), peer));
    }
    if u16::from_le_bytes([first[4], first[5]]) == NFNL_MSG_BATCH_BEGIN {
        return batch(ns, first, &msgs[1..], peer);
    }
    HandleResult {
        replies: msgs.into_iter().flat_map(|m| single(ns, m, peer)).collect(),
        notes: Vec::new(),
    }
}

/// The messages in one datagram.
fn split(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 16 <= data.len() {
        let len = u32::from_le_bytes(data[off..off + 4].try_into().unwrap()) as usize;
        if len < 16 || off + len > data.len() {
            break;
        }
        out.push(&data[off..off + len]);
        off += len.next_multiple_of(4);
    }
    out
}

/// Stages operations on a ruleset copy. A valid begin and a successful end each honor
/// `NLM_F_ACK`. A failed or missing end leaves the ruleset intact and returns the accumulated
/// ACKs and errors. A request-flagged nested begin discards those replies too. On commit,
/// requested object echoes and the trailing `NFT_MSG_NEWGEN` echo precede all batch ACKs.
fn batch(ns: &NetNs, begin: &[u8], msgs: &[&[u8]], peer: &Peer<'_>) -> HandleResult {
    if begin.len() < 20 {
        return HandleResult::reply(ack(begin, Err(fail(Errno::EINVAL)), peer));
    }
    let res = u16::from_be_bytes([begin[18], begin[19]]);
    if res >= NFNL_SUBSYS_COUNT {
        return HandleResult::reply(ack(begin, Err(fail(Errno::EINVAL)), peer));
    }
    if res != NFNL_SUBSYS_NFTABLES {
        return HandleResult::reply(ack(begin, Err(fail(Errno::EOPNOTSUPP)), peer));
    }
    let b = parse(begin);
    if let Some(genid) = get_be32(&b.attrs, NFNL_BATCH_GENID)
        && genid != 0
        && genid != ns.nft.borrow().generation
    {
        return HandleResult::reply(ack(
            begin,
            Err(Fail {
                errno: ERESTART,
                at: None,
            }),
            peer,
        ));
    }
    let mut st = ns.nft.borrow().clone();
    let mut acks = Vec::new();
    if b.flags & NLM_F_ACK != 0 {
        acks.push(NetlinkItem::reply(ack(begin, Ok(()), peer)));
    }
    let mut events = Events::default();
    let mut failed = false;
    let mut changed = false;
    let mut complete = false;
    for &m in msgs {
        let r = parse(m);
        let ty = u16::from_le_bytes([m[4], m[5]]);
        let event_count = events.0.len();
        let res = if r.flags & NLM_F_REQUEST == 0 {
            Err(fail(Errno::EINVAL))
        } else if ty == NFNL_MSG_BATCH_BEGIN {
            return HandleResult::default();
        } else if ty == NFNL_MSG_BATCH_END {
            complete = true;
            if !failed && r.flags & NLM_F_ACK != 0 {
                acks.push(NetlinkItem::reply(ack(m, Ok(()), peer)));
            }
            break;
        } else if ty >> 8 != NFNL_SUBSYS_NFTABLES {
            Err(fail(Errno::EINVAL))
        } else {
            st.apply(&r, &mut events)
        };
        match res {
            Ok(()) => {
                changed |= r.msg != NEWTABLE || events.0.len() != event_count;
                if r.flags & NLM_F_ACK != 0 {
                    acks.push(NetlinkItem::reply(ack(m, Ok(()), peer)));
                }
            }
            Err(f) => {
                failed = true;
                acks.push(NetlinkItem::reply(ack(m, Err(f), peer)));
            }
        }
    }
    if failed || !complete {
        return HandleResult {
            replies: acks,
            notes: Vec::new(),
        };
    }
    if changed {
        st.generation = st.generation.wrapping_add(1).max(1);
    }
    let generation = st.generation;
    // Ids (NFTA_CHAIN_ID, NFTA_SET_ID) are valid only within one batch
    for t in &mut st.tables {
        t.chains.iter_mut().for_each(|c| c.id = None);
        t.sets.iter_mut().for_each(|s| s.id = None);
    }
    let mut names = std::collections::HashSet::new();
    for table in &st.tables {
        for m in table
            .chains
            .iter()
            .flat_map(|c| &c.rules)
            .flat_map(|r| &r.recent)
            .map(|(_, m)| m)
        {
            names.insert(m.name.as_slice());
        }
    }
    st.recent.retain(|name, _| names.contains(name.as_slice()));
    st.hashlimits.retain(|_, table| table.strong_count() != 0);
    *ns.nft.borrow_mut() = st;
    events.finish(generation, &b, peer, acks)
}

/// One message outside a batch: queries, `NFT_MSG_GETGEN`, xt extension revisions, conntrack.
fn single(ns: &NetNs, m: &[u8], peer: &Peer<'_>) -> Vec<NetlinkItem> {
    let r = parse(m);
    let ty = u16::from_le_bytes([m[4], m[5]]);
    if r.flags & NLM_F_REQUEST == 0 || ty < 0x10 {
        return Vec::new();
    }
    let st = ns.nft.borrow();
    let answer = match ty >> 8 {
        NFNL_SUBSYS_NFTABLES => st.query(&r, peer),
        NFNL_SUBSYS_NFT_COMPAT => compat(&r, peer),
        // The conntrack table is always empty: dumps contain nothing
        NFNL_SUBSYS_CTNETLINK | NFNL_SUBSYS_CTNETLINK_EXP if r.dump() => {
            Ok(dump_reply(Vec::new(), r.seq, peer.pid))
        }
        NFNL_SUBSYS_CTNETLINK | NFNL_SUBSYS_CTNETLINK_EXP => Err(fail(Errno::EOPNOTSUPP)),
        _ => Err(fail(Errno::EINVAL)),
    };
    match answer {
        Ok(mut d) => {
            if r.flags & NLM_F_ACK != 0 && !r.dump() {
                d.push(NetlinkItem::reply(ack(m, Ok(()), peer)));
            }
            d
        }
        Err(f) => vec![NetlinkItem::reply(ack(m, Err(f), peer))],
    }
}

fn parse(m: &[u8]) -> Req<'_> {
    let ty = u16::from_le_bytes([m[4], m[5]]);
    Req {
        msg: ty as u8,
        flags: u16::from_le_bytes([m[6], m[7]]),
        seq: u32::from_le_bytes(m[8..12].try_into().unwrap()),
        family: m.get(16).copied().unwrap_or(0),
        attrs: crate::route::attrs(m.get(20..).unwrap_or_default()),
    }
}

/// The acknowledgement or error for request `req` (a whole message, `netlink_ack`): when the
/// offending attribute is in the request and `NETLINK_EXT_ACK` is set, its offset is attached
/// (counted from the message header, `NLMSGERR_ATTR_OFFS`).
fn ack(req: &[u8], r: Result<(), Fail>, peer: &Peer<'_>) -> Vec<u8> {
    const NLM_F_CAPPED: u16 = 0x100;
    const NLM_F_ACK_TLVS: u16 = 0x200;
    const NLMSGERR_ATTR_OFFS: u16 = 2;
    let (errno, at) = match r {
        Ok(()) => (0, None),
        Err(f) => (f.errno, f.at),
    };
    let base = req.as_ptr() as usize;
    let offs = at
        .filter(|&a| peer.ext_ack && a >= base + 4 && a <= base + req.len())
        .map(|a| (a - 4 - base) as u32);
    let mut p = (-errno).to_le_bytes().to_vec();
    let mut flags = 0;
    if errno == 0 || peer.cap_ack {
        p.extend_from_slice(&req[..16]);
        flags |= NLM_F_CAPPED;
    } else {
        p.extend_from_slice(req);
    }
    if let Some(o) = offs {
        p.resize(p.len().next_multiple_of(4), 0);
        attr(&mut p, NLMSGERR_ATTR_OFFS, &o.to_ne_bytes());
        flags |= NLM_F_ACK_TLVS;
    }
    let seq = u32::from_le_bytes(req[8..12].try_into().unwrap());
    message(NLMSG_ERROR, flags, seq, peer.pid, &p)
}

// ---- Changes ----

/// Known expressions (those `nft_expr_type_get` finds, the ones commonly built into 6.12): others
/// are ENOENT.
const EXPRS: [&str; 40] = [
    "bitwise",
    "byteorder",
    "cmp",
    "connlimit",
    "counter",
    "ct",
    "dup",
    "dynset",
    "exthdr",
    "fib",
    "flow_offload",
    "fwd",
    "hash",
    "immediate",
    "inner",
    "last",
    "limit",
    "log",
    "lookup",
    "masq",
    "match",
    "meta",
    "nat",
    "notrack",
    "numgen",
    "objref",
    "osf",
    "payload",
    "queue",
    "quota",
    "range",
    "redir",
    "reject",
    "rt",
    "socket",
    "synproxy",
    "target",
    "tproxy",
    "tunnel",
    "xfrm",
];

impl Nft {
    /// One change in a batch (`nf_tables_newtable` and so on), staging notifications in `events`.
    fn apply(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        // nf_tables_deltable: family NFPROTO_UNSPEC, or neither a name nor a handle, flushes
        // instead (`nft flush ruleset`, the first line of most nftables.conf files), for any family
        if matches!(r.msg, DELTABLE | DESTROYTABLE)
            && (r.family == 0
                || get(&r.attrs, TABLE_NAME).is_none() && get(&r.attrs, TABLE_HANDLE).is_none())
        {
            self.flush(r, events);
            return Ok(());
        }
        if !valid_family(r.family) {
            return Err(fail(Errno::EAFNOSUPPORT));
        }
        if matches!(r.msg, DESTROYTABLE..=DESTROYSETELEM) {
            let del = Req {
                msg: [DELTABLE, DELCHAIN, DELRULE, DELSET, DELSETELEM]
                    [(r.msg - DESTROYTABLE) as usize],
                attrs: r.attrs.clone(),
                ..*r
            };
            let before = events.0.len();
            let result = if r.msg == DESTROYSETELEM {
                self.set_elems(&del, events, true)
            } else {
                self.apply(&del, events)
            };
            return match result {
                Err(f) if f.errno == Errno::ENOENT.0 => {
                    events.0.truncate(before);
                    Ok(())
                }
                x => x,
            };
        }
        match r.msg {
            NEWTABLE => self.new_table(r, events),
            DELTABLE => {
                let t = self.table_of(r, TABLE_NAME, Some(TABLE_HANDLE))?;
                // NLM_F_NONREC: refuse to delete a table that still has chains or sets (EBUSY).
                if r.flags & NLM_F_NONREC != 0
                    && (!self.tables[t].chains.is_empty() || !self.tables[t].sets.is_empty())
                {
                    return Err(fail(Errno::EBUSY));
                }
                self.remove_table(t, r, events);
                Ok(())
            }
            NEWCHAIN => self.new_chain(r, events),
            DELCHAIN => self.del_chain(r, events),
            NEWRULE => self.new_rule(r, events),
            DELRULE => self.del_rule(r, events),
            NEWSET => self.new_set(r, events),
            DELSET => self.del_set(r, events),
            NEWSETELEM | DELSETELEM => self.set_elems(r, events, false),
            NEWOBJ | NEWFLOWTABLE => Err(fail(Errno::EOPNOTSUPP)),
            // Queries are not in batches (nfnetlink_rcv_batch: callbacks that are not
            // NFNL_CB_BATCH)
            _ => Err(fail(Errno::EINVAL)),
        }
    }

    /// Removes table `idx` and stages cascading `DELRULE`, `DELSET`, `DELCHAIN`, and `DELTABLE`
    /// notifications in Linux's commit order.
    fn remove_table(&mut self, idx: usize, r: &Req<'_>, events: &mut Events) {
        let mut table = self.tables.remove(idx);
        let family = table.family;
        for c in &table.chains {
            events.push_del_rules(r, family, &table, c);
        }
        for s in &table.sets {
            events.push_family(r, family, DELSET, 0, table.set_attrs(s));
        }
        for c in &mut table.chains {
            c.rules.clear();
        }
        table.sets.clear();
        for c in &table.chains {
            events.push_family(r, family, DELCHAIN, 0, table.chain_attrs(c));
        }
        table.chains.clear();
        events.push_family(r, family, DELTABLE, 0, table.table_attrs());
    }

    /// `nft_flush`: deletes every table of the request's family (of all families for
    /// NFPROTO_UNSPEC), only those with its name when it has one; a handle is ignored. Matching
    /// nothing is not an error.
    fn flush(&mut self, r: &Req<'_>, events: &mut Events) {
        let name = get_str(&r.attrs, TABLE_NAME);
        let mut i = 0;
        while i < self.tables.len() {
            let matches = (r.family == 0 || self.tables[i].family == r.family)
                && name.is_none_or(|n| self.tables[i].name == n);
            if matches {
                self.remove_table(i, r, events);
            } else {
                i += 1;
            }
        }
    }

    fn new_table(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let attr = get(&r.attrs, TABLE_NAME);
        let name = get_str(&r.attrs, TABLE_NAME).ok_or_else(|| fail(Errno::EINVAL))?;
        valid_name(name)?;
        let flags_attr = get_be32(&r.attrs, TABLE_FLAGS);
        let flags = flags_attr.unwrap_or(0);
        // OWNER needs table teardown on netlink socket close.
        let known = TABLE_F_DORMANT | TABLE_F_OWNER | TABLE_F_PERSIST;
        if flags & (!known | TABLE_F_OWNER) != 0 {
            return Err(fail(Errno::EOPNOTSUPP));
        }
        if let Some(t) = self.table(r.family, name) {
            if r.flags & NLM_F_EXCL != 0 {
                return Err(bad(Errno::EEXIST, attr));
            }
            if r.flags & NLM_F_REPLACE != 0 {
                return Err(fail(Errno::EOPNOTSUPP));
            }
            let prev = self.tables[t].flags;
            if let Some(flags) = flags_attr
                && flags != prev
            {
                if (flags ^ prev) & TABLE_F_PERSIST != 0 {
                    return Err(fail(Errno::EOPNOTSUPP));
                }
                self.tables[t].flags = flags;
                events.push(r, NEWTABLE, 0, self.tables[t].table_attrs());
            }
            return Ok(());
        }
        self.table_handle += 1;
        self.tables.push(Table {
            family: r.family,
            name: name.to_vec(),
            handle: self.table_handle,
            flags,
            userdata: get(&r.attrs, TABLE_USERDATA).map(<[u8]>::to_vec),
            hgen: 0,
            chains: Vec::new(),
            sets: Vec::new(),
        });
        events.push(
            r,
            NEWTABLE,
            r.flags & (NLM_F_CREATE | NLM_F_EXCL),
            self.tables.last().unwrap().table_attrs(),
        );
        Ok(())
    }

    fn new_chain(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let t = self.table_of(r, CHAIN_TABLE, None)?;
        let table = &mut self.tables[t];
        let name = get_str(&r.attrs, CHAIN_NAME);
        let (existing, attr) = match (name, get_be64(&r.attrs, CHAIN_HANDLE)) {
            (_, Some(h)) => {
                let a = get(&r.attrs, CHAIN_HANDLE);
                let c = table.chains.iter().position(|c| c.handle == h);
                (Some(c.ok_or_else(|| bad(Errno::ENOENT, a))?), a)
            }
            (Some(n), None) => (
                table.chains.iter().position(|c| c.name == n),
                get(&r.attrs, CHAIN_NAME),
            ),
            (None, None) => return Err(fail(Errno::EINVAL)),
        };
        let hook = get(&r.attrs, CHAIN_HOOK).map(crate::route::attrs);
        let policy = get_be32(&r.attrs, CHAIN_POLICY);
        let policy_attr = get(&r.attrs, CHAIN_POLICY);
        if let Some(ci) = existing {
            if r.flags & NLM_F_EXCL != 0 {
                return Err(bad(Errno::EEXIST, attr));
            }
            if r.flags & NLM_F_REPLACE != 0 {
                return Err(fail(Errno::EOPNOTSUPP));
            }
            if policy.is_some() && table.chains[ci].base.is_none() {
                return Err(bad(Errno::EOPNOTSUPP, policy_attr));
            }
            if policy.is_some_and(|p| p > 1) {
                return Err(fail(Errno::EINVAL));
            }
            // An existing chain: hook, priority and type must match the original (when they
            // differ a 6.8 kernel returns EOPNOTSUPP, and nft then refetches its cache and reports
            // "already exists ... with different declaration" itself)
            if let Some(h) = &hook {
                let Some(b) = &table.chains[ci].base else {
                    return Err(bad(Errno::EEXIST, attr));
                };
                let same = get_be32(h, HOOK_HOOKNUM) == Some(b.hooknum)
                    && get_be32(h, HOOK_PRIORITY) == Some(b.priority as u32)
                    && get_str(&r.attrs, CHAIN_TYPE).is_none_or(|t| t == b.ty);
                if !same {
                    return Err(fail(Errno::EOPNOTSUPP));
                }
            }
            // Chain rename (nf_tables_updchain): when identified by handle and given a new name,
            // validate and check for collisions before applying any updates.
            let rename_to = match name {
                Some(new_name) if new_name != table.chains[ci].name => {
                    valid_name(new_name)?;
                    if table.chains.iter().any(|x| x.name == new_name) {
                        return Err(bad(Errno::EEXIST, get(&r.attrs, CHAIN_NAME)));
                    }
                    Some(new_name.to_vec())
                }
                _ => None,
            };
            let mut updated = false;
            if let (Some(b), Some(p)) = (&mut table.chains[ci].base, policy) {
                b.policy = p;
                updated = true;
            }
            if let Some(u) = get(&r.attrs, CHAIN_USERDATA) {
                table.chains[ci].userdata = Some(u.to_vec());
                updated = true;
            }
            if let Some(new_name) = rename_to {
                let old_name = std::mem::replace(&mut table.chains[ci].name, new_name.clone());
                table.rename_chain_refs(&old_name, &new_name);
                updated = true;
            }
            if updated {
                events.push(r, NEWCHAIN, 0, table.chain_attrs(&table.chains[ci]));
            }
            return Ok(());
        }
        if policy.is_some() && hook.is_none() {
            return Err(bad(Errno::EOPNOTSUPP, policy_attr));
        }
        if policy.is_some_and(|p| p > 1) {
            return Err(fail(Errno::EINVAL));
        }
        let name = name.ok_or_else(|| fail(Errno::EINVAL))?;
        valid_name(name)?;
        let base = match hook {
            Some(h) => {
                let hooknum = get_be32(&h, HOOK_HOOKNUM).ok_or_else(|| fail(Errno::EINVAL))?;
                let priority =
                    get_be32(&h, HOOK_PRIORITY).ok_or_else(|| fail(Errno::EINVAL))? as i32;
                let ty = get_str(&r.attrs, CHAIN_TYPE).unwrap_or(b"filter").to_vec();
                // nat chains can only be on prerouting, input, output and postrouting
                let ok = match &ty[..] {
                    b"filter" => true,
                    b"route" => hooknum == 3,
                    b"nat" => matches!(hooknum, 0 | 1 | 3 | 4),
                    _ => return Err(bad(Errno::ENOENT, get(&r.attrs, CHAIN_TYPE))),
                };
                if !ok || hooknum > 5 {
                    return Err(fail(Errno::EOPNOTSUPP));
                }
                Some(Base {
                    hooknum,
                    priority,
                    ty,
                    policy: policy.unwrap_or(1),
                    counters: get(&r.attrs, CHAIN_COUNTERS).is_some(),
                })
            }
            None => None,
        };
        table.hgen += 1;
        let handle = table.hgen;
        table.chains.push(Chain {
            name: name.to_vec(),
            handle,
            base,
            userdata: get(&r.attrs, CHAIN_USERDATA).map(<[u8]>::to_vec),
            rules: Vec::new(),
            id: get_be32(&r.attrs, CHAIN_ID),
        });
        events.push(
            r,
            NEWCHAIN,
            r.flags & (NLM_F_CREATE | NLM_F_EXCL),
            table.chain_attrs(table.chains.last().unwrap()),
        );
        Ok(())
    }

    fn del_chain(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let t = self.table_of(r, CHAIN_TABLE, None)?;
        let table = &mut self.tables[t];
        let (c, attr) = match (
            get_be64(&r.attrs, CHAIN_HANDLE),
            get_str(&r.attrs, CHAIN_NAME),
        ) {
            (Some(h), _) => (
                table.chains.iter().position(|c| c.handle == h),
                get(&r.attrs, CHAIN_HANDLE),
            ),
            (None, Some(n)) => (
                table.chains.iter().position(|c| c.name == n),
                get(&r.attrs, CHAIN_NAME),
            ),
            (None, None) => return Err(fail(Errno::EINVAL)),
        };
        let c = c.ok_or_else(|| bad(Errno::ENOENT, attr))?;
        let name = table.chains[c].name.clone();
        let refs = table.jumps_to(&name);
        // NLM_F_NONREC: not deleted when it has rules or is referenced; otherwise its rules go
        // first, and EBUSY when other chains still jump to it
        if r.flags & NLM_F_NONREC != 0 && refs + table.chains[c].rules.len() > 0 {
            return Err(fail(Errno::EBUSY));
        }
        if refs > 0 {
            return Err(bad(Errno::EBUSY, attr));
        }
        events.push_del_rules(r, r.family, table, &table.chains[c]);
        let mut removed = table.chains.remove(c);
        removed.rules.clear();
        events.push_del_sets(r, table.drop_unused_anonymous());
        events.push(r, DELCHAIN, 0, table.chain_attrs(&removed));
        Ok(())
    }

    fn new_rule(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let t = self.table_of(r, RULE_TABLE, None)?;
        let table = &mut self.tables[t];
        let c = match (
            get_str(&r.attrs, RULE_CHAIN),
            get_be32(&r.attrs, RULE_CHAIN_ID),
        ) {
            (Some(n), _) => table
                .chains
                .iter()
                .position(|c| c.name == n)
                .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, RULE_CHAIN))),
            (None, Some(id)) => table
                .chains
                .iter()
                .position(|c| c.id == Some(id))
                .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, RULE_CHAIN_ID))),
            (None, None) => Err(fail(Errno::EINVAL)),
        }?;
        let replace = match get_be64(&r.attrs, RULE_HANDLE) {
            Some(h) => {
                let a = get(&r.attrs, RULE_HANDLE);
                let at = table.chains[c]
                    .rules
                    .iter()
                    .position(|x| x.handle == h)
                    .ok_or_else(|| bad(Errno::ENOENT, a))?;
                if r.flags & NLM_F_EXCL != 0 {
                    return Err(bad(Errno::EEXIST, a));
                }
                if r.flags & NLM_F_REPLACE == 0 {
                    return Err(fail(Errno::EOPNOTSUPP));
                }
                Some(at)
            }
            None => None,
        };
        let pos_handle = get_be64(&r.attrs, RULE_POSITION);
        let position = match pos_handle {
            Some(p) => Some(
                table.chains[c]
                    .rules
                    .iter()
                    .position(|x| x.handle == p)
                    .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, RULE_POSITION)))?,
            ),
            None => None,
        };
        let from = table.chains[c].name.clone();
        let exprs = match get(&r.attrs, RULE_EXPRESSIONS) {
            Some(e) => table.check_exprs(e, &from)?,
            None => Vec::new(),
        };
        let userdata = get(&r.attrs, RULE_USERDATA).map(<[u8]>::to_vec);
        // Replacing a rule preserves its existing handle (nf_tables_newrule).
        let handle = match replace {
            Some(at) => table.chains[c].rules[at].handle,
            None => {
                table.hgen += 1;
                table.hgen
            }
        };
        let rule = Rule {
            hashlimits: HashMatch::for_rule(&exprs, r.family, &mut self.hashlimits)?,
            recent: RecentMatch::for_rule(&exprs, &mut self.recent)?,
            handle,
            exprs,
            userdata,
            rates: Rc::new(RefCell::new(HashMap::new())),
        };
        if let Some(at) = replace {
            let old_attrs = table.rule_attrs(&table.chains[c], at, false);
            table.chains[c].rules[at] = rule;
            let new_attrs = table.rule_attrs_pos(&table.chains[c], at, pos_handle);
            // Linux's nf_tables_commit always sets NLM_F_APPEND on replace notifications so
            // nft -e prints `add rule` rather than `insert rule`.
            events.push(r, DELRULE, NLM_F_APPEND, old_attrs);
            events.push(r, NEWRULE, NLM_F_APPEND, new_attrs);
            events.push_del_sets(r, table.drop_unused_anonymous());
            return Ok(());
        }
        let rules = &mut table.chains[c].rules;
        let at = match position {
            Some(p) if r.flags & NLM_F_APPEND != 0 => p + 1,
            Some(p) => p,
            None if r.flags & NLM_F_APPEND != 0 => rules.len(),
            None => 0,
        };
        rules.insert(at, rule);
        let new_attrs = table.rule_attrs_pos(&table.chains[c], at, pos_handle);
        events.push(
            r,
            NEWRULE,
            r.flags & (NLM_F_CREATE | NLM_F_EXCL | NLM_F_APPEND),
            new_attrs,
        );
        Ok(())
    }

    fn del_rule(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let t = self.table_of(r, RULE_TABLE, None)?;
        let table = &mut self.tables[t];
        let chain = get_str(&r.attrs, RULE_CHAIN);
        if let Some(n) = chain
            && !table.chains.iter().any(|c| c.name == n)
        {
            return Err(bad(Errno::ENOENT, get(&r.attrs, RULE_CHAIN)));
        }
        let handle = get_be64(&r.attrs, RULE_HANDLE);
        for ci in 0..table.chains.len() {
            if chain.is_some_and(|n| table.chains[ci].name != n) {
                continue;
            }
            match handle {
                Some(h) => {
                    let at = table.chains[ci]
                        .rules
                        .iter()
                        .position(|x| x.handle == h)
                        .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, RULE_HANDLE)))?;
                    let attrs = table.rule_attrs(&table.chains[ci], at, false);
                    table.chains[ci].rules.remove(at);
                    events.push(r, DELRULE, 0, attrs);
                }
                None => {
                    events.push_del_rules(r, r.family, table, &table.chains[ci]);
                    table.chains[ci].rules.clear();
                }
            }
        }
        events.push_del_sets(r, table.drop_unused_anonymous());
        Ok(())
    }

    fn new_set(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let t = self.table_of(r, SET_TABLE, None)?;
        let table = &mut self.tables[t];
        let attr = get(&r.attrs, SET_NAME);
        let name = get_str(&r.attrs, SET_NAME).ok_or_else(|| fail(Errno::EINVAL))?;
        valid_name(name)?;
        let key_len = get_be32(&r.attrs, SET_KEY_LEN).unwrap_or(0);
        if key_len == 0 || key_len > 64 {
            return Err(fail(Errno::EINVAL));
        }
        let flags = get_be32(&r.attrs, SET_FLAGS).unwrap_or(0);
        if let Some(raw) = get(&r.attrs, SET_TIMEOUT) {
            if flags & NFT_SET_TIMEOUT == 0 {
                return Err(bad(Errno::EINVAL, Some(raw)));
            }
            if flags & NFT_SET_ANONYMOUS != 0 {
                return Err(bad(Errno::EOPNOTSUPP, Some(raw)));
            }
            timeout_ms(raw).map_err(|f| bad(Errno(f.errno), Some(raw)))?;
        }
        // A name with %d: take the lowest unused number (anonymous sets are __set%d,
        // nf_tables_set_alloc_name)
        let name = match name.windows(2).position(|w| w == b"%d") {
            Some(at) => {
                let with =
                    |n: usize| [&name[..at], n.to_string().as_bytes(), &name[at + 2..]].concat();
                let n = (0..)
                    .find(|&n| !table.sets.iter().any(|x| x.name == with(n)))
                    .unwrap();
                with(n)
            }
            None => name.to_vec(),
        };
        if table.sets.iter().any(|x| x.name == name) {
            return if r.flags & NLM_F_EXCL != 0 {
                Err(bad(Errno::EEXIST, attr))
            } else {
                Ok(())
            };
        }
        let skip = [
            SET_TABLE,
            SET_NAME,
            SET_FLAGS,
            SET_KEY_LEN,
            SET_ID,
            SET_HANDLE,
        ];
        table.hgen += 1;
        table.sets.push(Set {
            name,
            handle: table.hgen,
            flags,
            key_len,
            id: get_be32(&r.attrs, SET_ID),
            other: r
                .attrs
                .iter()
                .filter(|(t, _)| !skip.contains(t))
                .map(|(t, d)| (*t, d.to_vec()))
                .collect(),
            dynamic: Default::default(),
            elems: Default::default(),
        });
        events.push(
            r,
            NEWSET,
            r.flags & (NLM_F_CREATE | NLM_F_EXCL),
            table.set_attrs(table.sets.last().unwrap()),
        );
        Ok(())
    }

    fn del_set(&mut self, r: &Req<'_>, events: &mut Events) -> Result<(), Fail> {
        let t = self.table_of(r, SET_TABLE, None)?;
        let table = &mut self.tables[t];
        let (s, attr) = match (get_be64(&r.attrs, SET_HANDLE), get_str(&r.attrs, SET_NAME)) {
            (Some(h), _) => (
                table.sets.iter().position(|x| x.handle == h),
                get(&r.attrs, SET_HANDLE),
            ),
            (None, Some(n)) => (
                table.sets.iter().position(|x| x.name == n),
                get(&r.attrs, SET_NAME),
            ),
            (None, None) => return Err(fail(Errno::EINVAL)),
        };
        let s = s.ok_or_else(|| bad(Errno::ENOENT, attr))?;
        if table.uses_set(&table.sets[s].name) {
            return Err(bad(Errno::EBUSY, attr));
        }
        let attrs = table.set_attrs(&table.sets[s]);
        table.sets.remove(s);
        events.push(r, DELSET, 0, attrs);
        Ok(())
    }

    fn set_elems(
        &mut self,
        r: &Req<'_>,
        events: &mut Events,
        ignore_enoent: bool,
    ) -> Result<(), Fail> {
        let t = self.table_of(r, SET_ELEM_LIST_TABLE, None)?;
        let table = &mut self.tables[t];
        let s = match (
            get_str(&r.attrs, SET_ELEM_LIST_SET),
            get_be32(&r.attrs, SET_ELEM_LIST_SET_ID),
        ) {
            (_, Some(id)) if table.sets.iter().any(|x| x.id == Some(id)) => {
                table.sets.iter().position(|x| x.id == Some(id))
            }
            (Some(n), _) => table.sets.iter().position(|x| x.name == n),
            _ => None,
        }
        .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, SET_ELEM_LIST_SET)))?;
        let list = get(&r.attrs, SET_ELEM_LIST_ELEMENTS).map(crate::route::attrs);
        let now = Instant::now();
        let set = &mut table.sets[s];
        if r.msg == DELSETELEM && list.is_none() {
            let drained = set
                .elems
                .get_mut()
                .drain(..)
                .chain(set.dynamic.get_mut().drain().map(|(_, entry)| entry.elem));
            for elem in drained.filter(|e| e.live(now)) {
                events.push_elem(
                    r,
                    DELSETELEM,
                    0,
                    &table.name,
                    &set.name,
                    &elem.snapshot(now),
                );
            }
            return Ok(());
        }
        set.elems.get_mut().retain(|e| e.live(now));
        let initial_len = set.elems.get_mut().len();
        for (_, e) in list.unwrap_or_default() {
            let key = elem_key(e).ok_or_else(|| bad(Errno::EINVAL, Some(e)))?;
            let flags = elem_flags(e);
            let set = &mut table.sets[s];
            let dynamic = set.dynamic.get_mut();
            if dynamic.get(&key).is_some_and(|entry| !entry.elem.live(now)) {
                dynamic.remove(&key);
            }
            if r.msg == DELSETELEM {
                let removed = dynamic.remove(&key).map(|entry| entry.elem).or_else(|| {
                    let at = set.initial_index(&key, flags)?;
                    Some(set.elems.get_mut().remove(at))
                });
                if let Some(elem) = removed {
                    events.push_elem(
                        r,
                        DELSETELEM,
                        0,
                        &table.name,
                        &set.name,
                        &elem.snapshot(now),
                    );
                } else if !ignore_enoent {
                    return Err(bad(Errno::ENOENT, Some(e)));
                }
                continue;
            }

            let expires = set
                .element_deadline(&crate::route::attrs(e), now)
                .map_err(|f| bad(Errno(f.errno), Some(e)))?;
            if set.dynamic.get_mut().contains_key(&key) || set.initial_index(&key, flags).is_some()
            {
                if r.flags & NLM_F_EXCL != 0 {
                    return Err(bad(Errno::EEXIST, Some(e)));
                }
                continue;
            }
            let wire = table
                .check_verdict(
                    &unflag_except(e, Some(SET_ELEM_EXPIRATION)),
                    SET_ELEM_DATA,
                    None,
                )
                .map_err(|f| bad(Errno(f.errno), Some(e)))?;
            let elem = SetElement { wire, expires };
            let set = &mut table.sets[s];
            events.push_elem(
                r,
                NEWSETELEM,
                r.flags & (NLM_F_CREATE | NLM_F_EXCL),
                &table.name,
                &set.name,
                &elem.snapshot(now),
            );
            set.elems.get_mut().push(elem);
        }
        let set = &table.sets[s];
        let mut elems = set.elems.borrow_mut();
        if elems.len() != initial_len {
            set.sync_interval_ends(&mut elems);
        }
        Ok(())
    }

    /// The table in the request (by name, or by handle when there is no name): ENOENT when not
    /// found, with that attribute as the offending one.
    fn table_of(
        &self,
        r: &Req<'_>,
        name_attr: u16,
        handle_attr: Option<u16>,
    ) -> Result<usize, Fail> {
        if let Some(n) = get_str(&r.attrs, name_attr) {
            return self
                .table(r.family, n)
                .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, name_attr)));
        }
        if let Some(a) = handle_attr
            && let Some(h) = get_be64(&r.attrs, a)
        {
            return self
                .tables
                .iter()
                .position(|t| t.family == r.family && t.handle == h)
                .ok_or_else(|| bad(Errno::ENOENT, get(&r.attrs, a)));
        }
        Err(fail(Errno::EINVAL))
    }

    fn table(&self, family: u8, name: &[u8]) -> Option<usize> {
        self.tables
            .iter()
            .position(|t| t.family == family && t.name == name)
    }

    /// There are no tables.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }
}

/// Valid address families (`NFPROTO_*`): inet, ip, arp, netdev, bridge, ip6.
fn valid_family(f: u8) -> bool {
    matches!(f, 1 | 2 | 3 | 5 | 7 | 10)
}

fn valid_name(n: &[u8]) -> Result<(), Fail> {
    if n.is_empty() || n.len() >= NAME_MAX {
        return Err(fail(Errno::EINVAL));
    }
    Ok(())
}

impl Table {
    /// Number of rules and verdict-map elements jumping to chain `name` (immediate or vmap jump
    /// and goto).
    fn jumps_to(&self, name: &[u8]) -> usize {
        let rules: usize = self
            .chains
            .iter()
            .flat_map(|c| &c.rules)
            .map(|r| {
                exprs(&r.exprs)
                    .iter()
                    .filter(|(n, d)| {
                        n == b"immediate" && verdict_chain(d, IMMEDIATE_DATA) == Some(name)
                    })
                    .count()
            })
            .sum();
        let now = Instant::now();
        let maps: usize = self
            .sets
            .iter()
            .map(|s| {
                s.elems
                    .borrow()
                    .iter()
                    .filter(|e| e.live(now) && verdict_chain(&e.wire, SET_ELEM_DATA) == Some(name))
                    .count()
            })
            .sum();
        rules + maps
    }

    /// Updates all jump/goto references in rules and verdict maps when chain `old` is renamed to
    /// `new`.
    fn rename_chain_refs(&mut self, old: &[u8], new: &[u8]) {
        for c in &mut self.chains {
            for r in &mut c.rules {
                if exprs(&r.exprs).iter().any(|(n, d)| {
                    n == b"immediate" && verdict_chain(d, IMMEDIATE_DATA) == Some(old)
                }) {
                    let mut out = Vec::new();
                    for (_, elem) in crate::route::attrs(&r.exprs) {
                        let a = crate::route::attrs(elem);
                        let name = get_str(&a, EXPR_NAME).unwrap_or_default();
                        let data = get(&a, EXPR_DATA).unwrap_or_default();
                        let data = if name == b"immediate"
                            && verdict_chain(data, IMMEDIATE_DATA) == Some(old)
                        {
                            rewrite_verdict_chain(data, IMMEDIATE_DATA, new)
                        } else {
                            data.to_vec()
                        };
                        let mut x = Vec::new();
                        attr(&mut x, EXPR_NAME, &cstr(name));
                        attr(&mut x, EXPR_DATA, &data);
                        attr(&mut out, LIST_ELEM, &x);
                    }
                    r.exprs = out;
                }
            }
        }
        let now = Instant::now();
        for s in &mut self.sets {
            for e in s.elems.get_mut() {
                if e.live(now) && verdict_chain(&e.wire, SET_ELEM_DATA) == Some(old) {
                    e.wire = rewrite_verdict_chain(&e.wire, SET_ELEM_DATA, new);
                }
            }
        }
    }

    /// Removes the anonymous sets no rule uses any more (they go away with the rules when those
    /// are deleted) and returns each removed set's encoded attributes for `DELSET` notifications.
    fn drop_unused_anonymous(&mut self) -> Vec<Vec<u8>> {
        let mut dropped = Vec::new();
        for (i, s) in self.sets.iter().enumerate() {
            if s.flags & NFT_SET_ANONYMOUS != 0 && !self.uses_set(&s.name) {
                dropped.push((i, self.set_attrs(s)));
            }
        }
        for &(i, _) in dropped.iter().rev() {
            self.sets.remove(i);
        }
        dropped.into_iter().map(|(_, attrs)| attrs).collect()
    }

    /// Whether some rule uses set `name` (lookup, dynset).
    fn uses_set(&self, name: &[u8]) -> bool {
        self.chains.iter().flat_map(|c| &c.rules).any(|r| {
            exprs(&r.exprs).iter().any(|(n, d)| {
                (n == b"lookup" || n == b"dynset")
                    && get_str(&crate::route::attrs(d), LOOKUP_SET) == Some(name)
            })
        })
    }

    /// Checks a rule's expressions (`nf_tables_newrule`): names must be known (ENOENT), jump
    /// targets must exist and must not be base chains, and lookup sets must exist. Returns what to
    /// record: sets referred to by lookup and dynset are replaced by names (anonymous sets referred
    /// to by id), and jumps by id are replaced by names.
    fn check_exprs(&self, e: &[u8], from: &[u8]) -> Result<Vec<u8>, Fail> {
        let mut out = Vec::new();
        for (_, elem) in crate::route::attrs(e) {
            // The offending one is this expression (NL_SET_BAD_ATTR in nf_tables_newrule); a loop
            // belongs to the whole rule
            let here = |f: Fail| {
                if f.errno == Errno::EMLINK.0 {
                    f
                } else {
                    bad(Errno(f.errno), Some(elem))
                }
            };
            let a = crate::route::attrs(elem);
            let name = get_str(&a, EXPR_NAME).ok_or_else(|| bad(Errno::EINVAL, Some(elem)))?;
            if !EXPRS.iter().any(|n| n.as_bytes() == name) {
                return Err(bad(Errno::ENOENT, Some(elem)));
            }
            let data = unflag(get(&a, EXPR_DATA).unwrap_or_default());
            let data = match name {
                b"immediate" => self
                    .check_verdict(&data, IMMEDIATE_DATA, Some(from))
                    .map_err(here)?,
                b"lookup" => self.check_set_ref(&data, LOOKUP_SET_ID).map_err(here)?,
                b"dynset" => self.check_set_ref(&data, DYNSET_SET_ID).map_err(here)?,
                _ => data,
            };
            let mut x = Vec::new();
            attr(&mut x, EXPR_NAME, &cstr(name));
            attr(&mut x, EXPR_DATA, &data);
            attr(&mut out, LIST_ELEM, &x);
        }
        Ok(out)
    }

    /// Validates a jump/goto verdict inside `data_attr` (`IMMEDIATE_DATA` for a rule expression or
    /// `SET_ELEM_DATA` for a verdict-map element): the target chain must exist and not be a base
    /// chain, rule jumps cannot form a loop (`from`), and `VERDICT_CHAIN_ID` is rewritten to name.
    fn check_verdict(
        &self,
        bytes: &[u8],
        data_attr: u16,
        from: Option<&[u8]>,
    ) -> Result<Vec<u8>, Fail> {
        let a = crate::route::attrs(bytes);
        let Some(d) = get(&a, data_attr) else {
            return Ok(bytes.to_vec());
        };
        let Some(v) = get(&crate::route::attrs(d), DATA_VERDICT) else {
            return Ok(bytes.to_vec());
        };
        let va = crate::route::attrs(v);
        let code = get_be32(&va, VERDICT_CODE).ok_or_else(|| fail(Errno::EINVAL))? as i32;
        if code != NFT_JUMP && code != NFT_GOTO {
            return Ok(bytes.to_vec());
        }
        let chain = match (get_str(&va, VERDICT_CHAIN), get_be32(&va, VERDICT_CHAIN_ID)) {
            (Some(n), _) => self.chains.iter().find(|c| c.name == n),
            (None, Some(id)) => self.chains.iter().find(|c| c.id == Some(id)),
            (None, None) => return Err(fail(Errno::EINVAL)),
        }
        .ok_or_else(|| fail(Errno::ENOENT))?;
        if chain.base.is_some() {
            return Err(fail(Errno::EOPNOTSUPP));
        }
        // Jumping back to itself (directly or through other chains) is a loop: a 6.8 kernel
        // checks the jump depth (nft_chain_validate), and beyond NFT_JUMP_STACK_SIZE it is
        // EMLINK
        if let Some(from) = from
            && self.reaches(&chain.name, from, 0)
        {
            return Err(fail(Errno::EMLINK));
        }
        // Record it by name
        let mut nv = Vec::new();
        attr(&mut nv, VERDICT_CODE, &be32(code as u32));
        attr(&mut nv, VERDICT_CHAIN, &cstr(&chain.name));
        let mut nd = Vec::new();
        attr(&mut nd, DATA_VERDICT, &nv);
        let mut out = Vec::new();
        for (t, x) in &a {
            if *t == data_attr {
                attr(&mut out, data_attr, &nd);
            } else {
                attr(&mut out, *t, x);
            }
        }
        Ok(out)
    }

    /// Whether chain `goal` can be reached from chain `start` through jumps (including itself).
    fn reaches(&self, start: &[u8], goal: &[u8], depth: usize) -> bool {
        if start == goal {
            return true;
        }
        if depth > JUMP_STACK {
            return false;
        }
        let Some(c) = self.chains.iter().find(|c| c.name == start) else {
            return false;
        };
        c.rules.iter().any(|r| {
            exprs(&r.exprs).iter().any(|(n, d)| {
                n == b"immediate"
                    && verdict_chain(d, IMMEDIATE_DATA)
                        .is_some_and(|t| self.reaches(t, goal, depth + 1))
            })
        })
    }

    /// The set referred to by lookup or dynset: found by id (an anonymous set just created in the
    /// same batch) or by name; the name is recorded and put first (the kernel orders it that way
    /// in dumps).
    fn check_set_ref(&self, data: &[u8], id_attr: u16) -> Result<Vec<u8>, Fail> {
        let a = crate::route::attrs(data);
        let by_id =
            get_be32(&a, id_attr).and_then(|id| self.sets.iter().find(|s| s.id == Some(id)));
        let set = match by_id {
            Some(s) => s,
            None => {
                let n = get_str(&a, LOOKUP_SET).ok_or_else(|| fail(Errno::EINVAL))?;
                self.sets
                    .iter()
                    .find(|s| s.name == n)
                    .ok_or_else(|| fail(Errno::ENOENT))?
            }
        };
        let mut out = Vec::new();
        attr(&mut out, LOOKUP_SET, &cstr(&set.name));
        for (t, x) in &a {
            if *t != LOOKUP_SET && *t != id_attr {
                attr(&mut out, *t, x);
            }
        }
        Ok(out)
    }
}

/// The chain jumped to in `data_attr` (`IMMEDIATE_DATA` or `SET_ELEM_DATA`).
fn verdict_chain(bytes: &[u8], data_attr: u16) -> Option<&[u8]> {
    let d = get(&crate::route::attrs(bytes), data_attr)?;
    let v = get(&crate::route::attrs(d), DATA_VERDICT)?;
    get_str(&crate::route::attrs(v), VERDICT_CHAIN)
}

/// Rewrites `VERDICT_CHAIN` inside `data_attr` (`IMMEDIATE_DATA` or `SET_ELEM_DATA`) to `new_name`.
fn rewrite_verdict_chain(attrs_bytes: &[u8], data_attr: u16, new_name: &[u8]) -> Vec<u8> {
    let a = crate::route::attrs(attrs_bytes);
    let mut out = Vec::new();
    for (t, x) in a {
        if t == data_attr
            && let Some(v) = get(&crate::route::attrs(x), DATA_VERDICT)
        {
            let mut nv = Vec::new();
            for (vt, vx) in crate::route::attrs(v) {
                if vt == VERDICT_CHAIN {
                    attr(&mut nv, VERDICT_CHAIN, &cstr(new_name));
                } else {
                    attr(&mut nv, vt, vx);
                }
            }
            let mut nd = Vec::new();
            attr(&mut nd, DATA_VERDICT, &nv);
            attr(&mut out, data_attr, &nd);
        } else {
            attr(&mut out, t, x);
        }
    }
    out
}

// ---- Queries ----

/// xt extensions (`NFNL_MSG_COMPAT_GET` of `nft_compat`): name, whether it is a target, highest
/// revision.
const XT: [(&str, bool, u32); 52] = [
    ("DNAT", true, 2),
    ("SNAT", true, 2),
    ("MASQUERADE", true, 0),
    ("REDIRECT", true, 0),
    ("REJECT", true, 0),
    ("LOG", true, 0),
    ("NFLOG", true, 0),
    ("MARK", true, 2),
    ("CONNMARK", true, 2),
    ("CT", true, 2),
    ("NOTRACK", true, 0),
    ("TCPMSS", true, 0),
    ("CHECKSUM", true, 0),
    ("NFQUEUE", true, 3),
    ("TPROXY", true, 1),
    ("NETMAP", true, 0),
    ("TEE", true, 1),
    ("CLASSIFY", true, 0),
    ("DSCP", true, 0),
    ("TOS", true, 0),
    ("TRACE", true, 0),
    ("SET", true, 3),
    ("TTL", true, 0),
    ("HL", true, 0),
    ("udp", false, 0),
    ("tcp", false, 0),
    ("icmp", false, 0),
    ("icmp6", false, 0),
    ("conntrack", false, 3),
    ("state", false, 0),
    ("comment", false, 0),
    ("addrtype", false, 1),
    ("mark", false, 1),
    ("connmark", false, 1),
    ("multiport", false, 1),
    ("set", false, 4),
    ("physdev", false, 0),
    ("mac", false, 0),
    ("limit", false, 0),
    ("iprange", false, 1),
    ("owner", false, 1),
    ("pkttype", false, 0),
    ("statistic", false, 0),
    ("string", false, 1),
    ("length", false, 0),
    ("hashlimit", false, 3),
    ("recent", false, 1),
    ("socket", false, 3),
    ("policy", false, 0),
    ("devgroup", false, 0),
    ("cgroup", false, 2),
    ("u32", false, 0),
];

impl Nft {
    /// nftables messages outside batches: `NFT_MSG_GET*`.
    fn query(&self, r: &Req<'_>, peer: &Peer<'_>) -> Result<Vec<NetlinkItem>, Fail> {
        let res = (self.generation & 0xffff) as u16;
        let one = |msg: u8, flags: u16, family: u8, attrs: &[u8]| {
            nfmsg(nft_type(msg), flags, r.seq, peer.pid, family, res, attrs)
        };
        // A dump with address family NFPROTO_UNSPEC lists everything
        let fam = |t: &Table| r.family == 0 || t.family == r.family;
        let by_name = |a: u16| get_str(&r.attrs, a);
        match r.msg {
            GETGEN => {
                let mut p = Vec::new();
                attr(&mut p, GEN_ID, &be32(self.generation));
                attr(&mut p, GEN_PROC_PID, &be32(peer.proc_pid));
                attr(&mut p, GEN_PROC_NAME, &cstr(peer.comm));
                Ok(vec![NetlinkItem::reply(one(NEWGEN, 0, 0, &p))])
            }
            GETTABLE if r.dump() => {
                let m = self
                    .tables
                    .iter()
                    .filter(|t| fam(t))
                    .map(|t| one(NEWTABLE, NLM_F_MULTI, t.family, &t.table_attrs()))
                    .collect();
                Ok(dump_reply(m, r.seq, peer.pid))
            }
            GETTABLE => {
                let t = self.table_of(r, TABLE_NAME, None)?;
                let t = &self.tables[t];
                Ok(vec![NetlinkItem::reply(one(
                    NEWTABLE,
                    0,
                    t.family,
                    &t.table_attrs(),
                ))])
            }
            GETCHAIN if r.dump() => {
                let m = self
                    .tables
                    .iter()
                    .filter(|t| fam(t))
                    .flat_map(|t| {
                        t.chains
                            .iter()
                            .map(|c| one(NEWCHAIN, NLM_F_MULTI, t.family, &t.chain_attrs(c)))
                    })
                    .collect();
                Ok(dump_reply(m, r.seq, peer.pid))
            }
            GETCHAIN => {
                let t = &self.tables[self.table_of(r, CHAIN_TABLE, None)?];
                let n = by_name(CHAIN_NAME).ok_or_else(|| fail(Errno::EINVAL))?;
                let c = t
                    .chains
                    .iter()
                    .find(|c| c.name == n)
                    .ok_or_else(|| fail(Errno::ENOENT))?;
                Ok(vec![NetlinkItem::reply(one(
                    NEWCHAIN,
                    0,
                    t.family,
                    &t.chain_attrs(c),
                ))])
            }
            GETRULE if r.dump() => {
                let (tn, cn) = (by_name(RULE_TABLE), by_name(RULE_CHAIN));
                let mut m = Vec::new();
                for t in self.tables.iter().filter(|t| fam(t)) {
                    if tn.is_some_and(|n| t.name != n) {
                        continue;
                    }
                    for c in &t.chains {
                        if cn.is_some_and(|n| c.name != n) {
                            continue;
                        }
                        for i in 0..c.rules.len() {
                            let p = t.rule_attrs(c, i, true);
                            m.push(one(NEWRULE, NLM_F_MULTI | NLM_F_APPEND, t.family, &p));
                        }
                    }
                }
                Ok(dump_reply(m, r.seq, peer.pid))
            }
            GETRULE => {
                let t = &self.tables[self.table_of(r, RULE_TABLE, None)?];
                let n = by_name(RULE_CHAIN).ok_or_else(|| fail(Errno::EINVAL))?;
                let c = t
                    .chains
                    .iter()
                    .find(|c| c.name == n)
                    .ok_or_else(|| fail(Errno::ENOENT))?;
                let h = get_be64(&r.attrs, RULE_HANDLE).ok_or_else(|| fail(Errno::EINVAL))?;
                let i = c
                    .rules
                    .iter()
                    .position(|x| x.handle == h)
                    .ok_or_else(|| fail(Errno::ENOENT))?;
                Ok(vec![NetlinkItem::reply(one(
                    NEWRULE,
                    0,
                    t.family,
                    &t.rule_attrs(c, i, false),
                ))])
            }
            GETSET if r.dump() => {
                let tn = by_name(SET_TABLE);
                let m = self
                    .tables
                    .iter()
                    .filter(|t| fam(t) && tn.is_none_or(|n| t.name == n))
                    .flat_map(|t| {
                        t.sets
                            .iter()
                            .map(|s| one(NEWSET, NLM_F_MULTI, t.family, &t.set_attrs(s)))
                    })
                    .collect();
                Ok(dump_reply(m, r.seq, peer.pid))
            }
            GETSET => {
                let t = &self.tables[self.table_of(r, SET_TABLE, None)?];
                let n = by_name(SET_NAME).ok_or_else(|| fail(Errno::EINVAL))?;
                let s = t
                    .sets
                    .iter()
                    .find(|s| s.name == n)
                    .ok_or_else(|| fail(Errno::ENOENT))?;
                Ok(vec![NetlinkItem::reply(one(
                    NEWSET,
                    0,
                    t.family,
                    &t.set_attrs(s),
                ))])
            }
            GETSETELEM if r.dump() => {
                let t = &self.tables[self.table_of(r, SET_ELEM_LIST_TABLE, None)?];
                let n = by_name(SET_ELEM_LIST_SET).ok_or_else(|| fail(Errno::EINVAL))?;
                let s = t
                    .sets
                    .iter()
                    .find(|s| s.name == n)
                    .ok_or_else(|| fail(Errno::ENOENT))?;
                // nf_tables_dump_set: chunk elements on demand into bounded NFT_MSG_NEWSETELEM
                // multipart messages sized to the caller's receive buffer (capped at DUMP_CHUNK),
                // followed by a final empty NFT_MSG_NEWSETELEM and NLMSG_DONE.
                let now = Instant::now();
                let elements = s
                    .elems
                    .borrow()
                    .iter()
                    .chain(s.dynamic.borrow().values().map(|entry| &entry.elem))
                    .filter(|elem| elem.live(now))
                    .map(|elem| elem.snapshot(now).into_owned())
                    .collect();
                Ok(vec![NetlinkItem::Dump(NetlinkDump::SetElems(
                    SetElemDump::new(
                        r.seq,
                        peer.pid,
                        t.family,
                        res,
                        t.name.clone(),
                        s.name.clone(),
                        elements,
                    ),
                ))])
            }
            GETSETELEM => Err(fail(Errno::EOPNOTSUPP)),
            GETOBJ | GETFLOWTABLE if r.dump() => Ok(dump_reply(Vec::new(), r.seq, peer.pid)),
            GETOBJ | GETFLOWTABLE => Err(fail(Errno::ENOENT)),
            // Changes must be in batches
            _ => Err(fail(Errno::EINVAL)),
        }
    }
}

impl Table {
    fn table_attrs(&self) -> Vec<u8> {
        let mut p = Vec::new();
        attr(&mut p, TABLE_NAME, &cstr(&self.name));
        attr(
            &mut p,
            TABLE_USE,
            &be32((self.chains.len() + self.sets.len()) as u32),
        );
        attr(&mut p, TABLE_HANDLE, &be64(self.handle));
        attr(&mut p, TABLE_FLAGS, &be32(self.flags));
        if let Some(u) = &self.userdata {
            attr(&mut p, TABLE_USERDATA, u);
        }
        p
    }

    fn chain_attrs(&self, c: &Chain) -> Vec<u8> {
        let mut p = Vec::new();
        attr(&mut p, CHAIN_TABLE, &cstr(&self.name));
        attr(&mut p, CHAIN_NAME, &cstr(&c.name));
        attr(&mut p, CHAIN_HANDLE, &be64(c.handle));
        if let Some(b) = &c.base {
            let mut h = Vec::new();
            attr(&mut h, HOOK_HOOKNUM, &be32(b.hooknum));
            attr(&mut h, HOOK_PRIORITY, &be32(b.priority as u32));
            attr(&mut p, CHAIN_HOOK, &h);
            attr(&mut p, CHAIN_POLICY, &be32(b.policy));
            attr(&mut p, CHAIN_TYPE, &cstr(&b.ty));
            if b.counters {
                let mut n = Vec::new();
                attr(&mut n, 1, &be64(0));
                attr(&mut n, 2, &be64(0));
                attr(&mut p, CHAIN_COUNTERS, &n);
            }
            attr(&mut p, CHAIN_FLAGS, &be32(NFT_CHAIN_BASE));
        }
        let used = c.rules.len() + self.jumps_to(&c.name);
        attr(&mut p, CHAIN_USE, &be32(used as u32));
        if let Some(u) = &c.userdata {
            attr(&mut p, CHAIN_USERDATA, u);
        }
        p
    }

    /// A rule; `prev` means including the previous rule's handle, as dumps do
    /// (`NFTA_RULE_POSITION`).
    fn rule_attrs(&self, c: &Chain, i: usize, prev: bool) -> Vec<u8> {
        let pos = (prev && i > 0).then(|| c.rules[i - 1].handle);
        self.rule_attrs_pos(c, i, pos)
    }

    fn rule_attrs_pos(&self, c: &Chain, i: usize, pos: Option<u64>) -> Vec<u8> {
        let r = &c.rules[i];
        let mut p = Vec::new();
        attr(&mut p, RULE_TABLE, &cstr(&self.name));
        attr(&mut p, RULE_CHAIN, &cstr(&c.name));
        attr(&mut p, RULE_HANDLE, &be64(r.handle));
        if let Some(pos) = pos {
            attr(&mut p, RULE_POSITION, &be64(pos));
        }
        attr(&mut p, RULE_EXPRESSIONS, &r.exprs);
        if let Some(u) = &r.userdata {
            attr(&mut p, RULE_USERDATA, u);
        }
        p
    }

    fn set_attrs(&self, s: &Set) -> Vec<u8> {
        let mut p = Vec::new();
        attr(&mut p, SET_TABLE, &cstr(&self.name));
        attr(&mut p, SET_NAME, &cstr(&s.name));
        attr(&mut p, SET_HANDLE, &be64(s.handle));
        attr(&mut p, SET_FLAGS, &be32(s.flags));
        attr(
            &mut p,
            SET_KEY_TYPE,
            s.other(SET_KEY_TYPE).unwrap_or(&[0; 4]),
        );
        attr(&mut p, SET_KEY_LEN, &be32(s.key_len));
        // The order of nf_tables_fill_set
        for t in [
            SET_DATA_TYPE,
            SET_DATA_LEN,
            SET_OBJ_TYPE,
            SET_TIMEOUT,
            SET_GC_INTERVAL,
            SET_POLICY,
            SET_USERDATA,
        ] {
            if let Some(d) = s.other(t) {
                attr(&mut p, t, d);
            }
        }
        attr(
            &mut p,
            SET_DESC,
            &s.other(SET_DESC).map(unflag).unwrap_or_default(),
        );
        for t in [SET_EXPR, SET_EXPRESSIONS] {
            if let Some(d) = s.other(t) {
                attr(&mut p, t, &unflag(d));
            }
        }
        p
    }
}

/// Encodes `NFTA_SET_ELEM_LIST_{TABLE,SET,ELEMENTS}` for a single `NFT_MSG_NEWSETELEM` message.
fn encode_elems_attrs<'a>(
    table: &[u8],
    set: &[u8],
    elems: impl IntoIterator<Item = &'a [u8]>,
) -> Vec<u8> {
    let mut p = Vec::new();
    attr(&mut p, SET_ELEM_LIST_TABLE, &cstr(table));
    attr(&mut p, SET_ELEM_LIST_SET, &cstr(set));
    let mut l = Vec::new();
    for e in elems {
        attr(&mut l, LIST_ELEM, e);
    }
    attr(&mut p, SET_ELEM_LIST_ELEMENTS, &l);
    p
}

/// Resumable `NFT_MSG_GETSETELEM` dump state: packs set elements on demand into bounded
/// `NFT_MSG_NEWSETELEM` multipart messages sized to each receive buffer (capped at
/// [`DUMP_CHUNK`]), followed by the final empty `NFT_MSG_NEWSETELEM` and `NLMSG_DONE`
/// (matching Linux's `nf_tables_dump_set`).
pub(crate) struct SetElemDump {
    seq: u32,
    pid: u32,
    family: u8,
    res_id: u16,
    table: Vec<u8>,
    set: Vec<u8>,
    elems: VecDeque<Vec<u8>>,
    /// Total aligned `NFTA_LIST_ELEM` bytes remaining in `elems`, for O(1) `SO_RCVBUF` accounting.
    elem_bytes: usize,
    /// Fixed byte size of one `NFT_MSG_NEWSETELEM` message carrying zero elements.
    base_msg_len: usize,
    /// Whether the final empty `NFT_MSG_NEWSETELEM` has been delivered.
    tail_sent: bool,
    /// Whether the terminating `NLMSG_DONE` has been delivered.
    done_sent: bool,
}

impl SetElemDump {
    fn elem_attr_len(elem: &[u8]) -> usize {
        (4 + elem.len()).next_multiple_of(4)
    }

    fn new(
        seq: u32,
        pid: u32,
        family: u8,
        res_id: u16,
        table: Vec<u8>,
        set: Vec<u8>,
        elems: Vec<Vec<u8>>,
    ) -> Self {
        let elem_bytes = elems.iter().map(|e| Self::elem_attr_len(e)).sum();
        let base_msg_len = Self::build_msg(seq, pid, family, res_id, &table, &set, []).len();
        Self {
            seq,
            pid,
            family,
            res_id,
            table,
            set,
            elems: VecDeque::from(elems),
            elem_bytes,
            base_msg_len,
            tail_sent: false,
            done_sent: false,
        }
    }

    fn build_msg<'a>(
        seq: u32,
        pid: u32,
        family: u8,
        res_id: u16,
        table: &[u8],
        set: &[u8],
        elems: impl IntoIterator<Item = &'a [u8]>,
    ) -> Vec<u8> {
        let attrs = encode_elems_attrs(table, set, elems);
        nfmsg(
            nft_type(NEWSETELEM),
            NLM_F_MULTI,
            seq,
            pid,
            family,
            res_id,
            &attrs,
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.elems.is_empty() && self.tail_sent && self.done_sent
    }

    pub(crate) fn remaining_bytes(&self) -> usize {
        let mut n = self.elem_bytes;
        if !self.tail_sent {
            n = n.saturating_add(self.base_msg_len);
        }
        if !self.done_sent {
            // NLMSG_DONE with 4-byte i32(0) payload = 20 bytes
            n = n.saturating_add(20);
        }
        n
    }

    /// Produces the next datagram sized for a `max`-byte receive buffer (capped at `DUMP_CHUNK`
    /// for element chunks so each `NFT_MSG_NEWSETELEM` stays bounded and never overflows
    /// `nlattr.nla_len`). Always makes forward progress by emitting at least one element even if
    /// `max` is smaller than a single-element message.
    pub(crate) fn next_datagram(&mut self, max: usize, peek: bool) -> Option<Vec<u8>> {
        if self.is_empty() {
            return None;
        }
        if !self.elems.is_empty() {
            let budget = max.min(DUMP_CHUNK);
            let mut size = self.base_msg_len;
            let mut count = 0;
            for e in &self.elems {
                let add = Self::elem_attr_len(e);
                if count > 0 && size + add > budget {
                    break;
                }
                size += add;
                count += 1;
            }
            let msg = Self::build_msg(
                self.seq,
                self.pid,
                self.family,
                self.res_id,
                &self.table,
                &self.set,
                self.elems.iter().take(count).map(Vec::as_slice),
            );
            if !peek {
                for _ in 0..count {
                    let e = self.elems.pop_front().unwrap();
                    let sub = Self::elem_attr_len(&e);
                    self.elem_bytes = self.elem_bytes.saturating_sub(sub);
                }
            }
            return Some(msg);
        }
        if !self.tail_sent {
            let mut last = Self::build_msg(
                self.seq,
                self.pid,
                self.family,
                self.res_id,
                &self.table,
                &self.set,
                [],
            );
            let d = done(self.seq, self.pid);
            if last.len() + d.len() <= max {
                last.extend(d);
                if !peek {
                    self.tail_sent = true;
                    self.done_sent = true;
                }
            } else if !peek {
                self.tail_sent = true;
            }
            return Some(last);
        }
        let d = done(self.seq, self.pid);
        if !peek {
            self.done_sent = true;
        }
        Some(d)
    }
}

/// Wraps dumped nftables messages in a resumable [`NetlinkDump`] ending with `NLMSG_DONE`.
fn dump_reply(msgs: Vec<Vec<u8>>, seq: u32, pid: u32) -> Vec<NetlinkItem> {
    let mut out = DumpMessages::new();
    out.push_section(msgs);
    out.push_section([done(seq, pid)]);
    vec![NetlinkItem::dump(out)]
}

/// `NFNL_MSG_COMPAT_GET`: whether an xt extension exists, and its highest revision.
fn compat(r: &Req<'_>, peer: &Peer<'_>) -> Result<Vec<NetlinkItem>, Fail> {
    let (Some(name), Some(rev), Some(ty)) = (
        get_str(&r.attrs, COMPAT_NAME),
        get_be32(&r.attrs, COMPAT_REV),
        get_be32(&r.attrs, COMPAT_TYPE),
    ) else {
        return Err(fail(Errno::EINVAL));
    };
    let target = ty == 1;
    let (_, _, max) = XT
        .iter()
        .find(|(n, t, _)| n.as_bytes() == name && *t == target)
        .ok_or_else(|| fail(Errno::ENOENT))?;
    let mut p = Vec::new();
    attr(&mut p, COMPAT_NAME, &cstr(name));
    attr(&mut p, COMPAT_REV, &be32(rev.min(*max)));
    attr(&mut p, COMPAT_TYPE, &be32(ty));
    let t = NFNL_SUBSYS_NFT_COMPAT << 8;
    Ok(vec![NetlinkItem::reply(nfmsg(
        t,
        NLM_F_MULTI,
        r.seq,
        peer.pid,
        r.family,
        0,
        &p,
    ))])
}

// ---- Execution ----

const NF_DROP: i32 = 0;
const NF_ACCEPT: i32 = 1;
const NFT_CONTINUE: i32 = -1;
const NFT_BREAK: i32 = -2;
const NFT_RETURN: i32 = -5;
/// Jump depth (`NFT_JUMP_STACK_SIZE`).
const JUMP_STACK: usize = 16;
/// The PREROUTING and OUTPUT hooks (`NF_INET_PRE_ROUTING`, `NF_INET_LOCAL_OUT`).
pub(crate) const HOOK_PRE_ROUTING: u32 = 0;
/// Linux's `NF_IP_PRI_NAT_DST` (`-100`): default priority of PREROUTING DNAT chains.
pub(crate) const PRI_NAT_DST: i32 = -100;
const HOOK_FORWARD: u32 = 2;
pub(crate) const HOOK_LOCAL_OUT: u32 = 3;
const RTN_UNICAST: u32 = 1;
const RTN_LOCAL: u32 = 2;
const RTN_BROADCAST: u32 = 3;
const RTN_MULTICAST: u32 = 5;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;

/// A packet being sent (as the socket layer sees it at connect and sendto, with guest addresses).
pub(crate) struct Packet<'a> {
    /// Addresses: 4 bytes for IPv4, 16 bytes for IPv6.
    pub src: &'a [u8],
    pub dst: &'a [u8],
    /// Destination address as the connection first entered this namespace.
    pub original_dst: &'a [u8],
    pub proto: u8,
    pub sport: u16,
    pub dport: u16,
    pub uid: u32,
    pub gid: u32,
    /// The type of an address in this namespace (`RTN_LOCAL` and so on; used by fib's addrtype and
    /// xt's addrtype).
    pub addr_type: &'a dyn Fn(&[u8]) -> u32,
    /// Index and name of the output interface (on OUTPUT and FORWARD; not yet known on
    /// PREROUTING and INPUT, see [`Eval::meta`]).
    pub oif: &'a dyn Fn() -> (u32, Vec<u8>),
    /// Hook: [`HOOK_PRE_ROUTING`], INPUT (1), FORWARD (2) or [`HOOK_LOCAL_OUT`] (POSTROUTING is
    /// never evaluated).
    pub hook: u32,
    /// Input interface (on PREROUTING, INPUT and FORWARD; none on OUTPUT).
    pub iif: Option<Iif>,
    /// Connection tracking state (`NF_CT_STATE_BIT`): the first packet of a new connection is
    /// [`CT_NEW`], and UDP sent back to a peer already received from is [`CT_ESTABLISHED`].
    pub ct_state: u32,
    /// The packet's initial mark (`skb->mark`): the socket's `SO_MARK` for locally sent packets,
    /// cleared when entering another namespace through a veth (`skb_scrub_packet`).
    pub mark: u32,
}

pub(crate) const CT_ESTABLISHED: u32 = 2;
pub(crate) const CT_NEW: u32 = 8;

/// The interface a packet came in on: index, name and its first address (redirect rewrites to
/// this address, `nf_nat_redirect_ipv4`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Iif {
    pub index: u32,
    pub name: Vec<u8>,
    pub addr: Vec<u8>,
}

/// The result of nat chains and filter chains.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Accept,
    Drop,
    /// reject: the error code the initiator gets (translated from ICMP unreachable or TCP RST).
    Reject(i32),
    /// Rewrite the destination to this address and port (`None` keeps the port).
    Dnat(Vec<u8>, Option<u16>),
}

/// The generic part of address types ([`Packet::addr_type`]): multicast and broadcast; the rest is
/// left to `local`.
pub(crate) fn addr_type(a: &[u8], local: impl Fn(&[u8]) -> bool) -> u32 {
    match a.len() {
        4 if a[0] & 0xf0 == 0xe0 => RTN_MULTICAST,
        4 if a == [255; 4] || a == [0; 4] => RTN_BROADCAST,
        16 if a[0] == 0xff => RTN_MULTICAST,
        _ if local(a) => RTN_LOCAL,
        _ => RTN_UNICAST,
    }
}

impl Nft {
    /// Whether hook `hook` has a nat-type base chain (if not, no packet needs to be synthesized).
    pub(crate) fn has_nat(&self, hook: u32) -> bool {
        self.has(hook, true)
    }

    /// Whether hook `hook` has a filter- or route-type base chain.
    pub(crate) fn has_filter(&self, hook: u32) -> bool {
        self.has(hook, false)
    }

    fn has(&self, hook: u32, nat: bool) -> bool {
        self.tables.iter().any(|t| {
            t.flags & TABLE_F_DORMANT == 0
                && t.chains.iter().any(|c| {
                    c.base
                        .as_ref()
                        .is_some_and(|b| b.hooknum == hook && (b.ty == b"nat") == nat)
                })
        })
    }

    fn base_chains(&self, fam: u8, hook: u32, nat: bool) -> Vec<(&Table, &Chain, i32)> {
        let mut chains = Vec::new();
        for t in &self.tables {
            if (t.family != fam && t.family != 1) || t.flags & TABLE_F_DORMANT != 0 {
                continue;
            }
            for c in &t.chains {
                if let Some(b) = &c.base
                    && b.hooknum == hook
                    && (b.ty == b"nat") == nat
                {
                    chains.push((t, c, b.priority));
                }
            }
        }
        chains.sort_by_key(|(_, _, prio)| *prio);
        chains
    }

    fn eval<'a>(&'a self, p: &'a Packet<'a>, nh: &[u8], th: &[u8], mark: u32) -> Eval<'a> {
        Eval {
            recent: &self.recent,
            p,
            nh: nh.to_vec(),
            th: th.to_vec(),
            regs: [0; 80],
            verdict: NFT_CONTINUE,
            chain: None,
            mark,
            dnat: None,
            reject: None,
            rates: None,
            at: 0,
        }
    }

    /// Runs the nat chains on hook `p.hook` (`nf_nat_inet_fn`): one by one by priority, stopping
    /// at the first that DNATs or drops. Address families: IPv4 packets look at ip and inet
    /// tables, IPv6 ones at ip6 and inet tables.
    pub(crate) fn nat(&self, p: &Packet<'_>) -> Outcome {
        let fam = if p.dst.len() == 4 { 2 } else { 10 };
        let chains = self.base_chains(fam, p.hook, true);
        if chains.is_empty() {
            return Outcome::Accept;
        }
        let (nh, th) = headers(p);
        let mut mark = p.mark;
        for (t, c, _) in chains {
            let mut e = self.eval(p, &nh, &th, mark);
            let v = run_chain(&mut e, t, c);
            mark = e.mark;
            if v == NF_DROP {
                return e.reject.map_or(Outcome::Drop, Outcome::Reject);
            }
            if let Some((a, port)) = e.dnat {
                return Outcome::Dnat(a, port);
            }
        }
        Outcome::Accept
    }

    /// Runs the filter- and route-type chains on hook `p.hook`: one by one by priority, stopping
    /// at the first drop (reject), and running the next one after an accept (each base chain gives
    /// its own verdict).
    #[cfg(test)]
    pub(crate) fn filter(&self, p: &Packet<'_>) -> Outcome {
        self.filter_with_mark(p).0
    }

    /// Like [`Self::filter`], also returning the resulting packet mark so the next hook in the
    /// same namespace observes `meta mark set`.
    pub(crate) fn filter_with_mark(&self, p: &Packet<'_>) -> (Outcome, u32) {
        self.run_filter(p.hook, p, None, p.mark)
    }

    /// Runs the filter- and route-type chains on `HOOK_PRE_ROUTING` in priority order: on Linux,
    /// PREROUTING DNAT is always registered at `NF_IP_PRI_NAT_DST` ([`PRI_NAT_DST`], `-100`), so
    /// when `dnated` is true, chains with `priority < PRI_NAT_DST` see `pre` (the pre-DNAT
    /// destination) while chains with `priority >= PRI_NAT_DST` see `post` (the post-DNAT
    /// destination). Returns the verdict and resulting packet mark.
    pub(crate) fn filter_prerouting(
        &self,
        pre: &Packet<'_>,
        post: &Packet<'_>,
        dnated: bool,
    ) -> (Outcome, u32) {
        self.run_filter(HOOK_PRE_ROUTING, post, dnated.then_some(pre), pre.mark)
    }

    fn run_filter(
        &self,
        hook: u32,
        post: &Packet<'_>,
        pre: Option<&Packet<'_>>,
        mut mark: u32,
    ) -> (Outcome, u32) {
        let fam = if post.dst.len() == 4 { 2 } else { 10 };
        let chains = self.base_chains(fam, hook, false);
        if chains.is_empty() {
            return (Outcome::Accept, mark);
        }
        let (post_nh, post_th) = headers(post);
        let pre_hdrs = pre.map(headers);
        for (t, c, prio) in chains {
            let (p, nh, th) = match (pre, &pre_hdrs) {
                (Some(pre), Some((pre_nh, pre_th))) if prio < PRI_NAT_DST => (pre, pre_nh, pre_th),
                _ => (post, &post_nh, &post_th),
            };
            let mut e = self.eval(p, nh, th, mark);
            let v = run_chain(&mut e, t, c);
            mark = e.mark;
            if v == NF_DROP {
                return (e.reject.map_or(Outcome::Drop, Outcome::Reject), mark);
            }
        }
        (Outcome::Accept, mark)
    }

    /// Whether IPv4 (with `v6`, IPv6) packets in this namespace go through connection tracking:
    /// Linux attaches the conntrack hooks only when the ruleset has expressions that use it
    /// (`nf_ct_netns_get`, called when an expression is initialized, dormant tables included); ip
    /// and ip6 tables each cover their own family, and inet tables cover both. An empty nat chain
    /// does not count (checked against native). `SO_ORIGINAL_DST` answers by it for connections
    /// that were not NATed ([`crate::origdst`]).
    pub(crate) fn tracks(&self, v6: bool) -> bool {
        /// Expressions, xt targets and matches that call `nf_ct_netns_get` when initialized.
        const EXPRS: [&[u8]; 7] = [
            b"ct",
            b"nat",
            b"masq",
            b"redir",
            b"connlimit",
            b"flow_offload",
            b"synproxy",
        ];
        const XT: [&[u8]; 10] = [
            b"DNAT",
            b"SNAT",
            b"MASQUERADE",
            b"REDIRECT",
            b"NETMAP",
            b"CONNMARK",
            b"CT",
            b"conntrack",
            b"state",
            b"connmark",
        ];
        let fam = if v6 { 10 } else { 2 };
        self.tables
            .iter()
            .filter(|t| t.family == fam || t.family == 1)
            .flat_map(|t| &t.chains)
            .flat_map(|c| &c.rules)
            .any(|r| {
                exprs(&r.exprs).iter().any(|(name, data)| match &name[..] {
                    b"target" | b"match" => {
                        let a = crate::route::attrs(data);
                        get_str(&a, COMPAT_NAME).is_some_and(|n| XT.contains(&n))
                    }
                    n => EXPRS.contains(&n),
                })
            })
    }
}

fn headers(p: &Packet<'_>) -> (Vec<u8>, Vec<u8>) {
    let th: Vec<u8> = match p.proto {
        IPPROTO_TCP => {
            let mut t = vec![0; 20];
            t[..2].copy_from_slice(&p.sport.to_be_bytes());
            t[2..4].copy_from_slice(&p.dport.to_be_bytes());
            t[12] = 0x50;
            t[13] = 0x02; // SYN
            t[14..16].copy_from_slice(&64240u16.to_be_bytes());
            t
        }
        IPPROTO_UDP => {
            let mut t = vec![0; 8];
            t[..2].copy_from_slice(&p.sport.to_be_bytes());
            t[2..4].copy_from_slice(&p.dport.to_be_bytes());
            t[4..6].copy_from_slice(&8u16.to_be_bytes());
            t
        }
        _ => Vec::new(),
    };
    let nh = if p.dst.len() == 4 {
        let mut h = vec![0; 20];
        h[0] = 0x45;
        h[2..4].copy_from_slice(&((20 + th.len()) as u16).to_be_bytes());
        h[6] = 0x40; // DF
        h[8] = 64;
        h[9] = p.proto;
        h[12..16].copy_from_slice(p.src);
        h[16..20].copy_from_slice(p.dst);
        h
    } else {
        let mut h = vec![0; 40];
        h[0] = 0x60;
        h[4..6].copy_from_slice(&(th.len() as u16).to_be_bytes());
        h[6] = p.proto;
        h[7] = 64;
        h[8..24].copy_from_slice(p.src);
        h[24..40].copy_from_slice(p.dst);
        h
    };
    (nh, th)
}

/// Runs from base chain `base` (`nft_do_chain`), returning the final verdict.
fn run_chain(e: &mut Eval<'_>, t: &Table, base: &Chain) -> i32 {
    let mut stack: Vec<(&Chain, usize)> = Vec::new();
    let (mut chain, mut next) = (base, 0usize);
    // Guards against accidental loops (Table::check_verdict already rejects jumps that loop when
    // a rule is added, as Linux does)
    let mut budget = 100_000;
    loop {
        if next >= chain.rules.len() {
            match stack.pop() {
                Some((c, i)) => {
                    chain = c;
                    next = i;
                    continue;
                }
                None => return base.base.as_ref().map_or(NF_ACCEPT, |b| b.policy as i32),
            }
        }
        budget -= 1;
        if budget == 0 {
            return NF_ACCEPT;
        }
        let rule = &chain.rules[next];
        next += 1;
        e.verdict = NFT_CONTINUE;
        e.chain = None;
        e.rates = Some(rule.rates.clone());
        for (at, (name, data)) in exprs(&rule.exprs).into_iter().enumerate() {
            e.at = at;
            if let Some(m) = rule.hashlimits.iter().find(|m| m.at == at) {
                let len = (e.nh.len() + e.th.len()) as u64;
                match m.table.borrow_mut().matches(e.p, len, Instant::now()) {
                    Some(under) if under != m.invert => {}
                    Some(_) => e.verdict = NFT_BREAK,
                    None => return NF_DROP,
                }
            } else if let Some((_, m)) = rule.recent.iter().find(|(i, _)| *i == at) {
                if !e.recent[&m.name]
                    .borrow_mut()
                    .matches(m, e.p, Instant::now())
                {
                    e.verdict = NFT_BREAK;
                }
            } else {
                e.expr(t, &name, &data);
            }
            if e.verdict != NFT_CONTINUE {
                break;
            }
        }
        match e.verdict {
            NFT_CONTINUE | NFT_BREAK => {}
            NFT_JUMP | NFT_GOTO => {
                let Some(target) = e
                    .chain
                    .as_ref()
                    .and_then(|n| t.chains.iter().find(|c| &c.name == n))
                else {
                    return NF_DROP;
                };
                if e.verdict == NFT_JUMP {
                    if stack.len() >= JUMP_STACK {
                        return NF_DROP;
                    }
                    stack.push((chain, next));
                }
                chain = target;
                next = 0;
            }
            NFT_RETURN => match stack.pop() {
                Some((c, i)) => {
                    chain = c;
                    next = i;
                }
                None => return base.base.as_ref().map_or(NF_ACCEPT, |b| b.policy as i32),
            },
            v => return v,
        }
    }
}

// ---- Expressions ----

/// The state of a rule while it runs (`struct nft_regs` and the packet).
struct Eval<'a> {
    recent: &'a RecentLists,
    p: &'a Packet<'a>,
    /// Network- and transport-layer headers (synthesized from the [`Packet`]: TCP is a SYN).
    nh: Vec<u8>,
    th: Vec<u8>,
    /// Registers (20 of 32 bits; the first 4 are for the verdict).
    regs: [u8; 80],
    verdict: i32,
    chain: Option<Vec<u8>>,
    mark: u32,
    dnat: Option<(Vec<u8>, Option<u16>)>,
    /// The reject error code (the verdict is NF_DROP at the same time).
    reject: Option<i32>,
    /// The running rule's rate state and the position of the running expression in it.
    rates: Option<Rates>,
    at: usize,
}

impl Eval<'_> {
    /// One expression; unknown ones and those that cannot be evaluated here count as the rule not
    /// matching (NFT_BREAK).
    fn expr(&mut self, table: &Table, name: &[u8], data: &[u8]) {
        let a = crate::route::attrs(data);
        let u = |t: u16| get_be32(&a, t).unwrap_or(0);
        let ok = match name {
            b"dynset" => self.dynset(table, &a),
            b"counter" | b"log" | b"notrack" | b"objref" | b"last" | b"masq" | b"connlimit"
            | b"dup" => true,
            b"limit" => self.limit(&a),
            b"quota" => self.quota(&a),
            b"reject" => {
                self.reject = Some(reject_errno(
                    u(1),
                    get(&a, 2).and_then(|c| c.first().copied()).unwrap_or(0),
                    self.p.dst.len() == 16,
                ));
                self.verdict = NF_DROP;
                true
            }
            b"queue" => {
                self.verdict = NF_DROP;
                true
            }
            b"immediate" => self.immediate(&a),
            b"payload" => self.payload(&a),
            b"cmp" => self.cmp(&a),
            b"bitwise" => self.bitwise(&a),
            b"range" => self.range(&a),
            b"meta" => self.meta(u(1), u(2), get(&a, 3).map(|_| u(3))),
            b"ct" => match (get(&a, 4), u(2)) {
                (Some(_), _) => true,
                // State: NEW, or ESTABLISHED for UDP sent back to a peer it received from
                // (Packet::ct_state); direction ORIGINAL; status and mark 0
                (None, 0) => self.store_u32(u(1), self.p.ct_state),
                (None, 1) => self.store(u(1), &[0]),
                (None, 2 | 3) => self.store_u32(u(1), 0),
                _ => false,
            },
            b"fib" => self.fib(u(1), u(2), u(3)),
            b"lookup" => self.lookup(table, &a),
            b"nat" => self.nat(&a),
            b"redir" => self.redir(get(&a, 1).map(|_| u(1))),
            b"target" => self.target(&a),
            b"match" => self.xt_match(&a),
            _ => false,
        };
        if !ok && self.verdict == NFT_CONTINUE {
            self.verdict = NFT_BREAK;
        }
    }

    fn immediate(&mut self, a: &[(u16, &[u8])]) -> bool {
        let Some(d) = get(a, IMMEDIATE_DATA) else {
            return false;
        };
        let d = crate::route::attrs(d);
        match get_be32(a, IMMEDIATE_DREG) {
            Some(0) => {
                let Some(v) = get(&d, DATA_VERDICT) else {
                    return false;
                };
                let v = crate::route::attrs(v);
                self.verdict = get_be32(&v, VERDICT_CODE).unwrap_or(0) as i32;
                self.chain = get_str(&v, VERDICT_CHAIN).map(<[u8]>::to_vec);
                true
            }
            Some(r) => get(&d, DATA_VALUE).is_some_and(|v| self.store(r, v)),
            None => false,
        }
    }

    fn payload(&mut self, a: &[(u16, &[u8])]) -> bool {
        // Packet mangling (NFTA_PAYLOAD_SREG) is not done
        if get(a, 5).is_some() {
            return false;
        }
        let (Some(dreg), Some(base), Some(off), Some(len)) = (
            get_be32(a, 1),
            get_be32(a, 2),
            get_be32(a, 3),
            get_be32(a, 4),
        ) else {
            return false;
        };
        let hdr = match base {
            1 => &self.nh,
            2 => &self.th,
            _ => return false,
        };
        let (off, len) = (off as usize, len as usize);
        let Some(bytes) = hdr.get(off..off + len).map(<[u8]>::to_vec) else {
            return false;
        };
        self.store(dreg, &bytes)
    }

    fn cmp(&mut self, a: &[(u16, &[u8])]) -> bool {
        let (Some(sreg), Some(op), Some(d)) = (get_be32(a, 1), get_be32(a, 2), get(a, 3)) else {
            return false;
        };
        let Some(v) = data_value(d) else {
            return false;
        };
        let Some(x) = self.load(sreg, v.len()) else {
            return false;
        };
        let o = x.cmp(&v[..]);
        use std::cmp::Ordering::*;
        match op {
            0 => o == Equal,
            1 => o != Equal,
            2 => o == Less,
            3 => o != Greater,
            4 => o == Greater,
            5 => o != Less,
            _ => false,
        }
    }

    fn bitwise(&mut self, a: &[(u16, &[u8])]) -> bool {
        let (Some(sreg), Some(dreg), Some(len)) = (get_be32(a, 1), get_be32(a, 2), get_be32(a, 3))
        else {
            return false;
        };
        let len = len as usize;
        let Some(src) = self.load(sreg, len).map(<[u8]>::to_vec) else {
            return false;
        };
        let out = match get_be32(a, 6).unwrap_or(0) {
            // NFT_BITWISE_BOOL: (src & mask) ^ xor
            0 => {
                let (Some(m), Some(x)) = (
                    get(a, 4).and_then(data_value),
                    get(a, 5).and_then(data_value),
                ) else {
                    return false;
                };
                if m.len() < len || x.len() < len {
                    return false;
                }
                (0..len)
                    .map(|i| (src[i] & m[i]) ^ x[i])
                    .collect::<Vec<u8>>()
            }
            // Left and right shifts: on 32-bit words in host byte order
            op @ (1 | 2) => {
                let Some(s) = get(a, 7).and_then(data_value).and_then(|d| {
                    d.get(..4)
                        .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
                }) else {
                    return false;
                };
                if s >= 32 || !len.is_multiple_of(4) {
                    return false;
                }
                let w: Vec<u32> = src
                    .chunks(4)
                    .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
                    .collect();
                let mut o = vec![0u32; w.len()];
                let mut carry = 0u32;
                if op == 1 {
                    for i in (0..w.len()).rev() {
                        o[i] = (w[i] << s) | carry;
                        carry = if s == 0 { 0 } else { w[i] >> (32 - s) };
                    }
                } else {
                    for i in 0..w.len() {
                        o[i] = carry | (w[i] >> s);
                        carry = if s == 0 { 0 } else { w[i] << (32 - s) };
                    }
                }
                o.iter().flat_map(|x| x.to_ne_bytes()).collect()
            }
            _ => return false,
        };
        self.store(dreg, &out)
    }

    fn range(&mut self, a: &[(u16, &[u8])]) -> bool {
        let (Some(sreg), Some(from), Some(to)) = (
            get_be32(a, 1),
            get(a, 3).and_then(data_value),
            get(a, 4).and_then(data_value),
        ) else {
            return false;
        };
        let Some(x) = self.load(sreg, from.len()) else {
            return false;
        };
        let inside = x >= &from[..] && x <= &to[..];
        inside == (get_be32(a, 2).unwrap_or(0) == 0)
    }

    fn meta(&mut self, dreg: u32, key: u32, sreg: Option<u32>) -> bool {
        if let Some(s) = sreg {
            // meta set: only mark affects later matching
            if key == 3
                && let Some(v) = self.load(s, 4)
            {
                self.mark = u32::from_ne_bytes(v.try_into().unwrap());
            }
            return true;
        }
        let v6 = self.p.dst.len() == 16;
        match key {
            0 => self.store_u32(dreg, (self.nh.len() + self.th.len()) as u32),
            1 => self.store(dreg, if v6 { &[0x86, 0xdd] } else { &[0x08, 0x00] }),
            3 => self.store_u32(dreg, self.mark),
            // No input interface on OUTPUT, and no output interface on PREROUTING and INPUT:
            // index 0 and an empty name (nft_meta_store_ifname)
            4 => self.store_u32(dreg, self.p.iif.as_ref().map_or(0, |i| i.index)),
            6 => {
                let mut n = self
                    .p
                    .iif
                    .as_ref()
                    .map(|i| i.name.clone())
                    .unwrap_or_default();
                n.resize(16, 0);
                self.store(dreg, &n)
            }
            // No output interface yet on PREROUTING and INPUT
            5 | 7 => {
                let (index, mut n) = if matches!(self.p.hook, HOOK_PRE_ROUTING | 1) {
                    (0, Vec::new())
                } else {
                    (self.p.oif)()
                };
                if key == 5 {
                    return self.store_u32(dreg, index);
                }
                n.resize(16, 0);
                self.store(dreg, &n)
            }
            // Packets on PREROUTING have no socket (unavailable means no match)
            10 if self.p.hook == HOOK_LOCAL_OUT => self.store_u32(dreg, self.p.uid),
            11 if self.p.hook == HOOK_LOCAL_OUT => self.store_u32(dreg, self.p.gid),
            15 => self.store(dreg, &[if v6 { 10 } else { 2 }]),
            16 => self.store(dreg, &[self.p.proto]),
            // PACKET_HOST
            19 => self.store(dreg, &[0]),
            _ => false,
        }
    }

    fn fib(&mut self, dreg: u32, result: u32, flags: u32) -> bool {
        // Only the address type: NFT_FIB_RESULT_ADDRTYPE, by source address (NFTA_FIB_F_SADDR)
        // or destination address
        if result != 3 {
            return false;
        }
        let a = if flags & 1 != 0 {
            self.p.src
        } else {
            self.p.dst
        };
        let t = (self.p.addr_type)(a);
        self.store_u32(dreg, t)
    }

    /// A meter clones its stateful expressions once per key. All rules naming the same set
    /// see the same buckets. UPDATE also refreshes the element's timeout.
    fn dynset(&mut self, table: &Table, a: &[(u16, &[u8])]) -> bool {
        let Some(set) = get_str(a, 1).and_then(|name| table.sets.iter().find(|s| s.name == name))
        else {
            return false;
        };
        let Some(key) = get_be32(a, 4).and_then(|reg| self.load(reg, set.key_len as usize)) else {
            return false;
        };
        let key = key.to_vec();
        let op = get_be32(a, 3).unwrap_or(0);
        let inverted = get_be32(a, 9).unwrap_or(0) & 1 != 0;
        let mut dynamic = set.dynamic.borrow_mut();
        if op == 2 {
            if dynamic.remove(&key).is_none() {
                let now = Instant::now();
                let mut initial = set.elems.borrow_mut();
                let len = initial.len();
                initial.retain(|e| e.live(now) && elem_key(&e.wire).as_ref() != Some(&key));
                if initial.len() != len {
                    set.sync_interval_ends(&mut initial);
                }
            }
            return true;
        }
        if op > 1 {
            return false;
        }
        let now = Instant::now();
        let timeout = get_be64(a, 6)
            .filter(|&t| t != 0)
            .or_else(|| Some(u64::from_be_bytes(set.other(SET_TIMEOUT)?.try_into().ok()?)))
            .unwrap_or(0);
        let deadline = || {
            if timeout == 0 {
                None
            } else {
                now.checked_add(Duration::from_millis(timeout))
            }
        };
        if !dynamic.get(&key).is_some_and(|e| e.elem.live(now)) {
            dynamic.remove(&key);
            let mut initial = set.elems.borrow_mut();
            initial.retain(|e| e.live(now));
            let existing = initial
                .iter()
                .position(|e| elem_key(&e.wire).as_ref() == Some(&key));
            let max = set
                .other(SET_DESC)
                .and_then(|d| get_be32(&crate::route::attrs(d), 1))
                .filter(|&n| n > 0)
                .unwrap_or(65535) as usize;
            if existing.is_none() && dynamic.len() + initial.len() >= max {
                dynamic.retain(|_, e| e.elem.live(now));
                if dynamic.len() + initial.len() >= max {
                    return inverted;
                }
            }
            let mut elem = if let Some(i) = existing {
                let elem = initial.remove(i);
                set.sync_interval_ends(&mut initial);
                elem
            } else {
                let mut wire = Vec::new();
                let mut data = Vec::new();
                attr(&mut data, DATA_VALUE, &key);
                attr(&mut wire, SET_ELEM_KEY, &data);
                if let Some(reg) = get_be32(a, 5) {
                    let Some(len) = set
                        .other(SET_DATA_LEN)
                        .and_then(|b| b.try_into().ok())
                        .map(u32::from_be_bytes)
                    else {
                        return false;
                    };
                    let Some(val) = self.load(reg, len as usize) else {
                        return false;
                    };
                    data.clear();
                    attr(&mut data, DATA_VALUE, val);
                    attr(&mut wire, SET_ELEM_DATA, &data);
                }
                SetElement {
                    wire,
                    expires: deadline(),
                }
            };
            let attrs = crate::route::attrs(&elem.wire);
            let (single, list) = if existing.is_some() {
                (
                    get(&attrs, SET_ELEM_EXPR),
                    get(&attrs, SET_ELEM_EXPRESSIONS),
                )
            } else {
                (get(a, 7), get(a, 10))
            };
            let (single, list) = if single.is_none() && list.is_none() {
                (set.other(SET_EXPR), set.other(SET_EXPRESSIONS))
            } else {
                (single, list)
            };
            let expressions = match single {
                Some(expr) => vec![decode_expr(expr)],
                None => exprs(list.unwrap_or_default()),
            };
            if existing.is_none() {
                let mut extra = Vec::new();
                if let Some(expr) = single {
                    attr(&mut extra, SET_ELEM_EXPR, expr);
                }
                if let Some(exprs) = list {
                    attr(&mut extra, SET_ELEM_EXPRESSIONS, exprs);
                }
                elem.wire.extend_from_slice(&extra);
                if timeout != 0 {
                    attr(&mut elem.wire, SET_ELEM_TIMEOUT, &be64(timeout));
                }
            }
            dynamic.insert(
                key.clone(),
                DynamicElement {
                    elem,
                    exprs: expressions,
                    rates: Rc::default(),
                },
            );
        }
        let entry = dynamic.get_mut(&key).unwrap();
        let old_rates = self.rates.replace(entry.rates.clone());
        let old_at = self.at;
        let matched = entry.exprs.iter().enumerate().all(|(at, (name, data))| {
            self.at = at;
            match name.as_slice() {
                b"limit" => self.limit(&crate::route::attrs(data)),
                b"quota" => self.quota(&crate::route::attrs(data)),
                b"counter" => true,
                _ => false,
            }
        });
        self.rates = old_rates;
        self.at = old_at;
        if op == 1 && entry.elem.expires.is_some() && timeout != 0 {
            entry.elem.expires = deadline();
        }
        matched && !inverted
    }

    fn lookup(&mut self, table: &Table, a: &[(u16, &[u8])]) -> bool {
        let (Some(name), Some(sreg)) = (get_str(a, LOOKUP_SET), get_be32(a, 2)) else {
            return false;
        };
        let Some(set) = table.sets.iter().find(|s| s.name == name) else {
            return false;
        };
        let Some(key) = self.load(sreg, set.key_len as usize).map(<[u8]>::to_vec) else {
            return false;
        };
        let found = set_find(set, &key);
        let inv = get_be32(a, 5).unwrap_or(0) & 1 != 0;
        if found.is_some() == inv {
            return false;
        }
        // A map: write the value into the destination register (0 is the verdict)
        match (get_be32(a, 3), found) {
            (Some(dreg), Some(e)) => {
                let Some(d) = get(&crate::route::attrs(&e), 2).map(<[u8]>::to_vec) else {
                    return false;
                };
                let d = crate::route::attrs(&d);
                if dreg == 0 {
                    let Some(v) = get(&d, DATA_VERDICT) else {
                        return false;
                    };
                    let v = crate::route::attrs(v);
                    self.verdict = get_be32(&v, VERDICT_CODE).unwrap_or(0) as i32;
                    self.chain = get_str(&v, VERDICT_CHAIN).map(<[u8]>::to_vec);
                    true
                } else {
                    get(&d, DATA_VALUE).is_some_and(|v| self.store(dreg, v))
                }
            }
            _ => true,
        }
    }

    /// nftables' own nat (`dnat to`): the address and port are in registers.
    fn nat(&mut self, a: &[(u16, &[u8])]) -> bool {
        // NFT_NAT_DNAT; there is no SNAT on OUTPUT
        if get_be32(a, 1) != Some(1) {
            return true;
        }
        let alen = if get_be32(a, 2) == Some(10) { 16 } else { 4 };
        if alen != self.p.dst.len() {
            return false;
        }
        let addr = match get_be32(a, 3) {
            Some(r) => match self.load(r, alen) {
                Some(x) => Some(x.to_vec()),
                None => return false,
            },
            None => None,
        };
        let port = match get_be32(a, 5) {
            Some(r) => match self.load(r, 2) {
                Some(x) => Some(u16::from_be_bytes([x[0], x[1]])),
                None => return false,
            },
            None => None,
        };
        self.set_dnat(addr, port)
    }

    /// `redirect`: rewrites to the loopback address on OUTPUT (LOCAL_OUT in
    /// nf_nat_redirect_ipv4).
    fn redir(&mut self, preg: Option<u32>) -> bool {
        let port = match preg {
            Some(r) => match self.load(r, 2) {
                Some(x) => Some(u16::from_be_bytes([x[0], x[1]])),
                None => return false,
            },
            None => None,
        };
        let to = self.redirect_addr();
        self.set_dnat(Some(to), port)
    }

    /// xt targets (iptables-nft's `-j DNAT`, `-j REDIRECT`). Other targets do not change the
    /// destination address and count as continue.
    fn target(&mut self, a: &[(u16, &[u8])]) -> bool {
        let (Some(name), Some(info)) = (get_str(a, 1), get(a, 3)) else {
            return false;
        };
        let rev = get_be32(a, 2).unwrap_or(0);
        let v4 = self.p.dst.len() == 4;
        let ne32 = |b: &[u8], at: usize| {
            b.get(at..at + 4)
                .map(|x| u32::from_ne_bytes(x.try_into().unwrap()))
        };
        let be16 =
            |b: &[u8], at: usize| b.get(at..at + 2).map(|x| u16::from_be_bytes([x[0], x[1]]));
        // (flags, address, port): rev 0 is nf_nat_ipv4_multi_range_compat, revs 1 and 2 are
        // nf_nat_range and nf_nat_range2
        let range = |rev: u32| -> Option<(u32, Vec<u8>, u16)> {
            if rev == 0 && v4 {
                Some((ne32(info, 4)?, info.get(8..12)?.to_vec(), be16(info, 16)?))
            } else if rev == 0 {
                None
            } else {
                let alen = if v4 { 4 } else { 16 };
                Some((
                    ne32(info, 0)?,
                    info.get(4..4 + alen)?.to_vec(),
                    be16(info, 36)?,
                ))
            }
        };
        match name {
            b"DNAT" => {
                let Some((flags, addr, port)) = range(rev) else {
                    return false;
                };
                // NF_NAT_RANGE_MAP_IPS, NF_NAT_RANGE_PROTO_SPECIFIED
                let addr = (flags & 1 != 0).then_some(addr);
                let port = (flags & 2 != 0).then_some(port);
                self.set_dnat(addr, port)
            }
            b"REDIRECT" => {
                // IPv4 uses the rev 0 compat structure, IPv6 nf_nat_range
                let Some((flags, _, port)) = range(if v4 { 0 } else { 1 }) else {
                    return false;
                };
                let port = (flags & 2 != 0).then_some(port);
                let to = self.redirect_addr();
                self.set_dnat(Some(to), port)
            }
            b"MARK" if rev >= 1 => {
                // xt_mark_tginfo2: mark = (mark & ~mask) ^ value
                let (Some(v), Some(m)) = (ne32(info, 0), ne32(info, 4)) else {
                    return false;
                };
                self.mark = (self.mark & !m) ^ v;
                true
            }
            b"ACCEPT" => {
                self.verdict = NF_ACCEPT;
                true
            }
            b"DROP" => {
                self.verdict = NF_DROP;
                true
            }
            b"REJECT" => {
                // ipt_reject_info: with (ipt_reject_with); IPv6's ip6t_reject_with differs, so it
                // is treated as port unreachable
                let with = ne32(info, 0).unwrap_or(3);
                let e = if v4 {
                    match with {
                        0 | 5 => Errno::ENETUNREACH.0,
                        1 | 6 | 8 => Errno::EHOSTUNREACH.0,
                        2 => Errno::ENOPROTOOPT.0,
                        _ => Errno::ECONNREFUSED.0,
                    }
                } else {
                    Errno::ECONNREFUSED.0
                };
                self.reject = Some(e);
                self.verdict = NF_DROP;
                true
            }
            _ => true,
        }
    }

    /// xt matches: comment, mark, owner, conntrack, state, addrtype, tcp, udp; others count as not
    /// matching.
    /// `limit` (`nft_limit_init`, `nft_limit_eval`): `rate` packets (or bytes) per `unit` seconds,
    /// with room for `burst` more (5 packets when 0); within the rate it matches and beyond it
    /// not, or the reverse with `NFT_LIMIT_F_INV` (`limit rate over`).
    fn limit(&mut self, a: &[(u16, &[u8])]) -> bool {
        let (Some(rate), Some(unit)) = (get_be64(a, 1), get_be64(a, 2)) else {
            return false;
        };
        let burst = u64::from(get_be32(a, 3).unwrap_or(0));
        let bytes = get_be32(a, 4) == Some(1);
        let invert = get_be32(a, 5).unwrap_or(0) & 1 != 0;
        let Some(nsecs) = unit.checked_mul(1_000_000_000).filter(|_| rate != 0) else {
            return false;
        };
        let (cost, max) = if bytes {
            let len = (self.nh.len() + self.th.len()) as u64;
            (
                nsecs.saturating_mul(len) / rate,
                nsecs.saturating_mul(rate.saturating_add(burst)) / rate,
            )
        } else {
            let burst = if burst == 0 { 5 } else { burst };
            (nsecs / rate, (nsecs / rate).saturating_mul(burst))
        };
        self.take_tokens(cost, max) != invert
    }

    /// Takes `cost` nanoseconds of credit from the running expression's bucket, which fills at one
    /// per nanosecond up to `max` and starts full: whether there was enough.
    fn take_tokens(&mut self, cost: u64, max: u64) -> bool {
        let Some(rates) = &self.rates else {
            return true;
        };
        let now = Instant::now();
        let mut rates = rates.borrow_mut();
        let rate = rates.entry(self.at).or_insert(Rate::Bucket {
            tokens: max,
            last: now,
        });
        let Rate::Bucket { tokens, last } = rate else {
            return true;
        };
        let t = tokens
            .saturating_add(now.duration_since(*last).as_nanos() as u64)
            .min(max);
        *last = now;
        *tokens = t.checked_sub(cost).unwrap_or(t);
        t >= cost
    }

    /// `quota` (`nft_quota_do_eval`): the packet's bytes are counted (from `NFTA_QUOTA_CONSUMED`);
    /// it matches until the count reaches the quota, or only from then on with `NFT_QUOTA_F_INV`
    /// (`quota over`).
    fn quota(&mut self, a: &[(u16, &[u8])]) -> bool {
        let Some(quota) = get_be64(a, 1) else {
            return false;
        };
        let invert = get_be32(a, 2).unwrap_or(0) & 1 != 0;
        let len = (self.nh.len() + self.th.len()) as u64;
        let Some(rates) = &self.rates else {
            return !invert;
        };
        let mut rates = rates.borrow_mut();
        let rate = rates
            .entry(self.at)
            .or_insert(Rate::Used(get_be64(a, 3).unwrap_or(0)));
        let Rate::Used(used) = rate else {
            return !invert;
        };
        *used = used.saturating_add(len);
        (*used >= quota) == invert
    }

    fn xt_match(&mut self, a: &[(u16, &[u8])]) -> bool {
        let (Some(name), Some(info)) = (get_str(a, 1), get(a, 3)) else {
            return false;
        };
        let rev = get_be32(a, 2).unwrap_or(0);
        let ne16 = |at: usize| {
            info.get(at..at + 2)
                .map(|x| u16::from_ne_bytes([x[0], x[1]]))
        };
        let ne32 = |at: usize| {
            info.get(at..at + 4)
                .map(|x| u32::from_ne_bytes(x.try_into().unwrap()))
        };
        match name {
            b"comment" => true,
            // xt_rateinfo (limit_mt): avg, the average time between packets in 1/10000 s, and
            // burst; a bucket of avg × burst, each packet taking avg
            b"limit" => {
                let (Some(avg), Some(burst)) = (ne32(0), ne32(4)) else {
                    return false;
                };
                let cost = u64::from(avg) * 100_000;
                self.take_tokens(cost, cost.saturating_mul(u64::from(burst)))
            }
            // xt_mark_mtinfo1: mark, mask and invert; revision 0's xt_mark_info is two unsigned
            // longs
            b"mark" => {
                let ne64 = |at: usize| {
                    info.get(at..at + 8)
                        .map(|x| u64::from_ne_bytes(x.try_into().unwrap()) as u32)
                };
                let (want, mask, inv) = if rev == 0 {
                    (ne64(0), ne64(8), info.get(16))
                } else {
                    (ne32(0), ne32(4), info.get(8))
                };
                let (Some(want), Some(mask), Some(&inv)) = (want, mask, inv) else {
                    return false;
                };
                ((self.mark & mask) == want) != (inv != 0)
            }
            // xt_owner_match_info (owner_mt in xt_owner.c): uid and gid ranges, and the
            // XT_OWNER_UID, GID and SOCKET bits of match and invert. Only locally sent packets
            // (OUTPUT) have a socket; without a socket it matches only when nothing is required.
            // Supplementary groups (XT_OWNER_SUPPL_GROUPS) are not checked
            b"owner" => {
                let (Some(umin), Some(umax), Some(gmin), Some(gmax)) =
                    (ne32(0), ne32(4), ne32(8), ne32(12))
                else {
                    return false;
                };
                let (Some(&want), Some(&inv)) = (info.get(16), info.get(17)) else {
                    return false;
                };
                const UID: u8 = 1;
                const GID: u8 = 2;
                const SOCKET: u8 = 4;
                if self.p.hook != HOOK_LOCAL_OUT {
                    return want ^ inv == 0;
                }
                if want & inv & SOCKET != 0 {
                    return false;
                }
                let uid_ok = (umin..=umax).contains(&self.p.uid) != (inv & UID != 0);
                let gid_ok = (gmin..=gmax).contains(&self.p.gid) != (inv & GID != 0);
                (want & UID == 0 || uid_ok) && (want & GID == 0 || gid_ok)
            }
            // Connection tracking state: in xt_conntrack_mtinfo1..3, match_flags and invert_flags
            // are at 146 and 148, and state_mask at 150 (one byte in revision 1).
            // State and original destination can be combined, each with its own inversion.
            b"conntrack" => {
                let (Some(flags), Some(inv)) = (ne16(146), ne16(148)) else {
                    return false;
                };
                const ORIGDST: u16 = 1 << 3;
                if flags & !(1 | ORIGDST | 0x2000) != 0 {
                    return false;
                }
                if flags & ORIGDST != 0 {
                    let len = self.p.original_dst.len();
                    let (Some(addr), Some(mask)) = (info.get(32..32 + len), info.get(48..48 + len))
                    else {
                        return false;
                    };
                    let matches = self
                        .p
                        .original_dst
                        .iter()
                        .zip(addr)
                        .zip(mask)
                        .all(|((&ip, &addr), &mask)| (ip ^ addr) & mask == 0);
                    if matches == (inv & ORIGDST != 0) {
                        return false;
                    }
                }
                let mask = if rev == 1 {
                    info.get(150).map(|&b| u16::from(b))
                } else {
                    ne16(150)
                };
                let Some(mask) = mask else {
                    return false;
                };
                flags & 1 == 0 || ((u32::from(mask) & self.p.ct_state != 0) != (inv & 1 != 0))
            }
            // xt_state_info: statemask
            b"state" => ne32(0).is_some_and(|m| m & self.p.ct_state != 0),
            b"addrtype" => {
                let (Some(src), Some(dst)) = (ne16(0), ne16(2)) else {
                    return false;
                };
                // rev 0: two u32s, invert_source and invert_dest; rev 1: bits 1 and 2 of flags
                let (inv_s, inv_d) = if rev == 0 {
                    (ne32(4).unwrap_or(0) != 0, ne32(8).unwrap_or(0) != 0)
                } else {
                    let f = ne32(4).unwrap_or(0);
                    (f & 1 != 0, f & 2 != 0)
                };
                let ok = |mask: u16, addr: &[u8], inv: bool| {
                    mask == 0 || ((mask & (1 << (self.p.addr_type)(addr))) != 0) != inv
                };
                ok(src, self.p.src, inv_s) && ok(dst, self.p.dst, inv_d)
            }
            b"tcp" | b"udp" => {
                let want = if name == b"tcp" {
                    IPPROTO_TCP
                } else {
                    IPPROTO_UDP
                };
                let (Some(s0), Some(s1), Some(d0), Some(d1)) = (ne16(0), ne16(2), ne16(4), ne16(6))
                else {
                    return false;
                };
                let inv = info
                    .get(if want == IPPROTO_TCP { 11 } else { 8 })
                    .copied()
                    .unwrap_or(0);
                let sp = (s0..=s1).contains(&self.p.sport) != (inv & 1 != 0);
                let dp = (d0..=d1).contains(&self.p.dport) != (inv & 2 != 0);
                let flags = want != IPPROTO_TCP || {
                    let (mask, cmp) = (
                        info.get(9).copied().unwrap_or(0),
                        info.get(10).copied().unwrap_or(0),
                    );
                    ((0x02 & mask) == cmp) != (inv & 4 != 0)
                };
                self.p.proto == want && sp && dp && flags
            }
            _ => false,
        }
    }

    /// The address redirect rewrites to: the loopback address on OUTPUT, the input interface's
    /// address on PREROUTING (`nf_nat_redirect_ipv4`; unchanged when there is no address).
    fn redirect_addr(&self) -> Vec<u8> {
        match &self.p.iif {
            Some(i) if i.addr.len() == self.p.dst.len() => i.addr.clone(),
            Some(_) => self.p.dst.to_vec(),
            None if self.p.dst.len() == 4 => vec![127, 0, 0, 1],
            None => std::net::Ipv6Addr::LOCALHOST.octets().to_vec(),
        }
    }

    fn set_dnat(&mut self, addr: Option<Vec<u8>>, port: Option<u16>) -> bool {
        let addr = addr.unwrap_or_else(|| self.p.dst.to_vec());
        self.dnat = Some((addr, port));
        self.verdict = NF_ACCEPT;
        true
    }

    fn load(&self, r: u32, len: usize) -> Option<&[u8]> {
        Some(&self.regs[reg(r, len)?])
    }

    fn store_u32(&mut self, r: u32, v: u32) -> bool {
        self.store(r, &v.to_ne_bytes())
    }

    /// Writes a register, zero-padding the part short of 4 bytes (as `nft_reg_store*` and payload
    /// writes do).
    fn store(&mut self, r: u32, data: &[u8]) -> bool {
        let Some(at) = reg(r, data.len().next_multiple_of(4)) else {
            return false;
        };
        self.regs[at.clone()].fill(0);
        self.regs[at.start..at.start + data.len()].copy_from_slice(data);
        true
    }
}

/// The error code the initiator gets from a reject expression (`NFTA_REJECT_TYPE`,
/// `NFTA_REJECT_ICMP_CODE`; `icmp_err_convert`, `icmpv6_err_convert`): TCP RST is ECONNREFUSED;
/// the ICMPX codes no route, port unreachable, host unreachable and administratively prohibited;
/// ICMP and ICMPv6 by their own codes.
fn reject_errno(ty: u32, code: u8, v6: bool) -> i32 {
    let e = match (ty, code, v6) {
        (1, _, _) => Errno::ECONNREFUSED,
        (2, 0, _) => Errno::ENETUNREACH,
        (2, 1, _) => Errno::ECONNREFUSED,
        (2, 2 | 3, _) => Errno::EHOSTUNREACH,
        (0, 0 | 6 | 9 | 11, false) => Errno::ENETUNREACH,
        (0, 2, false) => Errno::ENOPROTOOPT,
        (0, 3, false) => Errno::ECONNREFUSED,
        (0, _, false) => Errno::EHOSTUNREACH,
        (0, 0, true) => Errno::ENETUNREACH,
        (0, 1, true) => Errno::EACCES,
        (0, 4, true) => Errno::ECONNREFUSED,
        (0, _, true) => Errno::EHOSTUNREACH,
        _ => Errno::ECONNREFUSED,
    };
    e.0
}

/// The element of the set with key `key`: interval sets are searched by interval (those with
/// KEY_END are [start, end]; those without are sorted endpoints, and the last one not greater
/// than the key must not be an interval end).
fn set_find(set: &Set, key: &[u8]) -> Option<Vec<u8>> {
    let now = Instant::now();
    if let Some(e) = set.dynamic.borrow().get(key)
        && e.elem.live(now)
    {
        return Some(e.elem.wire.clone());
    }
    let elems = set.elems.borrow();
    let mut live = elems.iter().filter(|e| e.live(now)).map(|e| &e.wire);
    if set.flags & NFT_SET_INTERVAL == 0 {
        return live.find(|e| elem_key(e).as_deref() == Some(key)).cloned();
    }
    let mut best: Option<(Vec<u8>, &Vec<u8>)> = None;
    for e in live {
        let Some(k) = elem_key(e) else { continue };
        if let Some(end) = elem_key_end(e) {
            if &k[..] <= key && key <= &end[..] {
                return Some(e.clone());
            }
            continue;
        }
        if &k[..] > key {
            continue;
        }
        let better = match &best {
            None => true,
            Some((bk, be)) => {
                k > *bk || (k == *bk && elem_flags(be) & NFT_SET_ELEM_INTERVAL_END != 0)
            }
        };
        if better {
            best = Some((k, e));
        }
    }
    best.filter(|(_, e)| elem_flags(e) & NFT_SET_ELEM_INTERVAL_END == 0)
        .map(|(_, e)| e.clone())
}

/// Position of a register in [`Eval::regs`] (`nft_parse_register`): NFT_REG_1..4 are 16 bytes,
/// and NFT_REG32_00..15 are 4 bytes, overlapping the former.
fn reg(r: u32, len: usize) -> Option<std::ops::Range<usize>> {
    let at = match r {
        1..=4 => r as usize * 16,
        8..=23 => (r as usize - 4) * 4,
        _ => return None,
    };
    (at + len <= 80).then_some(at..at + len)
}

// ---- Encoding ----

fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

fn be64(v: u64) -> [u8; 8] {
    v.to_be_bytes()
}

fn get<'a>(attrs: &[(u16, &'a [u8])], ty: u16) -> Option<&'a [u8]> {
    attrs.iter().find(|(t, _)| *t == ty).map(|(_, d)| *d)
}

fn get_be32(attrs: &[(u16, &[u8])], ty: u16) -> Option<u32> {
    get(attrs, ty)
        .and_then(|d| d.get(..4))
        .map(|d| u32::from_be_bytes(d.try_into().unwrap()))
}

fn get_be64(attrs: &[(u16, &[u8])], ty: u16) -> Option<u64> {
    get(attrs, ty)
        .and_then(|d| d.get(..8))
        .map(|d| u64::from_be_bytes(d.try_into().unwrap()))
}

/// A string attribute (without the terminating NUL).
fn get_str<'a>(attrs: &[(u16, &'a [u8])], ty: u16) -> Option<&'a [u8]> {
    get(attrs, ty).map(|d| d.split(|&c| c == 0).next().unwrap_or_default())
}

fn cstr(s: &[u8]) -> Vec<u8> {
    let mut v = s.to_vec();
    v.push(0);
    v
}

/// One nfnetlink message: nfgenmsg (address family, version, `res_id`) plus attributes.
fn nfmsg(ty: u16, flags: u16, seq: u32, pid: u32, family: u8, res: u16, attrs: &[u8]) -> Vec<u8> {
    let mut p = vec![family, 0];
    p.extend_from_slice(&res.to_be_bytes());
    p.extend_from_slice(attrs);
    message(ty, flags, seq, pid, &p)
}

fn nft_type(msg: u8) -> u16 {
    (NFNL_SUBSYS_NFTABLES << 8) | u16::from(msg)
}

fn done(seq: u32, pid: u32) -> Vec<u8> {
    message(NLMSG_DONE, NLM_F_MULTI, seq, pid, &0i32.to_le_bytes())
}

/// Removes `NLA_F_NESTED` from nested attributes (user space sets it; 6.1 kernels leave it out of
/// dumps).
fn unflag(b: &[u8]) -> Vec<u8> {
    unflag_except(b, None)
}

fn unflag_except(mut b: &[u8], skip: Option<u16>) -> Vec<u8> {
    const NLA_F_NESTED: u16 = 0x8000;
    let mut out = Vec::new();
    while b.len() >= 4 {
        let len = u16::from_le_bytes([b[0], b[1]]) as usize;
        if len < 4 || len > b.len() {
            break;
        }
        let ty = u16::from_le_bytes([b[2], b[3]]);
        let payload = &b[4..len];
        b = &b[len.next_multiple_of(4).min(b.len())..];
        if Some(ty & 0x3fff) == skip {
            continue;
        }
        if ty & NLA_F_NESTED != 0 {
            attr(&mut out, ty & 0x3fff, &unflag(payload));
        } else {
            attr(&mut out, ty & 0x3fff, payload);
        }
    }
    out
}

/// A rule's expressions: (name, arguments).
fn exprs(e: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    crate::route::attrs(e)
        .into_iter()
        .map(|(_, x)| decode_expr(x))
        .collect()
}

fn decode_expr(raw: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let a = crate::route::attrs(raw);
    (
        get_str(&a, EXPR_NAME).unwrap_or_default().to_vec(),
        get(&a, EXPR_DATA).unwrap_or_default().to_vec(),
    )
}

/// An element's key (the value in `NFTA_SET_ELEM_KEY`).
fn elem_key(e: &[u8]) -> Option<Vec<u8>> {
    let a = crate::route::attrs(e);
    data_value(get(&a, SET_ELEM_KEY)?)
}

fn elem_key_end(e: &[u8]) -> Option<Vec<u8>> {
    let a = crate::route::attrs(e);
    data_value(get(&a, SET_ELEM_KEY_END)?)
}

fn elem_flags(e: &[u8]) -> u32 {
    get_be32(&crate::route::attrs(e), SET_ELEM_FLAGS).unwrap_or(0)
}

/// The value in `NFTA_DATA_VALUE`.
fn data_value(d: &[u8]) -> Option<Vec<u8>> {
    get(&crate::route::attrs(d), DATA_VALUE).map(<[u8]>::to_vec)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cell::RefCell;

    const NLM_F_CREATE: u16 = 0x400;

    fn ns() -> NetNs {
        NetNs {
            id: 1,
            owner: crate::cred::UserNs::init(),
            host_net: Some([3, 4]),
            lo: Default::default(),
            devs: Default::default(),
            nft: RefCell::new(Nft::default()),
            listeners: Default::default(),
        }
    }

    pub(crate) fn peer() -> Peer<'static> {
        Peer {
            pid: 77,
            ext_ack: false,
            cap_ack: false,
            proc_pid: 42,
            comm: b"iptables",
        }
    }

    fn a(b: &mut Vec<u8>, ty: u16, d: &[u8]) {
        attr(b, ty, d);
    }

    fn value(v: &[u8]) -> Vec<u8> {
        let mut d = Vec::new();
        a(&mut d, DATA_VALUE, v);
        d
    }

    fn verdict(code: i32, chain: Option<&[u8]>) -> Vec<u8> {
        let mut v = Vec::new();
        a(&mut v, VERDICT_CODE, &be32(code as u32));
        if let Some(c) = chain {
            a(&mut v, VERDICT_CHAIN, &cstr(c));
        }
        let mut d = Vec::new();
        a(&mut d, DATA_VERDICT, &v);
        d
    }

    /// An expression (NFTA_LIST_ELEM): the arguments are (attribute, contents).
    fn expr(name: &str, args: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut d = Vec::new();
        for (t, v) in args {
            a(&mut d, *t, v);
        }
        let mut e = Vec::new();
        a(&mut e, EXPR_NAME, &cstr(name.as_bytes()));
        a(&mut e, EXPR_DATA, &d);
        let mut l = Vec::new();
        // User space sets NLA_F_NESTED
        a(&mut l, LIST_ELEM | 0x8000, &e);
        l
    }

    fn payload(base: u32, off: u32, len: u32) -> Vec<u8> {
        expr(
            "payload",
            &[
                (1, be32(1).to_vec()),
                (2, be32(base).to_vec()),
                (3, be32(off).to_vec()),
                (4, be32(len).to_vec()),
            ],
        )
    }

    fn cmp_eq(v: &[u8]) -> Vec<u8> {
        expr(
            "cmp",
            &[(1, be32(1).to_vec()), (2, be32(0).to_vec()), (3, value(v))],
        )
    }

    pub(crate) fn set_mark(m: u32) -> [Vec<u8>; 2] {
        [
            expr(
                "immediate",
                &[(1, be32(1).to_vec()), (2, value(&m.to_ne_bytes()))],
            ),
            expr("meta", &[(2, be32(3).to_vec()), (3, be32(1).to_vec())]),
        ]
    }

    pub(crate) fn match_mark(m: u32) -> [Vec<u8>; 2] {
        [
            expr("meta", &[(2, be32(3).to_vec()), (1, be32(1).to_vec())]),
            cmp_eq(&m.to_ne_bytes()),
        ]
    }

    pub(crate) fn daddr(ip: [u8; 4]) -> [Vec<u8>; 2] {
        [payload(1, 16, 4), cmp_eq(&ip)]
    }

    pub(crate) fn dport(p: u16) -> [Vec<u8>; 2] {
        [payload(2, 2, 2), cmp_eq(&p.to_be_bytes())]
    }

    pub(crate) fn drop_expr() -> Vec<u8> {
        expr(
            "immediate",
            &[(1, be32(0).to_vec()), (2, verdict(NF_DROP, None))],
        )
    }

    pub(crate) fn reject_rst() -> Vec<u8> {
        expr("reject", &[(1, be32(1).to_vec())])
    }

    pub(crate) fn dnat_to(ip: [u8; 4], port: u16) -> [Vec<u8>; 3] {
        [
            expr("immediate", &[(1, be32(1).to_vec()), (2, value(&ip))]),
            expr(
                "immediate",
                &[(1, be32(2).to_vec()), (2, value(&port.to_be_bytes()))],
            ),
            expr(
                "nat",
                &[
                    (1, be32(1).to_vec()), // NFT_NAT_DNAT
                    (2, be32(2).to_vec()), // NFPROTO_IPV4
                    (3, be32(1).to_vec()),
                    (5, be32(2).to_vec()),
                ],
            ),
        ]
    }

    fn jump(chain: &[u8]) -> Vec<u8> {
        expr(
            "immediate",
            &[(1, be32(0).to_vec()), (2, verdict(NFT_JUMP, Some(chain)))],
        )
    }

    fn msg(ty: u8, flags: u16, family: u8, attrs: &[u8]) -> Vec<u8> {
        nfmsg(nft_type(ty), flags | NLM_F_REQUEST, 1, 0, family, 0, attrs)
    }

    pub(crate) fn table_msg(family: u8, name: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        a(&mut p, TABLE_NAME, &cstr(name));
        msg(NEWTABLE, NLM_F_CREATE, family, &p)
    }

    pub(crate) fn chain_msg(
        family: u8,
        table: &[u8],
        name: &[u8],
        hook: Option<(u32, i32, &[u8])>,
    ) -> Vec<u8> {
        let mut p = Vec::new();
        a(&mut p, CHAIN_TABLE, &cstr(table));
        a(&mut p, CHAIN_NAME, &cstr(name));
        if let Some((num, prio, ty)) = hook {
            let mut h = Vec::new();
            a(&mut h, HOOK_HOOKNUM, &be32(num));
            a(&mut h, HOOK_PRIORITY, &be32(prio as u32));
            a(&mut p, CHAIN_HOOK | 0x8000, &h);
            a(&mut p, CHAIN_POLICY, &be32(1));
            a(&mut p, CHAIN_TYPE, &cstr(ty));
        }
        msg(NEWCHAIN, NLM_F_CREATE, family, &p)
    }

    pub(crate) fn rule_msg(family: u8, table: &[u8], chain: &[u8], exprs: &[Vec<u8>]) -> Vec<u8> {
        let mut p = Vec::new();
        a(&mut p, RULE_TABLE, &cstr(table));
        a(&mut p, RULE_CHAIN, &cstr(chain));
        a(&mut p, RULE_EXPRESSIONS | 0x8000, &exprs.concat());
        msg(NEWRULE, NLM_F_CREATE | NLM_F_APPEND, family, &p)
    }

    pub(crate) fn batch(msgs: &[Vec<u8>]) -> Vec<u8> {
        let mut b = message(NFNL_MSG_BATCH_BEGIN, NLM_F_REQUEST, 0, 0, &[0, 0, 0, 10]);
        for m in msgs {
            b.extend_from_slice(m);
        }
        b.extend(message(
            NFNL_MSG_BATCH_END,
            NLM_F_REQUEST,
            9,
            0,
            &[0, 0, 0, 10],
        ));
        b
    }

    /// Drains [`NetlinkItem`]s using a `max`-byte receive buffer.
    fn drain_items(items: Vec<NetlinkItem>, max: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for item in items {
            match item {
                NetlinkItem::Datagram(d, _) => out.push(d),
                NetlinkItem::Dump(mut dump) => {
                    while let Some(d) = dump.next_datagram(max, false) {
                        out.push(d);
                    }
                }
            }
        }
        out
    }

    /// Test wrapper matching the legacy datagram-returning view at page-sized `DUMP_CHUNK`.
    fn handle(ns: &NetNs, cred: &Cred, data: &[u8], peer: &Peer<'_>) -> Vec<Vec<u8>> {
        drain_items(super::handle(ns, cred, data, peer), DUMP_CHUNK)
    }

    /// Error codes in the answers (of NLMSG_ERROR; 0 is an acknowledgement), in order.
    fn errors(replies: &[Vec<u8>]) -> Vec<i32> {
        replies
            .iter()
            .flat_map(|d| split(d))
            .filter(|m| u16::from_le_bytes([m[4], m[5]]) == 2)
            .map(|m| -i32::from_le_bytes(m[16..20].try_into().unwrap()))
            .collect()
    }

    /// Attributes of each message in a dump answer (excluding DONE).
    fn dumped(replies: &[Vec<u8>]) -> Vec<Vec<(u16, Vec<u8>)>> {
        replies
            .iter()
            .flat_map(|d| split(d))
            .filter(|m| u16::from_le_bytes([m[4], m[5]]) >> 8 == NFNL_SUBSYS_NFTABLES)
            .map(|m| {
                crate::route::attrs(&m[20..])
                    .into_iter()
                    .map(|(t, d)| (t, d.to_vec()))
                    .collect()
            })
            .collect()
    }

    fn find(attrs: &[(u16, Vec<u8>)], ty: u16) -> &[u8] {
        &attrs.iter().find(|(t, _)| *t == ty).unwrap().1
    }

    fn generation(ns: &NetNs) -> u32 {
        let r = handle(ns, &Cred::root(), &msg(GETGEN, 0, 0, &[]), &peer());
        let m = &dumped(&r)[0];
        u32::from_be_bytes(find(m, GEN_ID).try_into().unwrap())
    }

    /// Encodes an nftables batch begin or end with the supplied flags and sequence number.
    fn boundary(ty: u16, flags: u16, seq: u32) -> Vec<u8> {
        nfmsg(ty, flags, seq, 0, 0, NFNL_SUBSYS_NFTABLES, &[])
    }

    /// Check the complete NLMSG_ERROR, including sequence, port, and echoed request.
    fn assert_batch_acks(replies: &[Vec<u8>], expected: &[(&[u8], i32)]) {
        assert_eq!(replies.len(), expected.len());
        for (reply, &(req, errno)) in replies.iter().zip(expected) {
            let mut payload = (-errno).to_le_bytes().to_vec();
            let flags = if errno == 0 {
                payload.extend_from_slice(&req[..16]);
                0x100 // NLM_F_CAPPED
            } else {
                payload.extend_from_slice(req);
                0
            };
            let seq = u32::from_le_bytes(req[8..12].try_into().unwrap());
            assert_eq!(
                reply,
                &message(NLMSG_ERROR, flags, seq, peer().pid, &payload)
            );
        }
    }

    #[test]
    fn nft_batch_flush_and_boundary_acks() {
        for begin_ack in [0, NLM_F_ACK] {
            for end_ack in [0, NLM_F_ACK] {
                for inner_ack in [None, Some(0), Some(NLM_F_ACK)] {
                    let ns = ns();
                    let root = Cred::root();
                    let seed = batch(&[table_msg(2, b"t")]);
                    assert!(handle(&ns, &root, &seed, &peer()).is_empty());
                    let start = generation(&ns);
                    // A begin needs no REQUEST flag. The end's res_id is ignored.
                    let begin = boundary(NFNL_MSG_BATCH_BEGIN, begin_ack, 80);
                    let flush = nfmsg(
                        nft_type(DELTABLE),
                        NLM_F_REQUEST | inner_ack.unwrap_or(0),
                        81,
                        0,
                        0,
                        0,
                        &[],
                    );
                    let end = nfmsg(
                        NFNL_MSG_BATCH_END,
                        NLM_F_REQUEST | end_ack,
                        82,
                        0,
                        0,
                        99,
                        &[],
                    );
                    let mut data = begin.clone();
                    let mut expected = Vec::new();
                    if begin_ack != 0 {
                        expected.push((begin.as_slice(), 0));
                    }
                    if let Some(flags) = inner_ack {
                        data.extend_from_slice(&flush);
                        if flags != 0 {
                            expected.push((&flush, 0));
                        }
                    }
                    data.extend_from_slice(&end);
                    if end_ack != 0 {
                        expected.push((&end, 0));
                    }
                    data.extend_from_slice(&seed); // A second batch in this datagram is ignored.
                    assert_batch_acks(&handle(&ns, &root, &data, &peer()), &expected);
                    assert_eq!(ns.nft.borrow().tables.is_empty(), inner_ack.is_some());
                    assert_eq!(generation(&ns), start + u32::from(inner_ack.is_some()));
                }
            }
        }
    }

    #[test]
    fn nft_batch_echoes_precede_boundary_acks() {
        let ns = ns();
        let flags = NLM_F_REQUEST | NLM_F_ACK | NLM_F_ECHO;
        let begin = boundary(NFNL_MSG_BATCH_BEGIN, flags, 10);
        let mut attrs = Vec::new();
        a(&mut attrs, TABLE_NAME, b"t\0");
        let inner = nfmsg(
            nft_type(NEWTABLE),
            flags | NLM_F_CREATE,
            11,
            0,
            2,
            0,
            &attrs,
        );
        let end = boundary(NFNL_MSG_BATCH_END, flags, 12);
        let data = [begin.as_slice(), &inner, &end].concat();
        let out = handle_with_notes(&ns, &Cred::root(), &data, &peer());
        let replies = drain_items(out.replies, DUMP_CHUNK);
        let (echoes, acks) = replies.split_at(2);
        for (echo, op) in echoes.iter().zip([NEWTABLE, NEWGEN]) {
            assert_eq!(u16::from_le_bytes([echo[4], echo[5]]), nft_type(op));
        }
        assert_batch_acks(acks, &[(&begin, 0), (&inner, 0), (&end, 0)]);
        assert_eq!(ns.nft.borrow().tables.len(), 1);
    }

    #[test]
    fn nft_batch_abort_keeps_inner_acks_and_discards_changes() {
        let ns = ns();
        let start = generation(&ns);
        let flags = NLM_F_REQUEST | NLM_F_ACK | NLM_F_ECHO;
        let begin = boundary(NFNL_MSG_BATCH_BEGIN, flags, 10);
        let mut attrs = Vec::new();
        a(&mut attrs, TABLE_NAME, b"t\0");
        let ok = nfmsg(
            nft_type(NEWTABLE),
            flags | NLM_F_CREATE,
            11,
            0,
            2,
            0,
            &attrs,
        );
        let bad = nfmsg(NFNL_SUBSYS_CTNETLINK << 8, flags, 12, 0, 2, 0, &[]);
        let no_ack = nfmsg(NFNL_SUBSYS_CTNETLINK << 8, NLM_F_REQUEST, 13, 0, 2, 0, &[]);
        let end = boundary(NFNL_MSG_BATCH_END, flags, 14);
        let bad_end = boundary(NFNL_MSG_BATCH_END, NLM_F_ACK, 14);
        let invalid = Errno::EINVAL.0;
        let check = |msgs: &[&[u8]], expected: &[(&[u8], i32)]| {
            let out = handle_with_notes(&ns, &Cred::root(), &msgs.concat(), &peer());
            assert_batch_acks(&drain_items(out.replies, DUMP_CHUNK), expected);
            assert!(out.notes.is_empty());
            assert!(ns.nft.borrow().tables.is_empty());
            assert_eq!(generation(&ns), start);
        };
        check(
            &[&begin, &ok, &bad, &end],
            &[(&begin, 0), (&ok, 0), (&bad, invalid)],
        );
        check(
            &[&begin, &bad, &ok, &end],
            &[(&begin, 0), (&bad, invalid), (&ok, 0)],
        );
        check(&[&begin, &no_ack, &end], &[(&begin, 0), (&no_ack, invalid)]);
        check(&[&begin, &ok], &[(&begin, 0), (&ok, 0)]);
        check(&[&begin, &bad], &[(&begin, 0), (&bad, invalid)]);
        check(
            &[&begin, &ok, &bad_end],
            &[(&begin, 0), (&ok, 0), (&bad_end, invalid)],
        );
        let nested = boundary(NFNL_MSG_BATCH_BEGIN, 0, 15);
        check(
            &[&begin, &ok, &nested, &bad, &end],
            &[(&begin, 0), (&ok, 0), (&nested, invalid), (&bad, invalid)],
        );
        check(&[&begin, &ok, &begin, &end], &[]);
        check(&[&begin], &[(&begin, 0)]);
        check(&[&end], &[(&end, invalid)]);
    }

    #[test]
    fn first_header_selects_batch_dispatch() {
        let ns = ns();
        let query = msg(GETGEN, 0, 0, &[]);
        let good = handle(&ns, &Cred::root(), &query, &peer());
        let create = table_msg(2, b"late");
        let end = boundary(NFNL_MSG_BATCH_END, NLM_F_REQUEST, 13);
        for flags in [0, NLM_F_REQUEST] {
            let begin = boundary(NFNL_MSG_BATCH_BEGIN, flags, 11);
            let data = [&query[..], &begin, &create, &end, &query].concat();
            let out = handle_with_notes(&ns, &Cred::root(), &data, &peer());
            let replies = drain_items(out.replies, DUMP_CHUNK);
            assert_eq!(replies.first(), good.first());
            assert_eq!(replies.last(), good.first());
            let mut expected = Vec::new();
            if flags != 0 {
                expected.push((begin.as_slice(), Errno::EINVAL.0));
            }
            expected.extend([(&create[..], Errno::EINVAL.0), (&end, Errno::EINVAL.0)]);
            assert_batch_acks(&replies[1..replies.len() - 1], &expected);
            assert!(out.notes.is_empty());
            assert!(ns.nft.borrow().tables.is_empty());
        }
    }

    #[test]
    fn nft_batch_invalid_begin_only_acknowledges_begin() {
        let ns = ns();
        let start = generation(&ns);
        let flags = NLM_F_REQUEST | NLM_F_ACK;
        let mut genid = Vec::new();
        a(&mut genid, NFNL_BATCH_GENID, &be32(start + 1));
        let end = boundary(NFNL_MSG_BATCH_END, flags, 12);
        for (begin, errno) in [
            (
                message(NFNL_MSG_BATCH_BEGIN, flags, 10, 0, &[]),
                Errno::EINVAL.0,
            ),
            (
                nfmsg(NFNL_MSG_BATCH_BEGIN, flags, 10, 0, 0, 13, &[]),
                Errno::EINVAL.0,
            ),
            (
                nfmsg(NFNL_MSG_BATCH_BEGIN, flags, 10, 0, 0, 1, &[]),
                Errno::EOPNOTSUPP.0,
            ),
            (
                nfmsg(
                    NFNL_MSG_BATCH_BEGIN,
                    flags,
                    10,
                    0,
                    0,
                    NFNL_SUBSYS_NFTABLES,
                    &genid,
                ),
                ERESTART,
            ),
        ] {
            let data = [begin.as_slice(), &table_msg(2, b"t"), &end].concat();
            let out = handle_with_notes(&ns, &Cred::root(), &data, &peer());
            assert_batch_acks(&drain_items(out.replies, DUMP_CHUNK), &[(&begin, errno)]);
            assert!(out.notes.is_empty());
            assert!(ns.nft.borrow().tables.is_empty());
            assert_eq!(generation(&ns), start);
        }
    }

    fn packet<'a>(
        proto: u8,
        dst: &'a [u8],
        dport: u16,
        local: &'a dyn Fn(&[u8]) -> u32,
    ) -> Packet<'a> {
        Packet {
            src: &[127, 0, 0, 1],
            dst,
            original_dst: dst,
            proto,
            sport: 33000,
            dport,
            uid: 0,
            gid: 0,
            addr_type: local,
            oif: &|| (1, b"lo".to_vec()),
            hook: HOOK_LOCAL_OUT,
            iif: None,
            ct_state: CT_NEW,
            mark: 0,
        }
    }

    #[test]
    fn persist_table_flags_and_notifications() {
        let ns = ns();
        let root = Cred::root();
        let update = |name: &[u8], flags: Option<u32>, errno, notify| {
            let before = generation(&ns);
            let mut attrs = Vec::new();
            a(&mut attrs, TABLE_NAME, &cstr(name));
            if let Some(f) = flags {
                a(&mut attrs, TABLE_FLAGS, &be32(f));
            }
            let req = msg(NEWTABLE, NLM_F_CREATE | NLM_F_ACK, 2, &attrs);
            let result = handle_with_notes(&ns, &root, &batch(&[req]), &peer());
            assert_eq!(errors(&drain_items(result.replies, DUMP_CHUNK)), [errno]);
            let notes: Vec<_> = result.notes.iter().map(|n| n.msg[4]).collect();
            if notify {
                assert_eq!(notes, [NEWTABLE, NEWGEN]);
            } else {
                assert!(notes.is_empty());
            }
            assert_eq!(generation(&ns), before + u32::from(notify));
        };
        let flags = || {
            let tables = dumped(&handle(
                &ns,
                &root,
                &msg(GETTABLE, NLM_F_DUMP, 2, &[]),
                &peer(),
            ));
            u32::from_be_bytes(find(&tables[0], TABLE_FLAGS).try_into().unwrap())
        };
        update(b"persist", Some(TABLE_F_PERSIST), 0, true);
        assert_eq!(flags(), TABLE_F_PERSIST);
        let dormant = TABLE_F_DORMANT | TABLE_F_PERSIST;
        update(b"persist", Some(dormant), 0, true);
        update(b"persist", None, 0, false);
        update(b"persist", Some(dormant), 0, false);
        update(
            b"persist",
            Some(TABLE_F_DORMANT),
            Errno::EOPNOTSUPP.0,
            false,
        );
        assert_eq!(flags(), dormant);
        update(b"persist", Some(TABLE_F_PERSIST), 0, true);
        update(b"plain", None, 0, true);
        update(b"plain", Some(TABLE_F_PERSIST), Errno::EOPNOTSUPP.0, false);
        for invalid in [TABLE_F_OWNER, 8] {
            update(b"invalid", Some(invalid), Errno::EOPNOTSUPP.0, false);
        }
    }

    #[test]
    fn inner_expression_breaks_on_an_unencapsulated_packet() {
        let ns = ns();
        let msgs = [
            table_msg(2, b"t"),
            chain_msg(2, b"t", b"out", Some((HOOK_LOCAL_OUT, 0, b"filter"))),
            rule_msg(2, b"t", b"out", &[expr("inner", &[]), drop_expr()]),
        ];
        assert!(handle(&ns, &Cred::root(), &batch(&msgs), &peer()).is_empty());
        let p = packet(17, &[127, 0, 0, 1], 4789, &|_| RTN_UNICAST);
        assert_eq!(ns.nft.borrow().filter(&p), Outcome::Accept);
    }

    /// Whether connection tracking is on ([`Nft::tracks`]): an empty nat chain does not turn it
    /// on; ct, redirect and xt REDIRECT do; ip and ip6 tables each cover their own family, and
    /// inet tables cover both.
    #[test]
    fn conntrack_follows_the_rules() {
        let root = Cred::root();
        let run = |msgs: &[Vec<u8>]| {
            let ns = ns();
            let r = handle(&ns, &root, &batch(msgs), &peer());
            assert!(errors(&r).iter().all(|&e| e == 0), "{:?}", errors(&r));
            let n = ns.nft.borrow();
            (n.tracks(false), n.tracks(true))
        };
        let empty = |fam: u8| {
            vec![
                table_msg(fam, b"t"),
                chain_msg(fam, b"t", b"out", Some((3, -100, b"nat"))),
            ]
        };
        assert_eq!(run(&empty(2)), (false, false));
        let with = |fam: u8, e: Vec<u8>| {
            let mut m = empty(fam);
            m.push(rule_msg(fam, b"t", b"out", &[e]));
            m
        };
        let redir = || expr("redir", &[(1, be32(1).to_vec())]);
        assert_eq!(run(&with(2, redir())), (true, false));
        assert_eq!(run(&with(10, redir())), (false, true));
        assert_eq!(run(&with(1, redir())), (true, true));
        let ct = expr("ct", &[(1, be32(1).to_vec()), (2, be32(0).to_vec())]);
        assert_eq!(run(&with(2, ct)), (true, false));
        // Other expressions do not turn it on
        assert_eq!(run(&with(2, expr("counter", &[]))), (false, false));
        let xt = |name: &[u8]| {
            expr(
                "target",
                &[(1, cstr(name)), (2, be32(0).to_vec()), (3, vec![0; 20])],
            )
        };
        assert_eq!(run(&with(2, xt(b"REDIRECT"))), (true, false));
        assert_eq!(run(&with(2, xt(b"LOG"))), (false, false));
    }

    #[test]
    fn ufw_recent_limit_shares_history_across_rules() {
        let ns = ns();
        let root = Cred::root();
        let recent = |op, hits: u32, seconds: u32| {
            let mut info = vec![0; 232];
            info[..4].copy_from_slice(&seconds.to_ne_bytes());
            info[4..8].copy_from_slice(&hits.to_ne_bytes());
            info[8] = op;
            info[10..17].copy_from_slice(b"DEFAULT");
            info[212..228].fill(0xff);
            expr(
                "match",
                &[(1, cstr(b"recent")), (2, be32(1).to_vec()), (3, info)],
            )
        };
        let setup = [
            table_msg(2, b"ufw"),
            chain_msg(2, b"ufw", b"in", Some((1, 0, b"filter"))),
            rule_msg(2, b"ufw", b"in", &[recent(RecentMatch::SET, 0, 0)]),
            rule_msg(
                2,
                b"ufw",
                b"in",
                &[
                    recent(RecentMatch::UPDATE, 6, 30),
                    expr(
                        "immediate",
                        &[
                            (IMMEDIATE_DREG, be32(0).to_vec()),
                            (IMMEDIATE_DATA, verdict(NF_DROP, None)),
                        ],
                    ),
                ],
            ),
        ];
        let install = || {
            assert!(
                errors(&handle(&ns, &root, &batch(&setup), &peer()))
                    .iter()
                    .all(|&e| e == 0)
            )
        };
        install();
        let local = |_: &[u8]| RTN_UNICAST;
        let run = |src: &[u8]| {
            let mut p = packet(6, &[127, 0, 0, 1], 80, &local);
            p.src = src;
            p.hook = 1;
            ns.nft.borrow().filter(&p)
        };
        let src = [10, 0, 0, 2];
        for _ in 0..5 {
            assert_eq!(run(&src), Outcome::Accept);
        }
        // A rejected batch cannot discard the live list.
        let invalid = rule_msg(2, b"ufw", b"in", &[recent(RecentMatch::SET, 1, 0)]);
        assert!(
            errors(&handle(&ns, &root, &batch(&[invalid]), &peer())).contains(&Errno::EINVAL.0)
        );
        assert_eq!(run(&src), Outcome::Drop);
        assert_eq!(run(&[10, 0, 0, 3]), Outcome::Accept);
        let mut attrs = Vec::new();
        a(&mut attrs, TABLE_NAME, &cstr(b"ufw"));
        let delete = msg(DELTABLE, 0, 2, &attrs);
        assert!(
            errors(&handle(&ns, &root, &batch(&[delete]), &peer()))
                .iter()
                .all(|&e| e == 0)
        );
        install();
        assert_eq!(run(&src), Outcome::Accept);
    }

    /// xt mark and owner matches (older iptables-nft sends `-m mark` as xt, current ones translate
    /// it to meta mark; `-m owner` always goes through xt): marks are compared under the mask,
    /// owner checks uid and gid only on locally sent packets, and packets without a socket match
    /// only when nothing is required (`! --uid-owner` matches).
    #[test]
    fn xt_mark_and_owner() {
        let ns = ns();
        let root = Cred::root();
        let dnat_to = |ip: [u8; 4]| {
            let mut d = vec![0u8; 48];
            d[..4].copy_from_slice(&3u32.to_ne_bytes());
            d[4..8].copy_from_slice(&ip);
            d[20..24].copy_from_slice(&ip);
            d[36..38].copy_from_slice(&80u16.to_be_bytes());
            d[38..40].copy_from_slice(&80u16.to_be_bytes());
            expr(
                "target",
                &[(1, cstr(b"DNAT")), (2, be32(2).to_vec()), (3, d)],
            )
        };
        let xt = |name: &[u8], rev: u32, info: Vec<u8>| {
            expr(
                "match",
                &[(1, cstr(name)), (2, be32(rev).to_vec()), (3, info)],
            )
        };
        let mut mark = Vec::new();
        mark.extend_from_slice(&7u32.to_ne_bytes());
        mark.extend_from_slice(&0xffu32.to_ne_bytes());
        mark.extend_from_slice(&[0; 4]);
        // uid 1000, gid 50..60, match and invert
        let owner = |want: u8, inv: u8| {
            let mut o = Vec::new();
            for v in [1000u32, 1000, 50, 60] {
                o.extend_from_slice(&v.to_ne_bytes());
            }
            o.extend_from_slice(&[want, inv, 0, 0]);
            o
        };
        let r = handle(
            &ns,
            &root,
            &batch(&[
                table_msg(2, b"nat"),
                chain_msg(2, b"nat", b"OUTPUT", Some((3, -100, b"nat"))),
                chain_msg(2, b"nat", b"PREROUTING", Some((0, -100, b"nat"))),
                rule_msg(
                    2,
                    b"nat",
                    b"OUTPUT",
                    &[xt(b"mark", 1, mark), dnat_to([10, 0, 0, 1])],
                ),
                rule_msg(
                    2,
                    b"nat",
                    b"OUTPUT",
                    &[xt(b"owner", 1, owner(1, 0)), dnat_to([10, 0, 0, 2])],
                ),
                rule_msg(
                    2,
                    b"nat",
                    b"OUTPUT",
                    &[xt(b"owner", 1, owner(2, 2)), dnat_to([10, 0, 0, 3])],
                ),
                rule_msg(
                    2,
                    b"nat",
                    b"PREROUTING",
                    &[xt(b"owner", 1, owner(1, 0)), dnat_to([10, 0, 0, 4])],
                ),
                rule_msg(
                    2,
                    b"nat",
                    b"PREROUTING",
                    &[xt(b"owner", 1, owner(1, 1)), dnat_to([10, 0, 0, 5])],
                ),
            ]),
            &peer(),
        );
        assert!(errors(&r).iter().all(|&e| e == 0), "{:?}", errors(&r));
        let unicast = |_: &[u8]| RTN_UNICAST;
        let st = ns.nft.borrow();
        let dst = [127, 0, 0, 20];
        let to = |ip: [u8; 4]| Outcome::Dnat(ip.to_vec(), Some(80));
        let run = |mark: u32, uid: u32, gid: u32, hook: u32| {
            let mut p = packet(6, &dst, 2290, &unicast);
            (p.mark, p.uid, p.gid, p.hook) = (mark, uid, gid, hook);
            st.nat(&p)
        };
        // Marks under the mask: 0x107 & 0xff is 7 too
        assert_eq!(run(7, 0, 55, HOOK_LOCAL_OUT), to([10, 0, 0, 1]));
        assert_eq!(run(0x107, 0, 55, HOOK_LOCAL_OUT), to([10, 0, 0, 1]));
        // uid 1000
        assert_eq!(run(8, 1000, 55, HOOK_LOCAL_OUT), to([10, 0, 0, 2]));
        // gid not in 50..60 (inverted)
        assert_eq!(run(0, 0, 61, HOOK_LOCAL_OUT), to([10, 0, 0, 3]));
        assert_eq!(run(0, 0, 55, HOOK_LOCAL_OUT), Outcome::Accept);
        // No socket on PREROUTING: --uid-owner does not match, ! --uid-owner does
        assert_eq!(run(0, 1000, 55, HOOK_PRE_ROUTING), to([10, 0, 0, 5]));
    }

    /// The built-in DNS rules docker writes into containers (as iptables-nft sends them,
    /// docs/rounds/172-nftables.md).
    #[test]
    fn iptables_dnat_rules() {
        let ns = ns();
        let root = Cred::root();
        assert_eq!(generation(&ns), 1);
        let mut dnat = vec![0u8; 48];
        dnat[..4].copy_from_slice(&3u32.to_ne_bytes());
        dnat[4..8].copy_from_slice(&[127, 0, 0, 11]);
        dnat[20..24].copy_from_slice(&[127, 0, 0, 11]);
        dnat[36..38].copy_from_slice(&40001u16.to_be_bytes());
        dnat[38..40].copy_from_slice(&40001u16.to_be_bytes());
        let target = expr(
            "target",
            &[(1, cstr(b"DNAT")), (2, be32(2).to_vec()), (3, dnat)],
        );
        let r = handle(
            &ns,
            &root,
            &batch(&[
                table_msg(2, b"nat"),
                chain_msg(2, b"nat", b"DOCKER_OUTPUT", None),
                chain_msg(2, b"nat", b"OUTPUT", Some((3, -100, b"nat"))),
                rule_msg(
                    2,
                    b"nat",
                    b"OUTPUT",
                    &[
                        payload(1, 16, 4),
                        cmp_eq(&[127, 0, 0, 11]),
                        expr("counter", &[]),
                        jump(b"DOCKER_OUTPUT"),
                    ],
                ),
                rule_msg(
                    2,
                    b"nat",
                    b"DOCKER_OUTPUT",
                    &[
                        payload(1, 16, 4),
                        cmp_eq(&[127, 0, 0, 11]),
                        payload(1, 9, 1),
                        cmp_eq(&[17]),
                        payload(2, 2, 2),
                        cmp_eq(&[0, 53]),
                        target,
                    ],
                ),
            ]),
            &peer(),
        );
        // No acknowledgement requested: nothing is answered on success
        assert!(r.is_empty(), "{r:?}");
        assert_eq!(generation(&ns), 2);

        // Chain dump: handles come from the table's counter, and USE is the number of rules plus
        // jumps to it
        let r = handle(&ns, &root, &msg(GETCHAIN, NLM_F_DUMP, 2, &[]), &peer());
        let chains = dumped(&r);
        assert_eq!(chains.len(), 2);
        assert_eq!(find(&chains[0], CHAIN_NAME), b"DOCKER_OUTPUT\0");
        assert_eq!(find(&chains[0], CHAIN_HANDLE), be64(1));
        assert_eq!(find(&chains[0], CHAIN_USE), be32(2));
        assert_eq!(find(&chains[1], CHAIN_USE), be32(1));
        assert_eq!(find(&chains[1], CHAIN_FLAGS), be32(NFT_CHAIN_BASE));
        // A table's USE is the number of chains
        let r = handle(&ns, &root, &msg(GETTABLE, NLM_F_DUMP, 0, &[]), &peer());
        assert_eq!(find(&dumped(&r)[0], TABLE_USE), be32(2));
        // Rules come back as given (without NLA_F_NESTED), filtered by TABLE and CHAIN
        let mut p = Vec::new();
        a(&mut p, RULE_TABLE, &cstr(b"nat"));
        a(&mut p, RULE_CHAIN, &cstr(b"OUTPUT"));
        let r = handle(&ns, &root, &msg(GETRULE, NLM_F_DUMP, 2, &p), &peer());
        let rules = dumped(&r);
        assert_eq!(rules.len(), 1);
        assert_eq!(find(&rules[0], RULE_HANDLE), be64(3));
        assert_eq!(
            exprs(find(&rules[0], RULE_EXPRESSIONS))
                .iter()
                .map(|(n, _)| n.clone())
                .collect::<Vec<_>>(),
            [&b"payload"[..], b"cmp", b"counter", b"immediate"]
        );
        let e = find(&rules[0], RULE_EXPRESSIONS);
        assert_eq!(u16::from_le_bytes([e[2], e[3]]), LIST_ELEM);

        // Execution: only UDP to 127.0.0.11:53 gets a new destination address
        let unicast = |_: &[u8]| RTN_UNICAST;
        let st = ns.nft.borrow();
        let dns = [127, 0, 0, 11];
        assert_eq!(
            st.nat(&packet(17, &dns, 53, &unicast)),
            Outcome::Dnat(dns.to_vec(), Some(40001))
        );
        assert_eq!(st.nat(&packet(6, &dns, 53, &unicast)), Outcome::Accept);
        assert_eq!(
            st.nat(&packet(17, &[127, 0, 0, 12], 53, &unicast)),
            Outcome::Accept
        );
        drop(st);

        // A failed batch is discarded as a whole: a jump to a missing chain (ENOENT), generation
        // number unchanged
        let r = handle(
            &ns,
            &root,
            &batch(&[
                chain_msg(2, b"nat", b"X", None),
                rule_msg(2, b"nat", b"X", &[jump(b"NOPE")]),
            ]),
            &peer(),
        );
        assert_eq!(errors(&r), [Errno::ENOENT.0]);
        assert_eq!(generation(&ns), 2);
        assert_eq!(ns.nft.borrow().tables[0].chains.len(), 2);
        // A chain jumped to cannot be deleted (EBUSY); jumping back to itself is a loop (EMLINK);
        // jumping to a base chain is not allowed
        let mut p = Vec::new();
        a(&mut p, CHAIN_TABLE, &cstr(b"nat"));
        a(&mut p, CHAIN_NAME, &cstr(b"DOCKER_OUTPUT"));
        let del = msg(DELCHAIN, 0, 2, &p);
        let r = handle(&ns, &root, &batch(std::slice::from_ref(&del)), &peer());
        assert_eq!(errors(&r), [Errno::EBUSY.0]);
        // With NETLINK_EXT_ACK set: the offset in the request of the offending attribute (the
        // chain name) is attached
        let ext = Peer {
            ext_ack: true,
            ..peer()
        };
        let r = handle(&ns, &root, &batch(std::slice::from_ref(&del)), &ext);
        let m = split(&r[0])[0];
        assert_eq!(u16::from_le_bytes([m[6], m[7]]) & 0x200, 0x200);
        let tlv = crate::route::attrs(&m[20 + del.len()..]);
        // After nfgenmsg: CHAIN_TABLE ("nat", 8 bytes), CHAIN_NAME
        assert_eq!(get(&tlv, 2), Some(&(16u32 + 4 + 8).to_ne_bytes()[..]));
        let r = handle(
            &ns,
            &root,
            &batch(&[
                chain_msg(2, b"nat", b"A", None),
                chain_msg(2, b"nat", b"B", None),
                rule_msg(2, b"nat", b"A", &[jump(b"B")]),
                rule_msg(2, b"nat", b"B", &[jump(b"A")]),
                rule_msg(2, b"nat", b"A", &[jump(b"OUTPUT")]),
            ]),
            &peer(),
        );
        assert_eq!(errors(&r), [Errno::EMLINK.0, Errno::EOPNOTSUPP.0]);
        // The generation number at the start of the batch is out of date: ERESTART
        let mut begin = Vec::new();
        a(&mut begin, NFNL_BATCH_GENID, &be32(1));
        let mut b = message(
            NFNL_MSG_BATCH_BEGIN,
            NLM_F_REQUEST,
            0,
            0,
            &[[0, 0, 0, 10].as_slice(), &begin].concat(),
        );
        b.extend(message(
            NFNL_MSG_BATCH_END,
            NLM_F_REQUEST,
            9,
            0,
            &[0, 0, 0, 10],
        ));
        assert_eq!(errors(&handle(&ns, &root, &b, &peer())), [ERESTART]);
        // Without CAP_NET_ADMIN: EPERM, for queries too
        let user = Cred {
            euid: 1000,
            cap_effective: 0,
            cap_permitted: 0,
            ..Cred::root()
        };
        assert_eq!(
            errors(&handle(&ns, &user, &msg(GETGEN, 0, 0, &[]), &peer())),
            [Errno::EPERM.0]
        );
        // A single query asking for an acknowledgement: the answer, then the acknowledgement;
        // not found is ENOENT
        let mut p = Vec::new();
        a(&mut p, CHAIN_TABLE, &cstr(b"nat"));
        a(&mut p, CHAIN_NAME, &cstr(b"INPUT"));
        assert_eq!(
            errors(&handle(
                &ns,
                &root,
                &msg(GETCHAIN, NLM_F_ACK, 2, &p),
                &peer()
            )),
            [Errno::ENOENT.0]
        );
        let mut p = Vec::new();
        a(&mut p, CHAIN_TABLE, &cstr(b"nat"));
        a(&mut p, CHAIN_NAME, &cstr(b"OUTPUT"));
        let r = handle(&ns, &root, &msg(GETCHAIN, NLM_F_ACK, 2, &p), &peer());
        assert_eq!(dumped(&r).len(), 1);
        assert_eq!(errors(&r), [0]);
    }

    /// Port forwarding by netavark's nftables driver (inet table, anonymous sets, fib, nftables'
    /// own dnat).
    #[test]
    fn netavark_hostport_dnat() {
        let ns = ns();
        let root = Cred::root();
        let mut set = Vec::new();
        a(&mut set, SET_TABLE, &cstr(b"netavark"));
        a(&mut set, SET_NAME, &cstr(b"__set%d"));
        a(&mut set, SET_FLAGS, &be32(3));
        a(&mut set, SET_KEY_TYPE, &be32(12));
        a(&mut set, SET_KEY_LEN, &be32(1));
        a(&mut set, SET_ID, &be32(1));
        let mut elems = Vec::new();
        for proto in [6u8, 17] {
            let mut k = Vec::new();
            a(&mut k, SET_ELEM_KEY | 0x8000, &value(&[proto]));
            a(&mut elems, LIST_ELEM | 0x8000, &k);
        }
        let mut se = Vec::new();
        a(&mut se, SET_ELEM_LIST_TABLE, &cstr(b"netavark"));
        a(&mut se, SET_ELEM_LIST_SET, &cstr(b"__set%d"));
        a(&mut se, SET_ELEM_LIST_SET_ID, &be32(1));
        a(&mut se, SET_ELEM_LIST_ELEMENTS | 0x8000, &elems);
        let reg = |r: u32| be32(r).to_vec();
        let r = handle(
            &ns,
            &root,
            &batch(&[
                table_msg(1, b"netavark"),
                chain_msg(1, b"netavark", b"OUTPUT", Some((3, -100, b"nat"))),
                chain_msg(1, b"netavark", b"HOSTPORT-DNAT", None),
                chain_msg(1, b"netavark", b"dnat", None),
                msg(NEWSET, NLM_F_CREATE, 1, &set),
                msg(NEWSETELEM, NLM_F_CREATE, 1, &se),
                rule_msg(
                    1,
                    b"netavark",
                    b"OUTPUT",
                    &[
                        expr("fib", &[(1, reg(1)), (2, reg(3)), (3, reg(2))]),
                        cmp_eq(&RTN_LOCAL.to_ne_bytes()),
                        jump(b"HOSTPORT-DNAT"),
                    ],
                ),
                rule_msg(
                    1,
                    b"netavark",
                    b"HOSTPORT-DNAT",
                    &[
                        expr("meta", &[(2, reg(16)), (1, reg(1))]),
                        expr("lookup", &[(2, reg(1)), (1, cstr(b"__set%d")), (4, reg(1))]),
                        payload(2, 2, 2),
                        cmp_eq(&8080u16.to_be_bytes()),
                        jump(b"dnat"),
                    ],
                ),
                rule_msg(
                    1,
                    b"netavark",
                    b"dnat",
                    &[
                        expr("meta", &[(2, reg(16)), (1, reg(1))]),
                        cmp_eq(&[6]),
                        expr("immediate", &[(1, reg(1)), (2, value(&[10, 89, 0, 2]))]),
                        expr(
                            "immediate",
                            &[(1, reg(2)), (2, value(&80u16.to_be_bytes()))],
                        ),
                        expr(
                            "nat",
                            &[
                                (1, reg(1)),
                                (2, reg(2)),
                                (3, reg(1)),
                                (5, reg(2)),
                                (7, reg(2)),
                            ],
                        ),
                    ],
                ),
            ]),
            &peer(),
        );
        assert!(r.is_empty(), "{:?}", errors(&r));
        // The anonymous set got a name, and lookup refers to it by name (no SET_ID in the dump)
        let r = handle(&ns, &root, &msg(GETSET, NLM_F_DUMP, 0, &[]), &peer());
        let sets = dumped(&r);
        assert_eq!(find(&sets[0], SET_NAME), b"__set0\0");
        assert_eq!(find(&sets[0], SET_KEY_TYPE), be32(12));
        let r = handle(&ns, &root, &msg(GETRULE, NLM_F_DUMP, 1, &[]), &peer());
        let rules = dumped(&r);
        let lookup = exprs(find(&rules[1], RULE_EXPRESSIONS))
            .into_iter()
            .find(|(n, _)| n == b"lookup")
            .unwrap()
            .1;
        let la = crate::route::attrs(&lookup);
        assert_eq!(get_str(&la, LOOKUP_SET), Some(&b"__set0"[..]));
        assert!(get(&la, LOOKUP_SET_ID).is_none());
        // Set elements: one message with the elements, then an empty one and DONE
        let mut p = Vec::new();
        a(&mut p, SET_ELEM_LIST_TABLE, &cstr(b"netavark"));
        a(&mut p, SET_ELEM_LIST_SET, &cstr(b"__set0"));
        let r = handle(&ns, &root, &msg(GETSETELEM, NLM_F_DUMP, 1, &p), &peer());
        assert_eq!(r.len(), 2);
        let el = dumped(&r);
        assert_eq!(
            crate::route::attrs(find(&el[0], SET_ELEM_LIST_ELEMENTS)).len(),
            2
        );
        assert!(find(&el[1], SET_ELEM_LIST_ELEMENTS).is_empty());

        // Execution: 8080 on local addresses becomes the container's 80; other addresses and UDP
        // are unchanged
        let local = |x: &[u8]| addr_type(x, |y| y[0] == 127);
        let st = ns.nft.borrow();
        let lo = [127, 0, 0, 1];
        assert_eq!(
            st.nat(&packet(6, &lo, 8080, &local)),
            Outcome::Dnat(vec![10, 89, 0, 2], Some(80))
        );
        assert_eq!(
            st.nat(&packet(6, &[10, 1, 2, 3], 8080, &local)),
            Outcome::Accept
        );
        assert_eq!(st.nat(&packet(17, &lo, 8080, &local)), Outcome::Accept);
        assert_eq!(st.nat(&packet(6, &lo, 8081, &local)), Outcome::Accept);
        drop(st);
        // A set in use cannot be deleted; after deleting the table, nothing is left
        let mut p = Vec::new();
        a(&mut p, SET_TABLE, &cstr(b"netavark"));
        a(&mut p, SET_NAME, &cstr(b"__set0"));
        assert_eq!(
            errors(&handle(
                &ns,
                &root,
                &batch(&[msg(DELSET, 0, 1, &p)]),
                &peer()
            )),
            [Errno::EBUSY.0]
        );
        let mut p = Vec::new();
        a(&mut p, TABLE_NAME, &cstr(b"netavark"));
        assert!(handle(&ns, &root, &batch(&[msg(DELTABLE, 0, 1, &p)]), &peer()).is_empty());
        assert!(ns.nft.borrow().is_empty());
        // Deleting again is ENOENT; DESTROY of something missing still succeeds
        assert_eq!(
            errors(&handle(
                &ns,
                &root,
                &batch(&[msg(DELTABLE, 0, 1, &p)]),
                &peer()
            )),
            [Errno::ENOENT.0]
        );
        assert!(handle(&ns, &root, &batch(&[msg(DESTROYTABLE, 0, 1, &p)]), &peer()).is_empty());
    }

    /// Filter chains: drop and reject on FORWARD by input interface and port, the xt conntrack
    /// match recognizes ESTABLISHED, and the INPUT policy is drop.
    #[test]
    fn filter_chains() {
        let ns = ns();
        let root = Cred::root();
        let reg = |r: u32| be32(r).to_vec();
        let mut br0 = b"br0".to_vec();
        br0.resize(16, 0);
        let dport = |p: u16| [payload(2, 2, 2), cmp_eq(&p.to_be_bytes())];
        let verdict_expr = |code: i32| expr("immediate", &[(1, reg(0)), (2, verdict(code, None))]);
        // xt_conntrack_mtinfo3: match_flags = XT_CONNTRACK_STATE, state_mask = ESTABLISHED|RELATED
        let mut ct = vec![0u8; 168];
        ct[146..148].copy_from_slice(&1u16.to_ne_bytes());
        ct[150..152].copy_from_slice(&6u16.to_ne_bytes());
        let conntrack = expr(
            "match",
            &[(1, cstr(b"conntrack")), (2, be32(3).to_vec()), (3, ct)],
        );
        let mut input = chain_msg(1, b"t", b"INPUT", Some((1, 0, b"filter")));
        // Policy drop (chain_msg writes accept)
        let at = input
            .windows(8)
            .position(|w| w == [8, 0, CHAIN_POLICY as u8, 0, 0, 0, 0, 1])
            .unwrap();
        input[at + 7] = 0;
        let r = handle(
            &ns,
            &root,
            &batch(&[
                table_msg(1, b"t"),
                chain_msg(1, b"t", b"FORWARD", Some((2, 0, b"filter"))),
                input,
                rule_msg(1, b"t", b"FORWARD", &[conntrack, verdict_expr(NF_ACCEPT)]),
                rule_msg(
                    1,
                    b"t",
                    b"FORWARD",
                    &[
                        expr("meta", &[(2, reg(6)), (1, reg(1))]),
                        cmp_eq(&br0),
                        dport(7001)[0].clone(),
                        dport(7001)[1].clone(),
                        verdict_expr(NF_DROP),
                    ],
                ),
                rule_msg(
                    1,
                    b"t",
                    b"FORWARD",
                    &[
                        dport(7002)[0].clone(),
                        dport(7002)[1].clone(),
                        expr("reject", &[(1, be32(1).to_vec())]),
                    ],
                ),
                rule_msg(
                    1,
                    b"t",
                    b"INPUT",
                    &[
                        dport(22)[0].clone(),
                        dport(22)[1].clone(),
                        verdict_expr(NF_ACCEPT),
                    ],
                ),
            ]),
            &peer(),
        );
        assert!(r.is_empty(), "{:?}", errors(&r));
        let unicast = |_: &[u8]| RTN_UNICAST;
        let st = ns.nft.borrow();
        let dst = [10, 81, 0, 3];
        let at = |hook: u32, port: u16, iif: &[u8], ct: u32| {
            let mut p = packet(6, &dst, port, &unicast);
            p.hook = hook;
            p.iif = Some(Iif {
                index: 3,
                name: iif.to_vec(),
                addr: vec![10, 80, 0, 1],
            });
            p.ct_state = ct;
            st.filter(&p)
        };
        assert_eq!(at(2, 7000, b"br0", CT_NEW), Outcome::Accept);
        assert_eq!(at(2, 7001, b"br0", CT_NEW), Outcome::Drop);
        assert_eq!(at(2, 7001, b"br1", CT_NEW), Outcome::Accept);
        assert_eq!(at(2, 7001, b"br0", CT_ESTABLISHED), Outcome::Accept);
        assert_eq!(
            at(2, 7002, b"br1", CT_NEW),
            Outcome::Reject(Errno::ECONNREFUSED.0)
        );
        assert_eq!(at(1, 22, b"br0", CT_NEW), Outcome::Accept);
        assert_eq!(at(1, 80, b"br0", CT_NEW), Outcome::Drop);
        // No filter chains on other hooks
        assert_eq!(at(3, 7001, b"br0", CT_NEW), Outcome::Accept);
        assert!(st.has_filter(2) && st.has_filter(1) && !st.has_filter(0));
        // reject error codes
        assert_eq!(reject_errno(2, 1, false), Errno::ECONNREFUSED.0);
        assert_eq!(reject_errno(0, 1, false), Errno::EHOSTUNREACH.0);
        assert_eq!(reject_errno(0, 0, false), Errno::ENETUNREACH.0);
        assert_eq!(reject_errno(0, 4, true), Errno::ECONNREFUSED.0);
    }

    fn test_set(flags: u32, default_ms: Option<u64>) -> Vec<u8> {
        let mut attrs = Vec::new();
        a(&mut attrs, SET_TABLE, b"t\0");
        a(&mut attrs, SET_NAME, b"s\0");
        a(&mut attrs, SET_FLAGS, &be32(flags));
        a(&mut attrs, SET_KEY_LEN, &be32(1));
        if let Some(ms) = default_ms {
            a(&mut attrs, SET_TIMEOUT, &be64(ms));
        }
        msg(NEWSET, NLM_F_CREATE, 2, &attrs)
    }

    fn element(key: u8, timeout: Option<u64>, expiration: Option<u64>) -> Vec<u8> {
        let mut wire = Vec::new();
        a(&mut wire, SET_ELEM_KEY, &value(&[key]));
        for (ty, ms) in [
            (SET_ELEM_TIMEOUT, timeout),
            (SET_ELEM_EXPIRATION, expiration),
        ] {
            if let Some(ms) = ms {
                a(&mut wire, ty, &be64(ms));
            }
        }
        wire
    }

    fn elements_msg(op: u8, flags: u16, elems: &[Vec<u8>]) -> Vec<u8> {
        let mut attrs = Vec::new();
        if elems.is_empty() {
            a(&mut attrs, SET_ELEM_LIST_TABLE, b"t\0");
            a(&mut attrs, SET_ELEM_LIST_SET, b"s\0");
        } else {
            attrs = encode_elems_attrs(b"t", b"s", elems.iter().map(Vec::as_slice));
        }
        msg(op, flags, 2, &attrs)
    }

    fn expire_initial(ns: &NetNs, key: u8) {
        let mut nft = ns.nft.borrow_mut();
        let elem = nft.tables[0].sets[0]
            .elems
            .get_mut()
            .iter_mut()
            .find(|e| elem_key(&e.wire).as_deref() == Some(&[key]))
            .unwrap();
        assert!(elem.expires.is_some());
        elem.expires = Some(Instant::now());
    }

    fn batch_errors(ns: &NetNs, msgs: &[Vec<u8>]) -> Vec<i32> {
        errors(&handle(ns, &Cred::root(), &batch(msgs), &peer()))
    }

    #[test]
    fn initial_element_timeout_validation() {
        for (flags, ms, errno) in [
            (0, 60000, Errno::EINVAL),
            (
                NFT_SET_TIMEOUT | NFT_SET_ANONYMOUS,
                60000,
                Errno::EOPNOTSUPP,
            ),
            (NFT_SET_TIMEOUT, u64::MAX, Errno::ERANGE),
        ] {
            let errors = batch_errors(&ns(), &[table_msg(2, b"t"), test_set(flags, Some(ms))]);
            assert_eq!(errors, [errno.0]);
        }
        for (flags, default, timeout, expiration, errno) in [
            (0, None, Some(0), None, Errno::EINVAL),
            (0, None, None, Some(1), Errno::EINVAL),
            (NFT_SET_TIMEOUT, None, None, Some(0), Errno::EOPNOTSUPP),
            (
                NFT_SET_TIMEOUT,
                Some(60000),
                Some(0),
                Some(1),
                Errno::EOPNOTSUPP,
            ),
            (
                NFT_SET_TIMEOUT,
                Some(60000),
                None,
                Some(70000),
                Errno::ERANGE,
            ),
            (
                NFT_SET_TIMEOUT,
                None,
                Some(u64::MAX / 1_000_000),
                None,
                Errno::ERANGE,
            ),
        ] {
            let ns = ns();
            let errors = batch_errors(
                &ns,
                &[
                    table_msg(2, b"t"),
                    test_set(flags, default),
                    elements_msg(NEWSETELEM, 0, &[element(1, timeout, expiration)]),
                ],
            );
            assert_eq!(errors, [errno.0]);
            assert!(ns.nft.borrow().tables.is_empty());
        }
    }

    #[test]
    fn initial_element_deadlines_drive_dump_delete_and_reinsertion() {
        let ns = ns();
        let run = |msgs: &[Vec<u8>]| batch_errors(&ns, msgs);
        let elems = [
            element(1, None, None),
            element(2, Some(120000), Some(0)),
            element(3, Some(120000), Some(90000)),
            element(4, Some(0), None),
        ];
        let before = Instant::now();
        assert!(
            run(&[
                table_msg(2, b"t"),
                test_set(NFT_SET_TIMEOUT, Some(60000)),
                elements_msg(NEWSETELEM, 0, &elems)
            ])
            .is_empty()
        );
        let after = Instant::now();
        {
            let mut nft = ns.nft.borrow_mut();
            let set = &mut nft.tables[0].sets[0];
            for (i, ms) in [60000, 120000, 90000].into_iter().enumerate() {
                let deadline = set.elems.get_mut()[i].expires.unwrap();
                let duration = Duration::from_millis(ms);
                assert!((before + duration..=after + duration).contains(&deadline));
            }
            assert!(set.elems.get_mut()[3].expires.is_none());
            // Advance the third member's age without sleeping.
            set.elems.get_mut()[2].expires = Some(after + Duration::from_secs(30));
        }
        let single = |op, flags, key| elements_msg(op, flags, &[element(key, None, None)]);
        assert_eq!(run(&[single(NEWSETELEM, NLM_F_EXCL, 2)]), [Errno::EEXIST.0]);
        expire_initial(&ns, 2);
        let dump = handle(
            &ns,
            &Cred::root(),
            &elements_msg(GETSETELEM, NLM_F_DUMP, &[]),
            &peer(),
        );
        let dump = dumped(&dump);
        let list = crate::route::attrs(find(&dump[0], SET_ELEM_LIST_ELEMENTS));
        assert_eq!(
            list.iter()
                .map(|(_, e)| elem_key(e).unwrap()[0])
                .collect::<Vec<_>>(),
            [1, 3, 4]
        );
        let attrs = crate::route::attrs(list[1].1);
        assert_eq!(get_be64(&attrs, SET_ELEM_TIMEOUT), Some(120000));
        assert_eq!(
            attrs
                .iter()
                .filter(|(t, _)| *t == SET_ELEM_EXPIRATION)
                .count(),
            1
        );
        assert!((1..=30000).contains(&get_be64(&attrs, SET_ELEM_EXPIRATION).unwrap()));
        assert!(get(&crate::route::attrs(list[2].1), SET_ELEM_EXPIRATION).is_none());
        assert!(set_find(&ns.nft.borrow().tables[0].sets[0], &[2]).is_none());
        assert_eq!(run(&[single(DELSETELEM, 0, 2)]), [Errno::ENOENT.0]);
        for flags in [NLM_F_EXCL, 0] {
            assert!(run(&[single(NEWSETELEM, flags, 2)]).is_empty());
            assert!(set_find(&ns.nft.borrow().tables[0].sets[0], &[2]).is_some());
            expire_initial(&ns, 2);
        }
    }

    fn interval_end(key: u8) -> Vec<u8> {
        let mut end = element(key, None, None);
        a(&mut end, SET_ELEM_FLAGS, &be32(NFT_SET_ELEM_INTERVAL_END));
        end
    }

    fn interval_namespace() -> NetNs {
        let ns = ns();
        let setup = batch(&[
            table_msg(2, b"t"),
            test_set(NFT_SET_INTERVAL | NFT_SET_TIMEOUT, Some(60000)),
        ]);
        assert!(handle(&ns, &Cred::root(), &setup, &peer()).is_empty());
        ns
    }

    fn add_endpoints(ns: &NetNs, elems: &[Vec<u8>]) {
        let add = elements_msg(NEWSETELEM, NLM_F_EXCL, elems);
        assert!(handle(ns, &Cred::root(), &batch(&[add]), &peer()).is_empty());
    }

    fn advance_initial_time(ns: &NetNs, elapsed: Duration) {
        for elem in ns.nft.borrow_mut().tables[0].sets[0].elems.get_mut() {
            if let Some(deadline) = &mut elem.expires {
                *deadline -= elapsed;
            }
        }
    }

    // Keep the wire order and distinguish records at a shared key.
    fn dumped_endpoints(ns: &NetNs) -> Vec<(u8, u32, bool)> {
        let get_elems = elements_msg(GETSETELEM, NLM_F_DUMP, &[]);
        let replies = handle(ns, &Cred::root(), &get_elems, &peer());
        assert!(errors(&replies).is_empty());
        let mut endpoints = Vec::new();
        for attrs in dumped(&replies) {
            for (_, elem) in crate::route::attrs(find(&attrs, SET_ELEM_LIST_ELEMENTS)) {
                let timed = get(&crate::route::attrs(elem), SET_ELEM_EXPIRATION).is_some();
                endpoints.push((elem_key(elem).unwrap()[0], elem_flags(elem), timed));
            }
        }
        endpoints
    }

    fn interval_lookup(ns: &NetNs, key: u8) -> Option<u8> {
        let wire = set_find(&ns.nft.borrow().tables[0].sets[0], &[key])?;
        Some(elem_key(&wire).unwrap()[0])
    }

    #[test]
    fn expired_endpoints_allow_exclusive_reinsertion_in_either_order() {
        for end_first in [false, true] {
            for split in [false, true] {
                let ns = interval_namespace();
                let mut pair = [element(30, None, None), interval_end(40)];
                let mut expected = [(30, 0, true), (40, NFT_SET_ELEM_INTERVAL_END, false)];
                if end_first {
                    pair.reverse();
                    expected.reverse();
                }
                if split {
                    for elem in &pair {
                        add_endpoints(&ns, std::slice::from_ref(elem));
                    }
                } else {
                    add_endpoints(&ns, &pair);
                }
                assert_eq!(dumped_endpoints(&ns), expected);
                advance_initial_time(&ns, Duration::from_secs(61));
                assert!(dumped_endpoints(&ns).is_empty());
                add_endpoints(&ns, &pair);
                assert_eq!(dumped_endpoints(&ns), expected);
            }
        }
    }

    #[test]
    fn expired_endpoints_are_silent_on_drain() {
        for op in [DELSETELEM, DESTROYSETELEM] {
            let ns = interval_namespace();
            add_endpoints(&ns, &[element(30, None, None), interval_end(40)]);
            advance_initial_time(&ns, Duration::from_secs(61));
            let drain = batch(&[elements_msg(op, NLM_F_ECHO | NLM_F_ACK, &[])]);
            let result = handle_with_notes(&ns, &Cred::root(), &drain, &peer());
            assert!(result.notes.is_empty());
            assert_eq!(errors(&drain_items(result.replies, DUMP_CHUNK)), [0]);
        }
    }

    #[test]
    fn expired_endpoints_do_not_split_later_intervals() {
        for shared in [false, true] {
            let ns = interval_namespace();
            add_endpoints(&ns, &[element(30, None, None), interval_end(40)]);
            advance_initial_time(&ns, Duration::from_secs(61));
            let mut replacement = vec![element(20, None, None), interval_end(50)];
            if shared {
                replacement.extend([element(40, None, None), interval_end(40)]);
            }
            add_endpoints(&ns, &replacement);
            let second = if shared { 40 } else { 20 };
            assert_eq!(
                [19, 20, 35, 40, 45, 50].map(|key| interval_lookup(&ns, key)),
                [None, Some(20), Some(20), Some(second), Some(second), None]
            );
        }
    }

    #[test]
    fn aborted_start_deletion_preserves_interval_deadline() {
        let ns = interval_namespace();
        add_endpoints(&ns, &[element(30, None, None), interval_end(40)]);
        let run = |msgs: &[Vec<u8>]| batch_errors(&ns, msgs);
        let delete = elements_msg(DELSETELEM, 0, &[element(30, None, None)]);
        let duplicate = elements_msg(NEWSETELEM, NLM_F_EXCL, &[interval_end(40)]);
        assert_eq!(run(&[delete.clone(), duplicate]), [Errno::EEXIST.0]);
        assert_eq!(interval_lookup(&ns, 35), Some(30));
        advance_initial_time(&ns, Duration::from_secs(61));
        assert!(dumped_endpoints(&ns).is_empty());

        add_endpoints(&ns, &[element(30, None, None), interval_end(40)]);
        assert!(run(&[delete]).is_empty());
        advance_initial_time(&ns, Duration::from_secs(61));
        assert_eq!(
            dumped_endpoints(&ns),
            [(40, NFT_SET_ELEM_INTERVAL_END, false)]
        );
    }

    #[test]
    fn dynset_removal_or_promotion_unpairs_the_initial_end() {
        for op in [0, 2] {
            let ns = interval_namespace();
            add_endpoints(&ns, &[element(30, None, None), interval_end(40)]);
            let nft = ns.nft.borrow();
            let table = &nft.tables[0];
            let packet = packet(IPPROTO_TCP, &[127, 0, 0, 1], 80, &|_| RTN_LOCAL);
            let mut eval = nft.eval(&packet, &[], &[], 0);
            assert!(eval.store(1, &[30]));
            assert!(eval.dynset(table, &[(1, b"s\0"), (4, &be32(1)), (3, &be32(op))]));
            let elems = table.sets[0].elems.borrow();
            assert_eq!(elems.len(), 1);
            assert_eq!(elem_key(&elems[0].wire), Some(vec![40]));
            assert!(elems[0].expires.is_none());
        }
    }

    #[test]
    fn shared_boundary_endpoints_expire_with_their_own_start() {
        const END: u32 = NFT_SET_ELEM_INTERVAL_END;
        for timed_first in [false, true] {
            let ns = interval_namespace();
            let (left, right) = if timed_first { (60000, 0) } else { (0, 60000) };
            // The closed interval inside [10, 20) must not lend its deadline to 20(END).
            let mut closed = element(12, Some(right), None);
            a(&mut closed, SET_ELEM_KEY_END, &value(&[13]));
            add_endpoints(
                &ns,
                &[
                    interval_end(0),
                    element(20, Some(right), None),
                    interval_end(30),
                    closed,
                    element(10, Some(left), None),
                    interval_end(20),
                ],
            );
            advance_initial_time(&ns, Duration::from_secs(61));
            let lookup = [15, 20, 25, 30].map(|key| interval_lookup(&ns, key));
            if timed_first {
                assert_eq!(
                    dumped_endpoints(&ns),
                    [
                        (0, END, false),
                        (20, 0, false),
                        (30, END, false),
                        (12, 0, false)
                    ]
                );
                assert_eq!(lookup, [None, Some(20), Some(20), None]);
            } else {
                assert_eq!(
                    dumped_endpoints(&ns),
                    [(0, END, false), (10, 0, false), (20, END, false)]
                );
                assert_eq!(lookup, [Some(10), None, None, None]);
            }
        }
    }

    #[test]
    fn expired_verdict_map_intervals_release_chain_references() {
        let ns = ns();
        let run = |msgs: &[Vec<u8>]| batch_errors(&ns, msgs);
        let mut range = element(10, None, None);
        a(&mut range, SET_ELEM_KEY_END, &value(&[20]));
        a(
            &mut range,
            SET_ELEM_DATA,
            &verdict(NFT_JUMP, Some(b"target")),
        );
        let end = interval_end(40);
        assert!(
            run(&[
                table_msg(2, b"t"),
                chain_msg(2, b"t", b"target", None),
                test_set(NFT_SET_TIMEOUT | NFT_SET_INTERVAL | 8, Some(60000)),
                elements_msg(
                    NEWSETELEM,
                    0,
                    &[range, element(30, None, None), end.clone()]
                )
            ])
            .is_empty()
        );
        for kind in [SET_ELEM_TIMEOUT, SET_ELEM_EXPIRATION] {
            let mut invalid = end.clone();
            a(&mut invalid, kind, &be64(60000));
            assert_eq!(
                run(&[elements_msg(NEWSETELEM, 0, &[invalid])]),
                [Errno::EINVAL.0]
            );
        }
        let mut chain = Vec::new();
        a(&mut chain, CHAIN_TABLE, b"t\0");
        a(&mut chain, CHAIN_NAME, b"target\0");
        let uses = || {
            let reply = dumped(&handle(
                &ns,
                &Cred::root(),
                &msg(GETCHAIN, 0, 2, &chain),
                &peer(),
            ));
            u32::from_be_bytes(find(&reply[0], CHAIN_USE).try_into().unwrap())
        };
        let lookup = |k| set_find(&ns.nft.borrow().tables[0].sets[0], &[k]);
        assert_eq!(
            verdict_chain(&lookup(15).unwrap(), SET_ELEM_DATA),
            Some(&b"target"[..])
        );
        assert!(lookup(39).is_some() && lookup(40).is_none());
        {
            let nft = ns.nft.borrow();
            let elems = nft.tables[0].sets[0].elems.borrow();
            assert!(elems[1].expires.is_some());
            assert_eq!(elems[2].expires, elems[1].expires);
        }
        assert_eq!(uses(), 1);
        assert_eq!(run(&[msg(DELCHAIN, 0, 2, &chain)]), [Errno::EBUSY.0]);
        advance_initial_time(&ns, Duration::from_secs(61));
        assert!(lookup(15).is_none() && lookup(39).is_none());
        assert_eq!(uses(), 0);
        assert!(run(&[msg(DELCHAIN, 0, 2, &chain)]).is_empty());
    }

    #[test]
    fn destroy_set_elements_preserves_order_and_skips_absent_members() {
        let ns = ns();
        let run = |msgs: &[Vec<u8>]| handle_with_notes(&ns, &Cred::root(), &batch(msgs), &peer());
        let key = |k| element(k, None, None);
        let mut stale = key(2);
        a(&mut stale, SET_ELEM_DATA, &value(&[99]));
        let seeded = run(&[
            table_msg(2, b"t"),
            test_set(NFT_SET_TIMEOUT, Some(60000)),
            elements_msg(NEWSETELEM, 0, &[key(1), stale, key(3), key(4), key(5)]),
        ]);
        assert!(seeded.replies.is_empty());
        expire_initial(&ns, 2);
        {
            let nft = ns.nft.borrow();
            let table = &nft.tables[0];
            let packet = packet(IPPROTO_TCP, &[127, 0, 0, 1], 80, &|_| RTN_LOCAL);
            let set = &table.sets[0];
            let deadline = set.elems.borrow()[set.initial_index(&[5], 0).unwrap()]
                .expires
                .unwrap();
            let mut eval = nft.eval(&packet, &[], &[], 0);
            for k in [2, 5] {
                assert!(eval.store(1, &[k]));
                assert!(eval.dynset(table, &[(1, b"s\0"), (4, &be32(1))]));
            }
            // Expired key 2 was recreated. Key 5 was promoted with its deadline.
            let dynamic = set.dynamic.borrow();
            assert!(
                get(
                    &crate::route::attrs(&dynamic[&[2][..]].elem.wire),
                    SET_ELEM_DATA
                )
                .is_none()
            );
            assert_eq!(dynamic[&[5][..]].elem.expires, Some(deadline));
        }
        expire_initial(&ns, 3);
        let keys = [1, 9, 9, 3, 1, 2, 2].map(key);
        let start = generation(&ns);
        let fail = run(&[elements_msg(DELSETELEM, NLM_F_ECHO, &keys)]);
        assert_eq!(
            errors(&drain_items(fail.replies, DUMP_CHUNK)),
            [Errno::ENOENT.0]
        );
        assert!(fail.notes.is_empty());
        assert_eq!(generation(&ns), start);

        let destroy = |elems: &[Vec<u8>], expected: &[u8]| {
            let request = elements_msg(DESTROYSETELEM, NLM_F_ACK | NLM_F_ECHO, elems);
            let result = run(std::slice::from_ref(&request));
            let replies = drain_items(result.replies, DUMP_CHUNK);
            let (echoes, acks) = replies.split_at(result.notes.len());
            assert_batch_acks(acks, &[(&request, 0)]);
            assert_eq!(echoes.len(), expected.len() + 1);
            for (echo, note) in echoes.iter().zip(&result.notes) {
                assert!(note.echo);
                assert_eq!(echo, &note.msg);
            }
            assert_eq!(parse(echoes.last().unwrap()).msg, NEWGEN);
            for (echo, key) in echoes.iter().zip(expected) {
                let r = parse(echo);
                assert_eq!(r.msg, DELSETELEM);
                let list = crate::route::attrs(get(&r.attrs, SET_ELEM_LIST_ELEMENTS).unwrap());
                assert_eq!(list.len(), 1);
                assert_eq!(elem_key(list[0].1), Some(vec![*key]));
            }
        };
        destroy(&keys, &[1, 2]);
        assert_eq!(generation(&ns), start + 1);
        assert!(
            run(&[elements_msg(NEWSETELEM, 0, &[key(6)])])
                .replies
                .is_empty()
        );
        expire_initial(&ns, 6);
        // The drain skips 6 and emits the live initial and dynamic keys.
        destroy(&[], &[4, 5]);
        for (table, set) in [(&b"absent"[..], &b"s"[..]), (b"t", b"absent"), (b"t", b"s")] {
            let attrs = encode_elems_attrs(table, set, [&key(9)[..]]);
            let before = generation(&ns);
            let result = run(&[msg(DESTROYSETELEM, NLM_F_ACK | NLM_F_ECHO, 2, &attrs)]);
            assert_eq!(errors(&drain_items(result.replies, DUMP_CHUNK)), [0]);
            assert!(result.notes.is_empty());
            assert_eq!(generation(&ns), before + 1);
        }
    }

    /// Interval sets: sorted endpoints, with end elements carrying NFT_SET_ELEM_INTERVAL_END;
    /// those with KEY_END are closed intervals.
    #[test]
    fn interval_sets() {
        let elem = |k: &[u8], end: bool, key_end: Option<&[u8]>| {
            let mut e = Vec::new();
            a(&mut e, SET_ELEM_KEY, &value(k));
            if let Some(x) = key_end {
                a(&mut e, SET_ELEM_KEY_END, &value(x));
            }
            if end {
                a(&mut e, SET_ELEM_FLAGS, &be32(NFT_SET_ELEM_INTERVAL_END));
            }
            SetElement {
                wire: e,
                expires: None,
            }
        };
        let mut s = Set {
            name: b"s".to_vec(),
            handle: 1,
            flags: NFT_SET_INTERVAL,
            key_len: 2,
            id: None,
            other: Vec::new(),
            // 80-89, 100-100 (an end is the next value, exclusive)
            dynamic: Default::default(),
            elems: vec![
                elem(&[0, 80], false, None),
                elem(&[0, 90], true, None),
                elem(&[0, 100], false, None),
                elem(&[0, 101], true, None),
            ]
            .into(),
        };
        let hit = |s: &Set, p: u16| set_find(s, &p.to_be_bytes()).is_some();
        assert!(!hit(&s, 79));
        assert!(hit(&s, 80) && hit(&s, 89));
        assert!(!hit(&s, 90) && !hit(&s, 99));
        assert!(hit(&s, 100) && !hit(&s, 101));
        *s.elems.get_mut() = vec![elem(&[0, 10], false, Some(&[0, 20]))];
        assert!(hit(&s, 10) && hit(&s, 20) && !hit(&s, 21));
        s.flags = 0;
        assert!(hit(&s, 10) && !hit(&s, 11));
    }

    #[test]
    fn verdict_map_refs_rule_replace_chain_rename_and_nonrec_deltable() {
        let ns = ns();
        let root = Cred::root();
        let run = |msgs: &[Vec<u8>]| errors(&handle(&ns, &root, &batch(msgs), &peer()));
        let chain_ref = |name: &[u8]| {
            let mut p = Vec::new();
            a(&mut p, CHAIN_TABLE, &cstr(b"t"));
            a(&mut p, CHAIN_NAME, &cstr(name));
            p
        };
        let get_chain = |name: &[u8]| {
            dumped(&handle(
                &ns,
                &root,
                &msg(GETCHAIN, 0, 1, &chain_ref(name)),
                &peer(),
            ))
        };
        let first_rule_handle = || {
            let rules = dumped(&handle(
                &ns,
                &root,
                &msg(GETRULE, NLM_F_DUMP, 1, &[]),
                &peer(),
            ));
            u64::from_be_bytes(find(&rules[0], RULE_HANDLE).try_into().unwrap())
        };

        // Create table t, chains c1 and target, verdict map vm pointing at target, and a jump rule
        let mut set_p = Vec::new();
        a(&mut set_p, SET_TABLE, &cstr(b"t"));
        a(&mut set_p, SET_NAME, &cstr(b"vm"));
        a(&mut set_p, SET_FLAGS, &be32(0x08)); // NFT_SET_MAP
        a(&mut set_p, SET_KEY_LEN, &be32(2));
        a(&mut set_p, SET_DATA_TYPE, &be32(0xffff_ff00)); // NFT_DATA_VERDICT

        let mut elem = Vec::new();
        a(&mut elem, SET_ELEM_KEY, &value(&80u16.to_be_bytes()));
        a(
            &mut elem,
            SET_ELEM_DATA,
            &verdict(NFT_JUMP, Some(b"target")),
        );
        let mut elems = Vec::new();
        a(&mut elems, LIST_ELEM, &elem);
        let mut el_p = Vec::new();
        a(&mut el_p, SET_ELEM_LIST_TABLE, &cstr(b"t"));
        a(&mut el_p, SET_ELEM_LIST_SET, &cstr(b"vm"));
        a(&mut el_p, SET_ELEM_LIST_ELEMENTS, &elems);

        assert!(
            run(&[
                table_msg(1, b"t"),
                chain_msg(1, b"t", b"c1", None),
                chain_msg(1, b"t", b"target", None),
                msg(NEWSET, NLM_F_CREATE, 1, &set_p),
                msg(NEWSETELEM, NLM_F_CREATE, 1, &el_p),
                rule_msg(1, b"t", b"c1", &[jump(b"target")]),
            ])
            .is_empty()
        );

        // target has 2 uses (1 rule jump + 1 verdict map element); deleting it fails with EBUSY
        assert_eq!(
            run(&[msg(DELCHAIN, 0, 1, &chain_ref(b"target"))]),
            [Errno::EBUSY.0]
        );
        let c_get = get_chain(b"target");
        assert_eq!(find(&c_get[0], CHAIN_USE), be32(2));
        let target_handle = u64::from_be_bytes(find(&c_get[0], CHAIN_HANDLE).try_into().unwrap());

        // Rename target -> renamed by handle; collision with c1 fails with EEXIST
        let rename_msg = |to: &[u8]| {
            let mut p = Vec::new();
            a(&mut p, CHAIN_TABLE, &cstr(b"t"));
            a(&mut p, CHAIN_HANDLE, &be64(target_handle));
            a(&mut p, CHAIN_NAME, &cstr(to));
            msg(NEWCHAIN, 0, 1, &p)
        };
        assert_eq!(run(&[rename_msg(b"c1")]), [Errno::EEXIST.0]);
        assert!(run(&[rename_msg(b"renamed")]).is_empty());

        // Both rule jump and verdict map still reference renamed -> EBUSY
        assert_eq!(find(&get_chain(b"renamed")[0], CHAIN_USE), be32(2));
        assert_eq!(
            run(&[msg(DELCHAIN, 0, 1, &chain_ref(b"renamed"))]),
            [Errno::EBUSY.0]
        );

        // Replacing the rule in c1 preserves its handle and drops its jump to renamed
        let orig_h = first_rule_handle();
        let mut rep = Vec::new();
        a(&mut rep, RULE_TABLE, &cstr(b"t"));
        a(&mut rep, RULE_CHAIN, &cstr(b"c1"));
        a(&mut rep, RULE_HANDLE, &be64(orig_h));
        assert!(run(&[msg(NEWRULE, NLM_F_REPLACE, 1, &rep)]).is_empty());
        assert_eq!(first_rule_handle(), orig_h);

        // renamed is still held solely by the verdict map -> still EBUSY
        assert_eq!(find(&get_chain(b"renamed")[0], CHAIN_USE), be32(1));
        assert_eq!(
            run(&[msg(DELCHAIN, 0, 1, &chain_ref(b"renamed"))]),
            [Errno::EBUSY.0]
        );

        // DELTABLE with NLM_F_NONREC fails with EBUSY while chains/sets exist
        let mut del_t = Vec::new();
        a(&mut del_t, TABLE_NAME, &cstr(b"t"));
        assert_eq!(
            run(&[msg(DELTABLE, NLM_F_NONREC, 1, &del_t)]),
            [Errno::EBUSY.0]
        );

        // Removing the set frees renamed; once empty, DELTABLE | NLM_F_NONREC succeeds
        let mut del_s = Vec::new();
        a(&mut del_s, SET_TABLE, &cstr(b"t"));
        a(&mut del_s, SET_NAME, &cstr(b"vm"));
        assert!(
            run(&[
                msg(DELSET, 0, 1, &del_s),
                msg(DELCHAIN, 0, 1, &chain_ref(b"renamed")),
                msg(DELCHAIN, 0, 1, &chain_ref(b"c1")),
                msg(DELTABLE, NLM_F_NONREC, 1, &del_t),
            ])
            .is_empty()
        );
        assert!(ns.nft.borrow().is_empty());
    }

    #[test]
    fn large_set_element_dump_chunks_across_small_and_standard_buffers() {
        let ns = ns();
        let root = Cred::root();
        let run = |msgs: &[Vec<u8>]| errors(&handle(&ns, &root, &batch(msgs), &peer()));

        // Create table + set with 4-byte IPv4 keys, plus an empty set
        let mk_set = |name: &[u8]| {
            let mut p = Vec::new();
            a(&mut p, SET_TABLE, &cstr(b"t"));
            a(&mut p, SET_NAME, &cstr(name));
            a(&mut p, SET_KEY_LEN, &be32(4));
            msg(NEWSET, NLM_F_CREATE, 2, &p)
        };
        assert!(run(&[table_msg(2, b"t"), mk_set(b"big"), mk_set(b"empty")]).is_empty());

        // Insert 600 distinct 4-byte elements in batches of 100
        let total_elems: u32 = 600;
        for base in (0..total_elems).step_by(100) {
            let mut elems = Vec::new();
            for i in base..(base + 100) {
                let key = [10, ((i >> 8) & 0xff) as u8, (i & 0xff) as u8, 1];
                let mut e = Vec::new();
                a(&mut e, SET_ELEM_KEY, &value(&key));
                a(&mut elems, LIST_ELEM, &e);
            }
            let mut p = Vec::new();
            a(&mut p, SET_ELEM_LIST_TABLE, &cstr(b"t"));
            a(&mut p, SET_ELEM_LIST_SET, &cstr(b"big"));
            a(&mut p, SET_ELEM_LIST_ELEMENTS, &elems);
            assert!(run(&[msg(NEWSETELEM, NLM_F_CREATE, 2, &p)]).is_empty());
        }

        let mut req_p = Vec::new();
        a(&mut req_p, SET_ELEM_LIST_TABLE, &cstr(b"t"));
        a(&mut req_p, SET_ELEM_LIST_SET, &cstr(b"big"));
        let req = msg(GETSETELEM, NLM_F_DUMP, 2, &req_p);

        for max in [512usize, 1024, 4096, 16384] {
            let dgrams = drain_items(super::handle(&ns, &root, &req, &peer()), max);
            assert!(
                dgrams.len() > 2,
                "max={max} must chunk across multiple datagrams"
            );
            for d in &dgrams {
                assert!(
                    d.len() <= max.min(DUMP_CHUNK),
                    "max={max} produced {}-byte datagram",
                    d.len()
                );
            }
            // Final datagram ends with NLMSG_DONE
            let last_msgs = split(dgrams.last().unwrap());
            let last_ty =
                u16::from_le_bytes([last_msgs.last().unwrap()[4], last_msgs.last().unwrap()[5]]);
            assert_eq!(last_ty, NLMSG_DONE);

            let parsed = dumped(&dgrams);
            // At least 2 non-empty NEWSETELEM messages plus the trailing empty NEWSETELEM
            assert!(parsed.len() >= 3, "max={max} parsed={}", parsed.len());
            assert!(find(parsed.last().unwrap(), SET_ELEM_LIST_ELEMENTS).is_empty());

            let mut keys = Vec::new();
            for m in &parsed[..parsed.len() - 1] {
                let list = crate::route::attrs(find(m, SET_ELEM_LIST_ELEMENTS));
                assert!(!list.is_empty());
                for (_, raw_e) in list {
                    let ea = crate::route::attrs(raw_e);
                    let k = crate::route::attrs(get(&ea, SET_ELEM_KEY).unwrap());
                    keys.push(get(&k, DATA_VALUE).unwrap().to_vec());
                }
            }
            let want: Vec<Vec<u8>> = (0..total_elems)
                .map(|i| vec![10, ((i >> 8) & 0xff) as u8, (i & 0xff) as u8, 1])
                .collect();
            assert_eq!(keys, want, "max={max}");
        }

        // MSG_PEEK / max=0 probe on SetElemDump preserves every element
        let mut items = super::handle(&ns, &root, &req, &peer());
        assert_eq!(items.len(), 1);
        let NetlinkItem::Dump(mut dump) = items.pop().unwrap() else {
            panic!("expected resumable dump");
        };
        let p0 = dump.next_datagram(0, true).unwrap();
        let p0_again = dump.next_datagram(0, true).unwrap();
        assert_eq!(p0, p0_again);
        let first_read = dump.next_datagram(p0.len(), false).unwrap();
        assert_eq!(first_read, p0);
        let mut all = vec![first_read];
        while let Some(d) = dump.next_datagram(512, false) {
            assert!(d.len() <= 512);
            all.push(d);
        }
        assert!(dump.is_empty());
        assert_eq!(dump.remaining_bytes(), 0);
        let total_got: usize = dumped(&all)
            .iter()
            .map(|m| crate::route::attrs(find(m, SET_ELEM_LIST_ELEMENTS)).len())
            .sum();
        assert_eq!(total_got, total_elems as usize);

        // Empty set dump: fits in 1 datagram normally, splits into [empty NEWSETELEM] + [DONE]
        // when buffer is too small for both together.
        let mut empty_p = Vec::new();
        a(&mut empty_p, SET_ELEM_LIST_TABLE, &cstr(b"t"));
        a(&mut empty_p, SET_ELEM_LIST_SET, &cstr(b"empty"));
        let empty_req = msg(GETSETELEM, NLM_F_DUMP, 2, &empty_p);
        let normal = drain_items(super::handle(&ns, &root, &empty_req, &peer()), 4096);
        assert_eq!(normal.len(), 1);
        assert_eq!(split(&normal[0]).len(), 2);
        let empty_msg_len = split(&normal[0])[0].len();
        let tiny = drain_items(
            super::handle(&ns, &root, &empty_req, &peer()),
            empty_msg_len,
        );
        assert_eq!(tiny.len(), 2);
        assert_eq!(tiny[0].len(), empty_msg_len);
        assert_eq!(u16::from_le_bytes([tiny[1][4], tiny[1][5]]), NLMSG_DONE);
    }

    /// PREROUTING filter chains ordered before the matching DNAT chain see the pre-DNAT
    /// destination (IP, port, `fib daddr type`), while chains ordered after DNAT see the
    /// post-DNAT destination (with `original_dst` preserved); `meta mark set` carries across
    /// both halves and into the returned mark.
    #[test]
    fn prerouting_filter_priority_splits_around_dnat() {
        let root = Cred::root();
        let pre_ip = [10, 80, 0, 1];
        let post_ip = [10, 81, 0, 3];
        let addr_type = |a: &[u8]| if a == pre_ip { RTN_LOCAL } else { RTN_UNICAST };
        let nat_rule = [&daddr(pre_ip)[..], &dport(8080), &dnat_to(post_ip, 80)].concat();

        // 1. Default dstnat (-100): raw (-300) sees pre-DNAT, filter (0) sees post-DNAT, and
        //    mark set at -300 carries into priority 0 and out of filter_prerouting.
        let ns1 = ns();
        let r = handle(
            &ns1,
            &root,
            &batch(&[
                table_msg(2, b"t"),
                chain_msg(2, b"t", b"raw", Some((HOOK_PRE_ROUTING, -300, b"filter"))),
                chain_msg(2, b"t", b"nat", Some((HOOK_PRE_ROUTING, -100, b"nat"))),
                chain_msg(2, b"t", b"post", Some((HOOK_PRE_ROUTING, 0, b"filter"))),
                rule_msg(
                    2,
                    b"t",
                    b"raw",
                    &[&daddr(pre_ip)[..], &dport(8080), &set_mark(0x42)].concat(),
                ),
                rule_msg(2, b"t", b"nat", &nat_rule),
                rule_msg(
                    2,
                    b"t",
                    b"post",
                    &[&dport(8080)[..], &[drop_expr()]].concat(),
                ),
                rule_msg(
                    2,
                    b"t",
                    b"post",
                    &[
                        &match_mark(0x42)[..],
                        &daddr(post_ip),
                        &dport(80),
                        &[reject_rst()],
                    ]
                    .concat(),
                ),
            ]),
            &peer(),
        );
        assert!(r.is_empty(), "{:?}", errors(&r));

        let st = ns1.nft.borrow();
        let mut pre = packet(IPPROTO_TCP, &pre_ip, 8080, &addr_type);
        pre.hook = HOOK_PRE_ROUTING;
        assert_eq!(st.nat(&pre), Outcome::Dnat(post_ip.to_vec(), Some(80)));

        let mut post = packet(IPPROTO_TCP, &post_ip, 80, &addr_type);
        post.hook = HOOK_PRE_ROUTING;
        post.original_dst = &pre_ip;
        // Post-DNAT chain at 0 must NOT match pre-DNAT port 8080 (so not Drop), and MUST match
        // mark 0x42 + post-DNAT 10.81.0.3:80 (Reject ECONNREFUSED).
        assert_eq!(
            st.filter_prerouting(&pre, &post, true),
            (Outcome::Reject(Errno::ECONNREFUSED.0), 0x42)
        );

        // 2. Boundary around NF_IP_PRI_NAT_DST (-100): -101 sees pre-DNAT (8080) while -100 sees
        //    post-DNAT (80), matching Linux regardless of the nat chain's declared priority.
        let ns2 = ns();
        let r = handle(
            &ns2,
            &root,
            &batch(&[
                table_msg(2, b"t"),
                chain_msg(
                    2,
                    b"t",
                    b"f_m101",
                    Some((HOOK_PRE_ROUTING, -101, b"filter")),
                ),
                chain_msg(
                    2,
                    b"t",
                    b"f_m100",
                    Some((HOOK_PRE_ROUTING, -100, b"filter")),
                ),
                chain_msg(2, b"t", b"n50", Some((HOOK_PRE_ROUTING, 50, b"nat"))),
                rule_msg(
                    2,
                    b"t",
                    b"f_m101",
                    &[&dport(80)[..], &[drop_expr()]].concat(),
                ),
                rule_msg(
                    2,
                    b"t",
                    b"f_m101",
                    &[&dport(8080)[..], &set_mark(7)].concat(),
                ),
                rule_msg(
                    2,
                    b"t",
                    b"f_m100",
                    &[&match_mark(7)[..], &dport(80), &[drop_expr()]].concat(),
                ),
                rule_msg(2, b"t", b"n50", &nat_rule),
            ]),
            &peer(),
        );
        assert!(r.is_empty(), "{:?}", errors(&r));
        let st2 = ns2.nft.borrow();
        assert_eq!(st2.nat(&pre), Outcome::Dnat(post_ip.to_vec(), Some(80)));
        // f_m101 (-101 < -100) sees 8080 (does not drop on 80, sets mark 7), then f_m100 (-100)
        // sees mark 7 + post-DNAT port 80 and drops.
        assert_eq!(st2.filter_prerouting(&pre, &post, true), (Outcome::Drop, 7));
        // Without DNAT (dnated == false), f_m101 sees post (port 80) and drops immediately before
        // setting mark 7.
        assert_eq!(
            st2.filter_prerouting(&pre, &post, false),
            (Outcome::Drop, 0)
        );
    }

    /// `NLM_F_ECHO` replies, `NFNLGRP_NFTABLES` multicast notifications, and `NFT_MSG_NEWGEN`:
    /// - Committed batches emit echoes (ordered before `NLMSG_ERROR` acks) and multicast notes
    ///   carrying `res_id = generation` and trailing `NFT_MSG_NEWGEN` (`GEN_ID`, `PROC_PID`,
    ///   `PROC_NAME`).
    /// - Replace emits `DELRULE` + `NEWRULE`; set element adds/deletes/flushes emit per-element
    ///   notifications; chain/table/ruleset flushes cascade `DELRULE` -> `DELSET` -> `DELCHAIN` ->
    ///   `DELTABLE`.
    /// - Failed batches roll back cleanly and emit zero echoes, zero monitor notes, and zero
    ///   `NFT_MSG_NEWGEN`.
    /// - `NetlinkSocket::notify_proto` delivers `NFNLGRP_NFTABLES` only to subscribed
    ///   `NETLINK_NETFILTER` sockets.
    #[test]
    fn echo_and_monitor_notifications_follow_linux() {
        let root = Cred::root();
        let ns = ns();
        let p = Peer {
            pid: 77,
            ext_ack: false,
            cap_ack: true,
            proc_pid: 1234,
            comm: b"nft",
        };
        let hdr = |m: &[u8]| {
            let ty = u16::from_le_bytes([m[4], m[5]]);
            let flags = u16::from_le_bytes([m[6], m[7]]);
            let seq = u32::from_le_bytes(m[8..12].try_into().unwrap());
            let pid = u32::from_le_bytes(m[12..16].try_into().unwrap());
            let fam = m.get(16).copied().unwrap_or(0);
            let res_id = m
                .get(18..20)
                .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]));
            (ty, flags, seq, pid, fam, res_id)
        };
        let attrs = |items: &[(u16, &[u8])]| {
            let mut out = Vec::new();
            for &(t, v) in items {
                a(&mut out, t, v);
            }
            out
        };
        let req = |op: u8, flags: u16, seq: u32, fam: u8, body: &[u8]| {
            nfmsg(nft_type(op), NLM_F_REQUEST | flags, seq, 0, fam, 0, body)
        };
        let send = |msgs: &[Vec<u8>]| super::handle_with_notes(&ns, &root, &batch(msgs), &p);
        let ops = |res: &HandleResult| res.notes.iter().map(|n| n.msg[4]).collect::<Vec<_>>();

        // 1. Create table + chain + rule with NLM_F_ECHO | NLM_F_ACK:
        //    echoes + NEWGEN arrive before NLMSG_ERROR acks, with res_id = generation (2).
        let res = send(&[
            req(
                NEWTABLE,
                NLM_F_CREATE | NLM_F_ECHO | NLM_F_ACK,
                10,
                2,
                &attrs(&[(TABLE_NAME, &cstr(b"t"))]),
            ),
            req(
                NEWCHAIN,
                NLM_F_CREATE | NLM_F_ECHO | NLM_F_ACK,
                11,
                2,
                &attrs(&[(CHAIN_TABLE, &cstr(b"t")), (CHAIN_NAME, &cstr(b"c"))]),
            ),
            req(
                NEWRULE,
                NLM_F_CREATE | NLM_F_APPEND | NLM_F_ECHO | NLM_F_ACK,
                12,
                2,
                &attrs(&[(RULE_TABLE, &cstr(b"t")), (RULE_CHAIN, &cstr(b"c"))]),
            ),
        ]);
        let reply_dgrams = drain_items(res.replies, 4096);
        assert_eq!(reply_dgrams.len(), 7); // 3 echoes + NEWGEN + 3 acks
        assert_eq!(res.notes.len(), 4); // NEWTABLE, NEWCHAIN, NEWRULE, NEWGEN
        assert!(res.notes.iter().all(|n| n.echo));
        // Echoes come first, followed by NEWGEN, then NLMSG_ERROR acks.
        assert_eq!(
            hdr(&reply_dgrams[0]),
            (nft_type(NEWTABLE), NLM_F_CREATE, 10, 77, 2, 2)
        );
        assert_eq!(
            hdr(&reply_dgrams[1]),
            (nft_type(NEWCHAIN), NLM_F_CREATE, 11, 77, 2, 2)
        );
        assert_eq!(
            hdr(&reply_dgrams[2]),
            (nft_type(NEWRULE), NLM_F_CREATE | NLM_F_APPEND, 12, 77, 2, 2)
        );
        assert_eq!(hdr(&reply_dgrams[3]), (nft_type(NEWGEN), 0, 10, 77, 0, 2));
        let gen_attrs: Vec<(u16, Vec<u8>)> = crate::route::attrs(&reply_dgrams[3][20..])
            .into_iter()
            .map(|(t, d)| (t, d.to_vec()))
            .collect();
        assert_eq!(find(&gen_attrs, GEN_ID), &be32(2));
        assert_eq!(find(&gen_attrs, GEN_PROC_PID), &be32(1234));
        assert_eq!(find(&gen_attrs, GEN_PROC_NAME), &cstr(b"nft"));
        for (idx, seq) in [(4, 10), (5, 11), (6, 12)] {
            assert_eq!(
                u16::from_le_bytes([reply_dgrams[idx][4], reply_dgrams[idx][5]]),
                NLMSG_ERROR
            );
            assert_eq!(
                u32::from_le_bytes(reply_dgrams[idx][8..12].try_into().unwrap()),
                seq
            );
            assert_eq!(
                i32::from_le_bytes(reply_dgrams[idx][16..20].try_into().unwrap()),
                0
            );
        }

        // 2. Replace rule emits DELRULE + NEWRULE + NEWGEN; without NLM_F_ECHO, replies stay
        //    empty while monitor notes still fire.
        let rep = attrs(&[
            (RULE_TABLE, &cstr(b"t")),
            (RULE_CHAIN, &cstr(b"c")),
            (RULE_HANDLE, &be64(2)),
        ]);
        let res = send(&[req(NEWRULE, NLM_F_REPLACE, 20, 2, &rep)]);
        assert!(res.replies.is_empty());
        assert_eq!(res.notes.len(), 3);
        assert!(res.notes.iter().all(|n| !n.echo));
        assert_eq!(
            hdr(&res.notes[0].msg),
            (nft_type(DELRULE), NLM_F_APPEND, 20, 77, 2, 3)
        );
        assert_eq!(
            hdr(&res.notes[1].msg),
            (nft_type(NEWRULE), NLM_F_APPEND, 20, 77, 2, 3)
        );
        assert_eq!(hdr(&res.notes[2].msg), (nft_type(NEWGEN), 0, 20, 77, 0, 3));

        // 3. Set + elements + flush set + flush ruleset cascade.
        let sp = attrs(&[
            (SET_TABLE, &cstr(b"t")),
            (SET_NAME, &cstr(b"s")),
            (SET_KEY_LEN, &be32(4)),
        ]);
        let elem1 = attrs(&[(SET_ELEM_KEY, &value(&[10, 0, 0, 1]))]);
        let elem2 = attrs(&[(SET_ELEM_KEY, &value(&[10, 0, 0, 2]))]);
        let elist = attrs(&[(LIST_ELEM, &elem1), (LIST_ELEM, &elem2)]);
        let ep = attrs(&[
            (SET_ELEM_LIST_TABLE, &cstr(b"t")),
            (SET_ELEM_LIST_SET, &cstr(b"s")),
            (SET_ELEM_LIST_ELEMENTS, &elist),
        ]);
        let res = send(&[
            req(NEWSET, NLM_F_CREATE | NLM_F_ECHO, 30, 2, &sp),
            req(NEWSETELEM, NLM_F_CREATE | NLM_F_ECHO, 31, 2, &ep),
        ]);
        assert_eq!(ops(&res), [NEWSET, NEWSETELEM, NEWSETELEM, NEWGEN]);
        assert_eq!(drain_items(res.replies, 4096).len(), 4);

        // Flush set emits one DELSETELEM per element + NEWGEN.
        let fp = attrs(&[
            (SET_ELEM_LIST_TABLE, &cstr(b"t")),
            (SET_ELEM_LIST_SET, &cstr(b"s")),
        ]);
        let res = send(&[req(DELSETELEM, 0, 32, 2, &fp)]);
        assert_eq!(ops(&res), [DELSETELEM, DELSETELEM, NEWGEN]);

        // 4. Failed batch emits zero echoes, zero monitor notes, and does not advance generation.
        let gen_before = generation(&ns);
        let res = send(&[
            req(
                NEWTABLE,
                NLM_F_CREATE | NLM_F_ECHO,
                40,
                2,
                &attrs(&[(TABLE_NAME, &cstr(b"t2"))]),
            ),
            req(
                NEWCHAIN,
                NLM_F_CREATE | NLM_F_ECHO,
                41,
                2,
                &attrs(&[(CHAIN_TABLE, &cstr(b"missing")), (CHAIN_NAME, &cstr(b"x"))]),
            ),
        ]);
        assert!(res.notes.is_empty());
        assert_eq!(errors(&drain_items(res.replies, 4096)), [Errno::ENOENT.0]);
        assert_eq!(generation(&ns), gen_before);

        // 5. Flush ruleset cascades DELRULE -> DELSET -> DELCHAIN -> DELTABLE -> NEWGEN.
        let res = send(&[req(DELTABLE, 0, 50, 0, &[])]);
        assert_eq!(ops(&res), [DELRULE, DELSET, DELCHAIN, DELTABLE, NEWGEN]);

        // 6. NetlinkSocket::notify_proto delivers NFNLGRP_NFTABLES only to subscribed
        //    NETLINK_NETFILTER sockets (not NETLINK_ROUTE).
        let mut mon = crate::net::NetlinkSocket::new(crate::net::NETLINK_NETFILTER, 3);
        let mut rtnl = crate::net::NetlinkSocket::new(crate::net::NETLINK_ROUTE, 3);
        mon.groups = Some(1 << (NFNLGRP_NFTABLES - 1));
        rtnl.groups = Some(1 << (NFNLGRP_NFTABLES - 1));
        assert!(!rtnl.notify_proto(
            crate::net::NETLINK_NETFILTER,
            NFNLGRP_NFTABLES,
            &res.notes[0].msg
        ));
        assert!(mon.notify_proto(
            crate::net::NETLINK_NETFILTER,
            NFNLGRP_NFTABLES,
            &res.notes[0].msg
        ));
        assert_eq!(
            mon.dequeue(4096, false),
            Some((res.notes[0].msg.clone(), NFNLGRP_NFTABLES))
        );
    }
}
