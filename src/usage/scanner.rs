use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune::Waker;

use super::aggregate::{
    RollupBuilder, UsageRollup, aggregate_records, aggregate_rollup, dedupe_file_records,
    merge_buckets, merge_usage_records, resolve_model_aliases,
};
use super::cache::{
    CachedFileEntry, CachedFileMeta, UsageSqlCache, is_corrupt_sqlite_error, retention_cutoff_ms,
    usage_cache_db_path,
};
use super::format::{
    DAY_MS, enumerate_days, enumerate_hour_starts, enumerate_months, enumerate_weeks,
    local_day_string, local_today, make_window,
};
use super::pricing::{RateTable, fetch_remote_rates, load_cached_rates_with_stamp};
use super::project::ProjectRootResolver;
use super::providers::{
    antigravity::{
        AntigravityDbCacheUnit, discover_antigravity_dbs, finalize_antigravity_units,
        read_antigravity_db_unit, resolve_antigravity_dirs,
    },
    claude::{
        CLAUDE_MARKERS, claude_fallback_project_for_path, parse_claude_line, resolve_claude_dirs,
    },
    codex::{CODEX_MARKERS, CodexScanState, parse_codex_line, resolve_codex_dirs},
    grok::{GROK_MARKERS, parse_grok_line, resolve_grok_dirs},
    muse::{MUSE_MARKERS, parse_muse_line, resolve_muse_dirs},
    opencode::{
        discover_opencode_targets, parse_opencode_message, read_opencode_db_records,
        resolve_opencode_dirs,
    },
    pi::{PI_MARKERS, PiScanState, parse_pi_line, resolve_pi_dirs},
};
use super::settings::{AutoRefreshInterval, ModelPriceOverride};
use super::transcript::{
    collect_transcript_files, db_wal_fingerprint, read_transcript_file,
    read_transcript_file_stateful,
};
use super::types::{
    ChartResolution, MergedUsage, ProviderSourceState, ProviderSourceStatus,
    UNASSIGNED_PROJECT_KEY, UsageProviderKind, UsageRecord, UsageWindow, ViewData, WindowPreset,
};

#[derive(Debug, Clone)]
pub struct ViewQuery {
    pub query_gen: u64,
    pub window_preset: WindowPreset,
    pub custom_since_day: Option<String>,
    pub custom_until_day: Option<String>,
    pub hidden_providers: BTreeSet<UsageProviderKind>,
    pub selected_projects: BTreeSet<String>,
    pub price_overrides: BTreeMap<String, ModelPriceOverride>,
    pub model_aliases: BTreeMap<String, String>,
}

pub struct ComputedSnapshot {
    pub query_gen: u64,
    pub view: ViewData,
    pub earliest_record_ms: Option<i64>,
    pub providers_with_data: BTreeSet<UsageProviderKind>,
    pub has_records: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ScanProgressUpdate {
    pub scan_id: u64,
    pub scanned_files: usize,
    pub total_files: usize,
    pub active_provider: Option<UsageProviderKind>,
}

#[derive(Debug, Clone)]
pub struct ScanCompletedMeta {
    pub scan_id: u64,
    pub statuses: Vec<ProviderSourceStatus>,
    pub silent: bool,
    pub scanned_at_ms: i64,
}

#[derive(Default)]
pub struct UiMailbox {
    pub dirty: bool,
    pub progress: Option<ScanProgressUpdate>,
    pub snapshot: Option<ComputedSnapshot>,
    pub failed_query_gen: Option<u64>,
    pub completed: Option<ScanCompletedMeta>,
}

pub enum WorkerMsg {
    Query(ViewQuery),
    Rates(Arc<RateTable>),
    RollupSnapshot(Arc<UsageRollup>),
    RefreshClock {
        now_ms: i64,
    },
    ScanCompleted {
        scan_id: u64,
        rollup: Arc<UsageRollup>,
        statuses: Vec<ProviderSourceStatus>,
        scanned_at_ms: i64,
        clock_now_ms: i64,
        silent: bool,
    },
}

#[derive(Clone)]
pub struct UsageWorkerHandle {
    tx: mpsc::Sender<WorkerMsg>,
}

impl UsageWorkerHandle {
    pub fn send_query(&self, query: ViewQuery) -> bool {
        self.tx.send(WorkerMsg::Query(query)).is_ok()
    }

    pub fn sender(&self) -> mpsc::Sender<WorkerMsg> {
        self.tx.clone()
    }
}

pub fn periods_for_window(window: &UsageWindow) -> Vec<String> {
    match window.resolution {
        ChartResolution::Hour => Vec::new(),
        ChartResolution::Day => enumerate_days(&window.since_day, &window.until_day),
        ChartResolution::Week => enumerate_weeks(&window.since_day, &window.until_day),
        ChartResolution::Month => enumerate_months(&window.since_day, &window.until_day),
    }
}

pub fn hours_for_window(window: &UsageWindow) -> Vec<i64> {
    match (window.since_time_ms, window.until_time_ms) {
        (Some(s), Some(u)) if window.resolution == ChartResolution::Hour => {
            enumerate_hour_starts(s, u)
        }
        _ => Vec::new(),
    }
}

pub fn spawn_compute_worker(
    initial_query: ViewQuery,
    mailbox: Arc<Mutex<UiMailbox>>,
    waker: Waker,
) -> UsageWorkerHandle {
    spawn_compute_worker_with(initial_query, mailbox, move || waker())
}

fn merge_completed_meta(
    prev: Option<ScanCompletedMeta>,
    mut next: ScanCompletedMeta,
) -> ScanCompletedMeta {
    if let Some(p) = prev {
        next.scan_id = p.scan_id.max(next.scan_id);
        next.silent = p.silent && next.silent;
        next.scanned_at_ms = p.scanned_at_ms.max(next.scanned_at_ms);
    }
    next
}

fn spawn_compute_worker_with(
    initial_query: ViewQuery,
    mailbox: Arc<Mutex<UiMailbox>>,
    on_wake: impl Fn() + Send + Sync + 'static,
) -> UsageWorkerHandle {
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let _ = std::thread::Builder::new()
        .name("ai-usage-compute".into())
        .spawn(move || {
            let mut rollup: Arc<UsageRollup> = Arc::new(UsageRollup::default());
            let mut rates: Arc<RateTable> = Arc::new(RateTable::built_in_fallback());
            let mut query = initial_query;
            let mut resolver = ProjectRootResolver::new();
            let mut last_clock_day = String::new();

            while let Ok(first) = rx.recv() {
                let mut need_recompute = false;
                let mut now_ms_override: Option<i64> = None;
                let mut completed_meta: Option<ScanCompletedMeta> = None;

                let mut handle_msg = |msg: WorkerMsg| match msg {
                    WorkerMsg::Query(q) => {
                        query = q;
                        need_recompute = true;
                    }
                    WorkerMsg::Rates(r) => {
                        rates = r;
                        need_recompute = true;
                    }
                    WorkerMsg::RollupSnapshot(next) => {
                        rollup = next;
                        need_recompute = true;
                    }
                    WorkerMsg::RefreshClock { now_ms } => {
                        if query.window_preset.is_hourly()
                            || local_day_string(now_ms) != last_clock_day
                        {
                            need_recompute = true;
                            now_ms_override = Some(now_ms);
                        }
                    }
                    WorkerMsg::ScanCompleted {
                        scan_id,
                        rollup: next,
                        statuses,
                        scanned_at_ms,
                        clock_now_ms,
                        silent,
                    } => {
                        rollup = next;
                        need_recompute = true;
                        let view_clock = if clock_now_ms > 0 {
                            clock_now_ms
                        } else {
                            scanned_at_ms
                        };
                        if view_clock > 0 {
                            now_ms_override = Some(view_clock);
                        }
                        completed_meta = Some(merge_completed_meta(
                            completed_meta.take(),
                            ScanCompletedMeta {
                                scan_id,
                                statuses,
                                silent,
                                scanned_at_ms,
                            },
                        ));
                    }
                };

                handle_msg(first);
                while let Ok(msg) = rx.try_recv() {
                    handle_msg(msg);
                }

                if need_recompute {
                    let now_ms =
                        now_ms_override.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
                    last_clock_day = local_day_string(now_ms);
                    let snap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        compute_snapshot_from_rollup(&rollup, &rates, &query, now_ms, &mut resolver)
                    }))
                    .ok();
                    if let Ok(mut mb) = mailbox.lock() {
                        if let Some(snap) = snap {
                            mb.snapshot = Some(snap);
                        } else {
                            mb.failed_query_gen = Some(
                                mb.failed_query_gen
                                    .map_or(query.query_gen, |prev| prev.max(query.query_gen)),
                            );
                        }
                        if let Some(done) = completed_meta {
                            mb.completed = Some(merge_completed_meta(mb.completed.take(), done));
                        }
                        mb.dirty = true;
                    }
                    on_wake();
                }
            }
        });

    UsageWorkerHandle { tx }
}

#[allow(clippy::too_many_arguments)]
pub fn compute_view_data(
    records: &[UsageRecord],
    window: UsageWindow,
    today_day: String,
    rates: &RateTable,
    hidden_providers: &BTreeSet<UsageProviderKind>,
    selected_projects: &BTreeSet<String>,
    price_overrides: &BTreeMap<String, ModelPriceOverride>,
    model_aliases: &BTreeMap<String, String>,
    resolver: &mut ProjectRootResolver,
) -> ViewData {
    let periods = periods_for_window(&window);
    let hours = hours_for_window(&window);
    let aliases = resolve_model_aliases(model_aliases);
    let overrides = if price_overrides.is_empty() {
        None
    } else {
        Some(RateTable::from_overrides_with_base(price_overrides, rates))
    };
    let buckets = aggregate_records(
        records,
        &window,
        rates,
        overrides.as_ref(),
        &aliases,
        resolver,
    );
    let unfiltered = merge_buckets(&buckets, hidden_providers, |_| true);
    let all_projects = unfiltered.projects;
    let merged = if !selected_projects.is_empty() {
        merge_buckets(&buckets, hidden_providers, |b| {
            selected_projects.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
        })
    } else {
        MergedUsage {
            projects: all_projects.clone(),
            ..unfiltered
        }
    };

    let today_window = UsageWindow {
        preset: WindowPreset::Custom,
        resolution: ChartResolution::Day,
        since_day: today_day.clone(),
        until_day: today_day,
        since_time_ms: None,
        until_time_ms: None,
    };
    let today_buckets = aggregate_records(
        records,
        &today_window,
        rates,
        overrides.as_ref(),
        &aliases,
        resolver,
    );
    let today_merged = merge_buckets(&today_buckets, hidden_providers, |b| {
        selected_projects.is_empty()
            || selected_projects.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
    });

    ViewData {
        window,
        periods,
        hours,
        buckets,
        today_buckets,
        merged,
        all_projects,
        today_cost_usd: today_merged.cost_usd,
        today_tokens: today_merged.total_tokens,
        today_sessions: today_merged.sessions,
    }
}

pub fn compute_snapshot(
    records: &[UsageRecord],
    rates: &RateTable,
    query: &ViewQuery,
    now_ms: i64,
    earliest_record_ms: Option<i64>,
    providers_with_data: &BTreeSet<UsageProviderKind>,
    resolver: &mut ProjectRootResolver,
) -> ComputedSnapshot {
    let window = make_window(
        query.window_preset,
        now_ms,
        earliest_record_ms,
        query.custom_since_day.as_deref(),
        query.custom_until_day.as_deref(),
    );
    let today_str = local_today(now_ms).format("%Y-%m-%d").to_string();
    let view = compute_view_data(
        records,
        window,
        today_str,
        rates,
        &query.hidden_providers,
        &query.selected_projects,
        &query.price_overrides,
        &query.model_aliases,
        resolver,
    );

    ComputedSnapshot {
        query_gen: query.query_gen,
        view,
        earliest_record_ms,
        providers_with_data: providers_with_data.clone(),
        has_records: !records.is_empty(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn compute_view_data_from_rollup(
    rollup: &UsageRollup,
    window: UsageWindow,
    today_day: String,
    rates: &RateTable,
    hidden_providers: &BTreeSet<UsageProviderKind>,
    selected_projects: &BTreeSet<String>,
    price_overrides: &BTreeMap<String, ModelPriceOverride>,
    model_aliases: &BTreeMap<String, String>,
    resolver: &mut ProjectRootResolver,
) -> ViewData {
    let periods = periods_for_window(&window);
    let hours = hours_for_window(&window);
    let aliases = resolve_model_aliases(model_aliases);
    let overrides = if price_overrides.is_empty() {
        None
    } else {
        Some(RateTable::from_overrides_with_base(price_overrides, rates))
    };
    let buckets = aggregate_rollup(
        rollup,
        &window,
        rates,
        overrides.as_ref(),
        &aliases,
        resolver,
    );
    let unfiltered = merge_buckets(&buckets, hidden_providers, |_| true);
    let all_projects = unfiltered.projects;
    let merged = if !selected_projects.is_empty() {
        merge_buckets(&buckets, hidden_providers, |b| {
            selected_projects.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
        })
    } else {
        MergedUsage {
            projects: all_projects.clone(),
            ..unfiltered
        }
    };

    let today_window = UsageWindow {
        preset: WindowPreset::Custom,
        resolution: ChartResolution::Day,
        since_day: today_day.clone(),
        until_day: today_day,
        since_time_ms: None,
        until_time_ms: None,
    };
    let today_buckets = aggregate_rollup(
        rollup,
        &today_window,
        rates,
        overrides.as_ref(),
        &aliases,
        resolver,
    );
    let today_merged = merge_buckets(&today_buckets, hidden_providers, |b| {
        selected_projects.is_empty()
            || selected_projects.contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
    });

    ViewData {
        window,
        periods,
        hours,
        buckets,
        today_buckets,
        merged,
        all_projects,
        today_cost_usd: today_merged.cost_usd,
        today_tokens: today_merged.total_tokens,
        today_sessions: today_merged.sessions,
    }
}

pub fn compute_snapshot_from_rollup(
    rollup: &UsageRollup,
    rates: &RateTable,
    query: &ViewQuery,
    now_ms: i64,
    resolver: &mut ProjectRootResolver,
) -> ComputedSnapshot {
    let window = make_window(
        query.window_preset,
        now_ms,
        rollup.earliest_record_ms,
        query.custom_since_day.as_deref(),
        query.custom_until_day.as_deref(),
    );
    let today_str = local_today(now_ms).format("%Y-%m-%d").to_string();
    let view = compute_view_data_from_rollup(
        rollup,
        window,
        today_str,
        rates,
        &query.hidden_providers,
        &query.selected_projects,
        &query.price_overrides,
        &query.model_aliases,
        resolver,
    );

    ComputedSnapshot {
        query_gen: query.query_gen,
        view,
        earliest_record_ms: rollup.earliest_record_ms,
        providers_with_data: rollup.providers_with_data.clone(),
        has_records: rollup.total_records > 0,
    }
}

#[derive(Clone, Copy)]
enum TaskKind {
    Claude,
    Codex,
    Grok,
    Pi,
    Muse,
    AntigravityDb,
    OpenCodeDb,
    OpenCodeJson,
}

impl TaskKind {
    fn provider(self) -> UsageProviderKind {
        match self {
            Self::Claude => UsageProviderKind::Claude,
            Self::Codex => UsageProviderKind::Codex,
            Self::Grok => UsageProviderKind::Grok,
            Self::Pi => UsageProviderKind::Pi,
            Self::Muse => UsageProviderKind::Muse,
            Self::AntigravityDb => UsageProviderKind::Antigravity,
            Self::OpenCodeDb | Self::OpenCodeJson => UsageProviderKind::OpenCode,
        }
    }
}

struct WorkItem {
    kind: TaskKind,
    key: String,
    path: PathBuf,
    file_size: u64,
    mtime_ms: i64,
    fingerprint: Option<String>,
    resume_offset: u64,
    resume_guard: Option<u64>,
    codex_state: Option<CodexScanState>,
    pi_state: Option<PiScanState>,
}

struct WorkerOutcome {
    kind: TaskKind,
    key: String,
    file_size: u64,
    mtime_ms: i64,
    resume_offset: u64,
    next_offset: u64,
    guard_hash: Option<u64>,
    fingerprint: Option<String>,
    codex_state: Option<CodexScanState>,
    pi_state: Option<PiScanState>,
    ag_unit: Option<AntigravityDbCacheUnit>,
    delta_records: Vec<UsageRecord>,
    oversized_lines: u64,
    reset_occurred: bool,
    had_error: bool,
    vanished: bool,
}

#[derive(Default)]
struct ProviderTrack {
    any_dir_found: bool,
    had_error: bool,
    files_scanned: usize,
    malformed_records: u64,
}

enum ScannerCmd {
    ScanNow {
        scan_id: u64,
        fetch_rates: bool,
        silent: bool,
    },
    Configure {
        auto_refresh: AutoRefreshInterval,
        retention_days: Option<u32>,
    },
    Shutdown,
}

pub struct BackgroundScannerHandle {
    tx: mpsc::Sender<ScannerCmd>,
    last_refreshed_at_ms: Arc<AtomicI64>,
}

impl BackgroundScannerHandle {
    pub fn scan_now(&self, scan_id: u64, fetch_rates: bool, silent: bool) -> bool {
        self.tx
            .send(ScannerCmd::ScanNow {
                scan_id,
                fetch_rates,
                silent,
            })
            .is_ok()
    }

    pub fn configure(&self, auto_refresh: AutoRefreshInterval, retention_days: Option<u32>) {
        let _ = self.tx.send(ScannerCmd::Configure {
            auto_refresh,
            retention_days,
        });
    }

    pub fn last_refreshed_at_ms(&self) -> Option<i64> {
        let v = self.last_refreshed_at_ms.load(Ordering::Acquire);
        (v > 0).then_some(v)
    }
}

impl Drop for BackgroundScannerHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(ScannerCmd::Shutdown);
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProviderDirs {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
    pub grok: Vec<PathBuf>,
    pub pi: Vec<PathBuf>,
    pub muse: Vec<PathBuf>,
    pub antigravity: Vec<PathBuf>,
    pub opencode: Vec<PathBuf>,
}

impl ProviderDirs {
    pub fn from_home(home: &Path) -> Self {
        Self {
            claude: resolve_claude_dirs(home),
            codex: resolve_codex_dirs(home),
            grok: resolve_grok_dirs(home),
            pi: resolve_pi_dirs(home),
            muse: resolve_muse_dirs(home),
            antigravity: resolve_antigravity_dirs(home),
            opencode: resolve_opencode_dirs(home),
        }
    }
}

pub struct ScanCycleSummary {
    pub records: Vec<UsageRecord>,
    pub statuses: Vec<ProviderSourceStatus>,
    pub cached_hits: usize,
    pub work_items_executed: usize,
    pub error_files: usize,
}

pub struct RollupScanSummary {
    pub rollup: UsageRollup,
    pub statuses: Vec<ProviderSourceStatus>,
    pub cached_hits: usize,
    pub work_items_executed: usize,
    pub error_files: usize,
}

#[derive(Default)]
struct RatesSyncState {
    in_flight: bool,
    force_pending: bool,
    sent_initial: bool,
    last_published_disk_stamp: Option<(i64, u64)>,
}

#[derive(Default)]
pub struct PersistentScannerState {
    sql_cache: Option<UsageSqlCache>,
    file_metas: HashMap<String, CachedFileMeta>,
    memory_only_entries: HashMap<String, CachedFileEntry>,
    failed_file_fingerprints: HashMap<String, (u64, i64, Option<String>, Instant, u64)>,
    last_statuses: Vec<ProviderSourceStatus>,
    cache_loaded: bool,
    initial_prune_done: bool,
    pending_ag_prune: bool,
    has_completed_once: bool,
    last_pruned_day: String,
    last_pruned_retention_days: Option<u32>,
    last_emitted_retention_days: Option<Option<u32>>,
    last_emitted_day: String,
    last_emitted_minute_bucket: i64,
    next_ag_expiry_ms: Option<i64>,
    next_non_ag_expiry_ms: Option<i64>,
    rates_state: Arc<Mutex<RatesSyncState>>,
    last_rates_attempt_at: Option<Instant>,
    last_rates_success_ms: Arc<AtomicI64>,
}

impl PersistentScannerState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn scan_isolated(
        &mut self,
        cache_path: &Path,
        dirs: &ProviderDirs,
        retention_days: Option<u32>,
        now_ms: i64,
    ) -> ScanCycleSummary {
        run_scan_core(self, cache_path, dirs, retention_days, now_ms, None)
    }

    pub fn scan_isolated_rollup(
        &mut self,
        cache_path: &Path,
        dirs: &ProviderDirs,
        retention_days: Option<u32>,
        now_ms: i64,
    ) -> RollupScanSummary {
        run_scan_core_rollup(self, cache_path, dirs, retention_days, now_ms)
    }

    fn reset_cache(&mut self, cache_path: &Path, clear_metas: bool) {
        self.sql_cache = None;
        if clear_metas {
            self.file_metas.clear();
            self.memory_only_entries.clear();
            self.cache_loaded = true;
        }
        self.sql_cache = UsageSqlCache::reset_and_open(cache_path).ok();
    }

    fn load_prior_entry(&mut self, key: &str) -> Option<CachedFileEntry> {
        if let Some(mem) = self.memory_only_entries.get(key) {
            return Some(mem.clone());
        }
        self.sql_cache
            .as_mut()
            .and_then(|c| c.load_entry(key).ok().flatten())
    }

    fn load_resume_states(&mut self, key: &str) -> (Option<CodexScanState>, Option<PiScanState>) {
        if let Some(mem) = self.memory_only_entries.get(key) {
            return (mem.codex_state.clone(), mem.pi_state.clone());
        }
        self.sql_cache
            .as_mut()
            .and_then(|c| c.load_resume_states(key).ok())
            .unwrap_or((None, None))
    }

    fn flush_memory_only(&mut self, cache_path: &Path) -> bool {
        if self.memory_only_entries.is_empty() {
            return true;
        }
        let Some(ref mut cache) = self.sql_cache else {
            return false;
        };
        let batch: Vec<CachedFileEntry> = self.memory_only_entries.values().cloned().collect();
        match cache.upsert_entries(&batch) {
            Ok(oversized) => {
                let over_set: HashSet<String> = oversized.into_iter().collect();
                self.memory_only_entries.retain(|k, _| over_set.contains(k));
                true
            }
            Err(err) if is_corrupt_sqlite_error(&err) => {
                self.reset_cache(cache_path, false);
                if let Some(ref mut rebuilt) = self.sql_cache
                    && let Ok(oversized) = rebuilt.upsert_entries(&batch)
                {
                    let over_set: HashSet<String> = oversized.into_iter().collect();
                    self.memory_only_entries.retain(|k, _| over_set.contains(k));
                    return true;
                }
                false
            }
            Err(_) => false,
        }
    }

    fn persist_batch(&mut self, cache_path: &Path, batch: &mut Vec<CachedFileEntry>) -> bool {
        if batch.is_empty() {
            return true;
        }
        for entry in batch.iter() {
            self.file_metas.insert(entry.key.clone(), entry.meta());
        }
        let Some(ref mut cache) = self.sql_cache else {
            for entry in batch.drain(..) {
                self.memory_only_entries.insert(entry.key.clone(), entry);
            }
            return false;
        };
        match cache.upsert_entries(batch) {
            Ok(oversized) => {
                let over_set: HashSet<String> = oversized.into_iter().collect();
                for entry in batch.drain(..) {
                    if over_set.contains(&entry.key) {
                        self.memory_only_entries.insert(entry.key.clone(), entry);
                    } else {
                        self.memory_only_entries.remove(&entry.key);
                    }
                }
                true
            }
            Err(err) if is_corrupt_sqlite_error(&err) => {
                self.reset_cache(cache_path, false);
                if let Some(ref mut rebuilt) = self.sql_cache
                    && let Ok(oversized) = rebuilt.upsert_entries(batch)
                {
                    let over_set: HashSet<String> = oversized.into_iter().collect();
                    for entry in batch.drain(..) {
                        if over_set.contains(&entry.key) {
                            self.memory_only_entries.insert(entry.key.clone(), entry);
                        } else {
                            self.memory_only_entries.remove(&entry.key);
                        }
                    }
                    return true;
                }
                for entry in batch.drain(..) {
                    self.memory_only_entries.insert(entry.key.clone(), entry);
                }
                false
            }
            Err(_) => {
                for entry in batch.drain(..) {
                    self.memory_only_entries.insert(entry.key.clone(), entry);
                }
                false
            }
        }
    }
}

const RATES_REFRESH_COOLDOWN: Duration = crate::usage::pricing::RATES_CACHE_TTL;
const RATES_RETRY_BACKOFF: Duration = Duration::from_secs(5 * 60);

pub fn spawn_background_scanner(
    initial_auto_refresh: AutoRefreshInterval,
    initial_retention_days: Option<u32>,
    worker_tx: mpsc::Sender<WorkerMsg>,
    mailbox: Arc<Mutex<UiMailbox>>,
    waker: Waker,
) -> BackgroundScannerHandle {
    let (tx, rx) = mpsc::channel::<ScannerCmd>();
    let last_refreshed_at_ms = Arc::new(AtomicI64::new(0));
    let last_refreshed_thread = last_refreshed_at_ms.clone();

    let _ = std::thread::Builder::new()
        .name("ai-usage-scanner".into())
        .spawn(move || {
            let mut auto_refresh = initial_auto_refresh;
            let mut retention_days = initial_retention_days;
            let mut state = PersistentScannerState::default();
            let mut next_auto_scan_at = auto_refresh.duration().map(|d| Instant::now() + d);

            loop {
                let first_cmd = match next_auto_scan_at {
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(Instant::now());
                        match rx.recv_timeout(wait) {
                            Ok(cmd) => Some(cmd),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    None => match rx.recv() {
                        Ok(cmd) => Some(cmd),
                        Err(_) => break,
                    },
                };

                let mut shutdown = false;
                let mut pending_scan: Option<(u64, bool, bool)> = if first_cmd.is_none() {
                    Some((0, false, true))
                } else {
                    None
                };
                let mut interval_changed = false;

                let mut apply_cmd = |cmd: ScannerCmd| match cmd {
                    ScannerCmd::Shutdown => shutdown = true,
                    ScannerCmd::Configure {
                        auto_refresh: next_interval,
                        retention_days: next_retention,
                    } => {
                        if auto_refresh != next_interval {
                            auto_refresh = next_interval;
                            interval_changed = true;
                        }
                        retention_days = next_retention;
                    }
                    ScannerCmd::ScanNow {
                        scan_id,
                        fetch_rates,
                        silent,
                    } => {
                        pending_scan = match pending_scan {
                            Some((prev_id, prev_rates, prev_silent)) => Some((
                                scan_id.max(prev_id),
                                prev_rates || fetch_rates,
                                prev_silent && silent,
                            )),
                            None => Some((scan_id, fetch_rates, silent)),
                        };
                    }
                };

                if let Some(cmd) = first_cmd {
                    apply_cmd(cmd);
                }
                while let Ok(cmd) = rx.try_recv() {
                    apply_cmd(cmd);
                }

                if shutdown {
                    break;
                }

                if let Some((scan_id, fetch_rates, silent)) = pending_scan {
                    let now_wall_ms = chrono::Utc::now().timestamp_millis();
                    let last_ok = state.last_rates_success_ms.load(Ordering::Acquire);
                    let backoff_elapsed = state
                        .last_rates_attempt_at
                        .is_none_or(|at| at.elapsed() >= RATES_RETRY_BACKOFF);
                    let cooldown_elapsed = if last_ok > 0 {
                        now_wall_ms.saturating_sub(last_ok)
                            >= RATES_REFRESH_COOLDOWN.as_millis() as i64
                            && backoff_elapsed
                    } else {
                        backoff_elapsed
                    };
                    let spawn_force = if let Ok(mut rs) = state.rates_state.lock() {
                        if rs.in_flight {
                            if fetch_rates {
                                rs.force_pending = true;
                            }
                            None
                        } else if fetch_rates || rs.force_pending || cooldown_elapsed {
                            let want_force = fetch_rates || rs.force_pending;
                            rs.in_flight = true;
                            rs.force_pending = false;
                            Some(want_force)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(want_force) = spawn_force {
                        state.last_rates_attempt_at = Some(Instant::now());
                        spawn_rates_loader(
                            worker_tx.clone(),
                            Arc::clone(&state.last_rates_success_ms),
                            Arc::clone(&state.rates_state),
                            want_force,
                        );
                    }
                    let scan_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_scan_cycle(
                            &mut state,
                            scan_id,
                            retention_days,
                            silent,
                            &worker_tx,
                            &mailbox,
                            &waker,
                            &last_refreshed_thread,
                        );
                    }));
                    if scan_res.is_err() {
                        if let Ok(mut mb) = mailbox.lock() {
                            mb.completed = Some(merge_completed_meta(
                                mb.completed.take(),
                                ScanCompletedMeta {
                                    scan_id,
                                    statuses: state.last_statuses.clone(),
                                    silent,
                                    scanned_at_ms: 0,
                                },
                            ));
                            mb.dirty = true;
                        }
                        waker();
                    }
                    next_auto_scan_at = auto_refresh.duration().map(|d| Instant::now() + d);
                } else if interval_changed {
                    next_auto_scan_at = auto_refresh.duration().map(|d| Instant::now() + d);
                }
            }
        });

    BackgroundScannerHandle {
        tx,
        last_refreshed_at_ms,
    }
}

fn spawn_rates_loader(
    tx_rates: mpsc::Sender<WorkerMsg>,
    last_success_ms: Arc<AtomicI64>,
    rates_state: Arc<Mutex<RatesSyncState>>,
    mut force_remote: bool,
) {
    struct ClearOnDrop {
        state: Arc<Mutex<RatesSyncState>>,
        armed: bool,
    }
    impl Drop for ClearOnDrop {
        fn drop(&mut self) {
            if self.armed
                && let Ok(mut rs) = self.state.lock()
            {
                rs.in_flight = false;
            }
        }
    }
    let state_for_thread = Arc::clone(&rates_state);
    if std::thread::Builder::new()
        .name("ai-usage-rates".into())
        .spawn(move || {
            let mut guard = ClearOnDrop {
                state: Arc::clone(&state_for_thread),
                armed: true,
            };
            let (cached, fresh_mtime_ms, disk_stamp) = load_cached_rates_with_stamp();
            let should_publish_disk = if let Ok(mut rs) = state_for_thread.lock() {
                let changed = !rs.sent_initial
                    || (disk_stamp.is_some() && disk_stamp != rs.last_published_disk_stamp);
                if changed {
                    rs.sent_initial = true;
                    if disk_stamp.is_some() {
                        rs.last_published_disk_stamp = disk_stamp;
                    }
                }
                changed
            } else {
                false
            };
            if should_publish_disk {
                let _ = tx_rates.send(WorkerMsg::Rates(Arc::new(cached)));
            }
            loop {
                if !force_remote && let Some(mtime_ms) = fresh_mtime_ms {
                    last_success_ms.store(mtime_ms, Ordering::Release);
                } else if let Some((remote, next_stamp)) = fetch_remote_rates() {
                    last_success_ms.store(chrono::Utc::now().timestamp_millis(), Ordering::Release);
                    if let Ok(mut rs) = state_for_thread.lock() {
                        rs.sent_initial = true;
                        if next_stamp.is_some() {
                            rs.last_published_disk_stamp = next_stamp;
                        }
                    }
                    let _ = tx_rates.send(WorkerMsg::Rates(Arc::new(remote)));
                } else if let Some(mtime_ms) = fresh_mtime_ms
                    && last_success_ms.load(Ordering::Acquire) == 0
                {
                    last_success_ms.store(mtime_ms, Ordering::Release);
                }
                if let Ok(mut rs) = state_for_thread.lock() {
                    if rs.force_pending {
                        rs.force_pending = false;
                        force_remote = true;
                        continue;
                    }
                    rs.in_flight = false;
                    guard.armed = false;
                }
                break;
            }
        })
        .is_err()
        && let Ok(mut rs) = rates_state.lock()
    {
        rs.in_flight = false;
    }
}

fn push_progress(
    mailbox: &Arc<Mutex<UiMailbox>>,
    waker: &Waker,
    scan_id: u64,
    scanned_files: usize,
    total_files: usize,
    active_provider: UsageProviderKind,
) {
    if let Ok(mut mb) = mailbox.lock() {
        mb.progress = Some(ScanProgressUpdate {
            scan_id,
            scanned_files,
            total_files,
            active_provider: Some(active_provider),
        });
        mb.dirty = true;
    }
    waker();
}

struct LiveStreamCtx<'a> {
    scan_id: u64,
    silent: bool,
    worker_tx: &'a mpsc::Sender<WorkerMsg>,
    mailbox: &'a Arc<Mutex<UiMailbox>>,
    waker: &'a Waker,
    last_refreshed_at_ms: &'a Arc<AtomicI64>,
}

#[allow(clippy::too_many_arguments)]
fn run_scan_cycle(
    state: &mut PersistentScannerState,
    scan_id: u64,
    retention_days: Option<u32>,
    silent: bool,
    worker_tx: &mpsc::Sender<WorkerMsg>,
    mailbox: &Arc<Mutex<UiMailbox>>,
    waker: &Waker,
    last_refreshed_at_ms: &Arc<AtomicI64>,
) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let dirs = ProviderDirs::from_home(&home);
    let cache_path = usage_cache_db_path();
    let mut ctx = LiveStreamCtx {
        scan_id,
        silent,
        worker_tx,
        mailbox,
        waker,
        last_refreshed_at_ms,
    };
    let _ = run_scan_core(
        state,
        &cache_path,
        &dirs,
        retention_days,
        now_ms,
        Some(&mut ctx),
    );
}

