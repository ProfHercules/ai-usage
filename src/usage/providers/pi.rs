use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::usage::format::{normalize_project_path, parse_timestamp_str_ms, token_count_f64};
use crate::usage::transcript::expand_home_path;
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

pub const PI_MARKERS: &[&str] = &["\"usage\"", "\"session\""];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PiScanState {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

pub fn resolve_pi_dirs(home: &Path) -> Vec<PathBuf> {
    if let Ok(session_dir) = std::env::var("PI_CODING_AGENT_SESSION_DIR") {
        let trimmed = session_dir.trim();
        if !trimmed.is_empty() {
            return vec![expand_home_path(trimmed, home)];
        }
    }
    let agent_dir = std::env::var("PI_CODING_AGENT_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| expand_home_path(&s, home))
        .unwrap_or_else(|| home.join(".pi").join("agent"));
    vec![agent_dir.join("sessions")]
}

#[derive(Deserialize)]
struct PiRawLine<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    provider: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<PiRawUsage>,
    #[serde(default, borrow)]
    message: Option<PiRawMessage<'a>>,
}

#[derive(Deserialize)]
struct PiRawMessage<'a> {
    #[serde(default, borrow)]
    role: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    provider: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(rename = "responseModel", default, borrow)]
    response_model: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<PiRawUsage>,
}

#[derive(Deserialize)]
struct PiRawUsage {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(rename = "cacheRead", default)]
    cache_read: Option<f64>,
    #[serde(rename = "cacheWrite", default)]
    cache_write: Option<f64>,
    #[serde(default)]
    reasoning: Option<f64>,
    #[serde(default)]
    cost: Option<PiRawCost>,
}

#[derive(Deserialize)]
struct PiRawCost {
    #[serde(default)]
    total: Option<f64>,
}

pub fn parse_pi_line(line: &str, state: &mut PiScanState) -> Vec<UsageRecord> {
    let Ok(entry) = serde_json::from_str::<PiRawLine<'_>>(line) else {
        return Vec::new();
    };
    let kind = entry.kind.as_deref().unwrap_or("");
    if kind == "session" {
        if let Some(id) = entry.id.as_deref().filter(|s| !s.is_empty()) {
            state.session_id = id.to_string();
        }
        if let Some(proj) = entry.cwd.as_deref().and_then(normalize_project_path) {
            state.cwd = Some(proj);
        }
        return Vec::new();
    }

    let Some(entry_id) = entry.id.as_deref().filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Some(ts_str) = entry.timestamp.as_deref() else {
        return Vec::new();
    };
    let Some(timestamp_ms) = parse_timestamp_str_ms(ts_str) else {
        return Vec::new();
    };

    let (usage, provider_opt, rate_model) = match kind {
        "message" => {
            let Some(msg) = entry.message else {
                return Vec::new();
            };
            let role = msg.role.as_deref().unwrap_or("");
            if role != "assistant" && role != "toolResult" {
                return Vec::new();
            }
            let rm = msg
                .response_model
                .as_deref()
                .or(msg.model.as_deref())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            (
                msg.usage,
                msg.provider
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                rm,
            )
        }
        "usage" | "compaction" | "branch_summary" => (
            entry.usage,
            entry
                .provider
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            entry
                .model
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        ),
        _ => return Vec::new(),
    };

    let Some(usage) = usage else {
        return Vec::new();
    };

    let model = match (provider_opt.as_deref(), rate_model.as_deref()) {
        (Some(prov), Some(rm)) => format!("{prov}/{rm}"),
        (None, Some(rm)) => rm.to_string(),
        _ => "Tools/summaries".to_string(),
    };

    let output_tokens = token_count_f64(usage.output);
    let totals = UsageTokenTotals {
        uncached_input_tokens: token_count_f64(usage.input),
        cached_input_tokens: token_count_f64(usage.cache_read),
        cache_creation_tokens: token_count_f64(usage.cache_write),
        output_tokens,
        reasoning_tokens: output_tokens.min(token_count_f64(usage.reasoning)),
    };

    let reported_cost_usd = usage
        .cost
        .and_then(|c| c.total)
        .filter(|&c| c.is_finite() && c > 0.0);

    if totals.total_tokens() == 0 && reported_cost_usd.is_none() {
        return Vec::new();
    }

    let dedupe_key = Some(format!("pi:{entry_id}:{ts_str}:{model}").into());
    vec![UsageRecord {
        provider: UsageProviderKind::Pi,
        timestamp_ms,
        model: model.into(),
        rate_model: rate_model.map(Into::into),
        session_id: state.session_id.as_str().into(),
        project: state.cwd.as_deref().map(Into::into),
        totals,
        cache_creation_1h_tokens: 0,
        reported_cost_usd,
        speed: UsageSpeed::Standard,
        dedupe_key,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_session_cwd_and_assistant_message() {
        let mut st = PiScanState::default();
        assert!(
            parse_pi_line(
                r#"{"type":"session","id":"pi-sess-1","cwd":"/Users/alice/dev/pi-proj"}"#,
                &mut st
            )
            .is_empty()
        );
        let recs = parse_pi_line(
            r#"{"type":"message","id":"e1","timestamp":"2026-11-18T12:00:00Z","message":{"role":"assistant","provider":"anthropic","model":"claude-sonnet-4-6","usage":{"input":100,"output":50,"cacheRead":900,"cacheWrite":200,"cost":{"total":0.012}}}}"#,
            &mut st,
        );
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].session_id.as_ref(), "pi-sess-1");
        assert_eq!(recs[0].project.as_deref(), Some("/Users/alice/dev/pi-proj"));
        assert_eq!(recs[0].model.as_ref(), "anthropic/claude-sonnet-4-6");
        assert_eq!(recs[0].rate_model.as_deref(), Some("claude-sonnet-4-6"));
        assert!((recs[0].reported_cost_usd.unwrap() - 0.012).abs() < 1e-9);

        let no_prov = parse_pi_line(
            r#"{"type":"usage","id":"e2","timestamp":"2026-11-18T12:01:00Z","model":"gpt-5.3-codex","usage":{"input":50,"output":25}}"#,
            &mut st,
        );
        assert_eq!(no_prov.len(), 1);
        assert_eq!(no_prov[0].model.as_ref(), "gpt-5.3-codex");
    }
}
