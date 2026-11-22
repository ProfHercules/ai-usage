use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::format::DAY_MS;
use super::providers::antigravity::{AntigravityCandidate, AntigravityDbCacheUnit};
use super::providers::codex::CodexScanState;
use super::providers::pi::PiScanState;
use super::settings::app_data_dir;
use super::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};
use super::{FxHashMap, FxHashSet};

pub const CACHE_SCHEMA_VERSION: u32 = 11;
const RECORDS_BIN_VERSION: u8 = 1;
const AG_UNIT_BIN_VERSION: u8 = 1;
const MAX_DECODE_ITEMS: usize = 5_000_000;
const MIN_RECORD_BYTES: usize = 8;
const MAX_INITIAL_CAP: usize = 4096;

pub fn retention_cutoff_ms(retention_days: Option<u32>, now_ms: i64) -> Option<i64> {
    retention_days.filter(|&days| days > 0).and_then(|days| {
        let span = i64::from(days).saturating_mul(DAY_MS);
        let cutoff = now_ms.saturating_sub(span);
        (cutoff > 0).then_some(cutoff)
    })
}

#[inline]
fn stage_arc(pool: &FxHashSet<Arc<str>>, staged: &mut Vec<Arc<str>>, s: &str) -> Arc<str> {
    if let Some(existing) = pool.get(s) {
        Arc::clone(existing)
    } else {
        let arc: Arc<str> = Arc::from(s);
        staged.push(Arc::clone(&arc));
        arc
    }
}

fn write_uvarint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn read_uvarint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        let &b = buf.get(*pos)?;
        *pos += 1;
        if shift == 63 && b > 1 {
            return None;
        }
        val |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some(val);
        }
        shift += 7;
        if shift >= 70 {
            return None;
        }
    }
}

#[inline]
fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
fn zigzag_decode(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

#[cfg(test)]
fn encode_records_bin(records: &[UsageRecord]) -> Vec<u8> {
    try_encode_records_bin(records).expect("test records exceed codec item limit")
}

fn try_encode_records_bin(records: &[UsageRecord]) -> Option<Vec<u8>> {
    try_encode_records_bin_limited(records, MAX_DECODE_ITEMS)
}

fn try_encode_records_bin_limited(records: &[UsageRecord], max_items: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    try_encode_records_into_limited(records.iter(), records.len(), max_items, &mut out)
        .then_some(out)
}

fn try_encode_records_into_limited<'a>(
    records: impl Iterator<Item = &'a UsageRecord> + Clone,
    count: usize,
    max_items: usize,
    out: &mut Vec<u8>,
) -> bool {
    if count > max_items {
        return false;
    }
    if count == 0 {
        out.extend_from_slice(&[RECORDS_BIN_VERSION, 0, 0]);
        return true;
    }

    let mut strs: Vec<&'a str> = Vec::new();
    let mut str_idx: FxHashMap<&'a str, u32> = FxHashMap::default();
    let mut intern = |s: &'a str| -> u32 {
        if let Some(&idx) = str_idx.get(s) {
            idx
        } else {
            let idx = strs.len() as u32;
            strs.push(s);
            str_idx.insert(s, idx);
            idx
        }
    };

    struct PackedIdx {
        model: u32,
        rate_model: u32,
        session: u32,
        project: u32,
    }
    let mut idxs = Vec::with_capacity(count);
    for r in records.clone() {
        let model = intern(&r.model);
        let rate_model = r.rate_model.as_deref().map(&mut intern).unwrap_or(u32::MAX);
        let session = intern(&r.session_id);
        let project = r.project.as_deref().map(&mut intern).unwrap_or(u32::MAX);
        idxs.push(PackedIdx {
            model,
            rate_model,
            session,
            project,
        });
    }
    drop(intern);
    if strs.len() > max_items {
        return false;
    }

    out.reserve(count * 36 + strs.len() * 24 + 16);
    out.push(RECORDS_BIN_VERSION);
    write_uvarint(strs.len() as u64, out);
    for s in &strs {
        write_uvarint(s.len() as u64, out);
        out.extend_from_slice(s.as_bytes());
    }
    write_uvarint(count as u64, out);

    let mut prev_ts = 0i64;
    for (r, ix) in records.zip(&idxs) {
        let prov = match r.provider {
            UsageProviderKind::Claude => 0u8,
            UsageProviderKind::Codex => 1,
            UsageProviderKind::Antigravity => 2,
            UsageProviderKind::OpenCode => 3,
            UsageProviderKind::Grok => 4,
            UsageProviderKind::Pi => 5,
            UsageProviderKind::Muse => 6,
        };
        let speed = match r.speed {
            UsageSpeed::Standard => 0u8,
            UsageSpeed::Fast => 1,
            UsageSpeed::Ultrafast => 2,
        };
        let valid_cost = r.reported_cost_usd.filter(|c| c.is_finite() && *c >= 0.0);
        let mut flags = (prov & 0x07) | ((speed & 0x03) << 3);
        if ix.rate_model != u32::MAX {
            flags |= 1 << 5;
        }
        if ix.project != u32::MAX {
            flags |= 1 << 6;
        }
        if valid_cost.is_some() {
            flags |= 1 << 7;
        }
        out.push(flags);

        let mut flags2 = 0u8;
        if r.dedupe_key.is_some() {
            flags2 |= 1;
        }
        if r.cache_creation_1h_tokens > 0 {
            flags2 |= 2;
        }
        if r.totals.reasoning_tokens > 0 {
            flags2 |= 4;
        }
        if r.totals.cache_creation_tokens > 0 {
            flags2 |= 8;
        }
        out.push(flags2);

        write_uvarint(zigzag_encode(r.timestamp_ms.wrapping_sub(prev_ts)), out);
        prev_ts = r.timestamp_ms;

        write_uvarint(u64::from(ix.model), out);
        if ix.rate_model != u32::MAX {
            write_uvarint(u64::from(ix.rate_model), out);
        }
        write_uvarint(u64::from(ix.session), out);
        if ix.project != u32::MAX {
            write_uvarint(u64::from(ix.project), out);
        }
        write_uvarint(r.totals.uncached_input_tokens, out);
        write_uvarint(r.totals.cached_input_tokens, out);
        if r.totals.cache_creation_tokens > 0 {
            write_uvarint(r.totals.cache_creation_tokens, out);
        }
        write_uvarint(r.totals.output_tokens, out);
        if r.totals.reasoning_tokens > 0 {
            write_uvarint(r.totals.reasoning_tokens, out);
        }
        if r.cache_creation_1h_tokens > 0 {
            write_uvarint(r.cache_creation_1h_tokens, out);
        }
        if let Some(c) = valid_cost {
            out.extend_from_slice(&c.to_le_bytes());
        }
        if let Some(ref dk) = r.dedupe_key {
            write_uvarint(dk.len() as u64, out);
            out.extend_from_slice(dk.as_bytes());
        }
    }
    true
}

fn decode_records_bin_filtered(
    buf: &[u8],
    pool: &mut FxHashSet<Arc<str>>,
) -> Option<(Vec<UsageRecord>, bool)> {
    decode_records_bin_filtered_limited(buf, pool, MAX_DECODE_ITEMS)
}

fn decode_records_bin_filtered_limited(
    buf: &[u8],
    pool: &mut FxHashSet<Arc<str>>,
    max_items: usize,
) -> Option<(Vec<UsageRecord>, bool)> {
    let mut pos = 0usize;
    let mut staged = Vec::new();
    let mut out = decode_records_from_limited(buf, &mut pos, pool, &mut staged, max_items)?;
    if pos != buf.len() {
        return None;
    }
    let before = out.len();
    out.retain(|r| super::format::validate_timestamp_ms(r.timestamp_ms).is_some());
    let filtered = out.len() < before;
    pool.extend(staged);
    Some((out, filtered))
}

#[cfg(test)]
fn decode_records_bin(buf: &[u8], pool: &mut FxHashSet<Arc<str>>) -> Option<Vec<UsageRecord>> {
    decode_records_bin_filtered(buf, pool).map(|(recs, _)| recs)
}

fn decode_records_from(
    buf: &[u8],
    pos: &mut usize,
    pool: &FxHashSet<Arc<str>>,
    staged: &mut Vec<Arc<str>>,
) -> Option<Vec<UsageRecord>> {
    decode_records_from_limited(buf, pos, pool, staged, MAX_DECODE_ITEMS)
}

fn decode_records_from_limited(
    buf: &[u8],
    pos: &mut usize,
    pool: &FxHashSet<Arc<str>>,
    staged: &mut Vec<Arc<str>>,
    max_items: usize,
) -> Option<Vec<UsageRecord>> {
    if buf.get(*pos) != Some(&RECORDS_BIN_VERSION) {
        return None;
    }
    *pos += 1;
    let str_count = usize::try_from(read_uvarint(buf, pos)?).ok()?;
    if str_count > max_items || str_count > buf.len().saturating_sub(*pos) {
        return None;
    }
    let mut strs: Vec<Arc<str>> = Vec::with_capacity(str_count.min(MAX_INITIAL_CAP));
    for _ in 0..str_count {
        let len = usize::try_from(read_uvarint(buf, pos)?).ok()?;
        let end = pos.checked_add(len)?;
        let s = std::str::from_utf8(buf.get(*pos..end)?).ok()?;
        *pos = end;
        strs.push(stage_arc(pool, staged, s));
    }
    let rec_count = usize::try_from(read_uvarint(buf, pos)?).ok()?;
    let remaining = buf.len().saturating_sub(*pos);
    if rec_count > max_items || rec_count > remaining / MIN_RECORD_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(rec_count.min(MAX_INITIAL_CAP));
    let mut prev_ts = 0i64;
    for _ in 0..rec_count {
        let flags = *buf.get(*pos)?;
        let flags2 = *buf.get(*pos + 1)?;
        *pos += 2;
        if (flags2 & !0x0f) != 0 {
            return None;
        }
        let provider = match flags & 0x07 {
            0 => UsageProviderKind::Claude,
            1 => UsageProviderKind::Codex,
            2 => UsageProviderKind::Antigravity,
            3 => UsageProviderKind::OpenCode,
            4 => UsageProviderKind::Grok,
            5 => UsageProviderKind::Pi,
            6 => UsageProviderKind::Muse,
            _ => return None,
        };
        let speed = match (flags >> 3) & 0x03 {
            0 => UsageSpeed::Standard,
            1 => UsageSpeed::Fast,
            2 => UsageSpeed::Ultrafast,
            _ => return None,
        };
        let dt = zigzag_decode(read_uvarint(buf, pos)?);
        let timestamp_ms = prev_ts.wrapping_add(dt);
        prev_ts = timestamp_ms;

        let model = Arc::clone(strs.get(usize::try_from(read_uvarint(buf, pos)?).ok()?)?);
        let rate_model = if (flags & (1 << 5)) != 0 {
            Some(Arc::clone(
                strs.get(usize::try_from(read_uvarint(buf, pos)?).ok()?)?,
            ))
        } else {
            None
        };
        let session_id = Arc::clone(strs.get(usize::try_from(read_uvarint(buf, pos)?).ok()?)?);
        let project = if (flags & (1 << 6)) != 0 {
            Some(Arc::clone(
                strs.get(usize::try_from(read_uvarint(buf, pos)?).ok()?)?,
            ))
        } else {
            None
        };
        let uncached_input_tokens = read_uvarint(buf, pos)?;
        let cached_input_tokens = read_uvarint(buf, pos)?;
        let cache_creation_tokens = if (flags2 & 8) != 0 {
            read_uvarint(buf, pos)?
        } else {
            0
        };
        let output_tokens = read_uvarint(buf, pos)?;
        let reasoning_tokens = if (flags2 & 4) != 0 {
            read_uvarint(buf, pos)?
        } else {
            0
        };
        let cache_creation_1h_tokens = if (flags2 & 2) != 0 {
            read_uvarint(buf, pos)?
        } else {
            0
        };
        let reported_cost_usd = if (flags & (1 << 7)) != 0 {
            let end = pos.checked_add(8)?;
            let slice = buf.get(*pos..end)?;
            *pos = end;
            let val = f64::from_le_bytes(slice.try_into().ok()?);
            if !val.is_finite() || val < 0.0 {
                return None;
            }
            Some(val)
        } else {
            None
        };
        let dedupe_key = if (flags2 & 1) != 0 {
            let len = usize::try_from(read_uvarint(buf, pos)?).ok()?;
            let end = pos.checked_add(len)?;
            let s = std::str::from_utf8(buf.get(*pos..end)?).ok()?;
            *pos = end;
            Some(Arc::from(s))
        } else {
            None
        };

        out.push(UsageRecord {
            provider,
            timestamp_ms,
            model,
            rate_model,
            session_id,
            project,
            totals: UsageTokenTotals {
                uncached_input_tokens,
                cached_input_tokens,
                cache_creation_tokens,
                output_tokens,
                reasoning_tokens,
            },
            cache_creation_1h_tokens,
            reported_cost_usd,
            speed,
            dedupe_key,
        });
    }
    Some(out)
}

fn read_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let len = usize::try_from(read_uvarint(buf, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let s = std::str::from_utf8(buf.get(*pos..end)?).ok()?;
    *pos = end;
    Some(s)
}

#[cfg(test)]
fn encode_ag_unit_bin(unit: &AntigravityDbCacheUnit) -> Vec<u8> {
    try_encode_ag_unit_bin(unit).expect("test ag unit exceeds codec item limit")
}

fn try_encode_ag_unit_bin(unit: &AntigravityDbCacheUnit) -> Option<Vec<u8>> {
    try_encode_ag_unit_bin_limited(unit, MAX_DECODE_ITEMS)
}

fn try_encode_ag_unit_bin_limited(
    unit: &AntigravityDbCacheUnit,
    max_items: usize,
) -> Option<Vec<u8>> {
    if unit.models.len() > max_items
        || unit.candidates.len() > max_items
        || unit.candidates.iter().any(|c| c.keys.len() > max_items)
    {
        return None;
    }
    let mut out = Vec::with_capacity(unit.candidates.len() * 64 + unit.models.len() * 24 + 32);
    out.push(AG_UNIT_BIN_VERSION);
    match unit.project.as_deref() {
        Some(p) => {
            out.push(1);
            write_uvarint(p.len() as u64, &mut out);
            out.extend_from_slice(p.as_bytes());
        }
        None => out.push(0),
    }

    let mut sorted_models: Vec<(u64, Option<&str>)> = unit
        .models
        .iter()
        .map(|(&mid, name)| (mid, name.as_deref()))
        .collect();
    sorted_models.sort_unstable_by_key(|&(mid, _)| mid);
    write_uvarint(sorted_models.len() as u64, &mut out);
    for (mid, name) in sorted_models {
        write_uvarint(mid, &mut out);
        match name {
            Some(s) => {
                out.push(1);
                write_uvarint(s.len() as u64, &mut out);
                out.extend_from_slice(s.as_bytes());
            }
            None => out.push(0),
        }
    }

    if !try_encode_records_into_limited(
        unit.candidates.iter().map(|c| &c.record),
        unit.candidates.len(),
        max_items,
        &mut out,
    ) {
        return None;
    }

    for cand in &unit.candidates {
        write_uvarint(cand.model_id, &mut out);
        out.push(cand.model_quality);
        out.push(cand.timestamp_quality);
        write_uvarint(cand.keys.len() as u64, &mut out);
        for k in &cand.keys {
            write_uvarint(k.len() as u64, &mut out);
            out.extend_from_slice(k.as_bytes());
        }
    }
    Some(out)
}

fn decode_ag_unit_bin_filtered(
    buf: &[u8],
    pool: &mut FxHashSet<Arc<str>>,
) -> Option<(AntigravityDbCacheUnit, bool)> {
    if buf.first() != Some(&AG_UNIT_BIN_VERSION) {
        return None;
    }
    let mut pos = 1usize;
    let mut staged = Vec::new();
    let project = match *buf.get(pos)? {
        0 => {
            pos += 1;
            None
        }
        1 => {
            pos += 1;
            Some(stage_arc(pool, &mut staged, read_str(buf, &mut pos)?))
        }
        _ => return None,
    };

    let model_count = usize::try_from(read_uvarint(buf, &mut pos)?).ok()?;
    let remaining_models = buf.len().saturating_sub(pos);
    if model_count > MAX_DECODE_ITEMS || model_count > remaining_models / 2 {
        return None;
    }
    let mut models = HashMap::with_capacity(model_count.min(MAX_INITIAL_CAP));
    for _ in 0..model_count {
        let mid = read_uvarint(buf, &mut pos)?;
        let name = match *buf.get(pos)? {
            0 => {
                pos += 1;
                None
            }
            1 => {
                pos += 1;
                Some(read_str(buf, &mut pos)?.to_string())
            }
            _ => return None,
        };
        models.insert(mid, name);
    }

    let records = decode_records_from(buf, &mut pos, pool, &mut staged)?;
    let mut candidates = Vec::with_capacity(records.len().min(MAX_INITIAL_CAP));
    for record in records {
        let model_id = read_uvarint(buf, &mut pos)?;
        let model_quality = *buf.get(pos)?;
        let timestamp_quality = *buf.get(pos + 1)?;
        pos += 2;
        let key_count = usize::try_from(read_uvarint(buf, &mut pos)?).ok()?;
        let remaining_keys = buf.len().saturating_sub(pos);
        if key_count > MAX_DECODE_ITEMS || key_count > remaining_keys {
            return None;
        }
        let mut keys = Vec::with_capacity(key_count.min(MAX_INITIAL_CAP));
        for _ in 0..key_count {
            keys.push(read_str(buf, &mut pos)?.to_string());
        }
        candidates.push(AntigravityCandidate {
            record,
            model_id,
            model_quality,
            keys,
            timestamp_quality,
        });
    }

    if pos != buf.len() {
        return None;
    }
    let before = candidates.len();
    candidates.retain(|c| super::format::validate_timestamp_ms(c.record.timestamp_ms).is_some());
    let filtered = candidates.len() < before;
    pool.extend(staged);
    Some((
        AntigravityDbCacheUnit {
            candidates,
            models,
            project,
        },
        filtered,
    ))
}

#[cfg(test)]
fn decode_ag_unit_bin(
    buf: &[u8],
    pool: &mut FxHashSet<Arc<str>>,
) -> Option<AntigravityDbCacheUnit> {
    decode_ag_unit_bin_filtered(buf, pool).map(|(unit, _)| unit)
}

#[derive(Debug, Clone)]
pub struct CachedFileEntry {
    pub key: String,
    pub provider: UsageProviderKind,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub next_offset: u64,
    pub scanned_since_ms: i64,
    pub oversized_lines: u64,
    pub guard_hash: Option<u64>,
    pub fingerprint: Option<String>,
    pub codex_state: Option<CodexScanState>,
    pub pi_state: Option<PiScanState>,
    pub ag_unit: Option<AntigravityDbCacheUnit>,
    pub records: Vec<UsageRecord>,
    pub updated_at_ms: i64,
}

pub type CacheRowRev = (i64, i64, i64, i64, i64, Option<String>);

impl CachedFileEntry {
    pub fn row_rev(&self) -> CacheRowRev {
        (
            self.updated_at_ms,
            self.file_size.min(i64::MAX as u64) as i64,
            self.mtime_ms,
            self.next_offset.min(i64::MAX as u64) as i64,
            self.scanned_since_ms,
            self.fingerprint.clone(),
        )
    }
}

pub struct UpsertCheckedResult {
    pub refreshed_keys: Vec<String>,
    pub deferred_keys: Vec<String>,
    pub oversized_keys: Vec<String>,
    pub deleted_keys: Vec<String>,
}

pub struct CacheLoadResult {
    pub entries: HashMap<String, CachedFileEntry>,
    pub corrupt_needs_recovery: bool,
    pub pending_purge_rowids: Vec<i64>,
    pub repaired_keys: Vec<String>,
    pub purged_keys: Vec<String>,
}

pub struct CacheIncrementalLoadResult {
    pub present_keys: HashSet<String>,
    pub changed_entries: HashMap<String, CachedFileEntry>,
    pub corrupt_needs_recovery: bool,
    pub pending_purge_rowids: Vec<i64>,
    pub repaired_keys: Vec<String>,
    pub purged_keys: Vec<String>,
}

pub fn usage_cache_db_path() -> PathBuf {
    app_data_dir().join("usage-cache-v2.db")
}

#[allow(unsafe_code)]
fn enable_persist_wal(conn: &Connection) {
    let mut flag: std::ffi::c_int = 1;
    unsafe {
        let _ = rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut flag).cast::<std::ffi::c_void>(),
        );
    }
}

fn read_data_version(conn: &Connection) -> Option<i64> {
    conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
        .ok()
}

pub struct UsageSqlCache {
    path: PathBuf,
    conn: Option<Connection>,
    opened_file_id: Option<(u64, u64)>,
    last_data_version: Option<i64>,
    lock_on_drop: bool,
}

impl Drop for UsageSqlCache {
    fn drop(&mut self) {
        let _guard = if self.lock_on_drop {
            acquire_recovery_lock(&self.path, false).ok()
        } else {
            None
        };
        drop(self.conn.take());
    }
}

pub enum RecoveryOutcome {
    Published(UsageSqlCache, Vec<CachedFileEntry>, Vec<String>),
    PublishedReopenFailed,
    ReopenedHealthy(UsageSqlCache),
    Failed,
}

enum HealthCheckOutcome {
    Healthy(UsageSqlCache),
    ConfirmedCorrupt(Vec<CachedFileEntry>),
    Defer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WalPart {
    mtime_ms: i64,
    unix_id: Option<(u64, u64)>,
    mtime_nsec: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WalFingerprint {
    main: WalPart,
    wal: Option<WalPart>,
}

impl WalFingerprint {
    fn effective_time(self) -> (i64, i64) {
        let main = (self.main.mtime_ms, self.main.mtime_nsec);
        self.wal
            .map_or(main, |w| main.max((w.mtime_ms, w.mtime_nsec)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerConflictDecision {
    DiskWins,
    LocalWins,
    MergeLocalOverDisk,
    Defer,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

enum DiskRev {
    Missing,
    Valid(String, CacheRowRev),
    Malformed,
}

fn read_disk_rev(stmt: &mut rusqlite::Statement<'_>, k: &str) -> rusqlite::Result<DiskRev> {
    let mut rows = stmt.query(params![k])?;
    let Some(r) = rows.next()? else {
        return Ok(DiskRev::Missing);
    };
    let parsed = (|| -> Option<(String, CacheRowRev)> {
        let prov = r.get::<_, String>(0).ok()?;
        let upd = r.get::<_, i64>(1).ok()?;
        let size = r.get::<_, i64>(2).ok()?;
        let mtime = r.get::<_, i64>(3).ok()?;
        let off = r.get::<_, i64>(4).ok()?;
        let since = r.get::<_, i64>(5).ok()?;
        let fp = r.get::<_, Option<String>>(6).ok()?;
        (size >= 0 && off >= 0).then_some((prov, (upd, size, mtime, off, since, fp)))
    })();
    Ok(parsed.map_or(DiskRev::Malformed, |(prov, rev)| DiskRev::Valid(prov, rev)))
}

fn parse_wal_part(part: &str) -> Option<WalPart> {
    let mut it = part.split(':');
    let _len: u64 = it.next()?.parse().ok()?;
    let mtime_ms: i64 = it.next()?.parse().ok()?;
    let unix_id = match (it.next(), it.next()) {
        (Some(d), Some(i)) => Some((d.parse().ok()?, i.parse().ok()?)),
        _ => None,
    };
    let mtime_nsec = it.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    Some(WalPart {
        mtime_ms,
        unix_id,
        mtime_nsec,
    })
}

fn parse_wal_fingerprint(fp: &str) -> Option<WalFingerprint> {
    let (main_part, wal_part) = fp.split_once('/')?;
    let main = parse_wal_part(main_part)?;
    let wal = if wal_part == "-" {
        None
    } else {
        Some(parse_wal_part(wal_part)?)
    };
    Some(WalFingerprint { main, wal })
}

fn parse_unix_file_fp(fp: &str) -> Option<(u64, u64, i64, i64)> {
    let mut it = fp.split(':');
    let dev = it.next()?.parse().ok()?;
    let ino = it.next()?.parse().ok()?;
    let sec = it.next()?.parse().ok()?;
    let nsec = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some((dev, ino, sec, nsec))
}

const MAX_RECOVERY_PREFIX_VERIFY_BYTES: u64 = 4 * 1024 * 1024;

fn can_safely_merge_older_history(
    older_wider: &CachedFileEntry,
    newer: &CachedFileEntry,
    source_exists: bool,
    prefix_preverified: bool,
) -> bool {
    let older_wal = older_wider
        .fingerprint
        .as_deref()
        .and_then(parse_wal_fingerprint);
    let newer_wal = newer.fingerprint.as_deref().and_then(parse_wal_fingerprint);
    if older_wal.is_some() || newer_wal.is_some() {
        return older_wal.is_some()
            && newer_wal.is_some()
            && older_wider.fingerprint == newer.fingerprint;
    }

    let older_unix = older_wider
        .fingerprint
        .as_deref()
        .and_then(parse_unix_file_fp)
        .map(|(d, i, _, _)| (d, i));
    let newer_unix = newer
        .fingerprint
        .as_deref()
        .and_then(parse_unix_file_fp)
        .map(|(d, i, _, _)| (d, i));
    if let (Some(oi), Some(ni)) = (older_unix, newer_unix)
        && oi != ni
    {
        return false;
    }

    if source_exists {
        if let Some(live_id) = file_identity(Path::new(&newer.key))
            && (older_unix.is_some_and(|oi| oi != live_id)
                || newer_unix.is_some_and(|ni| ni != live_id))
        {
            return false;
        }
        return older_wider.next_offset > 0
            && older_wider.next_offset <= newer.next_offset
            && prefix_preverified;
    }

    (older_wider.next_offset > 0
        && older_wider.next_offset == newer.next_offset
        && older_wider.guard_hash.is_some()
        && older_wider.guard_hash == newer.guard_hash)
        || (older_wider.guard_hash.is_none()
            && newer.guard_hash.is_none()
            && older_wider.fingerprint.is_some()
            && older_wider.fingerprint == newer.fingerprint
            && older_wider.file_size == newer.file_size
            && older_wider.mtime_ms == newer.mtime_ms)
}

fn merge_deferred_peer_entries(
    mut newer: CachedFileEntry,
    wider: &CachedFileEntry,
    source_exists: bool,
    min_retention_ms: Option<i64>,
) -> CachedFileEntry {
    let newer_cutoff = newer.scanned_since_ms;
    let min_keep = min_retention_ms.unwrap_or(i64::MIN);
    if wider.scanned_since_ms < newer_cutoff && newer_cutoff != i64::MAX {
        let min_newer_rec_ts = newer.records.iter().map(|r| r.timestamp_ms).min();
        let splice_cutoff = min_newer_rec_ts.map_or(newer_cutoff, |m| newer_cutoff.min(m));
        if !wider.records.is_empty() && min_keep < splice_cutoff {
            let mut merged_recs: Vec<UsageRecord> = wider
                .records
                .iter()
                .filter(|r| r.timestamp_ms >= min_keep && r.timestamp_ms < splice_cutoff)
                .cloned()
                .collect();
            merged_recs.extend(newer.records);
            newer.records = merged_recs;
        }
        let mut ag_complete = true;
        if let (Some(newer_ag), Some(wider_ag)) = (newer.ag_unit.as_mut(), wider.ag_unit.as_ref()) {
            let min_newer_ag_ts = newer_ag
                .candidates
                .iter()
                .map(|c| c.record.timestamp_ms)
                .min();
            ag_complete = min_newer_ag_ts.is_none_or(|m| m >= newer_cutoff);
            let ag_splice_cutoff = min_newer_ag_ts.map_or(newer_cutoff, |m| newer_cutoff.min(m));
            let mut seen_keys: HashSet<String> = newer_ag
                .candidates
                .iter()
                .flat_map(|c| c.keys.iter().cloned())
                .collect();
            for cand in &wider_ag.candidates {
                if cand.record.timestamp_ms >= min_keep
                    && cand.record.timestamp_ms < ag_splice_cutoff
                    && !cand.keys.iter().any(|k| seen_keys.contains(k))
                {
                    for k in &cand.keys {
                        seen_keys.insert(k.clone());
                    }
                    newer_ag.candidates.push(cand.clone());
                }
            }
            for (&mid, name) in &wider_ag.models {
                newer_ag.models.entry(mid).or_insert_with(|| name.clone());
            }
        }
        let rec_complete = min_newer_rec_ts.is_none_or(|m| m >= newer_cutoff);
        let offsets_equal = wider.next_offset == newer.next_offset;
        if !source_exists || (offsets_equal && rec_complete && ag_complete) {
            newer.scanned_since_ms = wider.scanned_since_ms.max(min_keep).min(newer_cutoff);
        }
    }
    newer.updated_at_ms = newer
        .updated_at_ms
        .max(wider.updated_at_ms)
        .saturating_add(1);
    newer
}

fn compare_peer_conflict(
    db_prov: &str,
    actual: &CacheRowRev,
    entry: &CachedFileEntry,
) -> PeerConflictDecision {
    if db_prov != entry.provider.id() {
        return PeerConflictDecision::LocalWins;
    }
    let db_size = actual.1 as u64;
    let db_mtime = actual.2;
    let db_off = actual.3 as u64;
    let db_since = actual.4;
    let db_fp = actual.5.as_deref();
    let e_fp = entry.fingerprint.as_deref();
    let db_covers_horizon = db_since <= entry.scanned_since_ms;
    let local_win = if db_since < entry.scanned_since_ms && entry.scanned_since_ms != i64::MAX {
        PeerConflictDecision::MergeLocalOverDisk
    } else {
        PeerConflictDecision::LocalWins
    };

    if let (Some(df), Some(ef)) = (
        db_fp.and_then(parse_wal_fingerprint),
        e_fp.and_then(parse_wal_fingerprint),
    ) {
        if db_fp == e_fp {
            return if db_since < entry.scanned_since_ms {
                PeerConflictDecision::DiskWins
            } else {
                PeerConflictDecision::LocalWins
            };
        }
        let live_fp = super::transcript::db_wal_fingerprint(Path::new(&entry.key));
        if live_fp.as_deref() == db_fp {
            return if db_covers_horizon {
                PeerConflictDecision::DiskWins
            } else {
                PeerConflictDecision::Defer
            };
        }
        if live_fp.as_deref() == e_fp {
            return local_win;
        }
        if let Some(ref lf_str) = live_fp {
            let live_moved_ahead = parse_wal_fingerprint(lf_str).is_some_and(|lf| {
                let live_t = lf.effective_time();
                lf.main.unix_id.is_some()
                    && lf.main.unix_id == df.main.unix_id
                    && lf.main.unix_id == ef.main.unix_id
                    && live_t > df.effective_time()
                    && live_t > ef.effective_time()
            });
            if !live_moved_ahead {
                return PeerConflictDecision::Defer;
            }
        }
        let db_eff = df.effective_time();
        let e_eff = ef.effective_time();
        if db_eff > e_eff {
            return if db_covers_horizon {
                PeerConflictDecision::DiskWins
            } else {
                PeerConflictDecision::Defer
            };
        }
        if e_eff > db_eff {
            return local_win;
        }
        return if db_covers_horizon {
            PeerConflictDecision::DiskWins
        } else {
            PeerConflictDecision::Defer
        };
    }

    if db_fp != e_fp
        && (db_fp.is_some() || e_fp.is_some())
        && let Some(live_fp) = fs::metadata(&entry.key)
            .ok()
            .and_then(|m| super::transcript::file_identity_fingerprint(&m))
    {
        if Some(live_fp.as_str()) == db_fp {
            return if db_covers_horizon {
                PeerConflictDecision::DiskWins
            } else {
                PeerConflictDecision::Defer
            };
        }
        if Some(live_fp.as_str()) == e_fp {
            return local_win;
        }
    }

    let db_ts = db_fp
        .and_then(parse_unix_file_fp)
        .map(|(_, _, sec, nsec)| (sec, nsec));
    let e_ts = e_fp
        .and_then(parse_unix_file_fp)
        .map(|(_, _, sec, nsec)| (sec, nsec));
    let db_time_cmp = match (db_ts, e_ts) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => db_mtime.cmp(&entry.mtime_ms),
    };
    let db_file_newer = db_time_cmp.is_gt()
        || (db_time_cmp.is_eq() && db_size > entry.file_size)
        || (db_time_cmp.is_eq() && db_size == entry.file_size && db_off > entry.next_offset);
    if db_file_newer {
        return if db_covers_horizon {
            PeerConflictDecision::DiskWins
        } else {
            PeerConflictDecision::Defer
        };
    }
    let same_file = db_time_cmp.is_eq()
        && db_size == entry.file_size
        && db_off == entry.next_offset
        && db_fp == e_fp;
    if same_file && db_since < entry.scanned_since_ms {
        PeerConflictDecision::DiskWins
    } else if same_file {
        PeerConflictDecision::LocalWins
    } else {
        local_win
    }
}

pub fn is_corrupt_sqlite_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

pub fn is_db_moved_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if e.extended_code == rusqlite::ffi::SQLITE_READONLY_DBMOVED
    )
}

pub enum OpenRecoveryOutcome {
    Opened(UsageSqlCache),
    OpenedWithOversized(UsageSqlCache, Vec<CachedFileEntry>, Vec<String>),
    FailedWithSalvaged(Vec<CachedFileEntry>),
}

#[derive(Debug, Clone, Default)]
pub struct PruneOutcome {
    pub changed: bool,
    pub repaired_keys: Vec<String>,
}

const MAX_CORRUPT_ROWID_PROBES: i64 = 8192;

#[derive(Deserialize)]
struct LegacyUsageRecord {
    provider: UsageProviderKind,
    timestamp_ms: i64,
    model: String,
    #[serde(default)]
    rate_model: Option<String>,
    session_id: String,
    #[serde(default)]
    project: Option<String>,
    totals: UsageTokenTotals,
    #[serde(default)]
    cache_creation_1h_tokens: u64,
    #[serde(default)]
    reported_cost_usd: Option<f64>,
    #[serde(default)]
    speed: UsageSpeed,
    #[serde(default)]
    dedupe_key: Option<String>,
}

impl LegacyUsageRecord {
    fn into_valid(self) -> Option<UsageRecord> {
        let timestamp_ms = super::format::validate_timestamp_ms(self.timestamp_ms)?;
        Some(UsageRecord {
            provider: self.provider,
            timestamp_ms,
            model: self.model.into(),
            rate_model: self.rate_model.map(Into::into),
            session_id: self.session_id.into(),
            project: self.project.map(Into::into),
            totals: self.totals,
            cache_creation_1h_tokens: self.cache_creation_1h_tokens,
            reported_cost_usd: self
                .reported_cost_usd
                .filter(|v| v.is_finite() && *v >= 0.0),
            speed: self.speed,
            dedupe_key: self.dedupe_key.map(Into::into),
        })
    }
}

#[derive(Deserialize)]
struct LegacyAgCandidate {
    record: LegacyUsageRecord,
    model_id: u64,
    model_quality: u8,
    keys: Vec<String>,
    timestamp_quality: u8,
}

#[derive(Deserialize)]
struct LegacyAgUnit {
    candidates: Vec<LegacyAgCandidate>,
    models: HashMap<u64, Option<String>>,
    #[serde(default)]
    project: Option<String>,
}

impl From<LegacyAgUnit> for AntigravityDbCacheUnit {
    fn from(u: LegacyAgUnit) -> Self {
        Self {
            candidates: u
                .candidates
                .into_iter()
                .filter_map(|c| {
                    let record = c.record.into_valid()?;
                    Some(AntigravityCandidate {
                        record,
                        model_id: c.model_id,
                        model_quality: c.model_quality,
                        keys: c.keys,
                        timestamp_quality: c.timestamp_quality,
                    })
                })
                .collect(),
            models: u.models,
            project: u.project.map(Into::into),
        }
    }
}

const CREATE_LATEST_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS cached_files (
    key TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    mtime_ms INTEGER NOT NULL,
    next_offset INTEGER NOT NULL,
    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
    oversized_lines INTEGER NOT NULL DEFAULT 0,
    guard_hash INTEGER,
    fingerprint TEXT,
    codex_state_json TEXT,
    pi_state_json TEXT,
    ag_unit_blob BLOB,
    records_blob BLOB NOT NULL,
    updated_at_ms INTEGER NOT NULL
);";

const UPSERT_CACHED_FILE_SQL: &str = "INSERT INTO cached_files (
    key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
    oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
    ag_unit_blob, records_blob, updated_at_ms
 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
 ON CONFLICT(key) DO UPDATE SET
    provider = excluded.provider,
    file_size = excluded.file_size,
    mtime_ms = excluded.mtime_ms,
    next_offset = excluded.next_offset,
    scanned_since_ms = excluded.scanned_since_ms,
    oversized_lines = excluded.oversized_lines,
    guard_hash = excluded.guard_hash,
    fingerprint = excluded.fingerprint,
    codex_state_json = excluded.codex_state_json,
    pi_state_json = excluded.pi_state_json,
    ag_unit_blob = excluded.ag_unit_blob,
    records_blob = excluded.records_blob,
    updated_at_ms = excluded.updated_at_ms";

fn is_too_big_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if e.extended_code == rusqlite::ffi::SQLITE_TOOBIG
                || e.code == rusqlite::ErrorCode::TooBig
    )
}

fn execute_upsert(
    stmt: &mut rusqlite::Statement<'_>,
    entry: &CachedFileEntry,
) -> rusqlite::Result<()> {
    execute_upsert_limited(stmt, entry, MAX_DECODE_ITEMS)
}

fn execute_upsert_limited(
    stmt: &mut rusqlite::Statement<'_>,
    entry: &CachedFileEntry,
    max_items: usize,
) -> rusqlite::Result<()> {
    let records_blob =
        try_encode_records_bin_limited(&entry.records, max_items).ok_or_else(|| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
                Some("cache entry exceeds maximum binary record count".to_string()),
            )
        })?;
    let codex_state_json = entry
        .codex_state
        .as_ref()
        .and_then(|s| serde_json::to_string(s).ok());
    let pi_state_json = entry
        .pi_state
        .as_ref()
        .and_then(|s| serde_json::to_string(s).ok());
    let ag_unit_blob = match entry.ag_unit.as_ref() {
        Some(u) => Some(try_encode_ag_unit_bin_limited(u, max_items).ok_or_else(|| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
                Some("antigravity cache unit exceeds maximum binary item count".to_string()),
            )
        })?),
        None => None,
    };
    stmt.execute(params![
        entry.key,
        entry.provider.id(),
        entry.file_size.min(i64::MAX as u64) as i64,
        entry.mtime_ms,
        entry.next_offset.min(i64::MAX as u64) as i64,
        entry.scanned_since_ms,
        entry.oversized_lines.min(i64::MAX as u64) as i64,
        entry.guard_hash.map(|v| v as i64),
        entry.fingerprint,
        codex_state_json,
        pi_state_json,
        ag_unit_blob,
        records_blob,
        entry.updated_at_ms,
    ])?;
    Ok(())
}

