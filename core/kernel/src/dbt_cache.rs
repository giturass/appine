//! Persistent Tier 1 templates in the host store, outside the guest namespace.
use appine_engine::{
    DbtCacheImage, DbtRegs, DbtSource, DbtSpace, MappedTemplateError, MappedTemplateImport, Mmu,
    ValidatedDbtCacheImage,
};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

const MIN_PERSIST_BLOCKS: usize = 512;
const MIN_PERSIST_HOST_BYTES: usize = 32 * 1024;
const GROWTH_BLOCKS: usize = 256;
const GROWTH_DIVISOR: usize = 4;
const TEMPLATE_GROWTH_MAX_BLOCKS: usize = 8192;
const MAX_PERSISTED_ENTRIES: usize = 1024;
const DISK_HEADER_BYTES: usize = 160;
const MAX_IMAGE_BYTES: u64 = 512 << 20;
/// Images up to this size are eagerly prewarmed into each `DbtSpace`'s 128 MiB code cache; larger
/// multi-process libraries (such as Firefox's `libxul.so`) are imported once off-BKL into the
/// process-global mapped template store so each address space materializes only the blocks it
/// executes without overflowing its code cache or holding the BKL.
const PREWARM_MAX_IMAGE_BYTES: u64 = 16 << 20;
/// Pre-size `DbtSpace`'s translation table when a large template-imported `.dbt` image carries at
/// least this many entries (reserving for `(entries / 4).min(TABLE_RESERVE_MAX_BLOCKS)` so large
/// processes skip 6 intermediate doublings while smaller child address spaces cap pre-sizing at
/// 4 MiB / `2^18` slots).
const TABLE_RESERVE_MIN_BLOCKS: usize = 16_384;
const TABLE_RESERVE_MAX_BLOCKS: usize = 196_608;
/// Cumulative host code bytes background-prewarmed across all large (`> PREWARM_MAX_IMAGE_BYTES`)
/// mapped `.dbt` images into each `DbtSpace` during dynamic-linker relocations (reset on flush).
/// Startup-tagged blocks are prioritized (`common -> primary -> secondary`) and the engine also
/// enforces 16 MiB code-cache headroom so multi-library prewarming never triggers a mid-startup
/// flush.
const BG_PREWARM_MAX_HOST_BYTES: usize = 80 << 20;
const MAX_PENDING_IMAGES: usize = 32;
const MAX_PENDING_BYTES: usize = MAX_IMAGE_BYTES as usize;
const MAX_CACHE_BYTES: u64 = 1 << 30;
const MAX_CACHE_FILES: usize = 1024;
const LRU_TOUCH_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Minimum anonymous template arena occupancy before quiescent live export reclaims
/// `templates.arena` via `MADV_DONTNEED` when no single published image exceeded
/// `PREWARM_MAX_IMAGE_BYTES`.
const HOT_SWAP_TRIM_MIN_BYTES: usize = 4 << 20;
/// Polling cadence for [`QuiescentTracker`] while new anonymous translations are settling.
const QUIESCENT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum anonymous template store rate (blocks/s) considered quiescent.
const QUIESCENT_MAX_RATE_PER_SEC: u64 = 500;
/// Continuous quiescent duration required before triggering background live persistence.
const QUIESCENT_SETTLE_DURATION: Duration = Duration::from_secs(4);
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn reserve_table_for_template(space: &DbtSpace, entries: usize) {
    if entries >= TABLE_RESERVE_MIN_BLOCKS {
        space.reserve_table((entries / 4).min(TABLE_RESERVE_MAX_BLOCKS));
    }
}

/// Minimum additional blocks required before re-exporting an already-persisted source.
/// Keeps `GROWTH_BLOCKS` for small binaries while scaling proportionally on large libraries
/// so minor run-to-run scheduling variation does not churn multi-MiB cache images.
fn growth_step(known: usize) -> usize {
    GROWTH_BLOCKS.max(known / GROWTH_DIVISOR)
}

/// Minimum genuinely uncached blocks required before merging a delta into an already-persisted
/// template-imported library (`> PREWARM_MAX_IMAGE_BYTES`), allowing distinct multi-process
/// working sets (such as Firefox Parent UI vs. `forkserver` content) to merge missing blocks
/// without churning on minor run-to-run variation.
fn template_growth_step(known: usize) -> usize {
    growth_step(known).min(TEMPLATE_GROWTH_MAX_BLOCKS)
}

/// File-base identity for persistent `.dbt` images, independent of VMA `start`/`len`/`offset`
/// splits (such as V8 `mremap(MREMAP_DONTUNMAP)` or dynamic-linker segment carving).
#[derive(Clone, Copy, Eq, PartialEq, Hash, Debug)]
pub(crate) struct DiskKey {
    dev: u64,
    ino: u64,
    base: u64,
    ctime_ns: u64,
    mtime_ns: u64,
    size: u64,
}

impl DiskKey {
    fn name(&self, regs: DbtRegs) -> CString {
        let mut hash = 0x6c62272e07bb014262b821756295c58du128;
        for value in [
            self.dev,
            self.ino,
            self.base,
            self.ctime_ns,
            self.mtime_ns,
            self.size,
            regs as u64,
        ] {
            for byte in value.to_le_bytes() {
                hash = (hash ^ u128::from(byte)).wrapping_mul(0x1000000000000000000013b);
            }
        }
        CString::new(format!("{hash:032x}.dbt")).unwrap()
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) struct DiskSource {
    pub dbt_source: DbtSource,
    ctime_ns: u64,
    mtime_ns: u64,
}

impl DiskSource {
    pub fn new(start: u64, len: u64, file: (u64, u64, u64), content: (u64, u64, u64)) -> Self {
        let (dev, ino, offset) = file;
        let (ctime_ns, mtime_ns, size) = content;
        Self {
            dbt_source: DbtSource {
                start,
                len,
                id: [dev, ino, offset, ctime_ns ^ mtime_ns.rotate_left(32), size],
            },
            ctime_ns,
            mtime_ns,
        }
    }

    pub fn key(&self) -> DiskKey {
        let s = &self.dbt_source;
        DiskKey {
            dev: s.id[0],
            ino: s.id[1],
            base: s.start.wrapping_sub(s.id[2]),
            ctime_ns: self.ctime_ns,
            mtime_ns: self.mtime_ns,
            size: s.id[4],
        }
    }

    pub fn group_source(&self) -> DbtSource {
        let mut source = self.dbt_source;
        source.id[3] = self.ctime_ns;
        source
    }

    pub fn same_file(&self, other: &Self) -> bool {
        self.key() == other.key()
    }

    /// True when `self` strictly covers `other` within the same mapped file version
    /// (for example, a dynamic linker's initial whole-ELF `PROT_EXEC` mapping before `.data`
    /// is mapped over its tail).
    pub fn strictly_covers(&self, other: &Self) -> bool {
        if !self.same_file(other) || self == other {
            return false;
        }
        let self_end = self.dbt_source.start.saturating_add(self.dbt_source.len);
        let other_end = other.dbt_source.start.saturating_add(other.dbt_source.len);
        self.dbt_source.start <= other.dbt_source.start && other_end <= self_end
    }

    /// Computes the union hull `[min_start, max_end)` over a non-empty slice of same-`DiskKey`
    /// sources, preserving `start - offset == base`.
    fn union_hull(sources: &[Self]) -> Self {
        debug_assert!(!sources.is_empty());
        let mut first = sources[0];
        let mut max_end = first.dbt_source.start.saturating_add(first.dbt_source.len);
        for &src in &sources[1..] {
            debug_assert_eq!(first.key(), src.key());
            if src.dbt_source.start < first.dbt_source.start {
                first = src;
            }
            max_end = max_end.max(src.dbt_source.start.saturating_add(src.dbt_source.len));
        }
        first.dbt_source.len = max_end.saturating_sub(first.dbt_source.start);
        first
    }

    fn name(&self, regs: DbtRegs) -> CString {
        self.key().name(regs)
    }
}

#[derive(Clone, Copy)]
enum AsyncTemplateOutcome {
    Pending,
    Loaded { entries: usize, generation: u64 },
    Rejected(u64),
    Aborted,
}

struct AsyncTemplateState {
    outcome: AsyncTemplateOutcome,
    prewarm: Vec<(Weak<DbtSpace>, DbtSource)>,
}

struct AsyncTemplateLoad {
    state: Mutex<AsyncTemplateState>,
}

impl AsyncTemplateLoad {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(AsyncTemplateState {
                outcome: AsyncTemplateOutcome::Pending,
                prewarm: Vec::new(),
            }),
        })
    }

    fn try_outcome(&self) -> AsyncTemplateOutcome {
        self.state.lock().unwrap().outcome
    }

    /// Registers `(space, source)` for background prewarming once this async import finishes.
    /// Returns `true` if handled (queued on the still-pending loader, or no prewarm needed because
    /// the import failed/aborted/was empty); returns `false` if the import already succeeded with
    /// entries > 0 and the caller should spawn a dedicated `"appine-dbt-prewarm"` worker.
    fn enqueue_prewarm(&self, space: Weak<DbtSpace>, source: DbtSource) -> bool {
        let mut st = self.state.lock().unwrap();
        match st.outcome {
            AsyncTemplateOutcome::Pending => {
                st.prewarm.push((space, source));
                true
            }
            AsyncTemplateOutcome::Loaded { entries, .. } if entries > 0 => false,
            AsyncTemplateOutcome::Loaded { .. }
            | AsyncTemplateOutcome::Rejected(_)
            | AsyncTemplateOutcome::Aborted => true,
        }
    }

    fn finish_and_take_prewarm(
        &self,
        outcome: AsyncTemplateOutcome,
    ) -> Vec<(Weak<DbtSpace>, DbtSource)> {
        let mut st = self.state.lock().unwrap();
        st.outcome = outcome;
        std::mem::take(&mut st.prewarm)
    }
}

#[derive(Default)]
struct Attempt {
    installed: usize,
    /// Template arena generation when a `> PREWARM_MAX_IMAGE_BYTES` image was imported off-BKL
    /// (`None` for eagerly prewarmed or uncached sources).
    template_import_gen: Option<u64>,
    // A content mismatch can have a valid format and checksum. Never merge the rejected
    // generation back into its replacement. A concurrent writer may have repaired it.
    rejected: Option<u64>,
    /// In-flight background mapped-template import for a `> PREWARM_MAX_IMAGE_BYTES` image,
    /// resolved without blocking on `install_loaded` / `enqueue_persist`.
    async_import: Option<Arc<AsyncTemplateLoad>>,
    /// Merged `[start, end)` spans of this `DiskKey` already recorded for this `DbtSpace`.
    ranges: Vec<(u64, u64)>,
}

#[derive(Clone, Copy, Default)]
struct AttemptSnapshot {
    installed: usize,
    template_import_gen: Option<u64>,
    rejected: Option<u64>,
}

impl Attempt {
    fn covers(&self, src: &DiskSource) -> bool {
        let s = src.dbt_source.start;
        let e = s.saturating_add(src.dbt_source.len);
        self.ranges.iter().any(|&(rs, re)| rs <= s && e <= re)
    }

    fn record_range(&mut self, src: &DiskSource) {
        let mut s = src.dbt_source.start;
        let mut e = s.saturating_add(src.dbt_source.len);
        if s >= e || self.covers(src) {
            return;
        }
        let mut i = 0;
        while i < self.ranges.len() {
            let (rs, re) = self.ranges[i];
            if rs <= e && s <= re {
                s = s.min(rs);
                e = e.max(re);
                self.ranges.swap_remove(i);
            } else {
                i += 1;
            }
        }
        self.ranges.push((s, e));
    }

    fn snapshot(&self) -> AttemptSnapshot {
        AttemptSnapshot {
            installed: self.installed,
            template_import_gen: self.template_import_gen,
            rejected: self.rejected,
        }
    }

    fn resolve_async(&mut self) {
        let Some(handle) = &self.async_import else {
            return;
        };
        match handle.try_outcome() {
            AsyncTemplateOutcome::Pending => {}
            AsyncTemplateOutcome::Loaded {
                entries,
                generation,
            } => {
                self.installed = entries;
                self.template_import_gen = (entries > 0).then_some(generation);
                self.rejected = None;
                self.async_import = None;
            }
            AsyncTemplateOutcome::Rejected(digest) => {
                self.template_import_gen = None;
                self.rejected = Some(digest);
                self.async_import = None;
            }
            AsyncTemplateOutcome::Aborted => {
                self.async_import = None;
            }
        }
    }
}

fn generation(image: &DbtCacheImage) -> u64 {
    let mut hash = DefaultHasher::new();
    image.as_bytes().hash(&mut hash);
    hash.finish()
}

type Sources = HashMap<DiskKey, Attempt>;

struct SpaceState {
    attempts: Sources,
    relro_prewarmed: HashSet<DiskKey>,
    warm: bool,
}

struct PendingImage {
    blocks: usize,
    name: CString,
    image: DbtCacheImage,
    regs: DbtRegs,
    src: DiskSource,
    rejected: Option<u64>,
    require_base: bool,
    /// Present for live (non-teardown) exports so publication can hot-swap large images into
    /// `templates.mapped[]`, update `SpaceState::attempts`, and mark live blocks `from_disk = 1`
    /// without pinning `Arc<DbtSpace>`.
    live_space: Option<Weak<DbtSpace>>,
}

#[derive(Clone)]
pub(crate) struct LiveSpaceSnapshot {
    pub space: Weak<DbtSpace>,
    pub regs: DbtRegs,
    pub sources: Vec<DiskSource>,
}

#[derive(Clone, Copy)]
struct HotSwapOptions {
    mapped_min_bytes: u64,
    trim_anon_min_bytes: usize,
}

impl HotSwapOptions {
    const PRODUCTION: Self = Self {
        mapped_min_bytes: PREWARM_MAX_IMAGE_BYTES,
        trim_anon_min_bytes: HOT_SWAP_TRIM_MIN_BYTES,
    };
}

struct LivePublished {
    space: Weak<DbtSpace>,
    src: DiskSource,
    regs: DbtRegs,
    entries: usize,
}

impl PendingImage {
    fn accepts(&self, image: &DbtCacheImage) -> bool {
        self.rejected.is_none_or(|bad| generation(image) != bad)
    }
}

#[derive(Default)]
struct PendingQueue {
    items: Vec<PendingImage>,
    bytes: usize,
    writing: Vec<((DiskKey, DbtRegs), usize)>,
    persisted: HashMap<(DiskKey, DbtRegs), (usize, u64)>,
    persisted_seq: u64,
}

impl PendingQueue {
    fn has_room(&self, len: usize) -> bool {
        self.items.is_empty()
            || (self.items.len() < MAX_PENDING_IMAGES
                && self.bytes.saturating_add(len) <= MAX_PENDING_BYTES)
    }

    fn known_blocks(&mut self, key: (DiskKey, DbtRegs)) -> usize {
        let mut known = 0;
        if let Some((blocks, last_used)) = self.persisted.get_mut(&key) {
            self.persisted_seq += 1;
            *last_used = self.persisted_seq;
            known = *blocks;
        }
        for job in &self.items {
            if (job.src.key(), job.regs) == key {
                known = known.max(job.blocks);
            }
        }
        for &(writing, blocks) in &self.writing {
            if writing == key {
                known = known.max(blocks);
            }
        }
        known
    }

    fn record_persisted(&mut self, key: (DiskKey, DbtRegs), blocks: usize) {
        if blocks == 0 {
            return;
        }
        self.persisted_seq += 1;
        if let Some((old, last_used)) = self.persisted.get_mut(&key) {
            *old = (*old).max(blocks);
            *last_used = self.persisted_seq;
            return;
        }
        if self.persisted.len() >= MAX_PERSISTED_ENTRIES {
            let (&oldest, _) = self
                .persisted
                .iter()
                .min_by_key(|(_, (_, seq))| *seq)
                .unwrap();
            self.persisted.remove(&oldest);
        }
        self.persisted.insert(key, (blocks, self.persisted_seq));
    }

    fn clear_persisted(&mut self, key: (DiskKey, DbtRegs)) {
        self.persisted.remove(&key);
    }
}

enum LoadedPayload {
    Prewarm(Result<ValidatedDbtCacheImage, DbtCacheImage>),
    Templates(Result<(usize, u64), DbtCacheImage>),
    TemplatesAsync {
        handle: Arc<AsyncTemplateLoad>,
        entries: usize,
    },
    TemplatesAborted,
}

enum BgPrewarm {
    WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>),
    Ready(Weak<DbtSpace>),
}

pub(crate) struct LoadedImage {
    pub src: DiskSource,
    /// Validated or template-imported off-BKL in `read_for_load`; `Err(raw)` keeps the rejected
    /// bytes so `install_loaded` still records `attempt.rejected` under `tracked`.
    payload: LoadedPayload,
    touch: Option<File>,
    installed: bool,
    bg_prewarm: Option<BgPrewarm>,
}

impl LoadedImage {
    fn new(src: DiskSource, payload: LoadedPayload, touch: Option<File>) -> Self {
        Self {
            src,
            payload,
            touch,
            installed: false,
            bg_prewarm: None,
        }
    }

    fn rejected_generation(&self) -> Option<u64> {
        match &self.payload {
            LoadedPayload::Prewarm(Ok(valid)) => Some(generation(valid.as_image())),
            LoadedPayload::Prewarm(Err(raw)) | LoadedPayload::Templates(Err(raw)) => {
                Some(generation(raw))
            }
            LoadedPayload::Templates(Ok(_))
            | LoadedPayload::TemplatesAsync { .. }
            | LoadedPayload::TemplatesAborted => None,
        }
    }
}

#[derive(Clone)]
enum ImportedEntry {
    Ready(usize),
    InFlight {
        handle: Arc<AsyncTemplateLoad>,
        entries: usize,
    },
}

impl ImportedEntry {
    fn into_payload(self, cur_gen: u64) -> LoadedPayload {
        match self {
            Self::Ready(entries) => LoadedPayload::Templates(Ok((entries, cur_gen))),
            Self::InFlight { handle, entries } => LoadedPayload::TemplatesAsync { handle, entries },
        }
    }
}

#[derive(Default)]
struct ImportedTemplates {
    generation: u64,
    sources: HashMap<(DiskKey, DbtRegs), ImportedEntry>,
}

impl ImportedTemplates {
    fn sync_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.sources.clear();
        }
    }

    fn matches_in_flight(&self, key: &(DiskKey, DbtRegs), handle: &Arc<AsyncTemplateLoad>) -> bool {
        matches!(
            self.sources.get(key),
            Some(ImportedEntry::InFlight { handle: cur, .. }) if Arc::ptr_eq(cur, handle)
        )
    }

    fn get(&self, key: (DiskKey, DbtRegs), generation: u64) -> Option<ImportedEntry> {
        (self.generation == generation)
            .then(|| self.sources.get(&key).cloned())
            .flatten()
    }

    fn insert_ready(&mut self, key: (DiskKey, DbtRegs), entries: usize, generation: u64) {
        self.sync_generation(generation);
        self.sources.insert(key, ImportedEntry::Ready(entries));
    }

    fn begin_async(
        &mut self,
        key: (DiskKey, DbtRegs),
        generation: u64,
        entries: usize,
    ) -> Result<Arc<AsyncTemplateLoad>, ImportedEntry> {
        self.sync_generation(generation);
        if let Some(existing) = self.sources.get(&key) {
            return Err(existing.clone());
        }
        let handle = AsyncTemplateLoad::new();
        self.sources.insert(
            key,
            ImportedEntry::InFlight {
                handle: Arc::clone(&handle),
                entries,
            },
        );
        Ok(handle)
    }

    fn complete_async(
        &mut self,
        key: (DiskKey, DbtRegs),
        handle: &Arc<AsyncTemplateLoad>,
        entries: usize,
        gen_after: u64,
    ) {
        if !self.matches_in_flight(&key, handle) {
            return;
        }
        self.sync_generation(gen_after);
        self.sources.insert(key, ImportedEntry::Ready(entries));
    }

    fn cancel_async(&mut self, key: (DiskKey, DbtRegs), handle: &Arc<AsyncTemplateLoad>) {
        if self.matches_in_flight(&key, handle) {
            self.sources.remove(&key);
        }
    }

    fn remove(&mut self, key: &(DiskKey, DbtRegs)) {
        self.sources.remove(key);
    }
}

fn note_write_error(read_only: &AtomicBool, errno: i32) -> bool {
    if matches!(errno, libc::EROFS | libc::EACCES) {
        read_only.store(true, Ordering::Relaxed);
        return true;
    }
    false
}

#[derive(Clone)]
struct CacheHandle {
    dir: PathBuf,
    read_only: Arc<AtomicBool>,
    tracked: Arc<Mutex<HashMap<usize, SpaceState>>>,
    pending: Arc<Mutex<PendingQueue>>,
    imported: Arc<Mutex<ImportedTemplates>>,
    writer: Arc<Mutex<()>>,
    live_persist_active: Arc<AtomicBool>,
}

struct LivePersistGuard {
    active: Arc<AtomicBool>,
}

