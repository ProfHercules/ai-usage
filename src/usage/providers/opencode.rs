use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::usage::format::{normalize_project_path, token_count, validate_timestamp_ms};
use crate::usage::transcript::{expand_home_path, file_mtime_ms};
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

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

pub fn parse_opencode_message(
    source: &str,
    fallback_id: Option<&str>,
    fallback_session_id: Option<&str>,
    fallback_timestamp_ms: Option<i64>,
    fallback_project: Option<&str>,
) -> Option<UsageRecord> {
    let parsed: Value = serde_json::from_str(source).ok()?;
    let msg = parsed.as_object()?;
    if let Some(role) = msg.get("role").and_then(Value::as_str)
        && role != "assistant"
    {
        return None;
    }
    let usage = msg.get("tokens").and_then(Value::as_object)?;
    let cache = usage.get("cache").and_then(Value::as_object);
    let model_ref = msg.get("model").and_then(Value::as_object);
    let model = model_ref
        .and_then(|m| {
            m.get("id")
                .or_else(|| m.get("modelID"))
                .and_then(Value::as_str)
        })
        .or_else(|| msg.get("modelID").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    if model.is_empty() {
        return None;
    }
    let provider_id = model_ref
        .and_then(|m| m.get("providerID").and_then(Value::as_str))
        .or_else(|| msg.get("providerID").and_then(Value::as_str))
        .unwrap_or("");
    let timestamp_ms = msg
        .get("time")
        .and_then(Value::as_object)
        .and_then(|t| t.get("created"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .and_then(|v| {
            let ms = if v > 1e12 { v } else { v * 1000.0 };
            validate_timestamp_ms(ms.trunc() as i64)
        })
        .or_else(|| fallback_timestamp_ms.and_then(validate_timestamp_ms))?;

    let reasoning_tokens = token_count(usage.get("reasoning"));
    let totals = UsageTokenTotals {
        uncached_input_tokens: token_count(usage.get("input")),
        cached_input_tokens: token_count(cache.and_then(|c| c.get("read"))),
        cache_creation_tokens: token_count(cache.and_then(|c| c.get("write"))),
        output_tokens: token_count(usage.get("output")).saturating_add(reasoning_tokens),
        reasoning_tokens,
    };
    if totals.total_tokens() == 0 {
        return None;
    }

    let id = fallback_id.filter(|s| !s.is_empty()).or_else(|| {
        msg.get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    });
    let session_id = fallback_session_id
        .filter(|s| !s.is_empty())
        .or_else(|| msg.get("sessionID").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();

    let project = fallback_project
        .and_then(normalize_project_path)
        .or_else(|| {
            msg.get("path")
                .and_then(Value::as_object)
                .and_then(|p| p.get("cwd").or_else(|| p.get("root")))
                .and_then(Value::as_str)
                .and_then(normalize_project_path)
        })
        .or_else(|| {
            msg.get("location")
                .and_then(Value::as_object)
                .and_then(|l| l.get("directory"))
                .and_then(Value::as_str)
                .and_then(normalize_project_path)
        });

    let free = matches!(provider_id, "opencode" | "opencode-go") && model.ends_with("-free");
    let reported_cost_usd = msg
        .get("cost")
        .and_then(Value::as_f64)
        .filter(|&c| c.is_finite() && (c > 0.0 || (free && c == 0.0)));

    let rate_model = if provider_id == "opencode-go" && !model.contains('/') {
        Some(format!("opencode_go/{model}"))
    } else {
        None
    };

    Some(UsageRecord {
        provider: UsageProviderKind::OpenCode,
        timestamp_ms,
        model,
        rate_model,
        session_id,
        project,
        totals,
        cache_creation_1h_tokens: 0,
        reported_cost_usd,
        speed: UsageSpeed::Standard,
        dedupe_key: id.map(|i| format!("opencode:{i}")),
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
    pub json_files: Vec<(PathBuf, u64, i64)>,
    pub any_dir_found: bool,
    pub had_error: bool,
}

pub fn discover_opencode_targets(dirs: &[PathBuf]) -> OpenCodeTargets {
    let mut dbs = Vec::new();
    let mut json_files = Vec::new();
    let mut any_dir_found = false;
    let mut had_error = false;

    for root in dirs {
        if !root.exists() {
            continue;
        }
        any_dir_found = true;

        match fs::read_dir(root) {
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

        let legacy_dir = root.join("storage").join("message");
        if legacy_dir.exists() {
            for item in WalkDir::new(&legacy_dir).follow_links(false) {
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
                    Ok(meta) => {
                        json_files.push((entry.into_path(), meta.len(), file_mtime_ms(&meta)))
                    }
                    Err(_) => had_error = true,
                }
            }
        }
    }

    OpenCodeTargets {
        dbs,
        json_files,
        any_dir_found,
        had_error,
    }
}

fn table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let query = format!("PRAGMA table_info({table})");
    if let Ok(mut stmt) = conn.prepare(&query)
        && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1))
    {
        for col in rows.flatten() {
            cols.insert(col);
        }
    }
    cols
}

pub fn read_opencode_db_records(path: &Path, since_ms: i64) -> rusqlite::Result<Vec<UsageRecord>> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));

    let mut tables = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for name in rows.flatten() {
            tables.insert(name);
        }
    }

    // Load session_id -> project directory mapping when available
    let mut session_dirs: HashMap<String, String> = HashMap::new();
    for tbl in ["session_v2", "session"] {
        if !tables.contains(tbl) {
            continue;
        }
        let cols = table_columns(&conn, tbl);
        if cols.contains("id") && cols.contains("directory") {
            let q = format!("SELECT id, directory FROM {tbl}");
            if let Ok(mut stmt) = conn.prepare(&q)
                && let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
            {
                for (sid, dir) in rows.flatten() {
                    if let Some(d) = dir.and_then(|s| normalize_project_path(&s)) {
                        session_dirs.insert(sid, d);
                    }
                }
            }
        }
    }

    let mut forks: HashMap<String, (String, i64, i64)> = HashMap::new();
    if tables.contains("session_v2")
        && tables.contains("session_message")
        && table_columns(&conn, "session_message").contains("seq")
        && table_columns(&conn, "session_v2").contains("fork_boundary")
    {
        let q = "SELECT fork.id, fork.fork_session_id, fork.time_created,
                 (SELECT MAX(copied.seq) FROM session_message AS copied
                  WHERE copied.session_id = fork.fork_session_id
                    AND CASE json_extract(fork.fork_boundary, '$.type')
                      WHEN 'through' THEN copied.seq <= boundary.seq
                      WHEN 'before' THEN copied.seq < boundary.seq
                    END) AS last_copied_seq
                 FROM session_v2 AS fork
                 JOIN session_message AS boundary
                   ON boundary.session_id = fork.fork_session_id
                  AND boundary.id = json_extract(fork.fork_boundary, '$.messageID')
                 WHERE fork.fork_session_id IS NOT NULL AND json_valid(fork.fork_boundary)";
        if let Ok(mut stmt) = conn.prepare(q)
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })
        {
            for (id, parent, created, last_seq) in rows.flatten() {
                if let Some(seq) = last_seq {
                    forks.insert(id, (parent, seq, created));
                }
            }
        }
    }

    let resolve_original = |session_id: &str, seq: i64, created: i64| -> String {
        let mut visited = HashSet::new();
        let mut session = session_id.to_string();
        while let Some((parent, last_copied, fork_created)) = forks.get(&session) {
            if seq <= *last_copied && created < *fork_created && visited.insert(session.clone()) {
                session = parent.clone();
            } else {
                break;
            }
        }
        format!("{session}:{seq}")
    };

    let mut originals = HashSet::new();
    let mut out = Vec::new();

    for table in ["message", "session_message"] {
        if !tables.contains(table) {
            continue;
        }
        let cols = table_columns(&conn, table);
        if !cols.contains("data") {
            continue;
        }
        let id_expr = if cols.contains("id") { "id" } else { "NULL" };
        let sid_expr = if cols.contains("session_id") {
            "session_id"
        } else {
            "NULL"
        };
        let has_ts = cols.contains("time_created");
        let ts_expr = if has_ts { "time_created" } else { "NULL" };
        let seq_expr = if table == "session_message" && !forks.is_empty() && cols.contains("seq") {
            "seq"
        } else {
            "NULL"
        };

        let mut preds = Vec::new();
        if table == "session_message" && cols.contains("type") {
            preds.push("type IN ('assistant', 'compaction')");
        }
        if has_ts && since_ms > 0 {
            preds.push("time_created >= ?1");
        }
        preds.push(
            "typeof(data) = 'text' AND json_valid(data) \
             AND json_type(data, '$.tokens') = 'object' \
             AND (json_type(data, '$.role') IS NULL OR data ->> '$.role' = 'assistant')",
        );
        let query = format!(
            "SELECT {id_expr}, {sid_expr}, {ts_expr}, {seq_expr}, json_object(
                'tokens', data -> '$.tokens', 'cost', data -> '$.cost',
                'model', data -> '$.model', 'modelID', data -> '$.modelID',
                'providerID', data -> '$.providerID',
                'path', data -> '$.path', 'location', data -> '$.location',
                'time', data -> '$.time', 'id', data -> '$.id', 'sessionID', data -> '$.sessionID'
             )
             FROM {table}
             WHERE {}
             ORDER BY rowid",
            preds.join(" AND ")
        );

        struct OpenCodeDbRow {
            id: Option<String>,
            session_id: Option<String>,
            created: Option<i64>,
            seq: Option<i64>,
            data: Option<String>,
        }

        let mut stmt = conn.prepare(&query)?;
        let map_row = |row: &rusqlite::Row<'_>| {
            Ok(OpenCodeDbRow {
                id: row.get(0)?,
                session_id: row.get(1)?,
                created: row.get(2)?,
                seq: row.get(3)?,
                data: row.get(4)?,
            })
        };

        let mut handle_row = |row: OpenCodeDbRow| {
            let Some(data) = row.data else { return };
            let sid_str = row.session_id.as_deref().unwrap_or("");
            let proj = session_dirs.get(sid_str).map(String::as_str);
            let Some(mut rec) = parse_opencode_message(
                &data,
                row.id.as_deref(),
                row.session_id.as_deref(),
                row.created,
                proj,
            ) else {
                return;
            };
            if rec.project.is_none()
                && !rec.session_id.is_empty()
                && let Some(dir) = session_dirs.get(&rec.session_id)
            {
                rec.project = Some(dir.clone());
            }
            if let Some(seq_num) = row.seq {
                let copy_of = resolve_original(&rec.session_id, seq_num, rec.timestamp_ms);
                if !originals.insert(copy_of) {
                    return;
                }
            }
            out.push(rec);
        };

        if has_ts && since_ms > 0 {
            let mut rows = stmt.query_map([since_ms], map_row)?;
            for row in rows.by_ref() {
                handle_row(row?);
            }
        } else {
            let mut rows = stmt.query_map([], map_row)?;
            for row in rows.by_ref() {
                handle_row(row?);
            }
        }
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
        assert_eq!(rec.model, "claude-opus-4-6");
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

        // Boundary row in parent session
        conn.execute(
            "INSERT INTO session_message VALUES ('m1', 's1', 1, ?1, 'assistant', ?2)",
            rusqlite::params![t0 + 1_000, m1],
        )
        .unwrap();
        // Fork copied row -> must be deduplicated!
        conn.execute(
            "INSERT INTO session_message VALUES ('m1-fork', 's2', 1, ?1, 'assistant', ?2)",
            rusqlite::params![t0 + 1_000, m1_copy],
        )
        .unwrap();
        // Post-fork new message with NULL SQL session_id so JSON sessionID resolves session_dirs -> kept!
        conn.execute(
            "INSERT INTO session_message VALUES ('m2', NULL, 2, ?1, 'assistant', ?2)",
            rusqlite::params![t0 + 15_000, m2_new],
        )
        .unwrap();
        // Non-token assistant row -> filtered out in SQL.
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
}
