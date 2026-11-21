use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::usage::format::{
    normalize_project_path, parse_timestamp_str_or_num_ms, token_count_f64, validate_timestamp_ms,
};
use crate::usage::transcript::expand_home_path;
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

pub const GROK_MARKERS: &[&str] = &["\"turn_completed\""];
const GROK_COST_USD_TICKS_PER_DOLLAR: f64 = 10_000_000_000.0;

pub fn resolve_grok_dirs(home: &Path) -> Vec<PathBuf> {
    let base = std::env::var("GROK_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| expand_home_path(&s, home))
        .unwrap_or_else(|| home.join(".grok"));
    vec![base.join("sessions")]
}

#[derive(Deserialize)]
struct GrokRawLine<'a> {
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(default, borrow)]
    params: Option<GrokRawParams<'a>>,
}

#[derive(Deserialize)]
struct GrokRawParams<'a> {
    #[serde(rename = "sessionId", default, borrow)]
    session_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    _meta: Option<GrokRawMeta<'a>>,
    #[serde(default, borrow)]
    update: Option<GrokRawUpdate<'a>>,
}

#[derive(Deserialize)]
struct GrokRawMeta<'a> {
    #[serde(rename = "agentTimestampMs", default)]
    agent_timestamp_ms: Option<f64>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct GrokRawUpdate<'a> {
    #[serde(rename = "sessionUpdate", default, borrow)]
    session_update: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    prompt_id: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<GrokRawUsage>,
}

#[derive(Deserialize)]
struct GrokRawTotals {
    #[serde(rename = "inputTokens", default)]
    input_tokens: Option<f64>,
    #[serde(rename = "outputTokens", default)]
    output_tokens: Option<f64>,
    #[serde(rename = "cachedReadTokens", default)]
    cached_read_tokens: Option<f64>,
    #[serde(rename = "cacheCreationTokens", default)]
    cache_creation_tokens: Option<f64>,
    #[serde(rename = "reasoningTokens", default)]
    reasoning_tokens: Option<f64>,
    #[serde(rename = "costUsdTicks", default)]
    cost_usd_ticks: Option<f64>,
}

#[derive(Deserialize)]
struct GrokRawUsage {
    #[serde(rename = "inputTokens", default)]
    input_tokens: Option<f64>,
    #[serde(rename = "outputTokens", default)]
    output_tokens: Option<f64>,
    #[serde(rename = "cachedReadTokens", default)]
    cached_read_tokens: Option<f64>,
    #[serde(rename = "cacheCreationTokens", default)]
    cache_creation_tokens: Option<f64>,
    #[serde(rename = "reasoningTokens", default)]
    reasoning_tokens: Option<f64>,
    #[serde(rename = "costUsdTicks", default)]
    cost_usd_ticks: Option<f64>,
    #[serde(rename = "modelUsage", default)]
    model_usage: Option<HashMap<String, GrokRawTotals>>,
}

fn ticks_to_usd(ticks: Option<f64>) -> Option<f64> {
    ticks
        .filter(|t| t.is_finite() && *t >= 0.0)
        .map(|t| t / GROK_COST_USD_TICKS_PER_DOLLAR)
}

fn to_usage_totals(raw: &GrokRawTotals) -> UsageTokenTotals {
    let input = token_count_f64(raw.input_tokens);
    let cached = token_count_f64(raw.cached_read_tokens);
    let creation = token_count_f64(raw.cache_creation_tokens);
    let uncached = input.saturating_sub(cached).saturating_sub(creation);
    let output = token_count_f64(raw.output_tokens);
    UsageTokenTotals {
        uncached_input_tokens: uncached,
        cached_input_tokens: cached,
        cache_creation_tokens: creation,
        output_tokens: output,
        reasoning_tokens: output.min(token_count_f64(raw.reasoning_tokens)),
    }
}