impl Drop for LivePersistGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

pub(crate) struct DbtDiskCache {
    dir: PathBuf,
    read_only: Arc<AtomicBool>,
    tracked: Arc<Mutex<HashMap<usize, SpaceState>>>,
    pending: Arc<Mutex<PendingQueue>>,
    imported: Arc<Mutex<ImportedTemplates>>,
    writer: Arc<Mutex<()>>,
    live_persist_active: Arc<AtomicBool>,
    bg_loads: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for DbtDiskCache {
    fn drop(&mut self) {
        self.wait_background_loads();
    }
}

impl DbtDiskCache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            read_only: Arc::new(false.into()),
            tracked: Arc::default(),
            pending: Arc::default(),
            imported: Arc::default(),
            writer: Arc::default(),
            live_persist_active: Arc::new(false.into()),
            bg_loads: Mutex::default(),
        }
    }

    fn handle(&self) -> CacheHandle {
        CacheHandle {
            dir: self.dir.clone(),
            read_only: Arc::clone(&self.read_only),
            tracked: Arc::clone(&self.tracked),
            pending: Arc::clone(&self.pending),
            imported: Arc::clone(&self.imported),
            writer: Arc::clone(&self.writer),
            live_persist_active: Arc::clone(&self.live_persist_active),
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Relaxed)
    }

    pub fn is_live_persist_active(&self) -> bool {
        self.live_persist_active.load(Ordering::Acquire)
    }

    /// Joins any in-flight background mapped-template import threads. Called on `Machine::drop`
    /// and `DbtDiskCache::drop` so background workers never outlive teardown or race a subsequent
    /// `trim_dbt_pool()`.
    pub fn wait_background_loads(&self) {
        let handles = std::mem::take(&mut *self.bg_loads.lock().unwrap());
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn prune_finished_bg_loads(handles: &mut Vec<JoinHandle<()>>) {
        let mut i = 0;
        while i < handles.len() {
            if handles[i].is_finished() {
                let _ = handles.swap_remove(i).join();
            } else {
                i += 1;
            }
        }
    }

    /// Remember eligible mappings even when the in-memory pool already supplied translations,
    /// pruning obsolete miss attempts that are no longer mapped (or retained by a code group).
    /// Only fresh attempts that need a disk read go back to the task.
    pub fn record_sources(
        &self,
        space: &Arc<DbtSpace>,
        live: &[DiskSource],
        group_sources: Option<&HashSet<DiskSource>>,
        prune: bool,
        load: bool,
    ) -> Vec<DiskSource> {
        if live.is_empty() && !prune {
            return Vec::new();
        }
        let key = Arc::as_ptr(space) as usize;
        let mut tracked = self.tracked.lock().unwrap();
        let state = if live.is_empty() {
            let Some(state) = tracked.get_mut(&key) else {
                return Vec::new();
            };
            state
        } else {
            tracked.entry(key).or_insert_with(|| SpaceState {
                attempts: Sources::new(),
                relro_prewarmed: HashSet::new(),
                warm: !load,
            })
        };
        let attempts = &mut state.attempts;
        if prune && !attempts.is_empty() {
            let live_keys =
                (live.len() > 16).then(|| live.iter().map(DiskSource::key).collect::<HashSet<_>>());
            let group_keys = group_sources
                .filter(|g| g.len() > 16)
                .map(|g| g.iter().map(DiskSource::key).collect::<HashSet<_>>());
            attempts.retain(|key, attempt| {
                attempt.installed > 0
                    || attempt.rejected.is_some()
                    || attempt.async_import.is_some()
                    || live_keys.as_ref().map_or_else(
                        || live.iter().any(|s| s.key() == *key),
                        |set| set.contains(key),
                    )
                    || group_keys.as_ref().map_or_else(
                        || group_sources.is_some_and(|g| g.iter().any(|s| s.key() == *key)),
                        |set| set.contains(key),
                    )
            });
        }
        if !load || live.is_empty() {
            for &src in live {
                attempts.entry(src.key()).or_default().record_range(&src);
            }
            return Vec::new();
        }

        let mut fresh = Vec::new();
        for &src in live {
            let attempt = attempts.entry(src.key()).or_default();
            if !attempt.covers(&src) {
                attempt.record_range(&src);
                fresh.push(src);
            }
        }
        let warm = state.warm;
        drop(tracked);
        if warm && !fresh.is_empty() {
            fresh.retain(|src| !space.has_source_blocks(&src.dbt_source));
        }
        fresh
    }

    fn open_dir(&self) -> io::Result<File> {
        open_cache_dir(&self.dir)
    }

    #[cfg(test)]
    fn lock_dir(&self) -> io::Result<File> {
        lock_cache_dir(&self.dir)
    }

    fn note_write_error(&self, errno: i32) -> bool {
        note_write_error(&self.read_only, errno)
    }

    pub fn read_for_load(&self, sources: &[DiskSource], regs: DbtRegs) -> Vec<LoadedImage> {
        self.read_for_load_with_options(sources, regs, PREWARM_MAX_IMAGE_BYTES, true)
    }

    fn spawn_async_template_import(
        &self,
        src: DiskSource,
        regs: DbtRegs,
        image: DbtCacheImage,
        touch: Option<File>,
        expected_gen: u64,
        handle: Arc<AsyncTemplateLoad>,
    ) {
        let imported = Arc::clone(&self.imported);
        let tracked = Arc::clone(&self.tracked);
        let pending = Arc::clone(&self.pending);
        let read_only = Arc::clone(&self.read_only);
        let fallback_handle = Arc::clone(&handle);
        let dkey = src.key();
        let key = (dkey, regs);
        let worker = move || match appine_engine::import_dbt_mapped_templates(
            image,
            &src.dbt_source,
            regs,
            Some(expected_gen),
        ) {
            Ok(MappedTemplateImport::Loaded {
                entries,
                generation,
            }) => {
                let waiters = handle.finish_and_take_prewarm(AsyncTemplateOutcome::Loaded {
                    entries,
                    generation,
                });
                imported
                    .lock()
                    .unwrap()
                    .complete_async(key, &handle, entries, generation);
                if entries > 0 {
                    pending.lock().unwrap().record_persisted(key, entries);
                    for (weak_space, waiter_src) in waiters {
                        if let Some(space) = weak_space.upgrade()
                            && matches!(
                                space.prewarm_mapped_source(&waiter_src, BG_PREWARM_MAX_HOST_BYTES),
                                Ok(n) if n > 0
                            )
                        {
                            let skey = Arc::as_ptr(&space) as usize;
                            if let Some(state) = tracked.lock().unwrap().get_mut(&skey) {
                                state.relro_prewarmed.insert(dkey);
                            }
                        }
                    }
                    if let Some(file) = touch
                        && !read_only.load(Ordering::Relaxed)
                        && let Err(err) = appine_hal::set_times_fd(
                            file.as_raw_fd(),
                            None,
                            Some(appine_hal::TIME_NOW),
                        )
                    {
                        note_write_error(&read_only, err);
                    }
                }
            }
            Ok(MappedTemplateImport::StaleGeneration) | Err(MappedTemplateError::OutOfMemory) => {
                let _ = handle.finish_and_take_prewarm(AsyncTemplateOutcome::Aborted);
                imported.lock().unwrap().cancel_async(key, &handle);
            }
            Err(MappedTemplateError::Invalid(raw)) => {
                let digest = generation(&raw);
                drop(raw);
                let _ = handle.finish_and_take_prewarm(AsyncTemplateOutcome::Rejected(digest));
                imported.lock().unwrap().cancel_async(key, &handle);
                pending.lock().unwrap().clear_persisted(key);
            }
        };
        let mut bg = self.bg_loads.lock().unwrap();
        Self::prune_finished_bg_loads(&mut bg);
        match std::thread::Builder::new()
            .name("appine-dbt-load".into())
            .spawn(worker)
        {
            Ok(join) => bg.push(join),
            Err(_) => {
                drop(bg);
                let _ = fallback_handle.finish_and_take_prewarm(AsyncTemplateOutcome::Aborted);
                self.imported
                    .lock()
                    .unwrap()
                    .cancel_async(key, &fallback_handle);
            }
        }
    }

    fn spawn_bg_prewarm(&self, space: Weak<DbtSpace>, source: DbtSource) {
        let mut bg = self.bg_loads.lock().unwrap();
        Self::prune_finished_bg_loads(&mut bg);
        if let Ok(join) = std::thread::Builder::new()
            .name("appine-dbt-prewarm".into())
            .spawn(move || {
                if let Some(space) = space.upgrade() {
                    let _ = space.prewarm_mapped_source(&source, BG_PREWARM_MAX_HOST_BYTES);
                }
            })
        {
            bg.push(join);
        }
    }

    /// Triggers background mapped prewarm at most once per `(DbtSpace, DiskKey)` for any
    /// already-imported (`Ready`) executable source whose GNU_RELRO segment just became read-only
    /// via `mprotect(PROT_READ)` after an earlier prewarm call deferred before RELRO activation.
    /// Skips small/unmapped images, already-prewarmed sources in shared `CodeGroup` spaces, and
    /// in-flight loads (which will observe the newly published RELRO source once `"appine-dbt-load"`
    /// finishes).
    pub(crate) fn prewarm_relro_sources(
        &self,
        space: &Arc<DbtSpace>,
        regs: DbtRegs,
        sources: &[DiskSource],
    ) {
        if sources.is_empty() {
            return;
        }
        let cur_gen = appine_engine::dbt_template_generation();
        let ready: Vec<(DiskKey, DbtSource)> = {
            let imported = self.imported.lock().unwrap();
            sources
                .iter()
                .filter(|src| {
                    matches!(
                        imported.get((src.key(), regs), cur_gen),
                        Some(ImportedEntry::Ready(entries)) if entries > 0
                    )
                })
                .map(|src| (src.key(), src.dbt_source))
                .collect()
        };
        if ready.is_empty() {
            return;
        }
        let skey = Arc::as_ptr(space) as usize;
        let to_spawn: Vec<DbtSource> = {
            let mut tracked = self.tracked.lock().unwrap();
            if let Some(state) = tracked.get_mut(&skey) {
                ready
                    .into_iter()
                    .filter_map(|(dkey, dbt_src)| {
                        state.relro_prewarmed.insert(dkey).then_some(dbt_src)
                    })
                    .collect()
            } else {
                ready.into_iter().map(|(_, dbt_src)| dbt_src).collect()
            }
        };
        for src in to_spawn {
            self.spawn_bg_prewarm(Arc::downgrade(space), src);
        }
    }

    fn schedule_bg_prewarm(&self, source: DbtSource, bg: BgPrewarm) {
        match bg {
            BgPrewarm::WaitAsync(space, handle) => {
                if !handle.enqueue_prewarm(space.clone(), source) {
                    self.spawn_bg_prewarm(space, source);
                }
            }
            BgPrewarm::Ready(space) => self.spawn_bg_prewarm(space, source),
        }
    }

    fn load_source(
        &self,
        dir: &File,
        src: DiskSource,
        regs: DbtRegs,
        touch_before: Option<SystemTime>,
        prewarm_max_bytes: u64,
        async_templates: bool,
    ) -> Option<LoadedImage> {
        let key = (src.key(), regs);
        let cur_gen = appine_engine::dbt_template_generation();
        if let Some(hit) = self.imported.lock().unwrap().get(key, cur_gen) {
            return Some(LoadedImage::new(src, hit.into_payload(cur_gen), None));
        }
        let (image, touch) = read_image(dir, &src.name(regs), touch_before).ok()?;
        if image.as_bytes().len() as u64 <= prewarm_max_bytes {
            return Some(LoadedImage::new(
                src,
                LoadedPayload::Prewarm(image.validate(src.dbt_source, regs)),
                touch,
            ));
        }
        if async_templates {
            let cur_gen = appine_engine::dbt_template_generation();
            let entries = image.entry_count();
            let payload = match self
                .imported
                .lock()
                .unwrap()
                .begin_async(key, cur_gen, entries)
            {
                Ok(handle) => {
                    self.spawn_async_template_import(
                        src,
                        regs,
                        image,
                        touch,
                        cur_gen,
                        Arc::clone(&handle),
                    );
                    LoadedPayload::TemplatesAsync { handle, entries }
                }
                Err(existing) => existing.into_payload(cur_gen),
            };
            return Some(LoadedImage::new(src, payload, None));
        }
        let payload =
            match appine_engine::import_dbt_mapped_templates(image, &src.dbt_source, regs, None) {
                Ok(MappedTemplateImport::Loaded {
                    entries,
                    generation: gen_after,
                }) => {
                    self.imported
                        .lock()
                        .unwrap()
                        .insert_ready(key, entries, gen_after);
                    LoadedPayload::Templates(Ok((entries, gen_after)))
                }
                Ok(MappedTemplateImport::StaleGeneration)
                | Err(MappedTemplateError::OutOfMemory) => LoadedPayload::TemplatesAborted,
                Err(MappedTemplateError::Invalid(raw)) => LoadedPayload::Templates(Err(raw)),
            };
        Some(LoadedImage::new(src, payload, touch))
    }

    #[cfg(test)]
    fn read_for_load_with_threshold(
        &self,
        sources: &[DiskSource],
        regs: DbtRegs,
        prewarm_max_bytes: u64,
    ) -> Vec<LoadedImage> {
        self.read_for_load_with_options(sources, regs, prewarm_max_bytes, false)
    }

    fn read_for_load_with_options(
        &self,
        sources: &[DiskSource],
        regs: DbtRegs,
        prewarm_max_bytes: u64,
        async_templates: bool,
    ) -> Vec<LoadedImage> {
        debug_assert!(!crate::kernel::bkl_held());
        let Ok(dir) = self.open_dir() else {
            return Vec::new();
        };
        let touch_before = (!self.read_only.load(Ordering::Relaxed))
            .then(|| SystemTime::now().checked_sub(LRU_TOUCH_INTERVAL))
            .flatten();
        sources
            .iter()
            .filter_map(|&src| {
                self.load_source(
                    &dir,
                    src,
                    regs,
                    touch_before,
                    prewarm_max_bytes,
                    async_templates,
                )
            })
            .collect()
    }

    pub fn install_loaded(
        &self,
        space: &Arc<DbtSpace>,
        mmu: &Mmu,
        regs: DbtRegs,
        loaded: &mut LoadedImage,
    ) {
        let src = loaded.src;
        let dkey = src.key();
        let key = Arc::as_ptr(space) as usize;
        if let LoadedPayload::TemplatesAsync { handle, entries } = &loaded.payload {
            reserve_table_for_template(space, *entries);
            if let Some(attempt) = self
                .tracked
                .lock()
                .unwrap()
                .get_mut(&key)
                .and_then(|s| s.attempts.get_mut(&dkey))
            {
                attempt.async_import = Some(Arc::clone(handle));
                attempt.resolve_async();
            }
            if *entries > 0 {
                loaded.bg_prewarm = Some(BgPrewarm::WaitAsync(
                    Arc::downgrade(space),
                    Arc::clone(handle),
                ));
            }
            loaded.installed = false;
            return;
        }
        if matches!(loaded.payload, LoadedPayload::TemplatesAborted) {
            loaded.installed = false;
            return;
        }
        let (result, import_gen) = match &loaded.payload {
            LoadedPayload::Prewarm(Ok(valid)) => (space.prewarm_validated_source(mmu, valid), None),
            LoadedPayload::Templates(Ok((entries, import_gen))) => {
                reserve_table_for_template(space, *entries);
                if *entries > 0 {
                    loaded.bg_prewarm = Some(BgPrewarm::Ready(Arc::downgrade(space)));
                }
                (Ok(*entries), Some(*import_gen))
            }
            LoadedPayload::Prewarm(Err(_)) | LoadedPayload::Templates(Err(_)) => (Err(()), None),
            LoadedPayload::TemplatesAsync { .. } | LoadedPayload::TemplatesAborted => {
                unreachable!()
            }
        };
        if let Some(attempt) = self
            .tracked
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(|s| s.attempts.get_mut(&dkey))
        {
            match result {
                Ok(n) => {
                    if import_gen.is_some() {
                        attempt.installed = attempt.installed.max(n);
                    } else {
                        attempt.installed = attempt.installed.saturating_add(n);
                    }
                    attempt.template_import_gen = (n > 0).then_some(import_gen).flatten();
                    if n > 0 {
                        self.pending
                            .lock()
                            .unwrap()
                            .record_persisted((dkey, regs), attempt.installed);
                    }
                }
                Err(()) => {
                    attempt.template_import_gen = None;
                    attempt.rejected = loaded.rejected_generation();
                    self.pending.lock().unwrap().clear_persisted((dkey, regs));
                }
            }
        }
        loaded.installed = matches!(result, Ok(n) if n > 0);
    }

    /// Finish a load batch off the BKL: schedule background mapped-template prewarming, refresh
    /// mtime for validated hits that crossed the lazy-LRU interval, and release image buffers and
    /// descriptors outside the lock.
    pub fn finish_load(&self, images: Vec<LoadedImage>) {
        debug_assert!(!crate::kernel::bkl_held());
        let mut read_only = self.read_only.load(Ordering::Relaxed);
        for loaded in images {
            if let Some(bg) = loaded.bg_prewarm {
                self.schedule_bg_prewarm(loaded.src.dbt_source, bg);
            }
            if read_only || !loaded.installed {
                continue;
            }
            if let Some(file) = loaded.touch
                && let Err(err) =
                    appine_hal::set_times_fd(file.as_raw_fd(), None, Some(appine_hal::TIME_NOW))
                && self.note_write_error(err)
            {
                read_only = true;
            }
        }
    }

    /// Snapshot eligible images in memory so the last member can return its space to the pool.
    pub fn enqueue_persist(
        &self,
        space: &Arc<DbtSpace>,
        regs: DbtRegs,
        final_sources: impl Iterator<Item = DiskSource>,
    ) -> bool {
        space.cancel_bg_prewarm();
        let key = Arc::as_ptr(space) as usize;
        let mut attempts = self
            .tracked
            .lock()
            .unwrap()
            .remove(&key)
            .map(|s| s.attempts)
            .unwrap_or_default();
        if self.read_only.load(Ordering::Relaxed) {
            return false;
        }
        let total = space.block_count();
        if total < MIN_PERSIST_BLOCKS {
            return false;
        }
        let grouped = group_attempts_by_key(final_sources, &mut attempts);
        self.handle()
            .enqueue_persist_candidates(space, regs, total, grouped)
    }

    pub fn flush_pending(&self) {
        self.handle().flush_pending();
    }

    /// Synchronously exports and publishes eligible live spaces off-BKL before `trim_dbt_pool()`
    /// wipes the anonymous template arena, waiting for any in-flight live-persist drain to finish.
    pub fn persist_live_spaces_for_trim(&self, spaces: &[LiveSpaceSnapshot]) {
        self.handle().persist_live_spaces(spaces, None);
    }

    /// Spawns a single background `"appine-dbt-persist"` worker (tracked in `bg_loads`, capturing
    /// only `CacheHandle` so teardown join never deadlocks) to export eligible live spaces,
    /// hot-swap large published images into `templates.mapped[]`, mark live blocks `from_disk = 1`,
    /// and reclaim `templates.arena` via `MADV_DONTNEED`.
    pub fn spawn_live_persist(&self, spaces: Vec<LiveSpaceSnapshot>) -> bool {
        if spaces.is_empty() || self.read_only.load(Ordering::Relaxed) {
            return false;
        }
        if self
            .live_persist_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let handle = self.handle();
        let worker = move || {
            let _guard = LivePersistGuard {
                active: Arc::clone(&handle.live_persist_active),
            };
            handle.persist_live_spaces(&spaces, Some(HotSwapOptions::PRODUCTION));
        };
        let mut bg = self.bg_loads.lock().unwrap();
        Self::prune_finished_bg_loads(&mut bg);
        match std::thread::Builder::new()
            .name("appine-dbt-persist".into())
            .spawn(worker)
        {
            Ok(join) => {
                bg.push(join);
                true
            }
            Err(_) => {
                self.live_persist_active.store(false, Ordering::Release);
                false
            }
        }
    }

    #[cfg(test)]
    fn persist_live_spaces_with_options(
        &self,
        spaces: &[LiveSpaceSnapshot],
        hot_swap: Option<HotSwapOptions>,
    ) {
        self.handle().persist_live_spaces(spaces, hot_swap);
    }
}

struct PersistCandidate {
    src: DiskSource,
    ranges: Vec<DiskSource>,
    attempt: AttemptSnapshot,
    known: usize,
    require_base: bool,
    grew_new: bool,
    src_blocks: usize,
    src_new: usize,
}

impl PersistCandidate {
    fn superseded_by(&self, latest_known: usize) -> bool {
        self.attempt.rejected.is_none()
            && !self.grew_new
            && latest_known > 0
            && self.src_blocks < latest_known.saturating_add(growth_step(latest_known))
    }

