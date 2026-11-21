use serde::Deserialize;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::usage::format::{
    decode_claude_project_dir_fallback, normalize_project_path, parse_timestamp_str_or_num_ms,
    token_count_f64,
};
use crate::usage::transcript::expand_home_path;
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

pub const CLAUDE_SYNTHETIC_MODEL: &str = "<synthetic>";
pub const CLAUDE_MARKERS: &[&str] = &["\"usage\""];

pub fn resolve_claude_dirs(home: &Path) -> Vec<PathBuf> {
    let base = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| expand_home_path(&s, home))
        .unwrap_or_else(|| home.join(".claude"));
    vec![base.join("projects")]
}

/// Derives a fallback project path from the transcript's parent folder under `<claude>/projects/<dir>/...`.
pub fn claude_fallback_project_for_path(file_path: &Path) -> Option<String> {
    let mut prev: Option<&str> = None;
    for comp in file_path.components().rev() {
        let s = comp.as_os_str().to_str()?;
        if s == "projects" {
            return prev.and_then(decode_claude_project_dir_fallback);
        }
        if !s.ends_with(".jsonl") && !s.ends_with(".jsonl.zst") && s != "subagents" {
            prev = Some(s);
        }
    }
    None
}

#[derive(Deserialize)]
struct ClaudeRawLine<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(rename = "requestId", default, borrow)]
    request_id: Option<Cow<'a, str>>,
    #[serde(rename = "sessionId", default, borrow)]
    session_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(rename = "costUSD", default)]
    cost_usd: Option<f64>,
    #[serde(default, borrow)]
    message: Option<ClaudeRawMessage<'a>>,
}

#[derive(Deserialize)]
struct ClaudeRawMessage<'a> {
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    usage: Option<ClaudeRawUsage<'a>>,
}

#[derive(Deserialize)]
struct ClaudeRawUsage<'a> {
    #[serde(default)]
    input_tokens: Option<f64>,
    #[serde(default)]
    cache_read_input_tokens: Option<f64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<f64>,
    #[serde(default)]
    output_tokens: Option<f64>,
    #[serde(default, borrow)]
    speed: Option<Cow<'a, str>>,
    #[serde(default)]
    cache_creation: Option<ClaudeRawCacheCreation>,
    #[serde(default, borrow)]
    iterations: Option<Vec<ClaudeRawIteration<'a>>>,
}

#[derive(Deserialize)]
struct ClaudeRawCacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: Option<f64>,
}

#[derive(Deserialize)]
struct ClaudeRawIteration<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    input_tokens: Option<f64>,
    #[serde(default)]
    cache_read_input_tokens: Option<f64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<f64>,
    #[serde(default)]
    output_tokens: Option<f64>,
    #[serde(default)]
    cache_creation: Option<ClaudeRawCacheCreation>,
}

