# kernel/dbt-cache Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/dbt-cache.md` for the paired decision history (pre-split decisions are D16–D21 in `.agents/decisions/kernel/mmu.md`).
>
> Verified: 2026-12-21 (full refresh: 16 claims independently verified — 11 confirmed, 5 partial patched, 0 refuted)

## Responsibilities

`kernel/dbt-cache` manages the per-store persistent on-disk Tier 1 DBT template cache (`<store_dir>/dbt-cache/`, sibling of `objects/` outside the guest namespace and store recovery): tracking eligible executable sources per `DbtSpace`, orchestrating off-BKL disk reads, validation, async mapped-template imports, background prewarming, and 24-hour lazy LRU `mtime` refreshes, snapshotting grown or `!from_disk` delta templates in memory both at address-space teardown and during live quiescent or pre-trim windows without pinning `DbtSpace`, hot-swapping large live-published `.dbt` images into `templates.mapped[]` to reclaim `templates.arena` (`RssAnon -> RssFile`), and serializing `flock`-protected merges, atomic temp-file publication, stale-temp cleanup, and budget-capped eviction.

Root: `core/kernel/src/dbt_cache.rs` (implementation and 34 `#[test]` unit/integration tests: 29 isolated subprocess tests and 5 in-process tests).

Outside the module: `Mm`/`CodeGroup` source-eligibility hooks, `Vma::disk_content` capture/invalidation, `DiskLoads`, `Mm::live_disk_persist_snapshot`, and `Mm::drop` teardown (`kernel/mmu`, `kernel/mm`); deferred flush batching in `Unmapped`/`release_unmapped` (`kernel/hostmem`); run-loop `load_disk` orchestration, `Kernel::dbt_quiescent`, and pre-trim `Machine::trim_memory` hook (`kernel/process`); periodic `check_quiescent` polling in `machine::timers` (`kernel/time`); `Machine::start` setup and `Machine::drop` final drain (`kernel/boot`); `Store::dbt_cache_dir` (`kernel/store`); `Executable::ephemeral` tagging for tmpfs and FUSE snapshots (`kernel/exec`, `kernel/vfs`, `kernel/fuse`); binary `.dbt` format, checksum, fingerprint, export, PC merge, anonymous template trim/stats, `from_disk` live marking, and guest-word-verified prewarm (`engine/dbt-cache`, plus `DbtSpace::{reserve_table, cancel_bg_prewarm, seal_startup}` in `engine/dbt`).

## Key types

### Coordinator and handles

- `DbtDiskCache` — per-store `Arc`-shared coordinator (`Kernel::dbt_cache`, `Mm::disk_cache`, `DiskLoads::cache`, `Unmapped::disk_cache`) holding `dir: PathBuf`, `read_only: Arc<AtomicBool>` (latched on `EROFS`/`EACCES`), `tracked: Arc<Mutex<HashMap<usize, SpaceState>>>` (keyed by `Arc::as_ptr(space) as usize`), `pending: Arc<Mutex<PendingQueue>>`, `imported: Arc<Mutex<ImportedTemplates>>`, `writer: Arc<Mutex<()>>`, `live_persist_active: Arc<AtomicBool>`, and `bg_loads: Mutex<Vec<JoinHandle<()>>>` (pruned on spawn and joined in `wait_background_loads`/`Drop`).
- `CacheHandle` — lightweight cloneable bundle of `dir` and `DbtDiskCache`'s inner `Arc` fields (excluding `bg_loads`) passed to background workers so workers never hold `Arc<DbtDiskCache>` and cannot self-join on `Drop`.
- `LivePersistGuard` — RAII drop guard clearing `live_persist_active` when `"appine-dbt-persist"` exits or unwinds.
- `LiveSpaceSnapshot` — `{ pub space: Weak<DbtSpace>, pub regs: DbtRegs, pub sources: Vec<DiskSource> }` snapshot collected under BKL without pinning `DbtSpace` for off-BKL quiescent or pre-trim live export.
- `QuiescentTracker` — `Kernel::dbt_quiescent` rate-based detector (`QuiescentAction::{Idle, Settling, Trigger}`) tracking global `dbt_template_stats().1` stores (`handled_stores`, `last_sample`, `quiet_since`, `next`) to detect 4 s (`QUIESCENT_SETTLE_DURATION`) at `< 500 blocks/s` (`QUIESCENT_MAX_RATE_PER_SEC`) after `>= 256` (`GROWTH_BLOCKS`) new anonymous template stores.