    fn export(
        &self,
        space: &DbtSpace,
        regs: DbtRegs,
        known: usize,
    ) -> Option<(DbtCacheImage, bool)> {
        if self.ranges.len() == 1 {
            let src = &self.ranges[0].dbt_source;
            if self.grew_new {
                return space.export_new_source(src, 1, 0).map(|img| (img, true));
            }
            if self.require_base {
                return space.export_source(src, None, 1, 0).map(|img| (img, true));
            }
            if let Some(img) =
                space.export_source(src, None, MIN_PERSIST_BLOCKS, MIN_PERSIST_HOST_BYTES)
            {
                return Some((img, false));
            }
            return (known > 0)
                .then(|| space.export_source(src, None, 1, 0).map(|img| (img, true)))
                .flatten();
        }
        let mut merged: Option<DbtCacheImage> = None;
        for range in &self.ranges {
            let part = if self.grew_new {
                space.export_new_source(&range.dbt_source, 1, 0)
            } else {
                space.export_source(&range.dbt_source, None, 1, 0)
            };
            let Some(part) = part else {
                continue;
            };
            merged = match merged {
                None => Some(part),
                Some(acc) => acc.merge(&part, &self.src.dbt_source, regs).or(Some(acc)),
            };
        }
        let img = merged?;
        if self.grew_new || self.require_base {
            return Some((img, true));
        }
        if img.entry_count() >= MIN_PERSIST_BLOCKS
            && img.as_bytes().len() >= DISK_HEADER_BYTES + MIN_PERSIST_HOST_BYTES
        {
            return Some((img, false));
        }
        (known > 0).then_some((img, true))
    }

    fn into_job(
        self,
        regs: DbtRegs,
        image: DbtCacheImage,
        require_base: bool,
        live_space: Option<Weak<DbtSpace>>,
    ) -> PendingImage {
        let blocks = if self.grew_new {
            self.attempt.installed.saturating_add(self.src_new)
        } else {
            self.src_blocks
        };
        PendingImage {
            blocks,
            name: self.src.name(regs),
            image,
            regs,
            src: self.src,
            rejected: self.attempt.rejected,
            require_base,
            live_space,
        }
    }
}

struct FlushBatch {
    anon_before: usize,
    stores_before: u64,
    dir: Option<File>,
    published: HashSet<CString>,
    to_map: HashMap<(DiskKey, DbtRegs), (DiskSource, DbtCacheImage)>,
    live_updates: Vec<LivePublished>,
}

impl FlushBatch {
    fn new() -> Self {
        let (anon_before, stores_before) = appine_engine::dbt_template_stats();
        Self {
            anon_before,
            stores_before,
            dir: None,
            published: HashSet::new(),
            to_map: HashMap::new(),
            live_updates: Vec::new(),
        }
    }
}

fn group_attempts_by_key(
    sources: impl IntoIterator<Item = DiskSource>,
    attempts: &mut HashMap<DiskKey, Attempt>,
) -> HashMap<DiskKey, (AttemptSnapshot, Vec<DiskSource>)> {
    let mut grouped: HashMap<DiskKey, (AttemptSnapshot, Vec<DiskSource>)> = HashMap::new();
    for src in sources {
        let dkey = src.key();
        let entry = grouped.entry(dkey).or_insert_with(|| {
            let snap = attempts
                .get_mut(&dkey)
                .map_or_else(AttemptSnapshot::default, |attempt| {
                    attempt.resolve_async();
                    attempt.snapshot()
                });
            (snap, Vec::new())
        });
        if !entry.1.contains(&src) {
            entry.1.push(src);
        }
    }
    grouped
}

/// Drops superseded wider pre-carve spans within one `DiskKey`, then sorts and coalesces adjacent
/// contiguous sub-ranges (e.g. V8 `mremap(MREMAP_DONTUNMAP)` splits).
fn normalize_key_ranges(mut ranges: Vec<DiskSource>) -> Vec<DiskSource> {
    if ranges.len() <= 1 {
        return ranges;
    }
    let snapshot = ranges.clone();
    ranges.retain(|src| !snapshot.iter().any(|other| src.strictly_covers(other)));
    ranges.sort_unstable_by_key(|s| (s.dbt_source.start, s.dbt_source.len));
    let mut merged: Vec<DiskSource> = Vec::with_capacity(ranges.len());
    for src in ranges {
        if let Some(prev) = merged.last_mut() {
            let prev_end = prev.dbt_source.start.saturating_add(prev.dbt_source.len);
            if src.dbt_source.start <= prev_end {
                let end = prev_end.max(src.dbt_source.start.saturating_add(src.dbt_source.len));
                prev.dbt_source.len = end - prev.dbt_source.start;
                continue;
            }
        }
        merged.push(src);
    }
    merged
}

impl CacheHandle {
    fn lock_dir(&self) -> io::Result<File> {
        lock_cache_dir(&self.dir)
    }

    fn note_write_error(&self, errno: i32) -> bool {
        note_write_error(&self.read_only, errno)
    }

    fn snapshot_live_attempts(
        &self,
        space: &Arc<DbtSpace>,
        live_sources: &[DiskSource],
    ) -> Option<HashMap<DiskKey, (AttemptSnapshot, Vec<DiskSource>)>> {
        let key = Arc::as_ptr(space) as usize;
        let mut tracked = self.tracked.lock().unwrap();
        let state = tracked.get_mut(&key)?;
        Some(group_attempts_by_key(
            live_sources.iter().copied(),
            &mut state.attempts,
        ))
    }

    fn collect_persist_candidates(
        &self,
        space: &Arc<DbtSpace>,
        regs: DbtRegs,
        total: usize,
        grouped: HashMap<DiskKey, (AttemptSnapshot, Vec<DiskSource>)>,
    ) -> Vec<PersistCandidate> {
        let sources: Vec<(DiskKey, AttemptSnapshot, usize, Vec<DiskSource>)> = {
            let mut pending = self.pending.lock().unwrap();
            grouped
                .into_iter()
                .filter_map(|(dkey, (attempt, raw_ranges))| {
                    let ranges = normalize_key_ranges(raw_ranges);
                    if ranges.is_empty() {
                        return None;
                    }
                    let known = if attempt.rejected.is_some() {
                        0
                    } else {
                        attempt.installed.max(pending.known_blocks((dkey, regs)))
                    };
                    Some((dkey, attempt, known, ranges))
                })
                .collect()
        };
        struct RawCandidate {
            src: DiskSource,
            ranges: Vec<DiskSource>,
            attempt: AttemptSnapshot,
            known: usize,
            require_base: bool,
            threshold: usize,
            /// Minimum genuinely uncached blocks required for a template-imported delta merge
            /// (`Some` iff the source was template-imported in the current template generation).
            template_new_step: Option<usize>,
        }

        // Only eagerly prewarmed sources live directly in `space`'s table; template-imported
        // libraries materialize blocks on demand and must not inflate `loaded`.
        let loaded: usize = sources
            .iter()
            .filter(|(_, a, _, _)| a.template_import_gen.is_none())
            .map(|(_, a, _, _)| a.installed)
            .sum();
        let cur_gen = appine_engine::dbt_template_generation();
        let candidates: Vec<RawCandidate> = sources
            .into_iter()
            .filter_map(|(_, attempt, known, ranges)| {
                let template_imported = attempt.template_import_gen.is_some();
                let template_new_step = (known > 0 && attempt.template_import_gen == Some(cur_gen))
                    .then(|| template_growth_step(known));
                let require_base = attempt.installed > 0;
                let step = growth_step(known);
                let threshold = if known > 0 {
                    MIN_PERSIST_BLOCKS.max(known.saturating_add(step))
                } else {
                    MIN_PERSIST_BLOCKS
                };
                if template_imported {
                    let min_needed = template_new_step.map_or(threshold, |s| threshold.min(s));
                    if total < min_needed {
                        return None;
                    }
                } else if (require_base && total < loaded.saturating_add(step))
                    || (known > 0 && total < known.saturating_add(step))
                {
                    return None;
                }
                let src = DiskSource::union_hull(&ranges);
                Some(RawCandidate {
                    src,
                    ranges,
                    attempt,
                    known,
                    require_base,
                    threshold,
                    template_new_step,
                })
            })
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut flat: Vec<(DbtSource, usize)> = Vec::with_capacity(candidates.len());
        for (idx, c) in candidates.iter().enumerate() {
            for r in &c.ranges {
                flat.push((r.dbt_source, idx));
            }
        }
        flat.sort_unstable_by_key(|(s, _)| (s.start, s.len));
        let dbt_sources: Vec<DbtSource> = flat.iter().map(|(s, _)| *s).collect();
        let (counts, new_counts) = space.source_persist_counts(&dbt_sources);
        let mut cand_blocks = vec![0usize; candidates.len()];
        let mut cand_new = vec![0usize; candidates.len()];
        for ((_, idx), (cnt, new_cnt)) in flat.into_iter().zip(counts.into_iter().zip(new_counts)) {
            cand_blocks[idx] = cand_blocks[idx].saturating_add(cnt);
            cand_new[idx] = cand_new[idx].saturating_add(new_cnt);
        }
        candidates
            .into_iter()
            .zip(cand_blocks.into_iter().zip(cand_new))
            .filter_map(|(c, (src_blocks, src_new))| {
                let grew_total = src_blocks >= c.threshold;
                let grew_new = c.template_new_step.is_some_and(|s| src_new >= s);
                if !grew_total && !grew_new {
                    return None;
                }
                Some(PersistCandidate {
                    src: c.src,
                    ranges: c.ranges,
                    attempt: c.attempt,
                    known: c.known,
                    require_base: c.require_base,
                    grew_new,
                    src_blocks,
                    src_new,
                })
            })
            .collect()
    }

    fn enqueue_persist_candidates(
        &self,
        space: &Arc<DbtSpace>,
        regs: DbtRegs,
        total: usize,
        grouped: HashMap<DiskKey, (AttemptSnapshot, Vec<DiskSource>)>,
    ) -> bool {
        if !self.pending.lock().unwrap().has_room(1) {
            return false;
        }
        let candidates = self.collect_persist_candidates(space, regs, total, grouped);
        let mut enqueued = false;
        for cand in candidates {
            if !self.pending.lock().unwrap().has_room(1) {
                break;
            }
            let Some((image, job_require_base)) = cand.export(space, regs, cand.known) else {
                continue;
            };
            let len = image.as_bytes().len();
            let mut pending = self.pending.lock().unwrap();
            let latest_known = cand
                .attempt
                .installed
                .max(pending.known_blocks((cand.src.key(), regs)));
            if cand.superseded_by(latest_known) {
                continue;
            }
            if pending.has_room(len) {
                pending.bytes += len;
                pending
                    .items
                    .push(cand.into_job(regs, image, job_require_base, None));
                enqueued = true;
            }
        }
        enqueued
    }

    /// Exports and publishes live spaces one source at a time under `writer` so only a single
    /// exported `.dbt` image buffer resides in memory at once, ordering live spaces largest-first
    /// so smaller siblings sharing the same library skip redundant exports/merges.
    fn persist_live_spaces(&self, spaces: &[LiveSpaceSnapshot], hot_swap: Option<HotSwapOptions>) {
        debug_assert!(!crate::kernel::bkl_held());
        if self.read_only.load(Ordering::Relaxed) {
            return;
        }
        // Serializes pre-trim drains behind any in-flight quiescent live-persist drain before
        // `trim_dbt_pool()` clears `templates.arena`, preserving `writer -> tracked -> pending`.
        let _writer = self.writer.lock().unwrap();
        let mut batch = FlushBatch::new();
        self.drain_pending_into_batch(&mut batch, hot_swap);

        let mut order: Vec<(usize, usize)> = spaces
            .iter()
            .enumerate()
            .filter_map(|(idx, snap)| {
                if snap.sources.is_empty() {
                    return None;
                }
                let blocks = snap.space.upgrade()?.block_count();
                (blocks >= MIN_PERSIST_BLOCKS).then_some((idx, blocks))
            })
            .collect();
        order.sort_unstable_by(|a, b| b.1.cmp(&a.1));

        for (idx, _) in order {
            if self.read_only.load(Ordering::Relaxed) {
                break;
            }
            let snap = &spaces[idx];
            let Some(space) = snap.space.upgrade() else {
                continue;
            };
            let total = space.block_count();
            if total < MIN_PERSIST_BLOCKS {
                continue;
            }
            let Some(snapshots) = self.snapshot_live_attempts(&space, &snap.sources) else {
                continue;
            };
            for cand in self.collect_persist_candidates(&space, snap.regs, total, snapshots) {
                if self.read_only.load(Ordering::Relaxed) {
                    break;
                }
                let latest_known = if cand.attempt.rejected.is_none() {
                    let mut pending = self.pending.lock().unwrap();
                    cand.attempt
                        .installed
                        .max(pending.known_blocks((cand.src.key(), snap.regs)))
                } else {
                    0
                };
                if cand.superseded_by(latest_known) {
                    continue;
                }
                let Some((image, job_require_base)) = cand.export(&space, snap.regs, latest_known)
                else {
                    continue;
                };
                let job = cand.into_job(
                    snap.regs,
                    image,
                    job_require_base,
                    Some(Arc::downgrade(&space)),
                );
                let writing_idx = {
                    let mut pending = self.pending.lock().unwrap();
                    pending
                        .writing
                        .push(((job.src.key(), job.regs), job.blocks));
                    pending.writing.len() - 1
                };
                if !self.flush_one_job(&mut batch, job, writing_idx, hot_swap) {
                    break;
                }
            }
        }

        self.finish_flush_batch(batch, hot_swap, spaces);
    }

    fn flush_pending(&self) {
        // Also waits for a drain already in progress on a guest thread during Machine::drop or
        // Machine::trim_memory.
        let _writer = self.writer.lock().unwrap();
        let mut batch = FlushBatch::new();
        if !self.drain_pending_into_batch(&mut batch, None) {
            return;
        }
        self.finish_flush_batch(batch, None, &[]);
    }

    fn drain_pending_into_batch(
        &self,
        batch: &mut FlushBatch,
        hot_swap: Option<HotSwapOptions>,
    ) -> bool {
        let (jobs, base_idx) = {
            let mut pending = self.pending.lock().unwrap();
            let jobs = std::mem::take(&mut pending.items);
            pending.bytes = 0;
            let base_idx = pending.writing.len();
            pending.writing.extend(
                jobs.iter()
                    .map(|job| ((job.src.key(), job.regs), job.blocks)),
            );
            (jobs, base_idx)
        };
        if jobs.is_empty() {
            return false;
        }
        for (offset, job) in jobs.into_iter().enumerate() {
            if !self.flush_one_job(batch, job, base_idx + offset, hot_swap) {
                break;
            }
        }
        true
    }

    fn flush_one_job(
        &self,
        batch: &mut FlushBatch,
        job: PendingImage,
        writing_idx: usize,
        hot_swap: Option<HotSwapOptions>,
    ) -> bool {
        if self.read_only.load(Ordering::Relaxed) {
            return false;
        }
        // Acquire the directory lock lazily once per batch instead of per job.
        let locked = match &batch.dir {
            Some(file) => file,
            None => match self.lock_dir() {
                Ok(file) => batch.dir.insert(file),
                Err(err) => {
                    if let Some(code) = err.raw_os_error() {
                        self.note_write_error(code);
                    }
                    return false;
                }
            },
        };
        let result = self.write(locked, &job);
        let PendingImage {
            blocks,
            name,
            image,
            regs,
            src,
            live_space,
            ..
        } = job;
        let dkey = src.key();
        // Release the exported image buffer immediately before any post-write mmap/indexing.
        drop(image);
        if let Err(err) = &result
            && err.raw_os_error().is_some_and(|e| self.note_write_error(e))
        {
            return false;
        }
        let mut published_key = None;
        let mut map_bytes = None;
        let mut is_published = false;
        {
            let mut pending = self.pending.lock().unwrap();
            pending.writing[writing_idx].1 = 0;
            match result {
                Ok(WriteOutcome::Published { entries, bytes }) => {
                    pending.record_persisted((dkey, regs), entries);
                    batch.published.insert(name.clone());
                    published_key = Some((dkey, regs));
                    map_bytes = Some(bytes);
                    is_published = true;
                    if let Some(space) = live_space {
                        batch.live_updates.push(LivePublished {
                            space,
                            src,
                            regs,
                            entries,
                        });
                    }
                }
                Ok(WriteOutcome::Unchanged { entries, bytes }) => {
                    let merged_entries = blocks.max(entries);
                    pending.record_persisted((dkey, regs), merged_entries);
                    map_bytes = Some(bytes);
                    if let Some(space) = live_space {
                        batch.live_updates.push(LivePublished {
                            space,
                            src,
                            regs,
                            entries: merged_entries,
                        });
                    }
                }
                Ok(WriteOutcome::Skipped) | Err(_) => {}
            }
        }
        if let Some(key) = published_key {
            self.imported.lock().unwrap().remove(&key);
        }
        if let Some(opts) = hot_swap
            && let Some(bytes) = map_bytes
            && bytes > opts.mapped_min_bytes
        {
            let needs_map = is_published
                || self
                    .imported
                    .lock()
                    .unwrap()
                    .get((dkey, regs), appine_engine::dbt_template_generation())
                    .is_none();
            // Open and mmap while `flock` is still held so the published file cannot be
            // evicted before we pin its inode, then index it after dropping `dir`.
            if needs_map && let Ok((image, _)) = read_image(locked, &name, None) {
                batch.to_map.insert((dkey, regs), (src, image));
            }
        }
        true
    }

    fn finish_flush_batch(
        &self,
        mut batch: FlushBatch,
        hot_swap: Option<HotSwapOptions>,
        extra_live_spaces: &[LiveSpaceSnapshot],
    ) {
        // Run eviction (and stale `.tmp` cleanup) once per batch, exempting all images published
        // in this batch.
        if let Some(locked) = batch.dir.take() {
            if !batch.published.is_empty() {
                evict_exempt(
                    &locked,
                    |name| batch.published.contains(name),
                    MAX_CACHE_BYTES,
                    MAX_CACHE_FILES,
                );
            }
            drop(locked);
        }
        self.pending.lock().unwrap().writing.clear();
        self.finish_live_hot_swap(batch, hot_swap, extra_live_spaces);
    }

    /// Post-`flock` half of a flush batch: indexes newly published large `.dbt` files into
    /// `templates.mapped[]`, updates live `SpaceState::attempts` under `tracked`, marks exported
    /// live blocks `from_disk = 1`, and reclaims `templates.arena` (`RssAnon -> RssFile`).
    fn finish_live_hot_swap(
        &self,
        batch: FlushBatch,
        hot_swap: Option<HotSwapOptions>,
        extra_live_spaces: &[LiveSpaceSnapshot],
    ) {
        let FlushBatch {
            anon_before,
            stores_before,
            published,
            to_map,
            mut live_updates,
            ..
        } = batch;
        let had_published = !published.is_empty();
        let mut mapped_ok: HashMap<(DiskKey, DbtRegs), (usize, u64)> = HashMap::new();
        for ((dkey, regs), (src, image)) in to_map {
            if let Ok(MappedTemplateImport::Loaded {
                entries,
                generation: gen_after,
            }) = appine_engine::import_dbt_mapped_templates(image, &src.dbt_source, regs, None)
                && entries > 0
            {
                self.imported
                    .lock()
                    .unwrap()
                    .insert_ready((dkey, regs), entries, gen_after);
                mapped_ok.insert((dkey, regs), (entries, gen_after));
            }
        }
        // Sibling live spaces that skipped re-exporting an already-published large source still
        // benefit from `Attempt` updates and `from_disk = 1` marking once it is hot-swapped.
        if !mapped_ok.is_empty() {
            for snap in extra_live_spaces {
                for &src in &snap.sources {
                    if let Some(&(entries, _)) = mapped_ok.get(&(src.key(), snap.regs)) {
                        live_updates.push(LivePublished {
                            space: snap.space.clone(),
                            src,
                            regs: snap.regs,
                            entries,
                        });
                    }
                }
            }
        }
        if !live_updates.is_empty() {
            // Upgrade Weak<DbtSpace> outside `tracked` so dropping Arc<DbtSpace> never runs under
            // any cache lock; holding Arc<DbtSpace> also prevents pointer-reuse aliasing on `key`.
            let mut seen = HashSet::with_capacity(live_updates.len());
            let upgraded: Vec<(Arc<DbtSpace>, LivePublished)> = live_updates
                .into_iter()
                .filter_map(|info| {
                    let space = info.space.upgrade()?;
                    let dedup_key = (Arc::as_ptr(&space) as usize, info.src, info.regs);
                    seen.insert(dedup_key).then_some((space, info))
                })
                .collect();
            if !upgraded.is_empty() {
                let mut tracked = self.tracked.lock().unwrap();
                let mut mark_targets = Vec::new();
                for (space, info) in &upgraded {
                    let key = Arc::as_ptr(space) as usize;
                    let Some(state) = tracked.get_mut(&key) else {
                        continue;
                    };
                    let dkey = info.src.key();
                    let attempt = state.attempts.entry(dkey).or_default();
                    attempt.rejected = None;
                    if let Some(&(entries, gen_after)) = mapped_ok.get(&(dkey, info.regs)) {
                        attempt.installed = attempt.installed.max(entries);
                        attempt.template_import_gen = Some(gen_after);
                        mark_targets.push((Arc::clone(space), info.src.dbt_source));
                    } else {
                        attempt.installed = attempt.installed.max(info.entries);
                    }
                }
                drop(tracked);
                for (space, src) in mark_targets {
                    let _ = space.mark_source_from_disk(&src);
                }
                if hot_swap.is_some() {
                    for (space, _) in &upgraded {
                        space.seal_startup();
                    }
                }
            }
        }
        if hot_swap.is_some() {
            for snap in extra_live_spaces {
                if let Some(space) = snap.space.upgrade() {
                    space.seal_startup();
                }
            }
        }
        if let Some(opts) = hot_swap
            && (had_published || !mapped_ok.is_empty())
        {
            let (anon_now, stores_now) = appine_engine::dbt_template_stats();
            let anon_enough = !mapped_ok.is_empty()
                || anon_before >= opts.trim_anon_min_bytes
                || anon_now >= opts.trim_anon_min_bytes;
            if anon_enough && stores_now.saturating_sub(stores_before) < MIN_PERSIST_BLOCKS as u64 {
                appine_engine::trim_anon_templates();
            }
        }
    }