fn run_work_items_scoped<F>(
    work_items: &[WorkItem],
    worker_count: usize,
    scan_since_ms: i64,
    mut on_outcome: F,
) where
    F: FnMut(WorkerOutcome),
{
    let next_idx = AtomicUsize::new(0);
    let cancelled = std::sync::atomic::AtomicBool::new(false);

    struct CancelOnDrop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for CancelOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    std::thread::scope(|scope| {
        let _cancel = CancelOnDrop(&cancelled);
        let (res_tx, res_rx) = mpsc::sync_channel::<WorkerOutcome>(worker_count.max(1));
        for _ in 0..worker_count {
            let idx_ref = &next_idx;
            let cancel_ref = &cancelled;
            let worker_tx = res_tx.clone();
            scope.spawn(move || {
                loop {
                    if cancel_ref.load(Ordering::Acquire) {
                        break;
                    }
                    let i = idx_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = work_items.get(i) else {
                        break;
                    };
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        execute_work_item(item, scan_since_ms)
                    }))
                    .unwrap_or_else(|_| error_outcome(item));
                    if worker_tx.send(outcome).is_err() {
                        break;
                    }
                }
            });
        }
        drop(res_tx);

        while let Ok(outcome) = res_rx.recv() {
            on_outcome(outcome);
        }
    });
}

fn run_scan_core(
    state: &mut PersistentScannerState,
    cache_path: &Path,
    dirs: &ProviderDirs,
    retention_days: Option<u32>,
    now_ms: i64,
    live: Option<&mut LiveStreamCtx<'_>>,
) -> ScanCycleSummary {
    let want_raw = live.is_none();
    let res = run_scan_inner(
        state,
        cache_path,
        dirs,
        retention_days,
        now_ms,
        live,
        want_raw,
    );
    ScanCycleSummary {
        records: res.records.unwrap_or_default(),
        statuses: res.statuses,
        cached_hits: res.cached_hits,
        work_items_executed: res.work_items_executed,
        error_files: res.error_files,
    }
}

fn run_scan_core_rollup(
    state: &mut PersistentScannerState,
    cache_path: &Path,
    dirs: &ProviderDirs,
    retention_days: Option<u32>,
    now_ms: i64,
) -> RollupScanSummary {
    let res = run_scan_inner(state, cache_path, dirs, retention_days, now_ms, None, false);
    RollupScanSummary {
        rollup: res.rollup.unwrap_or_default(),
        statuses: res.statuses,
        cached_hits: res.cached_hits,
        work_items_executed: res.work_items_executed,
        error_files: res.error_files,
    }
}

struct ScanInnerResult {
    records: Option<Vec<UsageRecord>>,
    rollup: Option<UsageRollup>,
    statuses: Vec<ProviderSourceStatus>,
    cached_hits: usize,
    work_items_executed: usize,
    error_files: usize,
}

fn run_scan_inner(
    state: &mut PersistentScannerState,
    cache_path: &Path,
    dirs: &ProviderDirs,
    retention_days: Option<u32>,
    now_ms: i64,
    mut live: Option<&mut LiveStreamCtx<'_>>,
    want_raw_records: bool,
) -> ScanInnerResult {
    let scan_since_ms = retention_cutoff_ms(retention_days, now_ms).unwrap_or(0);
    let discovery_since_ms = if scan_since_ms > 0 {
        scan_since_ms.saturating_sub(5 * DAY_MS)
    } else {
        0
    };
    let today_day = local_day_string(now_ms);
    let minute_bucket = now_ms.div_euclid(60_000);

    let mut entries_refreshed_from_disk = false;
    let mut initial_rollup_cache: Option<(Arc<UsageRollup>, Option<i64>, Option<i64>)> = None;

    if state.sql_cache.is_none() {
        state.sql_cache = UsageSqlCache::open_or_recreate(cache_path).ok();
    }

    if !state.cache_loaded
        && let Some(ref mut cache) = state.sql_cache
    {
        match cache.load_file_metas() {
            Ok(loaded) => {
                for (k, v) in loaded {
                    if !state.memory_only_entries.contains_key(&k) {
                        state.file_metas.insert(k, v);
                        entries_refreshed_from_disk = true;
                    }
                }
                state.cache_loaded = true;
            }
            Err(err) if is_corrupt_sqlite_error(&err) => {
                state.reset_cache(cache_path, true);
                entries_refreshed_from_disk = true;
            }
            Err(_) => {}
        }

        if state.cache_loaded
            && let Some(ref ctx) = live
            && !state.file_metas.is_empty()
        {
            let (cached_rollup, next_ag, next_non_ag) =
                build_rollup_from_cache(state, cache_path, scan_since_ms, now_ms);
            if cached_rollup.total_records > 0 {
                let arc = Arc::new(cached_rollup);
                let _ = ctx
                    .worker_tx
                    .send(WorkerMsg::RollupSnapshot(Arc::clone(&arc)));
                initial_rollup_cache = Some((arc, next_ag, next_non_ag));
            }
        }
    }

    let had_mem_before_flush = !state.memory_only_entries.is_empty();
    let mut flush_ok = state.flush_memory_only(cache_path);
    let flushed_mem = had_mem_before_flush && state.memory_only_entries.is_empty();

    let (claude_disc, codex_disc, grok_disc, pi_disc, muse_disc, ag_disc, oc_targets) =
        std::thread::scope(|s| {
            let h_claude =
                s.spawn(|| discover_transcript_dirs(&dirs.claude, None, discovery_since_ms));
            let h_codex =
                s.spawn(|| discover_transcript_dirs(&dirs.codex, None, discovery_since_ms));
            let h_grok = s.spawn(|| {
                discover_transcript_dirs(&dirs.grok, Some("updates.jsonl"), discovery_since_ms)
            });
            let h_pi = s.spawn(|| discover_transcript_dirs(&dirs.pi, None, discovery_since_ms));
            let h_muse = s.spawn(|| {
                discover_transcript_dirs(&dirs.muse, Some("session.jsonl"), discovery_since_ms)
            });
            let h_ag = s.spawn(|| discover_antigravity_dbs(&dirs.antigravity));
            let h_oc = s.spawn(|| discover_opencode_targets(&dirs.opencode));
            let err_transcript = || DiscoveredTranscripts {
                had_error: true,
                ..Default::default()
            };
            let err_ag = || crate::usage::providers::antigravity::AntigravityDiscovery {
                had_error: true,
                ..Default::default()
            };
            let err_oc = || crate::usage::providers::opencode::OpenCodeTargets {
                had_error: true,
                ..Default::default()
            };
            (
                h_claude.join().unwrap_or_else(|_| err_transcript()),
                h_codex.join().unwrap_or_else(|_| err_transcript()),
                h_grok.join().unwrap_or_else(|_| err_transcript()),
                h_pi.join().unwrap_or_else(|_| err_transcript()),
                h_muse.join().unwrap_or_else(|_| err_transcript()),
                h_ag.join().unwrap_or_else(|_| err_ag()),
                h_oc.join().unwrap_or_else(|_| err_oc()),
            )
        });

    let mut tracks: HashMap<UsageProviderKind, ProviderTrack> = HashMap::new();
    let mut work_items: Vec<WorkItem> = Vec::new();
    let mut cached_hits = 0usize;
    let mut batched_deferred_appends = 0usize;

    if !state.failed_file_fingerprints.is_empty() {
        state
            .failed_file_fingerprints
            .retain(|k, _| Path::new(k).exists());
    }

    let silent_large_batch = live.as_ref().is_some_and(|ctx| ctx.silent);
    let plan_now = Instant::now();
    plan_transcript_provider(
        TaskKind::Claude,
        claude_disc,
        scan_since_ms,
        silent_large_batch,
        now_ms,
        plan_now,
        state,
        &mut tracks,
        &mut work_items,
        &mut cached_hits,
        &mut batched_deferred_appends,
    );
    plan_transcript_provider(
        TaskKind::Codex,
        codex_disc,
        scan_since_ms,
        silent_large_batch,
        now_ms,
        plan_now,
        state,
        &mut tracks,
        &mut work_items,
        &mut cached_hits,
        &mut batched_deferred_appends,
    );
    plan_transcript_provider(
        TaskKind::Grok,
        grok_disc,
        scan_since_ms,
        silent_large_batch,
        now_ms,
        plan_now,
        state,
        &mut tracks,
        &mut work_items,
        &mut cached_hits,
        &mut batched_deferred_appends,
    );
    plan_transcript_provider(
        TaskKind::Pi,
        pi_disc,
        scan_since_ms,
        silent_large_batch,
        now_ms,
        plan_now,
        state,
        &mut tracks,
        &mut work_items,
        &mut cached_hits,
        &mut batched_deferred_appends,
    );
    plan_transcript_provider(
        TaskKind::Muse,
        muse_disc,
        scan_since_ms,
        silent_large_batch,
        now_ms,
        plan_now,
        state,
        &mut tracks,
        &mut work_items,
        &mut cached_hits,
        &mut batched_deferred_appends,
    );

    {
        let track = tracks.entry(UsageProviderKind::Antigravity).or_default();
        track.any_dir_found = ag_disc.any_dir_found;
        if ag_disc.had_error {
            track.had_error = true;
        }
        for (path, size, mtime) in ag_disc.dbs {
            let key = path.to_string_lossy().into_owned();
            track.files_scanned += 1;
            let fp = db_wal_fingerprint(&path);
            let unchanged = state.file_metas.get(&key).is_some_and(|c| {
                c.provider == UsageProviderKind::Antigravity
                    && fp.is_some()
                    && c.fingerprint.as_deref() == fp.as_deref()
                    && c.has_ag_unit
                    && c.scanned_since_ms <= scan_since_ms
            });
            if unchanged {
                cached_hits += 1;
            } else if silent_large_batch
                && is_failed_file_backed_off(
                    &state.failed_file_fingerprints,
                    &key,
                    size,
                    mtime,
                    &fp,
                    plan_now,
                )
            {
                track.had_error = true;
            } else {
                work_items.push(WorkItem {
                    kind: TaskKind::AntigravityDb,
                    key,
                    path,
                    file_size: size,
                    mtime_ms: mtime,
                    fingerprint: fp,
                    resume_offset: 0,
                    resume_guard: None,
                    codex_state: None,
                    pi_state: None,
                });
            }
        }
    }

    {
        let track = tracks.entry(UsageProviderKind::OpenCode).or_default();
        track.any_dir_found = oc_targets.any_dir_found;
        if oc_targets.had_error {
            track.had_error = true;
        }
        let mut seen = HashSet::new();

        for (path, size, mtime) in oc_targets.dbs {
            let key = path.to_string_lossy().into_owned();
            if !seen.insert(key.clone()) {
                continue;
            }
            track.files_scanned += 1;
            let fp = db_wal_fingerprint(&path);
            let unchanged = state.file_metas.get(&key).is_some_and(|c| {
                c.provider == UsageProviderKind::OpenCode
                    && fp.is_some()
                    && c.fingerprint.as_deref() == fp.as_deref()
                    && c.scanned_since_ms <= scan_since_ms
            });
            if unchanged {
                cached_hits += 1;
            } else if silent_large_batch
                && is_failed_file_backed_off(
                    &state.failed_file_fingerprints,
                    &key,
                    size,
                    mtime,
                    &fp,
                    plan_now,
                )
            {
                track.had_error = true;
            } else {
                work_items.push(WorkItem {
                    kind: TaskKind::OpenCodeDb,
                    key,
                    path,
                    file_size: size,
                    mtime_ms: mtime,
                    fingerprint: fp,
                    resume_offset: 0,
                    resume_guard: None,
                    codex_state: None,
                    pi_state: None,
                });
            }
        }

        for (path, size, mtime, fp) in oc_targets.json_files {
            let key = path.to_string_lossy().into_owned();
            if !seen.insert(key.clone()) {
                continue;
            }
            track.files_scanned += 1;
            let unchanged = state.file_metas.get(&key).is_some_and(|c| {
                c.provider == UsageProviderKind::OpenCode
                    && c.file_size == size
                    && c.mtime_ms == mtime
                    && c.next_offset == size
                    && c.scanned_since_ms <= scan_since_ms
                    && c.fingerprint
                        .as_deref()
                        .is_none_or(|cf| Some(cf) == fp.as_deref())
            });
            if unchanged {
                cached_hits += 1;
            } else if silent_large_batch
                && is_failed_file_backed_off(
                    &state.failed_file_fingerprints,
                    &key,
                    size,
                    mtime,
                    &fp,
                    plan_now,
                )
            {
                track.had_error = true;
            } else {
                work_items.push(WorkItem {
                    kind: TaskKind::OpenCodeJson,
                    key,
                    path,
                    file_size: size,
                    mtime_ms: mtime,
                    fingerprint: fp,
                    resume_offset: 0,
                    resume_guard: None,
                    codex_state: None,
                    pi_state: None,
                });
            }
        }
    }

    let clock_rolled =
        state.last_emitted_day != today_day || state.last_emitted_minute_bucket != minute_bucket;
    let ag_aged_out =
        scan_since_ms > 0 && state.next_ag_expiry_ms.is_some_and(|ts| ts < scan_since_ms);
    let non_ag_aged_out = scan_since_ms > 0
        && state
            .next_non_ag_expiry_ms
            .is_some_and(|ts| ts < scan_since_ms);
    if ag_aged_out && retention_days.is_some() {
        state.pending_ag_prune = true;
    }
    let needs_disk_prune = retention_days.is_some()
        && state.sql_cache.is_some()
        && (!state.initial_prune_done
            || state.last_pruned_day != today_day
            || state.last_pruned_retention_days != retention_days
            || state.pending_ag_prune
            || non_ag_aged_out);

    if let Some(ref ctx) = live
        && ctx.silent
        && state.has_completed_once
        && state.last_emitted_retention_days == Some(retention_days)
        && !entries_refreshed_from_disk
        && work_items.is_empty()
        && !needs_disk_prune
        && !ag_aged_out
        && !non_ag_aged_out
        && build_statuses(&tracks) == state.last_statuses
    {
        let done_ms = chrono::Utc::now().timestamp_millis();
        if batched_deferred_appends == 0
            && (cached_hits > 0 || !tracks.values().any(|t| t.had_error))
        {
            ctx.last_refreshed_at_ms.store(done_ms, Ordering::Release);
        }
        if clock_rolled {
            state.last_emitted_day = today_day;
            state.last_emitted_minute_bucket = minute_bucket;
            let _ = ctx
                .worker_tx
                .send(WorkerMsg::RefreshClock { now_ms: done_ms });
        }
        if let Ok(mut mb) = ctx.mailbox.lock() {
            mb.dirty = true;
        }
        (ctx.waker)();
        return ScanInnerResult {
            records: None,
            rollup: None,
            statuses: Vec::new(),
            cached_hits,
            work_items_executed: 0,
            error_files: 0,
        };
    }

    if !work_items.is_empty() || needs_disk_prune || flushed_mem {
        initial_rollup_cache = None;
    }

    let total_files = cached_hits + work_items.len();
    let work_items_executed = work_items.len();
    let mut error_files = 0usize;

    work_items.sort_by_key(|a| std::cmp::Reverse(a.mtime_ms));

    if let Some(ref ctx) = live
        && !ctx.silent
        && !work_items.is_empty()
    {
        let initial_provider = work_items[0].kind.provider();
        push_progress(
            ctx.mailbox,
            ctx.waker,
            ctx.scan_id,
            cached_hits,
            total_files,
            initial_provider,
        );
    }

    if !work_items.is_empty() {
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .saturating_sub(1)
            .clamp(2, 6)
            .min(work_items.len());

        let mut completed = 0usize;
        let mut last_progress_at = Instant::now();
        let mut last_snapshot_at = Instant::now();
        let mut emitted_initial_snapshot = false;
        let mut dirty_since_snapshot = false;
        let mut flush_backed_off = false;
        let mut pending_flush: Vec<CachedFileEntry> = Vec::with_capacity(32);
        let mut pending_flush_records = 0usize;

        run_work_items_scoped(&work_items, worker_count, scan_since_ms, |outcome| {
            completed += 1;
            let provider = outcome.kind.provider();
            if outcome.vanished {
                state.failed_file_fingerprints.remove(&outcome.key);
                let track = tracks.entry(provider).or_default();
                track.files_scanned = track.files_scanned.saturating_sub(1);
            } else if outcome.had_error {
                let now_inst = Instant::now();
                let next_backoff = state
                    .failed_file_fingerprints
                    .get(&outcome.key)
                    .filter(|(fs, fm, ffp, _, _)| {
                        *fs == outcome.file_size
                            && *fm == outcome.mtime_ms
                            && *ffp == outcome.fingerprint
                    })
                    .map_or(60u64, |(_, _, _, _, prev)| prev.saturating_mul(2).min(900));
                state.failed_file_fingerprints.insert(
                    outcome.key.clone(),
                    (
                        outcome.file_size,
                        outcome.mtime_ms,
                        outcome.fingerprint.clone(),
                        now_inst + Duration::from_secs(next_backoff),
                        next_backoff,
                    ),
                );
                let track = tracks.entry(provider).or_default();
                track.had_error = true;
                error_files += 1;
            } else {
                state.failed_file_fingerprints.remove(&outcome.key);
                if let Some(ref st) = outcome.codex_state {
                    let track = tracks.entry(provider).or_default();
                    track.malformed_records += st.malformed_records;
                }
                if let Some((entry, total_oversized)) =
                    build_updated_entry(state, outcome, scan_since_ms, now_ms)
                {
                    if total_oversized > 0 {
                        let track = tracks.entry(provider).or_default();
                        track.malformed_records += total_oversized;
                        track.had_error = true;
                    }
                    if flush_backed_off {
                        state.file_metas.insert(entry.key.clone(), entry.meta());
                        state.memory_only_entries.insert(entry.key.clone(), entry);
                    } else {
                        pending_flush_records += entry.records.len();
                        pending_flush.push(entry);
                    }
                    dirty_since_snapshot = true;
                }
            }

            if !flush_backed_off && (pending_flush.len() >= 32 || pending_flush_records >= 8_192) {
                if !state.persist_batch(cache_path, &mut pending_flush) {
                    flush_backed_off = true;
                }
                pending_flush_records = 0;
            }

            if let Some(ref ctx) = live {
                if !ctx.silent && last_progress_at.elapsed() >= Duration::from_millis(100) {
                    push_progress(
                        ctx.mailbox,
                        ctx.waker,
                        ctx.scan_id,
                        cached_hits + completed,
                        total_files,
                        provider,
                    );
                    last_progress_at = Instant::now();
                }

                let snapshot_interval = if !emitted_initial_snapshot {
                    Duration::from_millis(200)
                } else if state.file_metas.len() > 4_000 {
                    Duration::from_millis(4_000)
                } else if state.file_metas.len() > 1_000 {
                    Duration::from_millis(1_500)
                } else {
                    Duration::from_millis(500)
                };
                if !ctx.silent
                    && dirty_since_snapshot
                    && last_snapshot_at.elapsed() >= snapshot_interval
                {
                    if !pending_flush.is_empty() {
                        if !state.persist_batch(cache_path, &mut pending_flush) {
                            flush_backed_off = true;
                        }
                        pending_flush_records = 0;
                    }
                    let (snapshot, _, _) =
                        build_rollup_from_cache(state, cache_path, scan_since_ms, now_ms);
                    let _ = ctx
                        .worker_tx
                        .send(WorkerMsg::RollupSnapshot(Arc::new(snapshot)));
                    last_snapshot_at = Instant::now();
                    emitted_initial_snapshot = true;
                    dirty_since_snapshot = false;
                }
            }
        });

        if !pending_flush.is_empty() && !state.persist_batch(cache_path, &mut pending_flush) {
            flush_ok = false;
        }
        if flush_backed_off {
            flush_ok = false;
        }
    }

    let already_pruning = !state.initial_prune_done
        || state.last_pruned_day != today_day
        || state.last_pruned_retention_days != retention_days
        || state.pending_ag_prune;

    let mut did_prune = false;
    if retention_days.is_none() {
        state.last_pruned_retention_days = None;
        state.pending_ag_prune = false;
    } else if already_pruning || non_ag_aged_out {
        if !flush_ok {
            state.pending_ag_prune = true;
        } else if let Some(ref mut cache) = state.sql_cache {
            match cache.prune_expired_disk(
                &mut state.file_metas,
                retention_days,
                now_ms,
                &mut state.memory_only_entries,
            ) {
                Ok(changed) => {
                    did_prune = changed;
                    state.initial_prune_done = true;
                    state.pending_ag_prune = false;
                    state.last_pruned_day = today_day.clone();
                    state.last_pruned_retention_days = retention_days;
                }
                Err(err) if is_corrupt_sqlite_error(&err) => {
                    state.reset_cache(cache_path, false);
                    state.pending_ag_prune = true;
                }
                Err(_) => {
                    state.pending_ag_prune = true;
                }
            }
        }
    }

    if did_prune {
        initial_rollup_cache = None;
    }

    let statuses = build_statuses(&tracks);
    state.last_statuses = statuses.clone();

    let done_ms = if live.is_some() {
        chrono::Utc::now().timestamp_millis()
    } else {
        now_ms
    };
    let scan_failed_completely = cached_hits == 0
        && ((work_items_executed > 0 && error_files == work_items_executed)
            || (work_items_executed == 0 && tracks.values().any(|t| t.had_error)));

    if want_raw_records {
        let (all_records, next_ag, next_non_ag) =
            assemble_records_from_cache(state, cache_path, scan_since_ms);
        state.next_ag_expiry_ms = next_ag;
        state.next_non_ag_expiry_ms = next_non_ag;
        if let Some(ref mut cache) = state.sql_cache {
            cache.shrink_memory();
        }
        state.has_completed_once = true;
        state.last_emitted_retention_days = Some(retention_days);
        state.last_emitted_day = local_day_string(done_ms);
        state.last_emitted_minute_bucket = done_ms.div_euclid(60_000);
        return ScanInnerResult {
            records: Some(all_records),
            rollup: None,
            statuses,
            cached_hits,
            work_items_executed,
            error_files,
        };
    }

    let (rollup_arc, next_ag, next_non_ag) = match initial_rollup_cache {
        Some(cached) => cached,
        None => {
            let (rollup, ag, non_ag) =
                build_rollup_from_cache(state, cache_path, scan_since_ms, done_ms);
            (Arc::new(rollup), ag, non_ag)
        }
    };
    state.next_ag_expiry_ms = next_ag;
    state.next_non_ag_expiry_ms = next_non_ag;
    if let Some(ref mut cache) = state.sql_cache {
        cache.shrink_memory();
    }

    state.has_completed_once = true;
    state.last_emitted_retention_days = Some(retention_days);
    state.last_emitted_day = local_day_string(done_ms);
    state.last_emitted_minute_bucket = done_ms.div_euclid(60_000);

    if let Some(ctx) = live.take() {
        let reported_at_ms = if scan_failed_completely {
            0
        } else if batched_deferred_appends > 0 {
            ctx.last_refreshed_at_ms.load(Ordering::Acquire)
        } else {
            ctx.last_refreshed_at_ms.store(done_ms, Ordering::Release);
            done_ms
        };
        let _ = ctx.worker_tx.send(WorkerMsg::ScanCompleted {
            scan_id: ctx.scan_id,
            rollup: rollup_arc,
            statuses,
            scanned_at_ms: reported_at_ms,
            clock_now_ms: done_ms,
            silent: ctx.silent,
        });
        return ScanInnerResult {
            records: None,
            rollup: None,
            statuses: Vec::new(),
            cached_hits,
            work_items_executed,
            error_files,
        };
    }

    let rollup = Arc::try_unwrap(rollup_arc).unwrap_or_else(|a| (*a).clone());
    ScanInnerResult {
        records: None,
        rollup: Some(rollup),
        statuses,
        cached_hits,
        work_items_executed,
        error_files,
    }
}

