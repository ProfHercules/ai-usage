use rusqlite::{Connection, OptionalExtension, params};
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

pub const CACHE_SCHEMA_VERSION: u32 = 13;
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

fn decode_records_bin(buf: &[u8], pool: &mut FxHashSet<Arc<str>>) -> Option<Vec<UsageRecord>> {
    let mut pos = 0usize;
    let mut staged = Vec::new();
    let mut out = decode_records_from(buf, &mut pos, pool, &mut staged)?;
    if pos != buf.len() {
        return None;
    }
    out.retain(|r| super::format::validate_timestamp_ms(r.timestamp_ms).is_some());
    pool.extend(staged);
    Some(out)
}

fn decode_records_from(
    buf: &[u8],
    pos: &mut usize,
    pool: &FxHashSet<Arc<str>>,
    staged: &mut Vec<Arc<str>>,
) -> Option<Vec<UsageRecord>> {
    if buf.get(*pos) != Some(&RECORDS_BIN_VERSION) {
        return None;
    }
    *pos += 1;
    let str_count = usize::try_from(read_uvarint(buf, pos)?).ok()?;
    if str_count > MAX_DECODE_ITEMS || str_count > buf.len().saturating_sub(*pos) {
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
    if rec_count > MAX_DECODE_ITEMS || rec_count > remaining / MIN_RECORD_BYTES {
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

fn decode_ag_unit_bin(
    buf: &[u8],
    pool: &mut FxHashSet<Arc<str>>,
) -> Option<AntigravityDbCacheUnit> {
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
    candidates.retain(|c| super::format::validate_timestamp_ms(c.record.timestamp_ms).is_some());
    pool.extend(staged);
    Some(AntigravityDbCacheUnit {
        candidates,
        models,
        project,
    })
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

#[derive(Debug, Clone)]
pub struct CachedFileMeta {
    pub provider: UsageProviderKind,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub next_offset: u64,
    pub scanned_since_ms: i64,
    pub oversized_lines: u64,
    pub guard_hash: Option<u64>,
    pub fingerprint: Option<Box<str>>,
    pub codex_malformed_records: u64,
    pub has_ag_unit: bool,
    pub updated_at_ms: i64,
}

impl CachedFileEntry {
    pub fn meta(&self) -> CachedFileMeta {
        CachedFileMeta {
            provider: self.provider,
            file_size: self.file_size,
            mtime_ms: self.mtime_ms,
            next_offset: self.next_offset,
            scanned_since_ms: self.scanned_since_ms,
            oversized_lines: self.oversized_lines,
            guard_hash: self.guard_hash,
            fingerprint: self.fingerprint.as_deref().map(Box::from),
            codex_malformed_records: self.codex_state.as_ref().map_or(0, |s| s.malformed_records),
            has_ag_unit: self.ag_unit.is_some(),
            updated_at_ms: self.updated_at_ms,
        }
    }
}

pub fn usage_cache_db_path() -> PathBuf {
    app_data_dir().join("usage-cache.db")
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

fn is_too_big_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if e.extended_code == rusqlite::ffi::SQLITE_TOOBIG
                || e.code == rusqlite::ErrorCode::TooBig
    )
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
    codex_malformed_records INTEGER NOT NULL DEFAULT 0,
    has_ag_unit INTEGER NOT NULL DEFAULT 0,
    codex_state_json TEXT,
    pi_state_json TEXT,
    ag_unit_blob BLOB,
    records_blob BLOB NOT NULL,
    updated_at_ms INTEGER NOT NULL
);";

const UPSERT_CACHED_FILE_SQL: &str = "INSERT INTO cached_files (
    key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
    oversized_lines, guard_hash, fingerprint, codex_malformed_records, has_ag_unit,
    codex_state_json, pi_state_json, ag_unit_blob, records_blob, updated_at_ms
 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
 ON CONFLICT(key) DO UPDATE SET
    provider = excluded.provider,
    file_size = excluded.file_size,
    mtime_ms = excluded.mtime_ms,
    next_offset = excluded.next_offset,
    scanned_since_ms = excluded.scanned_since_ms,
    oversized_lines = excluded.oversized_lines,
    guard_hash = excluded.guard_hash,
    fingerprint = excluded.fingerprint,
    codex_malformed_records = excluded.codex_malformed_records,
    has_ag_unit = excluded.has_ag_unit,
    codex_state_json = excluded.codex_state_json,
    pi_state_json = excluded.pi_state_json,
    ag_unit_blob = excluded.ag_unit_blob,
    records_blob = excluded.records_blob,
    updated_at_ms = excluded.updated_at_ms";

fn execute_upsert(
    stmt: &mut rusqlite::Statement<'_>,
    entry: &CachedFileEntry,
) -> rusqlite::Result<()> {
    let records_blob = try_encode_records_bin(&entry.records).ok_or_else(|| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
            Some("cache entry exceeds maximum binary record count".to_string()),
        )
    })?;
    let codex_malformed = entry
        .codex_state
        .as_ref()
        .map_or(0u64, |s| s.malformed_records);
    let has_ag_unit = i64::from(entry.ag_unit.is_some());
    let codex_state_json = entry
        .codex_state
        .as_ref()
        .and_then(|s| serde_json::to_string(s).ok());
    let pi_state_json = entry
        .pi_state
        .as_ref()
        .and_then(|s| serde_json::to_string(s).ok());
    let ag_unit_blob = match entry.ag_unit.as_ref() {
        Some(u) => Some(try_encode_ag_unit_bin(u).ok_or_else(|| {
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
        codex_malformed.min(i64::MAX as u64) as i64,
        has_ag_unit,
        codex_state_json,
        pi_state_json,
        ag_unit_blob,
        records_blob,
        entry.updated_at_ms,
    ])?;
    Ok(())
}

fn decode_cached_file_meta_row(row: &rusqlite::Row<'_>) -> Option<(String, CachedFileMeta)> {
    let key: String = row.get(1).ok()?;
    let provider_raw: String = row.get(2).ok()?;
    let provider = UsageProviderKind::from_id(&provider_raw)?;
    let file_size: i64 = row.get(3).ok()?;
    let mtime_ms: i64 = row.get(4).ok()?;
    let next_offset: i64 = row.get(5).ok()?;
    let scanned_since_ms: i64 = row.get(6).ok()?;
    let oversized_lines: i64 = row.get(7).ok()?;
    let codex_malformed: i64 = row.get(10).ok()?;
    if file_size < 0 || next_offset < 0 || oversized_lines < 0 || codex_malformed < 0 {
        return None;
    }
    let guard_hash: Option<i64> = row.get(8).ok()?;
    let fingerprint: Option<String> = row.get(9).ok()?;
    let has_ag_unit: i64 = row.get(11).ok()?;
    let updated_at_ms: i64 = row.get(12).ok()?;
    Some((
        key,
        CachedFileMeta {
            provider,
            file_size: file_size as u64,
            mtime_ms,
            next_offset: next_offset as u64,
            scanned_since_ms,
            oversized_lines: oversized_lines as u64,
            guard_hash: guard_hash.map(|v| v as u64),
            fingerprint: fingerprint.map(String::into_boxed_str),
            codex_malformed_records: codex_malformed as u64,
            has_ag_unit: has_ag_unit != 0,
            updated_at_ms,
        },
    ))
}

fn decode_cached_file_row(
    row: &rusqlite::Row<'_>,
    str_pool: &mut FxHashSet<Arc<str>>,
) -> Option<CachedFileEntry> {
    let key: String = row.get(1).ok()?;
    let provider_raw: String = row.get(2).ok()?;
    let provider = UsageProviderKind::from_id(&provider_raw)?;
    let file_size: i64 = row.get(3).ok()?;
    let mtime_ms: i64 = row.get(4).ok()?;
    let next_offset: i64 = row.get(5).ok()?;
    let scanned_since_ms: i64 = row.get(6).ok()?;
    let oversized_lines: i64 = row.get(7).ok()?;
    if file_size < 0 || next_offset < 0 || oversized_lines < 0 {
        return None;
    }
    let guard_hash: Option<i64> = row.get(8).ok()?;
    let fingerprint: Option<String> = row.get(9).ok()?;
    let codex_state_json: Option<String> = row.get(10).ok()?;
    let pi_state_json: Option<String> = row.get(11).ok()?;
    let ag_unit = match row.get_ref(12).and_then(|v| Ok(v.as_bytes_or_null()?)) {
        Ok(Some(blob)) => Some(decode_ag_unit_bin(blob, str_pool)?),
        Ok(None) => None,
        Err(_) => return None,
    };
    let records_blob = row.get_ref(13).and_then(|v| Ok(v.as_bytes()?)).ok()?;
    let records = decode_records_bin(records_blob, str_pool)?;
    let updated_at_ms: i64 = row.get(14).ok()?;

    let codex_state = match codex_state_json.as_deref() {
        Some(s) => Some(serde_json::from_str::<CodexScanState>(s).ok()?),
        None => None,
    };
    let pi_state = match pi_state_json.as_deref() {
        Some(s) => Some(serde_json::from_str::<PiScanState>(s).ok()?),
        None => None,
    };

    Some(CachedFileEntry {
        key,
        provider,
        file_size: file_size as u64,
        mtime_ms,
        next_offset: next_offset as u64,
        scanned_since_ms,
        oversized_lines: oversized_lines as u64,
        guard_hash: guard_hash.map(|v| v as u64),
        fingerprint,
        codex_state,
        pi_state,
        ag_unit,
        records,
        updated_at_ms,
    })
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_db_files(path: &Path) {
    let _ = fs::remove_file(path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(sqlite_sidecar_path(path, suffix));
    }
}

pub struct UsageSqlCache {
    conn: Option<Connection>,
}

impl Drop for UsageSqlCache {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

impl UsageSqlCache {
    fn conn_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("cache connection active")
    }

    pub fn open_at(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_millis(500))?;
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4096;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 0;",
        )?;

        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current_ver: i64 = tx
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0);
        if current_ver != i64::from(CACHE_SCHEMA_VERSION) {
            tx.execute_batch(&format!(
                "DROP TABLE IF EXISTS cached_files;
                 {CREATE_LATEST_TABLE_SQL}
                 PRAGMA user_version = {CACHE_SCHEMA_VERSION};"
            ))?;
        } else {
            tx.execute_batch(CREATE_LATEST_TABLE_SQL)?;
        }
        tx.commit()?;

        Ok(Self { conn: Some(conn) })
    }

    pub fn open_or_recreate(path: &Path) -> rusqlite::Result<Self> {
        match Self::open_at(path) {
            Ok(cache) => Ok(cache),
            Err(err) if is_corrupt_sqlite_error(&err) => Self::reset_and_open(path),
            Err(err) => Err(err),
        }
    }

    pub fn reset_and_open(path: &Path) -> rusqlite::Result<Self> {
        remove_db_files(path);
        Self::open_at(path)
    }

    pub fn shrink_memory(&mut self) {
        if let Some(ref conn) = self.conn {
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }

    pub fn load_file_metas(&mut self) -> rusqlite::Result<HashMap<String, CachedFileMeta>> {
        let mut map = HashMap::new();
        let mut bad_rowids = Vec::new();
        {
            let mut stmt = self.conn_mut().prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_malformed_records,
                        has_ag_unit, updated_at_ms
                 FROM cached_files",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let rowid = row.get::<_, i64>(0).ok();
                if let Some((key, meta)) = decode_cached_file_meta_row(row) {
                    map.insert(key, meta);
                } else if let Some(id) = rowid {
                    bad_rowids.push(id);
                }
            }
        }
        self.delete_rowids(&bad_rowids)?;
        map.shrink_to_fit();
        Ok(map)
    }

    pub fn load_entry(&mut self, key: &str) -> rusqlite::Result<Option<CachedFileEntry>> {
        let mut str_pool: FxHashSet<Arc<str>> = FxHashSet::default();
        let mut bad_rowid = None;
        let found = {
            let mut stmt = self.conn_mut().prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files
                 WHERE key = ?1",
            )?;
            let mut rows = stmt.query(params![key])?;
            if let Some(row) = rows.next()? {
                let rowid = row.get::<_, i64>(0).ok();
                if let Some(entry) = decode_cached_file_row(row, &mut str_pool) {
                    Some(entry)
                } else {
                    bad_rowid = rowid;
                    None
                }
            } else {
                None
            }
        };
        if let Some(id) = bad_rowid {
            self.delete_rowids(&[id])?;
        }
        Ok(found)
    }

    pub fn load_resume_states(
        &mut self,
        key: &str,
    ) -> rusqlite::Result<(Option<CodexScanState>, Option<PiScanState>)> {
        let mut stmt = self
            .conn_mut()
            .prepare("SELECT codex_state_json, pi_state_json FROM cached_files WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        let Some(row) = rows.next()? else {
            return Ok((None, None));
        };
        let codex_json: Option<String> = row.get(0).ok().flatten();
        let pi_json: Option<String> = row.get(1).ok().flatten();
        let codex = codex_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<CodexScanState>(s).ok());
        let pi = pi_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<PiScanState>(s).ok());
        Ok((codex, pi))
    }

    fn delete_rowids(&mut self, rowids: &[i64]) -> rusqlite::Result<()> {
        if rowids.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut del = tx.prepare("DELETE FROM cached_files WHERE rowid = ?1")?;
            for &id in rowids {
                del.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn stream_entries_ordered(
        &mut self,
        mut visit: impl FnMut(CachedFileEntry),
    ) -> rusqlite::Result<()> {
        let mut bad_rowids = Vec::new();
        let mut str_pool: FxHashSet<Arc<str>> = FxHashSet::default();
        {
            let mut stmt = self.conn_mut().prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files
                 ORDER BY key ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let rowid = row.get::<_, i64>(0).ok();
                if let Some(entry) = decode_cached_file_row(row, &mut str_pool) {
                    visit(entry);
                } else if let Some(id) = rowid {
                    bad_rowids.push(id);
                }
                if str_pool.len() > 8192 {
                    str_pool.clear();
                }
            }
        }
        self.delete_rowids(&bad_rowids)?;
        Ok(())
    }

    pub fn upsert_entries(&mut self, entries: &[CachedFileEntry]) -> rusqlite::Result<Vec<String>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let mut oversized = Vec::new();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
            for entry in entries {
                match execute_upsert(&mut stmt, entry) {
                    Ok(()) => {}
                    Err(err) if is_too_big_error(&err) => oversized.push(entry.key.clone()),
                    Err(err) => return Err(err),
                }
            }
        }
        tx.commit()?;
        Ok(oversized)
    }

    pub fn prune_expired_disk(
        &mut self,
        file_metas: &mut HashMap<String, CachedFileMeta>,
        retention_days: Option<u32>,
        now_ms: i64,
        memory_only: &mut HashMap<String, CachedFileEntry>,
    ) -> rusqlite::Result<bool> {
        let Some(cutoff) = retention_cutoff_ms(retention_days, now_ms) else {
            return Ok(false);
        };

        let mut deleted_keys: Vec<String> = Vec::new();
        let mut updated_entries: Vec<CachedFileEntry> = Vec::new();
        let mut ag_entries: HashMap<String, CachedFileEntry> = HashMap::new();

        for (k, e) in memory_only.iter() {
            if e.provider == UsageProviderKind::Antigravity {
                ag_entries.insert(k.clone(), e.clone());
            } else {
                let has_expired = e.records.iter().any(|r| r.timestamp_ms < cutoff);
                if has_expired {
                    let mut next = e.clone();
                    next.records.retain(|r| r.timestamp_ms >= cutoff);
                    if next.records.is_empty() && !Path::new(k).exists() {
                        deleted_keys.push(k.clone());
                    } else {
                        next.scanned_since_ms = next.scanned_since_ms.max(cutoff);
                        updated_entries.push(next);
                    }
                } else if e.records.is_empty() && !Path::new(k).exists() {
                    deleted_keys.push(k.clone());
                }
            }
        }

        let mut bad_rowids = Vec::new();
        {
            let mut str_pool: FxHashSet<Arc<str>> = FxHashSet::default();
            let mut stmt = self.conn_mut().prepare(
                "SELECT rowid, key, provider, file_size, mtime_ms, next_offset, scanned_since_ms,
                        oversized_lines, guard_hash, fingerprint, codex_state_json, pi_state_json,
                        ag_unit_blob, records_blob, updated_at_ms
                 FROM cached_files",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let rowid = row.get::<_, i64>(0).ok();
                let Some(entry) = decode_cached_file_row(row, &mut str_pool) else {
                    if let Some(id) = rowid {
                        bad_rowids.push(id);
                    }
                    continue;
                };
                if str_pool.len() > 8192 {
                    str_pool.clear();
                }
                if memory_only.contains_key(&entry.key) {
                    continue;
                }
                if entry.provider == UsageProviderKind::Antigravity {
                    ag_entries.insert(entry.key.clone(), entry);
                    continue;
                }
                let has_expired = entry.records.iter().any(|r| r.timestamp_ms < cutoff);
                if !has_expired {
                    if entry.records.is_empty() && !Path::new(&entry.key).exists() {
                        deleted_keys.push(entry.key);
                    }
                    continue;
                }
                let mut next = entry;
                next.records.retain(|r| r.timestamp_ms >= cutoff);
                if next.records.is_empty() && !Path::new(&next.key).exists() {
                    deleted_keys.push(next.key);
                } else {
                    next.scanned_since_ms = next.scanned_since_ms.max(cutoff);
                    updated_entries.push(next);
                }
            }
        }

        if !ag_entries.is_empty() {
            let mut ag_ordered: Vec<(&str, bool, &AntigravityDbCacheUnit)> = ag_entries
                .iter()
                .filter_map(|(k, e)| {
                    e.ag_unit
                        .as_ref()
                        .map(|u| (k.as_str(), Path::new(k).exists(), u))
                })
                .collect();
            ag_ordered.sort_unstable_by(|a, b| a.0.cmp(b.0));
            let ag_refs: Vec<(&AntigravityDbCacheUnit, bool)> = ag_ordered
                .iter()
                .map(|(_, exists, u)| (*u, *exists))
                .collect();
            let ag_resolved =
                super::providers::antigravity::resolve_antigravity_candidate_timestamps(&ag_refs);
            let ag_info_by_key: HashMap<String, (bool, Vec<(i64, bool)>)> = ag_ordered
                .into_iter()
                .map(|(k, exists, _)| (k.to_string(), exists))
                .zip(ag_resolved)
                .map(|((k, exists), info)| (k, (exists, info)))
                .collect();

            for (key, entry) in ag_entries {
                let exists = ag_info_by_key
                    .get(&key)
                    .map(|(ex, _)| *ex)
                    .unwrap_or_else(|| Path::new(&key).exists());
                if exists {
                    continue;
                }
                let Some(ag_unit) = entry.ag_unit.as_ref() else {
                    deleted_keys.push(key);
                    continue;
                };
                if ag_unit.candidates.is_empty() {
                    deleted_keys.push(key);
                    continue;
                }
                let Some((_, info_list)) = ag_info_by_key.get(&key) else {
                    deleted_keys.push(key);
                    continue;
                };
                let any_dropped = (0..ag_unit.candidates.len()).any(|idx| {
                    let (resolved, in_live_group) =
                        info_list.get(idx).copied().unwrap_or((i64::MAX, false));
                    resolved < cutoff && !in_live_group
                });
                if !any_dropped {
                    continue;
                }
                let mut next = entry;
                if let Some(u) = next.ag_unit.as_mut() {
                    let mut idx = 0usize;
                    u.candidates.retain(|_| {
                        let (resolved, in_live_group) =
                            info_list.get(idx).copied().unwrap_or((i64::MAX, false));
                        idx += 1;
                        resolved >= cutoff || in_live_group
                    });
                    if u.candidates.is_empty() {
                        deleted_keys.push(key);
                    } else {
                        next.scanned_since_ms = next.scanned_since_ms.max(cutoff);
                        updated_entries.push(next);
                    }
                }
            }
        }

        if deleted_keys.is_empty() && updated_entries.is_empty() && bad_rowids.is_empty() {
            return Ok(false);
        }

        let mut new_oversized: HashSet<String> = HashSet::new();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            if !bad_rowids.is_empty() {
                let mut del_rid = tx.prepare("DELETE FROM cached_files WHERE rowid = ?1")?;
                for id in &bad_rowids {
                    del_rid.execute(params![id])?;
                }
            }
            if !deleted_keys.is_empty() {
                let mut del = tx.prepare("DELETE FROM cached_files WHERE key = ?1")?;
                for key in &deleted_keys {
                    del.execute(params![key])?;
                }
            }
            if !updated_entries.is_empty() {
                let mut ins = tx.prepare(UPSERT_CACHED_FILE_SQL)?;
                for entry in &updated_entries {
                    match execute_upsert(&mut ins, entry) {
                        Ok(()) => {}
                        Err(err) if is_too_big_error(&err) => {
                            new_oversized.insert(entry.key.clone());
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        tx.commit()?;

        for key in &deleted_keys {
            file_metas.remove(key);
            memory_only.remove(key);
        }
        for entry in updated_entries {
            let meta = entry.meta();
            file_metas.insert(entry.key.clone(), meta);
            if new_oversized.contains(&entry.key) {
                memory_only.insert(entry.key.clone(), entry);
            } else {
                memory_only.remove(&entry.key);
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub fn load_all_entries(&mut self) -> rusqlite::Result<HashMap<String, CachedFileEntry>> {
        let mut map = HashMap::new();
        self.stream_entries_ordered(|entry| {
            map.insert(entry.key.clone(), entry);
        })?;
        Ok(map)
    }

    #[cfg(test)]
    pub fn upsert_batch(&mut self, entries: &[CachedFileEntry]) -> rusqlite::Result<Vec<String>> {
        self.upsert_entries(entries)
    }

    #[cfg(test)]
    pub fn delete_keys(&mut self, keys: &[String]) -> rusqlite::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare("DELETE FROM cached_files WHERE key = ?1")?;
            for key in keys {
                stmt.execute(params![key])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("ai_usage_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_record(ts: i64) -> UsageRecord {
        UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: ts,
            model: "claude-sonnet-4-6".into(),
            rate_model: Some("anthropic/claude-sonnet-4-6".into()),
            session_id: "sess-1".into(),
            project: Some("/Users/dev/app".into()),
            totals: UsageTokenTotals {
                uncached_input_tokens: 1_200,
                cached_input_tokens: 4_500,
                cache_creation_tokens: 300,
                output_tokens: 250,
                reasoning_tokens: 80,
            },
            cache_creation_1h_tokens: 100,
            reported_cost_usd: Some(0.0123),
            speed: UsageSpeed::Fast,
            dedupe_key: Some("claude:req-1".into()),
        }
    }

    fn sample_entry(key: &str, records: Vec<UsageRecord>, updated_at_ms: i64) -> CachedFileEntry {
        CachedFileEntry {
            key: key.to_string(),
            provider: UsageProviderKind::Claude,
            file_size: 2048,
            mtime_ms: updated_at_ms,
            next_offset: 2048,
            scanned_since_ms: 0,
            oversized_lines: 0,
            guard_hash: Some(0x1234_5678),
            fingerprint: Some("1:2:3:4".into()),
            codex_state: None,
            pi_state: None,
            ag_unit: None,
            records,
            updated_at_ms,
        }
    }

    #[test]
    fn binary_codecs_round_trip_and_reject_corrupt_payloads() {
        let now_ms = 1_795_200_000_000i64;
        let recs = vec![sample_record(now_ms - 1000), sample_record(now_ms)];
        let encoded = encode_records_bin(&recs);
        let mut pool = FxHashSet::default();
        let decoded = decode_records_bin(&encoded, &mut pool).expect("records decode");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].model.as_ref(), "claude-sonnet-4-6");
        assert_eq!(decoded[0].speed, UsageSpeed::Fast);
        assert_eq!(decoded[0].cache_creation_1h_tokens, 100);
        assert_eq!(decoded[0].totals.reasoning_tokens, 80);
        assert!(decode_records_bin(&encoded[..encoded.len() - 1], &mut pool).is_none());
        let mut bad_ver = encoded.clone();
        bad_ver[0] = 99;
        assert!(decode_records_bin(&bad_ver, &mut pool).is_none());

        let unit = AntigravityDbCacheUnit {
            candidates: vec![AntigravityCandidate {
                record: sample_record(now_ms),
                model_id: 1417,
                model_quality: 2,
                keys: vec!["ag-key-1".into(), "ag-key-2".into()],
                timestamp_quality: 2,
            }],
            models: HashMap::from([(1417, Some("gemini-4-neon".into()))]),
            project: Some("/Users/dev/app".into()),
        };
        let ag_bin = encode_ag_unit_bin(&unit);
        let ag_dec = decode_ag_unit_bin(&ag_bin, &mut pool).expect("ag decode");
        assert_eq!(ag_dec.candidates.len(), 1);
        assert_eq!(ag_dec.candidates[0].keys, vec!["ag-key-1", "ag-key-2"]);
        assert_eq!(
            ag_dec.models.get(&1417).and_then(|v| v.as_deref()),
            Some("gemini-4-neon")
        );
        assert!(decode_ag_unit_bin(&ag_bin[..ag_bin.len() - 1], &mut pool).is_none());
    }

    #[test]
    fn open_resets_schema_mismatch_recreates_corrupt_db_and_purges_bad_row() {
        let dir = TestDir::new("cache_reset_purge");
        let db_path = dir.path().join("usage-cache.db");
        let now_ms = 1_795_200_000_000i64;

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cached_files (key TEXT PRIMARY KEY, old_col TEXT);
                 INSERT INTO cached_files VALUES ('old', 'x');
                 PRAGMA user_version = -1;",
            )
            .unwrap();
        }
        let mut cache = UsageSqlCache::open_or_recreate(&db_path).unwrap();
        assert!(cache.load_all_entries().unwrap().is_empty());

        let e_good = sample_entry("/tmp/good.jsonl", vec![sample_record(now_ms)], now_ms);
        let e_bad = sample_entry("/tmp/bad.jsonl", vec![sample_record(now_ms)], now_ms);
        cache.upsert_batch(&[e_good, e_bad]).unwrap();
        cache
            .conn_mut()
            .execute(
                "UPDATE cached_files SET records_blob = X'FF00FF' WHERE key = '/tmp/bad.jsonl'",
                [],
            )
            .unwrap();
        let loaded = cache.load_all_entries().unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("/tmp/good.jsonl"));
        drop(cache);

        fs::write(&db_path, b"not a sqlite database header at all").unwrap();
        let mut recreated = UsageSqlCache::open_or_recreate(&db_path).unwrap();
        assert!(recreated.load_all_entries().unwrap().is_empty());
    }

    #[test]
    fn prune_expired_trims_old_records_and_preserves_live_antigravity_group() {
        let dir = TestDir::new("cache_prune_expired");
        let db_path = dir.path().join("usage-cache.db");
        let now_ms = 1_795_200_000_000i64;

        let live_file = dir.path().join("live.jsonl");
        fs::write(&live_file, b"{}\n").unwrap();
        let live_key = live_file.to_string_lossy().into_owned();
        let vanished_key = dir
            .path()
            .join("vanished.jsonl")
            .to_string_lossy()
            .into_owned();

        let ag_live = dir.path().join("live_ag.vscdb");
        fs::write(&ag_live, b"db").unwrap();
        let ag_live_key = ag_live.to_string_lossy().into_owned();
        let ag_arch_key = dir
            .path()
            .join("vanished_ag.vscdb")
            .to_string_lossy()
            .into_owned();

        let live_entry = sample_entry(
            &live_key,
            vec![
                sample_record(now_ms - 20 * DAY_MS),
                sample_record(now_ms - DAY_MS),
            ],
            now_ms,
        );
        let vanished_entry = sample_entry(
            &vanished_key,
            vec![sample_record(now_ms - 20 * DAY_MS)],
            now_ms - 20 * DAY_MS,
        );
        let ag_arch = CachedFileEntry {
            provider: UsageProviderKind::Antigravity,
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
            ..sample_entry(&ag_arch_key, Vec::new(), now_ms - 20 * DAY_MS)
        };
        let ag_live_entry = CachedFileEntry {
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
            ..ag_arch.clone()
        };

        let mut cache = UsageSqlCache::open_or_recreate(&db_path).unwrap();
        cache
            .upsert_batch(&[
                live_entry.clone(),
                vanished_entry.clone(),
                ag_arch.clone(),
                ag_live_entry.clone(),
            ])
            .unwrap();
        let mut metas = HashMap::from([
            (live_key.clone(), live_entry.meta()),
            (vanished_key.clone(), vanished_entry.meta()),
            (ag_arch_key.clone(), ag_arch.meta()),
            (ag_live_key.clone(), ag_live_entry.meta()),
        ]);
        let mut memory_only = HashMap::new();
        assert!(
            cache
                .prune_expired_disk(&mut metas, Some(7), now_ms, &mut memory_only)
                .unwrap()
        );
        assert!(!metas.contains_key(&vanished_key));
        assert!(metas.contains_key(&live_key));
        assert!(metas.contains_key(&ag_arch_key));

        let disk = cache.load_all_entries().unwrap();
        assert!(!disk.contains_key(&vanished_key));
        assert_eq!(disk[&live_key].records.len(), 1);
        assert!(disk.contains_key(&ag_arch_key));
    }
}
