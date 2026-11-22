use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::usage::format::{
    normalize_project_path, parse_timestamp_f64_ms, token_count_f64, validate_timestamp_ms,
};
use crate::usage::transcript::{expand_home_path, file_mtime_ms};
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeToken {
    Uint(u64),
    Float(f64),
    Other(serde::de::IgnoredAny),
}

impl MaybeToken {
    #[inline]
    fn as_u64(&self) -> u64 {
        match *self {
            Self::Uint(u) => u,
            Self::Float(f) => token_count_f64(Some(f)),
            Self::Other(_) => 0,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeF64 {
    Num(f64),
    Other(serde::de::IgnoredAny),
}

impl MaybeF64 {
    #[inline]
    fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Num(f) => Some(f),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeStr<'a> {
    #[serde(borrow)]
    Str(Cow<'a, str>),
    Other(serde::de::IgnoredAny),
}

impl<'a> MaybeStr<'a> {
    #[inline]
    fn as_deref(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_ref()),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MaybeObj<T> {
    Obj(T),
    Other(serde::de::IgnoredAny),
}

impl<T> MaybeObj<T> {
    #[inline]
    fn as_ref(&self) -> Option<&T> {
        match self {
            Self::Obj(v) => Some(v),
            Self::Other(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct OpenCodeRawCache {
    #[serde(default)]
    read: Option<MaybeToken>,
    #[serde(default)]
    write: Option<MaybeToken>,
}

#[derive(Deserialize)]
struct OpenCodeRawTokens {
    #[serde(default)]
    input: Option<MaybeToken>,
    #[serde(default)]
    output: Option<MaybeToken>,
    #[serde(default)]
    reasoning: Option<MaybeToken>,
    #[serde(default)]
    cache: Option<MaybeObj<OpenCodeRawCache>>,
}

#[derive(Deserialize)]
struct OpenCodeRawModel<'a> {
    #[serde(default, borrow)]
    id: Option<MaybeStr<'a>>,
    #[serde(rename = "modelID", default, borrow)]
    model_id: Option<MaybeStr<'a>>,
    #[serde(rename = "providerID", default, borrow)]
    provider_id: Option<MaybeStr<'a>>,
}

#[derive(Deserialize)]
struct OpenCodeRawPath<'a> {
    #[serde(default, borrow)]
    cwd: Option<MaybeStr<'a>>,
    #[serde(default, borrow)]
    root: Option<MaybeStr<'a>>,
}

#[derive(Deserialize)]
struct OpenCodeRawLocation<'a> {
    #[serde(default, borrow)]
    directory: Option<MaybeStr<'a>>,
}

#[derive(Deserialize)]
struct OpenCodeRawTime {
    #[serde(default)]
    created: Option<MaybeF64>,
}

#[derive(Deserialize)]
struct OpenCodeRawMsg<'a> {
    #[serde(default, borrow)]
    id: Option<MaybeStr<'a>>,
    #[serde(rename = "sessionID", default, borrow)]
    session_id: Option<MaybeStr<'a>>,
    #[serde(default, borrow)]
    role: Option<MaybeStr<'a>>,
    #[serde(default)]
    tokens: Option<MaybeObj<OpenCodeRawTokens>>,
    #[serde(default, borrow)]
    model: Option<MaybeObj<OpenCodeRawModel<'a>>>,
    #[serde(rename = "modelID", default, borrow)]
    model_id: Option<MaybeStr<'a>>,
    #[serde(rename = "providerID", default, borrow)]
    provider_id: Option<MaybeStr<'a>>,
    #[serde(default)]
    time: Option<MaybeObj<OpenCodeRawTime>>,
    #[serde(default, borrow)]
    path: Option<MaybeObj<OpenCodeRawPath<'a>>>,
    #[serde(default, borrow)]
    location: Option<MaybeObj<OpenCodeRawLocation<'a>>>,
    #[serde(default)]
    cost: Option<MaybeF64>,
}

pub fn resolve_opencode_dirs(home: &Path) -> Vec<PathBuf> {
    let raw_roots: Vec<PathBuf> = match std::env::var("OPENCODE_DATA_DIR") {
        Ok(val) if !val.trim().is_empty() => val
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| expand_home_path(s, home))
            .collect(),
        _ => {
            let xdg = std::env::var("XDG_DATA_HOME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && Path::new(s).is_absolute())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local").join("share"));
            vec![xdg.join("opencode")]
        }
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in raw_roots {
        let canonical = fs::canonicalize(&root).unwrap_or(root);
        if seen.insert(canonical.clone()) {
            out.push(canonical);
        }
    }
    out
}

fn normalize_opencode_ts_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    validate_timestamp_ms(raw).or_else(|| raw.checked_mul(1_000).and_then(validate_timestamp_ms))
}

pub fn parse_opencode_message(
    source: &str,
    fallback_id: Option<&str>,
    fallback_session_id: Option<&str>,
    fallback_timestamp_ms: Option<i64>,
    fallback_project: Option<&str>,
) -> Option<UsageRecord> {
    let msg: OpenCodeRawMsg<'_> = serde_json::from_str(source).ok()?;
    if let Some(role) = msg.role.as_ref().and_then(MaybeStr::as_deref)
        && role != "assistant"
    {
        return None;
    }
    let usage = msg.tokens.as_ref().and_then(MaybeObj::as_ref)?;
    let cache = usage.cache.as_ref().and_then(MaybeObj::as_ref);
    let model_ref = msg.model.as_ref().and_then(MaybeObj::as_ref);
    let model = model_ref
        .and_then(|m| {
            m.id.as_ref()
                .and_then(MaybeStr::as_deref)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    m.model_id
                        .as_ref()
                        .and_then(MaybeStr::as_deref)
                        .filter(|s| !s.is_empty())
                })
        })
        .or_else(|| {
            msg.model_id
                .as_ref()
                .and_then(MaybeStr::as_deref)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    if model.is_empty() {
        return None;
    }
    let provider_id = model_ref
        .and_then(|m| {
            m.provider_id
                .as_ref()
                .and_then(MaybeStr::as_deref)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            msg.provider_id
                .as_ref()
                .and_then(MaybeStr::as_deref)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let timestamp_ms = msg
        .time
        .as_ref()
        .and_then(MaybeObj::as_ref)
        .and_then(|t| t.created.as_ref().and_then(MaybeF64::as_f64))
        .and_then(parse_timestamp_f64_ms)
        .or_else(|| fallback_timestamp_ms.and_then(normalize_opencode_ts_ms))?;

    let reasoning_tokens = usage.reasoning.as_ref().map_or(0, MaybeToken::as_u64);
    let totals = UsageTokenTotals {
        uncached_input_tokens: usage.input.as_ref().map_or(0, MaybeToken::as_u64),
        cached_input_tokens: cache
            .and_then(|c| c.read.as_ref())
            .map_or(0, MaybeToken::as_u64),
        cache_creation_tokens: cache
            .and_then(|c| c.write.as_ref())
            .map_or(0, MaybeToken::as_u64),
        output_tokens: usage
            .output
            .as_ref()
            .map_or(0, MaybeToken::as_u64)
            .saturating_add(reasoning_tokens),
        reasoning_tokens,
    };
    if totals.total_tokens() == 0 {
        return None;
    }

    let id = fallback_id.filter(|s| !s.is_empty()).or_else(|| {
        msg.id
            .as_ref()
            .and_then(MaybeStr::as_deref)
            .filter(|s| !s.is_empty())
    });
    let session_id = fallback_session_id
        .filter(|s| !s.is_empty())
        .or_else(|| msg.session_id.as_ref().and_then(MaybeStr::as_deref))
        .unwrap_or("")
        .to_string();

    let project = fallback_project
        .and_then(normalize_project_path)
        .or_else(|| {
            msg.path
                .as_ref()
                .and_then(MaybeObj::as_ref)
                .and_then(|p| {
                    p.cwd
                        .as_ref()
                        .and_then(MaybeStr::as_deref)
                        .or_else(|| p.root.as_ref().and_then(MaybeStr::as_deref))
                })
                .and_then(normalize_project_path)
        })
        .or_else(|| {
            msg.location
                .as_ref()
                .and_then(MaybeObj::as_ref)
                .and_then(|l| l.directory.as_ref().and_then(MaybeStr::as_deref))
                .and_then(normalize_project_path)
        });

    let free = matches!(provider_id, "opencode" | "opencode-go") && model.ends_with("-free");
    let reported_cost_usd = msg
        .cost
        .as_ref()
        .and_then(MaybeF64::as_f64)
        .filter(|&c| c.is_finite() && (c > 0.0 || (free && c == 0.0)));

    let rate_model = if provider_id == "opencode-go" && !model.contains('/') {
        Some(format!("opencode_go/{model}"))
    } else {
        None
    };

    Some(UsageRecord {
        provider: UsageProviderKind::OpenCode,
        timestamp_ms,
        model: model.into(),
        rate_model: rate_model.map(Into::into),
        session_id: session_id.into(),
        project: project.map(Into::into),
        totals,
        cache_creation_1h_tokens: 0,
        reported_cost_usd,
        speed: UsageSpeed::Standard,
        dedupe_key: id.map(|i| format!("opencode:{i}").into()),
    })
}

fn is_opencode_db_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".db") else {
        return false;
    };
    if stem == "opencode" {
        return true;
    }
    stem.strip_prefix("opencode-").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

#[derive(Default)]
pub struct OpenCodeTargets {
    pub dbs: Vec<(PathBuf, u64, i64)>,
    pub json_files: Vec<(PathBuf, u64, i64, Option<String>)>,
    pub any_dir_found: bool,
    pub had_error: bool,
}

pub fn discover_opencode_targets(dirs: &[PathBuf]) -> OpenCodeTargets {
    let mut dbs = Vec::new();
    let mut json_files = Vec::new();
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

        match fs::read_dir(&canon_root) {
            Ok(entries) => {
                let mut db_names: Vec<PathBuf> = Vec::new();
                for entry in entries {
                    let Ok(e) = entry else {
                        had_error = true;
                        continue;
                    };
                    let Ok(ft) = e.file_type() else {
                        had_error = true;
                        continue;
                    };
                    if !ft.is_file() {
                        continue;
                    }
                    let Some(name) = e.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if is_opencode_db_name(&name) {
                        db_names.push(e.path());
                    }
                }
                db_names.sort();
                for db_path in db_names {
                    match fs::metadata(&db_path) {
                        Ok(meta) => dbs.push((db_path, meta.len(), file_mtime_ms(&meta))),
                        Err(_) => had_error = true,
                    }
                }
            }
            Err(_) => had_error = true,
        }

        let legacy_dir = canon_root.join("storage").join("message");
        match legacy_dir.try_exists() {
            Ok(true) => {
                let canon_legacy = fs::canonicalize(&legacy_dir).unwrap_or(legacy_dir);
                for item in WalkDir::new(&canon_legacy).follow_links(false) {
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
                    let Some(name) = entry.file_name().to_str() else {
                        continue;
                    };
                    if !name.ends_with(".json") {
                        continue;
                    }
                    match entry.metadata() {
                        Ok(meta) => json_files.push((
                            entry.into_path(),
                            meta.len(),
                            file_mtime_ms(&meta),
                            crate::usage::transcript::file_identity_fingerprint(&meta),
                        )),
                        Err(_) => had_error = true,
                    }
                }
            }
            Ok(false) => {}
            Err(_) => had_error = true,
        }
    }

    OpenCodeTargets {
        dbs,
        json_files,
        any_dir_found,
        had_error,
    }
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut cols = HashSet::new();
    let query = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&query)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for col in rows {
        cols.insert(col?);
    }
    Ok(cols)
}

fn sqlite_value_to_ts_ms(val: rusqlite::types::ValueRef<'_>) -> Option<i64> {
    match val {
        rusqlite::types::ValueRef::Integer(n) => normalize_opencode_ts_ms(n),
        rusqlite::types::ValueRef::Real(f) => crate::usage::format::parse_timestamp_f64_ms(f),
        rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(crate::usage::format::parse_timestamp_str_ms),
        rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Blob(_) => None,
    }
}

pub fn read_opencode_db_records(path: &Path, since_ms: i64) -> rusqlite::Result<Vec<UsageRecord>> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;

    let mut tables = HashSet::new();
    {
        let mut stmt = tx.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for name in rows {
            tables.insert(name?);
        }
    }

    let mut session_dirs: HashMap<String, String> = HashMap::new();
    for tbl in ["session_v2", "session"] {
        if !tables.contains(tbl) {
            continue;
        }
        let cols = table_columns(&tx, tbl)?;
        if cols.contains("id") && cols.contains("directory") {
            let q = format!("SELECT id, directory FROM {tbl}");
            let mut stmt = tx.prepare(&q)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let Ok(sid) = row.get::<_, String>(0) else {
                    continue;
                };
                let Ok(dir) = row.get::<_, Option<String>>(1) else {
                    continue;
                };
                if let Some(d) = dir.and_then(|s| normalize_project_path(&s)) {
                    session_dirs.entry(sid).or_insert(d);
                }
            }
        }
    }

