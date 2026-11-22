use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::usage::format::{normalize_project_path, validate_timestamp_ms};
use crate::usage::transcript::{expand_home_path, file_mtime_ms};
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

const TRAJECTORY_WORKSPACES: u32 = 1;
const WORKSPACE_URI: u32 = 1;
const TRAJECTORY_TIMESTAMP: u32 = 2;
const TRAJECTORY_WORKSPACE_URIS: u32 = 7;

enum WireValue<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn read_varint(bytes: &[u8], offset: &mut usize) -> Result<u64, &'static str> {
    let mut value: u64 = 0;
    for shift in (0..70).step_by(7) {
        let Some(&byte) = bytes.get(*offset) else {
            return Err("truncated varint");
        };
        *offset += 1;
        if shift == 63 && byte > 1 {
            return Err("varint overflow");
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err("varint too long")
}

struct ProtoIter<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> ProtoIter<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn next_field(&mut self) -> Result<Option<(u32, WireValue<'a>)>, &'static str> {
        if self.offset >= self.bytes.len() {
            return Ok(None);
        }
        let tag = read_varint(self.bytes, &mut self.offset)?;
        let raw_field = tag >> 3;
        let wire_type = (tag & 0x07) as u8;
        if raw_field == 0 || raw_field > 0x1FFF_FFFF {
            return Err("invalid protobuf field number");
        }
        let field_number = raw_field as u32;
        let val = match wire_type {
            0 => WireValue::Varint(read_varint(self.bytes, &mut self.offset)?),
            1 => {
                if self.bytes.len() - self.offset < 8 {
                    return Err("truncated fixed64");
                }
                self.offset += 8;
                WireValue::Fixed
            }
            5 => {
                if self.bytes.len() - self.offset < 4 {
                    return Err("truncated fixed32");
                }
                self.offset += 4;
                WireValue::Fixed
            }
            2 => {
                let raw_len = read_varint(self.bytes, &mut self.offset)?;
                let len =
                    usize::try_from(raw_len).map_err(|_| "length-delimited field overflow")?;
                if len > self.bytes.len() - self.offset {
                    return Err("truncated length-delimited field");
                }
                let slice = &self.bytes[self.offset..self.offset + len];
                self.offset += len;
                WireValue::Bytes(slice)
            }
            _ => return Err("unsupported protobuf wire type"),
        };
        Ok(Some((field_number, val)))
    }
}

fn decode_timestamp_slice(bytes: &[u8]) -> Option<i64> {
    let mut iter = ProtoIter::new(bytes);
    let mut seconds = 0u64;
    let mut nanos = 0u64;
    while let Some((field, val)) = iter.next_field().ok()? {
        if let WireValue::Varint(v) = val {
            if field == 1 {
                seconds = v;
            } else if field == 2 {
                nanos = v;
            }
        }
    }
    if seconds > 0 && nanos < 1_000_000_000 {
        let secs = i64::try_from(seconds).ok()?;
        let ms = secs
            .checked_mul(1000)?
            .checked_add((nanos / 1_000_000) as i64)?;
        validate_timestamp_ms(ms)
    } else {
        None
    }
}

#[derive(Default)]
struct DecodedUsage {
    model_id: u64,
    uncached_input: u64,
    output: u64,
    cache_creation: u64,
    cached_input: u64,
    key_7: Option<String>,
    reasoning: u64,
    completion_plus: u64,
    key_11: Option<String>,
    key_12: Option<String>,
}

fn decode_usage_slice(bytes: &[u8]) -> Result<DecodedUsage, &'static str> {
    let mut out = DecodedUsage::default();
    let mut iter = ProtoIter::new(bytes);
    while let Some((field, val)) = iter.next_field()? {
        match (field, val) {
            (1, WireValue::Varint(v)) => out.model_id = v,
            (2, WireValue::Varint(v)) => out.uncached_input = v,
            (3, WireValue::Varint(v)) => out.output = v,
            (4, WireValue::Varint(v)) => out.cache_creation = v,
            (5, WireValue::Varint(v)) => out.cached_input = v,
            (9, WireValue::Varint(v)) => out.reasoning = v,
            (10, WireValue::Varint(v)) => out.completion_plus = v,
            (7, WireValue::Bytes(b)) if out.key_7.is_none() => {
                if let Ok(s) = std::str::from_utf8(b) {
                    let t = s.trim();
                    if !t.is_empty() {
                        out.key_7 = Some(t.to_string());
                    }
                }
            }
            (11, WireValue::Bytes(b)) if out.key_11.is_none() => {
                if let Ok(s) = std::str::from_utf8(b) {
                    let t = s.trim();
                    if !t.is_empty() {
                        out.key_11 = Some(t.to_string());
                    }
                }
            }
            (12, WireValue::Bytes(b)) if out.key_12.is_none() => {
                if let Ok(s) = std::str::from_utf8(b) {
                    let t = s.trim();
                    if !t.is_empty() {
                        out.key_12 = Some(t.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn fallback_model_id(id: u64) -> Option<&'static str> {
    Some(match id {
        246 => "gemini-2.5-pro",
        312 => "gemini-2.5-flash",
        313 | 329 => "gemini-2.5-flash-thinking",
        330 => "gemini-2.5-flash-lite",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b-medium",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1047 | 1084 => "gemini-3-flash-preview",
        1020 => "gemini-3.5-flash-medium",
        1021 => "gemini-3.1-flash-image",
        1050 => "gemini-3.1-flash-lite",
        1071 => "gemini-3.6-flash-high",
        1072 => "gemini-3.6-flash-medium",
        1073 => "gemini-3.6-flash-low",
        1132 | 1133 => "gemini-3.5-flash-high",
        1187 => "gemini-3.5-flash-extra-low",
        1196 | 1266 => "gemini-3.6-flash",
        1298 => "gemini-3.7-flash-high",
        1299 => "gemini-3.7-flash-medium",
        1300 => "gemini-3.7-flash-low",
        1301 => "gemini-3.7-flash-tiered",
        1318 => "gemini-3.8-flash-high",
        1319 => "gemini-3.8-flash-medium",
        1320 => "gemini-3.8-flash-low",
        1322 => "gemini-3.8-flash-tiered",
        1402 => "claude-opus-5-5",
        1417..=1419 => "gemini-4-argon",
        _ => return None,
    })
}

pub fn antigravity_rate_model(model: &str) -> String {
    let base = strip_effort_suffix(model);
    if is_gemini3_flash_agent(model) {
        "gemini-3.5-flash".to_string()
    } else if model == "gemini-3.7-flash-safety-le" {
        "gemini-3.7-flash".to_string()
    } else if base == "gemini-3-flash" {
        "gemini-3-flash-preview".to_string()
    } else {
        base.to_string()
    }
}

fn strip_effort_suffix(model: &str) -> &str {
    for suffix in [
        "-extra-low",
        "-low",
        "-medium",
        "-high",
        "-tiered",
        "-control",
        "-thinking",
        "-agent",
    ] {
        if let Some(stripped) = model.strip_suffix(suffix) {
            return stripped;
        }
    }
    model
}

fn is_gemini3_flash_agent(model: &str) -> bool {
    matches!(
        model,
        "gemini-3-flash-a"
            | "gemini-3-flash-b"
            | "gemini-3-flash-agent"
            | "gemini-3-flash-agent-a"
            | "gemini-3-flash-agent-b"
    )
}

fn normalize_model_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let collapsed = if let Some(open) = lower.rfind('(')
        && lower.ends_with(')')
    {
        let before = lower[..open].trim_end();
        let inside = &lower[open + 1..lower.len() - 1];
        format!("{before}-{inside}")
    } else {
        lower
    };
    let normalized: String = collapsed.split_whitespace().collect::<Vec<_>>().join("-");

    if let Some(rest) = normalized.strip_prefix("claude-") {
        let parts: Vec<&str> = rest.splitn(3, '-').collect();
        if parts.len() >= 2
            && parts[0].chars().all(|c| c.is_ascii_digit() || c == '.')
            && !parts[0].is_empty()
            && matches!(parts[1], "sonnet" | "opus" | "haiku")
        {
            let tail = if parts.len() == 3 {
                format!("-{}", parts[2])
            } else {
                String::new()
            };
            return format!("claude-{}-{}{}", parts[1], parts[0], tail).replace('.', "-");
        }
        return normalized.replace('.', "-");
    }
    normalized
}

fn is_concrete_model(model: &str) -> bool {
    if is_gemini3_flash_agent(model) {
        return false;
    }
    if let Some(rest) = model.strip_prefix("gemini-") {
        return rest.as_bytes().first().is_some_and(u8::is_ascii_digit);
    }
    if model.starts_with("gpt-") {
        return true;
    }
    for prefix in ["claude-sonnet-", "claude-opus-", "claude-haiku-"] {
        if let Some(rest) = model.strip_prefix(prefix) {
            return rest.as_bytes().first().is_some_and(u8::is_ascii_digit);
        }
    }
    false
}

fn remember_model(models: &mut HashMap<u64, Option<String>>, id: u64, model: Option<String>) {
    match models.get(&id) {
        None => {
            models.insert(id, model);
        }
        Some(prev) if *prev == model => {}
        Some(_) => {
            models.insert(id, None);
        }
    }
}

struct MetadataEntry {
    model: String,
    model_id: u64,
    timestamp_ms: Option<i64>,
    usages: Vec<DecodedUsage>,
}

fn pick_best_model_name(name_primary: &str, name_secondary: &str) -> String {
    let a = normalize_model_name(name_primary);
    let b = normalize_model_name(name_secondary);
    if is_concrete_model(&a) {
        return a;
    }
    if is_concrete_model(&b) {
        return b;
    }
    for cand in [a, b] {
        if !cand.is_empty() && !cand.starts_with("model_") && !cand.starts_with("model-") {
            return cand;
        }
    }
    String::new()
}

fn decode_metadata_zero_copy(bytes: &[u8], step: bool) -> Result<MetadataEntry, &'static str> {
    let mut data_slice = bytes;
    if !step {
        let mut root_iter = ProtoIter::new(bytes);
        let mut found_one = None;
        while let Some((field, val)) = root_iter.next_field()? {
            if field == 1
                && let WireValue::Bytes(b) = val
                && found_one.is_none()
            {
                found_one = Some(b);
            }
        }
        data_slice = found_one.ok_or("missing generation metadata")?;
    }

    let mut name_a = String::new();
    let mut name_b = String::new();
    let mut model_id = 0u64;
    let mut primary_usage: Option<DecodedUsage> = None;
    let mut retries: Vec<DecodedUsage> = Vec::new();
    let mut ts_field_8: Option<i64> = None;
    let mut ts_field_1: Option<i64> = None;
    let mut ts_gen: Option<i64> = None;

    let mut iter = ProtoIter::new(data_slice);
    while let Some((field, val)) = iter.next_field()? {
        if step {
            match (field, val) {
                (1, WireValue::Bytes(b)) if ts_field_1.is_none() => {
                    ts_field_1 = decode_timestamp_slice(b);
                }
                (8, WireValue::Bytes(b)) if ts_field_8.is_none() => {
                    ts_field_8 = decode_timestamp_slice(b);
                }
                (9, WireValue::Bytes(b)) if primary_usage.is_none() => {
                    primary_usage = Some(decode_usage_slice(b)?);
                }
                (24, WireValue::Bytes(b)) => {
                    let mut m_iter = ProtoIter::new(b);
                    while let Some((mf, mv)) = m_iter.next_field()? {
                        match (mf, mv) {
                            (1, WireValue::Varint(v)) if model_id == 0 => model_id = v,
                            (12, WireValue::Bytes(s)) if name_a.is_empty() => {
                                if let Ok(txt) = std::str::from_utf8(s) {
                                    name_a = txt.trim().to_string();
                                }
                            }
                            (8, WireValue::Bytes(s)) if name_b.is_empty() => {
                                if let Ok(txt) = std::str::from_utf8(s) {
                                    name_b = txt.trim().to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                (28, WireValue::Bytes(b)) => {
                    let mut r_iter = ProtoIter::new(b);
                    while let Some((rf, rv)) = r_iter.next_field()? {
                        if rf == 2
                            && let WireValue::Bytes(ub) = rv
                        {
                            retries.push(decode_usage_slice(ub)?);
                        }
                    }
                }
                _ => {}
            }
        } else {
            match (field, val) {
                (3, WireValue::Varint(v)) if model_id == 0 => model_id = v,
                (4, WireValue::Bytes(b)) if primary_usage.is_none() => {
                    primary_usage = Some(decode_usage_slice(b)?);
                }
                (9, WireValue::Bytes(b)) if ts_gen.is_none() => {
                    let mut t_iter = ProtoIter::new(b);
                    while let Some((tf, tv)) = t_iter.next_field()? {
                        if tf == 4
                            && let WireValue::Bytes(tb) = tv
                        {
                            ts_gen = decode_timestamp_slice(tb);
                            break;
                        }
                    }
                }
                (17, WireValue::Bytes(b)) => {
                    let mut r_iter = ProtoIter::new(b);
                    while let Some((rf, rv)) = r_iter.next_field()? {
                        if rf == 2
                            && let WireValue::Bytes(ub) = rv
                        {
                            retries.push(decode_usage_slice(ub)?);
                        }
                    }
                }
                (19, WireValue::Bytes(s)) if name_a.is_empty() => {
                    if let Ok(txt) = std::str::from_utf8(s) {
                        name_a = txt.trim().to_string();
                    }
                }
                (21, WireValue::Bytes(s)) if name_b.is_empty() => {
                    if let Ok(txt) = std::str::from_utf8(s) {
                        name_b = txt.trim().to_string();
                    }
                }
                _ => {}
            }
        }
    }

    if model_id == 0
        && let Some(ref u) = primary_usage
    {
        model_id = u.model_id;
    }

    let mut usages = Vec::with_capacity(1 + retries.len());
    if let Some(u) = primary_usage {
        usages.push(u);
    }
    usages.extend(retries);

    Ok(MetadataEntry {
        model: pick_best_model_name(&name_a, &name_b),
        model_id,
        timestamp_ms: if step {
            ts_field_8.or(ts_field_1)
        } else {
            ts_gen
        },
        usages,
    })
}

fn decode_trajectory_metadata_zero_copy(bytes: &[u8]) -> (Option<i64>, Option<String>) {
    let mut ts: Option<i64> = None;
    let mut project: Option<String> = None;
    let mut iter = ProtoIter::new(bytes);
    while let Ok(Some((field, val))) = iter.next_field() {
        match (field, val) {
            (TRAJECTORY_TIMESTAMP, WireValue::Bytes(b)) if ts.is_none() => {
                ts = decode_timestamp_slice(b);
            }
            (TRAJECTORY_WORKSPACES, WireValue::Bytes(b)) if project.is_none() => {
                let mut ws_iter = ProtoIter::new(b);
                while let Ok(Some((wf, wv))) = ws_iter.next_field() {
                    if wf == WORKSPACE_URI
                        && let WireValue::Bytes(ub) = wv
                        && let Ok(uri) = std::str::from_utf8(ub)
                        && let Some(norm) = normalize_project_path(uri)
                    {
                        project = Some(norm);
                        break;
                    }
                }
            }
            (TRAJECTORY_WORKSPACE_URIS, WireValue::Bytes(b)) if project.is_none() => {
                if let Ok(uri) = std::str::from_utf8(b)
                    && let Some(norm) = normalize_project_path(uri)
                {
                    project = Some(norm);
                }
            }
            _ => {}
        }
    }
    (ts, project)
}

#[derive(Debug, Clone)]
pub struct AntigravityCandidate {
    pub record: UsageRecord,
    pub model_id: u64,
    pub model_quality: u8,
    pub keys: Vec<String>,
    pub timestamp_quality: u8,
}

#[derive(Debug, Clone, Default)]
pub struct AntigravityDbCacheUnit {
    pub candidates: Vec<AntigravityCandidate>,
    pub models: HashMap<u64, Option<String>>,
    pub project: Option<std::sync::Arc<str>>,
}

#[derive(Debug, Default)]
pub struct AntigravityDiscovery {
    pub dbs: Vec<(PathBuf, u64, i64)>,
    pub any_dir_found: bool,
    pub had_error: bool,
}

pub fn read_antigravity_db_unit(path: &Path) -> Result<AntigravityDbCacheUnit, String> {
    let main_ts = fs::metadata(path)
        .ok()
        .map(|m| file_mtime_ms(&m))
        .and_then(validate_timestamp_ms);
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_ts = fs::metadata(PathBuf::from(wal_os))
        .ok()
        .filter(|m| m.len() > 0)
        .map(|m| file_mtime_ms(&m))
        .and_then(validate_timestamp_ms);
    let fallback_ts = match (main_ts, wal_ts) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    read_database(path, &session_id, fallback_ts)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, String> {
    let mut cols = HashSet::new();
    let query = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&query).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| e.to_string())?;
    for row in rows {
        cols.insert(row.map_err(|e| e.to_string())?);
    }
    Ok(cols)
}

fn read_database(
    path: &Path,
    session_id: &str,
    fallback_ts: Option<i64>,
) -> Result<AntigravityDbCacheUnit, String> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|e| e.to_string())?;

    let mut tables = HashSet::new();
    {
        let mut stmt = tx
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows {
            tables.insert(row.map_err(|e| e.to_string())?);
        }
    }

    if !tables.contains("gen_metadata") && !tables.contains("steps") {
        return Ok(AntigravityDbCacheUnit::default());
    }

    let mut generations: Vec<(i64, MetadataEntry)> = Vec::new();
    if tables.contains("gen_metadata") {
        let cols = table_columns(&tx, "gen_metadata")?;
        if cols.contains("idx") && cols.contains("data") {
            let mut stmt = tx
                .prepare("SELECT idx, data FROM gen_metadata WHERE data IS NOT NULL ORDER BY rowid")
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let (Ok(idx), Ok(data)) = (row.get::<_, i64>(0), row.get::<_, Vec<u8>>(1)) else {
                    continue;
                };
                if let Ok(entry) = decode_metadata_zero_copy(&data, false) {
                    generations.push((idx, entry));
                }
            }
        }
    }
    generations.sort_by_key(|(idx, _)| *idx);

    let mut trajectory_ts: Option<i64> = None;
    let mut trajectory_project: Option<String> = None;
    if tables.contains("trajectory_metadata_blob") {
        let cols = table_columns(&tx, "trajectory_metadata_blob")?;
        if cols.contains("data") {
            let mut stmt = tx
                .prepare(
                    "SELECT data FROM trajectory_metadata_blob WHERE data IS NOT NULL ORDER BY rowid ASC LIMIT 4",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let Ok(blob) = row.get::<_, Vec<u8>>(0) else {
                    continue;
                };
                let (ts, proj) = decode_trajectory_metadata_zero_copy(&blob);
                if trajectory_ts.is_none() {
                    trajectory_ts = ts;
                }
                if trajectory_project.is_none() {
                    trajectory_project = proj;
                }
            }
        }
    }

    let mut steps: Vec<(i64, MetadataEntry)> = Vec::new();
    if tables.contains("steps") {
        let cols = table_columns(&tx, "steps")?;
        if cols.contains("idx") && cols.contains("metadata") {
            let mut stmt = tx
                .prepare(
                    "SELECT idx, metadata FROM steps WHERE metadata IS NOT NULL ORDER BY rowid",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let (Ok(idx), Ok(metadata)) = (row.get::<_, i64>(0), row.get::<_, Vec<u8>>(1))
                else {
                    continue;
                };
                if let Ok(entry) = decode_metadata_zero_copy(&metadata, true) {
                    steps.push((idx, entry));
                }
            }
        }
    }
    steps.sort_by_key(|(idx, _)| *idx);

    let mut models = HashMap::new();
    for (_, entry) in generations.iter().chain(steps.iter()) {
        if entry.model_id > 0 && is_concrete_model(&entry.model) {
            remember_model(&mut models, entry.model_id, Some(entry.model.clone()));
        }
    }

    let gen_by_idx: HashMap<i64, &MetadataEntry> =
        generations.iter().map(|(idx, e)| (*idx, e)).collect();

    let mut candidates = Vec::new();
    for (is_step, source_name, list) in
        [(true, "step", &steps), (false, "generation", &generations)]
    {
        for (index, (idx, entry)) in list.iter().enumerate() {
            for (usage_idx, usage) in entry.usages.iter().enumerate() {
                let model_id = if usage.model_id > 0 {
                    usage.model_id
                } else {
                    entry.model_id
                };
                let matches = |m: &MetadataEntry| model_id == 0 || m.model_id == model_id;
                let model = if matches(entry) && !entry.model.is_empty() {
                    entry.model.clone()
                } else if is_step
                    && let Some(gen_entry) = gen_by_idx.get(idx)
                    && matches(gen_entry)
                {
                    gen_entry.model.clone()
                } else {
                    String::new()
                };

                let output_tokens = usage
                    .output
                    .max(usage.reasoning.saturating_add(usage.completion_plus));
                let totals = UsageTokenTotals {
                    uncached_input_tokens: usage.uncached_input,
                    cached_input_tokens: usage.cached_input,
                    cache_creation_tokens: usage.cache_creation,
                    output_tokens,
                    reasoning_tokens: output_tokens.min(usage.reasoning),
                };
                if totals.total_tokens() == 0 {
                    continue;
                }

                let mut keys = Vec::new();
                if let Some(ref k11) = usage.key_11 {
                    keys.push(format!("antigravity:11:{k11}"));
                }
                if let Some(ref k12) = usage.key_12 {
                    keys.push(format!("antigravity:12:{k12}"));
                }
                if let Some(ref k7) = usage.key_7 {
                    keys.push(format!("antigravity:7:{k7}"));
                }
                if keys.is_empty() {
                    keys.push(format!(
                        "antigravity:slot:{session_id}:{idx}:{usage_idx}:{}:{}:{}:{}:{}",
                        totals.uncached_input_tokens,
                        totals.cached_input_tokens,
                        totals.cache_creation_tokens,
                        totals.output_tokens,
                        totals.reasoning_tokens
                    ));
                }
                let dedupe_key = keys.first().cloned().unwrap_or_else(|| {
                    format!("antigravity:{session_id}:{source_name}:{index}:{usage_idx}")
                });

                let model_quality = if is_concrete_model(&model) {
                    4
                } else if !model.is_empty() {
                    1
                } else {
                    0
                };
                let timestamp_quality = if entry.timestamp_ms.is_some() {
                    2
                } else if trajectory_ts.is_some() {
                    1
                } else {
                    0
                };
                let Some(timestamp_ms) = entry
                    .timestamp_ms
                    .or(trajectory_ts)
                    .or(fallback_ts)
                    .and_then(validate_timestamp_ms)
                else {
                    continue;
                };
                let record = UsageRecord {
                    provider: UsageProviderKind::Antigravity,
                    timestamp_ms,
                    model: model.into(),
                    rate_model: None,
                    session_id: session_id.into(),
                    project: trajectory_project.as_deref().map(Into::into),
                    totals,
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: None,
                    speed: UsageSpeed::Standard,
                    dedupe_key: Some(dedupe_key.into()),
                };
                candidates.push(AntigravityCandidate {
                    record,
                    model_id,
                    model_quality,
                    keys,
                    timestamp_quality,
                });
            }
        }
    }

    Ok(AntigravityDbCacheUnit {
        candidates: merge_candidates(candidates),
        models,
        project: trajectory_project.map(Into::into),
    })
}

fn t3_antigravity_profile_roots(home: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Ok(val) = std::env::var("T3CODE_HOME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            bases.push(expand_home_path(trimmed, home));
        }
    }
    bases.push(home.join(".t3"));

    let mut roots = Vec::new();
    for base in bases {
        for state_name in ["userdata", "dev"] {
            let providers_dir = base.join(state_name).join("providers").join("antigravity");
            let Ok(entries) = fs::read_dir(&providers_dir) else {
                continue;
            };
            let mut profiles: Vec<PathBuf> = entries
                .flatten()
                .filter_map(|e| {
                    let path = e.path();
                    path.is_dir().then(|| path.join("antigravity-acp"))
                })
                .filter(|p| p.is_dir())
                .collect();
            profiles.sort();
            roots.extend(profiles);
        }
    }
    roots
}

pub fn resolve_antigravity_dirs(home: &Path) -> Vec<PathBuf> {
    let mut raw_roots: Vec<PathBuf> = match std::env::var("ANTIGRAVITY_DATA_DIR") {
        Ok(val) if !val.trim().is_empty() => val
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| expand_home_path(s, home))
            .collect(),
        _ => vec![
            home.join(".gemini").join("antigravity"),
            home.join(".gemini").join("antigravity-cli"),
            home.join(".gemini").join("antigravity-ide"),
            home.join(".gemini").join("antigravity-backup"),
            home.join(".config").join("antigravity"),
        ],
    };
    raw_roots.extend(t3_antigravity_profile_roots(home));

    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for root in raw_roots {
        let conv = root.join("conversations");
        let target = if conv.is_dir() { conv } else { root };
        let canonical = fs::canonicalize(&target).unwrap_or(target);
        if seen.insert(canonical.clone()) {
            dirs.push(canonical);
        }
    }
    dirs
}

pub fn discover_antigravity_dbs(dirs: &[PathBuf]) -> AntigravityDiscovery {
    let mut visited = HashSet::new();
    let mut dbs = Vec::new();
    let mut any_dir_found = false;
    let mut had_error = false;

    for root in dirs {
        match root.try_exists() {
            Ok(false) => continue,
            Err(_) => {
                any_dir_found = true;
                had_error = true;
                continue;
            }
            Ok(true) => {}
        }
        any_dir_found = true;
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        for item in WalkDir::new(&canon_root).follow_links(false) {
            let entry = match item {
                Ok(e) => e,
                Err(_) => {
                    had_error = true;
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".db"))
            {
                continue;
            }
            let path = entry.into_path();
            if !visited.insert(path.clone()) {
                continue;
            }
            match entry_meta(&path) {
                Ok(meta) => dbs.push((path, meta.0, meta.1)),
                Err(_) => had_error = true,
            }
        }
    }
    dbs.sort_by(|a, b| a.0.cmp(&b.0));
    AntigravityDiscovery {
        dbs,
        any_dir_found,
        had_error,
    }
}

fn entry_meta(path: &Path) -> std::io::Result<(u64, i64)> {
    let m = fs::metadata(path)?;
    Ok((m.len(), file_mtime_ms(&m)))
}

struct Group {
    candidate: AntigravityCandidate,
    parent: usize,
    size: usize,
    owner: usize,
}

fn uf_find(groups: &mut [Group], mut idx: usize) -> usize {
    let mut root = idx;
    while groups[root].parent != root {
        root = groups[root].parent;
    }
    while idx != root {
        let parent = groups[idx].parent;
        groups[idx].parent = root;
        idx = parent;
    }
    root
}

fn uf_merge(groups: &mut [Group], left: usize, right: usize) -> usize {
    let mut a = uf_find(groups, left);
    let mut b = uf_find(groups, right);
    if a == b {
        return a;
    }
    if groups[a].size < groups[b].size {
        std::mem::swap(&mut a, &mut b);
    }

    let source = groups[b].candidate.clone();
    let source_owner = groups[b].owner;
    let source_size = groups[b].size;
    let target = &mut groups[a];

    let first_is_target = target.owner < source_owner;
    let (best_model, best_model_quality, best_model_id) =
        if source.model_quality > target.candidate.model_quality {
            (
                source.record.model.clone(),
                source.model_quality,
                if source.model_id > 0 {
                    source.model_id
                } else {
                    target.candidate.model_id
                },
            )
        } else if source.model_quality < target.candidate.model_quality || first_is_target {
            (
                target.candidate.record.model.clone(),
                target.candidate.model_quality,
                if target.candidate.model_id > 0 {
                    target.candidate.model_id
                } else {
                    source.model_id
                },
            )
        } else {
            (
                source.record.model.clone(),
                source.model_quality,
                if source.model_id > 0 {
                    source.model_id
                } else {
                    target.candidate.model_id
                },
            )
        };

    let source_better_time = source.timestamp_quality > target.candidate.timestamp_quality
        || (source.timestamp_quality == target.candidate.timestamp_quality
            && source.record.timestamp_ms < target.candidate.record.timestamp_ms);
    let (best_ts, best_ts_quality) = if source_better_time {
        (source.record.timestamp_ms, source.timestamp_quality)
    } else {
        (
            target.candidate.record.timestamp_ms,
            target.candidate.timestamp_quality,
        )
    };

    let x = target.candidate.record.totals;
    let y = source.record.totals;
    let mut merged_rec = if first_is_target {
        target.candidate.record.clone()
    } else {
        source.record.clone()
    };
    merged_rec.model = best_model;
    merged_rec.timestamp_ms = best_ts;
    if merged_rec.project.is_none() {
        merged_rec.project = target
            .candidate
            .record
            .project
            .clone()
            .or_else(|| source.record.project.clone());
    }
    merged_rec.totals = UsageTokenTotals {
        uncached_input_tokens: x.uncached_input_tokens.max(y.uncached_input_tokens),
        cached_input_tokens: x.cached_input_tokens.max(y.cached_input_tokens),
        cache_creation_tokens: x.cache_creation_tokens.max(y.cache_creation_tokens),
        output_tokens: x.output_tokens.max(y.output_tokens),
        reasoning_tokens: x.reasoning_tokens.max(y.reasoning_tokens),
    };

    for key in source.keys {
        if !target.candidate.keys.contains(&key) {
            target.candidate.keys.push(key);
        }
    }
    target.candidate.record = merged_rec;
    target.candidate.model_id = best_model_id;
    target.candidate.model_quality = best_model_quality;
    target.candidate.timestamp_quality = best_ts_quality;
    target.owner = target.owner.min(source_owner);
    target.size += source_size;
    groups[b].parent = a;
    a
}

fn merge_candidates(candidates: Vec<AntigravityCandidate>) -> Vec<AntigravityCandidate> {
    if candidates.len() <= 1 {
        return candidates;
    }
    let mut groups: Vec<Group> = Vec::with_capacity(candidates.len());
    let mut identities: HashMap<String, usize> = HashMap::new();
    for candidate in candidates {
        let idx = groups.len();
        let keys = candidate.keys.clone();
        groups.push(Group {
            candidate,
            parent: idx,
            size: 1,
            owner: idx,
        });
        for key in keys {
            if let Some(&existing) = identities.get(&key) {
                uf_merge(&mut groups, idx, existing);
            }
            identities.insert(key, idx);
        }
    }
    groups
        .into_iter()
        .enumerate()
        .filter_map(|(idx, g)| (g.parent == idx).then_some(g.candidate))
        .collect()
}

pub fn resolve_antigravity_candidate_timestamps(
    units: &[(&AntigravityDbCacheUnit, bool)],
) -> Vec<Vec<(i64, bool)>> {
    let mut groups: Vec<Group> = Vec::new();
    let mut group_is_live: Vec<bool> = Vec::new();
    let mut identities: HashMap<&str, usize> = HashMap::new();
    let mut offsets: Vec<(usize, usize)> = Vec::with_capacity(units.len());

    for &(unit, is_live) in units {
        let start = groups.len();
        for candidate in &unit.candidates {
            let idx = groups.len();
            groups.push(Group {
                candidate: candidate.clone(),
                parent: idx,
                size: 1,
                owner: idx,
            });
            group_is_live.push(is_live);
            for key in &candidate.keys {
                if let Some(&existing) = identities.get(key.as_str()) {
                    uf_merge(&mut groups, idx, existing);
                }
                identities.insert(key.as_str(), idx);
            }
        }
        offsets.push((start, unit.candidates.len()));
    }

    let mut root_has_live = vec![false; groups.len()];
    for (i, &is_live) in group_is_live.iter().enumerate() {
        if is_live {
            let root = uf_find(&mut groups, i);
            root_has_live[root] = true;
        }
    }

    offsets
        .into_iter()
        .map(|(start, len)| {
            (start..start + len)
                .map(|i| {
                    let root = uf_find(&mut groups, i);
                    (
                        groups[root].candidate.record.timestamp_ms,
                        root_has_live[root],
                    )
                })
                .collect()
        })
        .collect()
}

pub fn finalize_antigravity_units(
    units: &[&AntigravityDbCacheUnit],
    since_ms: i64,
) -> Vec<UsageRecord> {
    let mut models: HashMap<u64, Option<String>> = HashMap::new();
    for unit in units {
        for (id, m) in &unit.models {
            remember_model(&mut models, *id, m.clone());
        }
    }

    let mut groups: Vec<Group> = Vec::new();
    let mut identities: HashMap<String, usize> = HashMap::new();

    for unit in units {
        for candidate in &unit.candidates {
            let mut candidate = candidate.clone();
            if candidate.record.project.is_none() {
                candidate.record.project = unit.project.clone();
            }
            let learned_entry = models.get(&candidate.model_id);
            let learned = learned_entry.and_then(|opt| opt.as_deref());
            let fallback = if matches!(learned_entry, Some(None)) {
                None
            } else {
                fallback_model_id(candidate.model_id)
            };
            let resolved_model: std::sync::Arc<str> = if candidate.model_quality == 4 {
                candidate.record.model.clone()
            } else if let Some(l) = learned {
                l.into()
            } else if let Some(f) = fallback {
                f.into()
            } else if !candidate.record.model.is_empty() {
                candidate.record.model.clone()
            } else if candidate.model_id > 0 {
                format!("antigravity-model-{}", candidate.model_id).into()
            } else {
                "antigravity-unknown".into()
            };
            candidate.model_quality = if candidate.model_quality == 4 {
                4
            } else if learned.is_some() {
                3
            } else if fallback.is_some() {
                2
            } else {
                candidate.model_quality
            };
            candidate.record.model = resolved_model;

            let idx = groups.len();
            let keys = candidate.keys.clone();
            groups.push(Group {
                candidate,
                parent: idx,
                size: 1,
                owner: idx,
            });
            for key in keys {
                if let Some(&existing) = identities.get(&key) {
                    uf_merge(&mut groups, idx, existing);
                }
                identities.insert(key, idx);
            }
        }
    }

    let mut records = Vec::new();
    for (idx, group) in groups.into_iter().enumerate() {
        if group.parent == idx && group.candidate.record.timestamp_ms >= since_ms {
            let mut rec = group.candidate.record;
            let rate_model = antigravity_rate_model(&rec.model);
            if rate_model != rec.model.as_ref() {
                rec.rate_model = Some(rate_model.into());
            }
            records.push(rec);
        }
    }
    records
}

#[cfg(test)]
pub struct AntigravityScanOutput {
    pub records: Vec<UsageRecord>,
    pub files_scanned: usize,
    pub any_dir_found: bool,
}

#[cfg(test)]
pub fn scan_antigravity_dirs(dirs: &[PathBuf], since_ms: i64) -> AntigravityScanOutput {
    let disc = discover_antigravity_dbs(dirs);
    let mut units = Vec::new();
    let mut files_scanned = 0usize;
    for (db_path, _, _) in &disc.dbs {
        if let Ok(unit) = read_antigravity_db_unit(db_path) {
            files_scanned += 1;
            units.push(unit);
        }
    }
    let refs: Vec<&AntigravityDbCacheUnit> = units.iter().collect();
    let records = finalize_antigravity_units(&refs, since_ms);
    AntigravityScanOutput {
        records,
        files_scanned,
        any_dir_found: disc.any_dir_found,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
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

    fn encode_field_varint(field: u32, v: u64, out: &mut Vec<u8>) {
        encode_varint(u64::from(field) << 3, out);
        encode_varint(v, out);
    }

    fn encode_field_bytes(field: u32, payload: &[u8], out: &mut Vec<u8>) {
        encode_varint((u64::from(field) << 3) | 2, out);
        encode_varint(payload.len() as u64, out);
        out.extend_from_slice(payload);
    }

    #[test]
    fn decodes_antigravity_sqlite_zero_copy_dedupes_and_extracts_workspace() {
        let dir = std::env::temp_dir().join(format!("ai_usage_ag_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("conv-123.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)", [])
            .unwrap();
        conn.execute("CREATE TABLE steps (idx INTEGER, metadata BLOB)", [])
            .unwrap();
        conn.execute("CREATE TABLE trajectory_metadata_blob (data BLOB)", [])
            .unwrap();

        let mut usage = Vec::new();
        encode_field_varint(1, 1417, &mut usage);
        encode_field_varint(2, 1200, &mut usage);
        encode_field_varint(3, 400, &mut usage);
        encode_field_varint(4, 50, &mut usage);
        encode_field_varint(5, 5000, &mut usage);
        encode_field_bytes(11, b"req-xyz", &mut usage);

        let mut ts = Vec::new();
        encode_field_varint(1, 1_795_000_000, &mut ts);
        let mut ts_wrap = Vec::new();
        encode_field_bytes(4, &ts, &mut ts_wrap);

        // Include a large dummy unparsed field (field 99) to test zero-copy skipping
        let huge_dummy = vec![b'x'; 8192];
        let mut gen_inner = Vec::new();
        encode_field_bytes(4, &usage, &mut gen_inner);
        encode_field_bytes(9, &ts_wrap, &mut gen_inner);
        encode_field_bytes(19, b"gemini-4-neon", &mut gen_inner);
        encode_field_bytes(99, &huge_dummy, &mut gen_inner);
        let mut gen_root = Vec::new();
        encode_field_bytes(1, &gen_inner, &mut gen_root);

        let mut step_root = Vec::new();
        encode_field_bytes(9, &usage, &mut step_root);
        encode_field_bytes(8, &ts, &mut step_root);

        // Trajectory metadata with workspace URI field 1 -> nested field 1
        let mut ws = Vec::new();
        encode_field_bytes(1, b"file:///Users/alice/dev/ag-proj/", &mut ws);
        let mut traj = Vec::new();
        encode_field_bytes(1, &ws, &mut traj);
        encode_field_bytes(2, &ts, &mut traj);

        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            [&gen_root],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, metadata) VALUES (0, ?1)",
            [&step_root],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
            [&traj],
        )
        .unwrap();
        drop(conn);

        let out = scan_antigravity_dirs(std::slice::from_ref(&dir), 0);
        assert!(out.any_dir_found);
        assert_eq!(out.files_scanned, 1);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].model.as_ref(), "gemini-4-neon");
        assert_eq!(
            out.records[0].project.as_deref(),
            Some("/Users/alice/dev/ag-proj")
        );
        assert_eq!(out.records[0].totals.uncached_input_tokens, 1200);
        assert_eq!(out.records[0].totals.cached_input_tokens, 5000);
        assert_eq!(out.records[0].totals.cache_creation_tokens, 50);
        assert_eq!(out.records[0].totals.output_tokens, 400);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_t3_managed_antigravity_profile_conversation_dirs() {
        let fake_home =
            std::env::temp_dir().join(format!("ai_usage_ag_t3_home_{}", std::process::id()));
        let _ = fs::remove_dir_all(&fake_home);
        let conv_dir = fake_home
            .join(".t3")
            .join("userdata")
            .join("providers")
            .join("antigravity")
            .join("profile-abc")
            .join("antigravity-acp")
            .join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let resolved = resolve_antigravity_dirs(&fake_home);
        let canonical_conv = fs::canonicalize(&conv_dir).unwrap();
        assert!(
            resolved.contains(&canonical_conv),
            "expected {canonical_conv:?} in {resolved:?}"
        );

        let _ = fs::remove_dir_all(&fake_home);
    }

    #[test]
    fn antigravity_handles_overflowing_timestamp_and_propagates_sqlite_errors() {
        let mut huge_ts = Vec::new();
        encode_field_varint(1, u64::MAX, &mut huge_ts);
        assert_eq!(decode_timestamp_slice(&huge_ts), None);

        let mut mul_ovf = Vec::new();
        encode_field_varint(1, (i64::MAX as u64 / 1000) + 1, &mut mul_ovf);
        assert_eq!(decode_timestamp_slice(&mul_ovf), None);

        let mut bad_nanos = Vec::new();
        encode_field_varint(1, 1_795_000_000, &mut bad_nanos);
        encode_field_varint(2, 1_000_000_000, &mut bad_nanos);
        assert_eq!(decode_timestamp_slice(&bad_nanos), None);

        let mut wire_err = Vec::new();
        encode_field_varint(1, 1_795_000_000, &mut wire_err);
        wire_err.push((3u8 << 3) | 7);
        assert_eq!(decode_timestamp_slice(&wire_err), None);

        let mut truncated_tag = Vec::new();
        encode_varint((1u64 << 35) | (1 << 3), &mut truncated_tag);
        encode_varint(1_795_000_000, &mut truncated_tag);
        assert_eq!(decode_timestamp_slice(&truncated_tag), None);

        let dir = std::env::temp_dir().join(format!("ai_usage_ag_err_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("locked.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)", [])
                .unwrap();
            conn.execute("INSERT INTO gen_metadata VALUES (0, X'00')", [])
                .unwrap();
        }
        let locker = Connection::open(&db_path).unwrap();
        locker
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE;
                 BEGIN EXCLUSIVE;
                 INSERT INTO gen_metadata VALUES (1, X'00');",
            )
            .unwrap();
        assert!(read_antigravity_db_unit(&db_path).is_err());
        locker
            .execute_batch("ROLLBACK; PRAGMA locking_mode = NORMAL;")
            .unwrap();
        drop(locker);

        let no_ts_db = dir.join("no_ts.db");
        {
            let conn = Connection::open(&no_ts_db).unwrap();
            conn.execute("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)", [])
                .unwrap();
            let mut usage = Vec::new();
            encode_field_varint(1, 1417, &mut usage);
            encode_field_varint(2, 500, &mut usage);
            encode_field_varint(3, 100, &mut usage);
            let mut gen_inner = Vec::new();
            encode_field_bytes(4, &usage, &mut gen_inner);
            encode_field_bytes(19, b"gemini-4-neon", &mut gen_inner);
            let mut gen_root = Vec::new();
            encode_field_bytes(1, &gen_inner, &mut gen_root);
            conn.execute("INSERT INTO gen_metadata VALUES (0, ?1)", [&gen_root])
                .unwrap();
        }
        let unit_none = read_database(&no_ts_db, "no-ts", None).expect("read db without valid ts");
        assert!(unit_none.candidates.is_empty());
        let unit_some = read_database(&no_ts_db, "no-ts", Some(1_795_000_000_000))
            .expect("read db with fallback ts");
        assert_eq!(unit_some.candidates.len(), 1);

        let merge_db = dir.join("merge_prune.db");
        {
            let conn = Connection::open(&merge_db).unwrap();
            conn.execute("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)", [])
                .unwrap();
            conn.execute("CREATE TABLE steps (idx INTEGER, metadata BLOB)", [])
                .unwrap();
            let mut usage = Vec::new();
            encode_field_varint(1, 1417, &mut usage);
            encode_field_varint(2, 600, &mut usage);
            encode_field_varint(3, 200, &mut usage);
            encode_field_bytes(11, b"req-old-1", &mut usage);
            let old_sec = 1_790_000_000u64;
            let mut old_ts = Vec::new();
            encode_field_varint(1, old_sec, &mut old_ts);
            let mut ts_wrap = Vec::new();
            encode_field_bytes(4, &old_ts, &mut ts_wrap);
            let mut gen_inner = Vec::new();
            encode_field_bytes(4, &usage, &mut gen_inner);
            encode_field_bytes(9, &ts_wrap, &mut gen_inner);
            encode_field_bytes(19, b"gemini-4-neon", &mut gen_inner);
            let mut gen_root = Vec::new();
            encode_field_bytes(1, &gen_inner, &mut gen_root);

            let mut step_root = Vec::new();
            encode_field_bytes(9, &usage, &mut step_root);

            conn.execute(
                "INSERT INTO gen_metadata VALUES ('bad-idx', 'not-a-blob')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO gen_metadata VALUES (0, ?1)", [&gen_root])
                .unwrap();
            conn.execute("INSERT INTO steps VALUES ('bad-idx', 'not-a-blob')", [])
                .unwrap();
            conn.execute("INSERT INTO steps VALUES (0, ?1)", [&step_root])
                .unwrap();
        }
        let today_ms = 1_795_000_000_000i64;
        let merged_unit =
            read_database(&merge_db, "merge-prune", Some(today_ms)).expect("read merged db");
        assert_eq!(merged_unit.candidates.len(), 1);
        assert_eq!(
            merged_unit.candidates[0].record.timestamp_ms,
            1_790_000_000_000
        );
        assert!(
            merged_unit.candidates[0]
                .keys
                .contains(&"antigravity:11:req-old-1".to_string())
        );

        let nokey_db = dir.join("nokey_dedupe.db");
        {
            let conn = Connection::open(&nokey_db).unwrap();
            conn.execute("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)", [])
                .unwrap();
            conn.execute("CREATE TABLE steps (idx INTEGER, metadata BLOB)", [])
                .unwrap();
            let mut gen_usage = Vec::new();
            encode_field_varint(1, 1417, &mut gen_usage);
            encode_field_varint(2, 700, &mut gen_usage);
            encode_field_varint(3, 150, &mut gen_usage);
            let mut gen_inner = Vec::new();
            encode_field_bytes(4, &gen_usage, &mut gen_inner);
            encode_field_bytes(19, b"gemini-4-neon", &mut gen_inner);
            let mut gen_root = Vec::new();
            encode_field_bytes(1, &gen_inner, &mut gen_root);
            let mut step_usage = Vec::new();
            encode_field_varint(2, 700, &mut step_usage);
            encode_field_varint(3, 150, &mut step_usage);
            let mut step_root = Vec::new();
            encode_field_bytes(9, &step_usage, &mut step_root);
            conn.execute("INSERT INTO gen_metadata VALUES (3, ?1)", [&gen_root])
                .unwrap();
            conn.execute("INSERT INTO steps VALUES (3, ?1)", [&step_root])
                .unwrap();
        }
        let nokey_unit =
            read_database(&nokey_db, "nokey-sess", Some(today_ms)).expect("read nokey db");
        assert_eq!(nokey_unit.candidates.len(), 1);
        assert_eq!(nokey_unit.candidates[0].record.totals.total_tokens(), 850);
        assert_eq!(
            nokey_unit.candidates[0].record.model.as_ref(),
            "gemini-4-neon"
        );

        let wal_db = dir.join("wal_mtime.db");
        {
            let conn = Connection::open(&wal_db).unwrap();
            conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
            conn.execute("CREATE TABLE steps (idx INTEGER, metadata BLOB)", [])
                .unwrap();
            let mut step_usage = Vec::new();
            encode_field_varint(2, 500, &mut step_usage);
            encode_field_varint(3, 100, &mut step_usage);
            let mut step_root = Vec::new();
            encode_field_bytes(9, &step_usage, &mut step_root);
            conn.execute("INSERT INTO steps VALUES (0, ?1)", [&step_root])
                .unwrap();
            let old_t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_790_000_000_000);
            let new_t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_794_000_000_000);
            fs::OpenOptions::new()
                .write(true)
                .open(&wal_db)
                .unwrap()
                .set_modified(old_t)
                .unwrap();
            let wal_sidecar = PathBuf::from(format!("{}-wal", wal_db.display()));
            if wal_sidecar.exists() && fs::metadata(&wal_sidecar).unwrap().len() > 0 {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&wal_sidecar)
                    .unwrap()
                    .set_modified(new_t)
                    .unwrap();
                let wal_unit = read_antigravity_db_unit(&wal_db).expect("read wal db");
                assert_eq!(wal_unit.candidates.len(), 1);
                assert_eq!(
                    wal_unit.candidates[0].record.timestamp_ms,
                    1_794_000_000_000
                );
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
