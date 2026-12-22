# nftables (kernel/nft) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/nft"`
>
> Last distilled: 2026-12-04 (HEAD = b0e174f1)
>
> Decisions on kernel/nft made before it was split from kernel/netns keep their `kernel/netns` tags and live in `.agents/decisions/kernel/netns.md`: D4, D5, D8–D11 and the nftables half of D13.

## Active

### D1: nftables rulesets and evaluation are separate from packet paths

- **What**: kernel/nft owns nft.rs control-plane batches, rulesets and expression evaluation, while packet paths and hook selection remain in kernel/netns.
- **Why**: The extracted subsystem needs a focused architecture reference with explicit integration boundaries.
- **Tradeoffs**: Pre-split decisions remain in the parent snapshot and related changes may require several maps.
- **Watch out**: The split preserves inherited verification and open issues; it is not a fresh full audit.
- **Source**: 60790c14; 39e55b4b

### D2: Verdict-map targets participate in chain validation and lifetime

- **What**: Validate rule and element verdicts through one parser and count map references when reporting or deleting a chain.
- **Why**: A map can reference a chain without an ordinary jump rule.
- **Tradeoffs**: Removing a referenced chain returns EBUSY.
- **Watch out**: Account for references when modifying elements.
- **Source**: a1fd0beb, 3a90a0ef

### D3: Stateful nft expressions retain state at the Linux ownership boundary

- **What**: Bound xt_recent history and commit changes with the batch, keep dynset state per element and share named hashlimit tables within a family and namespace.
- **Why**: Different rule and element lifetimes must not leak or reset accounting.
- **Tradeoffs**: Stateful expressions require additional bounded storage.
- **Watch out**: Abort a failed transaction without publishing list changes.
- **Source**: f495f2cc, 71790fde

### D4: PREROUTING and conntrack matches use the correct destination

- **What**: Select pre- or post-DNAT addresses around priority −100, retain the packet mark and invert the original-destination match independently.
- **Why**: Rules can intentionally inspect either side of translation.
- **Tradeoffs**: Evaluation carries both addresses across hooks.
- **Watch out**: State-match inversion must not change destination inversion.
- **Source**: f7ddba97, 3db35725

### D5: Large nft set dumps continue at an element boundary

- **What**: Retain a cursor and pack elements to the receive budget, allowing one oversized element to guarantee progress.
- **Why**: A set can exceed one netlink datagram.
- **Tradeoffs**: Receiving the full dump can require repeated reads.
- **Watch out**: Emit the final completion record after the last element.
- **Source**: 9fc6d332

### D6: Committed nftables batches stage `NLM_F_ECHO` replies and `NFNLGRP_NFTABLES` events

- **What**: Batch mutation handlers stage `NftEvent` records through a private `Events` helper (with `HandleResult::reply`), emitting `NLM_F_ECHO` replies before `NLMSG_ERROR` acks, broadcasting committed monitor notifications followed by `NFT_MSG_NEWGEN` (`res_id = generation & 0xffff`), and discarding all staged events on batch failure.
- **Why**: `nft -a`/`nft -e`/`nft -j -e` depend on `NLM_F_ECHO` for kernel-assigned handles and `nft monitor` expects `NFNLGRP_NFTABLES` broadcasts plus `NFT_MSG_NEWGEN`, without duplicating event-staging boilerplate across handlers.
- **Tradeoffs**: Staging events in each mutation handler through `Events` preserves exact Linux 6.1/6.8 replace, element and flush-cascade ordering without post-commit diffing heuristics.
- **Watch out**: Future nftables mutation types such as stateful objects or flowtables must stage matching `NftEvent` records while preserving event order, `NLM_F_*` flags, use-count clearing order and rollback truncation.
- **Source**: e399082a, b15971ac

### D7: Batch boundaries validate requests and return requested acknowledgements

- **What**: Validate the begin header, subsystem and generation before cloning the ruleset, acknowledge a valid begin on request, and require `NLM_F_REQUEST` on every inner message including the end.
- **Why**: Linux 6.12 clients can wait indefinitely if a requested boundary acknowledgement never arrives.
- **Tradeoffs**: Each datagram carries one batch, with messages after its end ignored and a nested begin discarding the batch and its replies.
- **Watch out**: A failed or incomplete batch returns accumulated ACKs and errors without committing, while a successful batch sends echoes including `NEWGEN` before the ACKs and acknowledges the end only if requested.
- **Source**: c8a9ac64

### D8: Table updates preserve persistence and rules recognize inner headers

- **What**: A table can set `PERSIST` at creation and toggle `DORMANT` later, and an `inner` expression ends the current rule on a synthetic packet without a tunnel header.
- **Why**: Linux 6.12 accepts both the persistent-table flag and the tunnel-header expression.
- **Tradeoffs**: Socket-owned tables still lack teardown on close, so requesting `OWNER` alone or with `PERSIST` returns `EOPNOTSUPP`.
- **Watch out**: Omitting flags preserves them without advancing the generation for a no-op update, while changing `PERSIST` or supplying unknown bits returns `EOPNOTSUPP`.
- **Source**: 390d1d60

### D9: Set-element destroy, expiration, and batch framing follow Linux 6.12 rules

- **What**: `Nft::set_elems` handles `ignore_enoent` per element for `DESTROYSETELEM`, initial and dynamic set members share `SetElement { wire, expires }` with expiry pruning and paired `Set::sync_interval_ends` deadlines (without emitting `SET_ELEM_EXPIRATION` on interval ends), and `handle_with_notes`/`batch` select batch mode strictly from the first header while checking `NLM_F_REQUEST` before nested `NFNL_MSG_BATCH_BEGIN`.
- **Why**: Multi-element `DESTROYSETELEM` partially deleted keys while dropping monitor events on `ENOENT`, initial netlink set elements never expired, and batch framing diverged from Linux 6.12 `nfnetlink_rcv`.
- **Tradeoffs**: Dynamic verdict-map `CHAIN_USE`/cycle scans and OUTPUT `meta skuid`/`skgid` creation-credential tracking remain documented technical debt in `.agents/maps/kernel/nft.md`.
- **Watch out**: `Set::sync_interval_ends` assumes canonical endpoint ordering across mutations for `[start, end]`/`[end, start]`, shared boundaries, leading `0(END)` sentinels, closed `KEY_END` ranges, and `dynset` promotion.
- **Source**: 380ff224