pub fn parse_grok_line(line: &str) -> Vec<UsageRecord> {
    let Ok(parsed) = serde_json::from_str::<GrokRawLine<'_>>(line) else {
        return Vec::new();
    };
    let Some(params) = parsed.params else {
        return Vec::new();
    };
    let Some(update) = params.update else {
        return Vec::new();
    };
    if update.session_update.as_deref() != Some("turn_completed") {
        return Vec::new();
    }
    let Some(usage) = update.usage else {
        return Vec::new();
    };

    let session_id = params.session_id.as_deref().unwrap_or("").to_string();
    let prompt_id = update.prompt_id.as_deref();
    let project = params
        ._meta
        .as_ref()
        .and_then(|m| m.cwd.as_deref())
        .or(params.cwd.as_deref())
        .and_then(normalize_project_path);

    let timestamp_ms = params
        ._meta
        .and_then(|m| m.agent_timestamp_ms)
        .filter(|v| v.is_finite() && *v > 0.0)
        .and_then(|v| validate_timestamp_ms(v.trunc() as i64))
        .or_else(|| {
            parsed
                .timestamp
                .as_ref()
                .and_then(parse_timestamp_str_or_num_ms)
        });
    let Some(timestamp_ms) = timestamp_ms else {
        return Vec::new();
    };

    let top_level = GrokRawTotals {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cached_read_tokens: usage.cached_read_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        cost_usd_ticks: usage.cost_usd_ticks,
    };

    let mut model_entries: Vec<(String, GrokRawTotals)> = usage
        .model_usage
        .unwrap_or_default()
        .into_iter()
        .filter(|(m, _)| !m.is_empty())
        .collect();
    model_entries.sort_by(|a, b| a.0.cmp(&b.0));

    if model_entries.is_empty() {
        let totals = to_usage_totals(&top_level);
        if totals.total_tokens() == 0 {
            return Vec::new();
        }
        return vec![UsageRecord {
            provider: UsageProviderKind::Grok,
            timestamp_ms,
            model: "grok".into(),
            rate_model: None,
            session_id: session_id.as_str().into(),
            project: project.map(Into::into),
            totals,
            cache_creation_1h_tokens: 0,
            reported_cost_usd: ticks_to_usd(top_level.cost_usd_ticks),
            speed: UsageSpeed::Standard,
            dedupe_key: prompt_id.map(|p| format!("{session_id}:{p}:{timestamp_ms}:grok").into()),
        }];
    }

    let top_level_cost = ticks_to_usd(top_level.cost_usd_ticks);
    let mut used_ticked_cost = 0.0;
    let mut unticked_tokens = 0u64;
    for (_, entry) in &model_entries {
        let toks = to_usage_totals(entry).total_tokens();
        if toks == 0 {
            continue;
        }
        if let Some(usd) = ticks_to_usd(entry.cost_usd_ticks) {
            used_ticked_cost += usd;
        } else {
            unticked_tokens = unticked_tokens.saturating_add(toks);
        }
    }
    let remaining_cost = top_level_cost.map(|c| (c - used_ticked_cost).max(0.0));

    let session_arc: std::sync::Arc<str> = session_id.as_str().into();
    let project_arc: Option<std::sync::Arc<str>> = project.map(Into::into);
    let mut results = Vec::new();
    for (model, entry) in model_entries {
        let totals = to_usage_totals(&entry);
        let toks = totals.total_tokens();
        if toks == 0 {
            continue;
        }
        let mut reported_cost_usd = ticks_to_usd(entry.cost_usd_ticks);
        if reported_cost_usd.is_none()
            && let Some(rem) = remaining_cost
            && unticked_tokens > 0
        {
            reported_cost_usd = Some(rem * (toks as f64 / unticked_tokens as f64));
        }
        let dedupe_key =
            prompt_id.map(|p| format!("{session_id}:{p}:{timestamp_ms}:{model}").into());
        results.push(UsageRecord {
            provider: UsageProviderKind::Grok,
            timestamp_ms,
            model: model.into(),
            rate_model: None,
            session_id: session_arc.clone(),
            project: project_arc.clone(),
            totals,
            cache_creation_1h_tokens: 0,
            reported_cost_usd,
            speed: UsageSpeed::Standard,
            dedupe_key,
        });
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_grok_turn_completed_with_model_usage_and_ticks() {
        let line = r#"{
            "timestamp": 1795000000,
            "params": {
                "sessionId": "g-1",
                "_meta": { "agentTimestampMs": 1795000000123, "cwd": "/Users/alice/dev/grok-app" },
                "update": {
                    "sessionUpdate": "turn_completed",
                    "prompt_id": "p-1",
                    "usage": {
                        "inputTokens": 2000,
                        "cachedReadTokens": 1500,
                        "outputTokens": 400,
                        "costUsdTicks": 500000000,
                        "modelUsage": {
                            "grok-4": {
                                "inputTokens": 2000,
                                "cachedReadTokens": 1500,
                                "outputTokens": 400,
                                "costUsdTicks": 500000000
                            }
                        }
                    }
                }
            }
        }"#;
        let recs = parse_grok_line(line);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].model.as_ref(), "grok-4");
        assert_eq!(
            recs[0].project.as_deref(),
            Some("/Users/alice/dev/grok-app")
        );
        assert_eq!(recs[0].totals.uncached_input_tokens, 500);
        assert_eq!(recs[0].totals.cached_input_tokens, 1500);
        assert!((recs[0].reported_cost_usd.unwrap() - 0.05).abs() < 1e-9);
    }
}