### Keys and load payloads

- `DiskSource` — wraps `pub dbt_source: DbtSource` (`start`, `len`, `id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size]`) alongside `ctime_ns` and `mtime_ns`; exposes `key()`, `group_source()` (plain `ctime_ns` in `id[3]`), `same_file`, `strictly_covers`, and internal `union_hull` and `name`.
- `DiskKey` — `{ dev, ino, base, ctime_ns, mtime_ns, size }` file-base identity (`base = start.wrapping_sub(offset)`) decoupled from per-VMA `start`/`len`/`offset` splits, deriving `<32 lowercase hex>.dbt` filenames via 128-bit FNV-1a over `[dev, ino, base, ctime_ns, mtime_ns, size, regs as u64]`.
- `LoadedImage` — off-BKL read result `{ pub src: DiskSource, payload: LoadedPayload, touch: Option<File>, installed: bool, bg_prewarm: Option<BgPrewarm> }` passing from `read_for_load` through BKL `install_loaded` to off-BKL `finish_load`.
- `LoadedPayload` — `Prewarm(Result<ValidatedDbtCacheImage, DbtCacheImage>)` (`<= 16 MiB`), `Templates(Result<(usize, u64), DbtCacheImage>)` (hit or sync mapped import), `TemplatesAsync { handle: Arc<AsyncTemplateLoad>, entries: usize }` (`> 16 MiB` async mapped import), or `TemplatesAborted` (stale generation or OOM without rejection).
- `BgPrewarm` — deferred off-BKL prewarm action: `WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>)` or `Ready(Weak<DbtSpace>)`.

### Per-space tracking and async deduplication

- `SpaceState` — per-`DbtSpace` tracking `{ attempts: HashMap<DiskKey, Attempt>, relro_prewarmed: HashSet<DiskKey>, warm: bool }`.
- `Attempt` / `AttemptSnapshot` — tracks `installed`, `template_import_gen: Option<u64>`, `rejected: Option<u64>` (`DefaultHasher` digest), `async_import: Option<Arc<AsyncTemplateLoad>>` (resolved non-blockingly via `resolve_async`), and coalesced `[start, end)` `ranges` (`covers`/`record_range`) so covered spans skip redundant probes while disjoint spans still load.
- `ImportedTemplates` / `ImportedEntry` — per-cache deduplication map keyed by `dbt_template_generation()` and `(DiskKey, DbtRegs)` holding `Ready(usize)` or `InFlight { handle: Arc<AsyncTemplateLoad>, entries: usize }`, cleared on generation advance and evicted per key on publish (`Arc::ptr_eq`-guarded on async completion).
- `AsyncTemplateLoad` / `AsyncTemplateState` / `AsyncTemplateOutcome` — leaf-mutex coordinator tracking non-blocking outcome (`Pending | Loaded { entries, generation } | Rejected(u64) | Aborted`) and queued `prewarm: Vec<(Weak<DbtSpace>, DbtSource)>` waiters.

### Persistence queue and batch state

