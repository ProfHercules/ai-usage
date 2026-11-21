use chrono::{NaiveDate, TimeZone, Utc};
use serde_json::json;

use super::format::make_window;
use super::pricing::RateTable;
use super::types::{
    ChartResolution, ProviderSourceState, ProviderSourceStatus, UsageProviderKind, UsageRecord,
    UsageSpeed, UsageTokenTotals, UsageWindow, WindowPreset,
};

pub fn demo_rates() -> RateTable {
    let doc = json!({
        "claude-opus-5-5": {
            "input_cost_per_token": 0.000005,
            "output_cost_per_token": 0.000025,
            "cache_read_input_token_cost": 0.0000005,
            "cache_creation_input_token_cost": 0.00000625,
            "provider_specific_entry": { "fast": 2.0 }
        },
        "claude-fable-5-2": {
            "input_cost_per_token": 0.000005,
            "output_cost_per_token": 0.000025,
            "cache_read_input_token_cost": 0.0000005,
            "cache_creation_input_token_cost": 0.00000625
        },
        "claude-sonnet-5-5": {
            "input_cost_per_token": 0.000003,
            "output_cost_per_token": 0.000015,
            "cache_read_input_token_cost": 0.0000003,
            "cache_creation_input_token_cost": 0.00000375
        },
        "claude-haiku-4-5": {
            "input_cost_per_token": 0.000001,
            "output_cost_per_token": 0.000005,
            "cache_read_input_token_cost": 0.0000001,
            "cache_creation_input_token_cost": 0.00000125
        },
        "gemini-4-neon": {
            "input_cost_per_token": 0.0000025,
            "output_cost_per_token": 0.000015,
            "cache_read_input_token_cost": 0.00000025,
            "cache_creation_input_token_cost": 0.0000025
        },
        "gemini-3.5-flash": {
            "input_cost_per_token": 0.0000003,
            "output_cost_per_token": 0.0000025,
            "cache_read_input_token_cost": 0.00000003,
            "cache_creation_input_token_cost": 0.0000003
        },
        "gpt-6.2-astra": {
            "input_cost_per_token": 0.00000125,
            "output_cost_per_token": 0.000010,
            "cache_read_input_token_cost": 0.000000125,
            "cache_creation_input_token_cost": 0.00000125
        },
        "gpt-6-astra": {
            "input_cost_per_token": 0.0000015,
            "output_cost_per_token": 0.000012,
            "cache_read_input_token_cost": 0.00000015,
            "cache_creation_input_token_cost": 0.0000015
        }
    });
    RateTable::parse_litellm_json(&doc).merge_fallback(RateTable::built_in_fallback())
}

/// Deterministic demo dataset for `--scene demo*` visual verification.
pub fn demo_window() -> UsageWindow {
    UsageWindow {
        preset: WindowPreset::Days7,
        resolution: ChartResolution::Day,
        since_day: "2026-11-14".to_string(),
        until_day: "2026-11-20".to_string(),
        since_time_ms: None,
        until_time_ms: None,
    }
}

pub fn demo_6m_window() -> UsageWindow {
    let now_ms = Utc
        .from_utc_datetime(
            &NaiveDate::from_ymd_opt(2026, 11, 20)
                .expect("valid date")
                .and_hms_opt(18, 0, 0)
                .expect("valid time"),
        )
        .timestamp_millis();
    make_window(WindowPreset::Months6, now_ms, None, None, None)
}

fn demo_project_for(provider: UsageProviderKind, session_idx: usize) -> Option<String> {
    let path = match provider {
        UsageProviderKind::Claude => match session_idx % 10 {
            0..=4 => "/Users/demo/dev/ai_usage",
            5..=7 => "/Users/demo/dev/t3code",
            8 => "/Users/demo/work/billing-engine",
            _ => "/Users/demo/dev/rune-labs",
        },
        UsageProviderKind::Antigravity => match session_idx % 4 {
            0 => "/Users/demo/dev/ai_usage",
            1 | 2 => "/Users/demo/dev/rune-labs",
            _ => "/Users/demo/dev/t3code",
        },
        UsageProviderKind::Codex => match session_idx % 3 {
            0 => "/Users/demo/dev/t3code",
            1 => "/Users/demo/work/billing-engine",
            _ => "/Users/demo/dev/ai_usage",
        },
        _ => "/Users/demo/dev/ai_usage",
    };
    Some(path.to_string())
}