struct RowMeta {
    file_size: i64,
    mtime_ms: i64,
    next_offset: i64,
    scanned_since_ms: i64,
    oversized_lines: i64,
    guard_hash: Option<i64>,
    fingerprint: Option<String>,
    codex_state_json: Option<String>,
    pi_state_json: Option<String>,
    updated_at_ms: i64,
}

fn read_row_meta(row: &rusqlite::Row<'_>, base: usize) -> Option<RowMeta> {
    Some(RowMeta {
        file_size: row.get::<_, i64>(base).ok()?,
        mtime_ms: row.get::<_, i64>(base + 1).ok()?,
        next_offset: row.get::<_, i64>(base + 2).ok()?,
        scanned_since_ms: row.get::<_, i64>(base + 3).ok()?,
        oversized_lines: row.get::<_, i64>(base + 4).ok()?,
        guard_hash: row.get::<_, Option<i64>>(base + 5).ok()?,
        fingerprint: row.get::<_, Option<String>>(base + 6).ok()?,
        codex_state_json: row.get::<_, Option<String>>(base + 7).ok()?,
        pi_state_json: row.get::<_, Option<String>>(base + 8).ok()?,
        updated_at_ms: row.get::<_, i64>(base + 11).ok()?,
    })
}

enum RowDecodeOutcome {
    Clean(CachedFileEntry),
    Repaired(CachedFileEntry),
    Unrecoverable,
}

fn decode_cached_file_row(
    row: &rusqlite::Row<'_>,
    str_pool: &mut FxHashSet<Arc<str>>,
) -> RowDecodeOutcome {
    let Ok(key) = row.get::<_, String>(1) else {
        return RowDecodeOutcome::Unrecoverable;
    };
    let Ok(provider_raw) = row.get::<_, String>(2) else {
        return RowDecodeOutcome::Unrecoverable;
    };
    let Some(provider) = UsageProviderKind::from_id(&provider_raw) else {
        return RowDecodeOutcome::Unrecoverable;
    };
    let (ag_unit, ag_filtered) = match row.get_ref(12).and_then(|v| Ok(v.as_bytes_or_null()?)) {
        Ok(Some(blob)) => match decode_ag_unit_bin_filtered(blob, str_pool) {
            Some((u, f)) => (Some(u), f),
            None => return RowDecodeOutcome::Unrecoverable,
        },
        Ok(None) => (None, false),
        Err(_) => return RowDecodeOutcome::Unrecoverable,
    };
    let Ok(records_blob) = row.get_ref(13).and_then(|v| Ok(v.as_bytes()?)) else {
        return RowDecodeOutcome::Unrecoverable;
    };
    let Some((records, rec_filtered)) = decode_records_bin_filtered(records_blob, str_pool) else {
        return RowDecodeOutcome::Unrecoverable;
    };

    let Some(meta) = read_row_meta(row, 3) else {
        return RowDecodeOutcome::Repaired(CachedFileEntry {
            key,
            provider,
            file_size: 0,
            mtime_ms: 0,
            next_offset: 0,
            scanned_since_ms: i64::MAX,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit,
            records,
            updated_at_ms: 0,
        });
    };

    let codex_state = meta
        .codex_state_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<CodexScanState>(s).ok());
    let pi_state = meta
        .pi_state_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<PiScanState>(s).ok());
    let bad_codex = meta.codex_state_json.is_some() && codex_state.is_none();
    let bad_pi = meta.pi_state_json.is_some() && pi_state.is_none();
    let clamped_neg = meta.file_size < 0 || meta.next_offset < 0 || meta.oversized_lines < 0;
    let damaged = ag_filtered || rec_filtered || clamped_neg || bad_codex || bad_pi;
    if damaged {
        RowDecodeOutcome::Repaired(CachedFileEntry {
            key,
            provider,
            file_size: 0,
            mtime_ms: 0,
            next_offset: 0,
            scanned_since_ms: i64::MAX,
            oversized_lines: meta.oversized_lines.max(0) as u64,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit,
            records,
            updated_at_ms: meta.updated_at_ms,
        })
    } else {
        RowDecodeOutcome::Clean(CachedFileEntry {
            key,
            provider,
            file_size: meta.file_size as u64,
            mtime_ms: meta.mtime_ms,
            next_offset: meta.next_offset as u64,
            scanned_since_ms: meta.scanned_since_ms,
            oversized_lines: meta.oversized_lines as u64,
            guard_hash: meta.guard_hash.map(|v| v as u64),
            fingerprint: meta.fingerprint,
            codex_state,
            pi_state,
            ag_unit,
            records,
            updated_at_ms: meta.updated_at_ms,
        })
    }
}

struct LegacyTableLayout {
    has_scanned_since: bool,
    has_ag_blob: bool,
    has_ag_json: bool,
    has_records_blob: bool,
    select_sql: String,
    salvage_base_sql: String,
}

fn inspect_legacy_layout(conn: &Connection) -> rusqlite::Result<Option<LegacyTableLayout>> {
    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(cached_files)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut set = HashSet::new();
        for r in rows {
            set.insert(r?);
        }
        set
    };
    if cols.is_empty() {
        return Ok(None);
    }
    const REQUIRED_BASE_COLS: &[&str] = &[
        "key",
        "provider",
        "file_size",
        "mtime_ms",
        "next_offset",
        "guard_hash",
        "fingerprint",
        "codex_state_json",
        "pi_state_json",
        "updated_at_ms",
    ];
    if !REQUIRED_BASE_COLS.iter().all(|c| cols.contains(*c)) {
        return Ok(None);
    }
    let has_records_blob = cols.contains("records_blob");
    let has_records_json = cols.contains("records_json");
    if !has_records_blob && !has_records_json {
        return Ok(None);
    }
    let has_scanned_since = cols.contains("scanned_since_ms");
    let has_oversized_lines = cols.contains("oversized_lines");
    let has_ag_blob = cols.contains("ag_unit_blob");
    let has_ag_json = cols.contains("ag_unit_json");

    let scanned_expr = if has_scanned_since {
        "scanned_since_ms"
    } else {
        "9223372036854775807"
    };
    let oversized_expr = if has_oversized_lines {
        "oversized_lines"
    } else {
        "0"
    };
    let ag_expr = if has_ag_blob {
        "ag_unit_blob"
    } else if has_ag_json {
        "ag_unit_json"
    } else {
        "NULL"
    };
    let rec_expr = if has_records_blob {
        "records_blob"
    } else {
        "records_json"
    };
    let select_sql = format!(
        "SELECT key, provider, file_size, mtime_ms, next_offset, {scanned_expr}, {oversized_expr},
                guard_hash, fingerprint, codex_state_json, pi_state_json, {ag_expr}, {rec_expr},
                updated_at_ms
         FROM cached_files"
    );
    let salvage_base_sql = format!(
        "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, {scanned_expr}, {oversized_expr},
                guard_hash, fingerprint, codex_state_json, pi_state_json, {ag_expr}, {rec_expr},
                updated_at_ms
         FROM cached_files"
    );
    Ok(Some(LegacyTableLayout {
        has_scanned_since,
        has_ag_blob,
        has_ag_json,
        has_records_blob,
        select_sql,
        salvage_base_sql,
    }))
}

fn legacy_force_rescan(
    from_version: u32,
    has_scanned_since: bool,
    provider: UsageProviderKind,
) -> bool {
    !has_scanned_since
        || (from_version < 7 && provider == UsageProviderKind::Muse)
        || (from_version < 9
            && matches!(
                provider,
                UsageProviderKind::Codex
                    | UsageProviderKind::OpenCode
                    | UsageProviderKind::Antigravity
            ))
        || (from_version < 10
            && matches!(
                provider,
                UsageProviderKind::Codex | UsageProviderKind::OpenCode
            ))
        || (from_version < 11 && provider == UsageProviderKind::OpenCode)
}

fn migrate_legacy_streaming_in_tx(
    tx: &rusqlite::Transaction<'_>,
    from_version: u32,
    layout: &LegacyTableLayout,
) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DROP TABLE IF EXISTS cached_files_migrated;
         CREATE TABLE cached_files_migrated (
            key TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            file_size INTEGER NOT NULL,
            mtime_ms INTEGER NOT NULL,
            next_offset INTEGER NOT NULL,
            scanned_since_ms INTEGER NOT NULL DEFAULT 0,
            oversized_lines INTEGER NOT NULL DEFAULT 0,
            guard_hash INTEGER,
            fingerprint TEXT,
            codex_state_json TEXT,
            pi_state_json TEXT,
            ag_unit_blob BLOB,
            records_blob BLOB NOT NULL,
            updated_at_ms INTEGER NOT NULL
         );",
    )?;
    {
        let mut sel = tx.prepare(&layout.select_sql)?;
        let mut ins = tx.prepare(
            "INSERT INTO cached_files_migrated (
                key, provider, file_size, mtime_ms, next_offset, scanned_since_ms, oversized_lines,
                guard_hash, fingerprint, codex_state_json, pi_state_json, ag_unit_blob,
                records_blob, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?;
        let mut pool = FxHashSet::default();
        let mut rows = sel.query([])?;
        while let Some(row) = rows.next()? {
            pool.clear();
            let Ok(key) = row.get::<_, String>(0) else {
                continue;
            };
            let Ok(provider_raw) = row.get::<_, String>(1) else {
                continue;
            };
            let Some(provider) = UsageProviderKind::from_id(&provider_raw) else {
                continue;
            };

            let mut ag_filtered = false;
            let ag_blob: Option<Vec<u8>> = if layout.has_ag_blob {
                match row.get_ref(11).and_then(|v| Ok(v.as_bytes_or_null()?)) {
                    Ok(Some(b)) => match decode_ag_unit_bin_filtered(b, &mut pool) {
                        Some((unit, true)) => {
                            ag_filtered = true;
                            let Some(encoded) = try_encode_ag_unit_bin(&unit) else {
                                continue;
                            };
                            Some(encoded)
                        }
                        Some((_, false)) => Some(b.to_vec()),
                        None => continue,
                    },
                    Ok(None) => None,
                    Err(_) => continue,
                }
            } else if layout.has_ag_json {
                match row.get::<_, Option<String>>(11) {
                    Ok(Some(s)) => match serde_json::from_str::<LegacyAgUnit>(&s) {
                        Ok(legacy) => {
                            let Some(encoded) = try_encode_ag_unit_bin(&legacy.into()) else {
                                continue;
                            };
                            Some(encoded)
                        }
                        Err(_) => continue,
                    },
                    Ok(None) => None,
                    Err(_) => continue,
                }
            } else {
                None
            };

            let mut rec_filtered = false;
            let rec_blob: Vec<u8> = if layout.has_records_blob {
                match row.get_ref(12).and_then(|v| Ok(v.as_bytes()?)) {
                    Ok(b) => match decode_records_bin_filtered(b, &mut pool) {
                        Some((recs, true)) => {
                            rec_filtered = true;
                            let Some(encoded) = try_encode_records_bin(&recs) else {
                                continue;
                            };
                            encoded
                        }
                        Some((_, false)) => b.to_vec(),
                        None => continue,
                    },
                    Err(_) => continue,
                }
            } else {
                let Ok(raw_json) = row.get::<_, String>(12) else {
                    continue;
                };
                match serde_json::from_str::<Vec<LegacyUsageRecord>>(&raw_json) {
                    Ok(legacy) => {
                        let raw_len = legacy.len();
                        let converted: Vec<UsageRecord> = legacy
                            .into_iter()
                            .filter_map(LegacyUsageRecord::into_valid)
                            .collect();
                        rec_filtered = converted.len() < raw_len;
                        let Some(encoded) = try_encode_records_bin(&converted) else {
                            continue;
                        };
                        encoded
                    }
                    Err(_) => continue,
                }
            };

            let meta = match read_row_meta(row, 2) {
                Some(mut m) => {
                    if legacy_force_rescan(from_version, layout.has_scanned_since, provider) {
                        m.scanned_since_ms = i64::MAX;
                    }
                    if from_version < 10 && provider == UsageProviderKind::Codex {
                        m.codex_state_json = None;
                    }
                    let bad_codex = m
                        .codex_state_json
                        .as_deref()
                        .is_some_and(|s| serde_json::from_str::<CodexScanState>(s).is_err());
                    let bad_pi = m
                        .pi_state_json
                        .as_deref()
                        .is_some_and(|s| serde_json::from_str::<PiScanState>(s).is_err());
                    let neg_scalar = m.file_size < 0 || m.next_offset < 0 || m.oversized_lines < 0;
                    if ag_filtered || rec_filtered || neg_scalar || bad_codex || bad_pi {
                        m.file_size = 0;
                        m.mtime_ms = 0;
                        m.next_offset = 0;
                        m.scanned_since_ms = i64::MAX;
                        m.guard_hash = None;
                        m.fingerprint = None;
                        m.codex_state_json = None;
                        m.pi_state_json = None;
                    }
                    m.file_size = m.file_size.max(0);
                    m.next_offset = m.next_offset.max(0);
                    m.oversized_lines = m.oversized_lines.max(0);
                    m
                }
                None => RowMeta {
                    file_size: 0,
                    mtime_ms: 0,
                    next_offset: 0,
                    scanned_since_ms: i64::MAX,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: None,
                    codex_state_json: None,
                    pi_state_json: None,
                    updated_at_ms: 0,
                },
            };

            ins.execute(params![
                key,
                provider_raw,
                meta.file_size,
                meta.mtime_ms,
                meta.next_offset,
                meta.scanned_since_ms,
                meta.oversized_lines,
                meta.guard_hash,
                meta.fingerprint,
                meta.codex_state_json,
                meta.pi_state_json,
                ag_blob,
                rec_blob,
                meta.updated_at_ms,
            ])?;
        }
    }
    tx.execute_batch(&format!(
        "DROP TABLE cached_files;
         ALTER TABLE cached_files_migrated RENAME TO cached_files;
         PRAGMA user_version = {CACHE_SCHEMA_VERSION};"
    ))
}

fn decode_legacy_salvage_row(
    row: &rusqlite::Row<'_>,
    from_version: u32,
    layout: &LegacyTableLayout,
    pool: &mut FxHashSet<Arc<str>>,
) -> Option<CachedFileEntry> {
    let key = row.get::<_, String>(1).ok()?;
    let provider_raw = row.get::<_, String>(2).ok()?;
    let provider = UsageProviderKind::from_id(&provider_raw)?;
    let mut ag_filtered = false;
    let ag_unit = if layout.has_ag_blob {
        match row.get_ref(12).and_then(|v| Ok(v.as_bytes_or_null()?)) {
            Ok(Some(b)) => {
                let (u, f) = decode_ag_unit_bin_filtered(b, pool)?;
                ag_filtered = f;
                Some(u)
            }
            Ok(None) => None,
            Err(_) => return None,
        }
    } else if layout.has_ag_json {
        match row.get::<_, Option<String>>(12) {
            Ok(Some(s)) => Some(serde_json::from_str::<LegacyAgUnit>(&s).ok()?.into()),
            Ok(None) => None,
            Err(_) => return None,
        }
    } else {
        None
    };
    let (records, rec_filtered) = if layout.has_records_blob {
        let b = row.get_ref(13).and_then(|v| Ok(v.as_bytes()?)).ok()?;
        decode_records_bin_filtered(b, pool)?
    } else {
        let raw_json = row.get::<_, String>(13).ok()?;
        let legacy = serde_json::from_str::<Vec<LegacyUsageRecord>>(&raw_json).ok()?;
        let raw_len = legacy.len();
        let converted: Vec<UsageRecord> = legacy
            .into_iter()
            .filter_map(LegacyUsageRecord::into_valid)
            .collect();
        let filtered = converted.len() < raw_len;
        (converted, filtered)
    };
    let meta = match read_row_meta(row, 3) {
        Some(mut m) => {
            if legacy_force_rescan(from_version, layout.has_scanned_since, provider) {
                m.scanned_since_ms = i64::MAX;
            }
            if from_version < 10 && provider == UsageProviderKind::Codex {
                m.codex_state_json = None;
            }
            m
        }
        None => RowMeta {
            file_size: 0,
            mtime_ms: 0,
            next_offset: 0,
            scanned_since_ms: i64::MAX,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state_json: None,
            pi_state_json: None,
            updated_at_ms: 0,
        },
    };
    let codex_state = meta
        .codex_state_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<CodexScanState>(s).ok());
    let pi_state = meta
        .pi_state_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<PiScanState>(s).ok());
    let bad_codex = meta.codex_state_json.is_some() && codex_state.is_none();
    let bad_pi = meta.pi_state_json.is_some() && pi_state.is_none();
    let neg_scalar = meta.file_size < 0 || meta.next_offset < 0 || meta.oversized_lines < 0;
    if ag_filtered || rec_filtered || neg_scalar || bad_codex || bad_pi {
        Some(CachedFileEntry {
            key,
            provider,
            file_size: 0,
            mtime_ms: 0,
            next_offset: 0,
            scanned_since_ms: i64::MAX,
            oversized_lines: meta.oversized_lines.max(0) as u64,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit,
            records,
            updated_at_ms: meta.updated_at_ms,
        })
    } else {
        Some(CachedFileEntry {
            key,
            provider,
            file_size: meta.file_size as u64,
            mtime_ms: meta.mtime_ms,
            next_offset: meta.next_offset as u64,
            scanned_since_ms: meta.scanned_since_ms,
            oversized_lines: meta.oversized_lines as u64,
            guard_hash: meta.guard_hash.map(|v| v as u64),
            fingerprint: meta.fingerprint,
            codex_state,
            pi_state,
            ag_unit,
            records,
            updated_at_ms: meta.updated_at_ms,
        })
    }
}

fn salvage_legacy_entries(
    conn: &Connection,
    from_version: u32,
    layout: &LegacyTableLayout,
) -> Vec<CachedFileEntry> {
    let mut salvaged = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut pool = FxHashSet::default();
    let mut last_asc_rowid: Option<i64> = None;
    let mut last_desc_rowid: Option<i64> = None;
    let mut hit_corrupt = false;

    let asc_sql = format!("{} ORDER BY rowid ASC", layout.salvage_base_sql);
    if let Ok(mut sel) = conn.prepare(&asc_sql)
        && let Ok(mut rows) = sel.query([])
    {
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    if let Ok(rowid) = row.get::<_, i64>(0) {
                        last_asc_rowid = Some(rowid);
                    }
                    if let Some(entry) =
                        decode_legacy_salvage_row(row, from_version, layout, &mut pool)
                        && seen_keys.insert(entry.key.clone())
                    {
                        salvaged.push(entry);
                    }
                }
                Ok(None) => break,
                Err(err) if is_corrupt_sqlite_error(&err) => {
                    hit_corrupt = true;
                    break;
                }
                Err(_) => break,
            }
        }
    } else {
        hit_corrupt = true;
    }

    if !hit_corrupt {
        return salvaged;
    }

    let desc_sql = format!("{} ORDER BY rowid DESC", layout.salvage_base_sql);
    if let Ok(mut sel) = conn.prepare(&desc_sql)
        && let Ok(mut rows) = sel.query([])
    {
        while let Ok(Some(row)) = rows.next() {
            let Ok(rowid) = row.get::<_, i64>(0) else {
                continue;
            };
            if last_asc_rowid.is_some_and(|a| rowid <= a) {
                break;
            }
            last_desc_rowid = Some(rowid);
            if let Some(entry) = decode_legacy_salvage_row(row, from_version, layout, &mut pool)
                && seen_keys.insert(entry.key.clone())
            {
                salvaged.push(entry);
            }
        }
    }

    let probe_sql = format!("{} WHERE rowid = ?1", layout.salvage_base_sql);
    if let Ok(mut probe) = conn.prepare(&probe_sql) {
        let mut try_probe = |rid: i64| -> Option<bool> {
            let mut rows = probe.query(params![rid]).ok()?;
            match rows.next() {
                Ok(Some(row)) => {
                    if let Some(entry) =
                        decode_legacy_salvage_row(row, from_version, layout, &mut pool)
                        && seen_keys.insert(entry.key.clone())
                    {
                        salvaged.push(entry);
                    }
                    Some(true)
                }
                Ok(None) => Some(false),
                Err(_) => None,
            }
        };
        match (last_asc_rowid, last_desc_rowid) {
            (Some(a), Some(d)) if a.saturating_add(1) < d => {
                let end = d
                    .saturating_sub(1)
                    .min(a.saturating_add(MAX_CORRUPT_ROWID_PROBES));
                for rid in a.saturating_add(1)..=end {
                    let _ = try_probe(rid);
                }
            }
            (None, Some(d)) if d > 1 => {
                let start = 1i64.max(d.saturating_sub(MAX_CORRUPT_ROWID_PROBES));
                for rid in (start..d).rev() {
                    let _ = try_probe(rid);
                }
            }
            (Some(a), None) => {
                let mut consecutive_missing = 0u32;
                let end = a.saturating_add(4096);
                for rid in a.saturating_add(1)..=end {
                    match try_probe(rid) {
                        Some(false) => {
                            consecutive_missing += 1;
                            if consecutive_missing >= 256 {
                                break;
                            }
                        }
                        Some(true) | None => consecutive_missing = 0,
                    }
                }
            }
            _ => {}
        }
    }

    salvaged
}

fn prune_old_version_backups(path: &Path, keep_name: &str) {
    let (Some(parent), Some(base_name)) =
        (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let prefix = format!("{base_name}.v");
    let Ok(rd) = fs::read_dir(parent) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == keep_name {
            continue;
        }
        if let Some(mid) = name_str
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix("-backup"))
            && !mid.is_empty()
            && mid.bytes().all(|b| b.is_ascii_digit())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn backup_before_schema_migration(
    path: &Path,
    conn: &Connection,
    from_version: u32,
) -> rusqlite::Result<()> {
    static BACKUP_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dst = sqlite_sidecar_path(path, &format!(".v{from_version}-backup"));
    if dst.exists() {
        if let Some(keep) = dst.file_name().and_then(|n| n.to_str()) {
            prune_old_version_backups(path, keep);
        }
        return Ok(());
    }
    let seq = BACKUP_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = sqlite_sidecar_path(&dst, &format!(".{}.{seq}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let tmp_str = tmp.to_string_lossy().into_owned();
    if let Err(err) = conn.execute("VACUUM INTO ?1", params![tmp_str]) {
        let _ = fs::remove_file(&tmp);
        if is_corrupt_sqlite_error(&err) {
            return Ok(());
        }
        return Err(err);
    }
    let synced = fs::OpenOptions::new()
        .read(true)
        .open(&tmp)
        .and_then(|f| f.sync_all())
        .and_then(|()| match fs::hard_link(&tmp, &dst) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&tmp);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                if dst.exists() {
                    let _ = fs::remove_file(&tmp);
                    Ok(())
                } else {
                    fs::rename(&tmp, &dst)
                }
            }
            Err(e) => Err(e),
        });
    if let Err(e) = synced {
        let _ = fs::remove_file(&tmp);
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
            Some(format!("failed to finalize pre-migration backup: {e}")),
        ));
    }
    if let Err(e) = sync_parent_dir(path) {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
            Some(format!("failed to sync pre-migration backup dir: {e}")),
        ));
    }
    if let Some(keep) = dst.file_name().and_then(|n| n.to_str()) {
        prune_old_version_backups(path, keep);
    }
    Ok(())
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

const MAX_CORRUPT_CACHE_BACKUPS: usize = 2;

fn parse_corrupt_backup_order(stem: &str, prefix: &str, paths: &[PathBuf]) -> (u64, u64) {
    if let Some(rest) = stem.strip_prefix(prefix) {
        let mut parts = rest.split('-');
        if let Some(ts) = parts.next().and_then(|s| s.parse::<u64>().ok()) {
            let seq = parts
                .next_back()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            return (ts, seq);
        }
    }
    let mtime = paths
        .iter()
        .filter_map(|p| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
        })
        .max()
        .unwrap_or(0);
    (mtime, 0)
}

fn prune_old_corrupt_sqlite_backups(path: &Path, keep_stem: Option<&str>) {
    let (Some(parent), Some(base_name)) =
        (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let prefix = format!("{base_name}.corrupt-");
    let mut groups: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let Ok(rd) = fs::read_dir(parent) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix) {
            continue;
        }
        let stem = name_str
            .strip_suffix("-wal")
            .or_else(|| name_str.strip_suffix("-shm"))
            .or_else(|| name_str.strip_suffix("-journal"))
            .unwrap_or(name_str)
            .to_string();
        groups.entry(stem).or_default().push(entry.path());
    }
    if groups.len() <= MAX_CORRUPT_CACHE_BACKUPS {
        return;
    }
    let mut ordered: Vec<(u64, u64, String)> = groups
        .iter()
        .map(|(stem, paths)| {
            let (ts, seq) = parse_corrupt_backup_order(stem, &prefix, paths);
            (ts, seq, stem.clone())
        })
        .collect();
    ordered.sort();
    let mut to_drop = ordered.len().saturating_sub(MAX_CORRUPT_CACHE_BACKUPS);
    for (_, _, old_key) in ordered {
        if to_drop == 0 {
            break;
        }
        if keep_stem == Some(old_key.as_str()) {
            continue;
        }
        if let Some(paths) = groups.remove(&old_key) {
            for p in paths {
                let _ = fs::remove_file(p);
            }
        }
        to_drop -= 1;
    }
}

fn acquire_recovery_lock(path: &Path, exclusive: bool) -> std::io::Result<fs::File> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let lock_path = sqlite_sidecar_path(path, ".recovery.lock");
    let file = if exclusive {
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?
    } else {
        fs::OpenOptions::new()
            .read(true)
            .open(&lock_path)
            .or_else(|_| {
                fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&lock_path)
            })?
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let res = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match res {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "timed out waiting for cache recovery lock",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn portable_file_signature(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    let len = meta.len();
    let mtime = super::transcript::file_mtime_ms(&meta);
    let mut hash = 0xcbf29ce484222325u64;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    Some(format!("p:{len}:{mtime}:{hash:016x}"))
}

fn staged_file_identity(path: &Path) -> String {
    match file_identity(path) {
        Some((dev, ino)) => format!("u:{dev}:{ino}"),
        None => portable_file_signature(path).unwrap_or_default(),
    }
}

fn parse_file_identity(raw: &str) -> Option<(u64, u64)> {
    let body = raw.trim().strip_prefix("u:").unwrap_or(raw.trim());
    let (d, i) = body.split_once(':')?;
    Some((d.parse().ok()?, i.parse().ok()?))
}

fn staged_id_matches(path: &Path, expected: &str) -> bool {
    let trimmed = expected.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(expected_unix) = parse_file_identity(trimmed) {
        return file_identity(path) == Some(expected_unix);
    }
    if trimmed.starts_with("p:") {
        return portable_file_signature(path).as_deref() == Some(trimmed);
    }
    false
}

fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    fs::File::open(parent)?.sync_all()
}

fn remove_sqlite_sidecars(path: &Path) -> bool {
    let mut all_ok = true;
    for suffix in ["-journal", "-wal", "-shm"] {
        let p = sqlite_sidecar_path(path, suffix);
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => all_ok = false,
        }
    }
    all_ok
}