    fn write(&self, dir: &File, job: &PendingImage) -> io::Result<WriteOutcome> {
        let name = &job.name;
        let latest = match read_image(dir, name, None) {
            Ok((image, _)) => Some(image),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => None,
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOENT | libc::ELOOP | libc::EACCES)
                ) =>
            {
                None
            }
            Err(err) => return Err(err),
        };
        let merged = latest
            .as_ref()
            .filter(|old| job.accepts(old))
            .and_then(|old| old.merge(&job.image, &job.src.dbt_source, job.regs));
        let image = match &merged {
            Some(merged) => merged,
            None if job.require_base => return Ok(WriteOutcome::Skipped),
            None => &job.image,
        };
        let entries = image.entry_count();
        let bytes = image.as_bytes().len() as u64;
        if latest
            .as_ref()
            .is_some_and(|old| old.as_bytes() == image.as_bytes())
        {
            return Ok(WriteOutcome::Unchanged { entries, bytes });
        }
        if let Err(err) = publish_image(dir, name, image) {
            if err.raw_os_error() != Some(libc::ENOSPC) {
                return Err(err);
            }
            evict(dir, name, 0, 0);
            publish_image(dir, name, image)?;
        }
        Ok(WriteOutcome::Published { entries, bytes })
    }
}

fn open_cache_dir(path: &Path) -> io::Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || !trusted_owner_and_mode(&meta) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

/// Pin and validate the directory before locking it. All publication and eviction use this fd.
fn lock_cache_dir(path: &Path) -> io::Result<File> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    let dir = open_cache_dir(path)?;
    // SAFETY: dir owns the descriptor for the lifetime of the lock.
    if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(dir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuiescentAction {
    Idle(Instant),
    Settling(Instant),
    Trigger,
}

/// Tracks global Tier 1 anonymous template creation rate so the timer thread can trigger
/// background live `.dbt` persistence and `MAP_PRIVATE` hot-swap once cold startup settles, and
/// stop waking once idle.
pub(crate) struct QuiescentTracker {
    next: Option<Instant>,
    last_sample: Option<(Instant, u64)>,
    handled_stores: u64,
    quiet_since: Option<Instant>,
}

impl QuiescentTracker {
    pub fn new() -> Self {
        Self {
            next: None,
            last_sample: None,
            handled_stores: appine_engine::dbt_template_stats().1,
            quiet_since: None,
        }
    }

    fn poll(&mut self, now: Instant, stores: u64, persist_active: bool) -> QuiescentAction {
        let pending_stores = stores.saturating_sub(self.handled_stores);
        if pending_stores < GROWTH_BLOCKS as u64 {
            self.last_sample = Some((now, stores));
            self.quiet_since = None;
            return QuiescentAction::Idle(now + QUIESCENT_POLL_INTERVAL);
        }
        if persist_active {
            self.last_sample = Some((now, stores));
            self.quiet_since = None;
            return QuiescentAction::Settling(now + QUIESCENT_POLL_INTERVAL);
        }
        let Some((prev_time, prev_stores)) = self.last_sample else {
            self.last_sample = Some((now, stores));
            self.quiet_since = None;
            return QuiescentAction::Settling(now + QUIESCENT_POLL_INTERVAL);
        };
        let elapsed = now.saturating_duration_since(prev_time);
        if elapsed < QUIESCENT_POLL_INTERVAL / 2 {
            return QuiescentAction::Settling(prev_time + QUIESCENT_POLL_INTERVAL);
        }
        let delta = stores.saturating_sub(prev_stores);
        let rate_per_sec = (u128::from(delta) * 1_000_000_000) / elapsed.as_nanos().max(1);
        self.last_sample = Some((now, stores));
        if rate_per_sec >= u128::from(QUIESCENT_MAX_RATE_PER_SEC) {
            self.quiet_since = None;
            return QuiescentAction::Settling(now + QUIESCENT_POLL_INTERVAL);
        }
        let quiet_since = *self.quiet_since.get_or_insert(prev_time);
        if now.saturating_duration_since(quiet_since) >= QUIESCENT_SETTLE_DURATION {
            self.handled_stores = stores;
            self.quiet_since = None;
            return QuiescentAction::Trigger;
        }
        QuiescentAction::Settling(now + QUIESCENT_POLL_INTERVAL)
    }
}

/// Collects deduplicated live `(Weak<DbtSpace>, DbtRegs, Vec<DiskSource>)` snapshots under the BKL
/// without pinning any `DbtSpace` or running engine exports on the BKL.
pub(crate) fn collect_live_disk_spaces(k: &crate::kernel::Kernel) -> Vec<LiveSpaceSnapshot> {
    let mut seen_mm = HashSet::new();
    let mut seen_space = HashSet::new();
    let mut spaces = Vec::new();
    for task in k.tasks.values() {
        let Ok(res) = task.res.try_borrow() else {
            continue;
        };
        let mm = res.mm.clone();
        drop(res);
        if !seen_mm.insert(Rc::as_ptr(&mm)) {
            continue;
        }
        let Ok(mm) = mm.try_borrow() else {
            continue;
        };
        if let Some(snap) = mm.live_disk_persist_snapshot()
            && seen_space.insert(Weak::as_ptr(&snap.space) as usize)
        {
            spaces.push(snap);
        }
    }
    spaces
}

/// Periodic timer-thread check for quiescent live `.dbt` export and `MAP_PRIVATE` hot-swap.
/// Runs in microseconds under the BKL and dispatches all export/disk I/O onto a background worker.
pub(crate) fn check_quiescent(
    k: &mut crate::kernel::Kernel,
    shared: &crate::kernel::Shared,
) -> Option<Instant> {
    let cache = k.dbt_cache.clone()?;
    if k.shutting_down || k.stopping || cache.is_read_only() {
        k.dbt_quiescent.next = None;
        return None;
    }
    let now = Instant::now();
    if let Some(next) = k.dbt_quiescent.next
        && now < next
    {
        return Some(next);
    }
    let (_, stores) = appine_engine::dbt_template_stats();
    if k.dbt_quiescent.next.is_none() {
        // Woke after sleeping: reset the rate window so we measure a real ~1s interval before
        // declaring quiescence.
        k.dbt_quiescent.last_sample = None;
        k.dbt_quiescent.quiet_since = None;
    }
    let due = match k
        .dbt_quiescent
        .poll(now, stores, cache.is_live_persist_active())
    {
        QuiescentAction::Settling(due) => {
            // Keep ticking even when all guest threads are asleep so an idle app that just
            // finished cold startup still completes its settling window and persists to disk.
            k.dbt_quiescent.next = Some(due);
            return Some(due);
        }
        QuiescentAction::Idle(due) => due,
        QuiescentAction::Trigger => {
            let spaces = collect_live_disk_spaces(k);
            if !spaces.is_empty() {
                let _ = cache.spawn_live_persist(spaces);
            }
            now + QUIESCENT_POLL_INTERVAL
        }
    };
    let all_sleeping = || k.tasks.values().all(|t| t.sleeping.load(Ordering::SeqCst));
    if all_sleeping() && shared.stop_checks(all_sleeping) {
        k.dbt_quiescent.next = None;
        return None;
    }
    k.dbt_quiescent.next = Some(due);
    Some(due)
}

enum WriteOutcome {
    Skipped,
    Unchanged { entries: usize, bytes: u64 },
    Published { entries: usize, bytes: u64 },
}

/// Export a qualifying source image for deferred publication, returning `(image, require_base)`.
/// Prewarmed blocks do not enter the global template arena (so grown prewarmed/pooled spaces fall
/// back to a `require_base` delta when standalone export does not qualify), and template-imported
/// libraries with unchanged template generation export only newly translated (`!from_disk`) blocks.
fn create_temp(fd: RawFd) -> io::Result<(CString, File)> {
    loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = CString::new(format!(".appine-dbt-{}-{seq}.tmp", std::process::id())).unwrap();
        match appine_hal::open_at(
            fd,
            &name,
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW,
            0o600,
        ) {
            Ok(file) => return Ok((name, file)),
            Err(libc::EEXIST) => continue,
            Err(err) => return Err(io::Error::from_raw_os_error(err)),
        }
    }
}

fn publish_image(dir: &File, name: &CStr, image: &DbtCacheImage) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    let (tmp, mut file) = create_temp(fd)?;
    let result = file.write_all(image.as_bytes()).and_then(|()| {
        // SAFETY: both names are live C strings relative to the same pinned directory.
        if unsafe { libc::renameat(fd, tmp.as_ptr(), fd, name.as_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    });
    if result.is_err() {
        let _ = appine_hal::unlink_at(fd, &tmp);
    }
    result
}

fn trusted_owner_and_mode(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    meta.mode() & 0o022 == 0 && meta.uid() == unsafe { libc::geteuid() }
}

fn read_image(
    dir: &File,
    name: &CStr,
    touch_before: Option<SystemTime>,
) -> io::Result<(DbtCacheImage, Option<File>)> {
    let file = appine_hal::open_at(
        dir.as_raw_fd(),
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(io::Error::from_raw_os_error)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || !trusted_owner_and_mode(&meta)
        || !(DISK_HEADER_BYTES as u64..=MAX_IMAGE_BYTES).contains(&meta.len())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let len = meta.len() as usize;
    // SAFETY: cache files belong to the trusted host store, outside all guest mappings and
    // namespace operations, and publication uses atomic temp-file + renameat (never modifying an
    // existing inode in place). The engine validates the entire immutable mapping before use.
    let image = unsafe { DbtCacheImage::from_trusted_file(file.as_raw_fd(), len)? };
    let touch = touch_before
        .filter(|&cutoff| meta.modified().is_ok_and(|mtime| mtime <= cutoff))
        .map(|_| file);
    Ok((image, touch))
}

type ImageVisitor<'a> = dyn FnMut(&CStr, &libc::stat) + 'a;

/// Remove stale temporary files. Eviction also needs the metadata of completed images.
fn scan_cache_dir(dir: &File, mut visit_image: Option<&mut ImageVisitor<'_>>) {
    let Ok(copy) = dir.try_clone() else { return };
    // SAFETY: fdopendir takes ownership of the duplicate only on success.
    let entries = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if entries.is_null() {
        return;
    }
    let _ = copy.into_raw_fd();
    // SAFETY: entries is a live stream. The duplicate shares the directory offset with dir,
    // so a previous scan may have left it at EOF.
    unsafe { libc::rewinddir(entries) };
    let fd = dir.as_raw_fd();
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    // SAFETY: each entry and its NUL-terminated name are used before the next readdir call.
    while let Some(entry) = unsafe { libc::readdir(entries).as_ref() } {
        let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) };
        let raw = name.to_bytes();
        let temp = raw.starts_with(b".appine-dbt-") && raw.ends_with(b".tmp");
        if !temp && (visit_image.is_none() || !raw.ends_with(b".dbt")) {
            continue;
        }
        // SAFETY: st is plain integer metadata and fstatat writes it through a valid pointer.
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } < 0
            || st.st_mode & libc::S_IFMT != libc::S_IFREG
        {
            continue;
        }
        if temp {
            if st.st_mtime < now - 60 {
                let _ = appine_hal::unlink_at(fd, name);
            }
        } else if let Some(visit) = &mut visit_image {
            visit(name, &st);
        }
    }
    // SAFETY: the stream owns the duplicate and is closed exactly once.
    unsafe { libc::closedir(entries) };
}

fn evict_exempt(dir: &File, is_exempt: impl Fn(&CStr) -> bool, max_bytes: u64, max_files: usize) {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut count = 0;
    scan_cache_dir(
        dir,
        Some(&mut |name, st| {
            count += 1;
            let size = st.st_size as u64;
            bytes = bytes.saturating_add(size);
            if !is_exempt(name) {
                files.push(((st.st_mtime, st.st_mtime_nsec), name.to_owned(), size));
            }
        }),
    );
    if bytes <= max_bytes && count <= max_files {
        return;
    }
    files.sort_unstable();
    for (_, path, size) in files {
        if count <= max_files.saturating_mul(3) / 4 && bytes <= max_bytes.saturating_mul(3) / 4 {
            break;
        }
        if appine_hal::unlink_at(dir.as_raw_fd(), &path)
            .err()
            .is_none_or(|e| e == libc::ENOENT)
        {
            count -= 1;
            bytes -= size;
        }
    }
}