- `PendingQueue` — bounded write queue (`items`, `bytes`; `MAX_PENDING_IMAGES = 32`, `MAX_PENDING_BYTES = 512 MiB` matching `MAX_IMAGE_BYTES = 512 MiB`, permitting the first item on an empty queue), active-writer shadow list (`writing`), and 1024-entry persisted-count LRU (`persisted`, `persisted_seq`; `MAX_PERSISTED_ENTRIES = 1024`) keyed by `(DiskKey, DbtRegs)`.
- `PendingImage` — `{ blocks, name, image, regs, src, rejected, require_base, live_space: Option<Weak<DbtSpace>> }` buffered export payload holding no `Arc<DbtSpace>`.
- `PersistCandidate` — per-`DiskKey` export candidate holding union-hull `src`, normalized disjoint `ranges`, `AttemptSnapshot`, `known`, `require_base`, `grew_new`, `src_blocks`, and `src_new`; evaluates `superseded_by` and single- or multi-range `export`.
- `HotSwapOptions` / `FlushBatch` / `LivePublished` — `HotSwapOptions::PRODUCTION` (`mapped_min_bytes = 16 MiB`, `trim_anon_min_bytes = 4 MiB`); `FlushBatch` holds `(anon_before, stores_before)`, lazy `dir: Option<File>` (`flock`), `published` eviction-exempt set, `to_map` mmapped `> 16 MiB` images pinned under `flock`, and `live_updates`; `WriteOutcome` classifies each job as `Skipped`, `Unchanged { entries, bytes }`, or `Published { entries, bytes }`.

## Public entry points

- `DbtDiskCache`: `new`, `wait_background_loads`, `is_read_only`, `is_live_persist_active`, `record_sources`, `read_for_load`, `install_loaded`, `finish_load`, `prewarm_relro_sources` (`pub(crate)`), `enqueue_persist`, `flush_pending`, `persist_live_spaces_for_trim`, `spawn_live_persist`.
- `DiskSource`: `new`, `group_source`, `same_file`, `strictly_covers`.
- `LoadedImage`: public `src` field verified by `task::load_disk` via `Mm::accepts_disk_load` before `install_loaded`.
- Live persistence and timer helpers (`pub(crate)`): `LiveSpaceSnapshot` (`pub space`, `pub regs`, `pub sources`), `QuiescentTracker::new`, `collect_live_disk_spaces`, `check_quiescent`.

## Data flow / lifecycle

### Initialization and source eligibility

- `Machine::start` sets `Kernel::dbt_cache = Some(Arc::new(DbtDiskCache::new(vfs.store().dbt_cache_dir())))` only when a store `vfs` is present and `options.tier == Tier::Dbt`, without creating or opening `<store_dir>/dbt-cache` until `lock_cache_dir`.
- `Mm::map` captures `content::disk_version` (`(ctime_ns, mtime_ns, size)` outside the 2-second racy window; `None` for `st_nlink == 0`, racy-tracked inodes, `shared`, `fill.is_some()`, `tmpfs.is_some()`) and omits `Vma::disk_content` for `FileSource::Ephemeral` (and `apply_refill_flags` on ephemeral `mremap`).
- `Vma::invalidate_file_version` clears `disk_content` on `file_truncated` / `clip_file_mappings` and `refresh_file_extent`; `Mm::found_group` keeps recently modified (`disk_content.is_some() && content.is_none()`) executables private so verified disk template reuse is preserved.
- `Mm::disk_source` accepts only `!written`, `!WRITE`, executable `PrivateFile` VMAs with `file_id` and `disk_content`, and `Mm::disk_code_sources` (`CoalesceDiskSources`) merges contiguous same-file VMAs such as V8 `mremap(MREMAP_DONTUNMAP)` splits.

### Source registration, carving, and warm-pool filtering

- `Mm::code_space` attaches `Mm::disk_cache` and calls `record_disk_sources(space.block_count() == 0)` on attach, and `Mm::sync_except` calls `record_disk_sources(true)` on `full_exec_check`.
- In `CodeGroup`s, `Mm::record_disk_sources` filters candidates via `group.covers(&src.group_source())`, `CodeGroup::record_disk_sources_covered` drops wider pre-carve spans via `DiskSource::strictly_covers`, and `members > 1` skips locking `DbtDiskCache` when no RWX `PrivateFile` VMA exists and all covered live sources are already in `group.disk_sources`.
- `DbtDiskCache::record_sources(space, live, group_sources, prune, load)` returns empty without locking `tracked` when `live.is_empty() && !prune`, uses a non-inserting `tracked.get_mut` probe when `live.is_empty()`, and otherwise inserts `SpaceState { attempts, relro_prewarmed, warm: !load }` keyed by `Arc::as_ptr(space) as usize`.
- When `prune` is true, `attempts` retains entries with `installed > 0`, `rejected.is_some()`, `async_import.is_some()`, or membership in `live` / `group_sources`.
- When `!load`, `live` spans merge into `Attempt::ranges` and `record_sources` returns empty; when `load` is true, vacant `live` spans are recorded and (if `state.warm` was latched at attach) filtered outside `tracked` by `!space.has_source_blocks(&src.dbt_source)` before `Mm::take_disk_loads` hands `DiskLoads` to `task::load_disk`.