pub fn parse_claude_line(line: &str, fallback_project: Option<&str>) -> Vec<UsageRecord> {
    let Ok(record) = serde_json::from_str::<ClaudeRawLine<'_>>(line) else {
        return Vec::new();
    };
    if record.kind.as_deref() != Some("assistant") {
        return Vec::new();
    }
    let Some(message) = record.message else {
        return Vec::new();
    };
    let Some(usage) = message.usage else {
        return Vec::new();
    };
    let Some(timestamp_ms) = record
        .timestamp
        .as_ref()
        .and_then(parse_timestamp_str_or_num_ms)
    else {
        return Vec::new();
    };
    let model = message.model.as_deref().unwrap_or_default();
    if model.is_empty() || model == CLAUDE_SYNTHETIC_MODEL {
        return Vec::new();
    }

    let dedupe_key = match (message.id.as_deref(), record.request_id.as_deref()) {
        (None, None) => None,
        (m, r) => Some(format!("{}:{}", m.unwrap_or(""), r.unwrap_or(""))),
    };

    let reported_cost_usd = record.cost_usd.filter(|v| v.is_finite());
    let session_id = record.session_id.as_deref().unwrap_or_default().to_string();
    let project = record
        .cwd
        .as_deref()
        .and_then(normalize_project_path)
        .or_else(|| fallback_project.and_then(normalize_project_path));

    let speed = if usage.speed.as_deref() == Some("fast") {
        UsageSpeed::Fast
    } else {
        UsageSpeed::Standard
    };

    let executor = UsageRecord {
        provider: UsageProviderKind::Claude,
        timestamp_ms,
        model: model.to_string(),
        rate_model: None,
        session_id: session_id.clone(),
        project: project.clone(),
        totals: UsageTokenTotals {
            uncached_input_tokens: token_count_f64(usage.input_tokens),
            cached_input_tokens: token_count_f64(usage.cache_read_input_tokens),
            cache_creation_tokens: token_count_f64(usage.cache_creation_input_tokens),
            output_tokens: token_count_f64(usage.output_tokens),
            reasoning_tokens: 0,
        },
        cache_creation_1h_tokens: usage
            .cache_creation
            .as_ref()
            .map_or(0, |c| token_count_f64(c.ephemeral_1h_input_tokens)),
        reported_cost_usd,
        speed,
        dedupe_key: dedupe_key.clone(),
    };

    let mut records = vec![executor];

    if let Some(iterations) = usage.iterations {
        for (index, advisor) in iterations.into_iter().enumerate() {
            if advisor.kind.as_deref() != Some("advisor_message") {
                continue;
            }
            let advisor_model = advisor.model.as_deref().unwrap_or_default();
            if advisor_model.is_empty() || advisor_model == CLAUDE_SYNTHETIC_MODEL {
                continue;
            }
            records.push(UsageRecord {
                provider: UsageProviderKind::Claude,
                timestamp_ms,
                model: advisor_model.to_string(),
                rate_model: None,
                session_id: session_id.clone(),
                project: project.clone(),
                totals: UsageTokenTotals {
                    uncached_input_tokens: token_count_f64(advisor.input_tokens),
                    cached_input_tokens: token_count_f64(advisor.cache_read_input_tokens),
                    cache_creation_tokens: token_count_f64(advisor.cache_creation_input_tokens),
                    output_tokens: token_count_f64(advisor.output_tokens),
                    reasoning_tokens: 0,
                },
                cache_creation_1h_tokens: advisor
                    .cache_creation
                    .as_ref()
                    .map_or(0, |c| token_count_f64(c.ephemeral_1h_input_tokens)),
                reported_cost_usd: None,
                speed,
                dedupe_key: dedupe_key.as_ref().map(|k| format!("{k}:advisor:{index}")),
            });
        }
    }

    records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_assistant_with_1h_cache_advisor_and_cwd() {
        let line = r#"{
            "type": "assistant",
            "timestamp": "2026-11-18T12:00:00Z",
            "sessionId": "sess-1",
            "requestId": "req-1",
            "cwd": "/Users/alice/dev/ai_usage/",
            "message": {
                "id": "msg-1",
                "model": "claude-opus-5-5",
                "usage": {
                    "input_tokens": 100,
                    "cache_read_input_tokens": 5000,
                    "cache_creation_input_tokens": 400,
                    "output_tokens": 250,
                    "speed": "fast",
                    "cache_creation": { "ephemeral_1h_input_tokens": 150 },
                    "iterations": [
                        {
                            "type": "advisor_message",
                            "model": "claude-sonnet-5-5",
                            "input_tokens": 50,
                            "output_tokens": 80
                        }
                    ]
                }
            }
        }"#;
        let recs = parse_claude_line(line, None);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].model, "claude-opus-5-5");
        assert_eq!(
            recs[0].project.as_deref(),
            Some("/Users/alice/dev/ai_usage")
        );
        assert_eq!(recs[0].dedupe_key.as_deref(), Some("msg-1:req-1"));
        assert_eq!(recs[0].cache_creation_1h_tokens, 150);
        assert_eq!(recs[0].speed, UsageSpeed::Fast);
        assert_eq!(recs[1].model, "claude-sonnet-5-5");
        assert_eq!(
            recs[1].project.as_deref(),
            Some("/Users/alice/dev/ai_usage")
        );
        assert_eq!(recs[1].dedupe_key.as_deref(), Some("msg-1:req-1:advisor:0"));
    }

    #[test]
    fn skips_synthetic_claude_records() {
        let line = r#"{"type":"assistant","timestamp":"2026-11-18T12:00:00Z","message":{"model":"<synthetic>","usage":{"input_tokens":10,"output_tokens":10}}}"#;
        assert!(parse_claude_line(line, None).is_empty());
    }
}