fn evict(dir: &File, newest: &CStr, max_bytes: u64, max_files: usize) {
    evict_exempt(dir, |name| name == newest, max_bytes, max_files);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExitStatus, Machine, MachineOptions, Stdio, Store, Tier};
    use std::path::Path;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            loop {
                let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let path =
                    std::env::temp_dir().join(format!("appine-dbt-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create test directory: {e}"),
                }
            }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Each synthetic block emits 12 host words (48 B) after D4-b's 1-word R_CHAIN links so 700+
    // blocks reliably exceed MIN_PERSIST_HOST_BYTES (32 KiB).
    const TEST_BLOCK_INSNS: [u32; 6] = [
        0x9100_0400, // add x0, x0, #1
        0x9100_0529, // add x9, x9, #1
        0x9100_0529, // add x9, x9, #1
        0x9100_0529, // add x9, x9, #1
        0x9100_0529, // add x9, x9, #1
        0x1400_0001, // b next
    ];

    fn executable(blocks: u32, result: u32) -> Vec<u8> {
        let mut words = vec![0xd2800000]; // mov x0, #0
        for _ in 0..blocks {
            words.extend(TEST_BLOCK_INSNS);
        }
        words.extend([
            0xd1000000 | ((blocks - result) << 10),
            0xd2800ba8,
            0xd4000001,
        ]);
        let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        crate::loader::tests::tiny_elf(2, &bytes)
    }

    fn boot(path: &Path, expect: i32) -> u64 {
        let machine = Machine::start(&MachineOptions {
            tier: Tier::Dbt,
            rootfs: Some(path.into()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(b"/program", &[b"/program".to_vec()], &[], Stdio::Host)
            .unwrap();
        assert_eq!(machine.wait(pid), ExitStatus::Exited(expect));
        machine.dbt_stats().unwrap().blocks
    }

    // Pool trimming and exact cold-start counters require an isolated process with the host fault
    // guard enabled (as in release builds) so prewarming runs.
    fn isolated() -> bool {
        if std::env::var_os("APPINE_TEST_DISK_CACHE_CHILD").is_some() {
            return true;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("APPINE_TEST_DISK_CACHE_CHILD", "1")
            .env("APPINE_ON_BUG", "kill")
            .status()
            .unwrap();
        assert!(status.success());
        false
    }

    #[test]
    fn store_cache_survives_boot_recovers_and_tracks_replacement() {
        if !appine_engine::Dbt::is_supported() {
            return;
        }
        if !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        let cache = dir.0.join("dbt-cache");
        crate::write_file(&dir.0, "/program", &executable(1, 0), 0o755, true, 0, 0).unwrap();
        boot(&dir.0, 0);
        assert!(!cache.exists());

        crate::write_file(&dir.0, "/program", &executable(900, 0), 0o755, true, 0, 0).unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        let mut files = fs::read_dir(&cache).unwrap();
        let path = files.next().unwrap().unwrap().path();
        assert_eq!(path.extension().unwrap(), "dbt");
        assert!(files.next().is_none());
        let ino = fs::metadata(&path).unwrap().ino();
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);

        fs::write(&path, b"truncated").unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        assert!(fs::metadata(&path).unwrap().len() > 32 * 1024);
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);

        crate::write_file(&dir.0, "/program", &executable(900, 7), 0o755, true, 0, 0).unwrap();
        appine_engine::trim_dbt_pool();
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..3).map(|_| scope.spawn(|| boot(&dir.0, 7))).collect();
            let translated: u64 = workers.into_iter().map(|w| w.join().unwrap()).sum();
            assert!(translated >= 900);
        });
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 7), 0);
    }

    #[test]
    fn symlinked_cache_directory_refuses_reads_and_writes() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        crate::write_file(&dir.0, "/program", &executable(900, 0), 0o755, true, 0, 0).unwrap();
        assert!(boot(&dir.0, 0) >= 900);
        let cache = dir.0.join("dbt-cache");
        let external = Temp::new();
        let target = external.0.join("target");
        fs::rename(&cache, &target).unwrap();
        std::os::unix::fs::symlink(&target, &cache).unwrap();
        let file = fs::read_dir(&target)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let unrelated = target.join("foo.tmp");
        File::create(&unrelated)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        fs::remove_file(file).unwrap();
        appine_engine::trim_dbt_pool();
        assert!(boot(&dir.0, 0) >= 900);
        assert!(unrelated.exists());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    }

    const PC: u64 = 0x400000;
    const BLOCKS: u32 = 900;

    fn map_program(mm: &mut crate::mm::Mm, path: &Path) {
        map_program_file(mm, &File::open(path).unwrap());
    }

    fn map_program_file(mm: &mut crate::mm::Mm, file: &File) {
        use crate::mm::flags;
        mm.mmap(
            PC,
            file.metadata().unwrap().len(),
            appine_engine::prot::READ | appine_engine::prot::EXEC,
            flags::MAP_FIXED | flags::MAP_PRIVATE,
            Some((file.as_raw_fd(), 0, false)),
        )
        .unwrap();
        mm.sync_except(None);
    }

    fn run_blocks(mm: &crate::mm::Mm, cs: &crate::mm::CodeSpace, skip: u32, result: u64) {
        let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
        cpu.state_mut().pc = PC + 0x78;
        if skip > 0 {
            cpu.state_mut().pc += 4 + (TEST_BLOCK_INSNS.len() as u64 * 4) * u64::from(skip);
        }
        cpu.state_mut().x[0] = u64::from(skip);
        let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
        assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], result);
    }

    fn translated_program(dir: &Temp, blocks: u32) -> (Arc<DbtSpace>, DiskSource) {
        let file = dir.0.join("program");
        fs::write(&file, executable(blocks, blocks)).unwrap();
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        let len = fs::metadata(file).unwrap().len();
        let src = DiskSource::new(
            PC,
            len.next_multiple_of(appine_engine::PAGE_SIZE),
            (1, 2, 0),
            (3, 4, len),
        );
        run_blocks(&mm, &cs, 0, u64::from(blocks));
        (cs.space.clone(), src)
    }

    #[test]
    fn enqueue_releases_space_before_flushing_image() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let (space, src) = translated_program(&dir, BLOCKS);
        let weak = Arc::downgrade(&space);
        assert_eq!(Arc::strong_count(&space), 1);
        assert!(cache.enqueue_persist(&space, DbtRegs::Default, [src].into_iter()));
        assert_eq!(Arc::strong_count(&space), 1);
        drop(space);
        assert!(weak.upgrade().is_none());
        assert!(!cache.dir.exists());

        cache.flush_pending();
        let loaded = cache.read_for_load(&[src], DbtRegs::Default).pop().unwrap();
        let LoadedPayload::Prewarm(Ok(valid)) = loaded.payload else {
            panic!("expected validated prewarm image");
        };
        assert!(
            appine_engine::import_dbt_templates(
                valid.as_image(),
                &src.dbt_source,
                DbtRegs::Default
            )
            .unwrap()
                >= BLOCKS as usize
        );
    }

    #[test]
    fn prewarmed_delta_requires_and_grows_the_latest_image() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        let dir = Temp::new();
        let store = Store::create(&dir.0).unwrap();
        let (_, mut file) = store
            .create_file(crate::vfs::store::ROOT, b"program", 0o755, 0, 0)
            .unwrap();
        file.write_all(&executable(BLOCKS + 300, 0)).unwrap();
        drop(store);
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let cold_mapping = || {
            appine_engine::trim_dbt_pool();
            let mut mm = crate::mm::Mm::new();
            map_program_file(&mut mm, &file);
            let cs = mm
                .code_space(&crate::mm::CodeGroups::default(), Some(&cache))
                .unwrap();
            assert_eq!(cs.space.block_count(), 0);
            let load = mm.take_disk_loads().unwrap();
            assert_eq!(load.sources.len(), 1);
            (mm, cs, load.sources[0], load.regs)
        };
        let (mm, cs, src, regs) = cold_mapping();
        run_blocks(&mm, &cs, 300, 0);
        let installed = cs.space.block_count();
        drop(cs);
        drop(mm);
        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        let base = fs::read(&path).unwrap();

        for remove_base in [true, false] {
            let (mm, cs, src, regs) = cold_mapping();
            let mut loaded = cache.read_for_load(&[src], regs).pop().unwrap();
            cache.install_loaded(&cs.space, mm.mmu(), regs, &mut loaded);
            assert_eq!(cs.space.block_count(), installed);
            run_blocks(&mm, &cs, 0, 0);
            assert!(cs.space.block_count() >= installed + GROWTH_BLOCKS);
            crate::mm::defer_unmaps();
            drop(cs);
            drop(mm);
            {
                let pending = cache.pending.lock().unwrap();
                assert_eq!(pending.items.len(), 1);
                assert!(pending.items[0].require_base);
            }
            if remove_base {
                fs::remove_file(&path).unwrap();
            }
            crate::mm::release_unmapped();
            if remove_base {
                assert!(!path.exists());
                fs::write(&path, &base).unwrap();
            }
        }
        assert!(fs::metadata(path).unwrap().len() > base.len() as u64);
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
    }

    fn with_ino(mut src: DiskSource, ino: u64) -> DiskSource {
        src.dbt_source.id[1] = ino;
        src
    }

    #[test]
    fn failed_or_dropped_pending_image_allows_subsequent_persist() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let (space, src) = translated_program(&dir, BLOCKS);
        let regs = DbtRegs::Default;
        let enqueue =
            |cache: &DbtDiskCache, src| cache.enqueue_persist(&space, regs, [src].into_iter());

        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        for i in 0..MAX_PENDING_IMAGES {
            assert!(enqueue(&cache, with_ino(src, 100 + i as u64)));
        }
        assert!(!enqueue(&cache, src));
        assert!(
            !cache
                .pending
                .lock()
                .unwrap()
                .persisted
                .contains_key(&(src.key(), regs))
        );
        cache.flush_pending();
        assert!(cache.read_for_load(&[src], regs).is_empty());
        assert!(enqueue(&cache, src));
        assert!(!enqueue(&cache, src));
        std::thread::scope(|scope| {
            // Hold publication at the directory lock after the writer takes the batch.
            let dir_lock = cache.lock_dir().unwrap();
            scope.spawn(|| cache.flush_pending());
            let start = std::time::Instant::now();
            while cache.pending.lock().unwrap().writing.is_empty() {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::yield_now();
            }
            assert!(!enqueue(&cache, src));
            drop(dir_lock);
        });
        assert_eq!(cache.read_for_load(&[src], regs).len(), 1);

        let cache = DbtDiskCache::new(dir.0.join("blocked"));
        File::create(&cache.dir).unwrap();
        assert!(enqueue(&cache, src));
        cache.flush_pending();
        assert!(!cache.read_only.load(Ordering::Relaxed));
        assert!(
            !cache
                .pending
                .lock()
                .unwrap()
                .persisted
                .contains_key(&(src.key(), regs))
        );
        fs::remove_file(&cache.dir).unwrap();
        assert!(enqueue(&cache, src));
        cache.flush_pending();
        assert_eq!(cache.read_for_load(&[src], regs).len(), 1);
        assert!(!enqueue(&cache, src));
    }

    #[test]
    fn persisted_map_is_bounded() {
        let mut pending = PendingQueue::default();
        let key = |ino| {
            (
                DiskSource::new(PC, 4096, (1, ino, 0), (3, 4, 4096)).key(),
                DbtRegs::Default,
            )
        };
        for ino in 0..MAX_PERSISTED_ENTRIES as u64 {
            pending.record_persisted(key(ino), 900);
        }
        pending.record_persisted(key(1), 850);
        assert_eq!(pending.known_blocks(key(0)), 900);
        pending.record_persisted(key(MAX_PERSISTED_ENTRIES as u64), 1000);
        assert_eq!(pending.persisted.len(), MAX_PERSISTED_ENTRIES);
        assert_eq!(pending.known_blocks(key(2)), 0);
        assert_eq!(pending.known_blocks(key(1)), 900);
        assert_eq!(pending.known_blocks(key(0)), 900);
    }

    #[test]
    fn pending_images_are_bounded_by_count_and_bytes() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        for blocks in [BLOCKS, 150_000] {
            appine_engine::trim_dbt_pool();
            let dir = Temp::new();
            let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
            let (space, src) = translated_program(&dir, blocks);
            let enqueue = |ino| {
                let src = with_ino(src, ino);
                cache.enqueue_persist(&space, DbtRegs::Default, [src].into_iter())
            };
            assert!(enqueue(0));
            let len = cache.pending.lock().unwrap().items[0]
                .image
                .as_bytes()
                .len();
            let limit = MAX_PENDING_IMAGES.min(MAX_PENDING_BYTES / len);
            if blocks == BLOCKS {
                assert_eq!(limit, MAX_PENDING_IMAGES);
            } else {
                assert!(limit < MAX_PENDING_IMAGES);
            }
            for ino in 1..limit {
                assert!(enqueue(ino as u64));
            }
            assert!(!enqueue(limit as u64));
            {
                let pending = cache.pending.lock().unwrap();
                assert_eq!(pending.items.len(), limit);
                assert_eq!(pending.bytes, limit * len);
            }
            cache.flush_pending();
            let pending = cache.pending.lock().unwrap();
            assert!(pending.items.is_empty());
            assert_eq!(pending.bytes, 0);
        }
    }

    #[test]
    fn pooled_space_persists_newly_eligible_source() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let file = dir.0.join("program");
        fs::write(&file, executable(BLOCKS, 0)).unwrap();
        let groups = crate::mm::CodeGroups::default();
        let mut prior = 0;
        for skip in [800, 0] {
            let mut mm = crate::mm::Mm::new();
            mm.exe = Some(0xfeed1234);
            map_program(&mut mm, &file);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            assert_eq!(cs.space.block_count(), prior);
            if prior != 0 {
                assert!(mm.take_disk_loads().is_none());
                assert!(!cache.dir.exists());
            }
            run_blocks(&mm, &cs, skip, 0);
            prior = cs.space.block_count();
            if skip > 0 {
                assert!((1..MIN_PERSIST_BLOCKS).contains(&prior));
            } else {
                assert!(prior >= MIN_PERSIST_BLOCKS);
            }
        }
        assert_eq!(fs::read_dir(&cache.dir).unwrap().count(), 1);
        assert!(cache.tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn warm_pooled_space_skips_redundant_export_and_persists_on_growth() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let store = Store::create(&dir.0).unwrap();
        let (_, mut file) = store
            .create_file(crate::vfs::store::ROOT, b"program", 0o755, 0, 0)
            .unwrap();
        file.write_all(&executable(BLOCKS + 300, 0)).unwrap();
        drop(store);
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let attach = || {
            let mut mm = crate::mm::Mm::new();
            mm.exe = Some(0xfeed1234);
            map_program_file(&mut mm, &file);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            (mm, cs)
        };

        let (mut mm, cs) = attach();
        assert_eq!(cs.space.block_count(), 0);
        let path = {
            let loads = mm.take_disk_loads().unwrap();
            cache
                .dir
                .join(loads.sources[0].name(loads.regs).to_str().unwrap())
        };
        run_blocks(&mm, &cs, 300, 0);
        let base_blocks = cs.space.block_count();
        assert!(base_blocks >= BLOCKS as usize);
        drop(cs);
        drop(mm);
        let base = fs::metadata(&path).unwrap();

        for skip in [300, 0] {
            let (mut mm, cs) = attach();
            assert_eq!(cs.space.block_count(), base_blocks);
            assert!(mm.take_disk_loads().is_none());
            run_blocks(&mm, &cs, skip, 0);
            if skip > 0 {
                assert_eq!(cs.space.block_count(), base_blocks);
            } else {
                assert!(cs.space.block_count() >= base_blocks + GROWTH_BLOCKS);
            }
            crate::mm::defer_unmaps();
            drop(cs);
            drop(mm);
            {
                let pending = cache.pending.lock().unwrap();
                if skip > 0 {
                    assert!(pending.items.is_empty());
                } else {
                    assert_eq!(pending.items.len(), 1);
                    assert!(!pending.items[0].require_base);
                }
            }
            crate::mm::release_unmapped();
            let current = fs::metadata(&path).unwrap();
            if skip > 0 {
                assert_eq!(current.ino(), base.ino());
                assert_eq!(current.modified().unwrap(), base.modified().unwrap());
            } else {
                assert!(current.len() > base.len());
            }
        }
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
    }

    #[test]
    fn prewarmed_pooled_space_persists_delta_growth() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        let dir = Temp::new();
        let store = Store::create(&dir.0).unwrap();
        let (_, mut file) = store
            .create_file(crate::vfs::store::ROOT, b"program", 0o755, 0, 0)
            .unwrap();
        file.write_all(&executable(BLOCKS + 300, 0)).unwrap();
        drop(store);
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let attach = || {
            let mut mm = crate::mm::Mm::new();
            mm.exe = Some(0xfeed9999);
            map_program_file(&mut mm, &file);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            (mm, cs)
        };

        // Seed the on-disk image with the tail (~900 blocks), then drop the pool and arena.
        let (mut mm, cs) = attach();
        let loads = mm.take_disk_loads().unwrap();
        let src = loads.sources[0];
        let regs = loads.regs;
        run_blocks(&mm, &cs, 300, 0);
        let installed = cs.space.block_count();
        drop(cs);
        drop(mm);
        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        let base_len = fs::metadata(&path).unwrap().len();
        appine_engine::trim_dbt_pool();

        // Run 1 prewarms from disk (blocks are not in the global template arena), does not grow,
        // and returns the space to the pool.
        let fresh_cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let attach_fresh = || {
            let mut mm = crate::mm::Mm::new();
            mm.exe = Some(0xfeed9999);
            map_program_file(&mut mm, &file);
            let cs = mm.code_space(&groups, Some(&fresh_cache)).unwrap();
            (mm, cs)
        };
        {
            let (mut mm, cs) = attach_fresh();
            assert_eq!(cs.space.block_count(), 0);
            let load = mm.take_disk_loads().unwrap();
            let mut loaded = fresh_cache.read_for_load(&[src], regs).pop().unwrap();
            assert!(loaded.src == load.sources[0]);
            fresh_cache.install_loaded(&cs.space, mm.mmu(), regs, &mut loaded);
            assert_eq!(cs.space.block_count(), installed);
            run_blocks(&mm, &cs, 300, 0);
            assert_eq!(cs.space.block_count(), installed);
        }

        // Run 2 reuses the pooled space (installed == 0) and translates ~300 new blocks (< 512),
        // falling back to a require_base delta export that merges onto the on-disk base.
        let (mut mm, cs) = attach_fresh();
        assert_eq!(cs.space.block_count(), installed);
        assert!(mm.take_disk_loads().is_none());
        run_blocks(&mm, &cs, 0, 0);
        assert!(cs.space.block_count() >= installed + GROWTH_BLOCKS);
        crate::mm::defer_unmaps();
        drop(cs);
        drop(mm);
        {
            let pending = fresh_cache.pending.lock().unwrap();
            assert_eq!(pending.items.len(), 1);
            assert!(pending.items[0].require_base);
        }
        crate::mm::release_unmapped();
        assert!(fs::metadata(&path).unwrap().len() > base_len);
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
    }

    #[test]
    fn rejected_load_enqueues_repair_despite_inflight_job() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let (space1, src) = translated_program(&dir, BLOCKS);
        assert!(cache.enqueue_persist(&space1, regs, [src].into_iter()));
        assert_eq!(cache.pending.lock().unwrap().items.len(), 1);

        // Build a second space that rejects a mismatched image while space1's job is still queued.
        let file = dir.0.join("program-repair");
        fs::write(&file, executable(BLOCKS, 7)).unwrap();
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);
        // SAFETY: test passes a synthetic corrupted image to trigger rejection before execution.
        let bad = unsafe { DbtCacheImage::from_trusted_storage(vec![0u8; DISK_HEADER_BYTES]) };
        let mut loaded = LoadedImage::new(
            src,
            LoadedPayload::Prewarm(bad.validate(src.dbt_source, regs)),
            None,
        );
        cache.install_loaded(&cs.space, mm.mmu(), regs, &mut loaded);
        assert!(!loaded.installed);
        run_blocks(&mm, &cs, 0, 7);

        assert!(cache.enqueue_persist(&cs.space, regs, [src].into_iter()));
        let pending = cache.pending.lock().unwrap();
        assert_eq!(pending.items.len(), 2);
        assert!(pending.items[1].rejected.is_some());
        assert!(!pending.items[1].require_base);
    }

    #[test]
    fn warm_pooled_space_skips_disk_load_for_existing_source_on_exec_change() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let (space, existing) = translated_program(&dir, BLOCKS);
        let mut main = existing;
        main.dbt_source.start += main.dbt_source.len;
        let mut new = main;
        new.dbt_source.start += new.dbt_source.len;
        assert!(
            cache
                .record_sources(&space, &[main], None, true, false)
                .is_empty()
        );
        let fresh = cache.record_sources(&space, &[main, existing, new], None, true, true);
        assert!(fresh == [new]);

        // Late-mapped shared libraries have their pooled blocks parked during dbt_recheck before
        // the dynamic linker maps them; warm exec_changed loads must skip those too.
        appine_engine::trim_dbt_pool();
        let main_path = dir.0.join("main");
        let late_path = dir.0.join("late");
        fs::write(&main_path, executable(16, 0)).unwrap();
        fs::write(&late_path, executable(BLOCKS, 0)).unwrap();
        let main_len = fs::metadata(&main_path).unwrap().len();
        let late_len = fs::metadata(&late_path).unwrap().len();
        let late_pc = PC + 0x400000;
        let map_at = |mm: &mut crate::mm::Mm, path: &Path, addr: u64| {
            use crate::mm::flags;
            let file = File::open(path).unwrap();
            mm.mmap(
                addr,
                file.metadata().unwrap().len(),
                appine_engine::prot::READ | appine_engine::prot::EXEC,
                flags::MAP_FIXED | flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), 0, false)),
            )
            .unwrap();
            mm.sync_except(None);
        };
        let run_at = |mm: &crate::mm::Mm, space: &Arc<DbtSpace>, addr: u64| {
            let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
            cpu.state_mut().pc = addr + 0x78;
            let mut runner = appine_engine::Dbt::attach(space, 0).unwrap();
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], 0);
        };
        let main_src = DiskSource::new(
            PC,
            main_len.next_multiple_of(appine_engine::PAGE_SIZE),
            (1, 10, 0),
            (3, 4, main_len),
        );
        let late_src = DiskSource::new(
            late_pc,
            late_len.next_multiple_of(appine_engine::PAGE_SIZE),
            (1, 11, 0),
            (3, 4, late_len),
        );
        let key = 0xfeed5678;
        {
            let mut mm = crate::mm::Mm::new();
            map_at(&mut mm, &main_path, PC);
            map_at(&mut mm, &late_path, late_pc);
            let space = Arc::new(DbtSpace::new(key, DbtRegs::Default).unwrap());
            run_at(&mm, &space, PC);
            run_at(&mm, &space, late_pc);
            assert!(space.source_block_count(&late_src.dbt_source) >= BLOCKS as usize);
            space.set_sources(&[main_src.dbt_source, late_src.dbt_source]);
        }
        let mut mm = crate::mm::Mm::new();
        map_at(&mut mm, &main_path, PC);
        let space = Arc::new(DbtSpace::new(key, DbtRegs::Default).unwrap());
        space.trust(&[main_src.dbt_source]);
        assert!(
            cache
                .record_sources(&space, &[main_src], None, true, false)
                .is_empty()
        );
        run_at(&mm, &space, PC);
        assert_eq!(space.source_block_count(&late_src.dbt_source), 0);
        assert!(space.has_source_blocks(&late_src.dbt_source));
        let fresh = cache.record_sources(&space, &[main_src, late_src, new], None, true, true);
        assert!(fresh == [new]);
    }

    #[test]
    fn replaced_mapping_rejects_pending_image_and_exports_only_its_current_source() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let a = dir.0.join("a");
        let b = dir.0.join("b");
        fs::write(&a, executable(BLOCKS, 0)).unwrap();
        fs::write(&b, executable(BLOCKS, 7)).unwrap();
        {
            let mut mm = crate::mm::Mm::new();
            map_program(&mut mm, &a);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            run_blocks(&mm, &cs, 0, 0);
        }
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &a);
        let cs = mm.code_space(&groups, Some(&cache)).unwrap();
        let load = mm.take_disk_loads().unwrap();
        let hits = cache.read_for_load(&load.sources, load.regs);
        assert_eq!(hits.len(), 1);
        let old = hits[0].src;
        assert!(mm.accepts_disk_load(&load.space, old));
        let name = |src: DiskSource| cache.dir.join(src.name(load.regs).to_str().unwrap());
        fs::remove_file(name(old)).unwrap();
        map_program(&mut mm, &b);
        assert!(!mm.accepts_disk_load(&load.space, old));
        let new = mm.take_disk_loads().unwrap().sources[0];
        assert!(mm.accepts_disk_load(&load.space, new));
        run_blocks(&mm, &cs, 0, 7);
        drop(mm);
        assert!(name(new).is_file());
        assert!(!name(old).exists());
        assert!(cache.tracked.lock().unwrap().is_empty());
    }

    #[test]
    fn eviction_keeps_new_file_and_trims_to_low_water_mark() {
        let dir = Temp::new();
        for i in 0..9 {
            let path = dir.0.join(format!("{i}.dbt"));
            fs::write(&path, [0; 10]).unwrap();
            File::open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i))
                .unwrap();
        }
        let tmp = dir.0.join(".appine-dbt-1-123.tmp");
        File::create(&tmp)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let unrelated = dir.0.join("foo.tmp");
        File::create(&unrelated)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let keep = dir.0.join("0.dbt");
        let dir_fd = File::open(&dir.0).unwrap();
        scan_cache_dir(&dir_fd, None);
        assert!(!tmp.exists());
        evict(&dir_fd, c"0.dbt", 80, 8);
        assert!(keep.exists());
        assert!(!dir.0.join("3.dbt").exists());
        assert!(dir.0.join("4.dbt").exists());
        assert!(unrelated.is_file());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 7);
    }

    #[test]
    fn tmpfs_executable_writes_no_disk_cache() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        {
            let store = Store::create(&dir.0).unwrap();
            let _ = store.mkdir(crate::vfs::store::ROOT, b"dev", 0o755, 0, 0);
            let _ = store.mkdir(crate::vfs::store::ROOT, b"run", 0o755, 0, 0);
        }
        let vfs = crate::vfs::Vfs::open(&dir.0).unwrap();
        let root = crate::vfs::Node::ROOT;
        let cred = crate::cred::Cred::root();
        let offline = crate::pseudo::Offline::Boot;
        let run_node = vfs
            .resolve(&offline, &cred, &root, &root, b"/run", true)
            .unwrap();
        let run_ino = run_node.ino().unwrap();
        let (prog_ino, mut obj) = vfs
            .store()
            .create_file(run_ino, b"prog", 0o755, 0, 0)
            .unwrap();
        assert!(vfs.store().is_ephemeral(prog_ino));
        obj.write_all(&executable(BLOCKS, 0)).unwrap();
        drop(obj);
        let exe = vfs.executable(prog_ino).unwrap();
        let mut mm = crate::mm::Mm::new();
        let args = crate::loader::Args {
            argv: &[b"/run/prog".to_vec()],
            envp: &[],
            execfn: b"/run/prog",
            ids: [0; 4],
            secure: false,
            stack_limit: crate::loader::STACK_SIZE,
            arg_limit: crate::loader::arg_limit(crate::loader::STACK_SIZE),
        };
        let mut no_interp = |_: &[u8]| Err(crate::errno::Errno::ENOENT);
        let image = crate::loader::load(&mut mm, &exe, &args, &mut no_interp).unwrap();
        assert!(!image.doomed);
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let cs = mm.code_space(&groups, Some(&cache)).unwrap();
        assert!(mm.take_disk_loads().is_none());
        let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
        cpu.state_mut().pc = image.entry;
        cpu.state_mut().sp = image.sp;
        let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
        assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        assert!(cs.space.block_count() >= MIN_PERSIST_BLOCKS);
        drop(runner);
        drop(cs);
        drop(mm);
        cache.flush_pending();
        assert!(!dir.0.join("dbt-cache").exists());
    }

    #[test]
    fn subpage_truncation_clears_disk_content_and_unmap_prunes_misses() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let file = dir.0.join("prog");
        let bytes = executable(BLOCKS, 0);
        let orig_len = bytes.len() as u64;
        fs::write(&file, &bytes).unwrap();
        let meta = fs::metadata(&file).unwrap();
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm.code_space(&groups, Some(&cache)).unwrap();
        let load = mm.take_disk_loads().unwrap();
        assert_eq!(load.sources.len(), 1);
        let src = load.sources[0];
        assert!(mm.accepts_disk_load(&load.space, src));

        // Truncating by 1 byte inside the final page must invalidate disk_content immediately.
        mm.file_truncated(meta.dev(), meta.ino(), orig_len - 1);
        assert!(!mm.accepts_disk_load(&load.space, src));

        // Unmapping an executable with only a miss Attempt must prune tracked[space].
        let key = Arc::as_ptr(&cs.space) as usize;
        assert_eq!(cache.tracked.lock().unwrap()[&key].attempts.len(), 1);
        mm.munmap(PC, orig_len.next_multiple_of(appine_engine::PAGE_SIZE))
            .unwrap();
        mm.sync_except(None);
        assert!(cache.tracked.lock().unwrap()[&key].attempts.is_empty());
    }

    fn set_mtime(path: &Path, time: SystemTime) -> SystemTime {
        File::open(path).unwrap().set_modified(time).unwrap();
        fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn lazy_lru_refreshes_old_hit_and_protects_from_eviction() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        crate::write_file(&dir.0, "/program", &executable(900, 0), 0o755, true, 0, 0).unwrap();
        assert!(boot(&dir.0, 0) >= 900);
        let cache = dir.0.join("dbt-cache");
        let path = fs::read_dir(&cache)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let ino = fs::metadata(&path).unwrap().ino();

        // Within the lazy-LRU window, a cache hit must not touch mtime.
        let recent = set_mtime(&path, SystemTime::now() - Duration::from_secs(60 * 60));
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), recent);

        // Once older than LRU_TOUCH_INTERVAL, a validated hit refreshes mtime off-BKL.
        let stale = set_mtime(
            &path,
            SystemTime::now() - LRU_TOUCH_INTERVAL - Duration::from_secs(60 * 60),
        );
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
        assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
        let refreshed = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(refreshed > recent);
        assert!(refreshed > stale);

        // The refreshed hot image now outlives older idle entries during eviction.
        let victim1 = cache.join("victim1.dbt");
        let victim2 = cache.join("victim2.dbt");
        let newest = cache.join("newest.dbt");
        for (victim, age_secs) in [(&victim1, 7200), (&victim2, 3600)] {
            fs::write(victim, [0; 10]).unwrap();
            set_mtime(victim, SystemTime::now() - Duration::from_secs(age_secs));
        }
        fs::write(&newest, [0; 10]).unwrap();
        let dir_fd = File::open(&cache).unwrap();
        evict(&dir_fd, c"newest.dbt", u64::MAX, 3);
        assert!(!victim1.exists());
        assert!(!victim2.exists());
        assert!(path.exists());
        assert!(newest.exists());
    }

    #[test]
    fn rejected_old_image_is_not_refreshed() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let file = dir.0.join("program");
        fs::write(&file, executable(BLOCKS, 0)).unwrap();
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        let len = fs::metadata(&file).unwrap().len();
        let src = DiskSource::new(
            PC,
            len.next_multiple_of(appine_engine::PAGE_SIZE),
            (1, 2, 0),
            (3, 4, len),
        );
        assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);

        fs::create_dir(&cache.dir).unwrap();
        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        fs::write(&path, [0u8; DISK_HEADER_BYTES]).unwrap();
        let stale = set_mtime(
            &path,
            SystemTime::now() - LRU_TOUCH_INTERVAL - Duration::from_secs(60 * 60),
        );

        let mut loaded = cache.read_for_load(&[src], regs).pop().unwrap();
        assert!(loaded.touch.is_some());
        cache.install_loaded(&cs.space, mm.mmu(), regs, &mut loaded);
        assert!(!loaded.installed);
        cache.finish_load(vec![loaded]);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stale);
    }

    #[test]
    fn carved_shared_library_replaces_precarve_source_and_writes_one_image() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        use crate::mm::flags;

        appine_engine::install_fault_guard();
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();
        let mut bytes = executable(BLOCKS, 0);
        let text_len = (bytes.len() as u64).next_multiple_of(appine_engine::PAGE_SIZE);
        let data_pages = appine_engine::PAGE_SIZE * 2;
        bytes.resize((text_len + data_pages) as usize, 0);
        let file_path = dir.0.join("libsample.so");
        fs::write(&file_path, &bytes).unwrap();
        let file = File::open(&file_path).unwrap();

        // Simulate ld-musl: map the whole ELF span PROT_READ|PROT_EXEC first, then carve out
        // the trailing data pages with MAP_FIXED | PROT_READ|PROT_WRITE.
        let map_and_carve = |mm: &mut crate::mm::Mm| -> Option<crate::mm::DiskLoads> {
            mm.mmap(
                PC,
                text_len + data_pages,
                appine_engine::prot::READ | appine_engine::prot::EXEC,
                flags::MAP_FIXED | flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), 0, false)),
            )
            .unwrap();
            mm.trust_vma_for_test(PC);
            mm.sync_except(None);
            let _ = mm.take_disk_loads();
            mm.mmap(
                PC + text_len,
                data_pages,
                appine_engine::prot::READ | appine_engine::prot::WRITE,
                flags::MAP_FIXED | flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), text_len, false)),
            )
            .unwrap();
            mm.sync_except(None);
            mm.take_disk_loads()
        };

        {
            let mut mm = crate::mm::Mm::new();
            mm.exe = Some(0xfeed_c0de);
            let cs = mm.code_space(&groups, Some(&cache)).unwrap();
            // First map registers the file-base DiskKey once; carving `.data` narrows
            // `CodeGroup::disk_sources` without re-probing the same file-base key.
            assert!(map_and_carve(&mut mm).is_none());
            run_blocks(&mm, &cs, 0, 0);
        }

        // Only the narrowed post-carve `.text` segment must be persisted (not the pre-carve span).
        let files: Vec<_> = fs::read_dir(&cache.dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);

        // A cold process repeating the same wide-then-narrow mapping sequence hits immediately on
        // the wide pre-carve mapping (same file-base key), prewarms `.text` cleanly, and skips
        // redundant disk reads after `.data` is carved.
        appine_engine::trim_dbt_pool();
        let cold_cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let mut mm = crate::mm::Mm::new();
        mm.exe = Some(0xfeed_c0de);
        let cs = mm.code_space(&groups, Some(&cold_cache)).unwrap();
        mm.mmap(
            PC,
            text_len + data_pages,
            appine_engine::prot::READ | appine_engine::prot::EXEC,
            flags::MAP_FIXED | flags::MAP_PRIVATE,
            Some((file.as_raw_fd(), 0, false)),
        )
        .unwrap();
        mm.trust_vma_for_test(PC);
        mm.sync_except(None);
        let wide_load = mm.take_disk_loads().unwrap();
        let mut hits = cold_cache.read_for_load(&wide_load.sources, wide_load.regs);
        assert_eq!(hits.len(), 1);
        cold_cache.install_loaded(&cs.space, mm.mmu(), wide_load.regs, &mut hits[0]);
        assert!(hits[0].installed);
        assert!(cs.space.block_count() >= BLOCKS as usize);
        mm.mmap(
            PC + text_len,
            data_pages,
            appine_engine::prot::READ | appine_engine::prot::WRITE,
            flags::MAP_FIXED | flags::MAP_PRIVATE,
            Some((file.as_raw_fd(), text_len, false)),
        )
        .unwrap();
        mm.sync_except(None);
        assert!(mm.take_disk_loads().is_none());
        assert!(cs.space.block_count() >= BLOCKS as usize);
    }

    #[test]
    fn proportional_growth_step_avoids_churn_on_large_persisted_sources() {
        assert_eq!(growth_step(0), GROWTH_BLOCKS);
        assert_eq!(growth_step(512), GROWTH_BLOCKS);
        assert_eq!(growth_step(1024), GROWTH_BLOCKS);
        assert_eq!(growth_step(2000), 500);
        assert_eq!(growth_step(60_000), 15_000);

        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let (space, src) = translated_program(&dir, 2_300);
        let live = space.source_block_count(&src.dbt_source);
        assert!(live >= 2_300);

        // When 2,000 blocks are already known persisted, growth_step(2000) == 500 suppresses
        // re-exporting ~300 extra blocks.
        cache
            .pending
            .lock()
            .unwrap()
            .record_persisted((src.key(), regs), 2_000);
        assert!(!cache.enqueue_persist(&space, regs, [src].into_iter()));

        // Once known is small enough that live >= known + growth_step(known), export qualifies.
        cache
            .pending
            .lock()
            .unwrap()
            .clear_persisted((src.key(), regs));
        cache
            .pending
            .lock()
            .unwrap()
            .record_persisted((src.key(), regs), 1_600);
        assert!(cache.enqueue_persist(&space, regs, [src].into_iter()));
    }

    #[test]
    fn off_bkl_validation_marks_invalid_image_and_preserves_rejection_semantics() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let (space, src) = translated_program(&dir, BLOCKS);
        assert!(cache.enqueue_persist(&space, regs, [src].into_iter()));
        cache.flush_pending();

        // Valid image is validated off-BKL during read_for_load.
        let valid = cache.read_for_load(&[src], regs).pop().unwrap();
        assert!(matches!(valid.payload, LoadedPayload::Prewarm(Ok(_))));

        // Overwrite with a corrupted header-sized file; read_for_load validates off-BKL -> Err(raw),
        // and install_loaded records attempt.rejected and clears pending.persisted.
        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        fs::write(&path, [0x5au8; DISK_HEADER_BYTES]).unwrap();
        let mut corrupt = cache.read_for_load(&[src], regs).pop().unwrap();
        assert!(matches!(corrupt.payload, LoadedPayload::Prewarm(Err(_))));

        let file = dir.0.join("program-check");
        fs::write(&file, executable(BLOCKS, 0)).unwrap();
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);
        cache
            .pending
            .lock()
            .unwrap()
            .record_persisted((src.key(), regs), BLOCKS as usize);
        cache.install_loaded(&cs.space, mm.mmu(), regs, &mut corrupt);
        assert!(!corrupt.installed);
        let key = Arc::as_ptr(&cs.space) as usize;
        assert!(
            cache.tracked.lock().unwrap()[&key].attempts[&src.key()]
                .rejected
                .is_some()
        );
        assert!(
            !cache
                .pending
                .lock()
                .unwrap()
                .persisted
                .contains_key(&(src.key(), regs))
        );
    }

    #[test]
    fn batch_flush_cleans_stale_tmp_and_exempts_all_published_names() {
        let dir = Temp::new();
        for i in 0..8 {
            let path = dir.0.join(format!("{i}.dbt"));
            fs::write(&path, [0; 10]).unwrap();
            File::open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i))
                .unwrap();
        }
        let stale_tmp = dir.0.join(".appine-dbt-99-1.tmp");
        File::create(&stale_tmp)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let dir_fd = File::open(&dir.0).unwrap();
        let exempt: HashSet<CString> = [c"0.dbt".to_owned(), c"1.dbt".to_owned()]
            .into_iter()
            .collect();
        evict_exempt(&dir_fd, |name| exempt.contains(name), 50, 6);
        assert!(!stale_tmp.exists());
        assert!(dir.0.join("0.dbt").exists());
        assert!(dir.0.join("1.dbt").exists());
        assert!(!dir.0.join("2.dbt").exists());
        assert!(dir.0.join("7.dbt").exists());
    }

    #[test]
    fn large_image_imports_templates_deduplicated_and_invalidates_on_trim() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let (space, src) = translated_program(&dir, BLOCKS);
        assert!(cache.enqueue_persist(&space, regs, [src].into_iter()));
        cache.flush_pending();
        drop(space);

        // Verify persisted count matches the actual published image entry count.
        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        let expected_entries = {
            let bytes = fs::read(&path).unwrap();
            let img = unsafe { DbtCacheImage::from_trusted_storage(bytes) };
            img.entry_count()
        };
        assert!(expected_entries >= BLOCKS as usize);
        assert_eq!(
            cache
                .pending
                .lock()
                .unwrap()
                .known_blocks((src.key(), regs)),
            expected_entries
        );

        // Clear templates and load with prewarm_max_bytes = 0 so the image takes the off-BKL
        // template-import path instead of eager prewarming.
        appine_engine::trim_dbt_pool();
        let mut loaded = cache
            .read_for_load_with_threshold(&[src], regs, 0)
            .pop()
            .unwrap();
        assert!(matches!(
            loaded.payload,
            LoadedPayload::Templates(Ok((n, _))) if n == expected_entries
        ));

        let file = dir.0.join("program");
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);
        cache.install_loaded(&cs.space, mm.mmu(), regs, &mut loaded);
        assert!(loaded.installed);
        // Templates were imported into the global arena, not eagerly dumped into cs.space.
        assert_eq!(cs.space.block_count(), 0);
        // Running cs.space materializes blocks on demand via template hits.
        let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
        cpu.state_mut().pc = PC + 0x78;
        cpu.state_mut().x[0] = 0;
        let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
        assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], u64::from(BLOCKS));
        assert!(runner.stats().blocks_shared >= BLOCKS as u64);

        // A second load in the same template generation hits the in-memory deduplication table
        // with zero disk I/O (proven by deleting the file on disk first).
        fs::remove_file(&path).unwrap();
        let dedup = cache
            .read_for_load_with_threshold(&[src], regs, 0)
            .pop()
            .unwrap();
        assert!(matches!(
            dedup.payload,
            LoadedPayload::Templates(Ok((n, _))) if n == expected_entries
        ));

        // Trimming resets the template arena and bumps its generation, invalidating the cache.
        appine_engine::trim_dbt_pool();
        assert!(
            cache
                .read_for_load_with_threshold(&[src], regs, 0)
                .is_empty()
        );

        // Corrupted oversized files are rejected off-BKL and recorded in attempt.rejected.
        fs::write(&path, [0x5au8; 256]).unwrap();
        let mut corrupt = cache
            .read_for_load_with_threshold(&[src], regs, 0)
            .pop()
            .unwrap();
        assert!(matches!(corrupt.payload, LoadedPayload::Templates(Err(_))));
        let mut mm2 = crate::mm::Mm::new();
        map_program(&mut mm2, &file);
        let cs2 = mm2
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs2.space, &[src], None, true, true) == [src]);
        cache.install_loaded(&cs2.space, mm2.mmu(), regs, &mut corrupt);
        assert!(!corrupt.installed);
        let key2 = Arc::as_ptr(&cs2.space) as usize;
        assert!(
            cache.tracked.lock().unwrap()[&key2].attempts[&src.key()]
                .rejected
                .is_some()
        );
    }

    #[test]
    fn capacity_flush_and_template_delta_merge_disjoint_multiprocess_working_sets() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();

        unsafe extern "C" {
            fn appine_dbt_force_capacity_flush_for_test(dbt: *mut std::ffi::c_void);
        }

        const TOTAL_BLOCKS: usize = 2100;
        const BASE: u64 = 0x6000_0000;
        const MAP_LEN: u64 = 20 * 1024; // 2560 8-byte blocks

        // Build an 8-byte-per-block program where block i executes `mov x0, #i; svc #0`.
        let mut bytes = vec![0u8; MAP_LEN as usize];
        for i in 0..TOTAL_BLOCKS {
            let mov = 0xd280_0000u32 | ((i as u32) << 5);
            let svc = 0xd400_0001u32;
            bytes[8 * i..8 * i + 4].copy_from_slice(&mov.to_le_bytes());
            bytes[8 * i + 4..8 * i + 8].copy_from_slice(&svc.to_le_bytes());
        }

        let dir = Temp::new();
        let file = dir.0.join("libxul-sim");
        fs::write(&file, &bytes).unwrap();
        let meta = fs::metadata(&file).unwrap();
        let src = DiskSource::new(
            BASE,
            MAP_LEN,
            (meta.dev(), meta.ino(), 0),
            (
                meta.ctime() as u64 * 1_000_000_000 + meta.ctime_nsec() as u64,
                meta.mtime() as u64 * 1_000_000_000 + meta.mtime_nsec() as u64,
                meta.len(),
            ),
        );
        let regs = DbtRegs::Default;
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let path = cache.dir.join(src.name(regs).to_str().unwrap());

        let map_lib = |mm: &mut crate::mm::Mm| {
            use crate::mm::flags;
            let backing = fs::File::open(&file).unwrap();
            mm.mmap(
                BASE,
                MAP_LEN,
                appine_engine::prot::READ | appine_engine::prot::EXEC,
                flags::MAP_FIXED | flags::MAP_PRIVATE,
                Some((backing.as_raw_fd(), 0, false)),
            )
            .unwrap();
            mm.sync_except(None);
        };

        let run_range = |runner: &mut appine_engine::Dbt,
                         cpu: &mut appine_engine::Cpu,
                         r: std::ops::Range<usize>| {
            for i in r {
                cpu.state_mut().pc = BASE + 8 * i as u64;
                assert_eq!(runner.run(cpu), appine_engine::Exit::Svc { imm: 0 });
                assert_eq!(cpu.state().x[0], i as u64);
            }
        };

        let entry_count_on_disk = || {
            let raw = fs::read(&path).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(raw) }.entry_count()
        };

        let run_process = |expected_import: Option<usize>,
                           expect_persist: bool,
                           body: &dyn Fn(
            &Arc<DbtSpace>,
            &mut appine_engine::Dbt,
            &mut appine_engine::Cpu,
        )| {
            let mut loaded = expected_import.map(|expected| {
                let img = cache
                    .read_for_load_with_threshold(&[src], regs, 0)
                    .pop()
                    .unwrap();
                assert!(matches!(
                    img.payload,
                    LoadedPayload::Templates(Ok((n, _))) if n == expected
                ));
                img
            });
            let mut mm = crate::mm::Mm::new();
            map_lib(&mut mm);
            let cs = mm
                .code_space(&crate::mm::CodeGroups::default(), None)
                .unwrap();
            assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);
            if let Some(img) = loaded.as_mut() {
                cache.install_loaded(&cs.space, mm.mmu(), regs, img);
            }
            let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
            let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            body(&cs.space, &mut runner, &mut cpu);
            drop(runner);
            assert_eq!(
                cache.enqueue_persist(&cs.space, regs, [src].into_iter()),
                expect_persist
            );
            if expect_persist {
                cache.flush_pending();
            }
        };

        // 1. Process 1 ("forkserver") translates [0..900) and persists the initial image.
        run_process(None, true, &|_, runner, cpu| {
            run_range(runner, cpu, 0..900);
        });
        assert_eq!(entry_count_on_disk(), 900);

        // 2. Process 2 ("Parent") imports the 900-entry image via template-import (threshold = 0),
        //    executes [0..400) (from disk) + [900..1500) (600 new UI blocks), then suffers a real
        //    capacity flush leaving only 10 live post-flush blocks in d->table at teardown.
        appine_engine::trim_dbt_pool();
        run_process(Some(900), true, &|space, runner, cpu| {
            run_range(runner, cpu, 0..400);
            run_range(runner, cpu, 900..1500);
            unsafe { appine_dbt_force_capacity_flush_for_test(space.as_raw_ptr()) };
            run_range(runner, cpu, 1500..1510);
            assert_eq!(runner.stats().flushes, 1);
        });
        assert_eq!(entry_count_on_disk(), 1510);

        // 3. Process 3 (smaller working set: total 900 < known 1510, but 500 genuinely new blocks
        //    >= template_growth_step(1510) = 377) merges its missing blocks into the 1510 base.
        run_process(Some(1510), true, &|_, runner, cpu| {
            run_range(runner, cpu, 0..400);
            run_range(runner, cpu, 1510..2010);
        });
        assert_eq!(entry_count_on_disk(), 2010);

        // 4. Process 4 (steady-state warm run with 10 minor jitter blocks) does not churn disk.
        run_process(Some(2010), false, &|_, runner, cpu| {
            run_range(runner, cpu, 0..2020);
        });
        assert_eq!(entry_count_on_disk(), 2010);
    }

    #[test]
    fn async_mapped_template_import_dedup_lru_rejection_and_teardown() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();

        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let (space, src) = translated_program(&dir, BLOCKS);
        assert!(cache.enqueue_persist(&space, regs, [src].into_iter()));
        cache.flush_pending();
        drop(space);

        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        let expected_entries = {
            let bytes = fs::read(&path).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(bytes) }.entry_count()
        };
        assert!(expected_entries >= BLOCKS as usize);

        // 1. Backdate mtime past LRU_TOUCH_INTERVAL, trigger async mapped import twice (deduping
        //    InFlight/Ready), install into a tracked space, and wait for background completion.
        appine_engine::trim_dbt_pool();
        let stale = set_mtime(
            &path,
            SystemTime::now() - LRU_TOUCH_INTERVAL - Duration::from_secs(60 * 60),
        );
        let mut loaded1 = cache
            .read_for_load_with_options(&[src], regs, 0, true)
            .pop()
            .unwrap();
        assert!(matches!(
            loaded1.payload,
            LoadedPayload::TemplatesAsync { .. }
        ));
        let loaded2 = cache
            .read_for_load_with_options(&[src], regs, 0, true)
            .pop()
            .unwrap();
        assert!(matches!(
            loaded2.payload,
            LoadedPayload::TemplatesAsync { .. } | LoadedPayload::Templates(Ok(_))
        ));

        let file = dir.0.join("program");
        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);
        cache.install_loaded(&cs.space, mm.mmu(), regs, &mut loaded1);
        cache.finish_load(vec![loaded1, loaded2]);
        cache.wait_background_loads();

        // Background worker refreshed the stale mtime and populated the zero-copy mapped store.
        assert!(fs::metadata(&path).unwrap().modified().unwrap() > stale);

        let run_program = |mm: &crate::mm::Mm, cs: &Arc<crate::mm::CodeSpace>| -> u64 {
            let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
            cpu.state_mut().pc = PC + 0x78;
            cpu.state_mut().x[0] = 0;
            let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], u64::from(BLOCKS));
            runner.stats().blocks_shared
        };

        assert!(run_program(&mm, &cs) >= BLOCKS as u64);
        let (tot, new) = cs.space.source_persist_counts(&[src.dbt_source]);
        assert!(tot[0] >= BLOCKS as usize && new[0] == 0);
        // Steady-state teardown resolves async_import and does not churn disk.
        assert!(!cache.enqueue_persist(&cs.space, regs, [src].into_iter()));

        // 2. Corrupt file on async path: must NOT refresh stale mtime, and teardown resolves
        //    attempt.rejected to enqueue a repair replacing the corrupt file.
        appine_engine::trim_dbt_pool();
        fs::write(&path, [0x5au8; 256]).unwrap();
        let corrupt_stale = set_mtime(
            &path,
            SystemTime::now() - LRU_TOUCH_INTERVAL - Duration::from_secs(60 * 60),
        );
        let mut corrupt = cache
            .read_for_load_with_options(&[src], regs, 0, true)
            .pop()
            .unwrap();
        assert!(matches!(
            corrupt.payload,
            LoadedPayload::TemplatesAsync { .. }
        ));
        let mut mm2 = crate::mm::Mm::new();
        map_program(&mut mm2, &file);
        let cs2 = mm2
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs2.space, &[src], None, true, true) == [src]);
        cache.install_loaded(&cs2.space, mm2.mmu(), regs, &mut corrupt);
        cache.finish_load(vec![corrupt]);
        cache.wait_background_loads();

        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            corrupt_stale
        );
        let _ = run_program(&mm2, &cs2);
        assert!(cache.enqueue_persist(&cs2.space, regs, [src].into_iter()));
        cache.flush_pending();
        assert!(fs::metadata(&path).unwrap().len() > 32 * 1024);
    }

    #[test]
    fn bg_prewarm_mapped_async_ready_readonly_and_teardown() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();

        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let (seed_space, src) = translated_program(&dir, BLOCKS);
        assert!(cache.enqueue_persist(&seed_space, regs, [src].into_iter()));
        cache.flush_pending();
        drop(seed_space);

        let file = dir.0.join("program");
        let run_program = |mm: &crate::mm::Mm, cs: &Arc<crate::mm::CodeSpace>| -> (u64, u64) {
            let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
            cpu.state_mut().pc = PC + 0x78;
            cpu.state_mut().x[0] = 0;
            let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], u64::from(BLOCKS));
            let st = runner.stats();
            (st.blocks, st.blocks_shared)
        };

        // 1. First process: async mapped import (`TemplatesAsync` -> `BgPrewarm::WaitAsync`),
        //    handoff runs prewarm on the `"appine-dbt-load"` worker, installing all startup blocks
        //    so execution sees 0 on-demand translations and 0 new blocks at teardown.
        appine_engine::trim_dbt_pool();
        let mut loaded1 = cache
            .read_for_load_with_options(&[src], regs, 0, true)
            .pop()
            .unwrap();
        assert!(matches!(
            loaded1.payload,
            LoadedPayload::TemplatesAsync { .. }
        ));
        let mut mm1 = crate::mm::Mm::new();
        map_program(&mut mm1, &file);
        let cs1 = mm1
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        cs1.space.set_immutable_sources(&[src.dbt_source]);
        assert!(cache.record_sources(&cs1.space, &[src], None, true, true) == [src]);
        cache.install_loaded(&cs1.space, mm1.mmu(), regs, &mut loaded1);
        cache.finish_load(vec![loaded1]);
        cache.wait_background_loads();

        assert!(cs1.space.block_count() >= BLOCKS as usize);
        assert_eq!(run_program(&mm1, &cs1), (0, 0));
        let (tot, new) = cs1.space.source_persist_counts(&[src.dbt_source]);
        assert!(tot[0] >= BLOCKS as usize && new[0] == 0);
        assert!(!cache.enqueue_persist(&cs1.space, regs, [src].into_iter()));

        // 2. Second process: already-imported mapped image (`Templates(Ok)` -> `BgPrewarm::Ready`),
        //    spawns `"appine-dbt-prewarm"` worker and prewarms cleanly even on a read-only store.
        cache.read_only.store(true, Ordering::Relaxed);
        let mut loaded2 = cache
            .read_for_load_with_options(&[src], regs, 0, true)
            .pop()
            .unwrap();
        assert!(matches!(loaded2.payload, LoadedPayload::Templates(Ok(_))));
        let mut mm2 = crate::mm::Mm::new();
        map_program(&mut mm2, &file);
        let cs2 = mm2
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        cs2.space.set_immutable_sources(&[src.dbt_source]);
        assert!(cache.record_sources(&cs2.space, &[src], None, true, true) == [src]);
        cache.install_loaded(&cs2.space, mm2.mmu(), regs, &mut loaded2);
        cache.finish_load(vec![loaded2]);
        cache.wait_background_loads();

        assert!(cs2.space.block_count() >= BLOCKS as usize);
        assert_eq!(run_program(&mm2, &cs2), (0, 0));
        assert!(!cache.enqueue_persist(&cs2.space, regs, [src].into_iter()));
        drop(cs1);
        drop(cs2);
        appine_engine::trim_dbt_pool();
    }

    fn adr(rd: u32, byte_off: i32) -> u32 {
        let immlo = (byte_off & 3) as u32;
        let immhi = ((byte_off >> 2) & 0x7_ffff) as u32;
        0x1000_0000 | (immlo << 29) | (immhi << 5) | rd
    }

    /// Guest ELF that compiles `blocks` cold basic blocks, then exits 0 immediately when
    /// `argc <= 1`, or creates `/ready` and sleeps forever in `nanosleep` when `argc > 1`.
    fn resident_executable(blocks: u32) -> Vec<u8> {
        let mut words = vec![0xd280_0000u32]; // mov x0, #0
        for _ in 0..blocks {
            words.extend(TEST_BLOCK_INSNS);
        }
        // Check argc at [sp]: if argc <= 1 exit 0, else create /ready and sleep forever.
        words.extend([
            0xf940_03e1, // ldr x1, [sp]
            0xf100_043f, // cmp x1, #1
            0x5400_008c, // b.gt stay_alive (+4 insns)
            0xd280_0000, // mov x0, #0
            0xd280_0ba8, // mov x8, #93 (SYS_exit)
            0xd400_0001, // svc #0
        ]);
        // stay_alive: mkdirat(AT_FDCWD = -100, "/ready", 0755)
        words.push(0x9280_0c60); // movn x0, #99 (-100)
        let adr_ready_idx = words.len();
        words.push(0); // placeholder: adr x1, ready_path
        words.extend([
            0xd280_3da2, // mov x2, #0o755
            0xd280_0448, // mov x8, #34 (SYS_mkdirat)
            0xd400_0001, // svc #0
        ]);
        // sleep_loop: nanosleep(&ts, NULL)
        let adr_ts_idx = words.len();
        words.push(0); // placeholder: adr x0, ts
        words.extend([
            0xd280_0001, // mov x1, #0
            0xd280_0ca8, // mov x8, #101 (SYS_nanosleep)
            0xd400_0001, // svc #0
            0x17ff_fffc, // b sleep_loop (-4 insns)
        ]);
        // Pad to 8-byte alignment for timespec.
        if !words.len().is_multiple_of(2) {
            words.push(0xd503_201f); // nop
        }
        let ready_idx = words.len();
        words.push(u32::from_le_bytes(*b"/rea"));
        words.push(u32::from_le_bytes(*b"dy\0\0"));
        let ts_idx = words.len();
        // struct timespec { tv_sec: 10, tv_nsec: 0 }
        words.extend([10u32, 0u32, 0u32, 0u32]);

        words[adr_ready_idx] = adr(1, ((ready_idx - adr_ready_idx) * 4) as i32);
        words[adr_ts_idx] = adr(0, ((ts_idx - adr_ts_idx) * 4) as i32);

        let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        crate::loader::tests::tiny_elf(2, &bytes)
    }

    fn wait_for_ready(machine: &Machine, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if machine
                .rootfs_stats(&[b"/ready"])
                .ok()
                .and_then(|v| v.into_iter().next())
                .flatten()
                .is_some()
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("guest did not create /ready within {timeout:?}");
    }

    fn two_part_executable(half: u32) -> (Vec<u8>, u64) {
        let mut words = vec![0xd280_0000u32]; // mov x0, #0
        for _ in 0..half {
            words.extend(TEST_BLOCK_INSNS);
        }
        words.push(0xd400_0001); // svc #0 after first `half` blocks
        let second_entry_off = (words.len() * 4) as u64;
        for _ in 0..half {
            words.extend(TEST_BLOCK_INSNS);
        }
        words.push(0xd400_0001); // svc #0 after second `half` blocks
        let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        (crate::loader::tests::tiny_elf(2, &bytes), second_entry_off)
    }

    fn disk_source_for_file(pc: u64, path: &Path) -> DiskSource {
        let meta = fs::metadata(path).unwrap();
        DiskSource::new(
            pc,
            meta.len().next_multiple_of(appine_engine::PAGE_SIZE),
            (meta.dev(), meta.ino(), 0),
            (
                meta.ctime() as u64 * 1_000_000_000 + meta.ctime_nsec() as u64,
                meta.mtime() as u64 * 1_000_000_000 + meta.mtime_nsec() as u64,
                meta.len(),
            ),
        )
    }

    fn run_at(mm: &crate::mm::Mm, cs: &crate::mm::CodeSpace, pc: u64, expect: u64) {
        let mut cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
        cpu.state_mut().pc = pc;
        cpu.state_mut().x[0] = 0;
        let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
        assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        assert_eq!(cpu.state().x[0], expect);
    }

    fn dbt_files_in(dir: &Path) -> Vec<fs::DirEntry> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "dbt"))
            .collect()
    }

    fn kill_and_wait_sigkill(machine: &Machine, pid: u32) {
        let _ = machine.signal(pid, libc::SIGKILL);
        assert!(matches!(
            machine.wait(pid),
            ExitStatus::Signaled {
                signal: crate::Signal::KILL,
                ..
            }
        ));
    }

    #[test]
    fn trim_memory_persists_live_process_before_trimming_pool() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        let cache_dir = dir.0.join("dbt-cache");
        crate::write_file(
            &dir.0,
            "/program",
            &resident_executable(900),
            0o755,
            true,
            0,
            0,
        )
        .unwrap();

        appine_engine::trim_dbt_pool();
        let machine = Machine::start(&MachineOptions {
            tier: Tier::Dbt,
            rootfs: Some(dir.0.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(
                b"/program",
                &[b"/program".to_vec(), b"stay".to_vec()],
                &[],
                Stdio::Host,
            )
            .unwrap();
        wait_for_ready(&machine, Duration::from_secs(5));
        assert!(
            dbt_files_in(&cache_dir).is_empty(),
            "no .dbt should exist before trim_memory or quiescence"
        );

        // Android background trim while the guest is still alive must persist eligible `.dbt`
        // images BEFORE `trim_dbt_pool()` clears `templates.arena`.
        machine.trim_memory();
        let dbt_files = dbt_files_in(&cache_dir);
        assert_eq!(dbt_files.len(), 1);
        assert!(dbt_files[0].metadata().unwrap().len() > 32 * 1024);

        // Simulate Android LMK killing the app without a clean teardown export.
        kill_and_wait_sigkill(&machine, pid);
        drop(machine);

        // Launch #2 after full pool trim must be 100% warm (0 cold blocks translated).
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
    }

    #[test]
    fn live_hotswap_maps_file_marks_from_disk_trims_anon_and_merges_delta() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();

        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let file = dir.0.join("program");
        const HALF: u32 = 700;
        const FULL: u32 = HALF * 2;
        let (elf, second_entry_off) = two_part_executable(HALF);
        fs::write(&file, elf).unwrap();

        let mut mm1 = crate::mm::Mm::new();
        map_program(&mut mm1, &file);
        let cs1 = mm1
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        let src = disk_source_for_file(PC, &file);
        assert!(cache.record_sources(&cs1.space, &[src], None, true, true) == [src]);

        // 1. Cold-compile first HALF blocks in live space; verify anon arena is populated.
        run_at(&mm1, &cs1, PC + 0x78, u64::from(HALF));
        assert!(appine_engine::dbt_template_stats().0 > 0);
        let (tot1, new1) = cs1.space.source_persist_counts(&[src.dbt_source]);
        assert!(tot1[0] >= HALF as usize && new1[0] == tot1[0]);

        let gen_before = appine_engine::dbt_template_generation();
        let snap1 = LiveSpaceSnapshot {
            space: Arc::downgrade(&cs1.space),
            regs,
            sources: vec![src],
        };
        cache.persist_live_spaces_with_options(
            std::slice::from_ref(&snap1),
            Some(HotSwapOptions {
                mapped_min_bytes: 0,
                trim_anon_min_bytes: 1,
            }),
        );

        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        assert!(path.exists(), "live persist must publish .dbt file");
        let entries1 = {
            let raw = fs::read(&path).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(raw) }.entry_count()
        };
        assert!(entries1 >= HALF as usize);

        // Hot-swap reclaimed templates.arena, preserved template generation, and marked live
        // blocks from_disk = 1 so `new` drops to 0.
        assert_eq!(appine_engine::dbt_template_stats().0, 0);
        assert_eq!(appine_engine::dbt_template_generation(), gen_before);
        let (tot1_after, new1_after) = cs1.space.source_persist_counts(&[src.dbt_source]);
        assert_eq!(tot1_after, tot1);
        assert_eq!(new1_after, [0]);

        // A second process immediately hits ImportedTemplates::Ready (zero disk re-validation).
        let loaded2 = cache
            .read_for_load_with_options(&[src], regs, 0, true)
            .pop()
            .unwrap();
        assert!(matches!(
            loaded2.payload,
            LoadedPayload::Templates(Ok((n, g))) if n == entries1 && g == gen_before
        ));

        // 2. Compile the remaining HALF blocks in the same live space; only the new blocks have
        //    from_disk = 0, and a second live persist merges the delta and reclaims anon again.
        run_at(&mm1, &cs1, PC + 0x78 + second_entry_off, u64::from(HALF));
        assert!(appine_engine::dbt_template_stats().0 > 0);
        let (tot2, new2) = cs1.space.source_persist_counts(&[src.dbt_source]);
        assert!(tot2[0] >= FULL as usize);
        assert!(new2[0] >= HALF as usize && new2[0] < tot2[0]);

        cache.persist_live_spaces_with_options(
            &[snap1],
            Some(HotSwapOptions {
                mapped_min_bytes: 0,
                trim_anon_min_bytes: 1,
            }),
        );
        let entries2 = {
            let raw = fs::read(&path).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(raw) }.entry_count()
        };
        assert!(entries2 >= FULL as usize);
        assert_eq!(appine_engine::dbt_template_stats().0, 0);
        assert_eq!(appine_engine::dbt_template_generation(), gen_before);
        let (_, new2_after) = cs1.space.source_persist_counts(&[src.dbt_source]);
        assert_eq!(new2_after, [0]);

        // Teardown after live hot-swap sees no further growth and skips redundant export.
        assert!(!cache.enqueue_persist(&cs1.space, regs, [src].into_iter()));
        drop(cs1);
        appine_engine::trim_dbt_pool();
    }

    #[test]
    fn quiescent_tracker_state_machine() {
        let t0 = Instant::now();
        let mut q = QuiescentTracker {
            next: None,
            last_sample: None,
            handled_stores: 100,
            quiet_since: None,
        };
        // Below GROWTH_BLOCKS delta stays Idle.
        assert!(matches!(q.poll(t0, 200, false), QuiescentAction::Idle(_)));

        // High translation rate (>= 500 blocks/s) keeps Settling and resets quiet_since.
        let t1 = t0 + Duration::from_secs(1);
        assert!(matches!(
            q.poll(t1, 1000, false),
            QuiescentAction::Settling(_)
        ));
        assert!(q.quiet_since.is_none());

        // Active live-persist worker pauses settling.
        let t2 = t1 + Duration::from_secs(1);
        assert!(matches!(
            q.poll(t2, 1000, true),
            QuiescentAction::Settling(_)
        ));
        assert!(q.quiet_since.is_none());

        // Sustained low rate (< 500 blocks/s) triggers after QUIESCENT_SETTLE_DURATION (4s).
        let t3 = t2 + Duration::from_secs(1);
        assert!(matches!(
            q.poll(t3, 1050, false),
            QuiescentAction::Settling(_)
        ));
        assert_eq!(q.quiet_since, Some(t2));
        let t4 = t3 + Duration::from_secs(1);
        assert!(matches!(
            q.poll(t4, 1100, false),
            QuiescentAction::Settling(_)
        ));
        let t5 = t4 + Duration::from_secs(1);
        assert!(matches!(
            q.poll(t5, 1100, false),
            QuiescentAction::Settling(_)
        ));
        // Burst mid-settle resets quiet_since.
        let t6 = t5 + Duration::from_secs(1);
        assert!(matches!(
            q.poll(t6, 1700, false),
            QuiescentAction::Settling(_)
        ));
        assert!(q.quiet_since.is_none());

        // Now settle cleanly for 4s (t6 -> t10).
        for step in 1..=3 {
            let ti = t6 + Duration::from_secs(step);
            assert!(matches!(
                q.poll(ti, 1700, false),
                QuiescentAction::Settling(_)
            ));
        }
        let t10 = t6 + Duration::from_secs(4);
        assert_eq!(q.poll(t10, 1700, false), QuiescentAction::Trigger);
        assert_eq!(q.handled_stores, 1700);
        // Immediately returns Idle once handled_stores catches up.
        assert!(matches!(
            q.poll(t10 + Duration::from_secs(1), 1700, false),
            QuiescentAction::Idle(_)
        ));
    }

    #[test]
    fn quiescent_timer_persists_live_process_and_survives_sigkill() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        let dir = Temp::new();
        drop(Store::create(&dir.0).unwrap());
        let cache_dir = dir.0.join("dbt-cache");
        crate::write_file(
            &dir.0,
            "/program",
            &resident_executable(900),
            0o755,
            true,
            0,
            0,
        )
        .unwrap();

        appine_engine::trim_dbt_pool();
        let machine = Machine::start(&MachineOptions {
            tier: Tier::Dbt,
            rootfs: Some(dir.0.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(
                b"/program",
                &[b"/program".to_vec(), b"stay".to_vec()],
                &[],
                Stdio::Host,
            )
            .unwrap();
        wait_for_ready(&machine, Duration::from_secs(5));

        // Do NOT call trim_memory() or kill the process: wait for the timer thread's quiescent
        // detector to persist the `.dbt` file automatically while the process stays alive.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut persisted = false;
        while Instant::now() < deadline {
            if !dbt_files_in(&cache_dir).is_empty() {
                persisted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            persisted,
            "quiescent timer must persist live process .dbt before exit"
        );

        // Simulate abrupt SIGKILL (LMK); Launch #2 must still be 100% warm.
        kill_and_wait_sigkill(&machine, pid);
        drop(machine);
        appine_engine::trim_dbt_pool();
        assert_eq!(boot(&dir.0, 0), 0);
    }

    #[test]
    fn live_persist_handles_small_images_concurrent_burst_and_exited_space() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();

        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let file = dir.0.join("small_program");
        const HALF: u32 = 700;
        const FULL: u32 = HALF * 2;
        let (elf, second_entry_off) = two_part_executable(HALF);
        fs::write(&file, elf).unwrap();

        let mut mm = crate::mm::Mm::new();
        map_program(&mut mm, &file);
        let cs = mm
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        let src = disk_source_for_file(PC, &file);
        let snap = LiveSpaceSnapshot {
            space: Arc::downgrade(&cs.space),
            regs,
            sources: vec![src],
        };

        // 1. Untracked (or already-torn-down) space is cleanly skipped without writing or
        //    re-inserting a dead key into `tracked`.
        run_at(&mm, &cs, PC + 0x78, u64::from(HALF));
        cache.persist_live_spaces_with_options(
            std::slice::from_ref(&snap),
            Some(HotSwapOptions {
                mapped_min_bytes: u64::MAX,
                trim_anon_min_bytes: 1,
            }),
        );
        assert!(!cache.dir.exists());
        assert!(cache.tracked.lock().unwrap().is_empty());

        // 2. Tracked small image (<= mapped_min_bytes): publishes to disk, trims anon arena,
        //    leaves ImportedTemplates empty (doesn't pollute templates.mapped[]), and later
        //    merges post-trim growth into the on-disk base.
        assert!(cache.record_sources(&cs.space, &[src], None, true, true) == [src]);
        cache.persist_live_spaces_with_options(
            std::slice::from_ref(&snap),
            Some(HotSwapOptions {
                mapped_min_bytes: u64::MAX,
                trim_anon_min_bytes: 1,
            }),
        );
        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        assert!(path.exists());
        assert_eq!(appine_engine::dbt_template_stats().0, 0);
        assert!(
            cache
                .imported
                .lock()
                .unwrap()
                .get((src.key(), regs), appine_engine::dbt_template_generation())
                .is_none()
        );

        // Grow the live space by another HALF blocks after anon trim -> merges into base.
        run_at(&mm, &cs, PC + 0x78 + second_entry_off, u64::from(HALF));
        cache.persist_live_spaces_with_options(
            std::slice::from_ref(&snap),
            Some(HotSwapOptions {
                mapped_min_bytes: u64::MAX,
                trim_anon_min_bytes: 1,
            }),
        );
        let entries_after = {
            let raw = fs::read(&path).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(raw) }.entry_count()
        };
        assert!(entries_after >= FULL as usize);
        assert_eq!(appine_engine::dbt_template_stats().0, 0);

        // 3. Concurrent burst protection: while flush holds the directory lock, another process
        //    compiles >= MIN_PERSIST_BLOCKS new anonymous templates; flush must skip
        //    `trim_anon_templates()` so the concurrent burst's templates are preserved.
        let file2 = dir.0.join("burst_program");
        fs::write(&file2, executable(BLOCKS, BLOCKS)).unwrap();
        let mut mm_a = crate::mm::Mm::new();
        map_program(&mut mm_a, &file2);
        let cs_a = mm_a
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        let src2 = disk_source_for_file(PC, &file2);
        assert!(cache.record_sources(&cs_a.space, &[src2], None, true, true) == [src2]);
        run_blocks(&mm_a, &cs_a, 0, u64::from(BLOCKS));
        let snap_a = LiveSpaceSnapshot {
            space: Arc::downgrade(&cs_a.space),
            regs,
            sources: vec![src2],
        };

        // Hold flock on cache dir so live flush blocks right after sampling `stores_before`.
        let dir_lock = cache.lock_dir().unwrap();
        let cache_handle = cache.handle();
        let snap_for_thread = snap_a.clone();
        let flush_thread = std::thread::spawn(move || {
            cache_handle.persist_live_spaces(
                &[snap_for_thread],
                Some(HotSwapOptions {
                    mapped_min_bytes: 0,
                    trim_anon_min_bytes: 1,
                }),
            );
        });
        while cache.pending.lock().unwrap().writing.is_empty() {
            assert!(
                !flush_thread.is_finished(),
                "live flush exited before entering writing phase"
            );
            std::thread::yield_now();
        }
        // Simulate a concurrent cold-start burst of >= 512 genuinely new anonymous templates at a
        // distinct guest PC so it cannot hit `file2`'s existing templates.
        let (_, stores_before_burst) = appine_engine::dbt_template_stats();
        let file3 = dir.0.join("burst_program_2");
        fs::write(&file3, executable(BLOCKS, BLOCKS)).unwrap();
        let mut mm_b = crate::mm::Mm::new();
        let file3_fd = File::open(&file3).unwrap();
        mm_b.mmap(
            PC + 0x10_0000,
            file3_fd.metadata().unwrap().len(),
            appine_engine::prot::READ | appine_engine::prot::EXEC,
            crate::mm::flags::MAP_FIXED | crate::mm::flags::MAP_PRIVATE,
            Some((file3_fd.as_raw_fd(), 0, false)),
        )
        .unwrap();
        mm_b.sync_except(None);
        let cs_b = mm_b
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        run_at(&mm_b, &cs_b, PC + 0x10_0000 + 0x78, u64::from(BLOCKS));
        assert!(
            appine_engine::dbt_template_stats().1
                >= stores_before_burst + MIN_PERSIST_BLOCKS as u64
        );
        drop(dir_lock);
        flush_thread.join().unwrap();

        assert!(
            appine_engine::dbt_template_stats().0 > 0,
            "concurrent cold-start burst must prevent trim_anon_templates from wiping templates.arena"
        );
        drop(cs_b);
        drop(cs);
        drop(cs_a);
        appine_engine::trim_dbt_pool();
    }

    #[test]
    fn live_persist_streams_largest_space_first_and_marks_siblings_from_disk() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();
        let dir = Temp::new();
        let cache = DbtDiskCache::new(dir.0.join("dbt-cache"));
        let regs = DbtRegs::Default;
        let file = dir.0.join("shared_program");
        const HALF: u32 = 700;
        const FULL: u32 = HALF * 2;
        let (elf, second_entry_off) = two_part_executable(HALF);
        fs::write(&file, elf).unwrap();
        let src = disk_source_for_file(PC, &file);

        let mut mm_small = crate::mm::Mm::new();
        map_program(&mut mm_small, &file);
        let cs_small = mm_small
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs_small.space, &[src], None, true, true) == [src]);
        run_at(&mm_small, &cs_small, PC + 0x78, u64::from(HALF));

        let mut mm_large = crate::mm::Mm::new();
        map_program(&mut mm_large, &file);
        let cs_large = mm_large
            .code_space(&crate::mm::CodeGroups::default(), None)
            .unwrap();
        assert!(cache.record_sources(&cs_large.space, &[src], None, true, true) == [src]);
        run_at(&mm_large, &cs_large, PC + 0x78, u64::from(HALF));
        run_at(
            &mm_large,
            &cs_large,
            PC + 0x78 + second_entry_off,
            u64::from(HALF),
        );

        let snap_small = LiveSpaceSnapshot {
            space: Arc::downgrade(&cs_small.space),
            regs,
            sources: vec![src],
        };
        let snap_large = LiveSpaceSnapshot {
            space: Arc::downgrade(&cs_large.space),
            regs,
            sources: vec![src],
        };

        // Pass the smaller space first: streaming must still process `cs_large` first, publish all
        // FULL blocks in one shot, skip re-exporting `cs_small`, and hot-swap + mark both spaces
        // `from_disk = 1`.
        cache.persist_live_spaces_with_options(
            &[snap_small, snap_large],
            Some(HotSwapOptions {
                mapped_min_bytes: 0,
                trim_anon_min_bytes: 1,
            }),
        );

        let path = cache.dir.join(src.name(regs).to_str().unwrap());
        let entries = {
            let raw = fs::read(&path).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(raw) }.entry_count()
        };
        assert!(
            entries >= FULL as usize,
            "expected >= {FULL}, got {entries}"
        );
        assert_eq!(appine_engine::dbt_template_stats().0, 0);
        assert!(cache.pending.lock().unwrap().items.is_empty());

        let (_, large_new) = cs_large.space.source_persist_counts(&[src.dbt_source]);
        let (_, small_new) = cs_small.space.source_persist_counts(&[src.dbt_source]);
        assert_eq!(
            large_new,
            vec![0],
            "large space blocks must be marked from_disk"
        );
        assert_eq!(
            small_new,
            vec![0],
            "sibling space blocks must be marked from_disk"
        );

        let small_key = Arc::as_ptr(&cs_small.space) as usize;
        let tracked = cache.tracked.lock().unwrap();
        let small_attempt = &tracked[&small_key].attempts[&src.key()];
        assert!(small_attempt.installed >= FULL as usize);
        assert!(small_attempt.template_import_gen.is_some());
        drop(tracked);

        drop(cs_small);
        drop(cs_large);
        appine_engine::trim_dbt_pool();
    }

    fn mremap_dontunmap_and_refill(mm: &mut crate::mm::Mm, addr: u64, len: u64, moved_va: u64) {
        use crate::mm::flags;
        let (dst, refills) = mm.mremap_dontunmap(addr, len, Some(moved_va)).unwrap();
        assert_eq!(dst, moved_va);
        assert!(!refills.is_empty());
        for r in refills {
            let fd = r.file.as_ref().unwrap().as_raw_fd();
            mm.map(
                r.start,
                r.len,
                r.prot,
                flags::MAP_PRIVATE | flags::MAP_FIXED,
                Some((fd, r.offset, false)),
                None,
            )
            .unwrap();
            mm.trust_vma_for_test(r.start);
            mm.apply_refill_flags(&r);
        }
        mm.sync_except(None);
    }

    #[test]
    fn v8_mremap_split_and_disjoint_hole_share_unified_dbt_cache() {
        if !appine_engine::Dbt::is_supported() || !isolated() {
            return;
        }
        use crate::mm::flags;

        appine_engine::install_fault_guard();
        appine_engine::trim_dbt_pool();
        let dir = Temp::new();
        let cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        let groups = crate::mm::CodeGroups::default();

        // Build a two-part executable with a dedicated middle 4 KiB page separating half 1 and
        // half 2 so we can both split that page via `mremap_dontunmap` (Chromium V8
        // `RemapBuiltins`) and unmap it to test a non-contiguous hole between low and high halves.
        const HALF: u32 = 400;
        let page = appine_engine::PAGE_SIZE;
        let mut words = vec![0xd280_0000u32]; // mov x0, #0
        for _ in 0..HALF {
            words.extend(TEST_BLOCK_INSNS);
        }
        words.extend([0xd280_0ba8, 0xd400_0001]); // mov x8, #93; svc #0
        // Pad to the next 4 KiB page boundary (accounting for tiny_elf's 0x78 header) + 1 hole page.
        let half1_end_bytes = 0x78 + (words.len() as u64) * 4;
        let mid_page_off = half1_end_bytes.next_multiple_of(page);
        let second_entry_file_off = mid_page_off + page;
        let pad_words = ((second_entry_file_off - half1_end_bytes) / 4) as usize;
        words.resize(words.len() + pad_words, 0xd503_201f); // nop
        let second_entry_off = (words.len() as u64) * 4;
        words.push(0xd280_0000); // mov x0, #0
        for _ in 0..HALF {
            words.extend(TEST_BLOCK_INSNS);
        }
        words.extend([0xd280_0ba8, 0xd400_0001]);
        let bytes: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let elf = crate::loader::tests::tiny_elf(2, &bytes);
        let file_path = dir.0.join("chromium_sim");
        fs::write(&file_path, &elf).unwrap();
        let file = File::open(&file_path).unwrap();
        let total_len = file.metadata().unwrap().len().next_multiple_of(page);
        assert!(mid_page_off >= page && mid_page_off + page < total_len);

        // 1. Browser maps the full span and founds CodeGroup; Renderer joins, splits the middle
        //    page via mremap(MREMAP_DONTUNMAP) + refill, and both execute their halves.
        {
            let mut browser = crate::mm::Mm::new();
            browser.exe = Some(0x915);
            browser
                .mmap(
                    PC,
                    total_len,
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), 0, false)),
                )
                .unwrap();
            browser.trust_vma_for_test(PC);
            browser.sync_except(None);
            let cs_b = browser.code_space(&groups, Some(&cache)).unwrap();
            let _ = browser.take_disk_loads();
            run_at(&browser, &cs_b, PC + 0x78, u64::from(HALF));

            let mut renderer = crate::mm::Mm::new();
            renderer.exe = Some(0x915);
            renderer
                .mmap(
                    PC,
                    total_len,
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), 0, false)),
                )
                .unwrap();
            renderer.trust_vma_for_test(PC);
            renderer.sync_except(None);
            let cs_r = renderer.code_space(&groups, Some(&cache)).unwrap();
            assert!(Arc::ptr_eq(&cs_b.space, &cs_r.space));

            // Simulate V8 mremap(MREMAP_DONTUNMAP) moving `mid_page` to a separate VA and
            // refilling the old address (leaving 3 unmerged adjacent VMAs in renderer).
            mremap_dontunmap_and_refill(&mut renderer, PC + mid_page_off, page, PC + 0x2000_0000);
            run_at(
                &renderer,
                &cs_r,
                PC + 0x78 + second_entry_off,
                u64::from(HALF),
            );
        }

        // Must persist ONE unified `.dbt` file covering both halves (no duplicate split files).
        let files = dbt_files_in(&cache.dir);
        assert_eq!(files.len(), 1, "expected 1 unified .dbt file");

        // 2. Cold Browser mapping the full unsplit span gets 100% cache hit (0 live translations).
        appine_engine::trim_dbt_pool();
        let cold_cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        {
            let mut browser = crate::mm::Mm::new();
            browser.exe = Some(0x915);
            browser
                .mmap(
                    PC,
                    total_len,
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), 0, false)),
                )
                .unwrap();
            browser.trust_vma_for_test(PC);
            browser.sync_except(None);
            let cs = browser.code_space(&groups, Some(&cold_cache)).unwrap();
            let load = browser.take_disk_loads().unwrap();
            let mut hits = cold_cache.read_for_load(&load.sources, load.regs);
            assert_eq!(hits.len(), 1);
            assert!(browser.accepts_disk_load(&load.space, hits[0].src));
            cold_cache.install_loaded(&cs.space, browser.mmu(), load.regs, &mut hits[0]);
            assert!(hits[0].installed);
            let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            let mut cpu = unsafe { appine_engine::Cpu::new(browser.mmu()) };
            cpu.state_mut().pc = PC + 0x78;
            cpu.state_mut().x[0] = 0;
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], u64::from(HALF));
            cpu.state_mut().pc = PC + 0x78 + second_entry_off;
            cpu.state_mut().x[0] = 0;
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], u64::from(HALF));
            assert_eq!(runner.stats().blocks, 0, "cold Browser must hit 100%");
        }

        // 3. Cold process with a NON-CONTIGUOUS hole (unmapped middle page) hits the SAME unified
        //    `.dbt` file for BOTH its low and high disjoint segments (0 live translations).
        appine_engine::trim_dbt_pool();
        let split_cache = Arc::new(DbtDiskCache::new(dir.0.join("dbt-cache")));
        {
            let mut split_mm = crate::mm::Mm::new();
            split_mm
                .mmap(
                    PC,
                    mid_page_off,
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), 0, false)),
                )
                .unwrap();
            split_mm
                .mmap(
                    PC + mid_page_off + page,
                    total_len - (mid_page_off + page),
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), mid_page_off + page, false)),
                )
                .unwrap();
            split_mm.sync_except(None);
            let cs = split_mm.code_space(&groups, Some(&split_cache)).unwrap();
            let load = split_mm.take_disk_loads().unwrap();
            assert_eq!(load.sources.len(), 2, "two disjoint ranges around the hole");
            let mut hits = split_cache.read_for_load(&load.sources, load.regs);
            assert_eq!(hits.len(), 2);
            for hit in &mut hits {
                assert!(split_mm.accepts_disk_load(&load.space, hit.src));
                split_cache.install_loaded(&cs.space, split_mm.mmu(), load.regs, hit);
                assert!(hit.installed);
            }
            let mut runner = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            let mut cpu = unsafe { appine_engine::Cpu::new(split_mm.mmu()) };
            cpu.state_mut().pc = PC + 0x78;
            cpu.state_mut().x[0] = 0;
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], u64::from(HALF));
            cpu.state_mut().pc = PC + 0x78 + second_entry_off;
            cpu.state_mut().x[0] = 0;
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], u64::from(HALF));
            assert_eq!(
                runner.stats().blocks,
                0,
                "disjoint low+high segments must both hit unified .dbt file"
            );
        }

        // 4. Cold process with disjoint [low, high] exports and merges BOTH halves into ONE `.dbt`.
        appine_engine::trim_dbt_pool();
        let dir2 = Temp::new();
        let disjoint_cache = Arc::new(DbtDiskCache::new(dir2.0.join("dbt-cache")));
        {
            let mut split_mm = crate::mm::Mm::new();
            split_mm
                .mmap(
                    PC,
                    mid_page_off,
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), 0, false)),
                )
                .unwrap();
            split_mm
                .mmap(
                    PC + mid_page_off + page,
                    total_len - (mid_page_off + page),
                    appine_engine::prot::READ | appine_engine::prot::EXEC,
                    flags::MAP_FIXED | flags::MAP_PRIVATE,
                    Some((file.as_raw_fd(), mid_page_off + page, false)),
                )
                .unwrap();
            split_mm.sync_except(None);
            let cs = split_mm.code_space(&groups, Some(&disjoint_cache)).unwrap();
            run_at(&split_mm, &cs, PC + 0x78, u64::from(HALF));
            run_at(
                &split_mm,
                &cs,
                PC + 0x78 + second_entry_off,
                u64::from(HALF),
            );
        }
        let files2 = dbt_files_in(&disjoint_cache.dir);
        assert_eq!(
            files2.len(),
            1,
            "disjoint segments must merge into 1 .dbt file"
        );
        let entries2 = {
            let raw = fs::read(files2[0].path()).unwrap();
            unsafe { DbtCacheImage::from_trusted_storage(raw) }.entry_count()
        };
        assert!(
            entries2 >= (HALF * 2) as usize,
            "merged disjoint image must contain both halves (got {entries2})"
        );
        appine_engine::trim_dbt_pool();
    }

    #[test]
    fn mremap_dontunmap_unchanged_exec_preserves_ro_immutable_without_flush() {
        use crate::mm::flags;
        const PC: u64 = 0x5555_5740_0000;
        const CONST_VAL: u64 = 0x1234_5678_9abc_def0;
        let page = appine_engine::PAGE_SIZE;
        let total_len = page * 3;

        // Page 0: ADRP x1, #0; ADD x1, x1, #0x40; LDR x0, [x1]; SVC #0; literal at +0x40.
        let mut bytes = vec![0u8; total_len as usize];
        let insns: [u32; 4] = [
            0x9000_0001, // adrp x1, #0 (page 0)
            0x9101_0021, // add  x1, x1, #0x40
            0xf940_0020, // ldr  x0, [x1]
            0xd400_0001, // svc  #0
        ];
        for (i, w) in insns.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        bytes[0x40..0x48].copy_from_slice(&CONST_VAL.to_le_bytes());

        let dir = Temp::new();
        let prog_path = dir.0.join("ro_self_prog");
        fs::write(&prog_path, &bytes).unwrap();
        let file = fs::File::open(&prog_path).unwrap();
        let groups = crate::mm::CodeGroups::default();

        let mut browser = crate::mm::Mm::new();
        browser.exe = Some(0x916);
        browser
            .mmap(
                PC,
                total_len,
                appine_engine::prot::READ | appine_engine::prot::EXEC,
                flags::MAP_FIXED | flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), 0, false)),
            )
            .unwrap();
        browser.trust_vma_for_test(PC);
        browser.sync_except(None);
        let cs_b = browser.code_space(&groups, None).unwrap();

        {
            let mut runner = appine_engine::Dbt::attach(&cs_b.space, cs_b.tag).unwrap();
            let mut cpu = unsafe { appine_engine::Cpu::new(browser.mmu()) };
            cpu.state_mut().pc = PC;
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], CONST_VAL);
            assert_eq!(runner.stats().flushes, 0);
        }
        let blocks_before = cs_b.space.block_count();
        assert!(blocks_before >= 1);

        // Renderer joins the same CodeGroup, splits the mapping via mremap(MREMAP_DONTUNMAP)
        // on the middle page, and refills it identically.
        let mut renderer = crate::mm::Mm::new();
        renderer.exe = Some(0x916);
        renderer
            .mmap(
                PC,
                total_len,
                appine_engine::prot::READ | appine_engine::prot::EXEC,
                flags::MAP_FIXED | flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), 0, false)),
            )
            .unwrap();
        renderer.trust_vma_for_test(PC);
        renderer.sync_except(None);
        let cs_r = renderer.code_space(&groups, None).unwrap();
        assert!(Arc::ptr_eq(&cs_b.space, &cs_r.space));

        mremap_dontunmap_and_refill(&mut renderer, PC + page, page, PC + 0x2000_0000);

        // Unchanged refill must not taint ro_immutable or flush the shared CodeGroup.
        assert_eq!(
            cs_b.space.block_count(),
            blocks_before,
            "mremap_dontunmap refill of unchanged immutable exec VMA must not flush code cache"
        );
        {
            let mut runner = appine_engine::Dbt::attach(&cs_r.space, cs_r.tag).unwrap();
            let mut cpu = unsafe { appine_engine::Cpu::new(renderer.mmu()) };
            cpu.state_mut().pc = PC;
            assert_eq!(runner.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cpu.state().x[0], CONST_VAL);
            assert_eq!(runner.stats().flushes, 0);
            assert_eq!(runner.stats().blocks, 0);
        }
        appine_engine::trim_dbt_pool();
    }
}