### Off-BKL loading, BKL installation, async import, and lazy LRU refresh

- Off-BKL, `task::load_disk` calls `read_for_load(sources, regs)` (`debug_assert!(!bkl_held())`), which opens `dir` (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, `mode & 0o022 == 0 && uid == geteuid()`) and sets `touch_before` to `now - 24h` (`LRU_TOUCH_INTERVAL`) when `!read_only`.
- For each source, `load_source` checks `imported` at `cur_gen = dbt_template_generation()` (`Templates(Ok)` or `TemplatesAsync` with `touch: None` on hit); on miss, `read_image` opens `<fnv1a-128>.dbt` (`O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, regular file, trusted owner/mode, `160 B..=512 MiB` bounds), maps via `DbtCacheImage::from_trusted_file`, and keeps `touch = Some(file)` iff `mtime <= touch_before`.
- Images `<= 16 MiB` (`PREWARM_MAX_IMAGE_BYTES`) validate off-BKL via `image.validate` into `LoadedPayload::Prewarm`; `> 16 MiB` misses call `imported.begin_async` and spawn `"appine-dbt-load"` running `import_dbt_mapped_templates(..., Some(cur_gen))` only on an uncontested miss (moving `File` ownership to the worker and returning `TemplatesAsync { handle, entries }` with `touch: None`), while concurrent callers reuse the existing `InFlight` handle (or `Ready` entry).
- On `Loaded { entries, generation }`, `"appine-dbt-load"` transitions `AsyncTemplateLoad` to `Loaded`, promotes `InFlight -> Ready` (`Arc::ptr_eq`-checked), and when `entries > 0` updates `pending.persisted`, runs `space.prewarm_mapped_source(..., 80 MiB)` on queued waiters (recording `dkey` in `relro_prewarmed` on `Ok(n > 0)`), and refreshes `touch` `mtime` via `set_times_fd` (latching `read_only` on `EROFS | EACCES`).
- `StaleGeneration` or `OutOfMemory` (or thread spawn failure) transitions `AsyncTemplateLoad` to `Aborted` and removes `InFlight` via `imported.cancel_async`; `Invalid(raw)` hashes raw bytes (`generation(&raw)`), marks `Rejected(digest)`, calls `cancel_async`, and clears `pending.persisted`.
- Under BKL, for each image passing `mm.accepts_disk_load(&pending.space, loaded.src)`, `install_loaded` pre-sizes `space.reserve_table((entries / 4).min(196_608))` for `entries >= 16_384`, attaches `TemplatesAsync` to `attempt.async_import` with non-blocking `resolve_async()`, queues `BgPrewarm::WaitAsync` when `entries > 0` (`loaded.installed = false`), skips `TemplatesAborted`, runs `prewarm_validated_source` for `Prewarm(Ok)`, sets `BgPrewarm::Ready` for `Templates(Ok)`, or records `attempt.rejected` and clears `pending.persisted` on `Err(raw)` (`Ok(n > 0)` sets `loaded.installed = true` and updates `pending.persisted`).
- Off-BKL, `finish_load` (`debug_assert!(!bkl_held())`) dispatches `BgPrewarm` (`WaitAsync` enqueues on `AsyncTemplateLoad` or spawns `"appine-dbt-prewarm"` if already `Loaded { entries > 0 }`; `Ready` spawns `"appine-dbt-prewarm"` even when `read_only`) and updates `touch` `mtime` via `set_times_fd(..., TIME_NOW)` (latching `read_only` on `EROFS | EACCES`) when `!read_only && loaded.installed && loaded.touch.is_some()`.
- When `Mm::sync_ro_sources` publishes a newly read-only `GNU_RELRO` segment after an earlier deferred mapped prewarm, `prewarm_relro_sources` filters for `ImportedEntry::Ready(entries > 0)` entries (skipping `InFlight` loads), deduplicates at most once per `(DbtSpace, DiskKey)` via `SpaceState::relro_prewarmed` when `space` is in `tracked`, and spawns `"appine-dbt-prewarm"` directly for all ready entries if `space` is untracked.

### Teardown export, merging, publication, and eviction

- On `Mm::drop` (last `CodeGroup` member or ungrouped `CodeSpace`), `Mm::persist_after_unlock` calls `enqueue_persist`, which calls `space.cancel_bg_prewarm()`, removes `tracked[Arc::as_ptr(space) as usize]` before early returns, checks `!read_only`, `space.block_count() >= 512` (`MIN_PERSIST_BLOCKS`), and `pending.has_room(1)`, and resolves finished `attempt.async_import`.
- `collect_persist_candidates` groups `final_sources` by `DiskKey`, drops wider pre-carve spans via `strictly_covers`, coalesces sub-ranges via `normalize_key_ranges` + `union_hull`, sets `known = 0` if `attempt.rejected.is_some()` else `attempt.installed.max(pending.known_blocks)`, excludes `template_import_gen.is_some()` from `loaded`, pre-filters by `total` (requiring `total >= threshold.min(template_new_step)` or `threshold` for template-imported sources, else rejecting `require_base && total < loaded + step` or `known > 0 && total < known + step`), queries `(counts, new_counts) = space.source_persist_counts`, and keeps candidates reaching `512.max(known + 256.max(known / 4))` (`grew_total`) or `grew_new` (`src_new >= step.min(8192)` when `known > 0 && attempt.template_import_gen == Some(cur_gen)`).
- `PersistCandidate::export` uses `export_new_source` (`require_base = true`) on `grew_new`, `export_source(..., 1, 0)` (`require_base = true`) when `attempt.installed > 0`, or standalone `export_source(..., 512, 32 KiB)` falling back to `require_base = true` when `known > 0`; disjoint multi-range segments export per range and combine via `DbtCacheImage::merge` so unmapped holes never capture foreign blocks.
- `enqueue_persist_candidates` rechecks `superseded_by(latest_known)` (bypassed when `rejected.is_some()` or `grew_new`) and enqueues `PendingImage` (`<= 32` items, `<= 512 MiB`); when `enqueue_persist` returns `true`, `persist_after_unlock` defers `cache` onto `UNMAPPED` (flushed off-BKL at the end of `release_unmapped`) or calls `flush_pending` directly.
- `flush_pending` (also called on `Machine::drop` after `kill_all` and `wait_background_loads`) acquires `writer`, drains `pending.items` into `pending.writing`, lazily takes `lock_cache_dir` (`0o700`, `flock(LOCK_EX)`) once per batch, merges against valid non-rejected on-disk `latest` via `old.merge` (returning `Skipped` if `require_base` cannot merge, or `Unchanged` on byte equality), atomically writes `.appine-dbt-<pid>-<seq>.tmp` (`O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW`, `0o600`) and replaces via `renameat` without `fsync` (calling `evict(dir, name, 0, 0)` and retrying once on `ENOSPC`), updates `persisted` and evicts `Published` keys from `imported`, and when `!batch.published.is_empty()` runs `evict_exempt` once (`1 GiB` / `1024` files -> `768 MiB` / `768` files, exempting batch-published names and unlinking `.appine-dbt-*.tmp` files `> 60 s` old via `scan_cache_dir`).

### Live quiescent and pre-trim persistence with hot-swap

- `machine::timers` invokes `check_quiescent` under BKL: `QuiescentTracker::poll` computes the pure state transition (`Idle` below `256` new stores, `Settling` paused while `persist_active` or above `500 blocks/s`, or `Trigger` after 4 s at `< 500 blocks/s`), while `check_quiescent` skips `shared.stop_checks` on `Settling` (so 1 s checks continue across guest sleep), calls `collect_live_disk_spaces` (`try_borrow()` deduplicated by `Mm` pointer and `Weak<DbtSpace>`) on `Trigger` and spawns `"appine-dbt-persist"` (`HotSwapOptions::PRODUCTION`) only when `!spaces.is_empty()`, and disarms via `shared.stop_checks` when `Idle` (or post-`Trigger`) and all tasks are sleeping.
- `Machine::trim_memory` collects `collect_live_disk_spaces` under BKL, releases BKL, synchronously calls `persist_live_spaces_for_trim` (`hot_swap = None`), and only then calls `trim_dbt_pool()`, whereas `oom::reclaim_dbt_memory` calls `trim_dbt_pool()` and `unmap_written_code()` directly under BKL without invoking `dbt_cache`.
- `persist_live_spaces` acquires `writer` once (serializing pre-trim drains behind any active quiescent worker), snapshots `(anon_before, stores_before) = dbt_template_stats()`, drains teardown `pending.items` first, sorts live spaces descending by `block_count()`, and streams each eligible source one at a time (rechecking `latest_known` so smaller siblings skip redundant exports, dropping `job.image` immediately after `write()`, and keeping `tracked[key]` and `bg_prewarm` active).
- In hot-swap mode (`HotSwapOptions::PRODUCTION`), `flush_one_job` mmaps `> 16 MiB` `Published` images—and `Unchanged` images missing from `imported` at the current generation—while holding `flock` into `batch.to_map`.
- After dropping `flock` and clearing `pending.writing`, `finish_live_hot_swap` calls `import_dbt_mapped_templates(..., None)` (`templates.mapped[]` + `ImportedEntry::Ready`), propagates `mapped_ok` to sibling live spaces, upgrades `Weak<DbtSpace>` outside `tracked` to update `Attempt` (`rejected = None`, `installed`, `template_import_gen`), runs `space.mark_source_from_disk` outside `tracked` for `tracked` spaces in `mapped_ok`, calls `space.seal_startup()` on both upgraded and extra live spaces when `hot_swap.is_some()`, and calls `trim_anon_templates()` (`RssAnon -> RssFile`) when `let Some(opts) = hot_swap` and `(had_published || !mapped_ok.is_empty()) && (!mapped_ok.is_empty() || anon_before >= opts.trim_anon_min_bytes || anon_now >= opts.trim_anon_min_bytes) && stores_now - stores_before < 512` (`trim_anon_min_bytes = 4 MiB` in `HotSwapOptions::PRODUCTION`).

### Unit and integration test suite

- `core/kernel/src/dbt_cache.rs::tests` comprises 34 `#[test]` functions (29 isolated subprocess tests via `isolated()` with `APPINE_ON_BUG=kill` and `APPINE_TEST_DISK_CACHE_CHILD=1`, plus 5 in-process unit tests): 5 end-to-end boot/security/lifecycle tests, 9 queue/eligibility/pool tests, 7 rejection/LRU/eviction/`.tmp`-cleanup tests, 7 carving/V8-`mremap`/proportional-growth/large-template/async/prewarm tests, and 6 live quiescent/pre-trim/hot-swap tests.
- `mremap_dontunmap_unchanged_exec_preserves_ro_immutable_without_flush` lives in `dbt_cache.rs::tests` but exercises `Mm`/`CodeGroup` without instantiating `DbtDiskCache`; `seal_startup` effects are verified in `core/engine/tests/dbt/disk.rs` rather than `dbt_cache.rs::tests`.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/store`: `Store::dbt_cache_dir` locates `<store_dir>/dbt-cache`.
- `kernel/boot`: `Machine::start` installs `Kernel::dbt_cache`; `Machine::drop` calls `wait_background_loads` and `flush_pending` after `kill_all`.
- `kernel/mmu` and `kernel/mm`: `Mm`/`CodeGroup` construct `DiskSource`, call `DbtDiskCache::{record_sources, prewarm_relro_sources, enqueue_persist, flush_pending}`, provide `Mm::live_disk_persist_snapshot`, and transfer `DiskLoads`.
- `kernel/process`: `task::load_disk` invokes `DbtDiskCache::{read_for_load, install_loaded, finish_load}` around `Mm::accepts_disk_load`; `Machine::trim_memory` calls `collect_live_disk_spaces` and `persist_live_spaces_for_trim`; `Kernel` owns `dbt_cache` and `dbt_quiescent: QuiescentTracker`.
- `kernel/time`: `machine::timers` polls `check_quiescent` under BKL.
- `kernel/hostmem`: `release_unmapped` drains `Unmapped::disk_cache` via `flush_pending` off-BKL.

### Outbound

- `engine/dbt-cache`: `DbtCacheImage`, `ValidatedDbtCacheImage`, `import_dbt_mapped_templates` (`MappedTemplateImport`, `MappedTemplateError`), `dbt_template_generation`, `dbt_template_stats`, `trim_anon_templates`, `DbtSpace::{block_count, source_persist_counts, has_source_blocks, mark_source_from_disk, export_source, export_new_source, prewarm_source, prewarm_validated_source, prewarm_mapped_source}` (plus test-only `import_dbt_templates`, `source_block_count`).
- `engine/dbt`: `DbtSpace::{reserve_table, cancel_bg_prewarm, seal_startup}`, `DbtSource`, `DbtRegs` (plus test-only `trim_dbt_pool`, `Dbt`, `appine_dbt_force_capacity_flush_for_test`).
- `engine/mmu`: `&Mmu` forwarded by `install_loaded` to `DbtSpace::prewarm_validated_source`.
- `kernel/process` and `kernel/mm`: `Kernel`, `Shared::stop_checks`, `crate::kernel::bkl_held()`, and `Mm::live_disk_persist_snapshot`.
- `hal`: `appine_hal::{open_at, unlink_at, set_times_fd, TIME_NOW}`.
- Host OS (`libc`): `flock`, `renameat`, `fdopendir`, `rewinddir`, `readdir`, `closedir`, `fstatat`, `geteuid`, `O_DIRECTORY`, `O_NOFOLLOW`, `O_CLOEXEC`, `O_NONBLOCK`, `O_CREAT`, `O_EXCL`, and `AT_SYMLINK_NOFOLLOW`.

## Invariants and gotchas

- BKL split: `read_for_load_with_options`, `finish_load`, and `persist_live_spaces` assert `!bkl_held()`; because `Mm` can mutate during off-BKL reads, `task::load_disk` gates every `install_loaded` call with `Mm::accepts_disk_load` under BKL.
- Strict lock ordering: `writer -> tracked -> pending` (`tracked -> pending` in `install_loaded`; `writer -> pending`, `writer -> imported`, and `writer -> tracked` non-nested in `persist_live_spaces`/`flush_pending`; `imported` never nests with `tracked` or `pending`; `AsyncTemplateLoad::state` is a leaf mutex; `Weak<DbtSpace>` upgrades/drops, `mark_source_from_disk`, and `seal_startup` execute outside `tracked`).
- Self-join and pool-pinning prevention: background workers (`"appine-dbt-load"`, `"appine-dbt-prewarm"`, `"appine-dbt-persist"`) hold only `CacheHandle` / cloned inner `Arc`s and `Weak<DbtSpace>`, never `Arc<DbtDiskCache>` or `Arc<DbtSpace>`; `PendingImage` buffers bytes without retaining `Arc<DbtSpace>`.
- Pointer-reuse safety: `tracked` keys by `Arc::as_ptr(space) as usize`; `enqueue_persist` removes `&key` before any early return, and `finish_live_hot_swap` holds upgraded `Arc<DbtSpace>` across `tracked` mutation.
- `TemplatesAsync` installation flag: `install_loaded` sets `loaded.installed = false` on the BKL thread so `finish_load` does not touch `mtime` prematurely; `"appine-dbt-load"` updates `pending.persisted` and `mtime` only when `import_dbt_mapped_templates` yields `entries > 0`.
- Trust and read-only latching: `open_cache_dir` and `read_image` reject symlinks (`O_NOFOLLOW`), `mode & 0o022 != 0`, and non-`geteuid()` owners without latching `read_only`; only raw `EROFS` or `EACCES` on write or `mtime` refresh latches `read_only = true`.
- Key folding and carving: `DiskSource::dbt_source.id[3]` folds `ctime_ns ^ mtime_ns.rotate_left(32)`, so `CodeGroup` lookups require `DiskSource::group_source()`, and both `CodeGroup::record_disk_sources_covered` and `enqueue_persist` prune `strictly_covers` pre-carve spans.
- Prewarm budget and cancellation: `BG_PREWARM_MAX_HOST_BYTES = 80 MiB` is enforced cumulatively per `DbtSpace` in `engine/dbt-cache`; `enqueue_persist` calls `cancel_bg_prewarm()` unconditionally on teardown (`CodeGroup` survives until `remaining == 0`), while in-place `munmap`/`mmap` relies on `bg_prewarm_space_valid_locked` under `d->lock`.
- Live hot-swap burst guard and unconditional sealing: `finish_live_hot_swap` suppresses `trim_anon_templates()` when `stores_now - stores_before >= 512`, and `hot_swap.is_some()` calls `seal_startup()` on all live spaces in `extra_live_spaces` even if all exports were skipped/superseded (after the 4 s quiescence window).
- Snapshot `try_borrow()` and LRU staleness: `collect_live_disk_spaces` skips any mutably borrowed `task.res` or `mm`, and `PendingQueue::persisted` is an in-memory 1024-entry LRU that stays stale across external deletion or disk eviction until aged out.

## Confirmed bugs / technical debt

- Partial-rejection `require_base` trap: `install_loaded` (`Err(())`) and `Attempt::resolve_async` (`AsyncTemplateOutcome::Rejected`) leave `Attempt::installed` non-zero if an earlier range of the same `DiskKey` already succeeded on that `DbtSpace`, so `collect_persist_candidates` sets `require_base = true` and `write()` returns `WriteOutcome::Skipped` instead of overwriting a corrupt/truncated on-disk file.
- Transient `lock_cache_dir` / `EINTR` job loss: `lock_cache_dir` does not retry `libc::flock` on `EINTR`, and `drain_pending_into_batch` breaks on a non-`EROFS`/`EACCES` `lock_dir()` error (`flush_one_job` returns `false`), dropping remaining drained `PendingImage` jobs without re-queuing them.
- `ENOSPC` fallback eviction scope: on `ENOSPC`, `write()` calls `evict(dir, name, 0, 0)` exempting only the single `name`, which can delete earlier `.dbt` files published in the same `FlushBatch` without clearing their `PendingQueue::persisted` entries.
- Quiescent trigger drop on empty snapshot or spawn failure: `QuiescentTracker::poll` advances `handled_stores = stores` on `Trigger` before `check_quiescent` checks `!spaces.is_empty()` or `cache.spawn_live_persist` success (`let _ = ...`), so if `spaces` is empty or spawning returns `false`, those stores do not re-trigger until another `256` stores accumulate.
- Conditional `.tmp` cleanup: `finish_flush_batch` invokes `evict_exempt` (and `scan_cache_dir` stale `.tmp` cleanup) only when `!batch.published.is_empty()` (and `write()` invokes `evict` only on `ENOSPC`), leaving stale `.tmp` files untouched during `Unchanged`/`Skipped`/`Err`-only batches.
- Unit-test coverage gaps in `core/kernel/src/dbt_cache.rs::tests`: no test asserts `seal_startup` effects on live spaces, `prewarm_relro_sources`, `StaleGeneration`/`OutOfMemory` -> `TemplatesAborted`, `ENOSPC` retry-after-`evict(0, 0)`, or real OS `EROFS`/`EACCES` latching `read_only = true`.

## Open questions

- Is leaving `Attempt::installed` non-zero when `Attempt::rejected` becomes `Some(...)` intentional, or should `Err(())` / `Rejected` reset `attempt.installed = 0` so multi-range `DiskKey` repair cannot be skipped via `require_base = true`?
- Should `lock_cache_dir` retry `flock` on `EINTR` and `drain_pending_into_batch` re-queue remaining `jobs` on transient non-`read_only` `lock_dir()` failures?