pub fn demo_records() -> Vec<UsageRecord> {
    let days = [
        "2026-11-14",
        "2026-11-15",
        "2026-11-16",
        "2026-11-17",
        "2026-11-18",
        "2026-11-19",
        "2026-11-20",
    ];
    let day_ts = |idx: usize| -> i64 {
        let d = NaiveDate::parse_from_str(days[idx], "%Y-%m-%d").expect("valid demo date");
        Utc.from_utc_datetime(&d.and_hms_opt(12, 0, 0).expect("noon"))
            .timestamp_millis()
    };

    // Seven-day curve profile with one steep peak.
    let claude_weights: [f64; 7] = [0.80, 1.00, 2.60, 1.60, 3.00, 4.20, 1.40];
    let claude_w_sum: f64 = claude_weights.iter().sum();

    let mut records = Vec::new();

    // Helper to split a model's total across 7 days and N sessions
    let mut emit_model = |provider: UsageProviderKind,
                          model: &str,
                          total_cost: f64,
                          uncached: u64,
                          cached: u64,
                          cache_write: u64,
                          output: u64,
                          sessions_count: usize,
                          session_prefix: &str,
                          weights: &[f64; 7],
                          fast_fraction: f64| {
        let w_sum: f64 = weights.iter().sum();
        let mut emitted_sessions = 0usize;
        for (di, &w) in weights.iter().enumerate() {
            let frac = w / w_sum;
            let day_sessions = if di == 6 {
                sessions_count.saturating_sub(emitted_sessions).max(1)
            } else {
                ((sessions_count as f64 * frac).round() as usize).max(1)
            };
            let day_sessions =
                day_sessions.min(sessions_count.saturating_sub(emitted_sessions).max(1));

            let day_cost = total_cost * frac;
            let day_u = (uncached as f64 * frac).round() as u64;
            let day_cr = (cached as f64 * frac).round() as u64;
            let day_cw = (cache_write as f64 * frac).round() as u64;
            let day_out = (output as f64 * frac).round() as u64;

            for si in 0..day_sessions {
                let s_idx = (emitted_sessions + si).min(sessions_count - 1);
                let sf = 1.0 / day_sessions as f64;
                let speed = if fast_fraction > 0.0 && si == 0 && di % 2 == 0 {
                    UsageSpeed::Fast
                } else {
                    UsageSpeed::Standard
                };
                records.push(UsageRecord {
                    provider,
                    timestamp_ms: day_ts(di) + (si as i64) * 60_000,
                    model: model.to_string(),
                    rate_model: None,
                    session_id: format!("{session_prefix}-{s_idx}"),
                    project: demo_project_for(provider, s_idx),
                    totals: UsageTokenTotals {
                        uncached_input_tokens: (day_u as f64 * sf).round() as u64,
                        cached_input_tokens: (day_cr as f64 * sf).round() as u64,
                        cache_creation_tokens: (day_cw as f64 * sf).round() as u64,
                        output_tokens: (day_out as f64 * sf).round() as u64,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: Some(day_cost * sf),
                    speed,
                    dedupe_key: None,
                });
            }
            emitted_sessions = (emitted_sessions + day_sessions).min(sessions_count);
        }
    };

    // Claude Code (40 sessions total, sharing session pool claude-0..39)
    let _ = claude_w_sum;
    emit_model(
        UsageProviderKind::Claude,
        "claude-opus-5-5",
        2_480.00,
        80_000_000,
        7_400_000_000,
        130_000_000,
        30_000_000,
        40,
        "claude",
        &claude_weights,
        0.15,
    );
    emit_model(
        UsageProviderKind::Claude,
        "claude-fable-5-2",
        1_650.00,
        24_000_000,
        1_800_000_000,
        34_000_000,
        10_000_000,
        20,
        "claude",
        &[0.15, 0.18, 0.50, 0.30, 0.58, 0.80, 0.26],
        0.0,
    );
    emit_model(
        UsageProviderKind::Claude,
        "claude-sonnet-5-5",
        96.00,
        3_000_000,
        140_000_000,
        4_000_000,
        1_500_000,
        12,
        "claude",
        &[0.05, 0.08, 0.18, 0.12, 0.25, 0.30, 0.10],
        0.0,
    );
    emit_model(
        UsageProviderKind::Claude,
        "claude-haiku-4-5",
        18.00,
        1_000_000,
        30_000_000,
        1_000_000,
        500_000,
        6,
        "claude",
        &[0.05, 0.05, 0.08, 0.06, 0.10, 0.12, 0.05],
        0.0,
    );

    // Antigravity (60 sessions total)
    emit_model(
        UsageProviderKind::Antigravity,
        "gemini-4-neon",
        120.00,
        6_000_000,
        150_000_000,
        2_000_000,
        1_500_000,
        60,
        "ag",
        &[0.02, 0.04, 0.08, 0.12, 0.18, 0.24, 0.22],
        0.0,
    );
    emit_model(
        UsageProviderKind::Antigravity,
        "gemini-3.5-flash",
        8.00,
        1_000_000,
        12_000_000,
        200_000,
        300_000,
        12,
        "ag",
        &[0.02, 0.02, 0.04, 0.05, 0.06, 0.08, 0.07],
        0.0,
    );

    // Codex (50 sessions total)
    emit_model(
        UsageProviderKind::Codex,
        "gpt-6.2-astra",
        64.00,
        2_000_000,
        90_000_000,
        0,
        1_000_000,
        50,
        "codex",
        &[0.01, 0.02, 0.04, 0.06, 0.28, 0.14, 0.08],
        0.0,
    );
    emit_model(
        UsageProviderKind::Codex,
        "gpt-6-astra",
        72.00,
        1_000_000,
        40_000_000,
        0,
        500_000,
        20,
        "codex",
        &[0.01, 0.01, 0.03, 0.04, 0.18, 0.09, 0.05],
        0.0,
    );

    records
}

pub fn demo_6m_records() -> Vec<UsageRecord> {
    let mut records = demo_records();
    let end_date = NaiveDate::from_ymd_opt(2026, 11, 13).expect("valid date");
    for week in 0..25i64 {
        let d = end_date - chrono::Duration::days(week * 7 + 2);
        let ts = Utc
            .from_utc_datetime(&d.and_hms_opt(14, 0, 0).expect("valid time"))
            .timestamp_millis();
        let wave = 0.65 + 0.55 * ((week as f64) * 0.45).sin().abs();
        records.push(UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: ts,
            model: "claude-opus-5-5".to_string(),
            rate_model: None,
            session_id: format!("claude-hist-{week}"),
            project: demo_project_for(UsageProviderKind::Claude, week as usize),
            totals: UsageTokenTotals {
                uncached_input_tokens: (12_000_000.0 * wave) as u64,
                cached_input_tokens: (920_000_000.0 * wave) as u64,
                cache_creation_tokens: (22_000_000.0 * wave) as u64,
                output_tokens: (5_200_000.0 * wave) as u64,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(610.0 * wave),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        });
        records.push(UsageRecord {
            provider: UsageProviderKind::Antigravity,
            timestamp_ms: ts + 3_600_000,
            model: "gemini-4-neon".to_string(),
            rate_model: None,
            session_id: format!("ag-hist-{week}"),
            project: demo_project_for(UsageProviderKind::Antigravity, week as usize),
            totals: UsageTokenTotals {
                uncached_input_tokens: (1_800_000.0 * wave) as u64,
                cached_input_tokens: (64_000_000.0 * wave) as u64,
                cache_creation_tokens: 800_000,
                output_tokens: 750_000,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: Some(42.0 * wave),
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        });
    }
    records
}

pub fn demo_statuses() -> Vec<ProviderSourceStatus> {
    vec![
        ProviderSourceStatus {
            provider: UsageProviderKind::Claude,
            state: ProviderSourceState::Ok,
            files_scanned: 40,
            malformed_records: 0,
            message: None,
        },
        ProviderSourceStatus {
            provider: UsageProviderKind::Antigravity,
            state: ProviderSourceState::Ok,
            files_scanned: 60,
            malformed_records: 0,
            message: None,
        },
        ProviderSourceStatus {
            provider: UsageProviderKind::Codex,
            state: ProviderSourceState::Ok,
            files_scanned: 50,
            malformed_records: 0,
            message: None,
        },
    ]
}