fn recovery_pending_marker_path(path: &Path) -> PathBuf {
    sqlite_sidecar_path(path, ".recovery-pending")
}

fn remove_marker_and_sync(path: &Path, marker: &Path) -> std::io::Result<()> {
    match fs::remove_file(marker) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    sync_parent_dir(path)
}

fn finalize_interrupted_recovery_locked(path: &Path) {
    let marker = recovery_pending_marker_path(path);
    let Ok(raw) = fs::read_to_string(&marker) else {
        return;
    };
    let Some(parent) = path.parent() else {
        let _ = fs::remove_file(&marker);
        return;
    };
    let mut lines = raw.lines();
    let staged_name = lines.next().unwrap_or("").trim();
    let backup_name = lines.next().unwrap_or("").trim();
    let staged_id = lines.next().unwrap_or("").trim();
    let staged_path = (!staged_name.is_empty()).then(|| parent.join(staged_name));
    let backup_base = (!backup_name.is_empty()).then(|| parent.join(backup_name));

    if let Some(ref staged) = staged_path
        && staged.exists()
    {
        if fs::rename(staged, path).is_ok() {
            let sidecars_ok = remove_sqlite_sidecars(path);
            let synced = sync_parent_dir(path).is_ok();
            for suffix in ["-wal", "-shm", "-journal"] {
                let _ = fs::remove_file(sqlite_sidecar_path(staged, suffix));
            }
            if sidecars_ok && synced && remove_marker_and_sync(path, &marker).is_ok() {
                if !backup_name.is_empty() {
                    prune_old_corrupt_sqlite_backups(path, Some(backup_name));
                }
                prune_stale_temp_files_locked(path);
            }
        }
        return;
    }

    if path.exists() {
        if staged_id_matches(path, staged_id) {
            let sidecars_ok = remove_sqlite_sidecars(path);
            let synced = sync_parent_dir(path).is_ok();
            if !sidecars_ok || !synced {
                return;
            }
            if remove_marker_and_sync(path, &marker).is_ok() {
                if !backup_name.is_empty() {
                    prune_old_corrupt_sqlite_backups(path, Some(backup_name));
                }
                prune_stale_temp_files_locked(path);
            }
            return;
        }
        let _ = remove_marker_and_sync(path, &marker);
        return;
    }

    if let Some(ref bak) = backup_base
        && bak.exists()
    {
        let mut all_restored = true;
        for suffix in ["-wal", "-shm", "-journal"] {
            let src = sqlite_sidecar_path(bak, suffix);
            let dst = sqlite_sidecar_path(path, suffix);
            match src.try_exists() {
                Ok(false) => match fs::remove_file(&dst) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        all_restored = false;
                        break;
                    }
                },
                Err(_) => {
                    all_restored = false;
                    break;
                }
                Ok(true) => {
                    let restored = fs::copy(&src, &dst).and_then(|_| {
                        fs::OpenOptions::new()
                            .read(true)
                            .open(&dst)
                            .and_then(|f| f.sync_all())
                    });
                    if restored.is_err() {
                        all_restored = false;
                        break;
                    }
                }
            }
        }
        if all_restored {
            let restore_tmp =
                sqlite_sidecar_path(path, &format!(".restore.{}.tmp", std::process::id()));
            let main_restored = fs::copy(bak, &restore_tmp)
                .and_then(|_| {
                    fs::OpenOptions::new()
                        .read(true)
                        .open(&restore_tmp)
                        .and_then(|f| f.sync_all())
                })
                .and_then(|()| fs::rename(&restore_tmp, path));
            if main_restored.is_err() {
                let _ = fs::remove_file(&restore_tmp);
                all_restored = false;
            }
        }
        if !all_restored || sync_parent_dir(path).is_err() {
            return;
        }
    }
    let _ = remove_marker_and_sync(path, &marker);
}

fn finalize_interrupted_recovery(path: &Path) {
    if !recovery_pending_marker_path(path).exists() {
        return;
    }
    if let Ok(_lock) = acquire_recovery_lock(path, true) {
        finalize_interrupted_recovery_locked(path);
    }
}

fn prune_stale_temp_files_locked(path: &Path) {
    if recovery_pending_marker_path(path).exists() {
        return;
    }
    let (Some(parent), Some(base_name)) =
        (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let rebuild_prefix = format!("{base_name}.rebuild-");
    let restore_prefix = format!("{base_name}.restore.");
    let vbak_prefix = format!("{base_name}.v");
    let marker_tmp_prefix = format!("{base_name}.recovery-pending.");
    let Ok(rd) = fs::read_dir(parent) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let is_rebuild_tmp = name_str.starts_with(&rebuild_prefix)
            && (name_str.ends_with(".tmp")
                || name_str.ends_with(".tmp-wal")
                || name_str.ends_with(".tmp-shm")
                || name_str.ends_with(".tmp-journal"));
        let is_restore_tmp = name_str.starts_with(&restore_prefix) && name_str.ends_with(".tmp");
        let is_vbak_tmp = name_str.starts_with(&vbak_prefix)
            && name_str.contains("-backup.")
            && name_str.ends_with(".tmp");
        let is_marker_tmp = name_str.starts_with(&marker_tmp_prefix) && name_str.ends_with(".tmp");
        if is_rebuild_tmp || is_restore_tmp || is_vbak_tmp || is_marker_tmp {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn backup_and_replace_sqlite_files(path: &Path, staged_path: &Path) -> std::io::Result<()> {
    static BACKUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ts = chrono::Utc::now().timestamp_millis();
    let seq = BACKUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let backup_base = sqlite_sidecar_path(
        path,
        &format!(".corrupt-{ts:016}-{}-{seq:04}", std::process::id()),
    );
    let mut backed_up: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let src = if suffix.is_empty() {
            path.to_path_buf()
        } else {
            sqlite_sidecar_path(path, suffix)
        };
        let meta = match fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                for (_, dst, _) in backed_up.into_iter().rev() {
                    let _ = fs::remove_file(&dst);
                }
                return Err(e);
            }
        };
        if meta.is_dir() {
            for (_, dst, _) in backed_up.into_iter().rev() {
                let _ = fs::remove_file(&dst);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cache path is a directory",
            ));
        }
        let dst = if suffix.is_empty() {
            backup_base.clone()
        } else {
            sqlite_sidecar_path(&backup_base, suffix)
        };
        let copy_res = fs::copy(&src, &dst).and_then(|_| {
            fs::OpenOptions::new()
                .read(true)
                .open(&dst)
                .and_then(|f| f.sync_all())
        });
        if let Err(e) = copy_res {
            let _ = fs::remove_file(&dst);
            for (_, prev_dst, _) in backed_up.into_iter().rev() {
                let _ = fs::remove_file(&prev_dst);
            }
            return Err(e);
        }
        backed_up.push((src, dst, !suffix.is_empty()));
    }

    let marker = recovery_pending_marker_path(path);
    let marker_tmp = sqlite_sidecar_path(&marker, &format!(".{}.tmp", std::process::id()));
    let staged_name = staged_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let backup_name = backup_base
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let staged_id = staged_file_identity(staged_path);
    let marker_written = fs::File::create(&marker_tmp)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "{staged_name}")?;
            writeln!(f, "{backup_name}")?;
            writeln!(f, "{staged_id}")?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&marker_tmp, &marker));
    if let Err(e) = marker_written {
        let _ = fs::remove_file(&marker_tmp);
        for (_, bak, _) in backed_up.into_iter().rev() {
            let _ = fs::remove_file(&bak);
        }
        return Err(e);
    }
    if let Err(e) = sync_parent_dir(path) {
        let _ = fs::remove_file(&marker);
        for (_, bak, _) in backed_up.into_iter().rev() {
            let _ = fs::remove_file(&bak);
        }
        return Err(e);
    }

    if let Err(e) = fs::rename(staged_path, path) {
        let _ = fs::remove_file(&marker);
        for (_, bak, _) in backed_up.into_iter().rev() {
            let _ = fs::remove_file(&bak);
        }
        return Err(e);
    }

    let sidecars_ok = remove_sqlite_sidecars(path);
    let synced = sync_parent_dir(path).is_ok();
    if !sidecars_ok || !synced {
        return Err(std::io::Error::other(
            "failed to clear old sqlite sidecars after replacement",
        ));
    }
    remove_marker_and_sync(path, &marker)?;
    if !backed_up.is_empty() {
        let keep_stem = backup_base.file_name().and_then(|n| n.to_str());
        prune_old_corrupt_sqlite_backups(path, keep_stem);
    }
    Ok(())
}

impl UsageSqlCache {
    fn conn(&self) -> &Connection {
        self.conn.as_ref().expect("cache connection open")
    }

