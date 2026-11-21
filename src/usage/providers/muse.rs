use serde::Deserialize;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::usage::format::{normalize_project_path, token_count_f64, validate_timestamp_ms};
use crate::usage::transcript::expand_home_path;
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

pub const MUSE_MARKERS: &[&str] = &["\"model_completed\"", "\"automated_review_completed\""];

pub fn resolve_muse_dirs(home: &Path) -> Vec<PathBuf> {
    if let Ok(muse_home) = std::env::var("MUSE_HOME") {
        let trimmed = muse_home.trim();
        if !trimmed.is_empty() {
            return vec![expand_home_path(trimmed, home).join("sessions")];
        }
    }
    let xdg = std::env::var("XDG_DATA_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && Path::new(s).is_absolute())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    vec![xdg.join("muse").join("sessions")]
}

#[derive(Deserialize)]
struct MuseRawLine<'a> {
    #[serde(default)]
    schema_version: Option<u64>,
    #[serde(default, borrow)]
    record_type: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    payload_type: Option<Cow<'a, str>>,
    #[serde(default)]
    payload_schema_version: Option<u64>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default)]
    recorded_at: Option<i64>,
    #[serde(default, borrow)]
    stream: Option<MuseRawStream<'a>>,
    #[serde(default, borrow)]
    payload: Option<MuseRawPayload<'a>>,
}

#[derive(Deserialize)]
struct MuseRawStream<'a> {
    #[serde(default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct MuseRawPayload<'a> {
    #[serde(default, borrow)]
    source_run_record_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    workspace_root: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    event: Option<MuseRawEvent<'a>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MuseModelRef {
    Name(String),
    Obj { model_id: String },
}

#[derive(Deserialize)]
struct MuseRawEvent<'a> {
    #[serde(default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(default)]
    model: Option<MuseModelRef>,
    #[serde(default)]
    usage: Option<MuseRawUsage>,
}

#[derive(Deserialize)]
struct MuseRawUsage {
    #[serde(default)]
    input_tokens: Option<f64>,
    #[serde(default)]
    output_tokens: Option<f64>,
    #[serde(default)]
    cached_tokens: Option<f64>,
    #[serde(default)]
    cached_input_tokens: Option<f64>,
    #[serde(default)]
    cache_read_tokens: Option<f64>,
    #[serde(default)]
    cache_write_tokens: Option<f64>,
    #[serde(default)]
    reasoning_tokens: Option<f64>,
}

pub fn parse_muse_line(line: &str) -> Vec<UsageRecord> {
    let Ok(obj) = serde_json::from_str::<MuseRawLine<'_>>(line) else {
        return Vec::new();
    };
    if obj.schema_version != Some(1)
        || obj.record_type.as_deref() != Some("event")
        || obj.payload_type.as_deref() != Some("runtime.session")
        || !matches!(obj.payload_schema_version, Some(1) | Some(3))
    {
        return Vec::new();
    }
    let Some(id) = obj.id.as_deref().filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Some(timestamp_ms) = obj
        .recorded_at
        .filter(|&v| v >= 0)
        .and_then(|us| validate_timestamp_ms(us / 1_000))
    else {
        return Vec::new();
    };
    let Some(stream) = obj.stream else {
        return Vec::new();
    };
    if stream.kind.as_deref() != Some("session") {
        return Vec::new();
    }
    let Some(session_id) = stream.id.as_deref().filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Some(payload) = obj.payload else {
        return Vec::new();
    };
    let Some(event) = payload.event else {
        return Vec::new();
    };
    let kind = event.kind.as_deref().unwrap_or("");
    if kind != "model_completed" && kind != "automated_review_completed" {
        return Vec::new();
    }
    let model = match event.model {
        Some(MuseModelRef::Name(s)) if !s.is_empty() => s,
        Some(MuseModelRef::Obj { model_id }) if !model_id.is_empty() => model_id,
        _ => return Vec::new(),
    };
    let Some(usage) = event.usage else {
        return Vec::new();
    };

    let input = token_count_f64(usage.input_tokens);
    let cached = input.min(token_count_f64(
        usage
            .cache_read_tokens
            .or(usage.cached_input_tokens)
            .or(usage.cached_tokens),
    ));
    let cache_write = input
        .saturating_sub(cached)
        .min(token_count_f64(usage.cache_write_tokens));
    let output = token_count_f64(usage.output_tokens);
    let totals = UsageTokenTotals {
        uncached_input_tokens: input.saturating_sub(cached).saturating_sub(cache_write),
        cached_input_tokens: cached,
        cache_creation_tokens: cache_write,
        output_tokens: output,
        reasoning_tokens: output.min(token_count_f64(usage.reasoning_tokens)),
    };
    if totals.total_tokens() == 0 {
        return Vec::new();
    }

    let project = event
        .cwd
        .as_deref()
        .or(payload.cwd.as_deref())
        .or(payload.workspace_root.as_deref())
        .and_then(normalize_project_path);

    let dedupe_id = payload
        .source_run_record_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(id);

    vec![UsageRecord {
        provider: UsageProviderKind::Muse,
        timestamp_ms,
        model: model.into(),
        rate_model: None,
        session_id: session_id.into(),
        project: project.map(Into::into),
        totals,
        cache_creation_1h_tokens: 0,
        reported_cost_usd: None,
        speed: UsageSpeed::Standard,
        dedupe_key: Some(format!("muse:{dedupe_id}").into()),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_muse_model_completed_event() {
        let line = r#"{
            "schema_version": 1,
            "record_type": "event",
            "payload_type": "runtime.session",
            "payload_schema_version": 1,
            "id": "ev-1",
            "recorded_at": 1795000000000000,
            "stream": { "kind": "session", "id": "muse-s1" },
            "payload": {
                "source_run_record_id": "run-99",
                "cwd": "/Users/alice/dev/muse-app",
                "event": {
                    "kind": "model_completed",
                    "model": { "model_id": "gpt-5.2" },
                    "usage": {
                        "input_tokens": 1000,
                        "cache_read_tokens": 700,
                        "output_tokens": 250,
                        "reasoning_tokens": 100
                    }
                }
            }
        }"#;
        let recs = parse_muse_line(line);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].model.as_ref(), "gpt-5.2");
        assert_eq!(
            recs[0].project.as_deref(),
            Some("/Users/alice/dev/muse-app")
        );
        assert_eq!(recs[0].timestamp_ms, 1_795_000_000_000);
        assert_eq!(recs[0].totals.uncached_input_tokens, 300);
        assert_eq!(recs[0].totals.cached_input_tokens, 700);
        assert_eq!(recs[0].totals.output_tokens, 250);
        assert_eq!(recs[0].totals.reasoning_tokens, 100);
        assert_eq!(recs[0].dedupe_key.as_deref(), Some("muse:run-99"));

        let epoch_zero = line.replace("1795000000000000", "0");
        assert!(parse_muse_line(&epoch_zero).is_empty());
        let far_future = line.replace("1795000000000000", "9000000000000000000");
        assert!(parse_muse_line(&far_future).is_empty());
    }
}