#[derive(Default)]
struct DiscoveredTranscripts {
    files: Vec<(PathBuf, String, u64, i64, Option<String>)>,
    any_dir_found: bool,
    had_error: bool,
}

fn discover_transcript_dirs(
    dirs: &[PathBuf],
    exact_file_name: Option<&str>,
    since_ms: i64,
) -> DiscoveredTranscripts {
    let mut out = DiscoveredTranscripts::default();
    let mut visited = HashSet::new();
    for dir in dirs {
        let canon_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        match collect_transcript_files(&canon_dir, exact_file_name, since_ms) {
            Ok((files, had_err)) => {
                out.any_dir_found = true;
                if had_err {
                    out.had_error = true;
                }
                for (path, size, mtime, fp) in files {
                    let key = path.to_string_lossy().into_owned();
                    if visited.insert(key.clone()) {
                        out.files.push((path, key, size, mtime, fp));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                out.any_dir_found = true;
                out.had_error = true;
            }
        }
    }
    out
}

const LARGE_ACTIVE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const LARGE_ACTIVE_APPEND_BURST_BYTES: u64 = 1024 * 1024;
const LARGE_ACTIVE_BASE_BATCH_MS: i64 = 30_000;

fn same_unix_file_id(a: Option<&str>, b: Option<&str>) -> bool {
    fn parse(s: &str) -> Option<(&str, &str)> {
        let mut it = s.split(':');
        Some((it.next()?, it.next()?))
    }
    match (a.and_then(parse), b.and_then(parse)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => true,
        _ => false,
    }
}

fn is_failed_file_backed_off(
    failed_fps: &HashMap<String, (u64, i64, Option<String>, Instant, u64)>,
    key: &str,
    size: u64,
    mtime: i64,
    fp: &Option<String>,
    now: Instant,
) -> bool {
    failed_fps.get(key).is_some_and(|(fs, fm, ffp, until, _)| {
        *fs == size && *fm == mtime && ffp == fp && now < *until
    })
}

#[allow(clippy::too_many_arguments)]
fn plan_transcript_provider(
    kind: TaskKind,
    discovered: DiscoveredTranscripts,
    scan_since_ms: i64,
    silent_large_batch: bool,
    now_ms: i64,
    plan_now: Instant,
    state: &mut PersistentScannerState,
    tracks: &mut HashMap<UsageProviderKind, ProviderTrack>,
    work_items: &mut Vec<WorkItem>,
    cached_hits: &mut usize,
    batched_deferred_appends: &mut usize,
) {
    let provider = kind.provider();
    let track = tracks.entry(provider).or_default();
    track.any_dir_found = discovered.any_dir_found;
    if discovered.had_error {
        track.had_error = true;
    }

    enum PlanAction {
        CachedHit,
        BatchedAppend,
        BackedOff,
        Scan(u64, Option<u64>),
    }

    for (path, key, size, mtime, fp) in discovered.files {
        track.files_scanned += 1;

        let action = {
            let existing = state
                .file_metas
                .get(&key)
                .filter(|c| c.provider == provider);
            let can_reuse_checkpoint =
                existing.is_some_and(|c| c.scanned_since_ms <= scan_since_ms);
            let unchanged = can_reuse_checkpoint
                && existing.is_some_and(|c| {
                    c.file_size == size
                        && c.mtime_ms == mtime
                        && c.fingerprint
                            .as_deref()
                            .is_none_or(|cf| Some(cf) == fp.as_deref())
                });
            let batched_large_append = !unchanged
                && silent_large_batch
                && can_reuse_checkpoint
                && existing.is_some_and(|c| {
                    size > LARGE_ACTIVE_FILE_BYTES
                        && size > c.file_size
                        && c.next_offset > 0
                        && size.saturating_sub(c.file_size) < LARGE_ACTIVE_APPEND_BURST_BYTES
                        && mtime >= c.mtime_ms
                        && same_unix_file_id(c.fingerprint.as_deref(), fp.as_deref())
                        && now_ms >= c.updated_at_ms
                        && {
                            let mult = (size / LARGE_ACTIVE_FILE_BYTES).clamp(1, 2) as i64;
                            now_ms - c.updated_at_ms < mult * LARGE_ACTIVE_BASE_BATCH_MS
                        }
                });

            if unchanged || batched_large_append {
                if let Some(c) = existing {
                    if matches!(kind, TaskKind::Codex) {
                        track.malformed_records += c.codex_malformed_records;
                    }
                    if c.oversized_lines > 0 {
                        track.malformed_records += c.oversized_lines;
                        track.had_error = true;
                    }
                }
                if batched_large_append {
                    PlanAction::BatchedAppend
                } else {
                    PlanAction::CachedHit
                }
            } else if silent_large_batch
                && is_failed_file_backed_off(
                    &state.failed_file_fingerprints,
                    &key,
                    size,
                    mtime,
                    &fp,
                    plan_now,
                )
            {
                track.had_error = true;
                PlanAction::BackedOff
            } else {
                let resume_source = existing
                    .filter(|c| can_reuse_checkpoint && c.next_offset > 0 && size >= c.next_offset);
                PlanAction::Scan(
                    resume_source.map_or(0, |c| c.next_offset),
                    resume_source.and_then(|c| c.guard_hash),
                )
            }
        };

        let (resume_offset, resume_guard) = match action {
            PlanAction::CachedHit => {
                *cached_hits += 1;
                continue;
            }
            PlanAction::BatchedAppend => {
                *batched_deferred_appends += 1;
                continue;
            }
            PlanAction::BackedOff => continue,
            PlanAction::Scan(off, guard) => (off, guard),
        };

        let (codex_state, pi_state) =
            if resume_offset > 0 && matches!(kind, TaskKind::Codex | TaskKind::Pi) {
                state.load_resume_states(&key)
            } else {
                (None, None)
            };

        work_items.push(WorkItem {
            kind,
            key,
            path,
            file_size: size,
            mtime_ms: mtime,
            fingerprint: fp,
            resume_offset,
            resume_guard,
            codex_state,
            pi_state,
        });
    }
}

fn execute_work_item(item: &WorkItem, scan_since_ms: i64) -> WorkerOutcome {
    let mut outcome = match item.kind {
        TaskKind::Claude => {
            let fallback_project = claude_fallback_project_for_path(&item.path);
            let mut fallback = |line: &str| parse_claude_line(line, fallback_project.as_deref());
            run_stateless_transcript(item, CLAUDE_MARKERS, &mut fallback)
        }
        TaskKind::Grok => {
            let mut f = |line: &str| parse_grok_line(line);
            run_stateless_transcript(item, GROK_MARKERS, &mut f)
        }
        TaskKind::Muse => {
            let mut f = |line: &str| parse_muse_line(line);
            run_stateless_transcript(item, MUSE_MARKERS, &mut f)
        }
        TaskKind::Codex => execute_codex_item(item),
        TaskKind::Pi => execute_pi_item(item),
        TaskKind::AntigravityDb => match read_antigravity_db_unit(&item.path) {
            Ok(unit) => WorkerOutcome {
                kind: item.kind,
                key: item.key.clone(),
                file_size: item.file_size,
                mtime_ms: item.mtime_ms,
                resume_offset: 0,
                next_offset: item.file_size,
                guard_hash: None,
                fingerprint: item.fingerprint.clone(),
                codex_state: None,
                pi_state: None,
                ag_unit: Some(unit),
                delta_records: Vec::new(),
                oversized_lines: 0,
                reset_occurred: true,
                had_error: false,
                vanished: false,
            },
            Err(_) => {
                if matches!(fs::symlink_metadata(&item.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                {
                    vanished_outcome(item)
                } else {
                    error_outcome(item)
                }
            }
        },
        TaskKind::OpenCodeDb => match read_opencode_db_records(&item.path, scan_since_ms) {
            Ok(records) => WorkerOutcome {
                kind: item.kind,
                key: item.key.clone(),
                file_size: item.file_size,
                mtime_ms: item.mtime_ms,
                resume_offset: 0,
                next_offset: item.file_size,
                guard_hash: None,
                fingerprint: item.fingerprint.clone(),
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                delta_records: records,
                oversized_lines: 0,
                reset_occurred: true,
                had_error: false,
                vanished: false,
            },
            Err(_) => {
                if matches!(fs::symlink_metadata(&item.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                {
                    vanished_outcome(item)
                } else {
                    error_outcome(item)
                }
            }
        },
        TaskKind::OpenCodeJson => match fs::File::open(&item.path) {
            Ok(file) => {
                const MAX_OPENCODE_JSON_BYTES: u64 = 16 * 1024 * 1024;
                let meta = file.metadata().ok();
                if meta
                    .as_ref()
                    .is_some_and(|m| m.len() > MAX_OPENCODE_JSON_BYTES)
                {
                    return error_outcome(item);
                }
                let mut raw_bytes = Vec::new();
                if std::io::Read::read_to_end(
                    &mut std::io::Read::take(file, MAX_OPENCODE_JSON_BYTES + 1),
                    &mut raw_bytes,
                )
                .is_err()
                    || raw_bytes.len() as u64 > MAX_OPENCODE_JSON_BYTES
                {
                    return error_outcome(item);
                }
                let Ok(raw) = String::from_utf8(raw_bytes) else {
                    return error_outcome(item);
                };
                let mtime_ms = meta
                    .as_ref()
                    .map(crate::usage::transcript::file_mtime_ms)
                    .unwrap_or(item.mtime_ms);
                let file_size = meta.as_ref().map(|m| m.len()).unwrap_or(item.file_size);
                let fingerprint = meta
                    .as_ref()
                    .and_then(crate::usage::transcript::file_identity_fingerprint)
                    .or_else(|| item.fingerprint.clone());
                let recs = parse_opencode_message(&raw, None, None, Some(mtime_ms), None)
                    .into_iter()
                    .filter(|r| scan_since_ms <= 0 || r.timestamp_ms >= scan_since_ms)
                    .collect();
                WorkerOutcome {
                    kind: item.kind,
                    key: item.key.clone(),
                    file_size,
                    mtime_ms,
                    resume_offset: 0,
                    next_offset: file_size,
                    guard_hash: None,
                    fingerprint,
                    codex_state: None,
                    pi_state: None,
                    ag_unit: None,
                    delta_records: recs,
                    oversized_lines: 0,
                    reset_occurred: true,
                    had_error: false,
                    vanished: false,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vanished_outcome(item),
            Err(_) => error_outcome(item),
        },
    };
    if !outcome.had_error && !outcome.vanished {
        dedupe_file_records(item.kind.provider(), &mut outcome.delta_records);
    }
    outcome
}

fn run_stateless_transcript<F>(
    item: &WorkItem,
    markers: &[&str],
    parse_line: &mut F,
) -> WorkerOutcome
where
    F: FnMut(&str) -> Vec<UsageRecord>,
{
    match read_transcript_file(
        &item.path,
        markers,
        item.resume_offset,
        item.resume_guard,
        parse_line,
    ) {
        Ok(res) => WorkerOutcome {
            kind: item.kind,
            key: item.key.clone(),
            file_size: res.file_size,
            mtime_ms: res.mtime_ms,
            resume_offset: item.resume_offset,
            next_offset: res.next_offset,
            guard_hash: res.guard_hash,
            fingerprint: res.fingerprint,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            delta_records: res.records,
            oversized_lines: res.oversized_lines,
            reset_occurred: res.reset_occurred || item.resume_offset == 0,
            had_error: false,
            vanished: false,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vanished_outcome(item),
        Err(_) => error_outcome(item),
    }
}

fn execute_stateful_transcript<S, F>(
    item: &WorkItem,
    markers: &[&str],
    prior_state: Option<&S>,
    mut parse_line: F,
) -> Result<(crate::usage::transcript::TranscriptReadResult, S, bool), std::io::Error>
where
    S: Clone + Default,
    F: FnMut(&str, &mut S) -> Vec<UsageRecord>,
{
    let can_resume = item.resume_offset > 0 && item.resume_guard.is_some() && prior_state.is_some();
    let mut state = if can_resume {
        prior_state.cloned().unwrap_or_default()
    } else {
        S::default()
    };
    let (resume_offset, resume_guard) = if can_resume {
        (item.resume_offset, item.resume_guard)
    } else {
        (0, None)
    };
    let res = read_transcript_file_stateful(
        &item.path,
        markers,
        resume_offset,
        resume_guard,
        &mut state,
        |st| *st = S::default(),
        |line, st| parse_line(line, st),
    )?;
    let reset = !can_resume || res.reset_occurred;
    Ok((res, state, reset))
}

fn execute_codex_item(item: &WorkItem) -> WorkerOutcome {
    match execute_stateful_transcript(
        item,
        CODEX_MARKERS,
        item.codex_state.as_ref(),
        parse_codex_line,
    ) {
        Ok((res, state, reset_occurred)) => WorkerOutcome {
            kind: item.kind,
            key: item.key.clone(),
            file_size: res.file_size,
            mtime_ms: res.mtime_ms,
            resume_offset: item.resume_offset,
            next_offset: res.next_offset,
            guard_hash: res.guard_hash,
            fingerprint: res.fingerprint,
            codex_state: Some(state),
            pi_state: None,
            ag_unit: None,
            delta_records: res.records,
            oversized_lines: res.oversized_lines,
            reset_occurred,
            had_error: false,
            vanished: false,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vanished_outcome(item),
        Err(_) => error_outcome(item),
    }
}

fn execute_pi_item(item: &WorkItem) -> WorkerOutcome {
    match execute_stateful_transcript(item, PI_MARKERS, item.pi_state.as_ref(), parse_pi_line) {
        Ok((res, state, reset_occurred)) => WorkerOutcome {
            kind: item.kind,
            key: item.key.clone(),
            file_size: res.file_size,
            mtime_ms: res.mtime_ms,
            resume_offset: item.resume_offset,
            next_offset: res.next_offset,
            guard_hash: res.guard_hash,
            fingerprint: res.fingerprint,
            codex_state: None,
            pi_state: Some(state),
            ag_unit: None,
            delta_records: res.records,
            oversized_lines: res.oversized_lines,
            reset_occurred,
            had_error: false,
            vanished: false,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vanished_outcome(item),
        Err(_) => error_outcome(item),
    }
}

fn error_outcome(item: &WorkItem) -> WorkerOutcome {
    WorkerOutcome {
        kind: item.kind,
        key: item.key.clone(),
        file_size: item.file_size,
        mtime_ms: item.mtime_ms,
        resume_offset: item.resume_offset,
        next_offset: item.resume_offset,
        guard_hash: item.resume_guard,
        fingerprint: item.fingerprint.clone(),
        codex_state: None,
        pi_state: None,
        ag_unit: None,
        delta_records: Vec::new(),
        oversized_lines: 0,
        reset_occurred: false,
        had_error: true,
        vanished: false,
    }
}

fn vanished_outcome(item: &WorkItem) -> WorkerOutcome {
    WorkerOutcome {
        kind: item.kind,
        key: item.key.clone(),
        file_size: item.file_size,
        mtime_ms: item.mtime_ms,
        resume_offset: item.resume_offset,
        next_offset: item.resume_offset,
        guard_hash: item.resume_guard,
        fingerprint: item.fingerprint.clone(),
        codex_state: None,
        pi_state: None,
        ag_unit: None,
        delta_records: Vec::new(),
        oversized_lines: 0,
        reset_occurred: false,
        had_error: false,
        vanished: true,
    }
}

fn merge_outcome_with_prior(
    prior: Option<CachedFileEntry>,
    mut outcome: WorkerOutcome,
    scanned_since_ms: i64,
    updated_at_ms: i64,
) -> Option<(CachedFileEntry, u64)> {
    let raw_delta_len = outcome.delta_records.len();
    if scanned_since_ms > 0 {
        outcome
            .delta_records
            .retain(|r| r.timestamp_ms >= scanned_since_ms);
    }
    let dropped_delta = outcome.delta_records.len() < raw_delta_len;
    let file_size = outcome.file_size.max(outcome.next_offset);
    let provider = outcome.kind.provider();
    let key = outcome.key;
    if !outcome.reset_occurred {
        let mut existing = prior?;
        if existing.next_offset != outcome.resume_offset {
            return None;
        }
        existing.provider = provider;
        existing.file_size = file_size;
        existing.mtime_ms = outcome.mtime_ms;
        existing.next_offset = outcome.next_offset;
        if dropped_delta {
            existing.scanned_since_ms = existing.scanned_since_ms.max(scanned_since_ms);
        }
        existing.oversized_lines = existing
            .oversized_lines
            .saturating_add(outcome.oversized_lines);
        existing.guard_hash = outcome.guard_hash;
        existing.fingerprint = outcome.fingerprint;
        existing.codex_state = outcome.codex_state;
        existing.pi_state = outcome.pi_state;
        existing.ag_unit = outcome.ag_unit;
        existing.records.extend(outcome.delta_records);
        dedupe_file_records(provider, &mut existing.records);
        existing.updated_at_ms = updated_at_ms;
        let total_oversized = existing.oversized_lines;
        return Some((existing, total_oversized));
    }

    if provider == UsageProviderKind::Antigravity
        && let Some(ref mut new_unit) = outcome.ag_unit
        && let Some(old_unit) = prior.as_ref().and_then(|e| e.ag_unit.as_ref())
    {
        let mut earliest_by_key: HashMap<&str, i64> = HashMap::new();
        for cand in &old_unit.candidates {
            if cand.timestamp_quality == 0 {
                for ck in &cand.keys {
                    earliest_by_key
                        .entry(ck.as_str())
                        .and_modify(|ts| *ts = (*ts).min(cand.record.timestamp_ms))
                        .or_insert(cand.record.timestamp_ms);
                }
            }
        }
        if !earliest_by_key.is_empty() {
            for cand in &mut new_unit.candidates {
                if cand.timestamp_quality == 0 {
                    let mut best = cand.record.timestamp_ms;
                    for ck in &cand.keys {
                        if let Some(&prev_ts) = earliest_by_key.get(ck.as_str()) {
                            best = best.min(prev_ts);
                        }
                    }
                    cand.record.timestamp_ms = best;
                }
            }
        }
    }

    let total_oversized = outcome.oversized_lines;
    let entry = CachedFileEntry {
        key,
        provider,
        file_size,
        mtime_ms: outcome.mtime_ms,
        next_offset: outcome.next_offset,
        scanned_since_ms,
        oversized_lines: total_oversized,
        guard_hash: outcome.guard_hash,
        fingerprint: outcome.fingerprint,
        codex_state: outcome.codex_state,
        pi_state: outcome.pi_state,
        ag_unit: outcome.ag_unit,
        records: outcome.delta_records,
        updated_at_ms,
    };
    Some((entry, total_oversized))
}

fn build_updated_entry(
    state: &mut PersistentScannerState,
    outcome: WorkerOutcome,
    scanned_since_ms: i64,
    updated_at_ms: i64,
) -> Option<(CachedFileEntry, u64)> {
    let provider = outcome.kind.provider();
    let need_prior = !outcome.reset_occurred
        || (provider == UsageProviderKind::Antigravity
            && outcome.ag_unit.is_some()
            && state
                .file_metas
                .get(&outcome.key)
                .is_some_and(|m| m.has_ag_unit));
    let prior = if need_prior {
        state.load_prior_entry(&outcome.key)
    } else {
        None
    };
    merge_outcome_with_prior(prior, outcome, scanned_since_ms, updated_at_ms)
}

#[cfg(test)]
fn apply_outcome(
    entries: &mut HashMap<String, CachedFileEntry>,
    outcome: WorkerOutcome,
    scanned_since_ms: i64,
    updated_at_ms: i64,
) -> Option<(String, u64)> {
    let key = outcome.key.clone();
    let prior = entries.get(&key).cloned();
    let (entry, total_oversized) =
        merge_outcome_with_prior(prior, outcome, scanned_since_ms, updated_at_ms)?;
    entries.insert(key.clone(), entry);
    Some((key, total_oversized))
}

fn codex_response_id_from_dedupe<'a>(dedupe_key: &'a str, session_id: &str) -> Option<&'a str> {
    let rest = dedupe_key.strip_prefix("codex:")?;
    if !session_id.is_empty()
        && let Some(after_sid) = rest.strip_prefix(session_id)
        && let Some(rid) = after_sid.strip_prefix(':')
    {
        return (!rid.is_empty()).then_some(rid);
    }
    let (_, rid) = rest.split_once(':')?;
    (!rid.is_empty()).then_some(rid)
}

const BLOOM_MIN_WORDS: usize = 65_536;
const BLOOM_MAX_WORDS: usize = 2_097_152;
const BLOOM_PROBES: u64 = 5;

struct TwoBitBloom {
    words: Vec<u64>,
    slot_mask: usize,
    adds: usize,
}

impl TwoBitBloom {
    fn with_estimated_keys(est_keys: usize) -> Self {
        let target_slots = est_keys.saturating_mul(24);
        let words = target_slots
            .div_ceil(32)
            .next_power_of_two()
            .clamp(BLOOM_MIN_WORDS, BLOOM_MAX_WORDS);
        Self {
            words: vec![0u64; words],
            slot_mask: words * 32 - 1,
            adds: 0,
        }
    }

    #[inline]
    fn slot_count(&self) -> usize {
        self.slot_mask + 1
    }

    #[inline]
    fn hashes(provider: UsageProviderKind, key: &str) -> (u64, u64) {
        let p = u64::from(provider as u8);
        let mut h1 = 0xcbf2_9ce4_8422_2325u64 ^ p;
        let mut h2 = 0x9e37_79b9_7f4a_7c15u64 ^ p.wrapping_mul(0x517c_c1b7_2722_0a95);
        for &b in key.as_bytes() {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            h2 = h2.rotate_left(5) ^ u64::from(b);
            h2 = h2.wrapping_mul(0x9e37_79b1_85eb_ca87);
        }
        h1 ^= h1 >> 33;
        h1 = h1.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h1 ^= h1 >> 33;
        h2 ^= h2 >> 30;
        h2 = h2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h2 ^= h2 >> 27;
        (h1, h2 | 1)
    }

    #[inline]
    fn add(&mut self, provider: UsageProviderKind, key: &str) {
        self.adds += 1;
        let (h1, h2) = Self::hashes(provider, key);
        for i in 0..BLOOM_PROBES {
            let slot = (h1.wrapping_add(i.wrapping_mul(h2)) as usize) & self.slot_mask;
            let word_idx = slot >> 5;
            let shift = (slot & 31) << 1;
            let cur = (self.words[word_idx] >> shift) & 3;
            if cur < 3 {
                self.words[word_idx] += 1u64 << shift;
            }
        }
    }

    #[inline]
    fn is_multi(&self, provider: UsageProviderKind, key: &str) -> bool {
        let (h1, h2) = Self::hashes(provider, key);
        for i in 0..BLOOM_PROBES {
            let slot = (h1.wrapping_add(i.wrapping_mul(h2)) as usize) & self.slot_mask;
            let word_idx = slot >> 5;
            let shift = (slot & 31) << 1;
            if ((self.words[word_idx] >> shift) & 3) < 2 {
                return false;
            }
        }
        true
    }
}

#[derive(PartialEq, Eq, Hash, Clone)]
struct CodexExactSigOwned {
    session_id: Arc<str>,
    timestamp_ms: i64,
    model: Arc<str>,
    speed: u8,
    uncached_input: u64,
    cached_input: u64,
    cache_creation: u64,
    output: u64,
    reasoning: u64,
}

impl CodexExactSigOwned {
    fn from_record(rec: &UsageRecord) -> Self {
        Self {
            session_id: Arc::clone(&rec.session_id),
            timestamp_ms: rec.timestamp_ms,
            model: Arc::clone(&rec.model),
            speed: rec.speed as u8,
            uncached_input: rec.totals.uncached_input_tokens,
            cached_input: rec.totals.cached_input_tokens,
            cache_creation: rec.totals.cache_creation_tokens,
            output: rec.totals.output_tokens,
            reasoning: rec.totals.reasoning_tokens,
        }
    }
}

type EntryCallback<'a> = &'a mut dyn FnMut(CachedFileEntry);

fn stream_state_entries(
    state: &mut PersistentScannerState,
    cache_path: &Path,
    visit: EntryCallback<'_>,
) {
    let mut mem_keys: Vec<String> = state.memory_only_entries.keys().cloned().collect();
    mem_keys.sort_unstable();
    let mut mem_idx = 0usize;
    let mut corrupt = false;
    {
        let PersistentScannerState {
            sql_cache,
            memory_only_entries,
            ..
        } = state;
        if let Some(cache) = sql_cache.as_mut() {
            let res = cache.stream_entries_ordered(|disk_entry| {
                while mem_idx < mem_keys.len() && mem_keys[mem_idx] < disk_entry.key {
                    if let Some(mem_entry) = memory_only_entries.get(&mem_keys[mem_idx]) {
                        visit(mem_entry.clone());
                    }
                    mem_idx += 1;
                }
                if mem_idx < mem_keys.len() && mem_keys[mem_idx] == disk_entry.key {
                    if let Some(mem_entry) = memory_only_entries.get(&mem_keys[mem_idx]) {
                        visit(mem_entry.clone());
                    }
                    mem_idx += 1;
                    return;
                }
                visit(disk_entry);
            });
            if let Err(err) = res
                && is_corrupt_sqlite_error(&err)
            {
                corrupt = true;
            }
        }
        while mem_idx < mem_keys.len() {
            if let Some(mem_entry) = memory_only_entries.get(&mem_keys[mem_idx]) {
                visit(mem_entry.clone());
            }
            mem_idx += 1;
        }
    }
    if corrupt {
        state.reset_cache(cache_path, true);
    }
}

fn build_rollup_from_cache(
    state: &mut PersistentScannerState,
    cache_path: &Path,
    since_ms: i64,
    now_ms: i64,
) -> (UsageRollup, Option<i64>, Option<i64>) {
    let mut non_codex_files = 0usize;
    let mut non_codex_bytes = 0u64;
    for meta in state.file_metas.values() {
        if meta.provider != UsageProviderKind::Codex
            && meta.provider != UsageProviderKind::Antigravity
        {
            non_codex_files += 1;
            non_codex_bytes = non_codex_bytes.saturating_add(meta.file_size);
        }
    }
    let est_keys = ((non_codex_bytes / 1500) as usize).max(non_codex_files.saturating_mul(100));
    build_rollup_from_stream(since_ms, now_ms, est_keys, &mut |visit| {
        stream_state_entries(state, cache_path, visit);
    })
}

fn build_rollup_from_stream(
    since_ms: i64,
    now_ms: i64,
    est_keys: usize,
    stream: &mut dyn FnMut(EntryCallback<'_>),
) -> (UsageRollup, Option<i64>, Option<i64>) {
    let mut rollup = RollupBuilder::new(now_ms);
    let mut bloom = TwoBitBloom::with_estimated_keys(est_keys);
    let mut next_ag: Option<i64> = None;
    let mut next_non_ag: Option<i64> = None;
    let mut need_pass2 = false;

    let mut ag_units: Vec<AntigravityDbCacheUnit> = Vec::new();
    let mut codex_session_files: HashMap<String, usize> = HashMap::new();
    let mut codex_parent_by_session: HashMap<String, String> = HashMap::new();
    let mut oc_suppressed_ids: HashSet<String> = HashSet::new();
    let mut oc_id_to_idx: HashMap<String, u32> = HashMap::new();
    let mut oc_uf_parent: Vec<u32> = Vec::new();
    let mut oc_uf_min_id: Vec<String> = Vec::new();

    stream(&mut |entry| {
        if entry.provider == UsageProviderKind::Antigravity {
            if let Some(unit) = entry.ag_unit {
                ag_units.push(unit);
            }
            return;
        }
        for r in &entry.records {
            next_non_ag = Some(next_non_ag.map_or(r.timestamp_ms, |m| m.min(r.timestamp_ms)));
        }
        match entry.provider {
            UsageProviderKind::Codex => {
                if let Some(ref st) = entry.codex_state
                    && let Some(ref parent) = st.parent_session_id
                    && !st.session_id.is_empty()
                    && parent != &st.session_id
                {
                    codex_parent_by_session
                        .entry(st.session_id.clone())
                        .or_insert_with(|| parent.clone());
                }
                let mut seen_in_file: HashSet<Arc<str>> = HashSet::new();
                for r in &entry.records {
                    if since_ms > 0 && r.timestamp_ms < since_ms {
                        continue;
                    }
                    need_pass2 = true;
                    if !r.session_id.is_empty() && seen_in_file.insert(Arc::clone(&r.session_id)) {
                        *codex_session_files
                            .entry(r.session_id.to_string())
                            .or_insert(0) += 1;
                    }
                }
            }
            UsageProviderKind::OpenCode => {
                let is_json = entry.key.ends_with(".json");
                for r in &entry.records {
                    if since_ms > 0 && r.timestamp_ms < since_ms {
                        if !is_json
                            && let Some(dk) = r.dedupe_key.as_deref()
                            && let Some((_, aliases)) = dk.split_once('\x1f')
                        {
                            for alias in aliases.split('\x1f') {
                                if !alias.is_empty() {
                                    oc_suppressed_ids.insert(alias.to_string());
                                }
                            }
                        }
                        continue;
                    }
                    if let Some(dk) = r.dedupe_key.as_deref() {
                        need_pass2 = true;
                        if dk.contains('\x1f') {
                            let mut parts = dk.split('\x1f');
                            if let Some(first) = parts.next() {
                                let first_id = first.strip_prefix("opencode:").unwrap_or(first);
                                if !first_id.is_empty() {
                                    let first_idx = if let Some(&idx) = oc_id_to_idx.get(first_id) {
                                        idx
                                    } else {
                                        let idx = oc_uf_parent.len() as u32;
                                        oc_uf_parent.push(idx);
                                        oc_uf_min_id.push(first_id.to_string());
                                        oc_id_to_idx.insert(first_id.to_string(), idx);
                                        idx
                                    };
                                    for alias_id in parts {
                                        if alias_id.is_empty() {
                                            continue;
                                        }
                                        let alias_idx =
                                            if let Some(&idx) = oc_id_to_idx.get(alias_id) {
                                                idx
                                            } else {
                                                let idx = oc_uf_parent.len() as u32;
                                                oc_uf_parent.push(idx);
                                                oc_uf_min_id.push(alias_id.to_string());
                                                oc_id_to_idx.insert(alias_id.to_string(), idx);
                                                idx
                                            };
                                        let mut ra = first_idx;
                                        while oc_uf_parent[ra as usize] != ra {
                                            let p = oc_uf_parent[ra as usize];
                                            oc_uf_parent[ra as usize] = oc_uf_parent[p as usize];
                                            ra = p;
                                        }
                                        let mut rb = alias_idx;
                                        while oc_uf_parent[rb as usize] != rb {
                                            let p = oc_uf_parent[rb as usize];
                                            oc_uf_parent[rb as usize] = oc_uf_parent[p as usize];
                                            rb = p;
                                        }
                                        if ra != rb {
                                            oc_uf_parent[rb as usize] = ra;
                                            if oc_uf_min_id[rb as usize] < oc_uf_min_id[ra as usize]
                                            {
                                                oc_uf_min_id[ra as usize] =
                                                    oc_uf_min_id[rb as usize].clone();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let base = dk.split('\x1f').next().unwrap_or(dk);
                        let id = base.strip_prefix("opencode:").unwrap_or(base);
                        bloom.add(UsageProviderKind::OpenCode, id);
                    } else {
                        rollup.push_record(r);
                    }
                }
            }
            _ => {
                for r in &entry.records {
                    if since_ms > 0 && r.timestamp_ms < since_ms {
                        continue;
                    }
                    if let Some(dk) = r.dedupe_key.as_deref() {
                        need_pass2 = true;
                        bloom.add(r.provider, dk);
                    } else {
                        rollup.push_record(r);
                    }
                }
            }
        }
    });

    if !ag_units.is_empty() {
        let ag_refs: Vec<&AntigravityDbCacheUnit> = ag_units.iter().collect();
        for r in finalize_antigravity_units(&ag_refs, since_ms) {
            next_ag = Some(next_ag.map_or(r.timestamp_ms, |m| m.min(r.timestamp_ms)));
            rollup.push_record(&r);
        }
        drop(ag_units);
    }

    if !need_pass2 {
        return (rollup.finish(), next_ag, next_non_ag);
    }

    let oc_alias_to_canon: HashMap<String, String> = if oc_id_to_idx.is_empty() {
        HashMap::new()
    } else {
        let mut map = HashMap::with_capacity(oc_id_to_idx.len());
        for (id, idx) in oc_id_to_idx {
            let mut r = idx;
            while oc_uf_parent[r as usize] != r {
                r = oc_uf_parent[r as usize];
            }
            map.insert(id, oc_uf_min_id[r as usize].clone());
        }
        map
    };
    drop(oc_uf_parent);
    drop(oc_uf_min_id);

    let codex_multi_sessions: HashSet<String> = codex_session_files
        .into_iter()
        .filter_map(|(sid, cnt)| (cnt > 1).then_some(sid))
        .collect();

    let mut codex_resp_by_session: HashMap<String, HashSet<String>> = HashMap::new();
    if !codex_parent_by_session.is_empty() {
        let ancestors: HashSet<String> = codex_parent_by_session.values().cloned().collect();
        stream(&mut |entry| {
            if entry.provider != UsageProviderKind::Codex {
                return;
            }
            if let Some(ref st) = entry.codex_state
                && ancestors.contains(st.session_id.as_str())
            {
                let set = codex_resp_by_session
                    .entry(st.session_id.clone())
                    .or_default();
                for rid in &st.seen_response_ids {
                    set.insert(rid.clone());
                }
            }
            for r in &entry.records {
                if ancestors.contains(r.session_id.as_ref())
                    && let Some(dk) = r.dedupe_key.as_deref()
                    && let Some(rid) = codex_response_id_from_dedupe(dk, r.session_id.as_ref())
                {
                    codex_resp_by_session
                        .entry(r.session_id.to_string())
                        .or_default()
                        .insert(rid.to_string());
                }
            }
        });
    }

    let stripes = if bloom.adds > bloom.slot_count() / 10 {
        (bloom.adds / (bloom.slot_count() / 10)).clamp(2, 64)
    } else {
        1
    };
    let mut cross_file_seen: HashMap<(UsageProviderKind, Arc<str>), UsageRecord> = HashMap::new();
    let mut codex_multi_records: Vec<UsageRecord> = Vec::new();
    let mut codex_dedup_by_key: HashMap<Arc<str>, (usize, u64)> = HashMap::new();
    let mut codex_sig_slots: HashMap<CodexExactSigOwned, Vec<usize>> = HashMap::new();
    let mut codex_slot_files: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut pending_unkeyed_codex: Vec<(usize, UsageRecord, CodexExactSigOwned)> = Vec::new();

    for stripe in 0..stripes {
        let mut file_idx = 0usize;
        stream(&mut |entry| {
            let cur_file_idx = file_idx;
            file_idx += 1;
            match entry.provider {
                UsageProviderKind::Antigravity => {}
                UsageProviderKind::Codex => {
                    if stripe != 0 {
                        return;
                    }
                    for rec in entry.records {
                        if since_ms > 0 && rec.timestamp_ms < since_ms {
                            continue;
                        }
                        if !codex_resp_by_session.is_empty()
                            && let Some(dk) = rec.dedupe_key.as_deref()
                            && let Some(rid) =
                                codex_response_id_from_dedupe(dk, rec.session_id.as_ref())
                        {
                            let mut cur = codex_parent_by_session
                                .get(rec.session_id.as_ref())
                                .map(String::as_str);
                            let mut in_ancestor = false;
                            for _ in 0..32 {
                                let Some(anc) = cur else {
                                    break;
                                };
                                if codex_resp_by_session
                                    .get(anc)
                                    .is_some_and(|set| set.contains(rid))
                                {
                                    in_ancestor = true;
                                    break;
                                }
                                cur = codex_parent_by_session.get(anc).map(String::as_str);
                            }
                            if in_ancestor {
                                continue;
                            }
                        }
                        let multi_file = !rec.session_id.is_empty()
                            && codex_multi_sessions.contains(rec.session_id.as_ref());
                        if multi_file {
                            let sig = CodexExactSigOwned::from_record(&rec);
                            if let Some(dk_arc) = rec.dedupe_key.as_ref().filter(|s| !s.is_empty())
                            {
                                let toks = rec.totals.total_tokens();
                                if let Some((idx, prev_toks)) = codex_dedup_by_key.get_mut(dk_arc) {
                                    let target_idx = *idx;
                                    if toks > *prev_toks {
                                        *prev_toks = toks;
                                        let prev_project =
                                            codex_multi_records[target_idx].project.clone();
                                        let mut next = rec;
                                        if next.project.is_none() {
                                            next.project = prev_project;
                                        }
                                        codex_multi_records[target_idx] = next;
                                    } else if codex_multi_records[target_idx].project.is_none()
                                        && rec.project.is_some()
                                    {
                                        codex_multi_records[target_idx].project = rec.project;
                                    }
                                    let files = codex_slot_files.entry(target_idx).or_default();
                                    if !files.contains(&cur_file_idx) {
                                        files.push(cur_file_idx);
                                    }
                                    let slots = codex_sig_slots.entry(sig).or_default();
                                    if !slots.contains(&target_idx) {
                                        slots.push(target_idx);
                                    }
                                    continue;
                                }
                                let idx = codex_multi_records.len();
                                codex_dedup_by_key.insert(Arc::clone(dk_arc), (idx, toks));
                                codex_slot_files.insert(idx, vec![cur_file_idx]);
                                codex_sig_slots.entry(sig).or_default().push(idx);
                                codex_multi_records.push(rec);
                            } else {
                                pending_unkeyed_codex.push((cur_file_idx, rec, sig));
                            }
                        } else {
                            rollup.push_record(&rec);
                        }
                    }
                }
                UsageProviderKind::OpenCode => {
                    for rec in entry.records {
                        if since_ms > 0 && rec.timestamp_ms < since_ms {
                            continue;
                        }
                        let Some(dk) = rec.dedupe_key.as_deref() else {
                            continue;
                        };
                        if !oc_suppressed_ids.is_empty()
                            && !dk.contains('\x1f')
                            && let Some(msg_id) = dk.strip_prefix("opencode:")
                            && oc_suppressed_ids.contains(msg_id)
                        {
                            continue;
                        }
                        let base = dk.split('\x1f').next().unwrap_or(dk);
                        let id = base.strip_prefix("opencode:").unwrap_or(base);
                        let canon = oc_alias_to_canon.get(id).map(String::as_str);
                        if canon.is_some() || bloom.is_multi(UsageProviderKind::OpenCode, id) {
                            let target = canon.unwrap_or(id);
                            if stripes > 1 {
                                let (h1, _) =
                                    TwoBitBloom::hashes(UsageProviderKind::OpenCode, target);
                                if (h1 as usize) % stripes != stripe {
                                    continue;
                                }
                            }
                            let key = (UsageProviderKind::OpenCode, Arc::<str>::from(target));
                            if let Some(held) = cross_file_seen.get_mut(&key) {
                                merge_usage_records(UsageProviderKind::OpenCode, held, rec);
                            } else {
                                cross_file_seen.insert(key, rec);
                            }
                        } else if stripe == 0 {
                            rollup.push_record(&rec);
                        }
                    }
                }
                _ => {
                    for rec in entry.records {
                        if since_ms > 0 && rec.timestamp_ms < since_ms {
                            continue;
                        }
                        let Some(ref dk_arc) = rec.dedupe_key else {
                            continue;
                        };
                        if bloom.is_multi(rec.provider, dk_arc) {
                            if stripes > 1 {
                                let (h1, _) = TwoBitBloom::hashes(rec.provider, dk_arc);
                                if (h1 as usize) % stripes != stripe {
                                    continue;
                                }
                            }
                            let key = (rec.provider, Arc::clone(dk_arc));
                            if let Some(held) = cross_file_seen.get_mut(&key) {
                                merge_usage_records(rec.provider, held, rec);
                            } else {
                                cross_file_seen.insert(key, rec);
                            }
                        } else if stripe == 0 {
                            rollup.push_record(&rec);
                        }
                    }
                }
            }
        });
        for rec in cross_file_seen.drain().map(|(_, v)| v) {
            rollup.push_record(&rec);
        }
    }

    for (f_idx, rec, sig) in pending_unkeyed_codex {
        let slots = codex_sig_slots.entry(sig).or_default();
        if let Some(&idx) = slots.iter().find(|&&slot_idx| {
            codex_slot_files
                .get(&slot_idx)
                .is_none_or(|files| !files.contains(&f_idx))
        }) {
            if codex_multi_records[idx].project.is_none() && rec.project.is_some() {
                codex_multi_records[idx].project = rec.project;
            }
            codex_slot_files.entry(idx).or_default().push(f_idx);
        } else {
            let idx = codex_multi_records.len();
            codex_slot_files.insert(idx, vec![f_idx]);
            slots.push(idx);
            codex_multi_records.push(rec);
        }
    }

    for rec in codex_multi_records {
        rollup.push_record(&rec);
    }

    (rollup.finish(), next_ag, next_non_ag)
}

fn assemble_records_from_cache(
    state: &mut PersistentScannerState,
    cache_path: &Path,
    since_ms: i64,
) -> (Vec<UsageRecord>, Option<i64>, Option<i64>) {
    assemble_records_from_stream(since_ms, &mut |visit| {
        stream_state_entries(state, cache_path, visit);
    })
}

fn assemble_records_from_stream(
    since_ms: i64,
    stream: &mut dyn FnMut(EntryCallback<'_>),
) -> (Vec<UsageRecord>, Option<i64>, Option<i64>) {
    let mut cap = 0usize;
    let mut next_ag: Option<i64> = None;
    let mut next_non_ag: Option<i64> = None;
    let mut codex_session_files: HashMap<String, usize> = HashMap::new();
    let mut codex_parent_by_session: HashMap<String, String> = HashMap::new();
    let mut oc_suppressed_ids: HashSet<String> = HashSet::new();

    stream(&mut |entry| {
        cap += entry.records.len();
        if entry.provider != UsageProviderKind::Antigravity {
            for r in &entry.records {
                next_non_ag = Some(next_non_ag.map_or(r.timestamp_ms, |m| m.min(r.timestamp_ms)));
            }
        }
        if entry.provider == UsageProviderKind::OpenCode && !entry.key.ends_with(".json") {
            for r in &entry.records {
                if since_ms > 0
                    && r.timestamp_ms < since_ms
                    && let Some(dk) = r.dedupe_key.as_deref()
                    && let Some((_, aliases)) = dk.split_once('\x1f')
                {
                    for alias in aliases.split('\x1f') {
                        if !alias.is_empty() {
                            oc_suppressed_ids.insert(alias.to_string());
                        }
                    }
                }
            }
        }
        if entry.provider == UsageProviderKind::Codex {
            if let Some(ref st) = entry.codex_state
                && let Some(ref parent) = st.parent_session_id
                && !st.session_id.is_empty()
                && parent != &st.session_id
            {
                codex_parent_by_session
                    .entry(st.session_id.clone())
                    .or_insert_with(|| parent.clone());
            }
            let mut seen_in_file: HashSet<Arc<str>> = HashSet::new();
            for r in &entry.records {
                if (since_ms <= 0 || r.timestamp_ms >= since_ms)
                    && !r.session_id.is_empty()
                    && seen_in_file.insert(Arc::clone(&r.session_id))
                {
                    *codex_session_files
                        .entry(r.session_id.to_string())
                        .or_insert(0) += 1;
                }
            }
        }
    });

    let mut codex_resp_by_session: HashMap<String, HashSet<String>> = HashMap::new();
    if !codex_parent_by_session.is_empty() {
        let ancestors: HashSet<String> = codex_parent_by_session.values().cloned().collect();
        stream(&mut |entry| {
            if entry.provider != UsageProviderKind::Codex {
                return;
            }
            if let Some(ref st) = entry.codex_state
                && ancestors.contains(st.session_id.as_str())
            {
                let set = codex_resp_by_session
                    .entry(st.session_id.clone())
                    .or_default();
                for rid in &st.seen_response_ids {
                    set.insert(rid.clone());
                }
            }
            for r in &entry.records {
                if ancestors.contains(r.session_id.as_ref())
                    && let Some(dk) = r.dedupe_key.as_deref()
                    && let Some(rid) = codex_response_id_from_dedupe(dk, r.session_id.as_ref())
                {
                    codex_resp_by_session
                        .entry(r.session_id.to_string())
                        .or_default()
                        .insert(rid.to_string());
                }
            }
        });
    }

    let mut all_records: Vec<UsageRecord> = Vec::with_capacity(cap);
    let mut codex_dedup_by_key: HashMap<Arc<str>, (usize, u64)> = HashMap::new();
    let mut codex_sig_slots: HashMap<CodexExactSigOwned, Vec<usize>> = HashMap::new();
    let mut codex_slot_files: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut pending_unkeyed_codex: Vec<(usize, UsageRecord, CodexExactSigOwned)> = Vec::new();
    let mut ag_units: Vec<AntigravityDbCacheUnit> = Vec::new();
    let mut file_idx = 0usize;

    stream(&mut |entry| {
        let cur_file_idx = file_idx;
        file_idx += 1;
        match entry.provider {
            UsageProviderKind::Codex => {
                for rec in entry.records {
                    if since_ms > 0 && rec.timestamp_ms < since_ms {
                        continue;
                    }
                    if !codex_resp_by_session.is_empty()
                        && let Some(dk) = rec.dedupe_key.as_deref()
                        && let Some(rid) =
                            codex_response_id_from_dedupe(dk, rec.session_id.as_ref())
                    {
                        let mut cur = codex_parent_by_session
                            .get(rec.session_id.as_ref())
                            .map(String::as_str);
                        let mut in_ancestor = false;
                        for _ in 0..32 {
                            let Some(anc) = cur else {
                                break;
                            };
                            if codex_resp_by_session
                                .get(anc)
                                .is_some_and(|set| set.contains(rid))
                            {
                                in_ancestor = true;
                                break;
                            }
                            cur = codex_parent_by_session.get(anc).map(String::as_str);
                        }
                        if in_ancestor {
                            continue;
                        }
                    }
                    let multi_file = !rec.session_id.is_empty()
                        && codex_session_files
                            .get(rec.session_id.as_ref())
                            .copied()
                            .unwrap_or(0)
                            > 1;
                    if multi_file {
                        let sig = CodexExactSigOwned::from_record(&rec);
                        if let Some(dk_arc) = rec.dedupe_key.as_ref().filter(|s| !s.is_empty()) {
                            let toks = rec.totals.total_tokens();
                            if let Some((idx, prev_toks)) = codex_dedup_by_key.get_mut(dk_arc) {
                                let target_idx = *idx;
                                if toks > *prev_toks {
                                    *prev_toks = toks;
                                    let prev_project = all_records[target_idx].project.clone();
                                    let mut next = rec;
                                    if next.project.is_none() {
                                        next.project = prev_project;
                                    }
                                    all_records[target_idx] = next;
                                } else if all_records[target_idx].project.is_none()
                                    && rec.project.is_some()
                                {
                                    all_records[target_idx].project = rec.project;
                                }
                                let files = codex_slot_files.entry(target_idx).or_default();
                                if !files.contains(&cur_file_idx) {
                                    files.push(cur_file_idx);
                                }
                                let slots = codex_sig_slots.entry(sig).or_default();
                                if !slots.contains(&target_idx) {
                                    slots.push(target_idx);
                                }
                                continue;
                            }
                            let idx = all_records.len();
                            codex_dedup_by_key.insert(Arc::clone(dk_arc), (idx, toks));
                            codex_slot_files.insert(idx, vec![cur_file_idx]);
                            codex_sig_slots.entry(sig).or_default().push(idx);
                            all_records.push(rec);
                        } else {
                            pending_unkeyed_codex.push((cur_file_idx, rec, sig));
                        }
                    } else {
                        all_records.push(rec);
                    }
                }
            }
            UsageProviderKind::Antigravity => {
                if let Some(unit) = entry.ag_unit {
                    ag_units.push(unit);
                }
            }
            UsageProviderKind::OpenCode => {
                for rec in entry.records {
                    if since_ms > 0 && rec.timestamp_ms < since_ms {
                        continue;
                    }
                    if !oc_suppressed_ids.is_empty()
                        && let Some(dk) = rec.dedupe_key.as_deref()
                        && !dk.contains('\x1f')
                        && let Some(msg_id) = dk.strip_prefix("opencode:")
                        && oc_suppressed_ids.contains(msg_id)
                    {
                        continue;
                    }
                    all_records.push(rec);
                }
            }
            _ => {
                for rec in entry.records {
                    if since_ms <= 0 || rec.timestamp_ms >= since_ms {
                        all_records.push(rec);
                    }
                }
            }
        }
    });

    for (f_idx, rec, sig) in pending_unkeyed_codex {
        let slots = codex_sig_slots.entry(sig).or_default();
        if let Some(&idx) = slots.iter().find(|&&slot_idx| {
            codex_slot_files
                .get(&slot_idx)
                .is_none_or(|files| !files.contains(&f_idx))
        }) {
            if all_records[idx].project.is_none() && rec.project.is_some() {
                all_records[idx].project = rec.project;
            }
            codex_slot_files.entry(idx).or_default().push(f_idx);
        } else {
            let idx = all_records.len();
            codex_slot_files.insert(idx, vec![f_idx]);
            slots.push(idx);
            all_records.push(rec);
        }
    }

    if !ag_units.is_empty() {
        let ag_refs: Vec<&AntigravityDbCacheUnit> = ag_units.iter().collect();
        for r in finalize_antigravity_units(&ag_refs, since_ms) {
            next_ag = Some(next_ag.map_or(r.timestamp_ms, |m| m.min(r.timestamp_ms)));
            all_records.push(r);
        }
    }

    (all_records, next_ag, next_non_ag)
}

#[cfg(test)]
fn assemble_all_records(
    entries: &HashMap<String, CachedFileEntry>,
    since_ms: i64,
) -> Vec<UsageRecord> {
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort_unstable();
    let (records, _, _) = assemble_records_from_stream(since_ms, &mut |visit| {
        for k in &keys {
            visit(entries[*k].clone());
        }
    });
    records
}

#[cfg(test)]
fn build_rollup_from_entries(
    entries: &HashMap<String, CachedFileEntry>,
    since_ms: i64,
    now_ms: i64,
) -> UsageRollup {
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort_unstable();
    let est_keys: usize = entries.values().map(|e| e.records.len()).sum();
    let (rollup, _, _) = build_rollup_from_stream(since_ms, now_ms, est_keys, &mut |visit| {
        for k in &keys {
            visit(entries[*k].clone());
        }
    });
    rollup
}

fn build_statuses(tracks: &HashMap<UsageProviderKind, ProviderTrack>) -> Vec<ProviderSourceStatus> {
    UsageProviderKind::LOCAL_SCANNED
        .iter()
        .copied()
        .map(|provider| {
            let track = tracks.get(&provider);
            let any_dir = track.is_some_and(|t| t.any_dir_found);
            let had_error = track.is_some_and(|t| t.had_error);
            let files_scanned = track.map_or(0, |t| t.files_scanned);
            let malformed_records = track.map_or(0, |t| t.malformed_records);

            let state = if !any_dir && !had_error {
                ProviderSourceState::Missing
            } else if had_error {
                ProviderSourceState::Partial
            } else {
                ProviderSourceState::Ok
            };

            let message = had_error.then(|| match provider {
                UsageProviderKind::Antigravity => {
                    "Some Antigravity databases could not be read.".to_string()
                }
                UsageProviderKind::OpenCode => {
                    "Some OpenCode history could not be read.".to_string()
                }
                _ => format!(
                    "Some {} transcript files could not be read.",
                    provider.label()
                ),
            });

            ProviderSourceStatus {
                provider,
                state,
                files_scanned,
                malformed_records,
                message,
            }
        })
        .collect()
}

#[cfg(test)]
fn canonical_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::types::{UsageSpeed, UsageTokenTotals};
    use std::sync::atomic::AtomicBool;

    fn local_noon_ms() -> i64 {
        chrono::Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .earliest()
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn compute_worker_coalesces_updates_and_publishes_mailbox_atomically() {
        let now_ms = local_noon_ms();
        let initial_query = ViewQuery {
            query_gen: 1,
            window_preset: WindowPreset::Days7,
            custom_since_day: None,
            custom_until_day: None,
            hidden_providers: BTreeSet::new(),
            selected_projects: BTreeSet::new(),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
        };
        let mailbox = Arc::new(Mutex::new(UiMailbox::default()));
        let woken = Arc::new(AtomicBool::new(false));
        let woken_flag = woken.clone();
        let worker = spawn_compute_worker_with(initial_query.clone(), mailbox.clone(), move || {
            woken_flag.store(true, Ordering::Release);
        });

        let mk_rec = |tok: u64, sid: &str| UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 5_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: sid.into(),
            project: Some("/Users/demo/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(3.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };

        let mk_rollup = |recs: &[UsageRecord]| {
            let mut b = RollupBuilder::new(now_ms);
            for r in recs {
                b.push_record(r);
            }
            Arc::new(b.finish())
        };
        let tx = worker.sender();
        let _ = tx.send(WorkerMsg::RollupSnapshot(mk_rollup(&[mk_rec(1_000, "s1")])));
        let _ = tx.send(WorkerMsg::Query(ViewQuery {
            query_gen: 7,
            window_preset: WindowPreset::Days30,
            ..initial_query
        }));
        let _ = tx.send(WorkerMsg::ScanCompleted {
            scan_id: 42,
            rollup: mk_rollup(&[mk_rec(2_000, "s1"), mk_rec(3_000, "s2")]),
            statuses: vec![ProviderSourceStatus {
                provider: UsageProviderKind::Claude,
                state: ProviderSourceState::Ok,
                files_scanned: 2,
                malformed_records: 0,
                message: None,
            }],
            scanned_at_ms: now_ms,
            clock_now_ms: now_ms,
            silent: false,
        });

        // Wait up to 2s for worker to settle & publish ScanCompleted
        let deadline = Instant::now() + Duration::from_secs(2);
        let (snap, done) = loop {
            if let Ok(mut mb) = mailbox.lock()
                && mb.completed.is_some()
                && mb.snapshot.is_some()
            {
                break (mb.snapshot.take().unwrap(), mb.completed.take().unwrap());
            }
            assert!(Instant::now() < deadline, "compute worker timed out");
            std::thread::sleep(Duration::from_millis(10));
        };

        assert!(woken.load(Ordering::Acquire));
        assert_eq!(done.scan_id, 42);
        assert_eq!(snap.query_gen, 7);
        assert_eq!(snap.view.merged.sessions, 2);
        assert_eq!(snap.view.merged.total_tokens, 5_200);
        assert_eq!(snap.view.today_sessions, 2);
        assert_eq!(snap.view.today_tokens, 5_200);
        assert!((snap.view.today_cost_usd - 6.0).abs() < 1e-6);
        assert!(
            snap.providers_with_data
                .contains(&UsageProviderKind::Claude)
        );
        assert_eq!(snap.view.window.preset, WindowPreset::Days30);

        // Sending RefreshClock for tomorrow rolls Today totals over to zero without rescanning
        let tomorrow_ms = now_ms + DAY_MS;
        let _ = tx.send(WorkerMsg::RefreshClock {
            now_ms: tomorrow_ms,
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let rolled_snap = loop {
            if let Ok(mut mb) = mailbox.lock()
                && let Some(next) = mb.snapshot.take()
            {
                break next;
            }
            assert!(Instant::now() < deadline, "clock refresh timed out");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(rolled_snap.view.today_tokens, 0);
        assert_eq!(rolled_snap.view.today_sessions, 0);
        assert_eq!(rolled_snap.view.merged.total_tokens, 5_200);
    }

    #[test]
    fn today_totals_stay_accurate_across_past_custom_ranges_and_hidden_providers() {
        let now_ms = local_noon_ms();
        let today_rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 1_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: "today-1".into(),
            project: Some("/Users/demo/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_500,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 500,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(2.5),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let hidden_today_rec = UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: now_ms - 2_000,
            model: "gpt-5".into(),
            rate_model: None,
            session_id: "today-2".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 9_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 1_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(9.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let old_rec = UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 15 * DAY_MS,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: "old-1".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: 4_000,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 1_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(7.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };

        let records = vec![today_rec, hidden_today_rec, old_rec];
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();
        let providers_with_data =
            BTreeSet::from([UsageProviderKind::Claude, UsageProviderKind::Codex]);

        // View a past custom range that does NOT include today, with Codex hidden
        let past_day = local_today(now_ms - 15 * DAY_MS)
            .format("%Y-%m-%d")
            .to_string();
        let query = ViewQuery {
            query_gen: 3,
            window_preset: WindowPreset::Custom,
            custom_since_day: Some(past_day.clone()),
            custom_until_day: Some(past_day),
            hidden_providers: BTreeSet::from([UsageProviderKind::Codex]),
            selected_projects: BTreeSet::new(),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
        };

        let snap = compute_snapshot(
            &records,
            &rates,
            &query,
            now_ms,
            Some(now_ms - 15 * DAY_MS),
            &providers_with_data,
            &mut resolver,
        );

        assert_eq!(snap.query_gen, 3);
        // Active window reflects only the past day
        assert_eq!(snap.view.merged.total_tokens, 5_000);
        assert!((snap.view.merged.cost_usd - 7.0).abs() < 1e-6);

        // Today totals still reflect today's Claude record, excluding hidden Codex and old records
        assert_eq!(snap.view.today_tokens, 2_000);
        assert_eq!(snap.view.today_sessions, 1);
        assert!((snap.view.today_cost_usd - 2.5).abs() < 1e-6);
    }

    #[test]
    fn compute_snapshot_filters_multiple_selected_projects() {
        use crate::usage::project::native_path;
        let now_ms = local_noon_ms();
        let mk = |project: Option<&str>, tok: u64, sid: &str| UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 1_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: sid.into(),
            project: project.map(Into::into),
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(1.0),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        let records = vec![
            mk(Some("/Users/demo/dev/wave"), 1_000, "s1"),
            mk(Some("/Users/demo/dev/wave-rewrite"), 2_000, "s2"),
            mk(Some("/Users/demo/dev/other"), 4_000, "s3"),
        ];
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();
        let providers_with_data = BTreeSet::from([UsageProviderKind::Claude]);
        let query = ViewQuery {
            query_gen: 9,
            window_preset: WindowPreset::Days7,
            custom_since_day: None,
            custom_until_day: None,
            hidden_providers: BTreeSet::new(),
            selected_projects: BTreeSet::from([
                native_path("/Users/demo/dev/wave"),
                native_path("/Users/demo/dev/wave-rewrite"),
            ]),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
        };
        let snap = compute_snapshot(
            &records,
            &rates,
            &query,
            now_ms,
            Some(now_ms - 1_000),
            &providers_with_data,
            &mut resolver,
        );
        assert_eq!(snap.query_gen, 9);
        assert_eq!(snap.view.all_projects.len(), 3);
        assert_eq!(snap.view.merged.total_tokens, 3_000);
        assert_eq!(snap.view.merged.sessions, 2);
        assert_eq!(snap.view.merged.projects.len(), 2);
        let merged_keys: Vec<&str> = snap
            .view
            .merged
            .projects
            .iter()
            .map(|p| p.project_key.as_str())
            .collect();
        assert!(merged_keys.contains(&native_path("/Users/demo/dev/wave").as_str()));
        assert!(merged_keys.contains(&native_path("/Users/demo/dev/wave-rewrite").as_str()));
        assert!(!merged_keys.contains(&native_path("/Users/demo/dev/other").as_str()));
        let token_share_sum: f64 = snap
            .view
            .merged
            .projects
            .iter()
            .map(|p| p.token_share)
            .sum();
        let cost_share_sum: f64 = snap.view.merged.projects.iter().map(|p| p.cost_share).sum();
        assert!((token_share_sum - 1.0).abs() < 1e-6);
        assert!((cost_share_sum - 1.0).abs() < 1e-6);
        for proj in &snap.view.merged.projects {
            let expected_tok = if proj.project_key == native_path("/Users/demo/dev/wave-rewrite") {
                2.0 / 3.0
            } else {
                1.0 / 3.0
            };
            assert!((proj.token_share - expected_tok).abs() < 1e-6);
            assert!((proj.cost_share - 0.5).abs() < 1e-6);
        }
        // Today totals also track active project & provider filters
        assert_eq!(snap.view.today_tokens, 3_000);
        assert_eq!(snap.view.today_sessions, 2);
    }

    #[test]
    fn compute_snapshot_applies_hidden_providers_with_selected_projects() {
        use crate::usage::project::native_path;
        let now_ms = local_noon_ms();
        let mk = |provider: UsageProviderKind, project: &str, tok: u64, cost: f64, sid: &str| {
            UsageRecord {
                provider,
                timestamp_ms: now_ms - 1_000,
                model: "claude-opus-5-5".into(),
                rate_model: None,
                session_id: sid.into(),
                project: Some(project.into()),
                totals: UsageTokenTotals {
                    uncached_input_tokens: tok,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: Some(cost),
                speed: UsageSpeed::Standard,
                dedupe_key: None,
            }
        };
        let records = vec![
            mk(
                UsageProviderKind::Claude,
                "/Users/demo/dev/wave",
                1_000,
                1.0,
                "s1",
            ),
            mk(
                UsageProviderKind::Codex,
                "/Users/demo/dev/wave",
                3_000,
                3.0,
                "s2",
            ),
            mk(
                UsageProviderKind::Codex,
                "/Users/demo/dev/codex-only",
                5_000,
                5.0,
                "s3",
            ),
            mk(
                UsageProviderKind::Claude,
                "/Users/demo/dev/other",
                2_000,
                2.0,
                "s4",
            ),
        ];
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();
        let providers_with_data =
            BTreeSet::from([UsageProviderKind::Claude, UsageProviderKind::Codex]);
        let query = ViewQuery {
            query_gen: 10,
            window_preset: WindowPreset::Days7,
            custom_since_day: None,
            custom_until_day: None,
            hidden_providers: BTreeSet::from([UsageProviderKind::Codex]),
            selected_projects: BTreeSet::from([
                native_path("/Users/demo/dev/wave"),
                native_path("/Users/demo/dev/codex-only"),
            ]),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
        };
        let snap = compute_snapshot(
            &records,
            &rates,
            &query,
            now_ms,
            Some(now_ms - 1_000),
            &providers_with_data,
            &mut resolver,
        );
        // `all_projects` excludes hidden Codex provider too
        assert_eq!(snap.view.all_projects.len(), 2);
        // `merged.projects` intersects active providers + selected_projects -> only `/Users/demo/dev/wave`
        assert_eq!(snap.view.merged.projects.len(), 1);
        assert_eq!(
            snap.view.merged.projects[0].project_key,
            native_path("/Users/demo/dev/wave")
        );
        assert_eq!(snap.view.merged.projects[0].total_tokens, 1_000);
        assert!((snap.view.merged.projects[0].cost_usd - 1.0).abs() < 1e-6);
        assert!((snap.view.merged.projects[0].token_share - 1.0).abs() < 1e-6);
        assert!((snap.view.merged.projects[0].cost_share - 1.0).abs() < 1e-6);
    }

    #[test]
    fn assemble_all_records_dedupes_codex_session_across_sessions_and_archived_sessions() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mk_codex_rec = |sid: &str, tok: u64, ts_offset: i64, dk: Option<&str>| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: now_ms - ts_offset,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: sid.into(),
            project: Some("/Users/demo/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: dk.map(Into::into),
        };
        let mk_entry = |key: &str, records: Vec<UsageRecord>| CachedFileEntry {
            key: key.to_string(),
            provider: UsageProviderKind::Codex,
            file_size: 100,
            mtime_ms: now_ms,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records,
            updated_at_ms: now_ms,
        };

        let mut entries = HashMap::new();
        let active_path_1 = "/Users/demo/.codex/sessions/2026/11/20/rollout-s1.jsonl";
        let archived_path_1 = "/Users/demo/.codex/archived_sessions/rollout-s1.jsonl.zst";
        entries.insert(
            active_path_1.to_string(),
            mk_entry(
                active_path_1,
                vec![mk_codex_rec("sess-1", 1_000, 5_000, None)],
            ),
        );
        entries.insert(
            archived_path_1.to_string(),
            mk_entry(
                archived_path_1,
                vec![
                    mk_codex_rec("sess-1", 1_000, 5_000, None),
                    mk_codex_rec("sess-1", 2_000, 2_000, None),
                ],
            ),
        );

        let active_path_2 = "/Users/demo/.codex/sessions/2026/11/20/rollout-s2.jsonl";
        let archived_path_2 = "/Users/demo/.codex/archived_sessions/rollout-s2.jsonl";
        entries.insert(
            active_path_2.to_string(),
            mk_entry(
                active_path_2,
                vec![mk_codex_rec("sess-2", 500, 3_000, Some("codex:sess-2:r1"))],
            ),
        );
        entries.insert(
            archived_path_2.to_string(),
            mk_entry(
                archived_path_2,
                vec![mk_codex_rec(
                    "sess-2",
                    1_500,
                    3_000,
                    Some("codex:sess-2:r1"),
                )],
            ),
        );

        let archived_path_3 = "/Users/demo/.codex/archived_sessions/rollout-s3.jsonl.zst";
        entries.insert(
            archived_path_3.to_string(),
            mk_entry(
                archived_path_3,
                vec![mk_codex_rec("sess-3", 4_000, 1_000, None)],
            ),
        );

        let assembled = assemble_all_records(&entries, 0);
        // Should have 2 records for sess-1 + 1 for sess-2 + 1 for sess-3 = 4 total (no double-counting)
        assert_eq!(assembled.len(), 4);

        let total_tokens_for = |sid: &str| -> u64 {
            assembled
                .iter()
                .filter(|r| r.session_id.as_ref() == sid)
                .map(|r| r.totals.total_tokens())
                .sum()
        };
        assert_eq!(total_tokens_for("sess-1"), 3_200);
        assert_eq!(total_tokens_for("sess-2"), 1_600);
        assert_eq!(total_tokens_for("sess-3"), 4_100);
    }

    #[test]
    fn assemble_all_records_orders_files_deterministically_for_shared_claude_dedupe_keys() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mk = |sid: &str, dk: &str, tok: u64| UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: now_ms - 1_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: sid.into(),
            project: Some("/Users/demo/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 100,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some(dk.into()),
        };
        let mk_entry = |key: &str, records: Vec<UsageRecord>| CachedFileEntry {
            key: key.to_string(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: now_ms,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records,
            updated_at_ms: now_ms,
        };

        let mut entries = HashMap::new();
        // Insert in reverse alphabetical order; deterministic sort must emit 1ecf before 69ab
        entries.insert(
            "/Users/demo/.claude/projects/p/69ab.jsonl".to_string(),
            mk_entry(
                "/Users/demo/.claude/projects/p/69ab.jsonl",
                vec![
                    mk("69ab", "msg1:req1", 1_000),
                    mk("69ab", "msg2:req2", 2_000),
                ],
            ),
        );
        entries.insert(
            "/Users/demo/.claude/projects/p/1ecf.jsonl".to_string(),
            mk_entry(
                "/Users/demo/.claude/projects/p/1ecf.jsonl",
                vec![mk("1ecf", "msg1:req1", 1_000)],
            ),
        );

        let assembled = assemble_all_records(&entries, 0);
        assert_eq!(assembled[0].session_id.as_ref(), "1ecf");
        assert_eq!(assembled[1].session_id.as_ref(), "69ab");

        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();
        let providers_with_data = BTreeSet::from([UsageProviderKind::Claude]);
        let query = ViewQuery {
            query_gen: 1,
            window_preset: WindowPreset::Past24h,
            custom_since_day: None,
            custom_until_day: None,
            hidden_providers: BTreeSet::new(),
            selected_projects: BTreeSet::new(),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
        };
        let snap = compute_snapshot(
            &assembled,
            &rates,
            &query,
            now_ms,
            Some(now_ms - 1_000),
            &providers_with_data,
            &mut resolver,
        );
        assert_eq!(snap.view.merged.sessions, 2);
        assert_eq!(snap.view.merged.total_tokens, 3_200);
    }

    #[test]
    fn compute_worker_preserves_non_silent_scan_id_when_coalesced_with_silent_completion() {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let initial_query = ViewQuery {
            query_gen: 1,
            window_preset: WindowPreset::Days7,
            custom_since_day: None,
            custom_until_day: None,
            hidden_providers: BTreeSet::new(),
            selected_projects: BTreeSet::new(),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
        };
        let mailbox = Arc::new(Mutex::new(UiMailbox::default()));
        let worker = spawn_compute_worker_with(initial_query, mailbox.clone(), || {});
        let tx = worker.sender();

        let _ = tx.send(WorkerMsg::ScanCompleted {
            scan_id: 9,
            rollup: Arc::new(UsageRollup::default()),
            statuses: Vec::new(),
            scanned_at_ms: now_ms,
            clock_now_ms: now_ms,
            silent: false,
        });
        let _ = tx.send(WorkerMsg::ScanCompleted {
            scan_id: 0,
            rollup: Arc::new(UsageRollup::default()),
            statuses: Vec::new(),
            scanned_at_ms: now_ms + 50,
            clock_now_ms: now_ms + 50,
            silent: true,
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let done = loop {
            if let Ok(mut mb) = mailbox.lock()
                && mb
                    .completed
                    .as_ref()
                    .is_some_and(|c| c.scanned_at_ms >= now_ms + 50)
            {
                break mb.completed.take().unwrap();
            }
            assert!(Instant::now() < deadline, "worker timed out");
            std::thread::sleep(Duration::from_millis(5));
        };

        assert_eq!(done.scan_id, 9);
        assert!(!done.silent);
    }

    #[test]
    fn isolated_scan_handles_cold_warm_missing_codex_state_and_widened_retention() {
        let root =
            std::env::temp_dir().join(format!("ai_usage_scanner_e2e_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let claude_dir = root.join("claude").join("proj-a");
        let codex_dir = root.join("codex");
        let oc_dir = root.join("opencode");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&oc_dir).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let old_ms = now_ms - 40 * DAY_MS;
        let recent_ms = now_ms - DAY_MS;

        let claude_path = claude_dir.join("sess.jsonl");
        fs::write(
            &claude_path,
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":{recent_ms},\"sessionId\":\"c1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":100}}}}}}\n{{\"partial"
            ),
        )
        .unwrap();

        let codex_path = codex_dir.join("rollout.jsonl");
        fs::write(
            &codex_path,
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":{ts},\"payload\":{{\"id\":\"cx1\",\"cwd\":\"/tmp/repo\"}}}}\n",
                    "{{\"type\":\"turn_context\",\"timestamp\":{ts},\"payload\":{{\"model\":\"gpt-5.3-codex\"}}}}\n",
                    "{{\"type\":\"token_usage_record\",\"timestamp\":{ts},\"payload\":{{\"response_id\":\"r1\",\"usage\":{{\"input_tokens\":400,\"cached_input_tokens\":100,\"output_tokens\":50,\"total_tokens\":450}}}}}}\n"
                ),
                ts = recent_ms
            ),
        )
        .unwrap();

        let oc_db = oc_dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&oc_db).unwrap();
            conn.execute(
                "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
                [],
            )
            .unwrap();
            let old_json = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{old_ms}}},\"tokens\":{{\"input\":1000,\"output\":200}}}}"
            );
            let new_json = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{recent_ms}}},\"tokens\":{{\"input\":300,\"output\":50}}}}"
            );
            conn.execute(
                "INSERT INTO message VALUES ('old-1', 'oc-s1', ?1, ?2)",
                rusqlite::params![old_ms, old_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('new-1', 'oc-s1', ?1, ?2)",
                rusqlite::params![recent_ms, new_json],
            )
            .unwrap();
        }

        let cache_path = root.join("usage-cache.db");
        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            codex: vec![codex_dir],
            opencode: vec![oc_dir],
            ..Default::default()
        };

        let mut st = PersistentScannerState::new();
        let cold = st.scan_isolated(&cache_path, &dirs, Some(10), now_ms);
        assert_eq!(cold.error_files, 0);
        assert_eq!(cold.records.len(), 3);

        let warm = st.scan_isolated(&cache_path, &dirs, Some(10), now_ms);
        assert_eq!(warm.work_items_executed, 0);
        assert_eq!(warm.cached_hits, 3);

        let mut reopened = PersistentScannerState::new();
        let widened = reopened.scan_isolated(&cache_path, &dirs, None, now_ms);
        assert_eq!(widened.records.len(), 4);

        let codex_key = canonical_key(&codex_path);
        let mut codex_entry = reopened.load_prior_entry(&codex_key).unwrap();
        codex_entry.codex_state = None;
        assert!(reopened.persist_batch(&cache_path, &mut vec![codex_entry]));
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&codex_path)
            .unwrap();
        use std::io::Write;
        writeln!(
            f,
            "{{\"type\":\"token_usage_record\",\"timestamp\":{ts},\"payload\":{{\"response_id\":\"r2\",\"usage\":{{\"input_tokens\":200,\"cached_input_tokens\":0,\"output_tokens\":25,\"total_tokens\":225}}}}}}",
            ts = recent_ms + 1000
        )
        .unwrap();
        drop(f);

        let after_append = reopened.scan_isolated(&cache_path, &dirs, None, now_ms);
        let codex_recs: Vec<_> = after_append
            .records
            .iter()
            .filter(|r| r.provider == UsageProviderKind::Codex)
            .collect();
        assert_eq!(codex_recs.len(), 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retention_prune_warm_scan_has_zero_thrash_and_busy_cache_recovers() {
        let root = std::env::temp_dir().join(format!(
            "ai_usage_retention_busy_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let claude_dir = root.join("claude").join("proj-a");
        let oc_dir = root.join("opencode");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&oc_dir).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let old_ms = now_ms - 25 * DAY_MS;
        let edge_ms = now_ms - 10 * DAY_MS + 3_600_000;
        let recent_ms = now_ms - DAY_MS;

        let claude_path = claude_dir.join("mixed.jsonl");
        fs::write(
            &claude_path,
            format!(
                concat!(
                    "{{\"type\":\"assistant\",\"timestamp\":{old},\"sessionId\":\"c1\",\"message\":{{\"id\":\"m0\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":900,\"output_tokens\":100}}}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":{edge},\"sessionId\":\"c1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":400,\"output_tokens\":50}}}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":{recent},\"sessionId\":\"c1\",\"message\":{{\"id\":\"m2\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":100}}}}}}\n"
                ),
                old = old_ms,
                edge = edge_ms,
                recent = recent_ms
            ),
        )
        .unwrap();

        let oc_db = oc_dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&oc_db).unwrap();
            conn.execute(
                "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
                [],
            )
            .unwrap();
            let old_json = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{old_ms}}},\"tokens\":{{\"input\":1000,\"output\":200}}}}"
            );
            let recent_json = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{recent_ms}}},\"tokens\":{{\"input\":300,\"output\":50}}}}"
            );
            conn.execute(
                "INSERT INTO message VALUES ('old-1', 'oc1', ?1, ?2)",
                rusqlite::params![old_ms, old_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('new-1', 'oc1', ?1, ?2)",
                rusqlite::params![recent_ms, recent_json],
            )
            .unwrap();
        }

        let cache_path = root.join("usage-cache.db");
        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            opencode: vec![oc_dir],
            ..Default::default()
        };

        let mut st = PersistentScannerState::new();
        let cold = st.scan_isolated(&cache_path, &dirs, Some(10), now_ms);
        assert_eq!(cold.records.len(), 3);

        let mut reopened = PersistentScannerState::new();
        let warm_same_day = reopened.scan_isolated(&cache_path, &dirs, Some(10), now_ms + 60_000);
        assert_eq!(warm_same_day.work_items_executed, 0);
        assert_eq!(warm_same_day.cached_hits, 2);

        let next_day = reopened.scan_isolated(&cache_path, &dirs, Some(10), now_ms + DAY_MS);
        assert_eq!(next_day.work_items_executed, 0);
        assert_eq!(next_day.records.len(), 2);

        let busy_cache = root.join("busy-cache.db");
        {
            let _ = UsageSqlCache::open_at(&busy_cache).unwrap();
            let locker = rusqlite::Connection::open(&busy_cache).unwrap();
            locker
                .execute_batch(
                    "PRAGMA locking_mode = EXCLUSIVE;
                     BEGIN EXCLUSIVE;
                     DELETE FROM cached_files WHERE key = '__none__';",
                )
                .unwrap();

            let mut busy_state = PersistentScannerState::new();
            let first = busy_state.scan_isolated(&busy_cache, &dirs, None, now_ms);
            assert_eq!(first.records.len(), 5);
            assert!(!busy_state.memory_only_entries.is_empty());

            locker
                .execute_batch("ROLLBACK; PRAGMA locking_mode = NORMAL;")
                .unwrap();
            drop(locker);

            let recovered = busy_state.scan_isolated(&busy_cache, &dirs, None, now_ms + 1_000);
            assert_eq!(recovered.work_items_executed, 0);
            assert!(busy_state.memory_only_entries.is_empty());

            let verified = UsageSqlCache::open_at(&busy_cache)
                .unwrap()
                .load_all_entries()
                .unwrap();
            assert_eq!(verified.len(), 2);
        }

        let mut entries = HashMap::new();
        let old_archive = "/Users/demo/.codex/archived_sessions/rollout-s9.jsonl";
        let active_recent = "/Users/demo/.codex/sessions/2026/11/20/rollout-s9.jsonl";
        let mk_cx = |ts: i64, tok: u64| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: ts,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: "sess-9".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        };
        entries.insert(
            old_archive.to_string(),
            CachedFileEntry {
                key: old_archive.to_string(),
                provider: UsageProviderKind::Codex,
                file_size: 100,
                mtime_ms: old_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![mk_cx(old_ms, 500), mk_cx(recent_ms - 5_000, 600)],
                updated_at_ms: old_ms,
            },
        );
        entries.insert(
            active_recent.to_string(),
            CachedFileEntry {
                key: active_recent.to_string(),
                provider: UsageProviderKind::Codex,
                file_size: 100,
                mtime_ms: recent_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![mk_cx(recent_ms - 5_000, 600), mk_cx(recent_ms, 700)],
                updated_at_ms: recent_ms,
            },
        );
        let assembled = assemble_all_records(&entries, now_ms - 10 * DAY_MS);
        assert_eq!(assembled.len(), 2);
        let sum_in: u64 = assembled
            .iter()
            .map(|r| r.totals.uncached_input_tokens)
            .sum();
        assert_eq!(sum_in, 1_300);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn post_open_btree_corruption_resets_cache_and_resumed_codex_keeps_distinct_turns() {
        let root = std::env::temp_dir().join(format!(
            "ai_usage_btree_corrupt_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let claude_dir = root.join("claude").join("proj-a");
        fs::create_dir_all(&claude_dir).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let recent_ms = now_ms - DAY_MS;
        let claude_path = claude_dir.join("live.jsonl");
        fs::write(
            &claude_path,
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":{recent_ms},\"sessionId\":\"c1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":100}}}}}}\n"
            ),
        )
        .unwrap();

        let cache_path = root.join("usage-cache.db");
        {
            let mut cache = UsageSqlCache::open_at(&cache_path).unwrap();
            let mut batch = Vec::new();
            for i in 0..40 {
                let mut records = Vec::new();
                for j in 0..8 {
                    records.push(UsageRecord {
                        provider: UsageProviderKind::Claude,
                        timestamp_ms: recent_ms + (i * 100 + j) as i64,
                        model: format!("claude-opus-5-5-pad-{i:02}-{j:02}").into(),
                        rate_model: None,
                        session_id: format!("session-{i:02}-padding-data-for-multipage").into(),
                        project: Some(format!("/Users/dev/project-{i:02}/subdir").into()),
                        totals: UsageTokenTotals {
                            uncached_input_tokens: 100 + i as u64,
                            cached_input_tokens: 200,
                            cache_creation_tokens: 0,
                            output_tokens: 50,
                            reasoning_tokens: 0,
                        },
                        cache_creation_1h_tokens: 0,
                        reported_cost_usd: None,
                        speed: UsageSpeed::Standard,
                        dedupe_key: Some(format!("dk-{i}-{j}").into()),
                    });
                }
                batch.push(CachedFileEntry {
                    key: format!("/nonexistent/pad-{i:02}.jsonl"),
                    provider: UsageProviderKind::Claude,
                    file_size: 4096,
                    mtime_ms: recent_ms,
                    next_offset: 4096,
                    scanned_since_ms: 0,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: None,
                    codex_state: None,
                    pi_state: None,
                    ag_unit: None,
                    records,
                    updated_at_ms: now_ms,
                });
            }
            cache.upsert_batch(&batch).unwrap();
            drop(cache);
            let conn = rusqlite::Connection::open(&cache_path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }

        let mut bytes = fs::read(&cache_path).unwrap();
        assert!(
            bytes.len() >= 16_384,
            "fixture must span multiple SQLite pages"
        );
        let last_page_start = bytes.len() - 4_096;
        for b in &mut bytes[last_page_start..] {
            *b = 0xFF;
        }
        fs::write(&cache_path, &bytes).unwrap();

        assert!(UsageSqlCache::open_at(&cache_path).is_ok());

        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            ..Default::default()
        };
        let mut st = PersistentScannerState::new();
        let first = st.scan_isolated(&cache_path, &dirs, None, now_ms);
        assert_eq!(first.records.len(), 1);
        assert!(st.memory_only_entries.is_empty());

        let live_key = canonical_key(&claude_path);
        let mut live_entry = st.load_prior_entry(&live_key).unwrap();
        live_entry.oversized_lines = 1;
        assert!(st.persist_batch(&cache_path, &mut vec![live_entry]));

        let mut reopened = PersistentScannerState::new();
        let warm = reopened.scan_isolated(&cache_path, &dirs, None, now_ms + 1_000);
        assert_eq!(warm.work_items_executed, 0);
        assert_eq!(warm.cached_hits, 1);
        assert_eq!(warm.records.len(), first.records.len());
        let claude_status = warm
            .statuses
            .iter()
            .find(|s| s.provider == UsageProviderKind::Claude)
            .unwrap();
        assert_eq!(claude_status.state, ProviderSourceState::Partial);
        assert_eq!(claude_status.malformed_records, 1);

        let mk_cx = |ts: i64, tok: u64, dk: Option<&str>, proj: Option<&str>| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: ts,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: "resumed-1".into(),
            project: proj.map(Into::into),
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 50,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: dk.map(Into::into),
        };
        let mk_entry = |key: &str, records: Vec<UsageRecord>| CachedFileEntry {
            key: key.to_string(),
            provider: UsageProviderKind::Codex,
            file_size: 100,
            mtime_ms: recent_ms,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records,
            updated_at_ms: recent_ms,
        };
        let mut entries = HashMap::new();
        entries.insert(
            "/Users/demo/.codex/sessions/2026/11/19/part-1.jsonl".to_string(),
            mk_entry(
                "/Users/demo/.codex/sessions/2026/11/19/part-1.jsonl",
                vec![
                    mk_cx(recent_ms - 5_000, 300, None, None),
                    mk_cx(recent_ms - 2_000, 400, Some("codex:resumed-1:resp-a"), None),
                    mk_cx(recent_ms - 2_000, 700, Some("codex:resumed-1:resp-b"), None),
                    mk_cx(recent_ms - 1_000, 250, None, None),
                ],
            ),
        );
        entries.insert(
            "/Users/demo/.codex/sessions/2026/11/20/part-2.jsonl".to_string(),
            mk_entry(
                "/Users/demo/.codex/sessions/2026/11/20/part-2.jsonl",
                vec![
                    mk_cx(
                        recent_ms - 5_000,
                        300,
                        None,
                        Some("/Users/demo/dev/exact-proj"),
                    ),
                    mk_cx(
                        recent_ms - 2_000,
                        700,
                        Some("codex:resumed-1:resp-b"),
                        Some("/Users/demo/dev/dk-proj"),
                    ),
                    mk_cx(recent_ms - 1_000, 550, None, None),
                    mk_cx(recent_ms, 800, None, None),
                ],
            ),
        );
        let assembled = assemble_all_records(&entries, 0);
        assert_eq!(assembled.len(), 6);
        let exact_rec = assembled
            .iter()
            .find(|r| r.timestamp_ms == recent_ms - 5_000)
            .unwrap();
        assert_eq!(
            exact_rec.project.as_deref(),
            Some("/Users/demo/dev/exact-proj")
        );
        let dk_rec = assembled
            .iter()
            .find(|r| r.dedupe_key.as_deref() == Some("codex:resumed-1:resp-b"))
            .unwrap();
        assert_eq!(dk_rec.project.as_deref(), Some("/Users/demo/dev/dk-proj"));
        let total_tok: u64 = assembled.iter().map(|r| r.totals.total_tokens()).sum();
        assert_eq!(
            total_tok,
            (300 + 50) + (400 + 50) + (700 + 50) + (250 + 50) + (550 + 50) + (800 + 50)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn receiver_panic_during_scoped_scan_unwinds_cleanly_without_deadlocking_workers() {
        assert_eq!(
            RATES_REFRESH_COOLDOWN,
            crate::usage::pricing::RATES_CACHE_TTL
        );

        let root =
            std::env::temp_dir().join(format!("ai_usage_panic_unwind_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let mut items = Vec::new();
        for i in 0..48 {
            let path = root.join(format!("f-{i:02}.jsonl"));
            let body = format!(
                "{{\"type\":\"assistant\",\"timestamp\":{ts},\"sessionId\":\"s{i}\",\"message\":{{\"id\":\"m{i}\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":10}}}}}}\n",
                ts = now_ms - (i as i64) * 1_000
            );
            fs::write(&path, &body).unwrap();
            items.push(WorkItem {
                kind: TaskKind::Claude,
                key: path.to_string_lossy().into_owned(),
                path,
                file_size: body.len() as u64,
                mtime_ms: now_ms,
                fingerprint: None,
                resume_offset: 0,
                resume_guard: None,
                codex_state: None,
                pi_state: None,
            });
        }
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_work_items_scoped(&items, 2, 0, |_outcome| {
                    std::thread::sleep(Duration::from_millis(25));
                    panic!("simulated receiver panic");
                });
            }));
            let _ = done_tx.send(res.is_err());
        });
        let panicked = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("scoped workers deadlocked on receiver panic");
        assert!(panicked);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn deferred_ag_prune_uses_newly_discovered_db_to_rescue_cached_entry() {
        fn enc_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut byte = (v & 0x7F) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn enc_field_varint(field: u32, v: u64, out: &mut Vec<u8>) {
            enc_varint((field as u64) << 3, out);
            enc_varint(v, out);
        }
        fn enc_field_bytes(field: u32, b: &[u8], out: &mut Vec<u8>) {
            enc_varint(((field as u64) << 3) | 2, out);
            enc_varint(b.len() as u64, out);
            out.extend_from_slice(b);
        }

        let root =
            std::env::temp_dir().join(format!("ai_usage_deferred_ag_prune_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ag_dir = root.join("antigravity");
        fs::create_dir_all(&ag_dir).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let old_ms = now_ms - 10 * DAY_MS;
        let recent_sec = ((now_ms - DAY_MS) / 1_000) as u64;
        let recent_ms = (recent_sec as i64) * 1_000;

        let cache_path = root.join("usage-cache.db");
        let cached_deleted_key = "/nonexistent/ag-deleted-rich.db".to_string();
        {
            let mut cache = UsageSqlCache::open_at(&cache_path).unwrap();
            let entry = CachedFileEntry {
                key: cached_deleted_key.clone(),
                provider: UsageProviderKind::Antigravity,
                file_size: 100,
                mtime_ms: old_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: Some("fp-del".into()),
                codex_state: None,
                pi_state: None,
                ag_unit: Some(
                    crate::usage::providers::antigravity::AntigravityDbCacheUnit {
                        candidates: vec![
                            crate::usage::providers::antigravity::AntigravityCandidate {
                                record: UsageRecord {
                                    provider: UsageProviderKind::Antigravity,
                                    timestamp_ms: old_ms,
                                    model: "gemini-4-neon".into(),
                                    rate_model: None,
                                    session_id: "s-ag".into(),
                                    project: Some("/Users/demo/rescued-proj".into()),
                                    totals: UsageTokenTotals {
                                        uncached_input_tokens: 900,
                                        cached_input_tokens: 0,
                                        cache_creation_tokens: 0,
                                        output_tokens: 150,
                                        reasoning_tokens: 0,
                                    },
                                    cache_creation_1h_tokens: 0,
                                    reported_cost_usd: None,
                                    speed: UsageSpeed::Standard,
                                    dedupe_key: None,
                                },
                                model_id: 1417,
                                model_quality: 4,
                                keys: vec!["antigravity:11:req-rescue-1".into()],
                                timestamp_quality: 0,
                            },
                        ],
                        models: HashMap::new(),
                        project: Some("/Users/demo/rescued-proj".into()),
                    },
                ),
                records: Vec::new(),
                updated_at_ms: old_ms,
            };
            cache.upsert_batch(&[entry]).unwrap();
        }

        let live_db = ag_dir.join("live.db");
        {
            let conn = rusqlite::Connection::open(&live_db).unwrap();
            conn.execute("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)", [])
                .unwrap();
            let mut usage = Vec::new();
            enc_field_varint(1, 1417, &mut usage);
            enc_field_varint(2, 100, &mut usage);
            enc_field_varint(3, 20, &mut usage);
            enc_field_bytes(11, b"req-rescue-1", &mut usage);
            let mut ts = Vec::new();
            enc_field_varint(1, recent_sec, &mut ts);
            let mut ts_wrap = Vec::new();
            enc_field_bytes(4, &ts, &mut ts_wrap);
            let mut gen_inner = Vec::new();
            enc_field_bytes(4, &usage, &mut gen_inner);
            enc_field_bytes(9, &ts_wrap, &mut gen_inner);
            enc_field_bytes(19, b"gemini-4-neon", &mut gen_inner);
            let mut gen_root = Vec::new();
            enc_field_bytes(1, &gen_inner, &mut gen_root);
            conn.execute("INSERT INTO gen_metadata VALUES (0, ?1)", [&gen_root])
                .unwrap();
        }

        let dirs = ProviderDirs {
            antigravity: vec![ag_dir],
            ..Default::default()
        };
        let mut st = PersistentScannerState::new();
        let summary = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms);
        assert_eq!(summary.records.len(), 1);
        assert_eq!(summary.records[0].timestamp_ms, recent_ms);
        assert_eq!(summary.records[0].totals.uncached_input_tokens, 900);
        assert_eq!(
            summary.records[0].project.as_deref(),
            Some("/Users/demo/rescued-proj")
        );
        assert!(st.file_metas.contains_key(&cached_deleted_key));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn busy_ag_prune_stays_pending_and_retries_same_day_after_unlock() {
        let root = std::env::temp_dir().join(format!(
            "ai_usage_busy_ag_prune_retry_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let expiring_ts = now_ms - 5 * DAY_MS + 10_000;
        let cache_path = root.join("usage-cache.db");
        let deleted_ag_key = "/nonexistent/busy-ag.db".to_string();
        {
            let mut cache = UsageSqlCache::open_at(&cache_path).unwrap();
            cache
                .upsert_batch(&[CachedFileEntry {
                    key: deleted_ag_key.clone(),
                    provider: UsageProviderKind::Antigravity,
                    file_size: 100,
                    mtime_ms: expiring_ts,
                    next_offset: 100,
                    scanned_since_ms: 0,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: Some("fp-busy".into()),
                    codex_state: None,
                    pi_state: None,
                    ag_unit: Some(
                        crate::usage::providers::antigravity::AntigravityDbCacheUnit {
                            candidates: vec![
                                crate::usage::providers::antigravity::AntigravityCandidate {
                                    record: UsageRecord {
                                        provider: UsageProviderKind::Antigravity,
                                        timestamp_ms: expiring_ts,
                                        model: "gemini-4-neon".into(),
                                        rate_model: None,
                                        session_id: "s-busy".into(),
                                        project: None,
                                        totals: UsageTokenTotals {
                                            uncached_input_tokens: 100,
                                            cached_input_tokens: 0,
                                            cache_creation_tokens: 0,
                                            output_tokens: 10,
                                            reasoning_tokens: 0,
                                        },
                                        cache_creation_1h_tokens: 0,
                                        reported_cost_usd: None,
                                        speed: UsageSpeed::Standard,
                                        dedupe_key: None,
                                    },
                                    model_id: 1417,
                                    model_quality: 4,
                                    keys: vec!["antigravity:11:busy-1".into()],
                                    timestamp_quality: 2,
                                },
                            ],
                            models: HashMap::new(),
                            project: None,
                        },
                    ),
                    records: Vec::new(),
                    updated_at_ms: expiring_ts,
                }])
                .unwrap();
        }

        let dirs = ProviderDirs::default();
        let mut st = PersistentScannerState::new();
        let first = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms);
        assert_eq!(first.records.len(), 1);
        assert!(!st.pending_ag_prune);

        let locker = rusqlite::Connection::open(&cache_path).unwrap();
        locker
            .execute_batch(
                "BEGIN IMMEDIATE;
                 DELETE FROM cached_files WHERE key = '__none__';",
            )
            .unwrap();
        let expired_scan = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms + 20_000);
        assert!(expired_scan.records.is_empty());
        assert!(st.pending_ag_prune);
        assert!(st.file_metas.contains_key(&deleted_ag_key));

        locker.execute_batch("ROLLBACK;").unwrap();
        drop(locker);

        let retried = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms + 30_000);
        assert!(retried.records.is_empty());
        assert!(!st.pending_ag_prune);
        assert!(!st.file_metas.contains_key(&deleted_ag_key));
        let on_disk = UsageSqlCache::open_at(&cache_path)
            .unwrap()
            .load_all_entries()
            .unwrap();
        assert!(!on_disk.contains_key(&deleted_ag_key));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn narrow_resume_dropped_delta_recovers_on_widen_and_codex_keyed_unkeyed_dedupe_matches() {
        let root = std::env::temp_dir().join(format!(
            "ai_usage_resume_and_codex_dedupe_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let claude_dir = root.join("claude").join("proj-z");
        fs::create_dir_all(&claude_dir).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let recent_ms = now_ms - DAY_MS;
        let older_ms = now_ms - 10 * DAY_MS;
        let file_path = claude_dir.join("session.jsonl");
        let line1 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":{recent_ms},\"sessionId\":\"s1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":500,\"output_tokens\":50}}}}}}\n"
        );
        fs::write(&file_path, &line1).unwrap();

        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            ..Default::default()
        };
        let cache_path = root.join("usage-cache.db");
        let mut st = PersistentScannerState::new();
        let all1 = st.scan_isolated(&cache_path, &dirs, None, now_ms);
        assert_eq!(all1.records.len(), 1);
        let key = canonical_key(&file_path);
        assert_eq!(st.file_metas[&key].scanned_since_ms, 0);

        let line2 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":{older_ms},\"sessionId\":\"s1\",\"message\":{{\"id\":\"m2\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":300,\"output_tokens\":30}}}}}}\n"
        );
        fs::write(&file_path, format!("{line1}{line2}")).unwrap();
        let narrow = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms);
        assert_eq!(narrow.records.len(), 1);
        assert!(st.file_metas[&key].scanned_since_ms > 0);

        let widened = st.scan_isolated(&cache_path, &dirs, None, now_ms + 1_000);
        assert_eq!(widened.records.len(), 2);

        let line3 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":{},\"sessionId\":\"s1\",\"message\":{{\"id\":\"m3\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":700,\"output_tokens\":70}}}}}}\n",
            now_ms - 5_000
        );
        fs::write(&file_path, format!("{line1}{line2}{line3}")).unwrap();
        let locker = rusqlite::Connection::open(&cache_path).unwrap();
        locker
            .execute_batch(
                "BEGIN IMMEDIATE;
                 DELETE FROM cached_files WHERE key = '__none__';",
            )
            .unwrap();
        let backed_off = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms + 2_000);
        assert_eq!(backed_off.records.len(), 2);
        assert!(st.memory_only_entries.contains_key(&key));
        assert!(st.pending_ag_prune);
        assert_eq!(st.memory_only_entries[&key].records.len(), 3);
        locker.execute_batch("ROLLBACK;").unwrap();
        drop(locker);

        let flushed_and_pruned = st.scan_isolated(&cache_path, &dirs, Some(5), now_ms + 3_000);
        assert_eq!(flushed_and_pruned.records.len(), 2);
        assert!(st.memory_only_entries.is_empty());
        assert!(!st.pending_ag_prune);
        let on_disk = UsageSqlCache::open_at(&cache_path)
            .unwrap()
            .load_all_entries()
            .unwrap();
        assert_eq!(on_disk[&key].records.len(), 2);

        let mk_cx = |dk: Option<&str>, proj: Option<&str>| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: recent_ms,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: "sess-mix".into(),
            project: proj.map(Into::into),
            totals: UsageTokenTotals {
                uncached_input_tokens: 400,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 40,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: dk.map(Into::into),
        };
        let mk_entry = |k: &str, recs: Vec<UsageRecord>| CachedFileEntry {
            key: k.to_string(),
            provider: UsageProviderKind::Codex,
            file_size: 100,
            mtime_ms: recent_ms,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: recs,
            updated_at_ms: recent_ms,
        };
        let mut entries_a = HashMap::new();
        entries_a.insert(
            "/a/f1.jsonl".into(),
            mk_entry("/a/f1.jsonl", vec![mk_cx(Some("codex:sess-mix:r1"), None)]),
        );
        entries_a.insert(
            "/b/f2.jsonl".into(),
            mk_entry(
                "/b/f2.jsonl",
                vec![mk_cx(None, Some("/Users/demo/dev/proj-k"))],
            ),
        );
        let dedup_a = assemble_all_records(&entries_a, 0);
        assert_eq!(dedup_a.len(), 1);
        assert_eq!(dedup_a[0].dedupe_key.as_deref(), Some("codex:sess-mix:r1"));
        assert_eq!(
            dedup_a[0].project.as_deref(),
            Some("/Users/demo/dev/proj-k")
        );

        let mut entries_b = HashMap::new();
        entries_b.insert(
            "/a/f1.jsonl".into(),
            mk_entry("/a/f1.jsonl", vec![mk_cx(None, None)]),
        );
        entries_b.insert(
            "/b/f2.jsonl".into(),
            mk_entry(
                "/b/f2.jsonl",
                vec![mk_cx(
                    Some("codex:sess-mix:r1"),
                    Some("/Users/demo/dev/proj-u"),
                )],
            ),
        );
        let dedup_b = assemble_all_records(&entries_b, 0);
        assert_eq!(dedup_b.len(), 1);
        assert_eq!(dedup_b[0].dedupe_key.as_deref(), Some("codex:sess-mix:r1"));
        assert_eq!(
            dedup_b[0].project.as_deref(),
            Some("/Users/demo/dev/proj-u")
        );

        let mk_cx_tok = |in_tok: u64, dk: Option<&str>, proj: Option<&str>| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: recent_ms,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: "sess-3copy".into(),
            project: proj.map(Into::into),
            totals: UsageTokenTotals {
                uncached_input_tokens: in_tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 20,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: dk.map(Into::into),
        };
        let mut three_a = HashMap::new();
        three_a.insert(
            "/a/1.jsonl".into(),
            mk_entry(
                "/a/1.jsonl",
                vec![mk_cx_tok(80, Some("codex:sess-3copy:r1"), None)],
            ),
        );
        three_a.insert(
            "/b/2.jsonl".into(),
            mk_entry(
                "/b/2.jsonl",
                vec![mk_cx_tok(100, Some("codex:sess-3copy:r1"), None)],
            ),
        );
        three_a.insert(
            "/c/3.jsonl".into(),
            mk_entry(
                "/c/3.jsonl",
                vec![mk_cx_tok(100, None, Some("/Users/demo/dev/proj-3"))],
            ),
        );
        let dedup_3a = assemble_all_records(&three_a, 0);
        assert_eq!(dedup_3a.len(), 1);
        assert_eq!(dedup_3a[0].totals.total_tokens(), 120);
        assert_eq!(
            dedup_3a[0].project.as_deref(),
            Some("/Users/demo/dev/proj-3")
        );

        let mut three_b = HashMap::new();
        three_b.insert(
            "/a/1.jsonl".into(),
            mk_entry(
                "/a/1.jsonl",
                vec![mk_cx_tok(100, None, Some("/Users/demo/dev/proj-3b"))],
            ),
        );
        three_b.insert(
            "/b/2.jsonl".into(),
            mk_entry(
                "/b/2.jsonl",
                vec![mk_cx_tok(80, Some("codex:sess-3copy:r1"), None)],
            ),
        );
        three_b.insert(
            "/c/3.jsonl".into(),
            mk_entry(
                "/c/3.jsonl",
                vec![mk_cx_tok(100, Some("codex:sess-3copy:r1"), None)],
            ),
        );
        let dedup_3b = assemble_all_records(&three_b, 0);
        assert_eq!(dedup_3b.len(), 1);
        assert_eq!(dedup_3b[0].totals.total_tokens(), 120);
        assert_eq!(
            dedup_3b[0].project.as_deref(),
            Some("/Users/demo/dev/proj-3b")
        );

        let missing_item = WorkItem {
            kind: TaskKind::Claude,
            key: "/nonexistent/vanished-mid-scan.jsonl".into(),
            path: PathBuf::from("/nonexistent/vanished-mid-scan.jsonl"),
            file_size: 100,
            mtime_ms: recent_ms,
            fingerprint: None,
            resume_offset: 0,
            resume_guard: None,
            codex_state: None,
            pi_state: None,
        };
        let missing_out = execute_work_item(&missing_item, 0);
        assert!(missing_out.vanished);
        assert!(!missing_out.had_error);

        let mut stale_entries = HashMap::from([(
            "/tmp/overlap.jsonl".to_string(),
            mk_entry("/tmp/overlap.jsonl", vec![mk_cx_tok(100, None, None)]),
        )]);
        stale_entries
            .get_mut("/tmp/overlap.jsonl")
            .unwrap()
            .next_offset = 200;
        let stale_outcome = WorkerOutcome {
            kind: TaskKind::Codex,
            key: "/tmp/overlap.jsonl".into(),
            file_size: 250,
            mtime_ms: recent_ms,
            resume_offset: 100,
            next_offset: 250,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            delta_records: vec![mk_cx_tok(50, None, None)],
            oversized_lines: 0,
            reset_occurred: false,
            had_error: false,
            vanished: false,
        };
        assert!(apply_outcome(&mut stale_entries, stale_outcome, 0, recent_ms).is_none());
        assert_eq!(stale_entries["/tmp/overlap.jsonl"].records.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_same_file_unkeyed_inode_replace_and_partial_error() {
        let root =
            std::env::temp_dir().join(format!("ai_usage_r11_scanner_e2e_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let claude_dir = root.join("claude").join("proj-r11");
        fs::create_dir_all(&claude_dir).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let recent_ms = now_ms - DAY_MS;

        let mk_cx = |dk: Option<&str>| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: recent_ms,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: "sess-same-file".into(),
            project: Some("/Users/demo/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 300,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 30,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: dk.map(Into::into),
        };
        let mk_cx_entry = |key: &str, recs: Vec<UsageRecord>| CachedFileEntry {
            key: key.to_string(),
            provider: UsageProviderKind::Codex,
            file_size: 100,
            mtime_ms: recent_ms,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: recs,
            updated_at_ms: recent_ms,
        };
        let mut same_file_a = HashMap::new();
        same_file_a.insert(
            "/a/f1.jsonl".into(),
            mk_cx_entry("/a/f1.jsonl", vec![mk_cx(None), mk_cx(Some("codex:s:r1"))]),
        );
        same_file_a.insert(
            "/b/f2.jsonl".into(),
            mk_cx_entry("/b/f2.jsonl", vec![mk_cx(Some("codex:s:r1"))]),
        );
        assert_eq!(assemble_all_records(&same_file_a, 0).len(), 2);

        let mut same_file_b = HashMap::new();
        same_file_b.insert(
            "/a/f1.jsonl".into(),
            mk_cx_entry("/a/f1.jsonl", vec![mk_cx(Some("codex:s:r1"))]),
        );
        same_file_b.insert(
            "/b/f2.jsonl".into(),
            mk_cx_entry("/b/f2.jsonl", vec![mk_cx(None), mk_cx(Some("codex:s:r1"))]),
        );
        assert_eq!(assemble_all_records(&same_file_b, 0).len(), 2);

        let line_v1 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":{recent_ms},\"sessionId\":\"s1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":111,\"output_tokens\":10}}}}}}\n"
        );
        let line_v2 = format!(
            "{{\"type\":\"assistant\",\"timestamp\":{recent_ms},\"sessionId\":\"s1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-5-5\",\"usage\":{{\"input_tokens\":222,\"output_tokens\":10}}}}}}\n"
        );
        assert_eq!(line_v1.len(), line_v2.len());
        let exact_mtime =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(recent_ms as u64);
        let transcript_path = claude_dir.join("replace.jsonl");
        fs::write(&transcript_path, &line_v1).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&transcript_path)
            .unwrap()
            .set_modified(exact_mtime)
            .unwrap();

        let replace_cache = root.join("replace-cache.db");
        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            ..Default::default()
        };
        let mut st_rep = PersistentScannerState::new();
        let s1 = st_rep.scan_isolated(&replace_cache, &dirs, None, now_ms);
        assert_eq!(s1.records.len(), 1);
        assert_eq!(s1.records[0].totals.uncached_input_tokens, 111);

        // Windows metadata has no inode, so it cannot see a same-size, same-mtime replacement.
        #[cfg(unix)]
        {
            let tmp_replace = claude_dir.join("replace.tmp");
            fs::write(&tmp_replace, &line_v2).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&tmp_replace)
                .unwrap()
                .set_modified(exact_mtime)
                .unwrap();
            fs::rename(&tmp_replace, &transcript_path).unwrap();

            let s2 = st_rep.scan_isolated(&replace_cache, &dirs, None, now_ms + 1_000);
            assert_eq!(s2.work_items_executed, 1);
            assert_eq!(s2.records.len(), 1);
            assert_eq!(s2.records[0].totals.uncached_input_tokens, 222);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let blocked_dir = root.join("claude").join("blocked-dir");
            fs::create_dir_all(&blocked_dir).unwrap();
            struct RestoreDir(PathBuf);
            impl Drop for RestoreDir {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }
            let _guard = RestoreDir(blocked_dir.clone());
            fs::set_permissions(&blocked_dir, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read_dir(&blocked_dir).is_err() {
                let (wtx, _wrx) = mpsc::channel();
                let mb = Arc::new(Mutex::new(UiMailbox::default()));
                let waker: Waker = Arc::new(|| {});
                let last_refreshed = Arc::new(AtomicI64::new(0));
                let mut ctx = LiveStreamCtx {
                    scan_id: 7,
                    silent: false,
                    worker_tx: &wtx,
                    mailbox: &mb,
                    waker: &waker,
                    last_refreshed_at_ms: &last_refreshed,
                };
                let partial = run_scan_core(
                    &mut st_rep,
                    &replace_cache,
                    &dirs,
                    None,
                    now_ms + 2_000,
                    Some(&mut ctx),
                );
                assert_eq!(partial.cached_hits, 1);
                assert_eq!(partial.work_items_executed, 0);
                assert!(last_refreshed.load(Ordering::Acquire) > 0);
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r12_scanner_reopened_healthy_reload_codex_fork_ancestor_db_replace_and_denied_root() {
        let root =
            std::env::temp_dir().join(format!("ai_usage_r12_scanner_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let now_ms = 1_795_200_000_000i64;
        let recent_ms = now_ms - DAY_MS;

        let mk_cx = |sid: &str, tok: u64, dk: &str| UsageRecord {
            provider: UsageProviderKind::Codex,
            timestamp_ms: recent_ms + 500,
            model: "gpt-5.3-codex".into(),
            rate_model: None,
            session_id: sid.into(),
            project: Some("/Users/demo/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 20,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some(dk.into()),
        };
        let parent_state = CodexScanState {
            session_id: "parent-f".into(),
            ..Default::default()
        };
        let child_state = CodexScanState {
            session_id: "child-f".into(),
            parent_session_id: Some("parent-f".into()),
            ..Default::default()
        };
        let mut fork_entries = HashMap::new();
        fork_entries.insert(
            "/codex/parent.jsonl".to_string(),
            CachedFileEntry {
                key: "/codex/parent.jsonl".into(),
                provider: UsageProviderKind::Codex,
                file_size: 100,
                mtime_ms: recent_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: Some(parent_state),
                pi_state: None,
                ag_unit: None,
                records: vec![mk_cx("parent-f", 1_000, "codex:parent-f:resp-copied")],
                updated_at_ms: recent_ms,
            },
        );
        fork_entries.insert(
            "/codex/child.jsonl".to_string(),
            CachedFileEntry {
                key: "/codex/child.jsonl".into(),
                provider: UsageProviderKind::Codex,
                file_size: 100,
                mtime_ms: recent_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: Some(child_state),
                pi_state: None,
                ag_unit: None,
                records: vec![
                    mk_cx("child-f", 1_000, "codex:child-f:resp-copied"),
                    mk_cx("child-f", 500, "codex:child-f:resp-child-new"),
                ],
                updated_at_ms: recent_ms,
            },
        );
        let fork_assembled = assemble_all_records(&fork_entries, 0);
        assert_eq!(fork_assembled.len(), 2);
        let fork_input: u64 = fork_assembled
            .iter()
            .map(|r| r.totals.uncached_input_tokens)
            .sum();
        assert_eq!(fork_input, 1_500);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let oc_dir = root.join("oc_replace");
            fs::create_dir_all(&oc_dir).unwrap();
            let oc_db = oc_dir.join("opencode.db");
            let oc_tmp = oc_dir.join("opencode.tmp");
            let write_oc = |p: &Path, tok: u64| {
                let _ = fs::remove_file(p);
                let conn = rusqlite::Connection::open(p).unwrap();
                conn.execute(
                    "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
                    [],
                )
                .unwrap();
                let payload = format!(
                    "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{recent_ms}}},\"tokens\":{{\"input\":{tok:04},\"output\":10}}}}"
                );
                conn.execute(
                    "INSERT INTO message VALUES ('m-1', 'oc-s', ?1, ?2)",
                    rusqlite::params![recent_ms, payload],
                )
                .unwrap();
            };
            let exact_t =
                std::time::UNIX_EPOCH + std::time::Duration::from_millis(recent_ms as u64);
            write_oc(&oc_db, 1111);
            fs::OpenOptions::new()
                .write(true)
                .open(&oc_db)
                .unwrap()
                .set_modified(exact_t)
                .unwrap();
            let oc_cache = root.join("oc-replace-cache.db");
            let oc_dirs = ProviderDirs {
                opencode: vec![oc_dir.clone()],
                ..Default::default()
            };
            let mut st_oc = PersistentScannerState::new();
            let o1 = st_oc.scan_isolated(&oc_cache, &oc_dirs, None, now_ms);
            assert_eq!(o1.records.len(), 1);
            assert_eq!(o1.records[0].totals.uncached_input_tokens, 1111);

            write_oc(&oc_tmp, 2222);
            assert_eq!(
                fs::metadata(&oc_db).unwrap().len(),
                fs::metadata(&oc_tmp).unwrap().len()
            );
            fs::OpenOptions::new()
                .write(true)
                .open(&oc_tmp)
                .unwrap()
                .set_modified(exact_t)
                .unwrap();
            fs::rename(&oc_tmp, &oc_db).unwrap();
            let o2 = st_oc.scan_isolated(&oc_cache, &oc_dirs, None, now_ms + 1_000);
            assert_eq!(o2.work_items_executed, 1);
            assert_eq!(o2.records[0].totals.uncached_input_tokens, 2222);

            let denied_parent = root.join("denied_parent");
            let denied_child = denied_parent.join("claude");
            fs::create_dir_all(&denied_child).unwrap();
            struct RestoreDir(PathBuf);
            impl Drop for RestoreDir {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }
            let _deny_guard = RestoreDir(denied_parent.clone());
            fs::set_permissions(&denied_parent, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read_dir(&denied_parent).is_err() {
                let deny_dirs = ProviderDirs {
                    claude: vec![denied_child.clone()],
                    ..Default::default()
                };
                let deny_cache = root.join("deny-cache.db");
                let mut st_deny = PersistentScannerState::new();
                let (wtx, _wrx) = mpsc::channel();
                let mb = Arc::new(Mutex::new(UiMailbox::default()));
                let waker: Waker = Arc::new(|| {});
                let last_ref = Arc::new(AtomicI64::new(0));
                for silent in [false, true] {
                    let mut ctx = LiveStreamCtx {
                        scan_id: 11,
                        silent,
                        worker_tx: &wtx,
                        mailbox: &mb,
                        waker: &waker,
                        last_refreshed_at_ms: &last_ref,
                    };
                    let _ = run_scan_core(
                        &mut st_deny,
                        &deny_cache,
                        &deny_dirs,
                        None,
                        now_ms + 5_000,
                        Some(&mut ctx),
                    );
                    assert_eq!(last_ref.load(Ordering::Acquire), 0);
                }
                let claude_status = st_deny
                    .last_statuses
                    .iter()
                    .find(|s| s.provider == UsageProviderKind::Claude)
                    .unwrap();
                assert_eq!(claude_status.state, ProviderSourceState::Partial);
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_entry_prunes_in_memory_advances_horizon_and_persists_when_fitting() {
        let root = std::env::temp_dir().join(format!(
            "ai_usage_oversized_prune_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let claude_dir = root.join("claude").join("proj-ov");
        fs::create_dir_all(&claude_dir).unwrap();
        let cache_path = root.join("cache.db");
        let now_ms = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let transcript = claude_dir.join("hist.jsonl");
        fs::write(
            &transcript,
            "{\"type\":\"assistant\",\"timestamp\":\"2026-11-01T10:00:00Z\",\"sessionId\":\"s-ov\",\"cwd\":\"/Users/dev/app\",\"message\":{\"id\":\"m-old\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10}}}\n{\"type\":\"assistant\",\"timestamp\":\"2026-11-19T10:00:00Z\",\"sessionId\":\"s-ov\",\"cwd\":\"/Users/dev/app\",\"message\":{\"id\":\"m-new\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":200,\"output_tokens\":20}}}\n",
        )
        .unwrap();
        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            ..Default::default()
        };

        let mut st = PersistentScannerState::new();
        let s1 = st.scan_isolated(&cache_path, &dirs, None, now_ms);
        assert_eq!(s1.records.len(), 2);
        let key = st.file_metas.keys().next().unwrap().clone();
        let prior = st.load_prior_entry(&key).unwrap();
        st.sql_cache
            .as_mut()
            .unwrap()
            .delete_keys(std::slice::from_ref(&key))
            .unwrap();
        st.memory_only_entries.insert(key.clone(), prior);

        let s2 = st.scan_isolated(&cache_path, &dirs, Some(7), now_ms);
        assert_eq!(s2.records.len(), 1);
        assert_eq!(s2.records[0].totals.uncached_input_tokens, 200);
        assert!(st.memory_only_entries.is_empty());
        assert!(st.file_metas[&key].scanned_since_ms > 0);
        assert!(
            st.sql_cache
                .as_mut()
                .unwrap()
                .load_all_entries()
                .unwrap()
                .contains_key(&key)
        );

        let s3 = st.scan_isolated(&cache_path, &dirs, None, now_ms + 1_000);
        assert_eq!(s3.records.len(), 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_vanished_antigravity_entry_preserves_in_retention_candidates() {
        let root = std::env::temp_dir().join(format!(
            "ai_usage_oversized_ag_prune_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let cache_path = root.join("cache.db");
        let now_ms = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let ag_key = root
            .join("vanished_state.vscdb")
            .to_string_lossy()
            .into_owned();
        let ag_entry = CachedFileEntry {
            key: ag_key.clone(),
            provider: UsageProviderKind::Antigravity,
            file_size: 4096,
            mtime_ms: now_ms - DAY_MS,
            next_offset: 4096,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("4096:1/-".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: Some(
                crate::usage::providers::antigravity::AntigravityDbCacheUnit {
                    candidates: vec![
                        crate::usage::providers::antigravity::AntigravityCandidate {
                            record: UsageRecord {
                                provider: UsageProviderKind::Antigravity,
                                timestamp_ms: now_ms - 10 * DAY_MS,
                                model: "gemini-3.5-flash".into(),
                                rate_model: None,
                                session_id: "ag-old".into(),
                                project: None,
                                totals: UsageTokenTotals {
                                    uncached_input_tokens: 100,
                                    cached_input_tokens: 0,
                                    cache_creation_tokens: 0,
                                    output_tokens: 10,
                                    reasoning_tokens: 0,
                                },
                                cache_creation_1h_tokens: 0,
                                reported_cost_usd: None,
                                speed: UsageSpeed::Standard,
                                dedupe_key: None,
                            },
                            model_id: 1,
                            model_quality: 2,
                            keys: vec!["ag-old-k".into()],
                            timestamp_quality: 2,
                        },
                        crate::usage::providers::antigravity::AntigravityCandidate {
                            record: UsageRecord {
                                provider: UsageProviderKind::Antigravity,
                                timestamp_ms: now_ms - DAY_MS,
                                model: "gemini-3.5-flash".into(),
                                rate_model: None,
                                session_id: "ag-new".into(),
                                project: None,
                                totals: UsageTokenTotals {
                                    uncached_input_tokens: 250,
                                    cached_input_tokens: 0,
                                    cache_creation_tokens: 0,
                                    output_tokens: 25,
                                    reasoning_tokens: 0,
                                },
                                cache_creation_1h_tokens: 0,
                                reported_cost_usd: None,
                                speed: UsageSpeed::Standard,
                                dedupe_key: None,
                            },
                            model_id: 1,
                            model_quality: 2,
                            keys: vec!["ag-new-k".into()],
                            timestamp_quality: 2,
                        },
                    ],
                    models: HashMap::from([(1, Some("gemini-3.5-flash".into()))]),
                    project: None,
                },
            ),
            records: Vec::new(),
            updated_at_ms: now_ms - DAY_MS,
        };

        let mut cache = UsageSqlCache::open_at(&cache_path).unwrap();
        cache.upsert_batch(std::slice::from_ref(&ag_entry)).unwrap();
        drop(cache);

        let dirs = ProviderDirs::default();
        let mut st = PersistentScannerState::new();
        st.sql_cache = Some(UsageSqlCache::open_at(&cache_path).unwrap());
        st.cache_loaded = true;
        st.file_metas.insert(ag_key.clone(), ag_entry.meta());
        st.memory_only_entries.insert(ag_key.clone(), ag_entry);

        let s1 = st.scan_isolated(&cache_path, &dirs, Some(7), now_ms);
        assert_eq!(s1.records.len(), 1);
        assert_eq!(s1.records[0].totals.uncached_input_tokens, 250);
        assert!(st.file_metas.contains_key(&ag_key));
        assert!(st.memory_only_entries.is_empty());

        let pruned_entry = st.load_prior_entry(&ag_key).unwrap();
        st.memory_only_entries.insert(ag_key.clone(), pruned_entry);
        let s2 = st.scan_isolated(&cache_path, &dirs, Some(7), now_ms + 30 * DAY_MS);
        assert!(s2.records.is_empty());
        assert!(!st.file_metas.contains_key(&ag_key));
        assert!(st.memory_only_entries.is_empty());
        assert!(
            !st.sql_cache
                .as_mut()
                .unwrap()
                .load_all_entries()
                .unwrap()
                .contains_key(&ag_key)
        );

        let _ = fs::remove_dir_all(&root);
    }

    struct ScopedTempDir(PathBuf);
    impl Drop for ScopedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn large_active_transcript_batches_silent_polls_but_scans_on_manual_refresh() {
        let root_guard = ScopedTempDir(
            std::env::temp_dir().join(format!("ai_usage_large_batch_test_{}", std::process::id())),
        );
        let root = &root_guard.0;
        let _ = fs::remove_dir_all(root);
        let claude_dir = root.join("claude").join("proj-big");
        fs::create_dir_all(&claude_dir).unwrap();
        let cache_path = root.join("cache.db");
        let transcript = claude_dir.join("big.jsonl");
        let now_ms = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 11, 20, 12, 0, 0)
            .unwrap()
            .timestamp_millis();

        let pad_line = format!("{{\"type\":\"user\",\"text\":\"{}\"}}\n", "x".repeat(4000));
        let mut content = String::with_capacity(5 * 1024 * 1024);
        while content.len() < 4_500_000 {
            content.push_str(&pad_line);
        }
        content.push_str(
            "{\"type\":\"assistant\",\"timestamp\":\"2026-11-20T11:59:00Z\",\"sessionId\":\"s-big\",\"cwd\":\"/Users/dev/app\",\"message\":{\"id\":\"m-1\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10}}}\n",
        );
        fs::write(&transcript, &content).unwrap();

        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            ..Default::default()
        };
        let mut st = PersistentScannerState::new();
        let s1 = st.scan_isolated(&cache_path, &dirs, None, now_ms);
        assert_eq!(s1.records.len(), 1);
        assert_eq!(s1.work_items_executed, 1);

        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            writeln!(
                f,
                "{{\"type\":\"assistant\",\"timestamp\":\"2026-11-20T12:00:05Z\",\"sessionId\":\"s-big\",\"cwd\":\"/Users/dev/app\",\"message\":{{\"id\":\"m-2\",\"model\":\"claude-sonnet-4-6\",\"usage\":{{\"input_tokens\":200,\"output_tokens\":20}}}}}}"
            )
            .unwrap();
        }
        let key = st.file_metas.keys().next().unwrap().clone();
        st.file_metas.get_mut(&key).unwrap().updated_at_ms = now_ms;

        let (wtx, wrx) = mpsc::channel();
        let mb = Arc::new(Mutex::new(UiMailbox::default()));
        let waker: Waker = Arc::new(|| {});
        let last_ref = Arc::new(AtomicI64::new(0));
        let mut silent_ctx = LiveStreamCtx {
            scan_id: 1,
            silent: true,
            worker_tx: &wtx,
            mailbox: &mb,
            waker: &waker,
            last_refreshed_at_ms: &last_ref,
        };
        let s_silent = run_scan_core(
            &mut st,
            &cache_path,
            &dirs,
            None,
            now_ms + 10_000,
            Some(&mut silent_ctx),
        );
        assert_eq!(s_silent.work_items_executed, 0);
        assert_eq!(s_silent.cached_hits, 0);
        assert_eq!(last_ref.load(Ordering::Acquire), 0);

        let mut manual_ctx = LiveStreamCtx {
            scan_id: 2,
            silent: false,
            worker_tx: &wtx,
            mailbox: &mb,
            waker: &waker,
            last_refreshed_at_ms: &last_ref,
        };
        let s_manual = run_scan_core(
            &mut st,
            &cache_path,
            &dirs,
            None,
            now_ms + 10_000,
            Some(&mut manual_ctx),
        );
        assert_eq!(s_manual.work_items_executed, 1);
        assert!(last_ref.load(Ordering::Acquire) > 0);
        let mut saw_two = false;
        while let Ok(msg) = wrx.try_recv() {
            if let WorkerMsg::ScanCompleted { rollup, .. } = msg
                && rollup.total_records == 2
            {
                saw_two = true;
            }
        }
        assert!(saw_two);
    }

    #[test]
    fn codex_colon_opencode_cross_source_and_ag_ts_preservation() {
        let now_ms = 1_795_200_000_000i64;
        let mk_entry = |k: &str, ts: i64, upd: i64, tok: u64| CachedFileEntry {
            key: k.to_string(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: ts,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![UsageRecord {
                provider: UsageProviderKind::Claude,
                timestamp_ms: ts,
                model: "claude-sonnet-4-6".into(),
                rate_model: None,
                session_id: "s".into(),
                project: None,
                totals: UsageTokenTotals {
                    uncached_input_tokens: tok,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 10,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Standard,
                dedupe_key: None,
            }],
            updated_at_ms: upd,
        };

        let mut codex_entries = HashMap::new();
        let parent_st = crate::usage::providers::codex::CodexScanState {
            session_id: "org:parent:1".into(),
            ..Default::default()
        };
        let child_st = crate::usage::providers::codex::CodexScanState {
            session_id: "org:child:2".into(),
            parent_session_id: Some("org:parent:1".into()),
            ..Default::default()
        };
        codex_entries.insert(
            "/p.jsonl".to_string(),
            CachedFileEntry {
                provider: UsageProviderKind::Codex,
                codex_state: Some(parent_st),
                records: vec![UsageRecord {
                    provider: UsageProviderKind::Codex,
                    timestamp_ms: now_ms - 1000,
                    model: "gpt-5.3-codex".into(),
                    rate_model: None,
                    session_id: "org:parent:1".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 10,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("codex:org:parent:1:resp-9".into()),
                }],
                ..mk_entry("/p.jsonl", now_ms, now_ms, 0)
            },
        );
        codex_entries.insert(
            "/c.jsonl".to_string(),
            CachedFileEntry {
                provider: UsageProviderKind::Codex,
                codex_state: Some(child_st),
                records: vec![UsageRecord {
                    provider: UsageProviderKind::Codex,
                    timestamp_ms: now_ms - 500,
                    model: "gpt-5.3-codex".into(),
                    rate_model: None,
                    session_id: "org:child:2".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 10,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("codex:org:child:2:resp-9".into()),
                }],
                ..mk_entry("/c.jsonl", now_ms, now_ms, 0)
            },
        );
        let codex_assembled = assemble_all_records(&codex_entries, 0);
        assert_eq!(codex_assembled.len(), 1);
        assert_eq!(codex_assembled[0].session_id.as_ref(), "org:parent:1");

        let mut oc_entries = HashMap::new();
        oc_entries.insert(
            "/oc/opencode.db".to_string(),
            CachedFileEntry {
                provider: UsageProviderKind::OpenCode,
                records: vec![UsageRecord {
                    provider: UsageProviderKind::OpenCode,
                    timestamp_ms: now_ms - 1000,
                    model: "claude-sonnet-4-6".into(),
                    rate_model: None,
                    session_id: "parent-1".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 20,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("opencode:m-parent\x1fm-child-copy".into()),
                }],
                ..mk_entry("/oc/opencode.db", now_ms, now_ms, 0)
            },
        );
        oc_entries.insert(
            "/oc/storage/message/m-child-copy.json".to_string(),
            CachedFileEntry {
                provider: UsageProviderKind::OpenCode,
                records: vec![UsageRecord {
                    provider: UsageProviderKind::OpenCode,
                    timestamp_ms: now_ms - 500,
                    model: "claude-sonnet-4-6".into(),
                    rate_model: None,
                    session_id: "child-1".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 20,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("opencode:m-child-copy".into()),
                }],
                ..mk_entry("/oc/storage/message/m-child-copy.json", now_ms, now_ms, 0)
            },
        );
        oc_entries.insert(
            "/oc/opencode-beta.db".to_string(),
            CachedFileEntry {
                provider: UsageProviderKind::OpenCode,
                records: vec![UsageRecord {
                    provider: UsageProviderKind::OpenCode,
                    timestamp_ms: now_ms - 400,
                    model: "claude-sonnet-4-6".into(),
                    rate_model: None,
                    session_id: "child-1".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 20,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("opencode:m-child-copy".into()),
                }],
                ..mk_entry("/oc/opencode-beta.db", now_ms, now_ms, 0)
            },
        );
        let oc_assembled = assemble_all_records(&oc_entries, 0);
        assert_eq!(oc_assembled.len(), 3);
        let rates = RateTable::built_in_fallback();
        let mut resolver = ProjectRootResolver::pure();
        let oc_win = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let oc_merged = merge_buckets(
            &aggregate_records(
                &oc_assembled,
                &oc_win,
                &rates,
                None,
                &HashMap::new(),
                &mut resolver,
            ),
            &BTreeSet::new(),
            |_| true,
        );
        assert_eq!(oc_merged.records, 1);
        assert!(assemble_all_records(&oc_entries, now_ms - 800).is_empty());

        let mut missing_resume_entries = HashMap::new();
        let resumed_orphan = WorkerOutcome {
            kind: TaskKind::Claude,
            key: "/missing/resumed.jsonl".into(),
            file_size: 200,
            mtime_ms: now_ms,
            resume_offset: 100,
            next_offset: 200,
            guard_hash: Some(0x1111),
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            delta_records: vec![
                mk_entry("/missing/resumed.jsonl", now_ms, now_ms, 50)
                    .records
                    .remove(0),
            ],
            oversized_lines: 0,
            reset_occurred: false,
            had_error: false,
            vanished: false,
        };
        assert!(apply_outcome(&mut missing_resume_entries, resumed_orphan, 0, now_ms).is_none());
        assert!(missing_resume_entries.is_empty());

        let mut failed_map = HashMap::new();
        let t0 = Instant::now();
        failed_map.insert(
            "/fail.db".to_string(),
            (
                10u64,
                now_ms,
                Some("fp".into()),
                t0 + Duration::from_secs(60),
                60u64,
            ),
        );
        assert!(is_failed_file_backed_off(
            &failed_map,
            "/fail.db",
            10,
            now_ms,
            &Some("fp".into()),
            t0
        ));
        assert!(!is_failed_file_backed_off(
            &failed_map,
            "/fail.db",
            10,
            now_ms,
            &Some("fp".into()),
            t0 + Duration::from_secs(61)
        ));

        let mut ag_entries = HashMap::new();
        let ag_key = "/ag/db.vscdb".to_string();
        let mk_ag_outcome = |ts: i64| WorkerOutcome {
            kind: TaskKind::AntigravityDb,
            key: ag_key.clone(),
            file_size: 100,
            mtime_ms: ts,
            resume_offset: 0,
            next_offset: 100,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![crate::usage::providers::antigravity::AntigravityCandidate {
                    record: UsageRecord {
                        provider: UsageProviderKind::Antigravity,
                        timestamp_ms: ts,
                        model: "gemini-3.5-flash".into(),
                        rate_model: None,
                        session_id: "ag-1".into(),
                        project: None,
                        totals: UsageTokenTotals {
                            uncached_input_tokens: 50,
                            cached_input_tokens: 0,
                            cache_creation_tokens: 0,
                            output_tokens: 10,
                            reasoning_tokens: 0,
                        },
                        cache_creation_1h_tokens: 0,
                        reported_cost_usd: None,
                        speed: UsageSpeed::Standard,
                        dedupe_key: None,
                    },
                    model_id: 1,
                    model_quality: 2,
                    keys: vec!["k-fallback".into()],
                    timestamp_quality: 0,
                }],
                models: HashMap::new(),
                project: None,
            }),
            delta_records: Vec::new(),
            oversized_lines: 0,
            reset_occurred: true,
            had_error: false,
            vanished: false,
        };
        apply_outcome(
            &mut ag_entries,
            mk_ag_outcome(now_ms - 5 * DAY_MS),
            0,
            now_ms,
        );
        apply_outcome(&mut ag_entries, mk_ag_outcome(now_ms), 0, now_ms + 1000);
        assert_eq!(
            ag_entries[&ag_key].ag_unit.as_ref().unwrap().candidates[0]
                .record
                .timestamp_ms,
            now_ms - 5 * DAY_MS
        );
    }

    #[test]
    fn streaming_rollup_matches_full_aggregation_and_retains_zero_raw_records() {
        let root_guard = ScopedTempDir(
            std::env::temp_dir().join(format!("ai_usage_rollup_parity_{}", std::process::id())),
        );
        let root = &root_guard.0;
        let _ = fs::remove_dir_all(root);
        let claude_dir = root.join("claude").join("proj-a");
        let codex_dir = root.join("codex");
        let oc_dir = root.join("opencode");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(&oc_dir).unwrap();

        let now_ms = local_noon_ms();
        let t_recent = now_ms - 3_600_000;
        let t_old = now_ms - 12 * DAY_MS;

        fs::write(
            claude_dir.join("a.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"assistant\",\"timestamp\":{t1},\"sessionId\":\"c-s1\",\"cwd\":\"/Users/demo/dev/app\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":500,\"cache_read_input_tokens\":200,\"output_tokens\":10}}}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":{t1},\"sessionId\":\"c-s1\",\"cwd\":\"/Users/demo/dev/app\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":500,\"cache_read_input_tokens\":200,\"output_tokens\":120}}}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":{t2},\"sessionId\":\"c-s2\",\"cwd\":\"/Users/demo/dev/other\",\"message\":{{\"id\":\"m2\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":250000,\"output_tokens\":400}}}}}}\n"
                ),
                t1 = t_recent,
                t2 = t_old
            ),
        )
        .unwrap();

        fs::write(
            claude_dir.join("b.jsonl"),
            format!(
                "{{\"type\":\"assistant\",\"timestamp\":{t_recent},\"sessionId\":\"c-s1\",\"cwd\":\"/Users/demo/dev/app\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":500,\"cache_read_input_tokens\":200,\"output_tokens\":200}}}}}}\n"
            ),
        )
        .unwrap();

        fs::write(
            codex_dir.join("part1.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":{t},\"payload\":{{\"id\":\"cx-shared\",\"cwd\":\"/Users/demo/dev/app\"}}}}\n",
                    "{{\"type\":\"turn_context\",\"timestamp\":{t},\"payload\":{{\"model\":\"gpt-5.4\"}}}}\n",
                    "{{\"type\":\"token_usage_record\",\"timestamp\":{t},\"payload\":{{\"response_id\":\"r1\",\"usage\":{{\"input_tokens\":1000,\"cached_input_tokens\":200,\"output_tokens\":100,\"total_tokens\":1100}}}}}}\n"
                ),
                t = t_recent
            ),
        )
        .unwrap();

        fs::write(
            codex_dir.join("part2.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":{t},\"payload\":{{\"id\":\"cx-shared\",\"cwd\":\"/Users/demo/dev/app\"}}}}\n",
                    "{{\"type\":\"turn_context\",\"timestamp\":{t},\"payload\":{{\"model\":\"gpt-5.4\"}}}}\n",
                    "{{\"type\":\"token_usage_record\",\"timestamp\":{t},\"payload\":{{\"response_id\":\"r1\",\"usage\":{{\"input_tokens\":1000,\"cached_input_tokens\":200,\"output_tokens\":100,\"total_tokens\":1100}}}}}}\n",
                    "{{\"type\":\"token_usage_record\",\"timestamp\":{t},\"payload\":{{\"response_id\":\"r2\",\"usage\":{{\"input_tokens\":600,\"cached_input_tokens\":0,\"output_tokens\":50,\"total_tokens\":650}}}}}}\n"
                ),
                t = t_recent
            ),
        )
        .unwrap();

        let oc_db = oc_dir.join("opencode.db");
        {
            let conn = rusqlite::Connection::open(&oc_db).unwrap();
            conn.execute(
                "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
                [],
            )
            .unwrap();
            let payload = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{t_recent}}},\"cost\":0.42,\"tokens\":{{\"input\":400,\"output\":80}}}}"
            );
            conn.execute(
                "INSERT INTO message VALUES ('oc-m1', 'oc-s1', ?1, ?2)",
                rusqlite::params![t_recent, payload],
            )
            .unwrap();
        }
        let oc_json_dir = oc_dir.join("storage").join("message");
        fs::create_dir_all(&oc_json_dir).unwrap();
        fs::write(
            oc_json_dir.join("oc-m1.json"),
            format!(
                "{{\"id\":\"oc-m1\",\"sessionID\":\"oc-s1\",\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{t_recent}}},\"cost\":0.42,\"tokens\":{{\"input\":400,\"output\":80}}}}"
            ),
        )
        .unwrap();

        let dirs = ProviderDirs {
            claude: vec![root.join("claude")],
            codex: vec![codex_dir],
            opencode: vec![oc_dir],
            ..Default::default()
        };
        let cache_raw = root.join("cache-raw.db");
        let cache_rollup = root.join("cache-rollup.db");

        let mut st_raw = PersistentScannerState::new();
        let raw_scan = st_raw.scan_isolated(&cache_raw, &dirs, None, now_ms);
        assert!(st_raw.memory_only_entries.is_empty());

        let mut st_rollup = PersistentScannerState::new();
        let rollup_scan = st_rollup.scan_isolated_rollup(&cache_rollup, &dirs, None, now_ms);
        assert!(st_rollup.memory_only_entries.is_empty());
        assert_eq!(st_rollup.file_metas.len(), 6);
        assert_eq!(rollup_scan.rollup.total_records, 5);

        let rates = RateTable::built_in_fallback();
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "gpt-5.4".to_string(),
            ModelPriceOverride {
                input_per_million: 2.0,
                output_per_million: 12.0,
                cache_read_per_million: Some(0.2),
                cache_write_per_million: Some(2.0),
            },
        );
        let mut aliases = BTreeMap::new();
        aliases.insert(
            "claude-sonnet-4-6".to_string(),
            "claude-opus-4-6".to_string(),
        );
        let earliest = raw_scan.records.iter().map(|r| r.timestamp_ms).min();
        let provs: BTreeSet<UsageProviderKind> =
            raw_scan.records.iter().map(|r| r.provider).collect();

        for preset in [
            WindowPreset::Past24h,
            WindowPreset::Days7,
            WindowPreset::Days30,
            WindowPreset::AllTime,
        ] {
            for (hidden, selected) in [
                (BTreeSet::new(), BTreeSet::new()),
                (
                    BTreeSet::from([UsageProviderKind::Codex]),
                    BTreeSet::from(["/Users/demo/dev/app".to_string()]),
                ),
            ] {
                let query = ViewQuery {
                    query_gen: 1,
                    window_preset: preset,
                    custom_since_day: None,
                    custom_until_day: None,
                    hidden_providers: hidden,
                    selected_projects: selected,
                    price_overrides: overrides.clone(),
                    model_aliases: aliases.clone(),
                };
                let mut res_a = ProjectRootResolver::pure();
                let mut res_b = ProjectRootResolver::pure();
                let snap_a = compute_snapshot(
                    &raw_scan.records,
                    &rates,
                    &query,
                    now_ms,
                    earliest,
                    &provs,
                    &mut res_a,
                );
                let snap_b = compute_snapshot_from_rollup(
                    &rollup_scan.rollup,
                    &rates,
                    &query,
                    now_ms,
                    &mut res_b,
                );
                assert_eq!(snap_a.earliest_record_ms, snap_b.earliest_record_ms);
                assert_eq!(snap_a.providers_with_data, snap_b.providers_with_data);
                assert_eq!(snap_a.has_records, snap_b.has_records);
                assert_eq!(snap_a.view.merged.records, snap_b.view.merged.records);
                assert_eq!(
                    snap_a.view.merged.total_tokens,
                    snap_b.view.merged.total_tokens
                );
                assert_eq!(snap_a.view.merged.sessions, snap_b.view.merged.sessions);
                assert!((snap_a.view.merged.cost_usd - snap_b.view.merged.cost_usd).abs() < 1e-9);
                assert!(
                    (snap_a.view.merged.cost_quality.cache_savings_usd
                        - snap_b.view.merged.cost_quality.cache_savings_usd)
                        .abs()
                        < 1e-9
                );
                assert_eq!(snap_a.view.today_tokens, snap_b.view.today_tokens);
                assert_eq!(snap_a.view.today_sessions, snap_b.view.today_sessions);
                assert!((snap_a.view.today_cost_usd - snap_b.view.today_cost_usd).abs() < 1e-9);
                assert_eq!(
                    snap_a.view.merged.providers.len(),
                    snap_b.view.merged.providers.len()
                );
                for (pa, pb) in snap_a
                    .view
                    .merged
                    .providers
                    .iter()
                    .zip(&snap_b.view.merged.providers)
                {
                    assert_eq!(pa.provider, pb.provider);
                    assert_eq!(pa.total_tokens, pb.total_tokens);
                    assert_eq!(pa.sessions, pb.sessions);
                    assert!((pa.cost_usd - pb.cost_usd).abs() < 1e-9);
                }
                assert_eq!(
                    snap_a.view.merged.projects.len(),
                    snap_b.view.merged.projects.len()
                );
                for (pa, pb) in snap_a
                    .view
                    .merged
                    .projects
                    .iter()
                    .zip(&snap_b.view.merged.projects)
                {
                    assert_eq!(pa.project_key, pb.project_key);
                    assert_eq!(pa.total_tokens, pb.total_tokens);
                    assert_eq!(pa.sessions, pb.sessions);
                    assert!((pa.cost_usd - pb.cost_usd).abs() < 1e-9);
                }
            }
        }

        let mut oc_entries = HashMap::new();
        oc_entries.insert(
            "/oc/opencode.db".to_string(),
            CachedFileEntry {
                key: "/oc/opencode.db".into(),
                provider: UsageProviderKind::OpenCode,
                file_size: 100,
                mtime_ms: now_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![UsageRecord {
                    provider: UsageProviderKind::OpenCode,
                    timestamp_ms: t_recent,
                    model: "claude-sonnet-4-6".into(),
                    rate_model: None,
                    session_id: "p1".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 20,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("opencode:m-parent\x1fm-child".into()),
                }],
                updated_at_ms: now_ms,
            },
        );
        oc_entries.insert(
            "/oc/m-child.json".to_string(),
            CachedFileEntry {
                key: "/oc/m-child.json".into(),
                provider: UsageProviderKind::OpenCode,
                file_size: 100,
                mtime_ms: now_ms,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![UsageRecord {
                    provider: UsageProviderKind::OpenCode,
                    timestamp_ms: t_recent + 100,
                    model: "claude-sonnet-4-6".into(),
                    rate_model: None,
                    session_id: "c1".into(),
                    project: None,
                    totals: UsageTokenTotals {
                        uncached_input_tokens: 100,
                        cached_input_tokens: 0,
                        cache_creation_tokens: 0,
                        output_tokens: 20,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some("opencode:m-child".into()),
                }],
                updated_at_ms: now_ms,
            },
        );
        let oc_rollup = build_rollup_from_entries(&oc_entries, 0, now_ms);
        assert_eq!(oc_rollup.total_records, 1);
    }
}