    fn conn_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("cache connection open")
    }

    fn acquire_shared_op_lock(&self) -> rusqlite::Result<fs::File> {
        let lock = acquire_recovery_lock(&self.path, false).map_err(|e| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some(format!("failed to acquire cache recovery lock: {e}")),
            )
        })?;
        if !self.matches_path_identity(&self.path)
            || recovery_pending_marker_path(&self.path).exists()
        {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY_DBMOVED),
                Some("cache database file was replaced or recovery is pending".to_string()),
            ));
        }
        Ok(lock)
    }

    pub fn peer_wrote_since_last_sync(&self) -> rusqlite::Result<bool> {
        let _shared_lock = self.acquire_shared_op_lock()?;
        let ver = read_data_version(self.conn());
        Ok(ver.is_some() && ver != self.last_data_version)
    }

    pub fn matches_path_identity(&self, path: &Path) -> bool {
        match self.opened_file_id {
            Some(expected) => file_identity(path) == Some(expected),
            None => true,
        }
    }

    fn salvage_existing_db_readonly_unlocked(path: &Path) -> Vec<CachedFileEntry> {
        let Ok(conn) = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return Vec::new();
        };
        enable_persist_wal(&conn);
        let _ = conn.busy_timeout(Duration::from_millis(200));
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .optional()
            .ok()
            .flatten()
            .unwrap_or(0);
        if version == CACHE_SCHEMA_VERSION {
            let tmp = Self {
                path: path.to_path_buf(),
                conn: Some(conn),
                opened_file_id: None,
                last_data_version: None,
                lock_on_drop: false,
            };
            return tmp
                .load_all_entries_inner_unlocked()
                .map(|(m, _, _, _, _)| m.into_values().collect())
                .unwrap_or_default();
        }
        if (3..CACHE_SCHEMA_VERSION).contains(&version)
            && let Ok(Some(layout)) = inspect_legacy_layout(&conn)
        {
            return salvage_legacy_entries(&conn, version, &layout);
        }
        Vec::new()
    }

    fn check_existing_db_health_unlocked(path: &Path) -> HealthCheckOutcome {
        if !path.exists() {
            return HealthCheckOutcome::ConfirmedCorrupt(Vec::new());
        }
        match Self::open_at_unlocked(path) {
            Ok(mut cache) => {
                cache.lock_on_drop = false;
                match cache
                    .conn()
                    .query_row("PRAGMA integrity_check(1)", [], |r| r.get::<_, String>(0))
                {
                    Ok(check) if check.eq_ignore_ascii_case("ok") => {
                        cache.lock_on_drop = true;
                        HealthCheckOutcome::Healthy(cache)
                    }
                    Ok(_) => {
                        let salvaged = cache
                            .load_all_entries_inner_unlocked()
                            .map(|(m, _, _, _, _)| m.into_values().collect())
                            .unwrap_or_default();
                        drop(cache);
                        HealthCheckOutcome::ConfirmedCorrupt(salvaged)
                    }
                    Err(err) if is_corrupt_sqlite_error(&err) => {
                        let salvaged = cache
                            .load_all_entries_inner_unlocked()
                            .map(|(m, _, _, _, _)| m.into_values().collect())
                            .unwrap_or_default();
                        drop(cache);
                        HealthCheckOutcome::ConfirmedCorrupt(salvaged)
                    }
                    Err(_) => {
                        drop(cache);
                        HealthCheckOutcome::Defer
                    }
                }
            }
            Err((err, mut salvaged)) if is_corrupt_sqlite_error(&err) => {
                if salvaged.is_empty() {
                    salvaged = Self::salvage_existing_db_readonly_unlocked(path);
                }
                HealthCheckOutcome::ConfirmedCorrupt(salvaged)
            }
            Err(_) => HealthCheckOutcome::Defer,
        }
    }

    pub fn open_with_recovery_salvaged(path: &Path) -> rusqlite::Result<OpenRecoveryOutcome> {
        match Self::open_at_inner(path) {
            Ok(cache) => Ok(OpenRecoveryOutcome::Opened(cache)),
            Err((err, salvaged)) if is_corrupt_sqlite_error(&err) => {
                let empty_dirty = HashSet::new();
                let empty_revs = HashMap::new();
                match Self::reset_and_open_with_entries_checked(
                    path,
                    &salvaged,
                    &empty_dirty,
                    &empty_revs,
                    true,
                ) {
                    RecoveryOutcome::Published(rebuilt, merged, oversized) => {
                        if oversized.is_empty() {
                            Ok(OpenRecoveryOutcome::Opened(rebuilt))
                        } else {
                            let over_set: HashSet<&str> =
                                oversized.iter().map(String::as_str).collect();
                            let unpersisted: Vec<CachedFileEntry> = merged
                                .into_iter()
                                .filter(|e| over_set.contains(e.key.as_str()))
                                .collect();
                            Ok(OpenRecoveryOutcome::OpenedWithOversized(
                                rebuilt,
                                unpersisted,
                                oversized,
                            ))
                        }
                    }
                    RecoveryOutcome::ReopenedHealthy(rebuilt) => {
                        Ok(OpenRecoveryOutcome::Opened(rebuilt))
                    }
                    RecoveryOutcome::PublishedReopenFailed => Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("rebuilt cache published but could not be reopened".to_string()),
                    )),
                    RecoveryOutcome::Failed => {
                        if !salvaged.is_empty() {
                            Ok(OpenRecoveryOutcome::FailedWithSalvaged(salvaged))
                        } else {
                            Err(err)
                        }
                    }
                }
            }
            Err((err, _)) => Err(err),
        }
    }

    #[cfg(test)]
    fn open_with_recovery(path: &Path) -> rusqlite::Result<Self> {
        match Self::open_with_recovery_salvaged(path)? {
            OpenRecoveryOutcome::Opened(cache)
            | OpenRecoveryOutcome::OpenedWithOversized(cache, _, _) => Ok(cache),
            OpenRecoveryOutcome::FailedWithSalvaged(_) => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                Some("failed to persist salvaged cache entries".to_string()),
            )),
        }
    }

    #[cfg(test)]
    fn reset_and_open(path: &Path) -> rusqlite::Result<Self> {
        Self::reset_and_open_with_entries(path, &[])
    }

    #[cfg(test)]
    fn reset_and_open_with_entries(
        path: &Path,
        entries: &[CachedFileEntry],
    ) -> rusqlite::Result<Self> {
        let empty_dirty = HashSet::new();
        let empty_revs = HashMap::new();
        match Self::reset_and_open_with_entries_checked(
            path,
            entries,
            &empty_dirty,
            &empty_revs,
            false,
        ) {
            RecoveryOutcome::Published(cache, _, _) | RecoveryOutcome::ReopenedHealthy(cache) => {
                Ok(cache)
            }
            RecoveryOutcome::PublishedReopenFailed | RecoveryOutcome::Failed => {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                    Some("failed to reset and open cache".to_string()),
                ))
            }
        }
    }

    pub fn reset_and_open_with_entries_checked(
        path: &Path,
        entries: &[CachedFileEntry],
        dirty_keys: &HashSet<String>,
        known_disk_revs: &HashMap<String, Option<CacheRowRev>>,
        require_still_corrupt: bool,
    ) -> RecoveryOutcome {
        let empty_deletes = HashMap::new();
        Self::reset_and_open_with_entries_checked_limited(
            path,
            entries,
            dirty_keys,
            known_disk_revs,
            &empty_deletes,
            require_still_corrupt,
            MAX_DECODE_ITEMS,
        )
    }

    pub fn reset_and_open_with_entries_checked_with_deletes(
        path: &Path,
        entries: &[CachedFileEntry],
        dirty_keys: &HashSet<String>,
        known_disk_revs: &HashMap<String, Option<CacheRowRev>>,
        pending_delete_keys: &HashMap<String, Option<CacheRowRev>>,
        require_still_corrupt: bool,
    ) -> RecoveryOutcome {
        Self::reset_and_open_with_entries_checked_limited(
            path,
            entries,
            dirty_keys,
            known_disk_revs,
            pending_delete_keys,
            require_still_corrupt,
            MAX_DECODE_ITEMS,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn reset_and_open_with_entries_checked_limited(
        path: &Path,
        entries: &[CachedFileEntry],
        dirty_keys: &HashSet<String>,
        known_disk_revs: &HashMap<String, Option<CacheRowRev>>,
        pending_delete_keys: &HashMap<String, Option<CacheRowRev>>,
        require_still_corrupt: bool,
        max_items: usize,
    ) -> RecoveryOutcome {
        static REBUILD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Ok(_lock) = acquire_recovery_lock(path, true) else {
            return RecoveryOutcome::Failed;
        };
        finalize_interrupted_recovery_locked(path);
        if recovery_pending_marker_path(path).exists() {
            return RecoveryOutcome::Failed;
        }
        prune_stale_temp_files_locked(path);

        let disk_salvaged = if require_still_corrupt {
            match Self::check_existing_db_health_unlocked(path) {
                HealthCheckOutcome::Healthy(healthy) => {
                    return RecoveryOutcome::ReopenedHealthy(healthy);
                }
                HealthCheckOutcome::Defer => return RecoveryOutcome::Failed,
                HealthCheckOutcome::ConfirmedCorrupt(salvaged) => salvaged,
            }
        } else {
            Vec::new()
        };

        let mut merged_map: HashMap<String, CachedFileEntry> =
            HashMap::with_capacity(entries.len() + disk_salvaged.len());
        for entry in entries {
            merged_map.insert(entry.key.clone(), entry.clone());
        }
        for salv in disk_salvaged {
            let salv_rev = salv.row_rev();
            match merged_map.entry(salv.key.clone()) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    if pending_delete_keys.get(&salv.key) != Some(&Some(salv_rev)) {
                        slot.insert(salv);
                    }
                }
                std::collections::hash_map::Entry::Occupied(mut slot) => {
                    let peer_changed =
                        known_disk_revs.get(&salv.key).and_then(|v| v.as_ref()) != Some(&salv_rev);
                    if !dirty_keys.contains(&salv.key) || peer_changed {
                        match compare_peer_conflict(salv.provider.id(), &salv_rev, slot.get()) {
                            PeerConflictDecision::DiskWins => {
                                slot.insert(salv);
                            }
                            PeerConflictDecision::Defer => {
                                let source_exists = Path::new(&salv.key).exists();
                                let prefix_ok = source_exists
                                    && slot.get().next_offset > 0
                                    && slot.get().next_offset <= MAX_RECOVERY_PREFIX_VERIFY_BYTES
                                    && slot.get().next_offset <= salv.next_offset
                                    && super::transcript::verify_prefix_guard(
                                        Path::new(&salv.key),
                                        slot.get().next_offset,
                                        slot.get().guard_hash,
                                    );
                                if can_safely_merge_older_history(
                                    slot.get(),
                                    &salv,
                                    source_exists,
                                    prefix_ok,
                                ) {
                                    let merged = merge_deferred_peer_entries(
                                        salv,
                                        slot.get(),
                                        source_exists,
                                        None,
                                    );
                                    slot.insert(merged);
                                } else {
                                    slot.insert(salv);
                                }
                            }
                            PeerConflictDecision::MergeLocalOverDisk => {
                                let source_exists = Path::new(&salv.key).exists();
                                let prefix_ok = source_exists
                                    && salv.next_offset > 0
                                    && salv.next_offset <= MAX_RECOVERY_PREFIX_VERIFY_BYTES
                                    && salv.next_offset <= slot.get().next_offset
                                    && super::transcript::verify_prefix_guard(
                                        Path::new(&salv.key),
                                        salv.next_offset,
                                        salv.guard_hash,
                                    );
                                if can_safely_merge_older_history(
                                    &salv,
                                    slot.get(),
                                    source_exists,
                                    prefix_ok,
                                ) {
                                    let merged = merge_deferred_peer_entries(
                                        slot.get().clone(),
                                        &salv,
                                        source_exists,
                                        None,
                                    );
                                    slot.insert(merged);
                                }
                            }
                            PeerConflictDecision::LocalWins => {}
                        }
                    }
                }
            }
        }
        let merged: Vec<CachedFileEntry> = merged_map.into_values().collect();

        let seq = REBUILD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staged_path = sqlite_sidecar_path(
            path,
            &format!(".rebuild-{}-{seq:04}.tmp", std::process::id()),
        );
        let cleanup_staged = |p: &Path| {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let target = if suffix.is_empty() {
                    p.to_path_buf()
                } else {
                    sqlite_sidecar_path(p, suffix)
                };
                let _ = fs::remove_file(target);
            }
        };
        cleanup_staged(&staged_path);

        let mut oversized_keys: Vec<String> = Vec::new();
        let stage_res = (|| -> rusqlite::Result<()> {
            let mut staged = Self::open_at_unlocked(&staged_path).map_err(|(e, _)| e)?;
            staged.lock_on_drop = false;
            {
                let tx = staged.conn_mut().transaction()?;
                {
                    let mut stmt = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
                    for entry in &merged {
                        match execute_upsert_limited(&mut stmt, entry, max_items) {
                            Ok(()) => {}
                            Err(err) if is_too_big_error(&err) => {
                                oversized_keys.push(entry.key.clone());
                            }
                            Err(err) => return Err(err),
                        }
                    }
                }
                tx.commit()?;
            }
            staged
                .conn_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")?;
            drop(staged);
            fs::OpenOptions::new()
                .read(true)
                .open(&staged_path)
                .and_then(|f| f.sync_all())
                .map_err(|e| {
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                        Some(format!("failed to sync rebuilt cache: {e}")),
                    )
                })
        })();
        if stage_res.is_err() {
            cleanup_staged(&staged_path);
            return RecoveryOutcome::Failed;
        }

        if backup_and_replace_sqlite_files(path, &staged_path).is_err() {
            if !recovery_pending_marker_path(path).exists() {
                cleanup_staged(&staged_path);
            }
            return RecoveryOutcome::Failed;
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(sqlite_sidecar_path(&staged_path, suffix));
        }

        match Self::open_at_unlocked(path) {
            Ok(cache) => RecoveryOutcome::Published(cache, merged, oversized_keys),
            Err(_) => RecoveryOutcome::PublishedReopenFailed,
        }
    }

    pub fn open_at(path: &Path) -> rusqlite::Result<Self> {
        Self::open_at_inner(path).map_err(|(err, _)| err)
    }

    fn open_at_inner(path: &Path) -> Result<Self, (rusqlite::Error, Vec<CachedFileEntry>)> {
        finalize_interrupted_recovery(path);
        let lock_err = |e: std::io::Error| {
            (
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some(format!("failed to acquire cache recovery lock: {e}")),
                ),
                Vec::new(),
            )
        };
        let mut _shared_lock = acquire_recovery_lock(path, false).map_err(lock_err)?;
        if recovery_pending_marker_path(path).exists() {
            drop(_shared_lock);
            finalize_interrupted_recovery(path);
            _shared_lock = acquire_recovery_lock(path, false).map_err(lock_err)?;
            if recovery_pending_marker_path(path).exists() {
                return Err((
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("cache recovery is still pending".to_string()),
                    ),
                    Vec::new(),
                ));
            }
        }
        Self::open_at_unlocked(path)
    }

    fn open_at_unlocked(path: &Path) -> Result<Self, (rusqlite::Error, Vec<CachedFileEntry>)> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut conn = Connection::open(path).map_err(|e| (e, Vec::new()))?;
        enable_persist_wal(&conn);
        conn.busy_timeout(Duration::from_millis(500))
            .map_err(|e| (e, Vec::new()))?;
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4096;",
        )
        .map_err(|e| (e, Vec::new()))?;

        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .optional()
            .map_err(|e| (e, Vec::new()))?
            .unwrap_or(0);

        if version > CACHE_SCHEMA_VERSION {
            return Err((
                rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA),
                    Some(format!(
                        "cache schema v{version} is newer than supported v{CACHE_SCHEMA_VERSION}"
                    )),
                ),
                Vec::new(),
            ));
        }

        if version != CACHE_SCHEMA_VERSION {
            let has_existing_table: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='cached_files'",
                    [],
                    |_| Ok(true),
                )
                .optional()
                .map_err(|e| (e, Vec::new()))?
                .unwrap_or(false);
            if has_existing_table {
                backup_before_schema_migration(path, &conn, version)
                    .map_err(|e| (e, Vec::new()))?;
            }
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA journal_size_limit = 0;",
            )
            .map_err(|e| (e, Vec::new()))?;

            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| (e, Vec::new()))?;
            let current_ver: u32 = tx
                .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
                .optional()
                .map_err(|e| (e, Vec::new()))?
                .unwrap_or(0);
            if current_ver > CACHE_SCHEMA_VERSION {
                return Err((
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_SCHEMA),
                        Some(format!(
                            "cache schema v{current_ver} is newer than supported v{CACHE_SCHEMA_VERSION}"
                        )),
                    ),
                    Vec::new(),
                ));
            }
            if current_ver == CACHE_SCHEMA_VERSION {
                tx.execute_batch(CREATE_LATEST_TABLE_SQL)
                    .map_err(|e| (e, Vec::new()))?;
                tx.commit().map_err(|e| (e, Vec::new()))?;
            } else {
                let has_table_now: bool = tx
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='cached_files'",
                        [],
                        |_| Ok(true),
                    )
                    .optional()
                    .map_err(|e| (e, Vec::new()))?
                    .unwrap_or(false);
                let layout = if has_table_now && (3..CACHE_SCHEMA_VERSION).contains(&current_ver) {
                    inspect_legacy_layout(&tx).map_err(|e| (e, Vec::new()))?
                } else {
                    None
                };
                if let Some(layout) = layout {
                    match migrate_legacy_streaming_in_tx(&tx, current_ver, &layout) {
                        Ok(()) => tx.commit().map_err(|e| (e, Vec::new()))?,
                        Err(err) if is_corrupt_sqlite_error(&err) => {
                            drop(tx);
                            let salvaged = salvage_legacy_entries(&conn, current_ver, &layout);
                            drop(conn);
                            return Err((
                                rusqlite::Error::SqliteFailure(
                                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                                    Some("corrupt sqlite page during legacy migration".to_string()),
                                ),
                                salvaged,
                            ));
                        }
                        Err(err) => return Err((err, Vec::new())),
                    }
                } else {
                    tx.execute_batch(&format!(
                        "DROP TABLE IF EXISTS cached_files;
                         {CREATE_LATEST_TABLE_SQL}"
                    ))
                    .map_err(|e| (e, Vec::new()))?;
                    if current_ver == 0
                        && !has_table_now
                        && path.file_name().and_then(|n| n.to_str()) == Some("usage-cache-v2.db")
                    {
                        let legacy_path = path.with_file_name("usage-cache.db");
                        if legacy_path.exists() {
                            Self::import_from_legacy_db_readonly(&tx, &legacy_path)
                                .map_err(|e| (e, Vec::new()))?;
                        }
                    }
                    tx.execute_batch(&format!("PRAGMA user_version = {CACHE_SCHEMA_VERSION};"))
                        .map_err(|e| (e, Vec::new()))?;
                    tx.commit().map_err(|e| (e, Vec::new()))?;
                }
            }
        } else {
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA journal_size_limit = 0;",
            )
            .map_err(|e| (e, Vec::new()))?;
            conn.execute_batch(CREATE_LATEST_TABLE_SQL)
                .map_err(|e| (e, Vec::new()))?;
        }

        let last_data_version = read_data_version(&conn);
        Ok(Self {
            path: path.to_path_buf(),
            conn: Some(conn),
            opened_file_id: file_identity(path),
            last_data_version,
            lock_on_drop: true,
        })
    }

    fn import_from_legacy_db_readonly(
        tx: &rusqlite::Transaction<'_>,
        legacy_path: &Path,
    ) -> rusqlite::Result<()> {
        let is_busy = |err: &rusqlite::Error| {
            matches!(
                err,
                rusqlite::Error::SqliteFailure(e, _)
                    if e.code == rusqlite::ErrorCode::DatabaseBusy
                        || e.code == rusqlite::ErrorCode::DatabaseLocked
            )
        };
        let src_conn = match Connection::open_with_flags(
            legacy_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(err) if is_busy(&err) => return Err(err),
            Err(_) => return Ok(()),
        };
        enable_persist_wal(&src_conn);
        let _ = src_conn.busy_timeout(Duration::from_millis(200));
        let legacy_ver: u32 = match src_conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .optional()
        {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(()),
            Err(err) if is_busy(&err) => return Err(err),
            Err(_) => return Ok(()),
        };
        let imported: Vec<CachedFileEntry> = if (3..CACHE_SCHEMA_VERSION).contains(&legacy_ver) {
            match inspect_legacy_layout(&src_conn) {
                Ok(Some(layout)) => salvage_legacy_entries(&src_conn, legacy_ver, &layout),
                Ok(None) => Vec::new(),
                Err(err) if is_busy(&err) => return Err(err),
                Err(_) => Vec::new(),
            }
        } else if legacy_ver == CACHE_SCHEMA_VERSION {
            let tmp = Self {
                path: legacy_path.to_path_buf(),
                conn: Some(src_conn),
                opened_file_id: None,
                last_data_version: None,
                lock_on_drop: false,
            };
            match tmp.load_all_entries_inner_unlocked() {
                Ok((m, _, _, _, _)) => m.into_values().collect(),
                Err(err) if is_busy(&err) => return Err(err),
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        if imported.is_empty() {
            return Ok(());
        }
        let mut ins = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
        for entry in &imported {
            match execute_upsert(&mut ins, entry) {
                Ok(()) => {}
                Err(err) if is_too_big_error(&err) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    pub fn load_all_entries(&self) -> rusqlite::Result<HashMap<String, CachedFileEntry>> {
        let _shared_lock = self.acquire_shared_op_lock()?;
        let (map, _, _, _, hit_corrupt) = self.load_all_entries_inner_unlocked()?;
        if hit_corrupt {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some("corrupt sqlite page during table scan".to_string()),
            ));
        }
        Ok(map)
    }

    pub fn load_all_entries_and_purge_corrupt(&mut self) -> rusqlite::Result<CacheLoadResult> {
        let _shared_lock = self.acquire_shared_op_lock()?;
        let tx = self.conn().unchecked_transaction()?;
        let ver_snapshot = read_data_version(&tx);
        let (entries, bad_rowids, repaired_keys, purged_keys, hit_corrupt) =
            self.load_all_entries_inner_unlocked()?;
        if hit_corrupt {
            let _ = tx.rollback();
        } else {
            tx.commit()?;
        }
        if !hit_corrupt {
            self.last_data_version = ver_snapshot;
        }
        if hit_corrupt {
            return Ok(CacheLoadResult {
                entries,
                corrupt_needs_recovery: true,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            });
        }
        if bad_rowids.is_empty() {
            return Ok(CacheLoadResult {
                entries,
                corrupt_needs_recovery: false,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            });
        }
        match self.delete_corrupt_rowids_unlocked(&bad_rowids) {
            Ok(()) => Ok(CacheLoadResult {
                entries,
                corrupt_needs_recovery: false,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            }),
            Err(err) if is_corrupt_sqlite_error(&err) => Ok(CacheLoadResult {
                entries,
                corrupt_needs_recovery: true,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            }),
            Err(_) => Ok(CacheLoadResult {
                entries,
                corrupt_needs_recovery: false,
                pending_purge_rowids: bad_rowids,
                repaired_keys,
                purged_keys,
            }),
        }
    }

    pub fn load_changed_entries_and_purge_corrupt(
        &mut self,
        known_disk_revs: &HashMap<String, Option<CacheRowRev>>,
    ) -> rusqlite::Result<CacheIncrementalLoadResult> {
        let _shared_lock = self.acquire_shared_op_lock()?;
        let tx = self.conn().unchecked_transaction()?;
        let ver_snapshot = read_data_version(&tx);

        let mut present_keys: HashSet<String> = HashSet::new();
        let mut changed_rowids: Vec<(i64, Option<String>)> = Vec::new();
        let mut hit_corrupt = false;
        {
            let mut meta_stmt = self.conn().prepare(
                "SELECT rowid, key, updated_at_ms, file_size, mtime_ms, next_offset, scanned_since_ms, fingerprint
                 FROM cached_files
                 ORDER BY rowid ASC",
            )?;
            let mut rows = meta_stmt.query([])?;
            loop {
                match rows.next() {
                    Ok(Some(r)) => {
                        let Ok(rowid) = r.get::<_, i64>(0) else {
                            continue;
                        };
                        let raw_key = r.get::<_, String>(1).ok();
                        let parsed = (|| -> Option<(String, CacheRowRev)> {
                            let key = raw_key.clone()?;
                            let upd = r.get::<_, i64>(2).ok()?;
                            let size = r.get::<_, i64>(3).ok()?;
                            let mtime = r.get::<_, i64>(4).ok()?;
                            let off = r.get::<_, i64>(5).ok()?;
                            let since = r.get::<_, i64>(6).ok()?;
                            let fp = r.get::<_, Option<String>>(7).ok()?;
                            (size >= 0 && off >= 0)
                                .then_some((key, (upd, size, mtime, off, since, fp)))
                        })();
                        match parsed {
                            Some((key, rev)) => {
                                let matches = known_disk_revs.get(&key).and_then(|v| v.as_ref())
                                    == Some(&rev);
                                if matches {
                                    present_keys.insert(key);
                                } else {
                                    changed_rowids.push((rowid, Some(key)));
                                }
                            }
                            None => changed_rowids.push((rowid, raw_key)),
                        }
                    }
                    Ok(None) => break,
                    Err(err) if is_corrupt_sqlite_error(&err) => {
                        hit_corrupt = true;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if hit_corrupt {
            let (entries, _, repaired_keys, purged_keys, _) =
                self.load_all_entries_inner_unlocked()?;
            let _ = tx.rollback();
            let keys: HashSet<String> = entries.keys().cloned().collect();
            return Ok(CacheIncrementalLoadResult {
                present_keys: keys,
                changed_entries: entries,
                corrupt_needs_recovery: true,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            });
        }

        let mut changed_entries: HashMap<String, CachedFileEntry> =
            HashMap::with_capacity(changed_rowids.len());
        let mut bad_rowids: Vec<i64> = Vec::new();
        let mut repaired_keys: Vec<String> = Vec::new();
        let mut purged_keys: Vec<String> = Vec::new();
        if !changed_rowids.is_empty() {
            let mut row_stmt = self.conn().prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files
                 WHERE rowid = ?1",
            )?;
            let mut str_pool: FxHashSet<Arc<str>> = FxHashSet::default();
            for (rid, maybe_key) in changed_rowids {
                let mut rows = row_stmt.query(params![rid])?;
                match rows.next() {
                    Ok(Some(row)) => match decode_cached_file_row(row, &mut str_pool) {
                        RowDecodeOutcome::Clean(entry) => {
                            present_keys.insert(entry.key.clone());
                            changed_entries.insert(entry.key.clone(), entry);
                        }
                        RowDecodeOutcome::Repaired(entry) => {
                            present_keys.insert(entry.key.clone());
                            repaired_keys.push(entry.key.clone());
                            changed_entries.insert(entry.key.clone(), entry);
                        }
                        RowDecodeOutcome::Unrecoverable => {
                            bad_rowids.push(rid);
                            if let Some(k) = maybe_key.or_else(|| row.get::<_, String>(1).ok()) {
                                purged_keys.push(k);
                            }
                        }
                    },
                    Ok(None) => {}
                    Err(err) if is_corrupt_sqlite_error(&err) => {
                        hit_corrupt = true;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if hit_corrupt {
            let (entries, _, repaired_keys, purged_keys, _) =
                self.load_all_entries_inner_unlocked()?;
            let _ = tx.rollback();
            let keys: HashSet<String> = entries.keys().cloned().collect();
            return Ok(CacheIncrementalLoadResult {
                present_keys: keys,
                changed_entries: entries,
                corrupt_needs_recovery: true,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            });
        }

        tx.commit()?;
        self.last_data_version = ver_snapshot;
        if bad_rowids.is_empty() {
            return Ok(CacheIncrementalLoadResult {
                present_keys,
                changed_entries,
                corrupt_needs_recovery: false,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            });
        }
        match self.delete_corrupt_rowids_unlocked(&bad_rowids) {
            Ok(()) => Ok(CacheIncrementalLoadResult {
                present_keys,
                changed_entries,
                corrupt_needs_recovery: false,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            }),
            Err(err) if is_corrupt_sqlite_error(&err) => Ok(CacheIncrementalLoadResult {
                present_keys,
                changed_entries,
                corrupt_needs_recovery: true,
                pending_purge_rowids: Vec::new(),
                repaired_keys,
                purged_keys,
            }),
            Err(_) => Ok(CacheIncrementalLoadResult {
                present_keys,
                changed_entries,
                corrupt_needs_recovery: false,
                pending_purge_rowids: bad_rowids,
                repaired_keys,
                purged_keys,
            }),
        }
    }

    pub fn delete_corrupt_rowids(&mut self, rowids: &[i64]) -> rusqlite::Result<()> {
        if rowids.is_empty() {
            return Ok(());
        }
        let _shared_lock = self.acquire_shared_op_lock()?;
        self.delete_corrupt_rowids_unlocked(rowids)
    }

    fn delete_corrupt_rowids_unlocked(&mut self, rowids: &[i64]) -> rusqlite::Result<()> {
        if rowids.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut sel = tx.prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files
                 WHERE rowid = ?1",
            )?;
            let mut del = tx.prepare("DELETE FROM cached_files WHERE rowid = ?1")?;
            let mut pool = FxHashSet::default();
            for &id in rowids {
                pool.clear();
                let mut rows = sel.query(params![id])?;
                let Some(row) = rows.next()? else {
                    continue;
                };
                let still_corrupt = matches!(
                    decode_cached_file_row(row, &mut pool),
                    RowDecodeOutcome::Unrecoverable
                );
                drop(rows);
                if still_corrupt {
                    del.execute(params![id])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn load_all_entries_inner_unlocked(
        &self,
    ) -> rusqlite::Result<(
        HashMap<String, CachedFileEntry>,
        Vec<i64>,
        Vec<String>,
        Vec<String>,
        bool,
    )> {
        let mut map = HashMap::new();
        let mut bad_rowids = Vec::new();
        let mut repaired_keys = Vec::new();
        let mut purged_keys = Vec::new();
        let mut str_pool: FxHashSet<Arc<str>> = FxHashSet::default();
        let mut last_asc_rowid: Option<i64> = None;
        let mut last_desc_rowid: Option<i64> = None;

        let mut stmt = self.conn().prepare(
            "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                    oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                    ag_unit_blob, records_blob, updated_at_ms
             FROM cached_files
             ORDER BY rowid ASC",
        )?;
        let mut rows = stmt.query([])?;
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(rowid) = row.get::<_, i64>(0) else {
                        continue;
                    };
                    last_asc_rowid = Some(rowid);
                    match decode_cached_file_row(row, &mut str_pool) {
                        RowDecodeOutcome::Clean(entry) => {
                            map.insert(entry.key.clone(), entry);
                        }
                        RowDecodeOutcome::Repaired(entry) => {
                            repaired_keys.push(entry.key.clone());
                            map.insert(entry.key.clone(), entry);
                        }
                        RowDecodeOutcome::Unrecoverable => {
                            bad_rowids.push(rowid);
                            if let Ok(k) = row.get::<_, String>(1) {
                                purged_keys.push(k);
                            }
                        }
                    }
                }
                Ok(None) => return Ok((map, bad_rowids, repaired_keys, purged_keys, false)),
                Err(err) if is_corrupt_sqlite_error(&err) => break,
                Err(err) => return Err(err),
            }
        }
        drop(rows);
        drop(stmt);

        if let Ok(mut desc_stmt) = self.conn().prepare(
            "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                    oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                    ag_unit_blob, records_blob, updated_at_ms
             FROM cached_files
             ORDER BY rowid DESC",
        ) && let Ok(mut desc_rows) = desc_stmt.query([])
        {
            while let Ok(Some(row)) = desc_rows.next() {
                let Ok(rowid) = row.get::<_, i64>(0) else {
                    continue;
                };
                if last_asc_rowid.is_some_and(|a| rowid <= a) {
                    break;
                }
                last_desc_rowid = Some(rowid);
                match decode_cached_file_row(row, &mut str_pool) {
                    RowDecodeOutcome::Clean(entry) => {
                        map.entry(entry.key.clone()).or_insert(entry);
                    }
                    RowDecodeOutcome::Repaired(entry) => {
                        if !map.contains_key(&entry.key) {
                            repaired_keys.push(entry.key.clone());
                            map.insert(entry.key.clone(), entry);
                        }
                    }
                    RowDecodeOutcome::Unrecoverable => {
                        bad_rowids.push(rowid);
                        if let Ok(k) = row.get::<_, String>(1) {
                            purged_keys.push(k);
                        }
                    }
                }
            }
        }

        if let Ok(mut probe_stmt) = self.conn().prepare(
            "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                    oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                    ag_unit_blob, records_blob, updated_at_ms
             FROM cached_files
             WHERE rowid = ?1",
        ) {
            let mut try_probe = |rid: i64| -> Option<bool> {
                let mut p_rows = probe_stmt.query(params![rid]).ok()?;
                match p_rows.next() {
                    Ok(Some(row)) => {
                        match decode_cached_file_row(row, &mut str_pool) {
                            RowDecodeOutcome::Clean(entry) => {
                                map.entry(entry.key.clone()).or_insert(entry);
                            }
                            RowDecodeOutcome::Repaired(entry) => {
                                if !map.contains_key(&entry.key) {
                                    repaired_keys.push(entry.key.clone());
                                    map.insert(entry.key.clone(), entry);
                                }
                            }
                            RowDecodeOutcome::Unrecoverable => {
                                bad_rowids.push(rid);
                                if let Ok(k) = row.get::<_, String>(1) {
                                    purged_keys.push(k);
                                }
                            }
                        }
                        Some(true)
                    }
                    Ok(None) => Some(false),
                    Err(_) => None,
                }
            };
            match (last_asc_rowid, last_desc_rowid) {
                (Some(a), Some(d)) if a.saturating_add(1) < d => {
                    let end = d
                        .saturating_sub(1)
                        .min(a.saturating_add(MAX_CORRUPT_ROWID_PROBES));
                    for rid in a.saturating_add(1)..=end {
                        let _ = try_probe(rid);
                    }
                }
                (None, Some(d)) if d > 1 => {
                    let start = 1i64.max(d.saturating_sub(MAX_CORRUPT_ROWID_PROBES));
                    for rid in (start..d).rev() {
                        let _ = try_probe(rid);
                    }
                }
                (Some(a), None) => {
                    let mut consecutive_missing = 0u32;
                    let end = a.saturating_add(4096);
                    for rid in a.saturating_add(1)..=end {
                        match try_probe(rid) {
                            Some(false) => {
                                consecutive_missing += 1;
                                if consecutive_missing >= 256 {
                                    break;
                                }
                            }
                            Some(true) | None => consecutive_missing = 0,
                        }
                    }
                }
                _ => {}
            }
        }

        Ok((map, bad_rowids, repaired_keys, purged_keys, true))
    }

    pub fn upsert_batch(&mut self, entries: &[CachedFileEntry]) -> rusqlite::Result<()> {
        let refs: Vec<&CachedFileEntry> = entries.iter().collect();
        self.upsert_refs(&refs)
    }

    pub fn upsert_keys_checked(
        &mut self,
        keys: &[String],
        entries: &mut HashMap<String, CachedFileEntry>,
        known_disk_revs: &mut HashMap<String, Option<CacheRowRev>>,
    ) -> rusqlite::Result<UpsertCheckedResult> {
        self.upsert_keys_checked_limited(keys, entries, known_disk_revs, MAX_DECODE_ITEMS, None)
    }

    pub fn upsert_keys_checked_with_cutoff(
        &mut self,
        keys: &[String],
        entries: &mut HashMap<String, CachedFileEntry>,
        known_disk_revs: &mut HashMap<String, Option<CacheRowRev>>,
        min_retention_ms: Option<i64>,
    ) -> rusqlite::Result<UpsertCheckedResult> {
        self.upsert_keys_checked_limited(
            keys,
            entries,
            known_disk_revs,
            MAX_DECODE_ITEMS,
            min_retention_ms,
        )
    }

    fn upsert_refreshed_entry(
        ins_stmt: &mut rusqlite::Statement<'_>,
        k: &str,
        entry: CachedFileEntry,
        max_items: usize,
        refreshed: &mut Vec<(String, CachedFileEntry, CacheRowRev)>,
        oversized: &mut Vec<String>,
    ) -> rusqlite::Result<()> {
        match execute_upsert_limited(ins_stmt, &entry, max_items) {
            Ok(()) => {
                let rev = entry.row_rev();
                refreshed.push((k.to_string(), entry, rev));
                Ok(())
            }
            Err(err) if is_too_big_error(&err) => {
                oversized.push(k.to_string());
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn upsert_keys_checked_limited(
        &mut self,
        keys: &[String],
        entries: &mut HashMap<String, CachedFileEntry>,
        known_disk_revs: &mut HashMap<String, Option<CacheRowRev>>,
        max_items: usize,
        min_retention_ms: Option<i64>,
    ) -> rusqlite::Result<UpsertCheckedResult> {
        if keys.is_empty() {
            return Ok(UpsertCheckedResult {
                refreshed_keys: Vec::new(),
                deferred_keys: Vec::new(),
                oversized_keys: Vec::new(),
                deleted_keys: Vec::new(),
            });
        }
        let _shared_lock = self.acquire_shared_op_lock()?;
        let mut preverified_prefixes: HashMap<String, (CacheRowRev, bool)> = HashMap::new();
        {
            let mut rev_stmt = self.conn().prepare(
                "SELECT provider, updated_at_ms, file_size, mtime_ms, next_offset, scanned_since_ms, fingerprint
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut guard_stmt = self
                .conn()
                .prepare("SELECT next_offset, guard_hash FROM cached_files WHERE key = ?1")?;
            for k in keys {
                let Some(entry) = entries.get(k) else {
                    continue;
                };
                if min_retention_ms.is_some_and(|m| m >= entry.scanned_since_ms) {
                    continue;
                }
                let expected = known_disk_revs.get(k).and_then(|v| v.as_ref());
                let Ok(DiskRev::Valid(ref db_prov, ref actual)) = read_disk_rev(&mut rev_stmt, k)
                else {
                    continue;
                };
                if expected == Some(actual) {
                    continue;
                }
                if compare_peer_conflict(db_prov, actual, entry)
                    != PeerConflictDecision::MergeLocalOverDisk
                {
                    continue;
                }
                if actual
                    .5
                    .as_deref()
                    .and_then(parse_wal_fingerprint)
                    .is_some()
                    || entry
                        .fingerprint
                        .as_deref()
                        .and_then(parse_wal_fingerprint)
                        .is_some()
                {
                    continue;
                }
                let p = Path::new(k);
                if !p.exists() {
                    continue;
                }
                let verified = guard_stmt
                    .query_row(params![k], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
                    })
                    .optional()
                    .ok()
                    .flatten()
                    .is_some_and(|(off, guard)| {
                        off > 0
                            && (off as u64) <= MAX_RECOVERY_PREFIX_VERIFY_BYTES
                            && (off as u64) <= entry.next_offset
                            && super::transcript::verify_prefix_guard(
                                p,
                                off as u64,
                                guard.map(|g| g as u64),
                            )
                    });
                preverified_prefixes.insert(k.clone(), (actual.clone(), verified));
            }
        }
        let mut refreshed: Vec<(String, CachedFileEntry, CacheRowRev)> = Vec::new();
        let mut written: Vec<(String, i64, CacheRowRev)> = Vec::new();
        let mut deferred: Vec<String> = Vec::new();
        let mut oversized: Vec<String> = Vec::new();
        let mut deleted_by_peer: Vec<String> = Vec::new();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut rev_stmt = tx.prepare(
                "SELECT provider, updated_at_ms, file_size, mtime_ms, next_offset, scanned_since_ms, fingerprint
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut row_stmt = tx.prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut ins_stmt = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
            let mut pool = FxHashSet::default();

            for k in keys {
                let Some(entry) = entries.get(k) else {
                    continue;
                };
                let expected = known_disk_revs.get(k).and_then(|v| v.as_ref());
                let disk_rev = read_disk_rev(&mut rev_stmt, k)?;
                if matches!(disk_rev, DiskRev::Missing)
                    && expected.is_some()
                    && !Path::new(k).exists()
                {
                    deleted_by_peer.push(k.clone());
                    continue;
                }
                let mut prev_disk_upd: Option<i64> = None;

                if let DiskRev::Valid(ref db_prov, ref actual) = disk_rev {
                    prev_disk_upd = Some(actual.0);
                    let peer_changed = expected != Some(actual);
                    if peer_changed {
                        match compare_peer_conflict(db_prov, actual, entry) {
                            PeerConflictDecision::DiskWins => {
                                pool.clear();
                                let local_is_repair_placeholder = entry.scanned_since_ms
                                    == i64::MAX
                                    && entry.file_size == 0
                                    && entry.mtime_ms == 0;
                                match row_stmt
                                    .query_row(params![k], |r| {
                                        Ok(decode_cached_file_row(r, &mut pool))
                                    })
                                    .optional()?
                                {
                                    Some(RowDecodeOutcome::Clean(fresh)) => {
                                        let rev = actual.clone();
                                        refreshed.push((k.clone(), fresh, rev));
                                        continue;
                                    }
                                    Some(RowDecodeOutcome::Repaired(mut fresh))
                                        if local_is_repair_placeholder =>
                                    {
                                        fresh.updated_at_ms =
                                            fresh.updated_at_ms.max(actual.0.saturating_add(1));
                                        Self::upsert_refreshed_entry(
                                            &mut ins_stmt,
                                            k,
                                            fresh,
                                            max_items,
                                            &mut refreshed,
                                            &mut oversized,
                                        )?;
                                        continue;
                                    }
                                    Some(RowDecodeOutcome::Repaired(_))
                                    | Some(RowDecodeOutcome::Unrecoverable)
                                    | None => {}
                                }
                            }
                            PeerConflictDecision::Defer => {
                                if Path::new(k).exists() {
                                    deferred.push(k.clone());
                                    continue;
                                }
                                pool.clear();
                                match row_stmt
                                    .query_row(params![k], |r| {
                                        Ok(decode_cached_file_row(r, &mut pool))
                                    })
                                    .optional()?
                                {
                                    Some(RowDecodeOutcome::Clean(fresh)) => {
                                        if can_safely_merge_older_history(
                                            entry, &fresh, false, false,
                                        ) {
                                            let merged = merge_deferred_peer_entries(
                                                fresh,
                                                entry,
                                                false,
                                                min_retention_ms,
                                            );
                                            Self::upsert_refreshed_entry(
                                                &mut ins_stmt,
                                                k,
                                                merged,
                                                max_items,
                                                &mut refreshed,
                                                &mut oversized,
                                            )?;
                                        } else {
                                            refreshed.push((k.clone(), fresh, actual.clone()));
                                        }
                                        continue;
                                    }
                                    Some(RowDecodeOutcome::Repaired(_))
                                    | Some(RowDecodeOutcome::Unrecoverable)
                                    | None => {}
                                }
                            }
                            PeerConflictDecision::MergeLocalOverDisk => {
                                if !min_retention_ms.is_some_and(|m| m >= entry.scanned_since_ms) {
                                    let source_exists = Path::new(k).exists();
                                    let is_wal = actual
                                        .5
                                        .as_deref()
                                        .and_then(parse_wal_fingerprint)
                                        .is_some()
                                        || entry
                                            .fingerprint
                                            .as_deref()
                                            .and_then(parse_wal_fingerprint)
                                            .is_some();
                                    let prefix_ok = if source_exists && !is_wal {
                                        match preverified_prefixes.get(k) {
                                            Some((rev, ok)) if rev == actual => *ok,
                                            _ => {
                                                deferred.push(k.clone());
                                                continue;
                                            }
                                        }
                                    } else {
                                        false
                                    };
                                    pool.clear();
                                    match row_stmt
                                        .query_row(params![k], |r| {
                                            Ok(decode_cached_file_row(r, &mut pool))
                                        })
                                        .optional()?
                                    {
                                        Some(RowDecodeOutcome::Clean(disk_wider)) => {
                                            if can_safely_merge_older_history(
                                                &disk_wider,
                                                entry,
                                                source_exists,
                                                prefix_ok,
                                            ) {
                                                let merged = merge_deferred_peer_entries(
                                                    entry.clone(),
                                                    &disk_wider,
                                                    source_exists,
                                                    min_retention_ms,
                                                );
                                                Self::upsert_refreshed_entry(
                                                    &mut ins_stmt,
                                                    k,
                                                    merged,
                                                    max_items,
                                                    &mut refreshed,
                                                    &mut oversized,
                                                )?;
                                                continue;
                                            }
                                        }
                                        Some(RowDecodeOutcome::Repaired(_))
                                        | Some(RowDecodeOutcome::Unrecoverable)
                                        | None => {}
                                    }
                                }
                            }
                            PeerConflictDecision::LocalWins => {}
                        }
                    }
                }

                let next_upd = prev_disk_upd.map_or(entry.updated_at_ms, |u| {
                    entry.updated_at_ms.max(u.saturating_add(1))
                });
                if next_upd != entry.updated_at_ms {
                    let mut bumped = entry.clone();
                    bumped.updated_at_ms = next_upd;
                    match execute_upsert_limited(&mut ins_stmt, &bumped, max_items) {
                        Ok(()) => written.push((k.clone(), next_upd, bumped.row_rev())),
                        Err(err) if is_too_big_error(&err) => oversized.push(k.clone()),
                        Err(err) => return Err(err),
                    }
                } else {
                    match execute_upsert_limited(&mut ins_stmt, entry, max_items) {
                        Ok(()) => {
                            written.push((k.clone(), entry.updated_at_ms, entry.row_rev()));
                        }
                        Err(err) if is_too_big_error(&err) => oversized.push(k.clone()),
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        tx.commit()?;
        for k in &deleted_by_peer {
            entries.remove(k);
            known_disk_revs.remove(k);
        }
        const DEFERRED_SENTINEL_REV: CacheRowRev = (i64::MIN, 0, 0, 0, 0, None);
        for k in &deferred {
            let slot = known_disk_revs.entry(k.clone()).or_insert(None);
            if slot.is_none() {
                *slot = Some(DEFERRED_SENTINEL_REV);
            }
        }
        for (k, upd, rev) in written {
            if let Some(e) = entries.get_mut(&k) {
                e.updated_at_ms = upd;
            }
            known_disk_revs.insert(k, Some(rev));
        }
        let mut refreshed_keys = Vec::with_capacity(refreshed.len());
        for (k, fresh, rev) in refreshed {
            refreshed_keys.push(k.clone());
            entries.insert(k.clone(), fresh);
            known_disk_revs.insert(k, Some(rev));
        }
        Ok(UpsertCheckedResult {
            refreshed_keys,
            deferred_keys: deferred,
            oversized_keys: oversized,
            deleted_keys: deleted_by_peer,
        })
    }

    fn upsert_refs(&mut self, entries: &[&CachedFileEntry]) -> rusqlite::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let _shared_lock = self.acquire_shared_op_lock()?;
        self.upsert_refs_unlocked(entries)
    }

    fn upsert_refs_unlocked(&mut self, entries: &[&CachedFileEntry]) -> rusqlite::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let tx = self.conn_mut().transaction()?;
        {
            let mut stmt = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
            for &entry in entries {
                execute_upsert(&mut stmt, entry)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_keys(&mut self, keys: &[String]) -> rusqlite::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let _shared_lock = self.acquire_shared_op_lock()?;
        let tx = self.conn_mut().transaction()?;
        {
            let mut stmt = tx.prepare("DELETE FROM cached_files WHERE key = ?1")?;
            for k in keys {
                stmt.execute(params![k])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_keys_if_rev_matches(
        &mut self,
        targets: &[(String, Option<CacheRowRev>)],
    ) -> rusqlite::Result<Vec<(String, CachedFileEntry, CacheRowRev, bool)>> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let _shared_lock = self.acquire_shared_op_lock()?;
        let mut refreshed: Vec<(String, CachedFileEntry, CacheRowRev, bool)> = Vec::new();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut rev_stmt = tx.prepare(
                "SELECT provider, updated_at_ms, file_size, mtime_ms, next_offset, scanned_since_ms, fingerprint
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut row_stmt = tx.prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut del_stmt = tx.prepare("DELETE FROM cached_files WHERE key = ?1")?;
            let mut pool = FxHashSet::default();

            for (k, expected) in targets {
                match read_disk_rev(&mut rev_stmt, k)? {
                    DiskRev::Missing => {}
                    DiskRev::Malformed => {
                        del_stmt.execute(params![k])?;
                    }
                    DiskRev::Valid(_, ref actual) => {
                        if expected.as_ref() == Some(actual) {
                            del_stmt.execute(params![k])?;
                        } else {
                            pool.clear();
                            match row_stmt
                                .query_row(params![k], |r| Ok(decode_cached_file_row(r, &mut pool)))
                                .optional()?
                            {
                                Some(RowDecodeOutcome::Clean(fresh)) => {
                                    refreshed.push((k.clone(), fresh, actual.clone(), false));
                                }
                                Some(RowDecodeOutcome::Repaired(fresh)) => {
                                    refreshed.push((k.clone(), fresh, actual.clone(), true));
                                }
                                Some(RowDecodeOutcome::Unrecoverable) => {
                                    del_stmt.execute(params![k])?;
                                }
                                None => {}
                            }
                        }
                    }
                }
            }
        }
        tx.commit()?;
        Ok(refreshed)
    }

    #[cfg(test)]
    fn prune_expired(
        &mut self,
        entries: &mut HashMap<String, CachedFileEntry>,
        retention_days: Option<u32>,
        now_ms: i64,
    ) -> rusqlite::Result<PruneOutcome> {
        let empty = HashSet::new();
        self.prune_expired_excluding(entries, retention_days, now_ms, &empty)
    }

    pub fn prune_expired_excluding(
        &mut self,
        entries: &mut HashMap<String, CachedFileEntry>,
        retention_days: Option<u32>,
        now_ms: i64,
        skip_keys: &HashSet<String>,
    ) -> rusqlite::Result<PruneOutcome> {
        let Some(cutoff) = retention_cutoff_ms(retention_days, now_ms) else {
            return Ok(PruneOutcome::default());
        };
        let _shared_lock = self.acquire_shared_op_lock()?;

        let has_ag_entries = entries
            .values()
            .any(|e| e.provider == UsageProviderKind::Antigravity);
        let mut deleted_keys: Vec<(String, CacheRowRev)> = Vec::new();
        let mut updated_entries: Vec<(String, CacheRowRev, CachedFileEntry)> = Vec::new();

        for (key, entry) in entries.iter() {
            if entry.provider == UsageProviderKind::Antigravity || skip_keys.contains(key) {
                continue;
            }
            let has_expired_rec = entry.records.iter().any(|r| r.timestamp_ms < cutoff);
            if !has_expired_rec {
                if entry.records.is_empty() && !Path::new(key).exists() {
                    deleted_keys.push((key.clone(), entry.row_rev()));
                }
                continue;
            }

            let mut next = entry.clone();
            next.records.retain(|r| r.timestamp_ms >= cutoff);
            if next.records.is_empty() && !Path::new(key).exists() {
                deleted_keys.push((key.clone(), entry.row_rev()));
            } else {
                next.scanned_since_ms = next.scanned_since_ms.max(cutoff);
                updated_entries.push((key.clone(), entry.row_rev(), next));
            }
        }

        if deleted_keys.is_empty() && updated_entries.is_empty() && !has_ag_entries {
            return Ok(PruneOutcome::default());
        }

        let mut applied_deletes: Vec<String> = Vec::new();
        let mut applied_updates: Vec<(String, CachedFileEntry)> = Vec::new();
        let mut refreshed_entries: Vec<(String, CachedFileEntry)> = Vec::new();
        let mut repaired_keys: Vec<String> = Vec::new();

        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut rev_stmt = tx.prepare(
                "SELECT provider, updated_at_ms, file_size, mtime_ms, next_offset, scanned_since_ms, fingerprint
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut row_stmt = tx.prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files WHERE key = ?1",
            )?;
            let mut del_stmt = tx.prepare("DELETE FROM cached_files WHERE key = ?1")?;
            let mut ins_stmt = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
            let mut pool = FxHashSet::default();

            if has_ag_entries {
                let mut ag_stmt = tx.prepare(
                    "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                            oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                            ag_unit_blob, records_blob, updated_at_ms
                     FROM cached_files
                     WHERE provider = 'antigravity'",
                )?;
                let mut tx_ag_rows: HashMap<String, CachedFileEntry> = HashMap::new();
                let mut tx_ag_repaired: HashSet<String> = HashSet::new();
                let mut bad_ag_rowids: Vec<i64> = Vec::new();
                let mut unrecoverable_ag_keys: HashSet<String> = HashSet::new();
                let mut ag_rows = ag_stmt.query([])?;
                while let Some(row) = ag_rows.next()? {
                    let rowid = row.get::<_, i64>(0).ok();
                    let raw_key = row.get::<_, String>(1).ok();
                    pool.clear();
                    match decode_cached_file_row(row, &mut pool) {
                        RowDecodeOutcome::Clean(e) => {
                            tx_ag_rows.insert(e.key.clone(), e);
                        }
                        RowDecodeOutcome::Repaired(e) => {
                            tx_ag_repaired.insert(e.key.clone());
                            tx_ag_rows.insert(e.key.clone(), e);
                        }
                        RowDecodeOutcome::Unrecoverable => {
                            if let Some(id) = rowid {
                                bad_ag_rowids.push(id);
                            }
                            if let Some(k) = raw_key {
                                unrecoverable_ag_keys.insert(k);
                            }
                        }
                    }
                }
                drop(ag_rows);
                drop(ag_stmt);

                if !bad_ag_rowids.is_empty() {
                    let mut del_rid = tx.prepare("DELETE FROM cached_files WHERE rowid = ?1")?;
                    for id in bad_ag_rowids {
                        del_rid.execute(params![id])?;
                    }
                }

                for key in unrecoverable_ag_keys {
                    if skip_keys.contains(&key) || tx_ag_rows.contains_key(&key) {
                        continue;
                    }
                    if let Some(local) = entries.get(&key)
                        && local.provider == UsageProviderKind::Antigravity
                        && local.ag_unit.is_some()
                    {
                        let mut restored = local.clone();
                        restored.updated_at_ms = restored.updated_at_ms.max(now_ms);
                        match execute_upsert(&mut ins_stmt, &restored) {
                            Ok(()) => {
                                tx_ag_rows.insert(key, restored);
                            }
                            Err(err) if is_too_big_error(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }

                for (k, e) in entries.iter() {
                    if e.provider == UsageProviderKind::Antigravity
                        && !skip_keys.contains(k)
                        && !tx_ag_rows.contains_key(k)
                    {
                        applied_deletes.push(k.clone());
                    }
                }

                let mut ag_ordered: Vec<(&str, bool, &AntigravityDbCacheUnit)> = Vec::new();
                let mut ag_seen: HashSet<&str> = HashSet::new();
                for (k, e) in entries.iter() {
                    if e.provider == UsageProviderKind::Antigravity
                        && skip_keys.contains(k)
                        && let Some(u) = e.ag_unit.as_ref()
                    {
                        ag_seen.insert(k.as_str());
                        ag_ordered.push((k.as_str(), Path::new(k).exists(), u));
                    }
                }
                for (k, e) in &tx_ag_rows {
                    if !ag_seen.contains(k.as_str())
                        && let Some(u) = e.ag_unit.as_ref()
                    {
                        ag_ordered.push((k.as_str(), Path::new(k).exists(), u));
                    }
                }
                ag_ordered.sort_unstable_by(|a, b| a.0.cmp(b.0));
                let ag_refs: Vec<(&AntigravityDbCacheUnit, bool)> = ag_ordered
                    .iter()
                    .map(|(_, exists, u)| (*u, *exists))
                    .collect();
                let ag_resolved =
                    super::providers::antigravity::resolve_antigravity_candidate_timestamps(
                        &ag_refs,
                    );
                let ag_info_by_key: HashMap<String, (bool, Vec<(i64, bool)>)> = ag_ordered
                    .into_iter()
                    .map(|(k, exists, _)| (k.to_string(), exists))
                    .zip(ag_resolved)
                    .map(|((k, exists), info)| (k, (exists, info)))
                    .collect();

                let mut ag_keys: Vec<String> = tx_ag_rows.keys().cloned().collect();
                ag_keys.sort();
                for key in ag_keys {
                    let Some(disk_entry) = tx_ag_rows.remove(&key) else {
                        continue;
                    };
                    if skip_keys.contains(&key) {
                        continue;
                    }
                    let exists = ag_info_by_key
                        .get(&key)
                        .map(|(ex, _)| *ex)
                        .unwrap_or_else(|| Path::new(&key).exists());
                    if exists {
                        let was_repaired = tx_ag_repaired.contains(&key);
                        if was_repaired {
                            repaired_keys.push(key.clone());
                        }
                        if entries
                            .get(&key)
                            .is_none_or(|local| local.row_rev() != disk_entry.row_rev())
                            || was_repaired
                        {
                            refreshed_entries.push((key, disk_entry));
                        }
                        continue;
                    }
                    let Some((_, info_list)) = ag_info_by_key.get(&key) else {
                        del_stmt.execute(params![&key])?;
                        applied_deletes.push(key);
                        continue;
                    };
                    let mut any_dropped = false;
                    let empty_unit = disk_entry
                        .ag_unit
                        .as_ref()
                        .is_none_or(|u| u.candidates.is_empty());
                    if empty_unit {
                        del_stmt.execute(params![&key])?;
                        applied_deletes.push(key);
                        continue;
                    }
                    if let Some(u) = disk_entry.ag_unit.as_ref() {
                        for idx in 0..u.candidates.len() {
                            let (resolved, in_live_group) =
                                info_list.get(idx).copied().unwrap_or((i64::MAX, false));
                            if resolved < cutoff && !in_live_group {
                                any_dropped = true;
                                break;
                            }
                        }
                    }
                    if !any_dropped {
                        let was_repaired = tx_ag_repaired.contains(&key);
                        if was_repaired {
                            repaired_keys.push(key.clone());
                        }
                        if entries
                            .get(&key)
                            .is_none_or(|local| local.row_rev() != disk_entry.row_rev())
                            || was_repaired
                        {
                            refreshed_entries.push((key, disk_entry));
                        }
                        continue;
                    }
                    let orig_upd = disk_entry.updated_at_ms;
                    let mut next = disk_entry;
                    if let Some(ref mut ag_unit) = next.ag_unit {
                        let mut idx = 0usize;
                        ag_unit.candidates.retain(|_| {
                            let (resolved, in_live_group) =
                                info_list.get(idx).copied().unwrap_or((i64::MAX, false));
                            idx += 1;
                            resolved >= cutoff || in_live_group
                        });
                    }
                    let empty_after = next
                        .ag_unit
                        .as_ref()
                        .is_none_or(|u| u.candidates.is_empty());
                    if empty_after {
                        del_stmt.execute(params![&key])?;
                        applied_deletes.push(key);
                    } else {
                        next.scanned_since_ms = next.scanned_since_ms.max(cutoff);
                        next.updated_at_ms = next
                            .updated_at_ms
                            .max(now_ms)
                            .max(orig_upd.saturating_add(1));
                        match execute_upsert(&mut ins_stmt, &next) {
                            Ok(()) => applied_updates.push((key, next)),
                            Err(err) if is_too_big_error(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }
            }

            for (k, orig_rev) in &deleted_keys {
                match read_disk_rev(&mut rev_stmt, k)? {
                    DiskRev::Missing => {
                        applied_deletes.push(k.clone());
                    }
                    DiskRev::Valid(_, ref actual) if actual == orig_rev => {
                        del_stmt.execute(params![k])?;
                        applied_deletes.push(k.clone());
                    }
                    DiskRev::Valid(_, _) | DiskRev::Malformed => {
                        pool.clear();
                        match row_stmt
                            .query_row(params![k], |r| Ok(decode_cached_file_row(r, &mut pool)))
                            .optional()?
                        {
                            Some(RowDecodeOutcome::Clean(fresh)) => {
                                refreshed_entries.push((k.clone(), fresh));
                            }
                            Some(RowDecodeOutcome::Repaired(fresh)) => {
                                repaired_keys.push(k.clone());
                                refreshed_entries.push((k.clone(), fresh));
                            }
                            Some(RowDecodeOutcome::Unrecoverable) => {
                                del_stmt.execute(params![k])?;
                                applied_deletes.push(k.clone());
                            }
                            None => {
                                applied_deletes.push(k.clone());
                            }
                        }
                    }
                }
            }

            for (k, orig_rev, mut entry) in updated_entries {
                match read_disk_rev(&mut rev_stmt, &k)? {
                    DiskRev::Missing => {
                        applied_deletes.push(k);
                        continue;
                    }
                    DiskRev::Valid(_, ref actual) if actual == &orig_rev => {}
                    DiskRev::Valid(_, _) | DiskRev::Malformed => {
                        pool.clear();
                        match row_stmt
                            .query_row(params![&k], |r| Ok(decode_cached_file_row(r, &mut pool)))
                            .optional()?
                        {
                            Some(RowDecodeOutcome::Clean(fresh)) => {
                                refreshed_entries.push((k, fresh));
                                continue;
                            }
                            Some(RowDecodeOutcome::Repaired(fresh)) => {
                                repaired_keys.push(k.clone());
                                refreshed_entries.push((k, fresh));
                                continue;
                            }
                            Some(RowDecodeOutcome::Unrecoverable) => {}
                            None => {
                                applied_deletes.push(k);
                                continue;
                            }
                        }
                    }
                }
                entry.updated_at_ms = entry
                    .updated_at_ms
                    .max(now_ms)
                    .max(orig_rev.0.saturating_add(1));
                match execute_upsert(&mut ins_stmt, &entry) {
                    Ok(()) => applied_updates.push((k, entry)),
                    Err(err) if is_too_big_error(&err) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        tx.commit()?;

        let changed = !applied_deletes.is_empty()
            || !applied_updates.is_empty()
            || !refreshed_entries.is_empty();
        for k in applied_deletes {
            entries.remove(&k);
        }
        for (k, next) in applied_updates {
            entries.insert(k, next);
        }
        for (k, fresh) in refreshed_entries {
            entries.insert(k, fresh);
        }
        Ok(PruneOutcome {
            changed,
            repaired_keys,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::types::{UsageSpeed, UsageTokenTotals};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "ai_usage_cache_test_{tag}_{}_{}",
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create tempdir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_record(ts: i64) -> UsageRecord {
        UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: ts,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: "sess-1".into(),
            project: Some("/Users/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 100,
                cached_input_tokens: 200,
                cache_creation_tokens: 50,
                output_tokens: 40,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: Some("k1".into()),
        }
    }

    #[test]
    fn sqlite_cache_roundtrip_preserves_guard_hash_and_project() {
        let dir = TestTempDir::new("roundtrip");
        let db_path = dir.path().join("usage-cache.db");

        let guard = 0xDEAD_BEEF_CAFE_BABEu64;
        let entry = CachedFileEntry {
            key: "/tmp/transcript.jsonl".into(),
            provider: UsageProviderKind::Codex,
            file_size: 4096,
            mtime_ms: 1_795_000_000_000,
            next_offset: 4096,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: Some(guard),
            fingerprint: None,
            codex_state: Some(CodexScanState {
                session_id: "sess-1".into(),
                model: "gpt-5".into(),
                cwd: Some("/Users/dev/app".into()),
                ..Default::default()
            }),
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_001_000,
        };

        {
            let mut cache = UsageSqlCache::open_at(&db_path).expect("open cache");
            cache.upsert_batch(&[entry]).expect("upsert");
        }

        let cache = UsageSqlCache::open_at(&db_path).expect("reopen cache");
        let loaded = cache.load_all_entries().expect("load all");
        assert_eq!(loaded.len(), 1);
        let got = loaded.get("/tmp/transcript.jsonl").expect("entry");
        assert_eq!(got.guard_hash, Some(guard));
        assert_eq!(got.provider, UsageProviderKind::Codex);
        assert_eq!(got.records.len(), 1);
        assert_eq!(got.records[0].project.as_deref(), Some("/Users/dev/app"));
        assert_eq!(
            got.codex_state.as_ref().and_then(|s| s.cwd.as_deref()),
            Some("/Users/dev/app")
        );
    }

    #[test]
    fn sqlite_cache_resets_when_schema_version_differs() {
        let dir = TestTempDir::new("schema_v2");
        let db_path = dir.path().join("usage-cache.db");

        {
            let conn = Connection::open(&db_path).expect("raw open");
            conn.execute_batch(
                "PRAGMA user_version = 1;
                 CREATE TABLE cached_files (key TEXT PRIMARY KEY);",
            )
            .expect("seed v1");
            conn.execute("INSERT INTO cached_files (key) VALUES ('old')", [])
                .expect("insert v1");
        }

        let cache = UsageSqlCache::open_at(&db_path).expect("upgrade to v2");
        let loaded = cache.load_all_entries().expect("load after reset");
        assert!(loaded.is_empty());
    }

    #[test]
    fn sqlite_cache_prune_expired_removes_old_missing_entries() {
        let dir = TestTempDir::new("prune");
        let db_path = dir.path().join("usage-cache.db");
        let now_ms = 1_795_200_000_000i64;
        let old_ts = now_ms - 10 * DAY_MS;

        let mut map = HashMap::new();
        map.insert(
            "/nonexistent/old.jsonl".into(),
            CachedFileEntry {
                key: "/nonexistent/old.jsonl".into(),
                provider: UsageProviderKind::Claude,
                file_size: 100,
                mtime_ms: old_ts,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![sample_record(old_ts)],
                updated_at_ms: old_ts,
            },
        );

        let mut cache = UsageSqlCache::open_at(&db_path).expect("open");
        let entries_vec: Vec<_> = map.values().cloned().collect();
        cache.upsert_batch(&entries_vec).expect("upsert");
        cache
            .prune_expired(&mut map, Some(5), now_ms)
            .expect("prune");
        assert!(map.is_empty());
        assert!(cache.load_all_entries().expect("reload").is_empty());
    }

    #[test]
    fn sqlite_cache_persists_scanned_since_ms_and_updates_it_on_prune() {
        let dir = TestTempDir::new("scanned_since");
        let db_path = dir.path().join("usage-cache.db");
        let live_file = dir.path().join("live.jsonl");
        fs::write(&live_file, "{}\n").unwrap();
        let live_key = live_file.to_string_lossy().into_owned();

        let now_ms = 1_795_200_000_000i64;
        let old_ts = now_ms - 10 * DAY_MS;
        let recent_ts = now_ms - DAY_MS;
        let initial_since = now_ms - 30 * DAY_MS;

        let mut map = HashMap::new();
        map.insert(
            live_key.clone(),
            CachedFileEntry {
                key: live_key.clone(),
                provider: UsageProviderKind::Claude,
                file_size: 3,
                mtime_ms: recent_ts,
                next_offset: 3,
                scanned_since_ms: initial_since,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![sample_record(old_ts), sample_record(recent_ts)],
                updated_at_ms: recent_ts,
            },
        );

        let mut cache = UsageSqlCache::open_at(&db_path).expect("open");
        let entries_vec: Vec<_> = map.values().cloned().collect();
        cache.upsert_batch(&entries_vec).expect("upsert");

        let reloaded = cache.load_all_entries().expect("reload before prune");
        assert_eq!(reloaded[&live_key].scanned_since_ms, initial_since);

        cache
            .prune_expired(&mut map, Some(5), now_ms)
            .expect("prune");
        let expected_cutoff = now_ms - 5 * DAY_MS;
        assert_eq!(map[&live_key].records.len(), 1);
        assert_eq!(map[&live_key].scanned_since_ms, expected_cutoff);

        let after_prune = cache.load_all_entries().expect("reload after prune");
        assert_eq!(after_prune[&live_key].scanned_since_ms, expected_cutoff);
    }

    #[test]
    fn sqlite_cache_recovery_rebuilds_corrupt_db_without_deleting_busy_db() {
        let dir = TestTempDir::new("recovery");
        let corrupt_path = dir.path().join("corrupt.db");
        fs::write(&corrupt_path, b"not a valid sqlite file at all").unwrap();

        let recovered = UsageSqlCache::open_with_recovery(&corrupt_path).expect("recover corrupt");
        assert!(recovered.load_all_entries().expect("empty").is_empty());

        let live_path = dir.path().join("live.db");
        {
            let mut cache = UsageSqlCache::open_at(&live_path).expect("seed live");
            cache
                .upsert_batch(&[CachedFileEntry {
                    key: "/tmp/keep.jsonl".into(),
                    provider: UsageProviderKind::Claude,
                    file_size: 10,
                    mtime_ms: 1_795_000_000_000,
                    next_offset: 10,
                    scanned_since_ms: 0,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: None,
                    codex_state: None,
                    pi_state: None,
                    ag_unit: None,
                    records: vec![sample_record(1_795_000_000_000)],
                    updated_at_ms: 1_795_000_000_000,
                }])
                .expect("upsert");
        }

        let locker = Connection::open(&live_path).expect("open locker");
        locker
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE;
                 BEGIN EXCLUSIVE;
                 DELETE FROM cached_files WHERE key = '__nonexistent__';",
            )
            .expect("acquire exclusive lock");
        let err = UsageSqlCache::open_with_recovery(&live_path);
        assert!(err.is_err(), "busy lock should error instead of deleting");
        locker
            .execute_batch("ROLLBACK; PRAGMA locking_mode = NORMAL;")
            .expect("release lock");
        drop(locker);

        let after = UsageSqlCache::open_at(&live_path).expect("reopen after lock");
        assert_eq!(after.load_all_entries().expect("reload").len(), 1);
    }

    #[test]
    fn compact_binary_codec_roundtrips_all_variants_and_rejects_corrupt_blobs() {
        let records = vec![
            UsageRecord {
                provider: UsageProviderKind::Claude,
                timestamp_ms: 1_795_000_000_000,
                model: "claude-opus-4-6".into(),
                rate_model: None,
                session_id: "s1".into(),
                project: Some("/Users/dev/app".into()),
                totals: UsageTokenTotals {
                    uncached_input_tokens: 100,
                    cached_input_tokens: 5_000,
                    cache_creation_tokens: 400,
                    output_tokens: 250,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 150,
                reported_cost_usd: Some(0.123456),
                speed: UsageSpeed::Fast,
                dedupe_key: Some("m1:r1".into()),
            },
            UsageRecord {
                provider: UsageProviderKind::Muse,
                timestamp_ms: 1_794_999_000_000,
                model: "gemini-3.5-flash".into(),
                rate_model: Some("gemini-3.5-flash-base".into()),
                session_id: "".into(),
                project: None,
                totals: UsageTokenTotals {
                    uncached_input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 90,
                    reasoning_tokens: 45,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Ultrafast,
                dedupe_key: None,
            },
        ];
        let encoded = encode_records_bin(&records);
        let mut pool = FxHashSet::default();
        let decoded = decode_records_bin(&encoded, &mut pool).expect("decode valid");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].provider, UsageProviderKind::Claude);
        assert_eq!(decoded[0].speed, UsageSpeed::Fast);
        assert_eq!(decoded[0].cache_creation_1h_tokens, 150);
        assert_eq!(decoded[0].reported_cost_usd, Some(0.123456));
        assert_eq!(decoded[0].dedupe_key.as_deref(), Some("m1:r1"));
        assert_eq!(decoded[1].provider, UsageProviderKind::Muse);
        assert_eq!(decoded[1].timestamp_ms, 1_794_999_000_000);
        assert_eq!(
            decoded[1].rate_model.as_deref(),
            Some("gemini-3.5-flash-base")
        );
        assert_eq!(decoded[1].totals.reasoning_tokens, 45);
        assert_eq!(decoded[1].speed, UsageSpeed::Ultrafast);

        assert!(decode_records_bin(&[], &mut pool).is_none());
        assert!(decode_records_bin(&[99, 0, 0], &mut pool).is_none());
        assert!(decode_records_bin(&encoded[..encoded.len() - 3], &mut pool).is_none());
        assert!(decode_records_bin(&[1, 0xff, 0xff, 0xff, 0xff, 0x0f], &mut pool).is_none());
    }

    #[test]
    fn ag_unit_binary_codec_roundtrips_and_rejects_corrupt_blobs() {
        let mut models = HashMap::new();
        models.insert(1, Some("claude-opus-4-6".to_string()));
        models.insert(2, None);
        let unit = AntigravityDbCacheUnit {
            candidates: vec![AntigravityCandidate {
                record: sample_record(1_795_000_000_000),
                model_id: 1,
                model_quality: 2,
                keys: vec!["k-a".into(), "k-b".into()],
                timestamp_quality: 3,
            }],
            models,
            project: Some("/Users/dev/ag-proj".into()),
        };

        let encoded = encode_ag_unit_bin(&unit);
        let mut pool = FxHashSet::default();
        let decoded = decode_ag_unit_bin(&encoded, &mut pool).expect("decode valid ag unit");
        assert_eq!(decoded.project.as_deref(), Some("/Users/dev/ag-proj"));
        assert_eq!(decoded.models.len(), 2);
        assert_eq!(
            decoded.models.get(&1).and_then(|v| v.as_deref()),
            Some("claude-opus-4-6")
        );
        assert_eq!(decoded.models.get(&2), Some(&None));
        assert_eq!(decoded.candidates.len(), 1);
        assert_eq!(decoded.candidates[0].model_id, 1);
        assert_eq!(decoded.candidates[0].model_quality, 2);
        assert_eq!(decoded.candidates[0].timestamp_quality, 3);
        assert_eq!(decoded.candidates[0].keys, vec!["k-a", "k-b"]);
        assert_eq!(decoded.candidates[0].record.timestamp_ms, 1_795_000_000_000);

        assert!(decode_ag_unit_bin(&[], &mut pool).is_none());
        assert!(decode_ag_unit_bin(&[99, 0], &mut pool).is_none());
        assert!(decode_ag_unit_bin(&encoded[..encoded.len() - 2], &mut pool).is_none());

        let mut models_rev = HashMap::new();
        models_rev.insert(2, None);
        models_rev.insert(1, Some("claude-opus-4-6".to_string()));
        let unit_rev = AntigravityDbCacheUnit {
            candidates: unit.candidates,
            models: models_rev,
            project: unit.project,
        };
        assert_eq!(encoded, encode_ag_unit_bin(&unit_rev));
    }

    #[test]
    fn binary_codec_rejects_oversized_counts_bad_flags_bad_cost_without_pool_pollution() {
        let mut pool = FxHashSet::default();
        let before = pool.len();

        let bad_count = [1u8, 1, 5, b'l', b'e', b'a', b'k', b'1', 0x80, 0x01, 0, 0];
        assert!(decode_records_bin(&bad_count, &mut pool).is_none());
        assert_eq!(pool.len(), before);

        let mut rec = sample_record(1_795_000_000_000);
        rec.reported_cost_usd = Some(1.25);
        let valid = encode_records_bin(&[rec]);
        let mut bad_flags2 = valid.clone();
        let str_section_end = {
            let mut pos = 1;
            let sc = read_uvarint(&valid, &mut pos).unwrap();
            for _ in 0..sc {
                let len = read_uvarint(&valid, &mut pos).unwrap() as usize;
                pos += len;
            }
            let _ = read_uvarint(&valid, &mut pos).unwrap();
            pos
        };
        bad_flags2[str_section_end + 1] |= 0x20;
        assert!(decode_records_bin(&bad_flags2, &mut pool).is_none());
        assert_eq!(pool.len(), before);

        let mut neg_rec = sample_record(1_795_000_000_000);
        neg_rec.reported_cost_usd = Some(-0.5);
        let sanitized_blob = encode_records_bin(&[neg_rec]);
        let sanitized_decoded = decode_records_bin(&sanitized_blob, &mut pool).unwrap();
        assert_eq!(sanitized_decoded.len(), 1);
        assert!(sanitized_decoded[0].reported_cost_usd.is_none());

        let mut raw_neg_blob = valid.clone();
        let cost_offset = raw_neg_blob.len() - 8;
        raw_neg_blob[cost_offset..].copy_from_slice(&(-0.5f64).to_le_bytes());
        let before_neg = pool.len();
        assert!(decode_records_bin(&raw_neg_blob, &mut pool).is_none());
        assert_eq!(pool.len(), before_neg);

        let mixed_ts_blob =
            encode_records_bin(&[sample_record(0), sample_record(1_795_000_000_000)]);
        let (filtered_recs, was_filtered) =
            decode_records_bin_filtered(&mixed_ts_blob, &mut pool).expect("filter bad ts");
        assert!(was_filtered);
        assert_eq!(filtered_recs.len(), 1);
        assert_eq!(filtered_recs[0].timestamp_ms, 1_795_000_000_000);
    }

    #[test]
    fn sqlite_cache_migrates_v3_preserving_deleted_transcript_and_ag_unit() {
        let dir = TestTempDir::new("migrate_v3");
        let db_path = dir.path().join("usage-cache.db");

        {
            let conn = Connection::open(&db_path).expect("seed v3");
            conn.execute_batch(
                "PRAGMA user_version = 3;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_json TEXT,
                    records_json TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .expect("create v3");
            let deleted_json = r#"[{"provider":"claude","timestamp_ms":1795000000000,"model":"claude-opus-4-6","session_id":"s-del","project":"/Users/dev/deleted","totals":{"uncached_input_tokens":500,"cached_input_tokens":1000,"cache_creation_tokens":0,"output_tokens":200,"reasoning_tokens":0},"reported_cost_usd":0.42,"speed":"fast","dedupe_key":"dk1"}]"#;
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',1234,1795000000000,1234,99,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/deleted-transcript.jsonl", deleted_json],
            )
            .expect("insert deleted transcript");
            let ag_json = r#"{"candidates":[{"record":{"provider":"antigravity","timestamp_ms":1795000000000,"model":"gemini-4-neon","session_id":"ag1","project":"/Users/dev/ag","totals":{"uncached_input_tokens":300,"cached_input_tokens":0,"cache_creation_tokens":0,"output_tokens":50,"reasoning_tokens":0}},"model_id":7,"model_quality":3,"keys":["k1"],"timestamp_quality":2}],"models":{"7":"gemini-4-neon"},"project":"/Users/dev/ag"}"#;
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'antigravity',2048,1795000000000,2048,NULL,'fp1',NULL,NULL,?2,'[]',1795000001000)",
                params!["/nonexistent/state.vscdb", ag_json],
            )
            .expect("insert ag unit");
        }

        let cache = UsageSqlCache::open_at(&db_path).expect("migrate v3 to v6");
        let ver: u32 = cache
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CACHE_SCHEMA_VERSION);

        let loaded = cache.load_all_entries().expect("load migrated");
        assert_eq!(loaded.len(), 2);
        let claude = loaded
            .get("/nonexistent/deleted-transcript.jsonl")
            .expect("retained deleted transcript");
        assert_eq!(claude.scanned_since_ms, i64::MAX);
        assert_eq!(claude.records.len(), 1);
        assert_eq!(claude.records[0].model.as_ref(), "claude-opus-4-6");
        assert_eq!(claude.records[0].totals.uncached_input_tokens, 500);
        assert_eq!(claude.records[0].reported_cost_usd, Some(0.42));
        assert_eq!(claude.records[0].speed, UsageSpeed::Fast);

        let ag = loaded
            .get("/nonexistent/state.vscdb")
            .expect("retained ag unit");
        assert_eq!(ag.scanned_since_ms, i64::MAX);
        let unit = ag.ag_unit.as_ref().expect("migrated ag_unit_blob");
        assert_eq!(unit.candidates.len(), 1);
        assert_eq!(unit.candidates[0].model_id, 7);
        assert_eq!(unit.project.as_deref(), Some("/Users/dev/ag"));
    }

    #[test]
    fn sqlite_cache_migrates_v5_and_v6_isolates_bad_rows_and_forces_parser_rescan() {
        let dir = TestTempDir::new("migrate_v5_v6");

        let v5_path = dir.path().join("v5.db");
        {
            let conn = Connection::open(&v5_path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 5;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_json TEXT,
                    records_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            let rec_blob = encode_records_bin(&[sample_record(1_795_000_000_000)]);
            let ag_json = r#"{"candidates":[{"record":{"provider":"antigravity","timestamp_ms":1795000000000,"model":"gemini-4-neon","session_id":"ag1","project":"/Users/dev/ag","totals":{"uncached_input_tokens":300,"cached_input_tokens":0,"cache_creation_tokens":0,"output_tokens":50,"reasoning_tokens":0}},"model_id":7,"model_quality":3,"keys":["k1"],"timestamp_quality":2}],"models":{"7":"gemini-4-neon"},"project":"/Users/dev/ag"}"#;
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,5000,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v5-claude.jsonl", rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'antigravity',200,1795000000000,200,5000,NULL,'fp1',NULL,NULL,?2,?3,1795000001000)",
                params!["/nonexistent/v5-state.vscdb", ag_json, encode_records_bin(&[])],
            )
            .unwrap();
        }
        let v5_migrated = UsageSqlCache::open_at(&v5_path)
            .unwrap()
            .load_all_entries()
            .unwrap();
        assert_eq!(v5_migrated.len(), 2);
        assert_eq!(
            v5_migrated["/nonexistent/v5-claude.jsonl"].scanned_since_ms,
            5000
        );
        assert_eq!(
            v5_migrated["/nonexistent/v5-state.vscdb"].scanned_since_ms,
            i64::MAX
        );
        assert_eq!(
            v5_migrated["/nonexistent/v5-state.vscdb"]
                .ag_unit
                .as_ref()
                .unwrap()
                .candidates
                .len(),
            1
        );

        let v6_path = dir.path().join("v6.db");
        {
            let conn = Connection::open(&v6_path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 6;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_blob BLOB,
                    records_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            let rec_blob = encode_records_bin(&[sample_record(1_795_000_000_000)]);
            let old_codex_state = serde_json::to_string(&CodexScanState {
                session_id: "s-cx".into(),
                suppressing_fork_copies: true,
                fork_copy_anchor_ms: 1_795_000_000_000,
                ..Default::default()
            })
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,7777,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v6-claude.jsonl", &rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'opencode',200,1795000000000,200,7777,NULL,'fp-oc',NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v6-opencode.db", &rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'codex',300,1795000000000,300,7777,42,NULL,?2,NULL,NULL,?3,1795000001000)",
                params!["/nonexistent/v6-codex.jsonl", &old_codex_state, &rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,'not-an-int',100,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v6-bad-meta.jsonl", &rec_blob],
            )
            .unwrap();
            let mixed_muse_blob =
                encode_records_bin(&[sample_record(0), sample_record(1_795_000_000_000)]);
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'muse',100,1795000000000,100,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v6-muse-epoch0.jsonl", &mixed_muse_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v6-corrupt-blob.jsonl", b"not-a-valid-blob".as_slice()],
            )
            .unwrap();
        }
        let v6_migrated = UsageSqlCache::open_at(&v6_path)
            .unwrap()
            .load_all_entries()
            .unwrap();
        assert_eq!(v6_migrated.len(), 5);
        assert!(!v6_migrated.contains_key("/nonexistent/v6-corrupt-blob.jsonl"));
        assert_eq!(
            v6_migrated["/nonexistent/v6-bad-meta.jsonl"].scanned_since_ms,
            i64::MAX
        );
        assert_eq!(
            v6_migrated["/nonexistent/v6-bad-meta.jsonl"].records.len(),
            1
        );
        assert_eq!(
            v6_migrated["/nonexistent/v6-muse-epoch0.jsonl"]
                .records
                .len(),
            1
        );
        assert_eq!(
            v6_migrated["/nonexistent/v6-muse-epoch0.jsonl"].records[0].timestamp_ms,
            1_795_000_000_000
        );
        assert_eq!(
            v6_migrated["/nonexistent/v6-claude.jsonl"].scanned_since_ms,
            7777
        );
        assert_eq!(
            v6_migrated["/nonexistent/v6-opencode.db"].scanned_since_ms,
            i64::MAX
        );
        assert_eq!(
            v6_migrated["/nonexistent/v6-codex.jsonl"].scanned_since_ms,
            i64::MAX
        );
        assert!(
            v6_migrated["/nonexistent/v6-codex.jsonl"]
                .codex_state
                .is_none()
        );
        assert_eq!(v6_migrated["/nonexistent/v6-codex.jsonl"].records.len(), 1);
        let v7_path = dir.path().join("v7.db");
        {
            let conn = Connection::open(&v7_path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 7;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_blob BLOB,
                    records_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            let rec_blob = encode_records_bin(&[sample_record(1_795_000_000_000)]);
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,4444,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v7-claude.jsonl", &rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'opencode',200,1795000000000,200,4444,NULL,'fp-oc',NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v7-opencode.db", &rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'codex',300,1795000000000,300,4444,42,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v7-codex.jsonl", &rec_blob],
            )
            .unwrap();
        }
        let v7_migrated = UsageSqlCache::open_at(&v7_path)
            .unwrap()
            .load_all_entries()
            .unwrap();
        assert_eq!(
            v7_migrated["/nonexistent/v7-claude.jsonl"].scanned_since_ms,
            4444
        );
        assert_eq!(
            v7_migrated["/nonexistent/v7-opencode.db"].scanned_since_ms,
            i64::MAX
        );
        assert_eq!(
            v7_migrated["/nonexistent/v7-codex.jsonl"].scanned_since_ms,
            i64::MAX
        );

        let v8_path = dir.path().join("v8.db");
        {
            let conn = Connection::open(&v8_path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 8;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
                    oversized_lines INTEGER NOT NULL DEFAULT 0,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_blob BLOB,
                    records_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            let rec_blob = encode_records_bin(&[sample_record(1_795_000_000_000)]);
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,4444,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v8-claude.jsonl", &rec_blob],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'opencode',200,1795000000000,200,4444,0,NULL,'fp-oc',NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/v8-opencode.db", &rec_blob],
            )
            .unwrap();
            let v8_codex_state = serde_json::to_string(&CodexScanState {
                session_id: "s-v8".into(),
                suppressing_fork_copies: true,
                fork_copy_anchor_ms: 1_795_000_000_000,
                ..Default::default()
            })
            .unwrap();
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'codex',300,1795000000000,300,4444,0,42,NULL,?2,NULL,NULL,?3,1795000001000)",
                params!["/nonexistent/v8-codex.jsonl", &v8_codex_state, &rec_blob],
            )
            .unwrap();
        }
        let v8_wal_reader = Connection::open(&v8_path).unwrap();
        v8_wal_reader
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 BEGIN DEFERRED;
                 SELECT count(*) FROM cached_files;",
            )
            .unwrap();
        {
            let v8_wal_writer = Connection::open(&v8_path).unwrap();
            v8_wal_writer
                .execute_batch("PRAGMA wal_autocheckpoint = 0;")
                .unwrap();
            let rec_blob = encode_records_bin(&[sample_record(1_795_000_000_000)]);
            v8_wal_writer
                .execute(
                    "INSERT INTO cached_files VALUES (?1,'claude',150,1795000000000,150,4444,0,NULL,NULL,NULL,NULL,NULL,?2,1795000002000)",
                    params!["/nonexistent/v8-wal-only.jsonl", &rec_blob],
                )
                .unwrap();
        }
        assert!(sqlite_sidecar_path(&v8_path, "-wal").exists());
        let old_v7_backup = sqlite_sidecar_path(&v8_path, ".v7-backup");
        fs::write(&old_v7_backup, b"stale-v7").unwrap();
        let v8_cache = UsageSqlCache::open_at(&v8_path).unwrap();
        drop(v8_wal_reader);
        let v8_backup = sqlite_sidecar_path(&v8_path, ".v8-backup");
        assert!(v8_backup.exists());
        assert!(!old_v7_backup.exists());
        let backup_conn = Connection::open(&v8_backup).unwrap();
        let backup_ver: u32 = backup_conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let backup_rows: i64 = backup_conn
            .query_row("SELECT count(*) FROM cached_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(backup_ver, 8);
        assert_eq!(backup_rows, 4);
        drop(backup_conn);
        let raw_v8_codex_sql: Option<String> = v8_cache
            .conn()
            .query_row(
                "SELECT codex_state_json FROM cached_files WHERE key = '/nonexistent/v8-codex.jsonl'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(raw_v8_codex_sql.is_none());
        let v8_migrated = v8_cache.load_all_entries().unwrap();
        assert_eq!(
            v8_migrated["/nonexistent/v8-claude.jsonl"].scanned_since_ms,
            4444
        );
        assert_eq!(
            v8_migrated["/nonexistent/v8-opencode.db"].scanned_since_ms,
            i64::MAX
        );
        assert_eq!(
            v8_migrated["/nonexistent/v8-codex.jsonl"].scanned_since_ms,
            i64::MAX
        );
        assert!(
            v8_migrated["/nonexistent/v8-codex.jsonl"]
                .codex_state
                .is_none()
        );

        let future_path = dir.path().join("future.db");
        {
            let conn = Connection::open(&future_path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA user_version = {};
                 CREATE TABLE cached_files (key TEXT PRIMARY KEY, val TEXT);",
                CACHE_SCHEMA_VERSION + 1
            ))
            .unwrap();
            conn.execute("INSERT INTO cached_files VALUES ('keep-me', 'v10')", [])
                .unwrap();
        }
        assert!(UsageSqlCache::open_with_recovery(&future_path).is_err());
        let verify_future = Connection::open(&future_path).unwrap();
        let future_jm: String = verify_future
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(future_jm.to_ascii_lowercase(), "delete");
        let kept: String = verify_future
            .query_row(
                "SELECT val FROM cached_files WHERE key = 'keep-me'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, "v10");

        let missing_col_path = dir.path().join("missing_col.db");
        {
            let conn = Connection::open(&missing_col_path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 6;
                 CREATE TABLE cached_files (key TEXT PRIMARY KEY, records_blob BLOB NOT NULL);",
            )
            .unwrap();
        }
        assert!(
            UsageSqlCache::open_at(&missing_col_path)
                .unwrap()
                .load_all_entries()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn sqlite_cache_isolates_malformed_scalar_row_and_keeps_prune_atomic_on_busy_lock() {
        let dir = TestTempDir::new("scalar_and_atomic_prune");
        let db_path = dir.path().join("usage-cache.db");
        let now_ms = 1_795_200_000_000i64;
        let old_ts = now_ms - 10 * DAY_MS;
        assert_eq!(retention_cutoff_ms(Some(0), now_ms), None);

        let journal_sidecar = sqlite_sidecar_path(&db_path, "-journal");
        fs::write(&journal_sidecar, b"corrupt hot journal").unwrap();
        let mut cache = UsageSqlCache::reset_and_open(&db_path).unwrap();
        assert!(!journal_sidecar.exists());
        let has_backup = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
        assert!(has_backup);

        let good = CachedFileEntry {
            key: "/nonexistent/good.jsonl".into(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: old_ts,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 2,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(old_ts)],
            updated_at_ms: old_ts,
        };
        cache.upsert_batch(std::slice::from_ref(&good)).unwrap();
        cache
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,'bad-mtime',100,0,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/meta-damaged.jsonl", encode_records_bin(&[sample_record(now_ms)])],
            )
            .unwrap();
        cache
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,0,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/repaired.jsonl", b"corrupt-blob-1".as_slice()],
            )
            .unwrap();
        cache
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,0,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                params!["/nonexistent/bad-blob.jsonl", b"corrupt-blob-2".as_slice()],
            )
            .unwrap();

        let locker = Connection::open(&db_path).unwrap();
        locker
            .execute_batch(
                "BEGIN IMMEDIATE;
                 DELETE FROM cached_files WHERE key = '__none__';",
            )
            .unwrap();
        let busy_load = cache.load_all_entries_and_purge_corrupt().unwrap();
        assert_eq!(busy_load.entries.len(), 2);
        assert!(!busy_load.corrupt_needs_recovery);
        assert_eq!(busy_load.pending_purge_rowids.len(), 2);
        assert_eq!(
            busy_load.repaired_keys,
            vec!["/nonexistent/meta-damaged.jsonl".to_string()]
        );
        assert_eq!(
            busy_load.entries["/nonexistent/meta-damaged.jsonl"].scanned_since_ms,
            i64::MAX
        );
        assert_eq!(
            busy_load.entries["/nonexistent/meta-damaged.jsonl"]
                .records
                .len(),
            1
        );
        assert_eq!(
            busy_load.entries["/nonexistent/good.jsonl"].oversized_lines,
            2
        );

        let mut loaded = busy_load.entries;
        assert!(cache.prune_expired(&mut loaded, Some(5), now_ms).is_err());
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["/nonexistent/good.jsonl"].records.len(), 1);

        locker.execute_batch("ROLLBACK;").unwrap();
        drop(locker);

        let repaired = CachedFileEntry {
            key: "/nonexistent/repaired.jsonl".into(),
            ..good.clone()
        };
        cache.upsert_batch(std::slice::from_ref(&repaired)).unwrap();
        cache
            .delete_corrupt_rowids(&busy_load.pending_purge_rowids)
            .unwrap();
        let after_purge = cache.load_all_entries().unwrap();
        assert_eq!(after_purge.len(), 3);
        assert!(after_purge.contains_key("/nonexistent/good.jsonl"));
        assert!(after_purge.contains_key("/nonexistent/meta-damaged.jsonl"));
        assert!(after_purge.contains_key("/nonexistent/repaired.jsonl"));

        assert!(
            cache
                .prune_expired(&mut loaded, Some(5), now_ms)
                .unwrap()
                .changed
        );
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("/nonexistent/meta-damaged.jsonl"));

        let ag_old = CachedFileEntry {
            key: "/nonexistent/ag-a.db".into(),
            provider: UsageProviderKind::Antigravity,
            file_size: 100,
            mtime_ms: old_ts,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("fp-a".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![AntigravityCandidate {
                    record: sample_record(old_ts),
                    model_id: 1,
                    model_quality: 4,
                    keys: vec!["antigravity:11:shared-k".into()],
                    timestamp_quality: 2,
                }],
                models: HashMap::new(),
                project: None,
            }),
            records: Vec::new(),
            updated_at_ms: old_ts,
        };
        let ag_fallback_today = CachedFileEntry {
            key: "/nonexistent/ag-b.db".into(),
            provider: UsageProviderKind::Antigravity,
            file_size: 100,
            mtime_ms: now_ms,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("fp-b".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![AntigravityCandidate {
                    record: sample_record(now_ms - 1_000),
                    model_id: 1,
                    model_quality: 4,
                    keys: vec!["antigravity:11:shared-k".into()],
                    timestamp_quality: 0,
                }],
                models: HashMap::new(),
                project: None,
            }),
            records: Vec::new(),
            updated_at_ms: now_ms,
        };
        let mut ag_map = HashMap::new();
        ag_map.insert(ag_old.key.clone(), ag_old.clone());
        ag_map.insert(ag_fallback_today.key.clone(), ag_fallback_today.clone());
        cache.upsert_batch(&[ag_old, ag_fallback_today]).unwrap();
        assert!(
            cache
                .prune_expired(&mut ag_map, Some(5), now_ms)
                .unwrap()
                .changed
        );
        assert!(ag_map.is_empty());
    }

    #[test]
    fn legacy_migration_salvages_readable_rows_and_bounds_corrupt_backups() {
        let dir = TestTempDir::new("legacy_corrupt_salvage");
        let db_path = dir.path().join("usage-cache.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA user_version = 6;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_blob BLOB,
                    records_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            for i in 0..40 {
                let mut recs = Vec::new();
                for j in 0..8 {
                    let mut r = sample_record(1_795_000_000_000 + (i * 100 + j) as i64);
                    r.model = format!("claude-opus-5-5-pad-{i:02}-{j:02}").into();
                    r.session_id = format!("sess-{i:02}-padding-for-multipage-v6").into();
                    r.project = Some(format!("/Users/dev/v6-proj-{i:02}/sub").into());
                    recs.push(r);
                }
                let blob = encode_records_bin(&recs);
                conn.execute(
                    "INSERT INTO cached_files VALUES (?1,'claude',4096,1795000000000,4096,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                    params![format!("/nonexistent/v6-pad-{i:02}.jsonl"), blob],
                )
                .unwrap();
            }
        }
        let mut bytes = fs::read(&db_path).unwrap();
        assert!(bytes.len() >= 16_384);
        let tail = bytes.len() - 4_096;
        for b in &mut bytes[tail..] {
            *b = 0xFF;
        }
        fs::write(&db_path, &bytes).unwrap();

        let recovered = UsageSqlCache::open_with_recovery(&db_path).expect("salvage v6");
        let ver: u32 = recovered
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CACHE_SCHEMA_VERSION);
        let entries = recovered.load_all_entries().unwrap();
        assert!(!entries.is_empty());
        assert!(entries.len() < 40);
        drop(recovered);

        for i in 0..4 {
            fs::write(&db_path, format!("corrupt-payload-{i}")).unwrap();
            let _ = UsageSqlCache::reset_and_open(&db_path).unwrap();
        }
        let backup_stems: HashSet<String> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with("usage-cache.db.corrupt-") {
                    return None;
                }
                Some(
                    name.strip_suffix("-wal")
                        .or_else(|| name.strip_suffix("-shm"))
                        .or_else(|| name.strip_suffix("-journal"))
                        .unwrap_or(&name)
                        .to_string(),
                )
            })
            .collect();
        assert!(backup_stems.len() <= MAX_CORRUPT_CACHE_BACKUPS);
    }

    #[test]
    fn prune_expired_preserves_live_ag_and_transitive_deleted_twin_without_resurrection() {
        let dir = TestTempDir::new("ag_live_retention");
        let db_path = dir.path().join("usage-cache.db");
        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();
        let now_ms = 1_795_200_000_000i64;
        let old_ts = now_ms - 10 * DAY_MS;

        let live_a_path = dir.path().join("live-a.pb");
        let live_b_path = dir.path().join("live-b.pb");
        fs::write(&live_a_path, b"live-a").unwrap();
        fs::write(&live_b_path, b"live-b").unwrap();

        let mk_ag = |key: String, ts: i64, q: u8, keys: Vec<&str>| CachedFileEntry {
            key,
            provider: UsageProviderKind::Antigravity,
            file_size: 100,
            mtime_ms: ts,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("fp".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![AntigravityCandidate {
                    record: sample_record(ts),
                    model_id: 1,
                    model_quality: 4,
                    keys: keys.into_iter().map(str::to_string).collect(),
                    timestamp_quality: q,
                }],
                models: HashMap::new(),
                project: None,
            }),
            records: Vec::new(),
            updated_at_ms: ts,
        };

        let live_a = mk_ag(
            live_a_path.to_string_lossy().into_owned(),
            old_ts,
            2,
            vec!["antigravity:11:k1"],
        );
        let live_b = mk_ag(
            live_b_path.to_string_lossy().into_owned(),
            now_ms - 1_000,
            0,
            vec!["antigravity:11:k1", "antigravity:11:k2"],
        );
        let deleted_bridge = mk_ag(
            "/nonexistent/del-bridge.pb".into(),
            old_ts,
            0,
            vec!["antigravity:11:k2", "antigravity:11:k3"],
        );
        let deleted_anchor = mk_ag(
            "/nonexistent/del-anchor.pb".into(),
            old_ts,
            2,
            vec!["antigravity:11:k3"],
        );
        let deleted_orphan = mk_ag(
            "/nonexistent/del-orphan.pb".into(),
            old_ts,
            2,
            vec!["antigravity:11:orphan"],
        );

        let all = vec![
            live_a.clone(),
            live_b.clone(),
            deleted_bridge.clone(),
            deleted_anchor.clone(),
            deleted_orphan.clone(),
        ];
        cache.upsert_batch(&all).unwrap();
        let mut entries: HashMap<String, CachedFileEntry> =
            all.into_iter().map(|e| (e.key.clone(), e)).collect();

        assert!(
            cache
                .prune_expired(&mut entries, Some(5), now_ms)
                .unwrap()
                .changed
        );
        assert!(!entries.contains_key("/nonexistent/del-orphan.pb"));
        assert!(entries.contains_key(&live_a.key));
        assert!(entries.contains_key(&live_b.key));
        assert!(entries.contains_key("/nonexistent/del-bridge.pb"));
        assert!(entries.contains_key("/nonexistent/del-anchor.pb"));
        assert_eq!(
            entries[&live_a.key]
                .ag_unit
                .as_ref()
                .unwrap()
                .candidates
                .len(),
            1
        );

        let cutoff = retention_cutoff_ms(Some(5), now_ms).unwrap();
        let units: Vec<&AntigravityDbCacheUnit> = entries
            .values()
            .filter_map(|e| e.ag_unit.as_ref())
            .collect();
        assert!(
            crate::usage::providers::antigravity::finalize_antigravity_units(&units, cutoff)
                .is_empty()
        );

        fs::remove_file(&live_a_path).unwrap();
        fs::remove_file(&live_b_path).unwrap();
        assert!(
            cache
                .prune_expired(&mut entries, Some(5), now_ms)
                .unwrap()
                .changed
        );
        assert!(entries.is_empty());
    }

    #[test]
    fn corrupt_backup_pruning_keeps_newest_over_old_unpadded_names_and_prune_respects_concurrent_writes()
     {
        let dir = TestTempDir::new("backup_order_and_occ");
        let db_path = dir.path().join("usage-cache.db");

        let old1 = dir.path().join("usage-cache.db.corrupt-1700000000000-0");
        let old2 = dir.path().join("usage-cache.db.corrupt-1700000001000-0");
        fs::write(&old1, b"oldest-unpadded").unwrap();
        fs::write(&old2, b"second-unpadded").unwrap();
        fs::write(&db_path, b"newest-corrupt-payload").unwrap();

        let _ = UsageSqlCache::reset_and_open(&db_path).unwrap();
        assert!(!old1.exists());
        assert!(old2.exists());
        let newest_survives = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("usage-cache.db.corrupt-")
            })
            .any(|e| fs::read(e.path()).ok().as_deref() == Some(b"newest-corrupt-payload"));
        assert!(newest_survives);

        let occ_path = dir.path().join("occ.db");
        let mut cache_a = UsageSqlCache::open_at(&occ_path).unwrap();
        let mut cache_b = UsageSqlCache::open_at(&occ_path).unwrap();
        let now_ms = 1_795_200_000_000i64;
        let old_ts = now_ms - 10 * DAY_MS;
        let key = "/nonexistent/shared-session.jsonl".to_string();
        let initial = CachedFileEntry {
            key: key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: old_ts,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(old_ts)],
            updated_at_ms: old_ts,
        };
        cache_a
            .upsert_batch(std::slice::from_ref(&initial))
            .unwrap();
        let mut stale_a = cache_a.load_all_entries().unwrap();

        let newer_b = CachedFileEntry {
            file_size: 250,
            mtime_ms: now_ms,
            next_offset: 250,
            records: vec![sample_record(old_ts), sample_record(now_ms - 1_000)],
            updated_at_ms: now_ms,
            ..initial
        };
        cache_b
            .upsert_batch(std::slice::from_ref(&newer_b))
            .unwrap();

        let _ = cache_a
            .prune_expired(&mut stale_a, Some(5), now_ms)
            .unwrap();
        let on_disk = cache_b.load_all_entries().unwrap();
        assert_eq!(on_disk[&key].records.len(), 2);
        assert_eq!(on_disk[&key].file_size, 250);
        assert_eq!(stale_a[&key].records.len(), 2);
        assert_eq!(stale_a[&key].file_size, 250);

        let upd_key = "/nonexistent/occ-update-conflict.jsonl".to_string();
        let del_key = "/nonexistent/occ-deleted-by-peer.jsonl".to_string();
        let recent_ts = now_ms - DAY_MS;
        let mk_mixed = |k: &str| CachedFileEntry {
            key: k.to_string(),
            provider: UsageProviderKind::Claude,
            file_size: 120,
            mtime_ms: recent_ts,
            next_offset: 120,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(old_ts), sample_record(recent_ts)],
            updated_at_ms: recent_ts,
        };
        let entry_upd = mk_mixed(&upd_key);
        let entry_del = mk_mixed(&del_key);
        cache_a
            .upsert_batch(&[entry_upd.clone(), entry_del])
            .unwrap();
        let mut stale_mixed_a = cache_a.load_all_entries().unwrap();

        let peer_updated = CachedFileEntry {
            file_size: 320,
            next_offset: 320,
            records: vec![
                sample_record(old_ts),
                sample_record(recent_ts),
                sample_record(now_ms - 500),
            ],
            updated_at_ms: now_ms,
            ..entry_upd
        };
        cache_b
            .upsert_batch(std::slice::from_ref(&peer_updated))
            .unwrap();
        cache_b
            .conn()
            .execute("DELETE FROM cached_files WHERE key = ?1", params![&del_key])
            .unwrap();

        let _ = cache_a
            .prune_expired(&mut stale_mixed_a, Some(5), now_ms)
            .unwrap();
        let after_occ = cache_b.load_all_entries().unwrap();
        assert_eq!(after_occ[&upd_key].records.len(), 3);
        assert_eq!(after_occ[&upd_key].file_size, 320);
        assert!(!after_occ.contains_key(&del_key));
        assert_eq!(stale_mixed_a[&upd_key].records.len(), 3);
        assert!(!stale_mixed_a.contains_key(&del_key));
    }

    #[test]
    fn middle_page_btree_corruption_salvages_both_sides_and_checked_upsert_preserves_newer_peer() {
        let dir = TestTempDir::new("mid_btree_and_checked_upsert");
        let v9_path = dir.path().join("mid-v9.db");
        {
            let mut cache = UsageSqlCache::open_at(&v9_path).unwrap();
            let mut batch = Vec::new();
            for i in 0..60 {
                let mut recs = Vec::new();
                for j in 0..6 {
                    let mut r = sample_record(1_795_000_000_000 + (i * 100 + j) as i64);
                    r.model = format!("claude-opus-5-5-mid-{i:02}-{j:02}").into();
                    r.session_id = format!("sess-{i:02}-middle-page-salvage-padding").into();
                    r.project = Some(format!("/Users/dev/mid-proj-{i:02}/sub").into());
                    recs.push(r);
                }
                batch.push(CachedFileEntry {
                    key: format!("/nonexistent/mid-v9-{i:02}.jsonl"),
                    provider: UsageProviderKind::Claude,
                    file_size: 4096,
                    mtime_ms: 1_795_000_000_000,
                    next_offset: 4096,
                    scanned_since_ms: 0,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: None,
                    codex_state: None,
                    pi_state: None,
                    ag_unit: None,
                    records: recs,
                    updated_at_ms: 1_795_000_001_000,
                });
            }
            cache.upsert_batch(&batch).unwrap();
            drop(cache);
            let conn = Connection::open(&v9_path).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        let mut bytes = fs::read(&v9_path).unwrap();
        assert!(bytes.len() >= 24_576);
        let mid_page = ((bytes.len() / 2) / 4096) * 4096;
        for b in &mut bytes[mid_page..mid_page + 4096] {
            *b = 0xFF;
        }
        fs::write(&v9_path, &bytes).unwrap();
        let mut cache_v9 = UsageSqlCache::open_at(&v9_path).unwrap();
        let load_res = cache_v9.load_all_entries_and_purge_corrupt().unwrap();
        assert!(load_res.corrupt_needs_recovery);
        assert!(
            load_res
                .entries
                .contains_key("/nonexistent/mid-v9-00.jsonl")
        );
        assert!(
            load_res
                .entries
                .contains_key("/nonexistent/mid-v9-59.jsonl")
        );
        drop(cache_v9);

        let salvaged_vec: Vec<CachedFileEntry> = load_res.entries.values().cloned().collect();
        let rebuilt = UsageSqlCache::reset_and_open_with_entries(&v9_path, &salvaged_vec).unwrap();
        let reloaded = rebuilt.load_all_entries().unwrap();
        assert_eq!(reloaded.len(), salvaged_vec.len());
        assert!(reloaded.contains_key("/nonexistent/mid-v9-00.jsonl"));
        assert!(reloaded.contains_key("/nonexistent/mid-v9-59.jsonl"));
        drop(rebuilt);

        let v6_mid_path = dir.path().join("mid-v6.db");
        {
            let conn = Connection::open(&v6_mid_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA user_version = 6;
                 CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    scanned_since_ms INTEGER NOT NULL DEFAULT 0,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    ag_unit_blob BLOB,
                    records_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            for i in 0..60 {
                let mut recs = Vec::new();
                for j in 0..6 {
                    let mut r = sample_record(1_795_000_000_000 + (i * 100 + j) as i64);
                    r.model = format!("claude-opus-5-5-v6mid-{i:02}-{j:02}").into();
                    r.session_id = format!("sess-{i:02}-v6-middle-page-salvage-pad").into();
                    r.project = Some(format!("/Users/dev/v6-mid-{i:02}/sub").into());
                    recs.push(r);
                }
                let blob = encode_records_bin(&recs);
                conn.execute(
                    "INSERT INTO cached_files VALUES (?1,'claude',4096,1795000000000,4096,0,NULL,NULL,NULL,NULL,NULL,?2,1795000001000)",
                    params![format!("/nonexistent/mid-v6-{i:02}.jsonl"), blob],
                )
                .unwrap();
            }
        }
        let mut v6_bytes = fs::read(&v6_mid_path).unwrap();
        assert!(v6_bytes.len() >= 24_576);
        let v6_mid_page = ((v6_bytes.len() / 2) / 4096) * 4096;
        for b in &mut v6_bytes[v6_mid_page..v6_mid_page + 4096] {
            *b = 0xFF;
        }
        fs::write(&v6_mid_path, &v6_bytes).unwrap();
        let v6_rebuilt = UsageSqlCache::open_with_recovery(&v6_mid_path).unwrap();
        let v6_entries = v6_rebuilt.load_all_entries().unwrap();
        assert!(v6_entries.contains_key("/nonexistent/mid-v6-00.jsonl"));
        assert!(v6_entries.contains_key("/nonexistent/mid-v6-59.jsonl"));

        let occ_flush_path = dir.path().join("occ-flush.db");
        let mut inst_a = UsageSqlCache::open_at(&occ_flush_path).unwrap();
        let mut inst_b = UsageSqlCache::open_at(&occ_flush_path).unwrap();
        let key = "/nonexistent/peer-race.jsonl".to_string();
        let stale_a = CachedFileEntry {
            key: key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: 1_795_000_001_000,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_001_000)],
            updated_at_ms: 1_795_000_001_000,
        };
        let newer_b = CachedFileEntry {
            file_size: 200,
            mtime_ms: 1_795_000_002_000,
            next_offset: 200,
            records: vec![
                sample_record(1_795_000_001_000),
                sample_record(1_795_000_002_000),
            ],
            updated_at_ms: 1_795_000_002_000,
            ..stale_a.clone()
        };
        inst_b.upsert_batch(std::slice::from_ref(&newer_b)).unwrap();
        let mut a_map = HashMap::from([(key.clone(), stale_a.clone())]);
        let mut a_revs: HashMap<String, Option<CacheRowRev>> = HashMap::new();
        let refreshed = inst_a
            .upsert_keys_checked(std::slice::from_ref(&key), &mut a_map, &mut a_revs)
            .unwrap();
        assert_eq!(refreshed.refreshed_keys, vec![key.clone()]);
        assert!(refreshed.deferred_keys.is_empty());
        assert_eq!(a_map[&key].next_offset, 200);
        assert_eq!(a_map[&key].records.len(), 2);
        let disk_after = inst_b.load_all_entries().unwrap();
        assert_eq!(disk_after[&key].next_offset, 200);
        assert_eq!(disk_after[&key].records.len(), 2);

        let restored_older = CachedFileEntry {
            file_size: 80,
            mtime_ms: 1_795_000_000_500,
            next_offset: 80,
            records: vec![sample_record(1_795_000_000_500)],
            updated_at_ms: 1_795_000_003_000,
            ..stale_a
        };
        a_map.insert(key.clone(), restored_older);
        let refreshed_back = inst_a
            .upsert_keys_checked(std::slice::from_ref(&key), &mut a_map, &mut a_revs)
            .unwrap();
        assert!(refreshed_back.refreshed_keys.is_empty());
        assert!(refreshed_back.deferred_keys.is_empty());
        assert_eq!(a_map[&key].file_size, 80);
        assert_eq!(inst_b.load_all_entries().unwrap()[&key].file_size, 80);

        let wal_key = "/nonexistent/oc.db".to_string();
        let wal_old = CachedFileEntry {
            key: wal_key.clone(),
            provider: UsageProviderKind::OpenCode,
            file_size: 4096,
            mtime_ms: 1_795_000_000_000,
            next_offset: 4096,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("4096:1795000000000/1024:1795000001000".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_001_000)],
            updated_at_ms: 1_795_000_001_000,
        };
        let wal_new = CachedFileEntry {
            fingerprint: Some("4096:1795000000000/2048:1795000005000".into()),
            records: vec![
                sample_record(1_795_000_001_000),
                sample_record(1_795_000_005_000),
            ],
            updated_at_ms: 1_795_000_005_000,
            ..wal_old.clone()
        };
        inst_b.upsert_batch(std::slice::from_ref(&wal_new)).unwrap();
        let mut wal_map = HashMap::from([(wal_key.clone(), wal_old)]);
        let mut wal_revs = HashMap::new();
        let wal_ref = inst_a
            .upsert_keys_checked(std::slice::from_ref(&wal_key), &mut wal_map, &mut wal_revs)
            .unwrap();
        assert_eq!(wal_ref.refreshed_keys, vec![wal_key.clone()]);
        assert!(wal_ref.deferred_keys.is_empty());
        assert_eq!(wal_map[&wal_key].records.len(), 2);

        let healthy_guard_path = dir.path().join("healthy-guard.db");
        {
            let mut h = UsageSqlCache::open_at(&healthy_guard_path).unwrap();
            h.upsert_batch(std::slice::from_ref(&wal_new)).unwrap();
        }
        let empty_dirty = HashSet::new();
        let empty_revs = HashMap::new();
        let guard_res = UsageSqlCache::reset_and_open_with_entries_checked(
            &healthy_guard_path,
            &[],
            &empty_dirty,
            &empty_revs,
            true,
        );
        assert!(matches!(guard_res, RecoveryOutcome::ReopenedHealthy(_)));
        assert_eq!(
            UsageSqlCache::open_at(&healthy_guard_path)
                .unwrap()
                .load_all_entries()
                .unwrap()
                .len(),
            1
        );

        let interrupted_path = dir.path().join("interrupted.db");
        let staged_interrupted = sqlite_sidecar_path(&interrupted_path, ".rebuild-sim.tmp");
        {
            let mut staged = UsageSqlCache::open_at(&staged_interrupted).unwrap();
            staged.upsert_batch(std::slice::from_ref(&wal_new)).unwrap();
            staged
                .conn_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        fs::write(&interrupted_path, b"old-corrupt-before-rename").unwrap();
        fs::write(
            recovery_pending_marker_path(&interrupted_path),
            format!(
                "{}\n{}\n",
                staged_interrupted.file_name().unwrap().to_string_lossy(),
                "interrupted.db.corrupt-sim"
            ),
        )
        .unwrap();
        let resumed = UsageSqlCache::open_at(&interrupted_path).unwrap();
        assert!(!recovery_pending_marker_path(&interrupted_path).exists());
        assert_eq!(resumed.load_all_entries().unwrap().len(), 1);

        let neg_key = "/nonexistent/neg-scalar.jsonl".to_string();
        inst_b
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'claude',-10,1795000000000,-5,0,0,NULL,NULL,NULL,NULL,NULL,?2,?3)",
                params![&neg_key, encode_records_bin(&[sample_record(1_795_000_001_000)]), 1_795_000_001_000i64],
            )
            .unwrap();
        let neg_load = inst_b.load_all_entries_and_purge_corrupt().unwrap();
        assert!(neg_load.repaired_keys.contains(&neg_key));
        assert_eq!(neg_load.entries[&neg_key].scanned_since_ms, i64::MAX);
        assert_eq!(neg_load.entries[&neg_key].mtime_ms, 0);

        let now_ms = 1_795_200_000_000i64;
        let old_ts = now_ms - 10 * DAY_MS;
        let malformed_key = "/nonexistent/malformed-prune-scalar.jsonl".to_string();
        inst_b
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,'not-an-int',100,0,0,NULL,NULL,NULL,NULL,NULL,?2,?3)",
                params![&malformed_key, encode_records_bin(&[sample_record(now_ms)]), now_ms],
            )
            .unwrap();
        let mut prune_map = HashMap::from([(
            malformed_key.clone(),
            CachedFileEntry {
                key: malformed_key.clone(),
                provider: UsageProviderKind::Claude,
                file_size: 100,
                mtime_ms: old_ts,
                next_offset: 100,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![sample_record(old_ts)],
                updated_at_ms: old_ts,
            },
        )]);
        let prune_out = inst_a
            .prune_expired(&mut prune_map, Some(5), now_ms)
            .unwrap();
        assert!(prune_out.changed);
        assert!(prune_out.repaired_keys.contains(&malformed_key));
        assert_eq!(prune_map[&malformed_key].records.len(), 1);
        assert_eq!(prune_map[&malformed_key].records[0].timestamp_ms, now_ms);
    }

    #[test]
    fn recovery_defers_on_busy_or_future_schema_salvages_peer_rows_and_validates_wal_and_ag_occ() {
        let dir = TestTempDir::new("r10_cache_guards");
        let empty_dirty = HashSet::new();
        let empty_revs = HashMap::new();

        let busy_path = dir.path().join("busy-recovery.db");
        {
            let mut h = UsageSqlCache::open_at(&busy_path).unwrap();
            h.upsert_batch(&[CachedFileEntry {
                key: "/nonexistent/busy-keep.jsonl".into(),
                provider: UsageProviderKind::Claude,
                file_size: 50,
                mtime_ms: 1_795_000_000_000,
                next_offset: 50,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![sample_record(1_795_000_000_000)],
                updated_at_ms: 1_795_000_000_000,
            }])
            .unwrap();
        }
        let id_before = file_identity(&busy_path);
        let locker = Connection::open(&busy_path).unwrap();
        locker
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE;
                 BEGIN EXCLUSIVE;
                 DELETE FROM cached_files WHERE key = '__none__';",
            )
            .unwrap();
        let busy_res = UsageSqlCache::reset_and_open_with_entries_checked(
            &busy_path,
            &[],
            &empty_dirty,
            &empty_revs,
            true,
        );
        assert!(matches!(busy_res, RecoveryOutcome::Failed));
        locker
            .execute_batch("ROLLBACK; PRAGMA locking_mode = NORMAL;")
            .unwrap();
        drop(locker);
        assert_eq!(file_identity(&busy_path), id_before);
        assert_eq!(
            UsageSqlCache::open_at(&busy_path)
                .unwrap()
                .load_all_entries()
                .unwrap()
                .len(),
            1
        );

        let future_path = dir.path().join("future-schema.db");
        {
            let conn = Connection::open(&future_path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE cached_files (key TEXT PRIMARY KEY);
                 INSERT INTO cached_files VALUES ('future-row');
                 PRAGMA user_version = {};",
                CACHE_SCHEMA_VERSION + 1
            ))
            .unwrap();
        }
        let future_id = file_identity(&future_path);
        let future_res = UsageSqlCache::reset_and_open_with_entries_checked(
            &future_path,
            &[],
            &empty_dirty,
            &empty_revs,
            true,
        );
        assert!(matches!(future_res, RecoveryOutcome::Failed));
        assert_eq!(file_identity(&future_path), future_id);
        let future_ver: u32 = Connection::open(&future_path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(future_ver, CACHE_SCHEMA_VERSION + 1);

        let warm_corrupt_path = dir.path().join("warm-salvage.db");
        let stale_tmp = sqlite_sidecar_path(&warm_corrupt_path, ".rebuild-99999-0001.tmp");
        fs::write(&stale_tmp, b"stale-crash-leftover").unwrap();
        {
            let mut c = UsageSqlCache::open_at(&warm_corrupt_path).unwrap();
            let mut batch = Vec::new();
            batch.push(CachedFileEntry {
                key: "/nonexistent/peer-deleted-history.jsonl".into(),
                provider: UsageProviderKind::Claude,
                file_size: 80,
                mtime_ms: 1_795_000_000_000,
                next_offset: 80,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: None,
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: vec![sample_record(1_795_000_000_000)],
                updated_at_ms: 1_795_000_000_000,
            });
            for i in 0..48 {
                let mut recs = Vec::new();
                for j in 0..10 {
                    recs.push(sample_record(1_795_000_000_000 + i * 1000 + j));
                }
                batch.push(CachedFileEntry {
                    key: format!("/nonexistent/pad-{i:02}.jsonl"),
                    provider: UsageProviderKind::Claude,
                    file_size: 4096,
                    mtime_ms: 1_795_000_000_000,
                    next_offset: 4096,
                    scanned_since_ms: 0,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: None,
                    codex_state: None,
                    pi_state: None,
                    ag_unit: None,
                    records: recs,
                    updated_at_ms: 1_795_000_000_000,
                });
            }
            c.upsert_batch(&batch).unwrap();
            c.conn_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        let mut raw_bytes = fs::read(&warm_corrupt_path).unwrap();
        let tail = raw_bytes.len() - 4096;
        for b in &mut raw_bytes[tail..] {
            *b = 0xFF;
        }
        fs::write(&warm_corrupt_path, &raw_bytes).unwrap();
        let local_only = CachedFileEntry {
            key: "/nonexistent/local-new.jsonl".into(),
            provider: UsageProviderKind::Claude,
            file_size: 60,
            mtime_ms: 1_795_000_005_000,
            next_offset: 60,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_005_000)],
            updated_at_ms: 1_795_000_005_000,
        };
        let warm_res = UsageSqlCache::reset_and_open_with_entries_checked(
            &warm_corrupt_path,
            std::slice::from_ref(&local_only),
            &HashSet::from([local_only.key.clone()]),
            &empty_revs,
            true,
        );
        assert!(!stale_tmp.exists());
        let RecoveryOutcome::Published(rebuilt_warm, merged, _) = warm_res else {
            panic!("expected Published outcome for corrupt DB");
        };
        assert!(
            merged
                .iter()
                .any(|e| e.key == "/nonexistent/peer-deleted-history.jsonl")
        );
        assert!(
            merged
                .iter()
                .any(|e| e.key == "/nonexistent/local-new.jsonl")
        );
        let persisted = rebuilt_warm.load_all_entries().unwrap();
        assert!(persisted.contains_key("/nonexistent/peer-deleted-history.jsonl"));
        assert!(persisted.contains_key("/nonexistent/local-new.jsonl"));

        let occ_db_path = dir.path().join("wal-occ.db");
        let mut occ_a = UsageSqlCache::open_at(&occ_db_path).unwrap();
        let mut occ_b = UsageSqlCache::open_at(&occ_db_path).unwrap();
        let src_oc = dir.path().join("source-oc.db");
        fs::write(&src_oc, vec![0u8; 4096]).unwrap();
        let oc_key = src_oc.to_string_lossy().into_owned();
        let pre_wal_fp = super::super::transcript::db_wal_fingerprint(&src_oc).unwrap();
        assert!(pre_wal_fp.ends_with("/-"));
        let deleted_oc_key = "/nonexistent/deleted-source-oc.db".to_string();
        let wal_entry_newer = CachedFileEntry {
            key: deleted_oc_key.clone(),
            provider: UsageProviderKind::OpenCode,
            file_size: 4096,
            mtime_ms: 1_795_000_000_000,
            next_offset: 4096,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("4096:1795000000000/12288:1795000002000".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_795_000_000_000),
                sample_record(1_795_000_002_000),
            ],
            updated_at_ms: 1_795_000_002_000,
        };
        let pre_wal_stale = CachedFileEntry {
            fingerprint: Some("4096:1795000000000/-".into()),
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_003_000,
            ..wal_entry_newer.clone()
        };
        occ_b
            .upsert_batch(std::slice::from_ref(&wal_entry_newer))
            .unwrap();
        let mut map_a = HashMap::from([(deleted_oc_key.clone(), pre_wal_stale.clone())]);
        let mut revs_a = HashMap::new();
        let ref_no_wal = occ_a
            .upsert_keys_checked(
                std::slice::from_ref(&deleted_oc_key),
                &mut map_a,
                &mut revs_a,
            )
            .unwrap();
        assert_eq!(ref_no_wal.refreshed_keys, vec![deleted_oc_key.clone()]);
        assert!(ref_no_wal.deferred_keys.is_empty());
        assert_eq!(map_a[&deleted_oc_key].records.len(), 2);

        let live_uncertain_disk = CachedFileEntry {
            key: oc_key.clone(),
            ..wal_entry_newer.clone()
        };
        let live_uncertain_local = CachedFileEntry {
            key: oc_key.clone(),
            ..pre_wal_stale
        };
        occ_b
            .upsert_batch(std::slice::from_ref(&live_uncertain_disk))
            .unwrap();
        let mut map_uncertain = HashMap::from([(oc_key.clone(), live_uncertain_local)]);
        let mut revs_uncertain = HashMap::new();
        let ref_uncertain = occ_a
            .upsert_keys_checked(
                std::slice::from_ref(&oc_key),
                &mut map_uncertain,
                &mut revs_uncertain,
            )
            .unwrap();
        assert_eq!(ref_uncertain.deferred_keys, vec![oc_key.clone()]);
        assert!(ref_uncertain.refreshed_keys.is_empty());

        let exact_time =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_795_000_002_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&src_oc)
            .unwrap()
            .set_modified(exact_time)
            .unwrap();
        let live_no_wal_fp = super::super::transcript::db_wal_fingerprint(&src_oc).unwrap();
        assert!(live_no_wal_fp.ends_with("/-"));
        let same_ms_prefix = live_no_wal_fp.strip_suffix("/-").unwrap();
        let same_ms_wal_fp = format!("{same_ms_prefix}/8192:1795000002000");
        let same_ms_ckpt = CachedFileEntry {
            key: oc_key.clone(),
            fingerprint: Some(live_no_wal_fp.clone()),
            records: vec![
                sample_record(1_795_000_000_000),
                sample_record(1_795_000_002_000),
                sample_record(1_795_000_002_500),
            ],
            updated_at_ms: 1_795_000_004_000,
            ..wal_entry_newer.clone()
        };
        occ_b
            .upsert_batch(std::slice::from_ref(&same_ms_ckpt))
            .unwrap();
        let pre_ckpt_same_ms = CachedFileEntry {
            key: oc_key.clone(),
            fingerprint: Some(same_ms_wal_fp.clone()),
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_005_000,
            ..wal_entry_newer.clone()
        };
        let mut map_same_ms = HashMap::from([(oc_key.clone(), pre_ckpt_same_ms)]);
        let mut revs_same_ms = HashMap::new();
        let ref_same_ms = occ_a
            .upsert_keys_checked(
                std::slice::from_ref(&oc_key),
                &mut map_same_ms,
                &mut revs_same_ms,
            )
            .unwrap();
        assert_eq!(ref_same_ms.refreshed_keys, vec![oc_key.clone()]);
        assert_eq!(map_same_ms[&oc_key].records.len(), 3);

        let src_oc_wal = sqlite_sidecar_path(&src_oc, "-wal");
        fs::write(&src_oc_wal, vec![1u8; 8192]).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&src_oc_wal)
            .unwrap()
            .set_modified(exact_time)
            .unwrap();
        let live_with_wal_fp = super::super::transcript::db_wal_fingerprint(&src_oc).unwrap();
        assert_eq!(
            parse_wal_fingerprint(&live_with_wal_fp).map(WalFingerprint::effective_time),
            parse_wal_fingerprint(&same_ms_wal_fp).map(WalFingerprint::effective_time)
        );
        let local_live_wal = CachedFileEntry {
            key: oc_key.clone(),
            fingerprint: Some(live_with_wal_fp),
            records: vec![
                sample_record(1_795_000_000_000),
                sample_record(1_795_000_002_000),
                sample_record(1_795_000_002_500),
                sample_record(1_795_000_002_900),
            ],
            updated_at_ms: 1_795_000_006_000,
            ..wal_entry_newer
        };
        let mut map_live_wal = HashMap::from([(oc_key.clone(), local_live_wal)]);
        let mut revs_live_wal = HashMap::new();
        let ref_live_wal = occ_a
            .upsert_keys_checked(
                std::slice::from_ref(&oc_key),
                &mut map_live_wal,
                &mut revs_live_wal,
            )
            .unwrap();
        assert!(ref_live_wal.refreshed_keys.is_empty());
        assert!(ref_live_wal.deferred_keys.is_empty());
        assert_eq!(map_live_wal[&oc_key].records.len(), 4);
        assert_eq!(occ_b.load_all_entries().unwrap()[&oc_key].records.len(), 4);

        let bad_ts_key = "/nonexistent/bad-ts-repair.jsonl".to_string();
        let mut bad_rec = sample_record(1_795_000_000_000);
        bad_rec.timestamp_ms = 0;
        let mixed_blob = encode_records_bin(&[sample_record(1_795_000_001_000), bad_rec]);
        occ_b
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'claude',123,1795000001000,123,0,0,42,NULL,'{not-json',NULL,NULL,?2,?3)",
                params![&bad_ts_key, mixed_blob, 1_795_000_001_000i64],
            )
            .unwrap();
        let rep_load = occ_b.load_all_entries_and_purge_corrupt().unwrap();
        assert!(rep_load.repaired_keys.contains(&bad_ts_key));
        let rep_entry = &rep_load.entries[&bad_ts_key];
        assert_eq!(rep_entry.records.len(), 1);
        assert_eq!(rep_entry.file_size, 0);
        assert_eq!(rep_entry.mtime_ms, 0);
        assert_eq!(rep_entry.next_offset, 0);
        assert_eq!(rep_entry.scanned_since_ms, i64::MAX);
        assert!(rep_entry.guard_hash.is_none());

        let ag_now = 1_795_500_000_000i64;
        let ag_old = ag_now - 20 * DAY_MS;
        let deleted_ag_key = dir
            .path()
            .join("deleted-ag.vscdb")
            .to_string_lossy()
            .into_owned();
        let live_ag_path = dir.path().join("live-ag.vscdb");
        fs::write(&live_ag_path, b"live").unwrap();
        let live_ag_key = live_ag_path.to_string_lossy().into_owned();
        let shared_cand = AntigravityCandidate {
            model_id: 1,
            model_quality: 2,
            keys: vec!["shared-ag-hash-1".into()],
            timestamp_quality: 2,
            record: UsageRecord {
                provider: UsageProviderKind::Antigravity,
                timestamp_ms: ag_old,
                model: "gemini-3.5-flash".into(),
                rate_model: None,
                session_id: "ag-s1".into(),
                project: None,
                totals: UsageTokenTotals {
                    uncached_input_tokens: 500,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 100,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Standard,
                dedupe_key: None,
            },
        };
        let deleted_ag_entry = CachedFileEntry {
            key: deleted_ag_key.clone(),
            provider: UsageProviderKind::Antigravity,
            file_size: 100,
            mtime_ms: ag_old,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![shared_cand.clone()],
                models: HashMap::new(),
                project: None,
            }),
            records: Vec::new(),
            updated_at_ms: ag_old,
        };
        let live_ag_entry = CachedFileEntry {
            key: live_ag_key.clone(),
            provider: UsageProviderKind::Antigravity,
            file_size: 100,
            mtime_ms: ag_now,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![shared_cand],
                models: HashMap::new(),
                project: None,
            }),
            records: Vec::new(),
            updated_at_ms: ag_now,
        };
        let ag_cache_path = dir.path().join("ag-prune-occ.db");
        let mut ag_a = UsageSqlCache::open_at(&ag_cache_path).unwrap();
        let mut ag_b = UsageSqlCache::open_at(&ag_cache_path).unwrap();
        ag_a.upsert_batch(std::slice::from_ref(&deleted_ag_entry))
            .unwrap();
        ag_b.upsert_batch(std::slice::from_ref(&live_ag_entry))
            .unwrap();
        let mut stale_a_map = HashMap::from([(deleted_ag_key.clone(), deleted_ag_entry)]);
        let ag_prune_out = ag_a
            .prune_expired(&mut stale_a_map, Some(5), ag_now)
            .unwrap();
        assert!(ag_prune_out.changed);
        assert!(stale_a_map.contains_key(&deleted_ag_key));
        assert!(stale_a_map.contains_key(&live_ag_key));
        let disk_after_ag_prune = ag_b.load_all_entries().unwrap();
        assert!(disk_after_ag_prune.contains_key(&deleted_ag_key));
    }

    #[test]
    fn upsert_checked_defers_narrower_newer_peer_rejects_repaired_clobber_and_ag_prune_clears_repaired_keys()
     {
        let dir = TestTempDir::new("r11_cache_occ_and_ag");
        let db_path = dir.path().join("occ.db");
        let mut inst_a = UsageSqlCache::open_at(&db_path).unwrap();
        let mut inst_b = UsageSqlCache::open_at(&db_path).unwrap();

        let live_defer_path = dir.path().join("defer-horizon-live.jsonl");
        fs::write(&live_defer_path, b"live-defer").unwrap();
        let defer_key = live_defer_path.to_string_lossy().into_owned();
        let disk_newer_narrow = CachedFileEntry {
            key: defer_key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 250,
            mtime_ms: 1_795_000_005_000,
            next_offset: 250,
            scanned_since_ms: 1_794_500_000_000,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_005_000)],
            updated_at_ms: 1_795_000_005_000,
        };
        let local_older_wide = CachedFileEntry {
            file_size: 120,
            mtime_ms: 1_795_000_001_000,
            next_offset: 120,
            scanned_since_ms: 0,
            records: vec![
                sample_record(1_794_000_000_000),
                sample_record(1_795_000_001_000),
            ],
            updated_at_ms: 1_795_000_006_000,
            ..disk_newer_narrow.clone()
        };
        inst_b
            .upsert_batch(std::slice::from_ref(&disk_newer_narrow))
            .unwrap();
        let mut map_defer = HashMap::from([(defer_key.clone(), local_older_wide.clone())]);
        let mut revs_defer = HashMap::from([(defer_key.clone(), None)]);
        let res_defer = inst_a
            .upsert_keys_checked(
                std::slice::from_ref(&defer_key),
                &mut map_defer,
                &mut revs_defer,
            )
            .unwrap();
        assert!(res_defer.refreshed_keys.is_empty());
        assert_eq!(res_defer.deferred_keys, vec![defer_key.clone()]);
        assert!(
            revs_defer
                .get(&defer_key)
                .and_then(|v| v.as_ref())
                .is_some()
        );
        assert_eq!(map_defer[&defer_key].mtime_ms, 1_795_000_001_000);
        assert_eq!(
            inst_b.load_all_entries().unwrap()[&defer_key].mtime_ms,
            1_795_000_005_000
        );

        let vanished_key = "/nonexistent/defer-horizon-vanished.jsonl".to_string();
        let vanished_disk = CachedFileEntry {
            key: vanished_key.clone(),
            guard_hash: Some(0xfeed_face),
            ..disk_newer_narrow
        };
        let vanished_local = CachedFileEntry {
            key: vanished_key.clone(),
            file_size: vanished_disk.file_size,
            next_offset: vanished_disk.next_offset,
            guard_hash: Some(0xfeed_face),
            ..local_older_wide
        };
        inst_b
            .upsert_batch(std::slice::from_ref(&vanished_disk))
            .unwrap();
        let mut map_van = HashMap::from([(vanished_key.clone(), vanished_local)]);
        let mut revs_van = HashMap::from([(vanished_key.clone(), None)]);
        let res_van = inst_a
            .upsert_keys_checked(
                std::slice::from_ref(&vanished_key),
                &mut map_van,
                &mut revs_van,
            )
            .unwrap();
        assert!(res_van.deferred_keys.is_empty());
        assert_eq!(res_van.refreshed_keys, vec![vanished_key.clone()]);
        assert_eq!(map_van[&vanished_key].mtime_ms, 1_795_000_005_000);
        assert_eq!(map_van[&vanished_key].scanned_since_ms, 0);
        assert_eq!(map_van[&vanished_key].records.len(), 2);
        let disk_van = inst_b.load_all_entries().unwrap();
        assert_eq!(disk_van[&vanished_key].records.len(), 2);
        assert_eq!(disk_van[&vanished_key].scanned_since_ms, 0);

        let repaired_key = "/nonexistent/repaired-no-clobber.jsonl".to_string();
        inst_b
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'codex',500,1795000010000,500,0,0,NULL,NULL,'{corrupt',NULL,NULL,?2,?3)",
                params![
                    &repaired_key,
                    encode_records_bin(&[sample_record(1_795_000_010_000)]),
                    1_795_000_010_000i64
                ],
            )
            .unwrap();
        let valid_local = CachedFileEntry {
            key: repaired_key.clone(),
            provider: UsageProviderKind::Codex,
            file_size: 200,
            mtime_ms: 1_795_000_002_000,
            next_offset: 200,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_795_000_001_000),
                sample_record(1_795_000_002_000),
            ],
            updated_at_ms: 1_795_000_002_000,
        };
        let mut map_rep = HashMap::from([(repaired_key.clone(), valid_local)]);
        let mut revs_rep = HashMap::new();
        let res_rep = inst_a
            .upsert_keys_checked(
                std::slice::from_ref(&repaired_key),
                &mut map_rep,
                &mut revs_rep,
            )
            .unwrap();
        assert!(res_rep.refreshed_keys.is_empty());
        assert!(res_rep.deferred_keys.is_empty());
        assert_eq!(map_rep[&repaired_key].mtime_ms, 1_795_000_002_000);
        assert_eq!(map_rep[&repaired_key].records.len(), 2);
        let disk_rep_check = inst_b.load_all_entries_and_purge_corrupt().unwrap();
        assert!(!disk_rep_check.repaired_keys.contains(&repaired_key));
        assert_eq!(disk_rep_check.entries[&repaired_key].records.len(), 2);

        let ag_now = 1_795_500_000_000i64;
        let ag_old = ag_now - 20 * DAY_MS;
        let ag_fresh = ag_now - DAY_MS;
        let mk_ag_cand = |ts: i64, hash: &str| AntigravityCandidate {
            model_id: 1,
            model_quality: 2,
            keys: vec![hash.into()],
            timestamp_quality: 2,
            record: UsageRecord {
                provider: UsageProviderKind::Antigravity,
                timestamp_ms: ts,
                model: "gemini-3.5-flash".into(),
                rate_model: None,
                session_id: format!("ag-{hash}").into(),
                project: None,
                totals: UsageTokenTotals {
                    uncached_input_tokens: 300,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 50,
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: 0,
                reported_cost_usd: None,
                speed: UsageSpeed::Standard,
                dedupe_key: None,
            },
        };
        let ag_del_key = "/nonexistent/repaired-ag-del.vscdb".to_string();
        let ag_upd_key = "/nonexistent/repaired-ag-upd.vscdb".to_string();
        let ag_del_unit = AntigravityDbCacheUnit {
            candidates: vec![mk_ag_cand(ag_old, "del-1")],
            models: HashMap::new(),
            project: None,
        };
        let ag_upd_unit = AntigravityDbCacheUnit {
            candidates: vec![
                mk_ag_cand(ag_old, "upd-old"),
                mk_ag_cand(ag_fresh, "upd-new"),
            ],
            models: HashMap::new(),
            project: None,
        };
        let ag_db_path = dir.path().join("ag-repaired-prune.db");
        let mut ag_cache = UsageSqlCache::open_at(&ag_db_path).unwrap();
        ag_cache
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'antigravity',100,?2,100,0,0,NULL,NULL,'{corrupt',NULL,?3,?4,?2)",
                params![
                    &ag_del_key,
                    ag_old,
                    encode_ag_unit_bin(&ag_del_unit),
                    encode_records_bin(&[])
                ],
            )
            .unwrap();
        ag_cache
            .conn()
            .execute(
                "INSERT INTO cached_files VALUES (?1,'antigravity',100,?2,100,0,0,NULL,NULL,'{corrupt',NULL,?3,?4,?2)",
                params![
                    &ag_upd_key,
                    ag_fresh,
                    encode_ag_unit_bin(&ag_upd_unit),
                    encode_records_bin(&[])
                ],
            )
            .unwrap();
        let mut ag_entries = ag_cache
            .load_all_entries_and_purge_corrupt()
            .unwrap()
            .entries;
        let prune_out = ag_cache
            .prune_expired(&mut ag_entries, Some(5), ag_now)
            .unwrap();
        assert!(prune_out.changed);
        assert!(!prune_out.repaired_keys.contains(&ag_del_key));
        assert!(!prune_out.repaired_keys.contains(&ag_upd_key));
        assert!(!ag_entries.contains_key(&ag_del_key));
        assert_eq!(
            ag_entries[&ag_upd_key]
                .ag_unit
                .as_ref()
                .unwrap()
                .candidates
                .len(),
            1
        );
        let reloaded_ag = ag_cache.load_all_entries_and_purge_corrupt().unwrap();
        assert!(reloaded_ag.repaired_keys.is_empty());
        assert!(!reloaded_ag.entries.contains_key(&ag_del_key));
        assert!(reloaded_ag.entries.contains_key(&ag_upd_key));
    }

    #[test]
    fn r12_wal_safe_recovery_defer_merge_and_codec_limits() {
        let dir = TestTempDir::new("r12_cache_hardening");

        let recs4: Vec<UsageRecord> = (0..4)
            .map(|i| sample_record(1_795_000_000_000 + i * 1_000))
            .collect();
        let recs5: Vec<UsageRecord> = (0..5)
            .map(|i| sample_record(1_795_000_000_000 + i * 1_000))
            .collect();
        let enc4 = try_encode_records_bin_limited(&recs4, 4).expect("4 items within limit");
        let mut pool = FxHashSet::default();
        let (dec4, _) =
            decode_records_bin_filtered_limited(&enc4, &mut pool, 4).expect("4 items decode");
        assert_eq!(dec4.len(), 4);
        assert!(try_encode_records_bin_limited(&recs5, 4).is_none());
        let enc5 = try_encode_records_bin_limited(&recs5, 5).expect("5 items within 5");
        assert!(decode_records_bin_filtered_limited(&enc5, &mut pool, 4).is_none());

        let ag_cands4: Vec<AntigravityCandidate> = (0..4)
            .map(|i| AntigravityCandidate {
                model_id: 1,
                model_quality: 2,
                keys: vec![format!("k-{i}")],
                timestamp_quality: 2,
                record: sample_record(1_795_000_000_000 + i * 1_000),
            })
            .collect();
        let ag4 = AntigravityDbCacheUnit {
            candidates: ag_cands4.clone(),
            models: HashMap::new(),
            project: None,
        };
        assert!(try_encode_ag_unit_bin_limited(&ag4, 4).is_some());
        let mut ag5 = ag4;
        ag5.candidates.push(ag_cands4[0].clone());
        assert!(try_encode_ag_unit_bin_limited(&ag5, 4).is_none());

        let defer_rec_path = dir.path().join("defer-recovery.db");
        let defer_key = "/nonexistent/defer-rec-deleted.jsonl".to_string();
        let b_newer_narrow = CachedFileEntry {
            key: defer_key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 260,
            mtime_ms: 1_795_000_010_000,
            next_offset: 260,
            scanned_since_ms: 1_794_500_000_000,
            oversized_lines: 0,
            guard_hash: Some(0xabcd_ef01),
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_010_000)],
            updated_at_ms: 1_795_000_010_000,
        };
        let a_older_wide = CachedFileEntry {
            file_size: 260,
            mtime_ms: 1_795_000_001_000,
            next_offset: 260,
            scanned_since_ms: 0,
            guard_hash: Some(0xabcd_ef01),
            records: vec![
                sample_record(1_794_000_000_000),
                sample_record(1_795_000_001_000),
            ],
            updated_at_ms: 1_795_000_002_000,
            ..b_newer_narrow.clone()
        };
        {
            let mut seed = UsageSqlCache::open_at(&defer_rec_path).unwrap();
            let mut batch = vec![b_newer_narrow.clone()];
            for i in 0..48 {
                let recs: Vec<_> = (0..8)
                    .map(|j| sample_record(1_795_000_000_000 + i * 100 + j))
                    .collect();
                batch.push(CachedFileEntry {
                    key: format!("/nonexistent/defer-pad-{i:02}.jsonl"),
                    provider: UsageProviderKind::Claude,
                    file_size: 4096,
                    mtime_ms: 1_795_000_000_000,
                    next_offset: 4096,
                    scanned_since_ms: 0,
                    oversized_lines: 0,
                    guard_hash: None,
                    fingerprint: None,
                    codex_state: None,
                    pi_state: None,
                    ag_unit: None,
                    records: recs,
                    updated_at_ms: 1_795_000_000_000,
                });
            }
            seed.upsert_batch(&batch).unwrap();
            seed.conn_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        let mut raw = fs::read(&defer_rec_path).unwrap();
        let tail = raw.len() - 4096;
        for b in &mut raw[tail..] {
            *b = 0xFF;
        }
        fs::write(&defer_rec_path, &raw).unwrap();
        let RecoveryOutcome::Published(rebuilt, merged, _) =
            UsageSqlCache::reset_and_open_with_entries_checked(
                &defer_rec_path,
                std::slice::from_ref(&a_older_wide),
                &HashSet::new(),
                &HashMap::new(),
                true,
            )
        else {
            panic!("expected Published on defer recovery");
        };
        let merged_entry = merged.iter().find(|e| e.key == defer_key).unwrap();
        assert_eq!(merged_entry.mtime_ms, 1_795_000_010_000);
        assert_eq!(merged_entry.scanned_since_ms, 0);
        assert_eq!(merged_entry.records.len(), 2);
        assert!(
            merged_entry
                .records
                .iter()
                .any(|r| r.timestamp_ms == 1_794_000_000_000)
        );
        assert!(
            merged_entry
                .records
                .iter()
                .any(|r| r.timestamp_ms == 1_795_000_010_000)
        );
        assert_eq!(
            rebuilt.load_all_entries().unwrap()[&defer_key]
                .records
                .len(),
            2
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            struct RestorePerms(PathBuf, u32);
            impl Drop for RestorePerms {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
                }
            }

            let ro_dir = dir.path().join("ro_finalize");
            fs::create_dir_all(&ro_dir).unwrap();
            let live_db = ro_dir.join("cache.db");
            let live_wal = sqlite_sidecar_path(&live_db, "-wal");
            let staged_db = sqlite_sidecar_path(&live_db, ".rebuild-1-0001.tmp");
            let marker = recovery_pending_marker_path(&live_db);
            fs::create_dir(&staged_db).unwrap();
            fs::write(&live_db, b"live-main").unwrap();
            fs::write(&live_wal, b"committed-wal-frames").unwrap();
            fs::write(
                &marker,
                format!(
                    "{}\n{}\n",
                    staged_db.file_name().unwrap().to_string_lossy(),
                    "cache.db.corrupt-sim"
                ),
            )
            .unwrap();
            finalize_interrupted_recovery_locked(&live_db);
            prune_stale_temp_files_locked(&live_db);
            assert!(live_wal.exists());
            assert_eq!(fs::read(&live_wal).unwrap(), b"committed-wal-frames");
            assert!(staged_db.exists());
            assert!(marker.exists());
            fs::remove_dir(&staged_db).unwrap();
            {
                let mut s = UsageSqlCache::open_at(&staged_db).unwrap();
                s.upsert_batch(std::slice::from_ref(&b_newer_narrow))
                    .unwrap();
                s.conn_mut()
                    .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                    .unwrap();
            }
            fs::write(
                &marker,
                format!(
                    "{}\n{}\n{}\n",
                    staged_db.file_name().unwrap().to_string_lossy(),
                    "cache.db.corrupt-sim",
                    staged_file_identity(&staged_db)
                ),
            )
            .unwrap();
            finalize_interrupted_recovery_locked(&live_db);
            assert!(!marker.exists());
            assert!(!live_wal.exists());
            assert!(!staged_db.exists());
            assert_eq!(
                UsageSqlCache::open_at(&live_db)
                    .unwrap()
                    .load_all_entries()
                    .unwrap()
                    .len(),
                1
            );

            let restore_dir = dir.path().join("restore_backup");
            fs::create_dir_all(&restore_dir).unwrap();
            let rest_db = restore_dir.join("cache.db");
            let bak_base = sqlite_sidecar_path(&rest_db, ".corrupt-restore-sim");
            let bak_wal = sqlite_sidecar_path(&bak_base, "-wal");
            let rest_marker = recovery_pending_marker_path(&rest_db);
            {
                let mut seed = UsageSqlCache::open_at(&bak_base).unwrap();
                seed.conn_mut()
                    .execute_batch("PRAGMA wal_autocheckpoint = 0;")
                    .unwrap();
                seed.upsert_batch(std::slice::from_ref(&b_newer_narrow))
                    .unwrap();
                assert!(bak_wal.exists());
            }
            fs::write(
                &rest_marker,
                format!(
                    "cache.db.rebuild-missing.tmp\n{}\n",
                    bak_base.file_name().unwrap().to_string_lossy()
                ),
            )
            .unwrap();
            let _ro_wal = RestorePerms(bak_wal.clone(), 0o644);
            fs::set_permissions(&bak_wal, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::File::open(&bak_wal).is_err() {
                assert!(UsageSqlCache::open_at(&rest_db).is_err());
                assert!(!rest_db.exists());
                assert!(rest_marker.exists());
                drop(_ro_wal);
                let restored = UsageSqlCache::open_at(&rest_db).unwrap();
                assert!(!rest_marker.exists());
                let loaded = restored.load_all_entries().unwrap();
                assert_eq!(loaded.len(), 1);
                assert!(loaded.contains_key(&defer_key));
            } else {
                eprintln!("skipping unreadable bak_wal assertion under privileged user");
                drop(_ro_wal);
            }
        }
    }

    #[test]
    fn stale_cache_drop_preserves_live_replacement_wal() {
        let dir = TestTempDir::new("stale_drop_wal");
        let db_path = dir.path().join("usage-cache.db");
        let e1 = CachedFileEntry {
            key: "/nonexistent/stale_drop_1.jsonl".into(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: 1_795_000_000_000,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_000_000,
        };
        let e2 = CachedFileEntry {
            key: "/nonexistent/stale_drop_2.jsonl".into(),
            updated_at_ms: 1_795_000_010_000,
            records: vec![sample_record(1_795_000_010_000)],
            ..e1.clone()
        };

        let mut stale_a = UsageSqlCache::open_at(&db_path).unwrap();
        stale_a.upsert_batch(std::slice::from_ref(&e1)).unwrap();

        let RecoveryOutcome::Published(mut live_b, _, _) =
            UsageSqlCache::reset_and_open_with_entries_checked(
                &db_path,
                std::slice::from_ref(&e1),
                &HashSet::new(),
                &HashMap::new(),
                false,
            )
        else {
            panic!("expected Published");
        };
        live_b
            .conn_mut()
            .execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        live_b.upsert_batch(std::slice::from_ref(&e2)).unwrap();
        let wal_path = sqlite_sidecar_path(&db_path, "-wal");
        assert!(wal_path.exists());
        assert!(fs::metadata(&wal_path).unwrap().len() > 0);

        drop(stale_a);
        assert!(wal_path.exists());
        assert!(fs::metadata(&wal_path).unwrap().len() > 0);
        drop(live_b);

        let reopened = UsageSqlCache::open_at(&db_path).unwrap();
        let loaded = reopened.load_all_entries().unwrap();
        assert!(loaded.contains_key(&e1.key));
        assert!(loaded.contains_key(&e2.key));
    }

    #[test]
    fn pending_recovery_marker_blocks_stale_writer_and_missing_staged_preserves_live_wal() {
        let dir = TestTempDir::new("pending_marker_guard");
        let db_path = dir.path().join("usage-cache.db");
        let e1 = CachedFileEntry {
            key: "/nonexistent/marker_1.jsonl".into(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: 1_795_000_000_000,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_000_000,
        };
        let e2 = CachedFileEntry {
            key: "/nonexistent/marker_2.jsonl".into(),
            updated_at_ms: 1_795_000_010_000,
            records: vec![sample_record(1_795_000_010_000)],
            ..e1.clone()
        };

        let mut writer_b = UsageSqlCache::open_at(&db_path).unwrap();
        writer_b
            .conn_mut()
            .execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .unwrap();
        writer_b.upsert_batch(std::slice::from_ref(&e1)).unwrap();
        let wal_path = sqlite_sidecar_path(&db_path, "-wal");
        assert!(fs::metadata(&wal_path).unwrap().len() > 0);

        let marker = recovery_pending_marker_path(&db_path);
        fs::write(
            &marker,
            "usage-cache.db.rebuild-missing.tmp\nusage-cache.db.corrupt-sim\n0:0\n",
        )
        .unwrap();

        let mut mem = HashMap::from([(e2.key.clone(), e2.clone())]);
        let mut revs = HashMap::new();
        let err = writer_b
            .upsert_keys_checked(std::slice::from_ref(&e2.key), &mut mem, &mut revs)
            .err()
            .expect("stale writer must be blocked while pending marker exists");
        assert!(is_db_moved_error(&err));
        drop(writer_b);

        finalize_interrupted_recovery_locked(&db_path);
        assert!(!marker.exists());
        assert!(wal_path.exists());
        let reopened = UsageSqlCache::open_at(&db_path).unwrap();
        let loaded = reopened.load_all_entries().unwrap();
        assert!(loaded.contains_key(&e1.key));
        assert!(!loaded.contains_key(&e2.key));
    }

    #[test]
    fn oversized_entry_isolated_from_batch_upsert() {
        let dir = TestTempDir::new("oversized_isolation");
        let db_path = dir.path().join("usage-cache.db");
        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();

        let big_key = "/nonexistent/big.jsonl".to_string();
        let ok_key = "/nonexistent/ok.jsonl".to_string();
        let big = CachedFileEntry {
            key: big_key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 300,
            mtime_ms: 1_795_000_000_000,
            next_offset: 300,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_795_000_000_000),
                sample_record(1_795_000_001_000),
                sample_record(1_795_000_002_000),
                sample_record(1_795_000_002_500),
            ],
            updated_at_ms: 1_795_000_002_500,
        };
        let ok = CachedFileEntry {
            key: ok_key.clone(),
            records: vec![sample_record(1_795_000_003_000)],
            updated_at_ms: 1_795_000_003_000,
            ..big.clone()
        };

        let mut entries = HashMap::from([(big_key.clone(), big), (ok_key.clone(), ok)]);
        let mut revs = HashMap::new();
        let res = cache
            .upsert_keys_checked_limited(
                &[big_key.clone(), ok_key.clone()],
                &mut entries,
                &mut revs,
                3,
                None,
            )
            .unwrap();
        assert_eq!(res.oversized_keys, vec![big_key]);
        assert!(res.deferred_keys.is_empty());

        let loaded = cache.load_all_entries().unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key(&ok_key));
    }

    #[test]
    fn v9_to_v10_migration_forces_codex_and_opencode_rescan_preserving_deleted_history() {
        let dir = TestTempDir::new("v9_to_v10");
        let db_path = dir.path().join("usage-cache.db");
        let rec_blob = encode_records_bin(&[sample_record(1_795_000_000_000)]);
        let codex_state_json = serde_json::to_string(&CodexScanState {
            session_id: "s-v9".into(),
            model: "gpt-5.3-codex".into(),
            ..Default::default()
        })
        .unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "{CREATE_LATEST_TABLE_SQL} PRAGMA user_version = 9;"
            ))
            .unwrap();
            for (k, prov, cs) in [
                (
                    "/deleted/codex.jsonl",
                    "codex",
                    Some(codex_state_json.as_str()),
                ),
                ("/deleted/opencode.db", "opencode", None),
                ("/deleted/claude.jsonl", "claude", None),
            ] {
                conn.execute(
                    UPSERT_CACHED_FILE_SQL,
                    params![
                        k,
                        prov,
                        128i64,
                        1_795_000_000_000i64,
                        128i64,
                        0i64,
                        0i64,
                        None::<i64>,
                        None::<String>,
                        cs,
                        None::<String>,
                        None::<Vec<u8>>,
                        &rec_blob,
                        1_795_000_000_000i64,
                    ],
                )
                .unwrap();
            }
        }

        let cache = UsageSqlCache::open_at(&db_path).unwrap();
        let loaded = cache.load_all_entries().unwrap();
        assert_eq!(loaded["/deleted/codex.jsonl"].scanned_since_ms, i64::MAX);
        assert!(loaded["/deleted/codex.jsonl"].codex_state.is_none());
        assert_eq!(loaded["/deleted/codex.jsonl"].records.len(), 1);
        assert_eq!(loaded["/deleted/opencode.db"].scanned_since_ms, i64::MAX);
        assert_eq!(loaded["/deleted/opencode.db"].records.len(), 1);
        assert_eq!(loaded["/deleted/claude.jsonl"].scanned_since_ms, 0);
    }

    #[test]
    fn ag_prune_recovers_local_entry_when_disk_row_unrecoverable() {
        let dir = TestTempDir::new("ag_prune_unrecoverable");
        let db_path = dir.path().join("usage-cache.db");
        let now_ms = 1_795_200_000_000i64;
        let ag_key = "/nonexistent/ag_deleted_state.vscdb".to_string();
        let ag_unit = AntigravityDbCacheUnit {
            candidates: vec![AntigravityCandidate {
                record: UsageRecord {
                    provider: UsageProviderKind::Antigravity,
                    ..sample_record(now_ms - DAY_MS)
                },
                model_id: 1,
                model_quality: 2,
                keys: vec!["ag-cand-1".into()],
                timestamp_quality: 2,
            }],
            models: HashMap::from([(1, Some("gemini-3.5-flash".into()))]),
            project: Some("/Users/dev/app".into()),
        };
        let ag_entry = CachedFileEntry {
            key: ag_key.clone(),
            provider: UsageProviderKind::Antigravity,
            file_size: 2048,
            mtime_ms: now_ms - DAY_MS,
            next_offset: 2048,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some("2048:1/-".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: Some(ag_unit),
            records: Vec::new(),
            updated_at_ms: now_ms - DAY_MS,
        };

        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();
        cache.upsert_batch(std::slice::from_ref(&ag_entry)).unwrap();
        cache
            .conn_mut()
            .execute(
                "UPDATE cached_files SET records_blob = X'FF' WHERE key = ?1",
                params![&ag_key],
            )
            .unwrap();

        let mut mem = HashMap::from([(ag_key.clone(), ag_entry)]);
        cache.prune_expired(&mut mem, Some(7), now_ms).unwrap();
        assert!(mem.contains_key(&ag_key));
        let disk = cache.load_all_entries().unwrap();
        assert!(disk.contains_key(&ag_key));
        assert_eq!(disk[&ag_key].ag_unit.as_ref().unwrap().candidates.len(), 1);
    }

    #[test]
    fn symmetric_local_newer_narrower_occ_and_non_duplicating_splice() {
        let dir = TestTempDir::new("sym_occ_splice");
        let db_path = dir.path().join("usage-cache.db");
        let key = "/nonexistent/sym_occ.jsonl".to_string();
        let disk_wider = CachedFileEntry {
            key: key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: 1_795_000_000_000,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: Some(0x1234_5678),
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_794_000_000_000),
                sample_record(1_795_000_000_000),
            ],
            updated_at_ms: 1_795_000_000_000,
        };
        let local_same_snapshot_narrower = CachedFileEntry {
            file_size: 100,
            mtime_ms: 1_795_100_000_000,
            next_offset: 100,
            scanned_since_ms: 1_795_050_000_000,
            guard_hash: Some(0x1234_5678),
            records: vec![sample_record(1_795_100_000_000)],
            updated_at_ms: 1_795_100_000_000,
            ..disk_wider.clone()
        };

        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();
        cache
            .upsert_batch(std::slice::from_ref(&disk_wider))
            .unwrap();
        let mut mem = HashMap::from([(key.clone(), local_same_snapshot_narrower)]);
        let mut revs = HashMap::new();
        let res = cache
            .upsert_keys_checked(std::slice::from_ref(&key), &mut mem, &mut revs)
            .unwrap();
        assert_eq!(res.refreshed_keys, vec![key.clone()]);
        assert_eq!(mem[&key].records.len(), 3);
        assert_eq!(mem[&key].scanned_since_ms, 0);
        assert_eq!(cache.load_all_entries().unwrap()[&key].records.len(), 3);

        let local_diverged_vanished = CachedFileEntry {
            file_size: 200,
            mtime_ms: 1_795_100_000_000,
            next_offset: 200,
            scanned_since_ms: 1_795_050_000_000,
            guard_hash: Some(0x9999_aaaa),
            records: vec![sample_record(1_795_100_000_000)],
            updated_at_ms: 1_795_100_000_000,
            ..disk_wider.clone()
        };
        cache
            .upsert_batch(std::slice::from_ref(&disk_wider))
            .unwrap();
        let mut mem_div = HashMap::from([(key.clone(), local_diverged_vanished)]);
        let mut revs_div = HashMap::new();
        let res_div = cache
            .upsert_keys_checked(std::slice::from_ref(&key), &mut mem_div, &mut revs_div)
            .unwrap();
        assert!(res_div.refreshed_keys.is_empty());
        assert_eq!(mem_div[&key].records.len(), 1);
        assert_eq!(mem_div[&key].scanned_since_ms, 1_795_050_000_000);

        let migrated_placeholder = CachedFileEntry {
            scanned_since_ms: i64::MAX,
            records: vec![sample_record(1_794_000_000_000)],
            ..disk_wider.clone()
        };
        let no_dup_mig =
            merge_deferred_peer_entries(migrated_placeholder, &disk_wider, false, None);
        assert_eq!(no_dup_mig.records.len(), 1);

        let overlap_newer = CachedFileEntry {
            scanned_since_ms: 1_795_050_000_000,
            records: vec![
                sample_record(1_795_000_000_000),
                sample_record(1_795_100_000_000),
            ],
            ..disk_wider.clone()
        };
        let no_dup_overlap = merge_deferred_peer_entries(overlap_newer, &disk_wider, true, None);
        assert_eq!(no_dup_overlap.records.len(), 3);
        assert_eq!(no_dup_overlap.scanned_since_ms, 1_795_050_000_000);
    }

    #[cfg(unix)]
    #[test]
    fn wal_fingerprint_conflict_prefers_live_file_over_older_mtime() {
        let dir = TestTempDir::new("wal_live_fp");
        let db_path = dir.path().join("usage-cache.db");
        let provider_db = dir.path().join("opencode.db");
        fs::write(&provider_db, b"replacement-older-mtime").unwrap();
        let old_t = std::time::UNIX_EPOCH + Duration::from_millis(1_794_000_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&provider_db)
            .unwrap()
            .set_modified(old_t)
            .unwrap();
        let live_fp = super::super::transcript::db_wal_fingerprint(&provider_db).unwrap();
        let key = provider_db.to_string_lossy().to_string();

        let peer_live = CachedFileEntry {
            key: key.clone(),
            provider: UsageProviderKind::OpenCode,
            file_size: 23,
            mtime_ms: 1_794_000_000_000,
            next_offset: 23,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some(live_fp),
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_794_000_000_000)],
            updated_at_ms: 1_795_000_000_000,
        };
        let stale_local = CachedFileEntry {
            mtime_ms: 1_795_000_000_000,
            fingerprint: Some("23:1795000000000:0:999999:999999/-".into()),
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_001_000,
            ..peer_live.clone()
        };

        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();
        cache
            .upsert_batch(std::slice::from_ref(&peer_live))
            .unwrap();
        let mut mem = HashMap::from([(key.clone(), stale_local)]);
        let mut revs = HashMap::new();
        let res = cache
            .upsert_keys_checked(std::slice::from_ref(&key), &mut mem, &mut revs)
            .unwrap();
        assert_eq!(res.refreshed_keys, vec![key.clone()]);
        assert_eq!(mem[&key].records[0].timestamp_ms, 1_794_000_000_000);
        assert_eq!(
            cache.load_all_entries().unwrap()[&key].records[0].timestamp_ms,
            1_794_000_000_000
        );
    }

    #[test]
    fn recovery_rebuild_reports_oversized_keys_explicitly() {
        let dir = TestTempDir::new("recovery_oversized");
        let db_path = dir.path().join("usage-cache.db");
        let big_key = "/nonexistent/rec_big.jsonl".to_string();
        let ok_key = "/nonexistent/rec_ok.jsonl".to_string();
        let big = CachedFileEntry {
            key: big_key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 400,
            mtime_ms: 1_795_000_000_000,
            next_offset: 400,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_795_000_000_000),
                sample_record(1_795_000_001_000),
                sample_record(1_795_000_002_000),
                sample_record(1_795_000_003_000),
            ],
            updated_at_ms: 1_795_000_003_000,
        };
        let ok = CachedFileEntry {
            key: ok_key.clone(),
            records: vec![sample_record(1_795_000_004_000)],
            updated_at_ms: 1_795_000_004_000,
            ..big.clone()
        };

        let RecoveryOutcome::Published(rebuilt, merged, oversized) =
            UsageSqlCache::reset_and_open_with_entries_checked_limited(
                &db_path,
                &[big, ok],
                &HashSet::new(),
                &HashMap::new(),
                &HashMap::new(),
                false,
                3,
            )
        else {
            panic!("expected Published");
        };
        assert_eq!(oversized, vec![big_key]);
        assert_eq!(merged.len(), 2);
        let disk = rebuilt.load_all_entries().unwrap();
        assert_eq!(disk.len(), 1);
        assert!(disk.contains_key(&ok_key));
    }

    #[test]
    fn merge_local_over_disk_verifies_live_prefix_and_respects_retention_cutoff() {
        let dir = TestTempDir::new("merge_verified_prefix");
        let db_path = dir.path().join("usage-cache.db");
        let live_path = dir.path().join("live.jsonl");
        let prefix_bytes = b"{\"line\":\"old-history-record-1\"}\n";
        fs::write(&live_path, prefix_bytes).unwrap();
        let meta1 = fs::metadata(&live_path).unwrap();
        let fp1 = super::super::transcript::file_identity_fingerprint(&meta1);
        let read1 =
            super::super::transcript::read_transcript_file(&live_path, &[], 0, None, |_| {
                Vec::new()
            })
            .unwrap();
        let key = live_path.to_string_lossy().into_owned();

        let disk_wider = CachedFileEntry {
            key: key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: meta1.len(),
            mtime_ms: 1_795_000_000_000,
            next_offset: read1.next_offset,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: read1.guard_hash,
            fingerprint: fp1.clone(),
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_794_000_000_000),
                sample_record(1_794_800_000_000),
            ],
            updated_at_ms: 1_795_000_000_000,
        };

        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&live_path)
                .unwrap();
            f.write_all(b"{\"line\":\"new-record-2\"}\n").unwrap();
        }
        let meta2 = fs::metadata(&live_path).unwrap();
        let fp2 = super::super::transcript::file_identity_fingerprint(&meta2);
        let read2 = super::super::transcript::read_transcript_file(
            &live_path,
            &[],
            read1.next_offset,
            read1.guard_hash,
            |_| Vec::new(),
        )
        .unwrap();
        let local_grown = CachedFileEntry {
            file_size: meta2.len(),
            mtime_ms: 1_795_100_000_000,
            next_offset: read2.next_offset,
            scanned_since_ms: 1_795_050_000_000,
            guard_hash: read2.guard_hash,
            fingerprint: fp2,
            records: vec![sample_record(1_795_100_000_000)],
            updated_at_ms: 1_795_100_000_000,
            ..disk_wider.clone()
        };

        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();
        cache
            .upsert_batch(std::slice::from_ref(&disk_wider))
            .unwrap();
        let mut mem_cut = HashMap::from([(key.clone(), local_grown.clone())]);
        let mut revs_cut = HashMap::new();
        let cutoff = 1_794_500_000_000i64;
        let res_cut = cache
            .upsert_keys_checked_with_cutoff(
                std::slice::from_ref(&key),
                &mut mem_cut,
                &mut revs_cut,
                Some(cutoff),
            )
            .unwrap();
        assert_eq!(res_cut.refreshed_keys, vec![key.clone()]);
        assert_eq!(mem_cut[&key].records.len(), 2);
        assert!(
            mem_cut[&key]
                .records
                .iter()
                .all(|r| r.timestamp_ms >= cutoff)
        );
        assert_eq!(mem_cut[&key].scanned_since_ms, 1_795_050_000_000);

        cache
            .upsert_batch(std::slice::from_ref(&disk_wider))
            .unwrap();
        let mut mem_full = HashMap::from([(key.clone(), local_grown)]);
        let mut revs_full = HashMap::new();
        let res_full = cache
            .upsert_keys_checked(std::slice::from_ref(&key), &mut mem_full, &mut revs_full)
            .unwrap();
        assert_eq!(res_full.refreshed_keys, vec![key.clone()]);
        assert_eq!(mem_full[&key].records.len(), 3);
        assert_eq!(mem_full[&key].scanned_since_ms, 1_795_050_000_000);

        let oc_db_path = dir.path().join("opencode_in_place.db");
        fs::write(&oc_db_path, b"sqlite-v1").unwrap();
        let oc_fp1 = super::super::transcript::db_wal_fingerprint(&oc_db_path).unwrap();
        let oc_key = oc_db_path.to_string_lossy().into_owned();
        let oc_disk_wider = CachedFileEntry {
            key: oc_key.clone(),
            provider: UsageProviderKind::OpenCode,
            file_size: 9,
            mtime_ms: 1_795_000_000_000,
            next_offset: 9,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: Some(oc_fp1),
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![
                sample_record(1_794_000_000_000),
                sample_record(1_795_000_000_000),
            ],
            updated_at_ms: 1_795_000_000_000,
        };
        fs::write(&oc_db_path, b"sqlite-v2-deleted-old").unwrap();
        let oc_fp2 = super::super::transcript::db_wal_fingerprint(&oc_db_path).unwrap();
        let oc_local_newer = CachedFileEntry {
            file_size: 21,
            mtime_ms: 1_795_100_000_000,
            next_offset: 21,
            scanned_since_ms: 1_795_050_000_000,
            fingerprint: Some(oc_fp2),
            records: vec![sample_record(1_795_100_000_000)],
            updated_at_ms: 1_795_100_000_000,
            ..oc_disk_wider.clone()
        };
        cache
            .upsert_batch(std::slice::from_ref(&oc_disk_wider))
            .unwrap();
        let mut oc_mem = HashMap::from([(oc_key.clone(), oc_local_newer)]);
        let mut oc_revs = HashMap::new();
        let oc_res = cache
            .upsert_keys_checked(std::slice::from_ref(&oc_key), &mut oc_mem, &mut oc_revs)
            .unwrap();
        assert!(oc_res.refreshed_keys.is_empty());
        assert_eq!(oc_mem[&oc_key].records.len(), 1);
        assert_eq!(oc_mem[&oc_key].scanned_since_ms, 1_795_050_000_000);

        fs::write(
            &live_path,
            b"{\"line\":\"COMPLETELY-REPLACED-CONTENT-1234567890\"}\n",
        )
        .unwrap();
        let meta3 = fs::metadata(&live_path).unwrap();
        let fp3 = super::super::transcript::file_identity_fingerprint(&meta3);
        let read3 =
            super::super::transcript::read_transcript_file(&live_path, &[], 0, None, |_| {
                Vec::new()
            })
            .unwrap();
        let local_replaced = CachedFileEntry {
            file_size: meta3.len(),
            mtime_ms: 1_795_200_000_000,
            next_offset: read3.next_offset,
            scanned_since_ms: 1_795_050_000_000,
            guard_hash: read3.guard_hash,
            fingerprint: fp3,
            records: vec![sample_record(1_795_200_000_000)],
            updated_at_ms: 1_795_200_000_000,
            ..disk_wider.clone()
        };

        cache
            .upsert_batch(std::slice::from_ref(&disk_wider))
            .unwrap();
        let mut mem_rep = HashMap::from([(key.clone(), local_replaced)]);
        let mut revs_rep = HashMap::new();
        let res_rep = cache
            .upsert_keys_checked(std::slice::from_ref(&key), &mut mem_rep, &mut revs_rep)
            .unwrap();
        assert!(res_rep.refreshed_keys.is_empty());
        assert_eq!(mem_rep[&key].records.len(), 1);
        assert_eq!(mem_rep[&key].records[0].timestamp_ms, 1_795_200_000_000);
        assert_eq!(mem_rep[&key].scanned_since_ms, 1_795_050_000_000);
        let on_disk = cache.load_all_entries().unwrap();
        assert_eq!(on_disk[&key].records.len(), 1);
        assert_eq!(on_disk[&key].scanned_since_ms, 1_795_050_000_000);
    }

    #[test]
    fn recovery_keeps_marker_on_sidecar_unlink_failure_and_backup_restore_clears_orphan_wal() {
        let dir = TestTempDir::new("sidecar_unlink_and_orphan_wal");
        let db_path = dir.path().join("usage-cache.db");
        let staged_path = sqlite_sidecar_path(&db_path, ".rebuild-999-0000.tmp");

        let staged_entry = CachedFileEntry {
            key: "/nonexistent/staged_ok.jsonl".into(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: 1_795_000_000_000,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_000_000)],
            updated_at_ms: 1_795_000_000_000,
        };
        {
            let mut staged = UsageSqlCache::open_at(&staged_path).unwrap();
            staged
                .upsert_batch(std::slice::from_ref(&staged_entry))
                .unwrap();
            staged
                .conn_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        let staged_id = staged_file_identity(&staged_path);
        fs::write(&db_path, b"old-corrupt-db").unwrap();
        let wal_dir = sqlite_sidecar_path(&db_path, "-wal");
        fs::create_dir(&wal_dir).unwrap();

        let marker = recovery_pending_marker_path(&db_path);
        let staged_name = staged_path.file_name().unwrap().to_str().unwrap();
        fs::write(&marker, format!("{staged_name}\n\n{staged_id}\n")).unwrap();

        finalize_interrupted_recovery_locked(&db_path);
        assert!(!staged_path.exists());
        assert!(db_path.exists());
        assert!(marker.exists());
        assert!(UsageSqlCache::open_at(&db_path).is_err());

        fs::remove_dir(&wal_dir).unwrap();
        let reopened = UsageSqlCache::open_at(&db_path).unwrap();
        assert!(!marker.exists());
        let loaded = reopened.load_all_entries().unwrap();
        assert!(loaded.contains_key(&staged_entry.key));
        drop(reopened);

        let db2 = dir.path().join("restore-orphan.db");
        let bak2 = sqlite_sidecar_path(&db2, ".corrupt-0000000000000001-1-0000");
        {
            let mut bak_cache = UsageSqlCache::open_at(&bak2).unwrap();
            bak_cache
                .upsert_batch(std::slice::from_ref(&staged_entry))
                .unwrap();
            bak_cache
                .conn_mut()
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(sqlite_sidecar_path(&bak2, suffix));
        }
        let orphan_wal = sqlite_sidecar_path(&db2, "-wal");
        fs::write(&orphan_wal, b"stale-incompatible-wal-garbage-bytes").unwrap();
        let marker2 = recovery_pending_marker_path(&db2);
        let bak2_name = bak2.file_name().unwrap().to_str().unwrap();
        fs::write(&marker2, format!("missing.tmp\n{bak2_name}\nu:0:0\n")).unwrap();

        let restored = UsageSqlCache::open_at(&db2).unwrap();
        assert!(!marker2.exists());
        let loaded2 = restored.load_all_entries().unwrap();
        assert!(loaded2.contains_key(&staged_entry.key));
    }

    #[test]
    fn retention_cutoff_guards_nonpositive_and_busy_wal_db_resolves_without_livelock() {
        assert_eq!(retention_cutoff_ms(Some(u32::MAX), 1_700_000_000_000), None);
        assert_eq!(retention_cutoff_ms(Some(10), DAY_MS), None);
        assert!(retention_cutoff_ms(Some(7), 1_700_000_000_000).is_some());

        #[cfg(unix)]
        {
            let dir = TestTempDir::new("busy_wal_occ");
            let provider_db = dir.path().join("busy.db");
            fs::write(&provider_db, b"v1").unwrap();
            let t1 = std::time::UNIX_EPOCH + Duration::from_millis(1_795_000_001_000);
            let t2 = std::time::UNIX_EPOCH + Duration::from_millis(1_795_000_002_000);
            let t3 = std::time::UNIX_EPOCH + Duration::from_millis(1_795_000_003_000);
            fs::OpenOptions::new()
                .write(true)
                .open(&provider_db)
                .unwrap()
                .set_modified(t1)
                .unwrap();
            let fp1 = super::super::transcript::db_wal_fingerprint(&provider_db).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&provider_db)
                .unwrap()
                .set_modified(t2)
                .unwrap();
            let fp2 = super::super::transcript::db_wal_fingerprint(&provider_db).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&provider_db)
                .unwrap()
                .set_modified(t3)
                .unwrap();

            let key = provider_db.to_string_lossy().into_owned();
            let local_entry = CachedFileEntry {
                key,
                provider: UsageProviderKind::OpenCode,
                file_size: 2,
                mtime_ms: 1_795_000_002_000,
                next_offset: 2,
                scanned_since_ms: 0,
                oversized_lines: 0,
                guard_hash: None,
                fingerprint: Some(fp2),
                codex_state: None,
                pi_state: None,
                ag_unit: None,
                records: Vec::new(),
                updated_at_ms: 1_795_000_002_000,
            };
            let disk_rev: CacheRowRev = (1_795_000_001_000, 2, 1_795_000_001_000, 2, 0, Some(fp1));
            assert_eq!(
                compare_peer_conflict("opencode", &disk_rev, &local_entry),
                PeerConflictDecision::LocalWins
            );
        }
    }

    #[test]
    fn r17_stale_writer_respects_peer_delete_incremental_load_and_recovery_deletes() {
        let dir = TestTempDir::new("r17_cache_occ");
        let db_path = dir.path().join("usage-cache.db");
        let k1 = "/nonexistent/r17_a.jsonl".to_string();
        let k2 = "/nonexistent/r17_b.jsonl".to_string();
        let k3 = "/nonexistent/r17_c.jsonl".to_string();
        let mk = |k: &str, ts: i64, upd: i64| CachedFileEntry {
            key: k.to_string(),
            provider: UsageProviderKind::Claude,
            file_size: 100,
            mtime_ms: ts,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: Some(0xabc),
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(ts)],
            updated_at_ms: upd,
        };
        let e1 = mk(&k1, 1_795_000_000_000, 1_795_000_000_000);
        let e2 = mk(&k2, 1_795_000_001_000, 1_795_000_001_000);
        let e3 = mk(&k3, 1_795_000_002_000, 1_795_000_002_000);

        let mut cache = UsageSqlCache::open_at(&db_path).unwrap();
        cache.upsert_batch(&[e1.clone(), e2.clone()]).unwrap();

        let mut known_revs = HashMap::from([
            (k1.clone(), Some(e1.row_rev())),
            (k2.clone(), Some(e2.row_rev())),
        ]);
        cache.delete_keys(std::slice::from_ref(&k1)).unwrap();

        let mut local_entries = HashMap::from([(k1.clone(), e1.clone())]);
        let res = cache
            .upsert_keys_checked(
                std::slice::from_ref(&k1),
                &mut local_entries,
                &mut known_revs,
            )
            .unwrap();
        assert_eq!(res.deleted_keys, vec![k1.clone()]);
        assert!(!local_entries.contains_key(&k1));
        assert!(!known_revs.contains_key(&k1));
        assert!(!cache.load_all_entries().unwrap().contains_key(&k1));

        cache.upsert_batch(std::slice::from_ref(&e3)).unwrap();
        let inc = cache
            .load_changed_entries_and_purge_corrupt(&known_revs)
            .unwrap();
        assert!(inc.present_keys.contains(&k2));
        assert!(inc.present_keys.contains(&k3));
        assert!(!inc.present_keys.contains(&k1));
        assert!(!inc.changed_entries.contains_key(&k2));
        assert!(inc.changed_entries.contains_key(&k3));

        let del_map = HashMap::from([(k2.clone(), Some(e2.row_rev()))]);
        let RecoveryOutcome::Published(rebuilt, merged, _) =
            UsageSqlCache::reset_and_open_with_entries_checked_with_deletes(
                &db_path,
                std::slice::from_ref(&e3),
                &HashSet::new(),
                &HashMap::new(),
                &del_map,
                false,
            )
        else {
            panic!("expected Published");
        };
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].key, k3);
        let final_disk = rebuilt.load_all_entries().unwrap();
        assert!(!final_disk.contains_key(&k2));
        assert!(final_disk.contains_key(&k3));
    }

    #[test]
    fn r18_versioned_v2_readonly_import_deferred_peer_delete_purged_reload_and_oversized_ag_prune()
    {
        let dir = TestTempDir::new("r18_cache_all");
        let legacy_db = dir.path().join("usage-cache.db");
        let v2_db = dir.path().join("usage-cache-v2.db");
        let v3_key = "/nonexistent/v3_preserved.jsonl".to_string();
        {
            let conn = Connection::open(&legacy_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE cached_files (
                    key TEXT PRIMARY KEY,
                    provider TEXT NOT NULL,
                    file_size INTEGER NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    next_offset INTEGER NOT NULL,
                    guard_hash INTEGER,
                    fingerprint TEXT,
                    codex_state_json TEXT,
                    pi_state_json TEXT,
                    records_json TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                PRAGMA user_version = 3;",
            )
            .unwrap();
            let rec_json = r#"[{"provider":"claude","timestamp_ms":1795000000000,"model":"claude-sonnet-4-6","session_id":"s1","totals":{"uncached_input_tokens":100,"cached_input_tokens":0,"cache_creation_tokens":0,"output_tokens":20,"reasoning_tokens":0}}]"#;
            conn.execute(
                "INSERT INTO cached_files VALUES (?1,'claude',100,1795000000000,100,NULL,NULL,NULL,NULL,?2,1795000000000)",
                params![&v3_key, &rec_json],
            )
            .unwrap();
        }
        let mut v2 = UsageSqlCache::open_at(&v2_db).unwrap();
        let v2_loaded = v2.load_all_entries().unwrap();
        assert!(v2_loaded.contains_key(&v3_key));
        assert_eq!(v2_loaded[&v3_key].scanned_since_ms, i64::MAX);
        let legacy_ver: u32 = Connection::open(&legacy_db)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(legacy_ver, 3);

        let defer_path = dir.path().join("defer_then_vanish.jsonl");
        fs::write(&defer_path, b"live").unwrap();
        let defer_key = defer_path.to_string_lossy().into_owned();
        let disk_newer_narrow = CachedFileEntry {
            key: defer_key.clone(),
            provider: UsageProviderKind::Claude,
            file_size: 200,
            mtime_ms: 1_795_000_010_000,
            next_offset: 200,
            scanned_since_ms: 1_794_500_000_000,
            oversized_lines: 0,
            guard_hash: Some(0x1111),
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records: vec![sample_record(1_795_000_010_000)],
            updated_at_ms: 1_795_000_010_000,
        };
        let local_older_wide = CachedFileEntry {
            file_size: 100,
            mtime_ms: 1_795_000_001_000,
            next_offset: 100,
            scanned_since_ms: 0,
            records: vec![sample_record(1_794_000_000_000)],
            updated_at_ms: 1_795_000_011_000,
            ..disk_newer_narrow.clone()
        };
        v2.upsert_batch(std::slice::from_ref(&disk_newer_narrow))
            .unwrap();
        let mut defer_mem = HashMap::from([(defer_key.clone(), local_older_wide)]);
        let mut defer_revs = HashMap::from([(defer_key.clone(), None)]);
        let r_def = v2
            .upsert_keys_checked(
                std::slice::from_ref(&defer_key),
                &mut defer_mem,
                &mut defer_revs,
            )
            .unwrap();
        assert_eq!(r_def.deferred_keys, vec![defer_key.clone()]);
        v2.delete_keys(std::slice::from_ref(&defer_key)).unwrap();
        fs::remove_file(&defer_path).unwrap();
        let r_after_del = v2
            .upsert_keys_checked(
                std::slice::from_ref(&defer_key),
                &mut defer_mem,
                &mut defer_revs,
            )
            .unwrap();
        assert_eq!(r_after_del.deleted_keys, vec![defer_key.clone()]);
        assert!(!v2.load_all_entries().unwrap().contains_key(&defer_key));

        let live_path = dir.path().join("live_reinsert.jsonl");
        fs::write(&live_path, b"still-here").unwrap();
        let live_key = live_path.to_string_lossy().into_owned();
        let live_entry = CachedFileEntry {
            key: live_key.clone(),
            ..disk_newer_narrow.clone()
        };
        let mut live_mem = HashMap::from([(live_key.clone(), live_entry.clone())]);
        let mut live_revs = HashMap::from([(live_key.clone(), Some(live_entry.row_rev()))]);
        let r_live = v2
            .upsert_keys_checked(
                std::slice::from_ref(&live_key),
                &mut live_mem,
                &mut live_revs,
            )
            .unwrap();
        assert!(r_live.deleted_keys.is_empty());
        assert!(v2.load_all_entries().unwrap().contains_key(&live_key));

        let purge_key = "/nonexistent/corrupt_inc_purge.jsonl".to_string();
        let good_copy = CachedFileEntry {
            key: purge_key.clone(),
            ..disk_newer_narrow.clone()
        };
        v2.upsert_batch(std::slice::from_ref(&good_copy)).unwrap();
        let old_rev = good_copy.row_rev();
        v2.conn()
            .execute(
                "UPDATE cached_files SET records_blob = X'FF00FF', updated_at_ms = updated_at_ms + 1 WHERE key = ?1",
                params![&purge_key],
            )
            .unwrap();
        let mut known_for_inc = HashMap::from([(purge_key.clone(), Some(old_rev))]);
        let inc = v2
            .load_changed_entries_and_purge_corrupt(&known_for_inc)
            .unwrap();
        assert!(!inc.present_keys.contains(&purge_key));
        assert!(inc.purged_keys.contains(&purge_key));
        for k in &inc.purged_keys {
            known_for_inc.remove(k);
        }
        let mut dirty_restore = HashMap::from([(purge_key.clone(), good_copy)]);
        let r_restore = v2
            .upsert_keys_checked(
                std::slice::from_ref(&purge_key),
                &mut dirty_restore,
                &mut known_for_inc,
            )
            .unwrap();
        assert!(r_restore.deleted_keys.is_empty());
        assert!(v2.load_all_entries().unwrap().contains_key(&purge_key));

        let ag_live_path = dir.path().join("live_oversized_ag.vscdb");
        fs::write(&ag_live_path, b"live-ag").unwrap();
        let ag_live_key = ag_live_path.to_string_lossy().into_owned();
        let ag_arch_key = "/nonexistent/vanished_archive_ag.vscdb".to_string();
        let now_ms = 1_795_200_000_000i64;
        let arch_entry = CachedFileEntry {
            key: ag_arch_key.clone(),
            provider: UsageProviderKind::Antigravity,
            file_size: 100,
            mtime_ms: now_ms - 20 * DAY_MS,
            next_offset: 100,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: None,
            fingerprint: None,
            codex_state: None,
            pi_state: None,
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![AntigravityCandidate {
                    record: sample_record(now_ms - 20 * DAY_MS),
                    model_id: 1,
                    model_quality: 2,
                    keys: vec!["shared-req-1".into()],
                    timestamp_quality: 2,
                }],
                models: HashMap::new(),
                project: None,
            }),
            records: Vec::new(),
            updated_at_ms: now_ms - 20 * DAY_MS,
        };
        let live_over_entry = CachedFileEntry {
            key: ag_live_key.clone(),
            ag_unit: Some(AntigravityDbCacheUnit {
                candidates: vec![AntigravityCandidate {
                    record: sample_record(now_ms - DAY_MS),
                    model_id: 1,
                    model_quality: 2,
                    keys: vec!["shared-req-1".into()],
                    timestamp_quality: 0,
                }],
                models: HashMap::new(),
                project: None,
            }),
            updated_at_ms: now_ms,
            ..arch_entry.clone()
        };
        v2.upsert_batch(std::slice::from_ref(&arch_entry)).unwrap();
        let mut prune_entries = HashMap::from([
            (ag_arch_key.clone(), arch_entry),
            (ag_live_key.clone(), live_over_entry),
        ]);
        let skip = HashSet::from([ag_live_key]);
        v2.prune_expired_excluding(&mut prune_entries, Some(7), now_ms, &skip)
            .unwrap();
        assert!(prune_entries.contains_key(&ag_arch_key));
        assert!(v2.load_all_entries().unwrap().contains_key(&ag_arch_key));
    }
}