    let mut forks: HashMap<String, (String, Option<i64>, i64)> = HashMap::new();
    if tables.contains("session_v2") && tables.contains("session_message") {
        let sm_cols = table_columns(&tx, "session_message")?;
        let sv2_cols = table_columns(&tx, "session_v2")?;
        if sm_cols.contains("seq")
            && sm_cols.contains("id")
            && sm_cols.contains("session_id")
            && sv2_cols.contains("id")
            && sv2_cols.contains("fork_session_id")
            && sv2_cols.contains("time_created")
            && sv2_cols.contains("fork_boundary")
        {
            let q = "SELECT fork.id, fork.fork_session_id, fork.time_created,
                     CASE
                       WHEN boundary.seq IS NOT NULL THEN
                         (SELECT MAX(copied.seq) FROM session_message AS copied
                          WHERE copied.session_id = fork.fork_session_id
                            AND CASE json_extract(fork.fork_boundary, '$.type')
                              WHEN 'through' THEN copied.seq <= boundary.seq
                              WHEN 'before' THEN copied.seq < boundary.seq
                            END)
                       ELSE NULL
                     END AS last_copied_seq,
                     boundary.seq IS NOT NULL AS has_boundary
                     FROM session_v2 AS fork
                     LEFT JOIN session_message AS boundary
                       ON boundary.session_id = fork.fork_session_id
                      AND boundary.id = json_extract(fork.fork_boundary, '$.messageID')
                     WHERE fork.fork_session_id IS NOT NULL
                       AND json_valid(fork.fork_boundary)
                       AND json_extract(fork.fork_boundary, '$.type') IN ('through', 'before')";
            let mut stmt = tx.prepare(q)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let Ok(id) = row.get::<_, String>(0) else {
                    continue;
                };
                let Ok(parent) = row.get::<_, String>(1) else {
                    continue;
                };
                let created_ms = row.get_ref(2).ok().and_then(sqlite_value_to_ts_ms);
                let last_seq = row.get::<_, Option<i64>>(3).ok().flatten();
                let has_boundary = row.get::<_, i64>(4).unwrap_or(0) != 0;
                if let Some(created_ms) = created_ms {
                    if has_boundary {
                        if let Some(seq) = last_seq {
                            forks.insert(id, (parent, Some(seq), created_ms));
                        }
                    } else {
                        forks.insert(id, (parent, None, created_ms));
                    }
                }
            }
        }
    }

    let mut fork_related: HashSet<String> = HashSet::new();
    for (child, (parent, _, _)) in &forks {
        fork_related.insert(child.clone());
        fork_related.insert(parent.clone());
    }
    let mut fork_related_sorted: Vec<String> = fork_related.iter().cloned().collect();
    fork_related_sorted.sort();

    let resolve_original = |session_id: &str, seq: i64, created: i64| -> (String, usize, bool) {
        let mut visited = HashSet::new();
        let mut session = session_id.to_string();
        let mut hops = 0usize;
        let mut used_fallback = false;
        while let Some((parent, last_copied, fork_created)) = forks.get(&session) {
            let within_seq = last_copied.is_none_or(|limit| seq <= limit);
            if within_seq && created <= *fork_created && visited.insert(session.clone()) {
                if last_copied.is_none() {
                    used_fallback = true;
                }
                session = parent.clone();
                hops += 1;
            } else {
                break;
            }
        }
        (format!("{session}:{seq}"), hops, used_fallback)
    };

    type FallbackMsgKey = (String, i64, std::sync::Arc<str>, UsageTokenTotals);
    let mut originals: HashMap<String, (usize, usize)> = HashMap::new();
    let mut fallback_originals: HashMap<FallbackMsgKey, (usize, usize)> = HashMap::new();
    let mut out: Vec<UsageRecord> = Vec::new();

    for table in ["message", "session_message"] {
        if !tables.contains(table) {
            continue;
        }
        let cols = table_columns(&tx, table)?;
        if !cols.contains("data") {
            continue;
        }
        let id_expr = if cols.contains("id") { "id" } else { "NULL" };
        let has_sid = cols.contains("session_id");
        let sid_expr = if has_sid { "session_id" } else { "NULL" };
        let has_ts = cols.contains("time_created");
        let ts_expr = if has_ts { "time_created" } else { "NULL" };
        let seq_expr = if table == "session_message" && !forks.is_empty() && cols.contains("seq") {
            "seq"
        } else {
            "NULL"
        };

        let mut preds: Vec<String> = Vec::new();
        if table == "session_message" && cols.contains("type") {
            preds.push("type IN ('assistant', 'compaction')".to_string());
        }
        preds.push(
            "typeof(data) = 'text' AND (instr(data, '\"tokens\"') > 0 OR instr(data, '\\u') > 0)"
                .to_string(),
        );
        let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();
        let can_sql_cutoff = since_ms > 0
            && has_ts
            && (table == "message"
                || fork_related_sorted.is_empty()
                || (has_sid && fork_related_sorted.len() <= 64));
        if can_sql_cutoff {
            let since_sec = since_ms.div_euclid(1_000);
            sql_params.push(rusqlite::types::Value::Integer(since_ms));
            sql_params.push(rusqlite::types::Value::Integer(since_sec));
            let mut time_arms = vec![
                "(typeof(time_created) IN ('integer', 'real') AND (time_created >= ?1 OR (time_created >= ?2 AND time_created < 100000000000)))".to_string(),
                "typeof(time_created) NOT IN ('integer', 'real')".to_string(),
                "(json_valid(data) AND (typeof(json_extract(data, '$.time.created')) = 'text' OR json_extract(data, '$.time.created') >= ?1 OR (json_extract(data, '$.time.created') >= ?2 AND json_extract(data, '$.time.created') < 100000000000)))".to_string(),
            ];
            if table == "session_message" && !fork_related_sorted.is_empty() {
                time_arms.push("session_id IS NULL".to_string());
                let placeholders: Vec<String> = fork_related_sorted
                    .iter()
                    .enumerate()
                    .map(|(i, sid)| {
                        sql_params.push(rusqlite::types::Value::Text(sid.clone()));
                        format!("?{}", i + 3)
                    })
                    .collect();
                time_arms.push(format!("session_id IN ({})", placeholders.join(", ")));
            }
            preds.push(format!("({})", time_arms.join(" OR ")));
        }
        let query = format!(
            "SELECT {id_expr}, {sid_expr}, {ts_expr}, {seq_expr}, data
             FROM {table}
             WHERE {}
             ORDER BY rowid",
            preds.join(" AND ")
        );

        const MAX_ABSORBED_FORK_IDS: usize = 64;
        let absorb_opencode_key = |target: &mut UsageRecord, absorbed: Option<&str>| {
            let Some(src) = absorbed else {
                return;
            };
            let Some(dst_arc) = target.dedupe_key.as_ref() else {
                return;
            };
            let mut dst = dst_arc.to_string();
            let mut count = dst.split('\x1f').count().saturating_sub(1);
            for (idx, part) in src.split('\x1f').enumerate() {
                if count >= MAX_ABSORBED_FORK_IDS {
                    break;
                }
                let id = if idx == 0 {
                    part.strip_prefix("opencode:").unwrap_or(part)
                } else {
                    part
                };
                if id.is_empty() {
                    continue;
                }
                let already = dst.split('\x1f').enumerate().any(|(i, p)| {
                    let p_id = if i == 0 {
                        p.strip_prefix("opencode:").unwrap_or(p)
                    } else {
                        p
                    };
                    p_id == id
                });
                if !already {
                    dst.push('\x1f');
                    dst.push_str(id);
                    count += 1;
                }
            }
            target.dedupe_key = Some(dst.into());
        };

        let mut stmt = tx.prepare(&query)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(sql_params.iter()))?;
        while let Some(row) = rows.next()? {
            let Some(data) = row.get::<_, Option<String>>(4).ok().flatten() else {
                continue;
            };
            let id = row.get::<_, Option<String>>(0).ok().flatten();
            let session_id = row.get::<_, Option<String>>(1).ok().flatten();
            let created = row.get_ref(2).ok().and_then(sqlite_value_to_ts_ms);
            let seq = row.get::<_, Option<i64>>(3).ok().flatten();
            let sid_str = session_id.as_deref().unwrap_or("");
            let proj = session_dirs.get(sid_str).map(String::as_str);
            let Some(mut rec) =
                parse_opencode_message(&data, id.as_deref(), session_id.as_deref(), created, proj)
            else {
                continue;
            };
            let is_fork_row = seq.is_some()
                && !rec.session_id.is_empty()
                && fork_related.contains(rec.session_id.as_ref());
            if !is_fork_row && since_ms > 0 && rec.timestamp_ms < since_ms {
                continue;
            }
            if rec.project.is_none()
                && !rec.session_id.is_empty()
                && let Some(dir) = session_dirs.get(rec.session_id.as_ref())
            {
                rec.project = Some(dir.as_str().into());
            }
            if is_fork_row && let Some(seq_num) = seq {
                let (copy_of, hops, used_fallback) =
                    resolve_original(&rec.session_id, seq_num, rec.timestamp_ms);
                let fb_key: FallbackMsgKey = (
                    copy_of.clone(),
                    rec.timestamp_ms,
                    rec.model.clone(),
                    rec.totals,
                );
                if used_fallback {
                    if let Some(&(existing_idx, _)) = originals.get(&copy_of)
                        && out[existing_idx].timestamp_ms == rec.timestamp_ms
                        && out[existing_idx].model == rec.model
                        && out[existing_idx].totals == rec.totals
                    {
                        if out[existing_idx].project.is_none() && rec.project.is_some() {
                            out[existing_idx].project = rec.project;
                        }
                        absorb_opencode_key(&mut out[existing_idx], rec.dedupe_key.as_deref());
                        continue;
                    }
                    if let Some((existing_idx, existing_hops)) = fallback_originals.get_mut(&fb_key)
                    {
                        if hops < *existing_hops {
                            let fallback_proj = out[*existing_idx].project.clone();
                            let prev_dk = out[*existing_idx].dedupe_key.clone();
                            if rec.project.is_none() {
                                rec.project = fallback_proj;
                            }
                            absorb_opencode_key(&mut rec, prev_dk.as_deref());
                            out[*existing_idx] = rec;
                            *existing_hops = hops;
                        } else {
                            if out[*existing_idx].project.is_none() && rec.project.is_some() {
                                out[*existing_idx].project = rec.project;
                            }
                            absorb_opencode_key(&mut out[*existing_idx], rec.dedupe_key.as_deref());
                        }
                        continue;
                    }
                    fallback_originals.insert(fb_key, (out.len(), hops));
                } else {
                    if let Some((existing_idx, existing_hops)) = originals.get_mut(&copy_of) {
                        if hops < *existing_hops {
                            let fallback_proj = out[*existing_idx].project.clone();
                            let prev_dk = out[*existing_idx].dedupe_key.clone();
                            if rec.project.is_none() {
                                rec.project = fallback_proj;
                            }
                            absorb_opencode_key(&mut rec, prev_dk.as_deref());
                            out[*existing_idx] = rec;
                            *existing_hops = hops;
                        } else {
                            if out[*existing_idx].project.is_none() && rec.project.is_some() {
                                out[*existing_idx].project = rec.project;
                            }
                            absorb_opencode_key(&mut out[*existing_idx], rec.dedupe_key.as_deref());
                        }
                        continue;
                    }
                    if let Some(&(existing_idx, existing_hops)) = fallback_originals.get(&fb_key) {
                        if hops <= existing_hops {
                            let fallback_proj = out[existing_idx].project.clone();
                            let prev_dk = out[existing_idx].dedupe_key.clone();
                            if rec.project.is_none() {
                                rec.project = fallback_proj;
                            }
                            absorb_opencode_key(&mut rec, prev_dk.as_deref());
                            out[existing_idx] = rec;
                            fallback_originals.insert(fb_key, (existing_idx, hops));
                        } else {
                            if out[existing_idx].project.is_none() && rec.project.is_some() {
                                out[existing_idx].project = rec.project;
                            }
                            absorb_opencode_key(&mut out[existing_idx], rec.dedupe_key.as_deref());
                        }
                        originals.insert(copy_of, (existing_idx, hops.min(existing_hops)));
                        continue;
                    }
                    originals.insert(copy_of, (out.len(), hops));
                }
            }
            out.push(rec);
        }
    }

    if since_ms > 0 {
        out.retain(|r| r.timestamp_ms >= since_ms);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_opencode_message_with_reasoning_and_path() {
        let json = r#"{
            "id": "msg-42",
            "sessionID": "sess-9",
            "role": "assistant",
            "model": { "id": "claude-opus-4-6", "providerID": "anthropic" },
            "path": { "cwd": "/Users/alice/dev/oc-proj/" },
            "time": { "created": 1795000000000 },
            "tokens": {
                "input": 500,
                "output": 200,
                "reasoning": 150,
                "cache": { "read": 4000, "write": 300 }
            },
            "cost": 0
        }"#;
        let rec = parse_opencode_message(json, None, None, None, None).unwrap();
        assert_eq!(rec.model.as_ref(), "claude-opus-4-6");
        assert_eq!(rec.project.as_deref(), Some("/Users/alice/dev/oc-proj"));
        assert_eq!(rec.totals.uncached_input_tokens, 500);
        assert_eq!(rec.totals.cached_input_tokens, 4000);
        assert_eq!(rec.totals.cache_creation_tokens, 300);
        assert_eq!(rec.totals.output_tokens, 350);
        assert_eq!(rec.totals.reasoning_tokens, 150);
        assert!(rec.reported_cost_usd.is_none());
    }

    #[test]
    fn reads_opencode_db_dedupes_forks_and_resolves_null_sql_session_id_project() {
        let dir = std::env::temp_dir().join(format!("ai_usage_oc_db_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("storage").join("message")).unwrap();

        let db_path = dir.join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)",
            [],
        )
        .unwrap();

        let t0 = 1_795_000_000_000i64;
        conn.execute(
            "INSERT INTO session_v2 VALUES ('s1', '/Users/alice/dev/oc-repo/', NULL, ?1, NULL)",
            [t0],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 VALUES ('s2', '/Users/alice/dev/oc-repo/', 's1', ?1, '{\"type\":\"through\",\"messageID\":\"m1\"}')",
            [t0 + 10_000],
        )
        .unwrap();

        let m1 = format!(
            "{{\"id\":\"m1\",\"sessionID\":\"s1\",\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":100,\"output\":50}}}}",
            t0 + 1_000
        );
        let m1_copy = format!(
            "{{\"id\":\"m1-fork\",\"sessionID\":\"s2\",\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":100,\"output\":50}}}}",
            t0 + 1_000
        );
        let m2_new = format!(
            "{{\"id\":\"m2\",\"sessionID\":\"s2\",\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":300,\"output\":80}}}}",
            t0 + 15_000
        );

        conn.execute(
            "INSERT INTO session_message VALUES ('m1', 's1', 1, ?1, 'assistant', ?2)",
            rusqlite::params![t0 + 1_000, m1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m1-fork', 's2', 1, ?1, 'assistant', ?2)",
            rusqlite::params![t0 + 1_000, m1_copy],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m2', NULL, 2, ?1, 'assistant', ?2)",
            rusqlite::params![t0 + 15_000, m2_new],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m3', 's2', 3, ?1, 'assistant', '{\"role\":\"assistant\"}')",
            [t0 + 20_000],
        )
        .unwrap();
        drop(conn);

        let targets = discover_opencode_targets(std::slice::from_ref(&dir));
        assert!(targets.any_dir_found);
        assert!(!targets.had_error);
        assert_eq!(targets.dbs.len(), 1);

        let recs = read_opencode_db_records(&db_path, 0).expect("read db");
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].totals.total_tokens(), 150);
        assert_eq!(recs[1].project.as_deref(), Some("/Users/alice/dev/oc-repo"));
        assert_eq!(recs[1].totals.total_tokens(), 380);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_db_propagates_lock_error_and_keeps_null_or_seconds_created_with_retention() {
        let dir =
            std::env::temp_dir().join(format!("ai_usage_oc_lock_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
            [],
        )
        .unwrap();

        let since_ms = 1_795_000_000_000i64;
        let recent_ms = since_ms + 60_000;
        let recent_sec = recent_ms / 1_000;
        let null_ts_json = format!(
            "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{recent_ms}}},\"\\u0074okens\":{{\"input\":111,\"output\":22}}}}"
        );
        let sec_ts_json = format!(
            "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{recent_sec}}},\"tokens\":{{\"input\":222,\"output\":33}}}}"
        );
        let old_json = format!(
            "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":999,\"output\":1}}}}",
            since_ms - 60_000
        );
        conn.execute(
            "INSERT INTO message VALUES ('m-null', 's1', NULL, ?1)",
            [&null_ts_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('m-sec', 's1', ?1, ?2)",
            rusqlite::params![recent_sec, &sec_ts_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('m-old', 's1', NULL, ?1)",
            [&old_json],
        )
        .unwrap();

        let recs = read_opencode_db_records(&db_path, since_ms).expect("read with retention");
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].totals.total_tokens(), 133);
        assert_eq!(recs[1].totals.total_tokens(), 255);

        conn.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE;
             BEGIN EXCLUSIVE;
             DELETE FROM message WHERE id = '__none__';",
        )
        .unwrap();
        assert!(read_opencode_db_records(&db_path, 0).is_err());
        conn.execute_batch("ROLLBACK; PRAGMA locking_mode = NORMAL;")
            .unwrap();
        drop(conn);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_db_normalizes_seconds_fallback_and_fork_time_and_handles_divergent_sql_timestamp() {
        let dir =
            std::env::temp_dir().join(format!("ai_usage_oc_ts_norm_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let db_path = dir.join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)",
            [],
        )
        .unwrap();

        let base_sec = 1_795_000_000i64;
        let base_ms = base_sec * 1_000;
        let since_ms = base_ms + 50_000;

        conn.execute(
            "INSERT INTO session_v2 VALUES ('s1', '/Users/alice/dev/p', NULL, ?1, NULL)",
            [base_sec],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 VALUES ('s2', '/Users/alice/dev/p', 's1', ?1, '{\"type\":\"through\",\"messageID\":\"m1-eq\"}')",
            [base_sec + 100],
        )
        .unwrap();

        let no_json_ts = r#"{"role":"assistant","model":{"id":"claude-sonnet-4-6"},"tokens":{"input":100,"output":20}}"#;
        let eq_sec_msg = r#"{"role":"assistant","model":{"id":"claude-sonnet-4-6"},"tokens":{"input":150,"output":25}}"#;
        let newer_json_ts = format!(
            "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":200,\"output\":30}}}}",
            since_ms + 10_000
        );

        conn.execute(
            "INSERT INTO session_message VALUES ('m1', 's1', 1, ?1, 'assistant', ?2)",
            rusqlite::params![base_sec + 60, no_json_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m1-copy', 's2', 1, ?1, 'assistant', ?2)",
            rusqlite::params![base_sec + 60, no_json_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m1-eq', 's1', 2, ?1, 'assistant', ?2)",
            rusqlite::params![base_sec + 100, eq_sec_msg],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m1-eq-copy', 's2', 2, ?1, 'assistant', ?2)",
            rusqlite::params![base_sec + 100, eq_sec_msg],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('m2', 's2', 3, ?1, 'assistant', ?2)",
            rusqlite::params![base_ms - 100_000, newer_json_ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 VALUES ('s3', '/Users/alice/dev/p', 's1', NULL, '{\"type\":\"through\",\"messageID\":\"m1\"}')",
            [],
        )
        .unwrap();
        let after_bad_ts = format!(
            "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":400,\"output\":40}}}}",
            since_ms + 20_000
        );
        conn.execute(
            "INSERT INTO session_message VALUES ('m3', 's3', 3, 'not-an-integer', 'assistant', ?1)",
            [&after_bad_ts],
        )
        .unwrap();
        let no_sid_a = format!(
            "{{\"id\":\"orphan-a\",\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":50,\"output\":5}}}}",
            since_ms + 30_000
        );
        let no_sid_b = format!(
            "{{\"id\":\"orphan-b\",\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":60,\"output\":6}}}}",
            since_ms + 31_000
        );
        conn.execute(
            "INSERT INTO session_message VALUES ('orphan-a', NULL, 1, ?1, 'assistant', ?2)",
            rusqlite::params![since_ms + 30_000, &no_sid_a],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('orphan-b', NULL, 1, ?1, 'assistant', ?2)",
            rusqlite::params![since_ms + 31_000, &no_sid_b],
        )
        .unwrap();
        drop(conn);

        let recs = read_opencode_db_records(&db_path, since_ms).unwrap();
        assert_eq!(recs.len(), 6);
        assert_eq!(recs[0].timestamp_ms, (base_sec + 60) * 1_000);
        assert_eq!(recs[0].totals.total_tokens(), 120);
        assert_eq!(recs[1].timestamp_ms, (base_sec + 100) * 1_000);
        assert_eq!(recs[1].totals.total_tokens(), 175);
        assert_eq!(recs[2].timestamp_ms, since_ms + 10_000);
        assert_eq!(recs[2].totals.total_tokens(), 230);
        assert_eq!(recs[3].timestamp_ms, since_ms + 20_000);
        assert_eq!(recs[3].totals.total_tokens(), 440);
        assert_eq!(recs[4].totals.total_tokens(), 55);
        assert_eq!(recs[5].totals.total_tokens(), 66);

        let rev_db = dir.join("opencode_rev_fork.db");
        {
            let conn = Connection::open(&rev_db).unwrap();
            conn.execute(
                "CREATE TABLE session_v2 (id TEXT, directory TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('parent-s', '/Users/alice/dev/parent-proj', NULL, ?1, NULL)",
                [base_sec],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('fork-s', '/Users/alice/dev/fork-proj', 'parent-s', ?1, '{\"type\":\"through\",\"messageID\":\"orig-m1\"}')",
                [base_sec + 100],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('fork-copy-m1', 'fork-s', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 60, no_json_ts],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('orig-m1', 'parent-s', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 60, no_json_ts],
            )
            .unwrap();
        }
        let rev_recs = read_opencode_db_records(&rev_db, 0).unwrap();
        assert_eq!(rev_recs.len(), 1);
        assert_eq!(rev_recs[0].session_id.as_ref(), "parent-s");
        assert_eq!(
            rev_recs[0].project.as_deref(),
            Some("/Users/alice/dev/parent-proj")
        );

        let filt_db = dir.join("opencode_fork_filter.db");
        {
            let conn = Connection::open(&filt_db).unwrap();
            conn.execute("CREATE TABLE session (id TEXT, directory TEXT)", [])
                .unwrap();
            conn.execute(
                "CREATE TABLE session_v2 (id TEXT, directory TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session VALUES ('parent-old', '/Users/alice/dev/legacy-dir')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('parent-old', '/Users/alice/dev/v2-dir', NULL, ?1, NULL)",
                [base_sec],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('fork-new', '/Users/alice/dev/fork-dir', 'parent-old', ?1, '{\"type\":\"through\",\"messageID\":\"old-m1\"}')",
                [base_sec + 100],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('old-m1', 'parent-old', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 10, no_json_ts],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('fork-copy-old-m1', 'fork-new', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 80, no_json_ts],
            )
            .unwrap();
        }
        let filtered_fork = read_opencode_db_records(&filt_db, since_ms).unwrap();
        assert!(filtered_fork.is_empty());
        let unfiltered_fork = read_opencode_db_records(&filt_db, 0).unwrap();
        assert_eq!(unfiltered_fork.len(), 1);
        assert_eq!(unfiltered_fork[0].session_id.as_ref(), "parent-old");
        assert_eq!(
            unfiltered_fork[0].project.as_deref(),
            Some("/Users/alice/dev/v2-dir")
        );

        let cutoff_db = dir.join("opencode_sql_cutoff.db");
        {
            let conn = Connection::open(&cutoff_db).unwrap();
            conn.execute(
                "CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT)",
                [],
            )
            .unwrap();
            let old_row_json = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":100,\"output\":10}}}}",
                since_ms - 500_000
            );
            let divergent_recent_json = format!(
                "{{\"role\":\"assistant\",\"model\":{{\"id\":\"claude-sonnet-4-6\"}},\"time\":{{\"created\":{}}},\"tokens\":{{\"input\":200,\"output\":20}}}}",
                since_ms + 500_000
            );
            conn.execute(
                "INSERT INTO message VALUES ('old-1', 's-cut', ?1, ?2)",
                rusqlite::params![since_ms - 500_000, old_row_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message VALUES ('div-1', 's-cut', ?1, ?2)",
                rusqlite::params![since_ms - 500_000, divergent_recent_json],
            )
            .unwrap();
        }
        let cutoff_recs = read_opencode_db_records(&cutoff_db, since_ms).unwrap();
        assert_eq!(cutoff_recs.len(), 1);
        assert_eq!(cutoff_recs[0].totals.total_tokens(), 220);

        let orphan_forks_db = dir.join("opencode_missing_parent_boundary.db");
        {
            let conn = Connection::open(&orphan_forks_db).unwrap();
            conn.execute(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('fork-a', '/Users/alice/dev/p', 'deleted-parent', ?1, '{\"type\":\"through\",\"messageID\":\"gone-boundary\"}')",
                [base_sec + 100],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('fork-b', '/Users/alice/dev/p', 'deleted-parent', ?1, '{\"type\":\"through\",\"messageID\":\"gone-boundary\"}')",
                [base_sec + 120],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('fa-m1', 'fork-a', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 60, no_json_ts],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('fb-m1', 'fork-b', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 60, no_json_ts],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('fa-new', 'fork-a', 2, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 150, eq_sec_msg],
            )
            .unwrap();
            let fb_new_json = r#"{"role":"assistant","model":{"id":"claude-sonnet-4-6"},"tokens":{"input":300,"output":40}}"#;
            conn.execute(
                "INSERT INTO session_message VALUES ('fb-new', 'fork-b', 2, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 160, fb_new_json],
            )
            .unwrap();
        }
        let orphan_recs = read_opencode_db_records(&orphan_forks_db, 0).unwrap();
        assert_eq!(orphan_recs.len(), 3);
        let orphan_tokens: u64 = orphan_recs.iter().map(|r| r.totals.total_tokens()).sum();
        assert_eq!(orphan_tokens, 120 + 175 + 340);

        let empty_model_id_msg = r#"{"role":"assistant","model":{"id":"","modelID":"claude-sonnet-4-6","providerID":""},"providerID":"opencode-go","tokens":{"input":100,"output":20}}"#;
        let parsed_fb = parse_opencode_message(
            empty_model_id_msg,
            Some("fb-1"),
            Some("s-fb"),
            Some(base_sec),
            None,
        )
        .expect("empty model.id should fall back to modelID");
        assert_eq!(parsed_fb.model.as_ref(), "claude-sonnet-4-6");
        assert_eq!(
            parsed_fb.rate_model.as_deref(),
            Some("opencode_go/claude-sonnet-4-6")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r17_opencode_fork_absorbs_child_keys_for_cross_source_dedupe() {
        let dir =
            std::env::temp_dir().join(format!("ai_usage_oc_fork_alias_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("opencode.db");
        let base_sec = 1_795_000_000i64;
        let msg_json = r#"{"role":"assistant","model":{"id":"claude-sonnet-4-6"},"tokens":{"input":100,"output":20}}"#;
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "CREATE TABLE session_message (id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('parent-1', '/Users/alice/dev/p', NULL, ?1, NULL)",
                [base_sec],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('child-1', '/Users/alice/dev/p', 'parent-1', ?1, '{\"type\":\"through\",\"messageID\":\"m-parent\"}')",
                [base_sec + 50],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('m-parent', 'parent-1', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 10, msg_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_message VALUES ('m-child-copy', 'child-1', 1, ?1, 'assistant', ?2)",
                rusqlite::params![base_sec + 10, msg_json],
            )
            .unwrap();
        }
        let recs = read_opencode_db_records(&db_path, 0).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(
            recs[0].dedupe_key.as_deref(),
            Some("opencode:m-parent\x1fm-child-copy")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
