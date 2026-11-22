use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::usage::format::{normalize_project_path, parse_timestamp_str_or_num_ms};
use crate::usage::transcript::expand_home_path;
use crate::usage::types::{UsageProviderKind, UsageRecord, UsageSpeed, UsageTokenTotals};

pub const CODEX_MARKERS: &[&str] = &[
    "\"token_count\"",
    "\"token_usage_record\"",
    "\"turn_context\"",
    "\"thread_settings_applied\"",
    "\"session_meta\"",
];

const FORK_COPY_MAX_GAP_MS: i64 = 200;
const FORK_COPY_BURST_STEP_MS: i64 = 200;
const FORK_COPY_MAX_TOTAL_MS: i64 = 30_000;
const MAX_SEEN_RESTART_SIGNATURES: usize = 64;
const MAX_CODEX_META_BYTES: usize = 512;
const MAX_CODEX_PATH_BYTES: usize = 4096;

fn bounded_meta(val: Option<&str>, max_bytes: usize) -> Option<&str> {
    val.filter(|s| !s.is_empty() && s.len() <= max_bytes)
}

mod arc_str_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(val: &Arc<str>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(val)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
        let s = String::deserialize(d)?;
        Ok(Arc::from(s))
    }
}

mod opt_arc_str_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(val: &Option<Arc<str>>, s: S) -> Result<S::Ok, S::Error> {
        match val {
            Some(v) => s.serialize_some(v.as_ref()),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Arc<str>>, D::Error> {
        let opt = Option::<String>::deserialize(d)?;
        Ok(opt.map(Arc::from))
    }
}

pub fn resolve_codex_dirs(home: &Path) -> Vec<PathBuf> {
    let codex_env = std::env::var("CODEX_HOME").ok();
    let t3_env = std::env::var("T3CODE_HOME").ok();
    resolve_codex_dirs_with(home, codex_env.as_deref(), t3_env.as_deref())
}

fn resolve_codex_dirs_with(
    home: &Path,
    codex_home_env: Option<&str>,
    t3_home_env: Option<&str>,
) -> Vec<PathBuf> {
    let base = codex_home_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| expand_home_path(s, home))
        .unwrap_or_else(|| home.join(".codex"));

    let mut raw_dirs = vec![base.join("sessions")];
    let archived = base.join("archived_sessions");
    if archived.is_dir() {
        raw_dirs.push(archived);
    }
    let mut t3_bases = Vec::new();
    if let Some(val) = t3_home_env {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            t3_bases.push(expand_home_path(trimmed, home));
        }
    }
    t3_bases.push(home.join(".t3"));
    for t3_base in t3_bases {
        for state_name in ["userdata", "dev"] {
            let managed = t3_base.join(state_name).join("providers").join("codex");
            let Ok(entries) = fs::read_dir(&managed) else {
                continue;
            };
            let mut extra: Vec<PathBuf> = Vec::new();
            for entry in entries.flatten() {
                for sub in ["sessions", "archived_sessions"] {
                    let dir = entry.path().join(sub);
                    if dir.is_dir() {
                        extra.push(dir);
                    }
                }
            }
            extra.sort();
            raw_dirs.extend(extra);
        }
    }

    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for dir in raw_dirs {
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        if seen.insert(canonical.clone()) {
            dirs.push(canonical);
        }
    }
    dirs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexTokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
}

impl CodexTokenUsage {
    fn is_valid(&self) -> bool {
        let Some(cache_sum) = self
            .cached_input_tokens
            .checked_add(self.cache_write_input_tokens)
        else {
            return false;
        };
        let Some(io_sum) = self.input_tokens.checked_add(self.output_tokens) else {
            return false;
        };
        cache_sum <= self.input_tokens
            && self.reasoning_output_tokens <= self.output_tokens
            && self.total_tokens == io_sum
    }

    fn checked_sub(&self, other: &Self) -> Option<Self> {
        let diff = Self {
            input_tokens: self.input_tokens.checked_sub(other.input_tokens)?,
            cached_input_tokens: self
                .cached_input_tokens
                .checked_sub(other.cached_input_tokens)?,
            cache_write_input_tokens: self
                .cache_write_input_tokens
                .checked_sub(other.cache_write_input_tokens)?,
            output_tokens: self.output_tokens.checked_sub(other.output_tokens)?,
            reasoning_output_tokens: self
                .reasoning_output_tokens
                .checked_sub(other.reasoning_output_tokens)?,
            total_tokens: self.total_tokens.checked_sub(other.total_tokens)?,
        };
        diff.is_valid().then_some(diff)
    }

    fn checked_add(&self, other: &Self) -> Option<Self> {
        let sum = Self {
            input_tokens: self.input_tokens.checked_add(other.input_tokens)?,
            cached_input_tokens: self
                .cached_input_tokens
                .checked_add(other.cached_input_tokens)?,
            cache_write_input_tokens: self
                .cache_write_input_tokens
                .checked_add(other.cache_write_input_tokens)?,
            output_tokens: self.output_tokens.checked_add(other.output_tokens)?,
            reasoning_output_tokens: self
                .reasoning_output_tokens
                .checked_add(other.reasoning_output_tokens)?,
            total_tokens: self.total_tokens.checked_add(other.total_tokens)?,
        };
        sum.is_valid().then_some(sum)
    }

    fn any_less_than(&self, other: &Self) -> bool {
        self.input_tokens < other.input_tokens
            || self.cached_input_tokens < other.cached_input_tokens
            || self.cache_write_input_tokens < other.cache_write_input_tokens
            || self.output_tokens < other.output_tokens
            || self.reasoning_output_tokens < other.reasoning_output_tokens
            || self.total_tokens < other.total_tokens
    }

    fn signature(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}",
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.output_tokens,
            self.reasoning_output_tokens,
            self.total_tokens
        )
    }
}

fn read_nonneg_int(val: Option<&Value>) -> Option<u64> {
    const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;
    let v = val?;
    if let Some(u) = v.as_u64() {
        Some(u)
    } else if let Some(f) = v.as_f64() {
        if f.is_finite() && (0.0..MAX_EXACT_F64_INT).contains(&f) && f.fract() == 0.0 {
            Some(f as u64)
        } else {
            None
        }
    } else {
        None
    }
}

fn read_codex_token_usage(value: Option<&Value>) -> Option<CodexTokenUsage> {
    let raw = value?.as_object()?;
    let input_tokens = read_nonneg_int(raw.get("input_tokens"))?;
    let output_tokens = read_nonneg_int(raw.get("output_tokens"))?;
    let cached_input_tokens = match raw.get("cached_input_tokens") {
        None => 0,
        Some(v) => read_nonneg_int(Some(v))?,
    };
    let cache_write_input_tokens = match raw.get("cache_write_input_tokens") {
        None => 0,
        Some(v) => read_nonneg_int(Some(v))?,
    };
    let reasoning_output_tokens = match raw.get("reasoning_output_tokens") {
        None => 0,
        Some(v) => read_nonneg_int(Some(v))?,
    };
    let total_tokens = match raw.get("total_tokens") {
        None => input_tokens.checked_add(output_tokens)?,
        Some(v) => read_nonneg_int(Some(v))?,
    };
    let usage = CodexTokenUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_input_tokens,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
    };
    usage.is_valid().then_some(usage)
}

#[derive(Deserialize)]
struct CodexRawLine<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default, borrow)]
    payload: Option<CodexRawPayload<'a>>,
}

#[derive(Deserialize)]
struct CodexRawPayload<'a> {
    #[serde(rename = "type", default, borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    session_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    response_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    forked_from_id: Option<Cow<'a, str>>,
    #[serde(default)]
    source: Option<Value>,
    #[serde(default, borrow)]
    thread_settings: Option<CodexRawThreadSettings<'a>>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    info: Option<CodexRawInfo>,
}

#[derive(Deserialize)]
struct CodexRawThreadSettings<'a> {
    #[serde(default, borrow)]
    service_tier: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct CodexRawInfo {
    #[serde(default)]
    last_token_usage: Option<Value>,
    #[serde(default)]
    total_token_usage: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexUnreportedRequest {
    pub timestamp_ms: i64,
    #[serde(with = "arc_str_serde")]
    pub model: Arc<str>,
    pub speed: UsageSpeed,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_arc_str_serde"
    )]
    pub cwd: Option<Arc<str>>,
    pub usage: CodexTokenUsage,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexScanState {
    pub model: String,
    pub speed: UsageSpeed,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub last_usage_signature: Option<String>,
    pub last_cumulative_usage: Option<CodexTokenUsage>,
    pub sequence_start_signature: Option<String>,
    pub latest_cumulative_at_ms: Option<i64>,
    #[serde(default)]
    pub unreported_requests: std::collections::VecDeque<CodexUnreportedRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_unreported_usage: Option<CodexTokenUsage>,
    pub request_ledger_active: bool,
    pub malformed_records: u64,
    pub saw_session_meta: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub suppressing_fork_copies: bool,
    pub fork_copy_anchor_ms: i64,
    #[serde(default)]
    pub fork_copy_last_ts_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_copied_usage: Option<CodexTokenUsage>,
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    pub seen_response_ids: std::collections::VecDeque<String>,
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    pub seen_restart_signatures: std::collections::VecDeque<String>,
}

const MAX_SEEN_RESPONSE_IDS: usize = 512;
const MAX_UNREPORTED_REQUESTS: usize = 512;

fn record_seen_restart_signature(state: &mut CodexScanState, sig: String) {
    if !state.seen_restart_signatures.iter().any(|s| s == &sig) {
        if state.seen_restart_signatures.len() >= MAX_SEEN_RESTART_SIGNATURES {
            state.seen_restart_signatures.pop_front();
        }
        state.seen_restart_signatures.push_back(sig.clone());
    }
    state.sequence_start_signature = Some(sig);
}

fn has_seen_restart_signature(state: &CodexScanState, sig: &str) -> bool {
    state.sequence_start_signature.as_deref() == Some(sig)
        || state.seen_restart_signatures.iter().any(|s| s == sig)
}

fn record_seen_response_id(state: &mut CodexScanState, id: &str) -> bool {
    if state
        .seen_response_ids
        .iter()
        .any(|existing| existing == id)
    {
        return false;
    }
    if state.seen_response_ids.len() >= MAX_SEEN_RESPONSE_IDS {
        state.seen_response_ids.pop_front();
    }
    state.seen_response_ids.push_back(id.to_string());
    true
}

fn date_baseline(state: &mut CodexScanState, timestamp_ms: i64) {
    state.latest_cumulative_at_ms = Some(
        state
            .latest_cumulative_at_ms
            .map_or(timestamp_ms, |prev| prev.max(timestamp_ms)),
    );
}

fn rebase_usage(state: &mut CodexScanState, cumulative: CodexTokenUsage, timestamp_ms: i64) {
    state.last_cumulative_usage = Some(cumulative);
    date_baseline(state, timestamp_ms);
    state.unreported_requests.clear();
    state.emitted_unreported_usage = None;
    state.fork_copied_usage = None;
    if cumulative.input_tokens == 0 && cumulative.output_tokens == 0 {
        state.sequence_start_signature = None;
    }
}

fn advance_usage(
    previous: Option<CodexTokenUsage>,
    last: CodexTokenUsage,
) -> Option<CodexTokenUsage> {
    match previous {
        None => Some(last),
        Some(prev) => prev.checked_add(&last),
    }
}

fn forked_parent_session_id<'a>(payload: &'a CodexRawPayload<'a>) -> Option<&'a str> {
    if let Some(id) = payload.forked_from_id.as_deref().filter(|s| !s.is_empty()) {
        return Some(id);
    }
    payload
        .source
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|s| s.get("subagent"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("thread_spawn"))
        .and_then(Value::as_object)
        .and_then(|s| s.get("parent_thread_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn in_fork_copy_window(state: &CodexScanState, timestamp_ms: i64) -> bool {
    let from_meta = timestamp_ms.saturating_sub(state.fork_copy_anchor_ms);
    let last = state.fork_copy_last_ts_ms.max(state.fork_copy_anchor_ms);
    let from_last = timestamp_ms.saturating_sub(last);
    from_meta < FORK_COPY_MAX_GAP_MS
        || (from_meta < FORK_COPY_MAX_TOTAL_MS && from_last <= FORK_COPY_BURST_STEP_MS)
}

fn is_fork_copy(state: &mut CodexScanState, timestamp_ms: i64) -> bool {
    if !state.suppressing_fork_copies {
        return false;
    }
    if in_fork_copy_window(state, timestamp_ms) {
        let last = state.fork_copy_last_ts_ms.max(state.fork_copy_anchor_ms);
        state.fork_copy_last_ts_ms = last.max(timestamp_ms);
        return true;
    }
    state.suppressing_fork_copies = false;
    state.last_usage_signature = None;
    false
}

fn codex_speed(service_tier: Option<&str>) -> UsageSpeed {
    match service_tier {
        Some("priority") | Some("fast") => UsageSpeed::Fast,
        Some("ultrafast") => UsageSpeed::Ultrafast,
        _ => UsageSpeed::Standard,
    }
}

fn codex_record(
    session_id: &str,
    project: Option<Arc<str>>,
    timestamp_ms: i64,
    model: Arc<str>,
    speed: UsageSpeed,
    usage: CodexTokenUsage,
    dedupe_key: Option<String>,
) -> UsageRecord {
    UsageRecord {
        provider: UsageProviderKind::Codex,
        timestamp_ms,
        model,
        rate_model: None,
        session_id: session_id.into(),
        project,
        totals: UsageTokenTotals {
            uncached_input_tokens: usage
                .input_tokens
                .saturating_sub(usage.cached_input_tokens)
                .saturating_sub(usage.cache_write_input_tokens),
            cached_input_tokens: usage.cached_input_tokens,
            cache_creation_tokens: usage.cache_write_input_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_output_tokens,
        },
        cache_creation_1h_tokens: 0,
        reported_cost_usd: None,
        speed,
        dedupe_key: dedupe_key.map(Into::into),
    }
}

fn zero_codex_usage() -> CodexTokenUsage {
    CodexTokenUsage {
        input_tokens: 0,
        cached_input_tokens: 0,
        cache_write_input_tokens: 0,
        output_tokens: 0,
        reasoning_output_tokens: 0,
        total_tokens: 0,
    }
}

fn sum_pending_usage(
    pending: &std::collections::VecDeque<CodexUnreportedRequest>,
) -> Option<CodexTokenUsage> {
    let mut sum = zero_codex_usage();
    for req in pending {
        sum = sum.checked_add(&req.usage)?;
    }
    Some(sum)
}

fn effective_baseline(
    previous: Option<CodexTokenUsage>,
    emitted_unreported: Option<CodexTokenUsage>,
) -> Option<CodexTokenUsage> {
    match (previous, emitted_unreported) {
        (Some(p), Some(eu)) => p.checked_add(&eu),
        (None, Some(eu)) => Some(eu),
        (p, None) => p,
    }
}

#[allow(clippy::too_many_arguments)]
fn consume_lagging_emitted_unreported(
    state: &mut CodexScanState,
    raw_previous: Option<CodexTokenUsage>,
    previous: Option<CodexTokenUsage>,
    emitted_unreported: Option<CodexTokenUsage>,
    cumulative: Option<CodexTokenUsage>,
    timestamp_ms: i64,
    clear_sig: bool,
) -> bool {
    let (Some(_), Some(cum), Some(prev)) = (emitted_unreported, cumulative, previous) else {
        return false;
    };
    if raw_previous.is_some_and(|rp| cum.any_less_than(&rp)) {
        return false;
    }
    let Some(rem) = prev.checked_sub(&cum) else {
        return false;
    };
    state.last_cumulative_usage = Some(cum);
    state.emitted_unreported_usage = (rem.input_tokens > 0 || rem.output_tokens > 0).then_some(rem);
    date_baseline(state, timestamp_ms);
    if clear_sig {
        state.last_usage_signature = None;
    }
    true
}

fn bridge_unreported(
    previous: Option<CodexTokenUsage>,
    fork_copied: Option<CodexTokenUsage>,
    cumulative: CodexTokenUsage,
    last: CodexTokenUsage,
    pending: &mut std::collections::VecDeque<CodexUnreportedRequest>,
) -> Option<(Vec<CodexUnreportedRequest>, bool)> {
    if pending.is_empty() {
        return None;
    }
    let prev = previous.unwrap_or_else(zero_codex_usage);
    let matches_target = |target: CodexTokenUsage| -> bool {
        cumulative.checked_sub(&prev) == Some(target)
            || (previous.is_some()
                && fork_copied.is_some_and(|fc| {
                    prev.checked_add(&fc)
                        .and_then(|base| cumulative.checked_sub(&base))
                        == Some(target)
                }))
    };

    let mut prefix_sum = zero_codex_usage();
    for k in 1..=pending.len() {
        prefix_sum = prefix_sum.checked_add(&pending[k - 1].usage)?;
        if matches_target(prefix_sum) {
            return Some((pending.drain(..k).collect(), false));
        }
    }

    let mut prefix_sum = zero_codex_usage();
    for k in 1..=pending.len() {
        prefix_sum = prefix_sum.checked_add(&pending[k - 1].usage)?;
        if let Some(total) = prefix_sum.checked_add(&last)
            && matches_target(total)
        {
            return Some((pending.drain(..k).collect(), true));
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn recover_malformed_last(
    state: &mut CodexScanState,
    raw_previous: Option<CodexTokenUsage>,
    previous: Option<CodexTokenUsage>,
    emitted_unreported: Option<CodexTokenUsage>,
    latest_at_ms: Option<i64>,
    cumulative: Option<CodexTokenUsage>,
    timestamp_ms: i64,
    pending: &mut std::collections::VecDeque<CodexUnreportedRequest>,
) -> Vec<UsageRecord> {
    if consume_lagging_emitted_unreported(
        state,
        raw_previous,
        previous,
        emitted_unreported,
        cumulative,
        timestamp_ms,
        false,
    ) {
        state.malformed_records += 1;
        return Vec::new();
    }
    let mut recovered = Vec::new();
    let mut dropped_pending = 0u64;
    if let Some(cum) = cumulative {
        if previous == Some(cum) {
            date_baseline(state, timestamp_ms);
            state.malformed_records += 1;
            return Vec::new();
        }
        let stale_ts = latest_at_ms.is_some_and(|at| timestamp_ms < at);
        if !stale_ts && previous.is_none_or(|prev| !cum.any_less_than(&prev)) {
            if !pending.is_empty() {
                let base = previous.unwrap_or_else(zero_codex_usage);
                let covered = cum
                    .checked_sub(&base)
                    .zip(sum_pending_usage(pending))
                    .is_some_and(|(gap, sum)| gap.checked_sub(&sum).is_some());
                if covered {
                    recovered = pending
                        .drain(..)
                        .map(|req| {
                            codex_record(
                                &state.session_id,
                                req.cwd,
                                req.timestamp_ms,
                                req.model,
                                req.speed,
                                req.usage,
                                None,
                            )
                        })
                        .collect();
                } else {
                    dropped_pending = pending.len() as u64;
                    pending.clear();
                }
            }
            rebase_usage(state, cum, timestamp_ms);
        }
    }
    state.malformed_records += 1 + dropped_pending;
    recovered
}

fn handle_token_count(
    state: &mut CodexScanState,
    pending: &mut std::collections::VecDeque<CodexUnreportedRequest>,
    timestamp_ms: i64,
    last: Option<CodexTokenUsage>,
    has_cumulative: bool,
    cumulative: Option<CodexTokenUsage>,
) -> Vec<UsageRecord> {
    let raw_previous = state.last_cumulative_usage;
    let emitted_unreported = state.emitted_unreported_usage;
    let previous = effective_baseline(raw_previous, emitted_unreported);
    let latest_at_ms = state.latest_cumulative_at_ms;
    let fork_copied = state.fork_copied_usage;
    let Some(last) = last else {
        return recover_malformed_last(
            state,
            raw_previous,
            previous,
            emitted_unreported,
            latest_at_ms,
            cumulative,
            timestamp_ms,
            pending,
        );
    };
    if has_cumulative && cumulative.is_none() {
        state.malformed_records += 1;
    }

    if consume_lagging_emitted_unreported(
        state,
        raw_previous,
        previous,
        emitted_unreported,
        cumulative,
        timestamp_ms,
        last.input_tokens == 0 && last.output_tokens == 0,
    ) {
        return Vec::new();
    }

    if let (Some(cum), Some(prev)) = (cumulative, previous)
        && cum == prev
    {
        date_baseline(state, timestamp_ms);
        if last.input_tokens == 0 && last.output_tokens == 0 {
            state.last_usage_signature = None;
        }
        return Vec::new();
    }

    if last.input_tokens == 0 && last.output_tokens == 0 {
        if let Some(cum) = cumulative {
            let lowered = previous.is_some_and(|prev| cum.any_less_than(&prev));
            let replayed = latest_at_ms.is_some_and(|t| {
                timestamp_ms < t
                    || (timestamp_ms == t
                        && lowered
                        && (cum.input_tokens > 0 || cum.output_tokens > 0))
            });
            if replayed {
                state.malformed_records += 1;
                return Vec::new();
            }
            if !pending.is_empty() {
                let prev = previous.unwrap_or_else(zero_codex_usage);
                let matches_gap = |target: CodexTokenUsage| -> bool {
                    cum.checked_sub(&prev) == Some(target)
                        || (previous.is_some()
                            && fork_copied.is_some_and(|fc| {
                                prev.checked_add(&fc)
                                    .and_then(|base| cum.checked_sub(&base))
                                    == Some(target)
                            }))
                };
                let mut prefix_k = None;
                if !lowered {
                    let mut acc = zero_codex_usage();
                    for (idx, req) in pending.iter().enumerate() {
                        let Some(next) = acc.checked_add(&req.usage) else {
                            break;
                        };
                        acc = next;
                        if matches_gap(acc) {
                            prefix_k = Some(idx + 1);
                            break;
                        }
                    }
                }
                if let Some(k) = prefix_k {
                    rebase_usage(state, cum, timestamp_ms);
                    state.last_usage_signature = None;
                    return pending
                        .drain(..k)
                        .map(|req| {
                            codex_record(
                                &state.session_id,
                                req.cwd,
                                req.timestamp_ms,
                                req.model,
                                req.speed,
                                req.usage,
                                None,
                            )
                        })
                        .collect();
                }
                let covered = !lowered
                    && sum_pending_usage(pending).is_some_and(|sum| {
                        cum.checked_sub(&prev)
                            .and_then(|gap| gap.checked_sub(&sum))
                            .is_some()
                    });
                rebase_usage(state, cum, timestamp_ms);
                state.last_usage_signature = None;
                if covered {
                    state.malformed_records += 1;
                    return pending
                        .drain(..)
                        .map(|req| {
                            codex_record(
                                &state.session_id,
                                req.cwd,
                                req.timestamp_ms,
                                req.model,
                                req.speed,
                                req.usage,
                                None,
                            )
                        })
                        .collect();
                }
                state.malformed_records += pending.len() as u64;
                pending.clear();
                return Vec::new();
            }
            rebase_usage(state, cum, timestamp_ms);
        }
        state.last_usage_signature = None;
        return Vec::new();
    }

    if let Some(cum) = cumulative {
        rebase_usage(state, cum, timestamp_ms);
    }

    let signature = last.signature();
    let mut unreported = Vec::new();
    let mut matched_tail: Option<CodexUnreportedRequest> = None;

    if let Some(cum) = cumulative {
        let restarted = cum == last;
        let seq_start = format!("{timestamp_ms}:{signature}");
        let seen_restart = has_seen_restart_signature(state, &seq_start);
        let older_than_baseline = latest_at_ms.is_some_and(|t| timestamp_ms < t);
        if restarted && (seen_restart || older_than_baseline) {
            state.last_cumulative_usage = raw_previous;
            state.emitted_unreported_usage = emitted_unreported;
            state.latest_cumulative_at_ms = latest_at_ms;
            state.fork_copied_usage = fork_copied;
            if !seen_restart {
                state.malformed_records += 1;
            }
            return Vec::new();
        }
        let lowered = previous.is_some_and(|prev| cum.any_less_than(&prev));
        let rewound = lowered && latest_at_ms.is_some_and(|t| timestamp_ms > t);
        let reconciled = match previous {
            None => pending.is_empty() && cum.checked_sub(&last).is_some(),
            Some(_) if rewound => cum.checked_sub(&last).is_some(),
            Some(prev) => {
                cum.checked_sub(&prev) == Some(last)
                    || fork_copied.is_some_and(|fc| {
                        prev.checked_add(&fc)
                            .and_then(|base| cum.checked_sub(&base))
                            == Some(last)
                    })
            }
        };
        if restarted
            && previous.is_some()
            && let Some(prev_at) = latest_at_ms
            && !pending.is_empty()
        {
            let before = pending.len();
            pending.retain(|r| r.timestamp_ms >= prev_at);
            state.malformed_records += (before - pending.len()) as u64;
        }
        if ((reconciled && !rewound) || restarted) && !pending.is_empty() {
            let mut prefix_k = None;
            let mut acc = zero_codex_usage();
            for (idx, req) in pending.iter().enumerate() {
                let Some(next) = acc.checked_add(&req.usage) else {
                    break;
                };
                acc = next;
                if acc == last {
                    prefix_k = Some(idx + 1);
                    break;
                }
            }
            if let Some(k) = prefix_k {
                if restarted {
                    record_seen_restart_signature(state, seq_start);
                }
                state.last_usage_signature = Some(signature);
                return pending
                    .drain(..k)
                    .map(|req| {
                        codex_record(
                            &state.session_id,
                            req.cwd,
                            req.timestamp_ms,
                            req.model,
                            req.speed,
                            req.usage,
                            None,
                        )
                    })
                    .collect();
            }
            if let Some(pos) = pending.iter().position(|r| r.usage == last)
                && let Some(matched) = pending.remove(pos)
            {
                if restarted {
                    record_seen_restart_signature(state, seq_start);
                }
                state.last_usage_signature = Some(signature);
                return vec![codex_record(
                    &state.session_id,
                    matched.cwd,
                    matched.timestamp_ms,
                    matched.model,
                    matched.speed,
                    matched.usage,
                    None,
                )];
            }
        }
        if !restarted && !reconciled {
            match bridge_unreported(previous, fork_copied, cum, last, pending) {
                Some((bridged, false)) => {
                    state.last_usage_signature = Some(signature);
                    return bridged
                        .into_iter()
                        .map(|req| {
                            codex_record(
                                &state.session_id,
                                req.cwd,
                                req.timestamp_ms,
                                req.model,
                                req.speed,
                                req.usage,
                                None,
                            )
                        })
                        .collect();
                }
                Some((bridged, true)) => {
                    unreported = bridged;
                }
                None if previous.is_none() && cum.checked_sub(&last).is_some() => {
                    let sum = sum_pending_usage(pending);
                    let covered_including_last = sum.is_some_and(|s| cum.checked_sub(&s).is_some())
                        && pending.back().is_some_and(|f| f.usage == last);
                    let covered_before_last = sum
                        .and_then(|s| s.checked_add(&last))
                        .is_some_and(|tot| cum.checked_sub(&tot).is_some());
                    if covered_including_last {
                        let keep = pending.len() - 1;
                        unreported = pending.drain(..keep).collect();
                        pending.clear();
                    } else if covered_before_last {
                        unreported = pending.drain(..).collect();
                    } else {
                        let reported = pending.back().is_some_and(|f| f.usage == last);
                        state.malformed_records += (pending.len() - usize::from(reported)) as u64;
                        pending.clear();
                    }
                }
                None => {
                    let replayed = latest_at_ms.is_some_and(|t| {
                        timestamp_ms < t
                            || (timestamp_ms == t
                                && lowered
                                && (cum.input_tokens > 0 || cum.output_tokens > 0))
                    });
                    if replayed {
                        state.last_cumulative_usage = raw_previous;
                        state.emitted_unreported_usage = emitted_unreported;
                        state.latest_cumulative_at_ms = latest_at_ms;
                        state.fork_copied_usage = fork_copied;
                        state.malformed_records += 1;
                        return Vec::new();
                    }
                    if let Some(gap) = previous
                        .filter(|_| !lowered)
                        .and_then(|prev| cum.checked_sub(&prev))
                    {
                        if gap.checked_sub(&last).is_some() {
                            if pending.is_empty() {
                                state.malformed_records += 1;
                            } else if sum_pending_usage(pending)
                                .is_some_and(|sum| gap.checked_sub(&sum).is_some())
                                && pending.back().is_some_and(|f| f.usage == last)
                            {
                                let keep = pending.len() - 1;
                                unreported = pending.drain(..keep).collect();
                                pending.clear();
                                state.malformed_records += 1;
                            } else if sum_pending_usage(pending)
                                .and_then(|sum| sum.checked_add(&last))
                                .is_some_and(|tot| gap.checked_sub(&tot).is_some())
                            {
                                unreported = pending.drain(..).collect();
                                state.malformed_records += 1;
                            } else {
                                let reported = pending.back().is_some_and(|f| f.usage == last);
                                state.malformed_records +=
                                    (pending.len() - usize::from(reported)) as u64 + 1;
                                pending.clear();
                            }
                        } else if !pending.is_empty()
                            && sum_pending_usage(pending)
                                .is_some_and(|sum| gap.checked_sub(&sum).is_some())
                        {
                            state.malformed_records += 1;
                            return pending
                                .drain(..)
                                .map(|req| {
                                    codex_record(
                                        &state.session_id,
                                        req.cwd,
                                        req.timestamp_ms,
                                        req.model,
                                        req.speed,
                                        req.usage,
                                        None,
                                    )
                                })
                                .collect();
                        } else {
                            state.last_cumulative_usage = raw_previous;
                            state.emitted_unreported_usage = emitted_unreported;
                            state.latest_cumulative_at_ms = latest_at_ms;
                            state.fork_copied_usage = fork_copied;
                            state.malformed_records += 1;
                            return Vec::new();
                        }
                    } else {
                        state.last_cumulative_usage = raw_previous;
                        state.emitted_unreported_usage = emitted_unreported;
                        state.latest_cumulative_at_ms = latest_at_ms;
                        state.fork_copied_usage = fork_copied;
                        state.malformed_records += 1;
                        return Vec::new();
                    }
                }
            }
        } else if restarted || rewound {
            if !pending.is_empty() {
                let reported = pending.back().is_some_and(|f| f.usage == last);
                state.malformed_records += (pending.len() - usize::from(reported)) as u64;
            }
            pending.clear();
        }
        if restarted {
            record_seen_restart_signature(state, seq_start);
        }
    } else {
        if pending.is_empty() && state.last_usage_signature.as_deref() == Some(&signature) {
            return Vec::new();
        }
        let mut next_cum = previous;
        let skip_last_pending =
            !pending.is_empty() && pending.back().is_some_and(|r| r.usage == last);
        let emit_len = pending.len().saturating_sub(usize::from(skip_last_pending));
        for req in pending.iter().take(emit_len) {
            let Some(adv) = advance_usage(next_cum, req.usage) else {
                state.malformed_records += 1;
                return Vec::new();
            };
            next_cum = Some(adv);
        }
        let Some(advanced) = advance_usage(next_cum, last) else {
            state.malformed_records += 1;
            return Vec::new();
        };
        if emit_len > 0 {
            unreported = pending.drain(..emit_len).collect();
        }
        if skip_last_pending {
            matched_tail = pending.pop_front();
        }
        pending.clear();
        state.emitted_unreported_usage = None;
        state.fork_copied_usage = None;
        state.last_cumulative_usage = Some(advanced);
        date_baseline(state, timestamp_ms);
    }

    state.last_usage_signature = Some(signature);

    let mut out: Vec<UsageRecord> = unreported
        .into_iter()
        .map(|req| {
            codex_record(
                &state.session_id,
                req.cwd,
                req.timestamp_ms,
                req.model,
                req.speed,
                req.usage,
                None,
            )
        })
        .collect();
    if let Some(tail) = matched_tail {
        out.push(codex_record(
            &state.session_id,
            tail.cwd,
            tail.timestamp_ms,
            tail.model,
            tail.speed,
            tail.usage,
            None,
        ));
    } else {
        out.push(codex_record(
            &state.session_id,
            state.cwd.as_deref().map(Arc::from),
            timestamp_ms,
            Arc::from(state.model.as_str()),
            state.speed,
            last,
            None,
        ));
    }
    out
}

pub fn parse_codex_line(line: &str, state: &mut CodexScanState) -> Vec<UsageRecord> {
    let Ok(record) = serde_json::from_str::<CodexRawLine<'_>>(line) else {
        return Vec::new();
    };
    let Some(payload) = record.payload else {
        return Vec::new();
    };
    let rec_type = record.kind.as_deref().unwrap_or("");
    let payload_type = payload.kind.as_deref().unwrap_or("");

    if rec_type == "session_meta" {
        if state.saw_session_meta {
            return Vec::new();
        }
        state.saw_session_meta = true;
        if let Some(id) = bounded_meta(payload.id.as_deref(), MAX_CODEX_META_BYTES)
            .or_else(|| bounded_meta(payload.session_id.as_deref(), MAX_CODEX_META_BYTES))
        {
            state.session_id = id.to_string();
        }
        if let Some(proj) = bounded_meta(payload.cwd.as_deref(), MAX_CODEX_PATH_BYTES)
            .and_then(normalize_project_path)
            .filter(|p| p.len() <= MAX_CODEX_PATH_BYTES)
        {
            state.cwd = Some(proj);
        }
        if let Some(parent_id) =
            bounded_meta(forked_parent_session_id(&payload), MAX_CODEX_META_BYTES)
        {
            state.parent_session_id = Some(parent_id.to_string());
            if let Some(meta_ts) = record
                .timestamp
                .as_ref()
                .and_then(parse_timestamp_str_or_num_ms)
            {
                state.suppressing_fork_copies = true;
                state.fork_copy_anchor_ms = meta_ts;
                state.fork_copy_last_ts_ms = meta_ts;
            }
        }
        return Vec::new();
    }

    if rec_type == "turn_context" {
        state.request_ledger_active = false;
        if let Some(model) = bounded_meta(payload.model.as_deref(), MAX_CODEX_META_BYTES) {
            state.model = model.to_string();
        }
        if let Some(proj) = bounded_meta(payload.cwd.as_deref(), MAX_CODEX_PATH_BYTES)
            .and_then(normalize_project_path)
            .filter(|p| p.len() <= MAX_CODEX_PATH_BYTES)
        {
            state.cwd = Some(proj);
        }
        if state.suppressing_fork_copies
            && let Some(ts) = record
                .timestamp
                .as_ref()
                .and_then(parse_timestamp_str_or_num_ms)
            && in_fork_copy_window(state, ts)
        {
            let last = state.fork_copy_last_ts_ms.max(state.fork_copy_anchor_ms);
            state.fork_copy_last_ts_ms = last.max(ts);
        }
        return Vec::new();
    }

    if rec_type == "token_usage_record" {
        let Some(timestamp_ms) = record
            .timestamp
            .as_ref()
            .and_then(parse_timestamp_str_or_num_ms)
        else {
            return Vec::new();
        };
        let has_usage = payload.usage.as_ref().is_some_and(|v| !v.is_null());
        let Some(usage) = read_codex_token_usage(payload.usage.as_ref()) else {
            if has_usage {
                state.malformed_records += 1;
            }
            return Vec::new();
        };
        if state.model.is_empty() || (usage.input_tokens == 0 && usage.output_tokens == 0) {
            return Vec::new();
        }
        if payload
            .response_id
            .as_deref()
            .is_some_and(|s| s.len() > MAX_CODEX_META_BYTES)
        {
            state.malformed_records += 1;
            return Vec::new();
        }
        if let Some(response_id) =
            bounded_meta(payload.response_id.as_deref(), MAX_CODEX_META_BYTES)
        {
            if state.suppressing_fork_copies && timestamp_ms <= state.fork_copy_anchor_ms {
                let fresh_id = record_seen_response_id(state, response_id);
                if fresh_id && state.last_cumulative_usage.is_some() {
                    state.fork_copied_usage = advance_usage(state.fork_copied_usage, usage);
                }
                return Vec::new();
            }
            if !record_seen_response_id(state, response_id) {
                return Vec::new();
            }
            let pending = std::mem::take(&mut state.unreported_requests);
            let latest_cum_at = state.latest_cumulative_at_ms;
            let mut live_pending = Vec::with_capacity(pending.len());
            for req in pending {
                if latest_cum_at.is_some_and(|t| req.timestamp_ms < t) {
                    state.malformed_records += 1;
                } else {
                    live_pending.push(req);
                }
            }
            state.suppressing_fork_copies = false;
            state.last_usage_signature = None;
            state.request_ledger_active = true;
            if let Some(fc) = state.fork_copied_usage.take() {
                state.last_cumulative_usage = advance_usage(state.last_cumulative_usage, fc);
            }
            if let Some(eu) = state.emitted_unreported_usage.take() {
                state.last_cumulative_usage = advance_usage(state.last_cumulative_usage, eu);
            }
            for req in &live_pending {
                state.last_cumulative_usage = advance_usage(state.last_cumulative_usage, req.usage);
            }
            state.last_cumulative_usage = advance_usage(state.last_cumulative_usage, usage);
            date_baseline(state, timestamp_ms);
            let mut out: Vec<UsageRecord> = live_pending
                .into_iter()
                .map(|req| {
                    codex_record(
                        &state.session_id,
                        req.cwd,
                        req.timestamp_ms,
                        req.model,
                        req.speed,
                        req.usage,
                        None,
                    )
                })
                .collect();
            let dedupe_key = format!("codex:{}:{response_id}", state.session_id);
            out.push(codex_record(
                &state.session_id,
                state.cwd.as_deref().map(Arc::from),
                timestamp_ms,
                Arc::from(state.model.as_str()),
                state.speed,
                usage,
                Some(dedupe_key),
            ));
            return out;
        }
        if is_fork_copy(state, timestamp_ms) {
            if state.last_cumulative_usage.is_some() {
                state.fork_copied_usage = advance_usage(state.fork_copied_usage, usage);
            }
            return Vec::new();
        }
        state.request_ledger_active = false;
        let mut evicted_out = Vec::new();
        if state.unreported_requests.len() >= MAX_UNREPORTED_REQUESTS
            && let Some(evicted) = state.unreported_requests.pop_front()
        {
            if state
                .latest_cumulative_at_ms
                .is_some_and(|t| evicted.timestamp_ms < t)
            {
                state.malformed_records += 1;
            } else {
                state.emitted_unreported_usage =
                    advance_usage(state.emitted_unreported_usage, evicted.usage);
                evicted_out.push(codex_record(
                    &state.session_id,
                    evicted.cwd,
                    evicted.timestamp_ms,
                    evicted.model,
                    evicted.speed,
                    evicted.usage,
                    None,
                ));
            }
        }
        let model = state
            .unreported_requests
            .back()
            .filter(|prev| prev.model.as_ref() == state.model.as_str())
            .map(|prev| Arc::clone(&prev.model))
            .unwrap_or_else(|| Arc::from(state.model.as_str()));
        let cwd = state.cwd.as_deref().map(|c| {
            state
                .unreported_requests
                .back()
                .and_then(|prev| prev.cwd.as_ref())
                .filter(|prev_cwd| prev_cwd.as_ref() == c)
                .map(Arc::clone)
                .unwrap_or_else(|| Arc::from(c))
        });
        state.unreported_requests.push_back(CodexUnreportedRequest {
            timestamp_ms,
            model,
            speed: state.speed,
            cwd,
            usage,
        });
        return evicted_out;
    }

    if payload_type == "thread_settings_applied" {
        if let Some(settings) = payload.thread_settings {
            state.speed = codex_speed(settings.service_tier.as_deref());
        }
        return Vec::new();
    }

    if payload_type != "token_count" {
        return Vec::new();
    }

    let Some(timestamp_ms) = record
        .timestamp
        .as_ref()
        .and_then(parse_timestamp_str_or_num_ms)
    else {
        return Vec::new();
    };

    let Some(info) = payload.info else {
        return Vec::new();
    };
    if state.model.is_empty() {
        return Vec::new();
    }

    let raw_last = info.last_token_usage.as_ref();
    let last = read_codex_token_usage(raw_last);
    let raw_cumulative = info.total_token_usage.as_ref();
    let has_cumulative = raw_cumulative.is_some_and(|v| !v.is_null());
    let cumulative = if has_cumulative {
        read_codex_token_usage(raw_cumulative)
    } else {
        None
    };

    if is_fork_copy(state, timestamp_ms) {
        let sig = last.map(|u| u.signature());
        if let Some(cum) = cumulative {
            rebase_usage(state, cum, timestamp_ms);
        } else if !has_cumulative
            && let Some(l) = last
            && sig != state.last_usage_signature
        {
            state.last_cumulative_usage = advance_usage(state.last_cumulative_usage, l);
            date_baseline(state, timestamp_ms);
        }
        state.last_usage_signature = sig;
        return Vec::new();
    }

    if state.request_ledger_active {
        if let Some(cum) = cumulative {
            let stale_ts = state
                .latest_cumulative_at_ms
                .is_some_and(|at| timestamp_ms < at);
            let lowered = state
                .last_cumulative_usage
                .is_some_and(|prev| cum.any_less_than(&prev));
            if stale_ts || lowered {
                state.malformed_records += 1;
            } else {
                rebase_usage(state, cum, timestamp_ms);
            }
        }
        return Vec::new();
    }

    let mut pending = std::mem::take(&mut state.unreported_requests);
    let out = handle_token_count(
        state,
        &mut pending,
        timestamp_ms,
        last,
        has_cumulative,
        cumulative,
    );
    if !pending.is_empty() {
        state.unreported_requests = pending;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_rollout_with_fork_suppression_cwd_and_cached_input_subtraction() {
        let mut st = CodexScanState::default();
        let lines = [
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00.000Z","payload":{"id":"child-1","forked_from_id":"parent-1","cwd":"/Users/alice/dev/codex-repo/"}}"#,
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.010Z","payload":{"model":"gpt-6.2-astra"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.020Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":100,"reasoning_output_tokens":40,"total_tokens":1100},"total_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":100,"reasoning_output_tokens":40,"total_tokens":1100}}}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:05.000Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":2000,"cached_input_tokens":1500,"output_tokens":300,"reasoning_output_tokens":100,"total_tokens":2300},"total_token_usage":{"input_tokens":3000,"cached_input_tokens":2300,"output_tokens":400,"reasoning_output_tokens":140,"total_tokens":3400}}}}"#,
        ];
        let mut all = Vec::new();
        for l in lines {
            all.extend(parse_codex_line(l, &mut st));
        }
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].model.as_ref(), "gpt-6.2-astra");
        assert_eq!(
            all[0].project.as_deref(),
            Some("/Users/alice/dev/codex-repo")
        );
        assert_eq!(all[0].totals.uncached_input_tokens, 500);
        assert_eq!(all[0].totals.cached_input_tokens, 1500);
        assert_eq!(all[0].totals.output_tokens, 300);
        assert_eq!(all[0].totals.reasoning_tokens, 100);
        assert_eq!(all[0].totals.total_tokens(), 2300);
    }

    #[test]
    fn parses_codex_session_meta_when_source_is_string_or_subagent_object() {
        let mut st = CodexScanState::default();
        let meta = r#"{"type":"session_meta","timestamp":"2026-11-21T15:52:31Z","payload":{"id":"sess-vscode-1","cwd":"/Users/alice/dev/my \"app\"","source":"vscode"}}"#;
        assert!(parse_codex_line(meta, &mut st).is_empty());
        assert!(st.saw_session_meta);
        assert_eq!(st.session_id, "sess-vscode-1");
        assert_eq!(st.cwd.as_deref(), Some("/Users/alice/dev/my \"app\""));
        assert!(!st.suppressing_fork_copies);

        assert!(
            parse_codex_line(
                r#"{"type":"turn_context","timestamp":"2026-11-21T15:52:32Z","payload":{"model":"gpt-5.3-codex"}}"#,
                &mut st
            )
            .is_empty()
        );
        let recs = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-21T15:52:35Z","payload":{"response_id":"resp-1","usage":{"input_tokens":500,"cached_input_tokens":200,"output_tokens":100,"total_tokens":600}}}"#,
            &mut st,
        );
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].session_id.as_ref(), "sess-vscode-1");
        assert_eq!(
            recs[0].dedupe_key.as_deref(),
            Some("codex:sess-vscode-1:resp-1")
        );

        let mut child_st = CodexScanState::default();
        let subagent_meta = r#"{"type":"session_meta","timestamp":"2026-11-21T15:53:00Z","payload":{"id":"sess-sub-1","source":{"subagent":{"thread_spawn":{"parent_thread_id":"sess-vscode-1"}}}}}"#;
        assert!(parse_codex_line(subagent_meta, &mut child_st).is_empty());
        assert_eq!(child_st.session_id, "sess-sub-1");
        assert!(child_st.suppressing_fork_copies);
    }

    #[test]
    fn resolves_codex_sessions_and_archived_sessions_dirs() {
        let fake_home =
            std::env::temp_dir().join(format!("ai_usage_codex_archived_{}", std::process::id()));
        let _ = fs::remove_dir_all(&fake_home);
        let sessions = fake_home.join(".codex").join("sessions");
        let archived = fake_home.join(".codex").join("archived_sessions");
        let managed_archived = fake_home
            .join(".t3")
            .join("userdata")
            .join("providers")
            .join("codex")
            .join("prof-1")
            .join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();
        fs::create_dir_all(&managed_archived).unwrap();

        let resolved = resolve_codex_dirs_with(&fake_home, None, None);
        assert!(resolved.contains(&fs::canonicalize(&sessions).unwrap()));
        assert!(resolved.contains(&fs::canonicalize(&archived).unwrap()));
        assert!(resolved.contains(&fs::canonicalize(&managed_archived).unwrap()));

        let _ = fs::remove_dir_all(&fake_home);
    }

    #[test]
    fn codex_rejects_overflowing_tokens_and_preserves_state_on_malformed_or_duplicate_restart() {
        let mut st = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-ovf"}}"#,
            &mut st,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st,
        );

        let overflow_line = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":18446744073709551615,"output_tokens":1,"total_tokens":18446744073709551615}}}}"#;
        assert!(parse_codex_line(overflow_line, &mut st).is_empty());
        let huge_float_line = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1e25,"output_tokens":0,"total_tokens":1e25}}}}"#;
        assert!(parse_codex_line(huge_float_line, &mut st).is_empty());
        assert_eq!(st.malformed_records, 2);

        let t1 = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:05Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"total_tokens":550},"total_token_usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"total_tokens":550}}}}"#;
        assert_eq!(parse_codex_line(t1, &mut st).len(), 1);
        let baseline_after_t1 = st.last_cumulative_usage;
        let baseline_ts = st.latest_cumulative_at_ms;

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:06Z","payload":{"usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut st
            )
            .is_empty()
        );
        assert_eq!(st.unreported_requests.len(), 1);
        let malformed_empty_info = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:07Z","payload":{"type":"token_count","info":{}}}"#;
        assert!(parse_codex_line(malformed_empty_info, &mut st).is_empty());
        assert_eq!(st.last_cumulative_usage, baseline_after_t1);
        assert_eq!(st.latest_cumulative_at_ms, baseline_ts);
        assert_eq!(st.unreported_requests.len(), 1);

        let mut st_cum_only = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-cum-only"}}"#,
            &mut st_cum_only,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_cum_only,
        );
        let c1 = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
            &mut st_cum_only,
        );
        assert_eq!(c1.len(), 1);
        let cum_only_frame = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":0,"output_tokens":15,"total_tokens":165}}}}"#;
        assert!(parse_codex_line(cum_only_frame, &mut st_cum_only).is_empty());
        let after_cum_only = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":60,"cached_input_tokens":0,"output_tokens":6,"total_tokens":66},"total_token_usage":{"input_tokens":210,"cached_input_tokens":0,"output_tokens":21,"total_tokens":231}}}}"#,
            &mut st_cum_only,
        );
        assert_eq!(after_cum_only.len(), 1);
        assert_eq!(after_cum_only[0].totals.total_tokens(), 66);

        let mut st_first_pending = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-first-pend"}}"#,
            &mut st_first_pending,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_first_pending,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02Z","payload":{"usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}"#,
                &mut st_first_pending
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:03Z","payload":{"usage":{"input_tokens":270,"cached_input_tokens":0,"output_tokens":30,"total_tokens":300}}}"#,
                &mut st_first_pending
            )
            .is_empty()
        );
        let first_bridged = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":270,"cached_input_tokens":0,"output_tokens":30,"total_tokens":300},"total_token_usage":{"input_tokens":450,"cached_input_tokens":0,"output_tokens":50,"total_tokens":500}}}}"#,
            &mut st_first_pending,
        );
        assert_eq!(first_bridged.len(), 2);
        assert_eq!(first_bridged[0].totals.total_tokens(), 200);
        assert_eq!(first_bridged[1].totals.total_tokens(), 300);

        let mut st_fork_adv = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-fork-adv","forked_from_id":"s-parent"}}"#,
            &mut st_fork_adv,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.100Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_fork_adv,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.200Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1000},"total_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1000}}}}"#,
                &mut st_fork_adv
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:00.300Z","payload":{"usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}"#,
                &mut st_fork_adv
            )
            .is_empty()
        );
        let first_live_after_fork = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":270,"cached_input_tokens":0,"output_tokens":30,"total_tokens":300},"total_token_usage":{"input_tokens":1350,"cached_input_tokens":0,"output_tokens":150,"total_tokens":1500}}}}"#,
            &mut st_fork_adv,
        );
        assert_eq!(first_live_after_fork.len(), 1);
        assert_eq!(first_live_after_fork[0].totals.total_tokens(), 300);

        let mut st_fork_incl = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-fork-incl","forked_from_id":"s-parent"}}"#,
            &mut st_fork_incl,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.100Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_fork_incl,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.200Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1000},"total_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1000}}}}"#,
                &mut st_fork_incl
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:00.300Z","payload":{"usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}"#,
                &mut st_fork_incl
            )
            .is_empty()
        );
        let live_after_included_fork = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":270,"cached_input_tokens":0,"output_tokens":30,"total_tokens":300},"total_token_usage":{"input_tokens":1170,"cached_input_tokens":0,"output_tokens":130,"total_tokens":1300}}}}"#,
            &mut st_fork_incl,
        );
        assert_eq!(live_after_included_fork.len(), 1);
        assert_eq!(live_after_included_fork[0].totals.total_tokens(), 300);

        let mut st_nocum = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-nocum"}}"#,
            &mut st_nocum,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_nocum,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02Z","payload":{"usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}"#,
                &mut st_nocum
            )
            .is_empty()
        );
        let nocum_emitted = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}}"#,
            &mut st_nocum,
        );
        assert_eq!(nocum_emitted.len(), 1);
        assert_eq!(nocum_emitted[0].totals.total_tokens(), 200);
        assert!(st_nocum.unreported_requests.is_empty());
        let next_resp_id = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:04Z","payload":{"response_id":"r2","usage":{"input_tokens":270,"cached_input_tokens":0,"output_tokens":30,"total_tokens":300}}}"#,
            &mut st_nocum,
        );
        assert_eq!(next_resp_id.len(), 1);
        assert_eq!(next_resp_id[0].totals.total_tokens(), 300);

        let t2 = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:10Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":30,"total_tokens":330},"total_token_usage":{"input_tokens":1000,"cached_input_tokens":150,"output_tokens":100,"total_tokens":1100}}}}"#;
        let mut st2 = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-bridge"}}"#,
            &mut st2,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st2,
        );
        assert_eq!(parse_codex_line(t1, &mut st2).len(), 1);
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:06Z","payload":{"usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut st2
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:08Z","payload":{"usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":30,"total_tokens":330}}}"#,
                &mut st2
            )
            .is_empty()
        );
        let unchanged_counter = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:09Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"total_tokens":550},"total_token_usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"total_tokens":550}}}}"#;
        assert!(parse_codex_line(unchanged_counter, &mut st2).is_empty());
        let zero_last_unchanged = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:09.500Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0},"total_token_usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"total_tokens":550}}}}"#;
        assert!(parse_codex_line(zero_last_unchanged, &mut st2).is_empty());
        let bridged = parse_codex_line(t2, &mut st2);
        assert_eq!(bridged.len(), 2);
        assert_eq!(bridged[0].totals.total_tokens(), 220);
        assert_eq!(bridged[1].totals.total_tokens(), 330);

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:10.500Z","payload":{"usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55}}}"#,
                &mut st2
            )
            .is_empty()
        );
        let bad_last_good_cum = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:11Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":999},"total_token_usage":{"input_tokens":1100,"cached_input_tokens":150,"output_tokens":110,"total_tokens":1210}}}}"#;
        let rescued_pending = parse_codex_line(bad_last_good_cum, &mut st2);
        assert_eq!(rescued_pending.len(), 1);
        assert_eq!(rescued_pending[0].totals.total_tokens(), 55);
        let next_valid = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:12Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220},"total_token_usage":{"input_tokens":1300,"cached_input_tokens":150,"output_tokens":130,"total_tokens":1430}}}}"#;
        let recovered = parse_codex_line(next_valid, &mut st2);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].totals.total_tokens(), 220);

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:12.500Z","payload":{"usage":{"input_tokens":80,"cached_input_tokens":0,"output_tokens":20,"total_tokens":100}}}"#,
                &mut st2
            )
            .is_empty()
        );
        let unparseable_last_good_cum = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:13Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":"bad","output_tokens":20,"total_tokens":100},"total_token_usage":{"input_tokens":1400,"cached_input_tokens":150,"output_tokens":150,"total_tokens":1550}}}}"#;
        let rescued_unparseable = parse_codex_line(unparseable_last_good_cum, &mut st2);
        assert_eq!(rescued_unparseable.len(), 1);
        assert_eq!(rescued_unparseable[0].totals.total_tokens(), 100);
        let after_unparseable = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:14Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":1500,"cached_input_tokens":150,"output_tokens":160,"total_tokens":1660}}}}"#;
        let post_unparseable = parse_codex_line(after_unparseable, &mut st2);
        assert_eq!(post_unparseable.len(), 1);
        assert_eq!(post_unparseable[0].totals.total_tokens(), 110);

        let malformed_before_drop = st2.malformed_records;
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:14.500Z","payload":{"usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":50,"total_tokens":550}}}"#,
                &mut st2
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:14.700Z","payload":{"usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":50,"total_tokens":550}}}"#,
                &mut st2
            )
            .is_empty()
        );
        let uncovered_bad_last = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:15Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"output_tokens":1,"total_tokens":999},"total_token_usage":{"input_tokens":1510,"cached_input_tokens":150,"output_tokens":161,"total_tokens":1671}}}}"#;
        assert!(parse_codex_line(uncovered_bad_last, &mut st2).is_empty());
        assert_eq!(st2.malformed_records, malformed_before_drop + 3);

        let mut st_fork = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-fork","forked_from_id":"s-parent"}}"#,
            &mut st_fork,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_fork,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T09:59:59.800Z","payload":{"response_id":"r-copy","usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}"#,
                &mut st_fork,
            )
            .is_empty()
        );
        let live_after_gap = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:01.200Z","payload":{"response_id":"r-live","usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330}}}"#,
            &mut st_fork,
        );
        assert_eq!(live_after_gap.len(), 1);
        assert_eq!(live_after_gap[0].totals.total_tokens(), 330);
    }

    #[test]
    fn codex_dedupes_replayed_response_id_recovers_bad_cum_and_bridges_fork_pending() {
        let mut st_replay = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-rep"}}"#,
            &mut st_replay,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_replay,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:01.500Z","payload":{"response_id":"r-zero","usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0}}}"#,
                &mut st_replay,
            )
            .is_empty()
        );
        let r1 = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02Z","payload":{"response_id":"r-1","usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}"#,
            &mut st_replay,
        );
        assert_eq!(r1.len(), 1);
        let r1_dup = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02.500Z","payload":{"response_id":"r-1","usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}"#,
            &mut st_replay,
        );
        assert!(r1_dup.is_empty());
        assert_eq!(st_replay.last_cumulative_usage.unwrap().total_tokens, 110);
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:03Z","payload":{"usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut st_replay,
            )
            .is_empty()
        );
        let after_dup = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220},"total_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330}}}}"#,
            &mut st_replay,
        );
        assert_eq!(after_dup.len(), 1);
        assert_eq!(after_dup[0].totals.total_tokens(), 220);

        let mut st_bad_cum = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-badcum"}}"#,
            &mut st_bad_cum,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_bad_cum,
        );
        let first = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
            &mut st_bad_cum,
        );
        assert_eq!(first.len(), 1);
        let bad_cum_valid_last = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55},"total_token_usage":{"input_tokens":"corrupt"}}}}"#,
            &mut st_bad_cum,
        );
        assert_eq!(bad_cum_valid_last.len(), 1);
        assert_eq!(bad_cum_valid_last[0].totals.total_tokens(), 55);
        assert_eq!(st_bad_cum.malformed_records, 1);
        let after_bad_cum = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":40,"cached_input_tokens":0,"output_tokens":4,"total_tokens":44},"total_token_usage":{"input_tokens":190,"cached_input_tokens":0,"output_tokens":19,"total_tokens":209}}}}"#,
            &mut st_bad_cum,
        );
        assert_eq!(after_bad_cum.len(), 1);
        assert_eq!(after_bad_cum[0].totals.total_tokens(), 44);
        assert_eq!(st_bad_cum.malformed_records, 1);

        let gap_turn = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:05Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55},"total_token_usage":{"input_tokens":340,"cached_input_tokens":0,"output_tokens":34,"total_tokens":374}}}}"#,
            &mut st_bad_cum,
        );
        assert_eq!(gap_turn.len(), 1);
        assert_eq!(gap_turn[0].totals.total_tokens(), 55);
        assert_eq!(st_bad_cum.malformed_records, 2);

        let mut st_fork_burst = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-fb","forked_from_id":"s-p"}}"#,
            &mut st_fork_burst,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.100Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_fork_burst,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.200Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1000},"total_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1000}}}}"#,
                &mut st_fork_burst,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:00.300Z","payload":{"usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}"#,
                &mut st_fork_burst,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02Z","payload":{"usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}"#,
                &mut st_fork_burst,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:03Z","payload":{"usage":{"input_tokens":135,"cached_input_tokens":0,"output_tokens":15,"total_tokens":150}}}"#,
                &mut st_fork_burst,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.100Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":1,"total_tokens":11},"total_token_usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55}}}}"#,
                &mut st_fork_burst,
            )
            .is_empty()
        );
        assert!(st_fork_burst.fork_copied_usage.is_some());
        let bridged = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":135,"cached_input_tokens":0,"output_tokens":15,"total_tokens":150},"total_token_usage":{"input_tokens":1305,"cached_input_tokens":0,"output_tokens":145,"total_tokens":1450}}}}"#,
            &mut st_fork_burst,
        );
        assert_eq!(bridged.len(), 2);
        assert_eq!(bridged[0].totals.total_tokens(), 100);
        assert_eq!(bridged[1].totals.total_tokens(), 150);

        let mut st_zero_last = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-zl"}}"#,
            &mut st_zero_last,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_zero_last,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
                &mut st_zero_last,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:03Z","payload":{"usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut st_zero_last,
            )
            .is_empty()
        );
        let zero_last_reconciled = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0},"total_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330}}}}"#,
            &mut st_zero_last,
        );
        assert_eq!(zero_last_reconciled.len(), 1);
        assert_eq!(zero_last_reconciled[0].totals.total_tokens(), 220);
        assert_eq!(st_zero_last.malformed_records, 0);

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:05Z","payload":{"usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}"#,
                &mut st_zero_last,
            )
            .is_empty()
        );
        let preceding_pending = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:06Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200},"total_token_usage":{"input_tokens":570,"cached_input_tokens":0,"output_tokens":60,"total_tokens":630}}}}"#,
            &mut st_zero_last,
        );
        assert_eq!(preceding_pending.len(), 2);
        assert_eq!(preceding_pending[0].totals.total_tokens(), 100);
        assert_eq!(preceding_pending[1].totals.total_tokens(), 200);
        assert_eq!(st_zero_last.malformed_records, 0);

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:07Z","payload":{"usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}"#,
                &mut st_zero_last,
            )
            .is_empty()
        );
        let restarted = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:08Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":45,"cached_input_tokens":0,"output_tokens":5,"total_tokens":50},"total_token_usage":{"input_tokens":45,"cached_input_tokens":0,"output_tokens":5,"total_tokens":50}}}}"#,
            &mut st_zero_last,
        );
        assert_eq!(restarted.len(), 1);
        assert_eq!(restarted[0].totals.total_tokens(), 50);
        assert_eq!(st_zero_last.malformed_records, 1);

        let mut st_bound = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-bnd"}}"#,
            &mut st_bound,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_bound,
        );
        for i in 0..(MAX_SEEN_RESPONSE_IDS + 40) {
            let line = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":{},\"payload\":{{\"response_id\":\"resp-{i}\",\"usage\":{{\"input_tokens\":10,\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":11}}}}}}",
                1_795_000_000_000i64 + i as i64 * 10
            );
            assert_eq!(parse_codex_line(&line, &mut st_bound).len(), 1);
        }
        assert_eq!(st_bound.seen_response_ids.len(), MAX_SEEN_RESPONSE_IDS);

        let mut st_multi_restart = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-mr"}}"#,
            &mut st_multi_restart,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_multi_restart,
        );
        let r_t1 = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#;
        let r_t2 = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:05Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200},"total_token_usage":{"input_tokens":180,"cached_input_tokens":0,"output_tokens":20,"total_tokens":200}}}}"#;
        assert_eq!(parse_codex_line(r_t1, &mut st_multi_restart).len(), 1);
        assert_eq!(parse_codex_line(r_t2, &mut st_multi_restart).len(), 1);
        assert!(parse_codex_line(r_t1, &mut st_multi_restart).is_empty());
        assert_eq!(
            st_multi_restart.last_cumulative_usage.unwrap().total_tokens,
            200
        );
        let r_older_unseen = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":120,"cached_input_tokens":0,"output_tokens":15,"total_tokens":135},"total_token_usage":{"input_tokens":120,"cached_input_tokens":0,"output_tokens":15,"total_tokens":135}}}}"#;
        assert!(parse_codex_line(r_older_unseen, &mut st_multi_restart).is_empty());
        assert_eq!(
            st_multi_restart.last_cumulative_usage.unwrap().total_tokens,
            200
        );

        let mut st_inflated = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-inf"}}"#,
            &mut st_inflated,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_inflated,
        );
        assert_eq!(parse_codex_line(r_t1, &mut st_inflated).len(), 1);
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:03Z","payload":{"usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55}}}"#,
                &mut st_inflated,
            )
            .is_empty()
        );
        let inflated_last_covers_pending = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":400,"cached_input_tokens":0,"output_tokens":40,"total_tokens":440},"total_token_usage":{"input_tokens":150,"cached_input_tokens":0,"output_tokens":15,"total_tokens":165}}}}"#;
        let rescued = parse_codex_line(inflated_last_covers_pending, &mut st_inflated);
        assert_eq!(rescued.len(), 1);
        assert_eq!(rescued[0].totals.total_tokens(), 55);
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:05Z","payload":{"usage":{"input_tokens":80,"cached_input_tokens":0,"output_tokens":8,"total_tokens":88}}}"#,
                &mut st_inflated,
            )
            .is_empty()
        );
        let inflated_uncovered = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:06Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":400,"cached_input_tokens":0,"output_tokens":40,"total_tokens":440},"total_token_usage":{"input_tokens":160,"cached_input_tokens":0,"output_tokens":16,"total_tokens":176}}}}"#;
        assert!(parse_codex_line(inflated_uncovered, &mut st_inflated).is_empty());
        assert_eq!(st_inflated.last_cumulative_usage.unwrap().total_tokens, 165);
        assert_eq!(st_inflated.unreported_requests.len(), 1);

        let mut st_long_fork = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00.000Z","payload":{"id":"s-long-fork","forked_from_id":"s-parent"}}"#,
            &mut st_long_fork,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.050Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_long_fork,
        );
        for i in 1..=25u64 {
            let ms = (i as i64) * 80;
            let sec = ms / 1000;
            let rem = ms % 1000;
            let line = format!(
                "{{\"type\":\"event_msg\",\"timestamp\":\"2026-11-18T10:00:{sec:02}.{rem:03}Z\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":10,\"total_tokens\":110}},\"total_token_usage\":{{\"input_tokens\":{},\"cached_input_tokens\":0,\"output_tokens\":{},\"total_tokens\":{}}}}}}}}}",
                100 * i,
                10 * i,
                110 * i
            );
            assert!(parse_codex_line(&line, &mut st_long_fork).is_empty());
        }
        let first_real = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:05.000Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220},"total_token_usage":{"input_tokens":2700,"cached_input_tokens":0,"output_tokens":270,"total_tokens":2970}}}}"#,
            &mut st_long_fork,
        );
        assert_eq!(first_real.len(), 1);
        assert_eq!(first_real[0].totals.total_tokens(), 220);

        let mut st_zero_guard = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-zg"}}"#,
            &mut st_zero_guard,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_zero_guard,
        );
        assert_eq!(parse_codex_line(r_t2, &mut st_zero_guard).len(), 1);
        let zero_replay_empty_pending = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#;
        assert!(parse_codex_line(zero_replay_empty_pending, &mut st_zero_guard).is_empty());
        assert_eq!(
            st_zero_guard.last_cumulative_usage.unwrap().total_tokens,
            200
        );
        assert_eq!(st_zero_guard.malformed_records, 1);
        let zero_bad_total = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:06Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":50},"total_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":999}}}}"#;
        assert!(parse_codex_line(zero_bad_total, &mut st_zero_guard).is_empty());
        assert_eq!(
            st_zero_guard.last_cumulative_usage.unwrap().total_tokens,
            200
        );
        assert_eq!(st_zero_guard.malformed_records, 2);
        let zero_bad_cum = r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:07Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0},"total_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":999}}}}"#;
        assert!(parse_codex_line(zero_bad_cum, &mut st_zero_guard).is_empty());
        assert_eq!(
            st_zero_guard.last_cumulative_usage.unwrap().total_tokens,
            200
        );
        assert_eq!(st_zero_guard.malformed_records, 3);
    }

    #[test]
    fn r12_codex_strict_total_tokens_fork_copied_fold_child_500ms_and_empty_model() {
        let mut st = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-strict"}}"#,
            &mut st,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01.500Z","payload":{"model":""}}"#,
            &mut st,
        );
        assert_eq!(st.model, "gpt-5.3-codex");

        let bad_tur = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02Z","payload":{"response_id":"bad-1","usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":999}}}"#,
            &mut st,
        );
        assert!(bad_tur.is_empty());
        assert_eq!(st.malformed_records, 1);

        let bad_cum_nonzero_last = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":999}}}}"#,
            &mut st,
        );
        assert_eq!(bad_cum_nonzero_last.len(), 1);
        assert_eq!(st.malformed_records, 2);
        assert_eq!(st.last_cumulative_usage.unwrap().total_tokens, 110);

        let valid_next = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}}"#,
            &mut st,
        );
        assert_eq!(valid_next.len(), 1);
        assert_eq!(st.malformed_records, 2);
        assert_eq!(st.last_cumulative_usage.unwrap().total_tokens, 220);

        let mut fork_st = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00.000Z","payload":{"id":"child-500","forked_from_id":"parent-500"}}"#,
            &mut fork_st,
        );
        assert_eq!(fork_st.parent_session_id.as_deref(), Some("parent-500"));
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.010Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut fork_st,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.020Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1100},"total_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1100}}}}"#,
                &mut fork_st,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T09:59:59.500Z","payload":{"response_id":"resp-old-parent","usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut fork_st,
            )
            .is_empty()
        );
        let child_500ms = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:00.500Z","payload":{"response_id":"resp-child-fast","usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330}}}"#,
            &mut fork_st,
        );
        assert_eq!(child_500ms.len(), 1);
        assert_eq!(
            child_500ms[0].dedupe_key.as_deref(),
            Some("codex:child-500:resp-child-fast")
        );
        assert_eq!(fork_st.last_cumulative_usage.unwrap().total_tokens, 1650);

        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01.000Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut fork_st,
        );
        let post_fold_tc = parse_codex_line(
            r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:01.500Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220},"total_token_usage":{"input_tokens":1700,"cached_input_tokens":0,"output_tokens":170,"total_tokens":1870}}}}"#,
            &mut fork_st,
        );
        assert_eq!(post_fold_tc.len(), 1);
        assert_eq!(fork_st.malformed_records, 0);
    }

    #[test]
    fn r13_codex_idless_duplicate_counts_ledger_replay_fork_clear_and_unreported_cap() {
        let mut st_idless = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-idl"}}"#,
            &mut st_idless,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_idless,
        );
        for (ts_tur, ts_tc) in [
            ("2026-11-18T10:00:02Z", "2026-11-18T10:00:03Z"),
            ("2026-11-18T10:00:04Z", "2026-11-18T10:00:05Z"),
        ] {
            let tur = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":\"{ts_tur}\",\"payload\":{{\"usage\":{{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":10,\"total_tokens\":110}}}}}}"
            );
            assert!(parse_codex_line(&tur, &mut st_idless).is_empty());
            let tc = format!(
                "{{\"type\":\"event_msg\",\"timestamp\":\"{ts_tc}\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":10,\"total_tokens\":110}}}}}}}}"
            );
            let emitted = parse_codex_line(&tc, &mut st_idless);
            assert_eq!(emitted.len(), 1);
            assert_eq!(emitted[0].totals.total_tokens(), 110);
        }

        let mut st_ledger = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-led"}}"#,
            &mut st_ledger,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_ledger,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:02Z","payload":{"response_id":"r1","usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":50,"total_tokens":550}}}"#,
                &mut st_ledger,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:03Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":50,"total_tokens":550},"total_token_usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":50,"total_tokens":550}}}}"#,
                &mut st_ledger,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:04Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
                &mut st_ledger,
            )
            .is_empty()
        );
        assert_eq!(st_ledger.malformed_records, 1);
        assert_eq!(st_ledger.last_cumulative_usage.unwrap().total_tokens, 550);

        let mut st_fork_clear = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00.000Z","payload":{"id":"child-clr","forked_from_id":"parent-clr"}}"#,
            &mut st_fork_clear,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:00.010Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_fork_clear,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:00.020Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1100},"total_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":100,"total_tokens":1100}}}}"#,
                &mut st_fork_clear,
            )
            .is_empty()
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:00.050Z","payload":{"response_id":"resp-child-1","usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut st_fork_clear,
            )
            .len(),
            1
        );
        assert!(!st_fork_clear.suppressing_fork_copies);

        let mut st_cap = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-cap"}}"#,
            &mut st_cap,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_cap,
        );
        let total_idless = MAX_UNREPORTED_REQUESTS + 32;
        let mut expected_tokens = 0u64;
        let mut emitted_all = Vec::new();
        for i in 0..total_idless {
            let inp = 10 + i as u64;
            let tot = inp + 1;
            expected_tokens += tot;
            let line = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":{},\"payload\":{{\"usage\":{{\"input_tokens\":{inp},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{tot}}}}}}}",
                1_795_000_000_000i64 + i as i64 * 10,
            );
            emitted_all.extend(parse_codex_line(&line, &mut st_cap));
        }
        assert_eq!(st_cap.unreported_requests.len(), MAX_UNREPORTED_REQUESTS);
        assert_eq!(emitted_all.len(), 32);
        let keyed_tail = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":1795000999000,"payload":{"response_id":"resp-after-cap","usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55}}}"#,
            &mut st_cap,
        );
        emitted_all.extend(keyed_tail);
        assert_eq!(emitted_all.len(), total_idless + 1);
        let got_tokens: u64 = emitted_all.iter().map(|r| r.totals.total_tokens()).sum();
        assert_eq!(got_tokens, expected_tokens + 55);

        let mut st_cap_tc = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-cap-tc"}}"#,
            &mut st_cap_tc,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_cap_tc,
        );
        let mut tc_emitted = Vec::new();
        let n_tc = MAX_UNREPORTED_REQUESTS + 5;
        let mut sum_in = 0u64;
        let mut sum_out = 0u64;
        for i in 0..n_tc {
            sum_in += 20;
            sum_out += 2;
            let line = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":{},\"payload\":{{\"usage\":{{\"input_tokens\":20,\"cached_input_tokens\":0,\"output_tokens\":2,\"total_tokens\":22}}}}}}",
                1_795_000_000_000i64 + i as i64 * 10,
            );
            tc_emitted.extend(parse_codex_line(&line, &mut st_cap_tc));
        }
        let tc_line = format!(
            "{{\"type\":\"event_msg\",\"timestamp\":1795000999000,\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":20,\"cached_input_tokens\":0,\"output_tokens\":2,\"total_tokens\":22}},\"total_token_usage\":{{\"input_tokens\":{sum_in},\"cached_input_tokens\":0,\"output_tokens\":{sum_out},\"total_tokens\":{}}}}}}}}}",
            sum_in + sum_out
        );
        tc_emitted.extend(parse_codex_line(&tc_line, &mut st_cap_tc));
        assert_eq!(tc_emitted.len(), n_tc);
        assert_eq!(
            tc_emitted
                .iter()
                .map(|r| r.totals.total_tokens())
                .sum::<u64>(),
            sum_in + sum_out
        );
        assert_eq!(st_cap_tc.malformed_records, 0);

        let mut st_mal = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-mal"}}"#,
            &mut st_mal,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st_mal,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:05Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
                &mut st_mal,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":"2026-11-18T10:00:06Z","payload":{"usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":55}}}"#,
                &mut st_mal,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:07Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":999},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
                &mut st_mal,
            )
            .is_empty()
        );
        assert_eq!(st_mal.unreported_requests.len(), 1);
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":"2026-11-18T10:00:02Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"cached_input_tokens":0,"output_tokens":5,"total_tokens":999},"total_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}}"#,
                &mut st_mal,
            )
            .is_empty()
        );
        assert_eq!(st_mal.last_cumulative_usage.unwrap().total_tokens, 110);
        assert_eq!(st_mal.unreported_requests.len(), 1);
    }

    #[test]
    fn lagging_token_counts_after_eviction_preserve_pending_and_totals() {
        let mut st = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-lag"}}"#,
            &mut st,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex","cwd":"/Users/dev/app"}}"#,
            &mut st,
        );

        let total_reqs = MAX_UNREPORTED_REQUESTS + 2;
        let mut emitted = Vec::new();
        let mut inputs = Vec::with_capacity(total_reqs);
        for i in 0..total_reqs {
            let inp = 10 + i as u64;
            inputs.push(inp);
            let tot = inp + 1;
            let line = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":{},\"payload\":{{\"usage\":{{\"input_tokens\":{inp},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{tot}}}}}}}",
                1_795_000_000_000i64 + i as i64 * 10,
            );
            emitted.extend(parse_codex_line(&line, &mut st));
        }
        assert_eq!(emitted.len(), 2);
        assert_eq!(st.unreported_requests.len(), MAX_UNREPORTED_REQUESTS);
        assert!(Arc::ptr_eq(
            &st.unreported_requests[0].model,
            &st.unreported_requests[1].model
        ));

        let r1_in = inputs[0];
        let tc1 = format!(
            "{{\"type\":\"event_msg\",\"timestamp\":1795000100000,\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":{r1_in},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{}}},\"total_token_usage\":{{\"input_tokens\":{r1_in},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{}}}}}}}}}",
            r1_in + 1,
            r1_in + 1
        );
        assert!(parse_codex_line(&tc1, &mut st).is_empty());
        assert_eq!(st.unreported_requests.len(), MAX_UNREPORTED_REQUESTS);
        assert_eq!(st.emitted_unreported_usage.unwrap().input_tokens, inputs[1]);
        assert_eq!(st.malformed_records, 0);

        let r12_in = inputs[0] + inputs[1];
        let tc2 = format!(
            "{{\"type\":\"event_msg\",\"timestamp\":1795000200000,\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":{},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{}}},\"total_token_usage\":{{\"input_tokens\":{r12_in},\"cached_input_tokens\":0,\"output_tokens\":2,\"total_tokens\":{}}}}}}}}}",
            inputs[1],
            inputs[1] + 1,
            r12_in + 2
        );
        assert!(parse_codex_line(&tc2, &mut st).is_empty());
        assert_eq!(st.unreported_requests.len(), MAX_UNREPORTED_REQUESTS);
        assert!(st.emitted_unreported_usage.is_none());
        assert_eq!(st.malformed_records, 0);

        let r123_in = r12_in + inputs[2];
        let tc3 = format!(
            "{{\"type\":\"event_msg\",\"timestamp\":1795000300000,\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":{},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{}}},\"total_token_usage\":{{\"input_tokens\":{r123_in},\"cached_input_tokens\":0,\"output_tokens\":3,\"total_tokens\":{}}}}}}}}}",
            inputs[2],
            inputs[2] + 1,
            r123_in + 3
        );
        let out3 = parse_codex_line(&tc3, &mut st);
        assert_eq!(out3.len(), 1);
        assert_eq!(out3[0].totals.uncached_input_tokens, inputs[2]);
        assert_eq!(st.unreported_requests.len(), MAX_UNREPORTED_REQUESTS - 1);
        emitted.extend(out3);

        let sum_in: u64 = inputs.iter().sum();
        let sum_out = total_reqs as u64;
        let last_in = *inputs.last().unwrap();
        let tc_final = format!(
            "{{\"type\":\"event_msg\",\"timestamp\":1795000400000,\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":{last_in},\"cached_input_tokens\":0,\"output_tokens\":1,\"total_tokens\":{}}},\"total_token_usage\":{{\"input_tokens\":{sum_in},\"cached_input_tokens\":0,\"output_tokens\":{sum_out},\"total_tokens\":{}}}}}}}}}",
            last_in + 1,
            sum_in + sum_out
        );
        emitted.extend(parse_codex_line(&tc_final, &mut st));

        assert_eq!(emitted.len(), total_reqs);
        assert!(st.unreported_requests.is_empty());
        assert_eq!(st.malformed_records, 0);
        let got_tokens: u64 = emitted.iter().map(|r| r.totals.total_tokens()).sum();
        assert_eq!(got_tokens, sum_in + sum_out);
    }

    #[test]
    fn oversized_codex_metadata_ignored_cleanly() {
        let mut st = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-bound"}}"#,
            &mut st,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            &mut st,
        );
        let huge_model = "m".repeat(MAX_CODEX_META_BYTES + 64);
        let line_huge_model = format!(
            "{{\"type\":\"turn_context\",\"timestamp\":\"2026-11-18T10:00:02Z\",\"payload\":{{\"model\":\"{huge_model}\"}}}}"
        );
        parse_codex_line(&line_huge_model, &mut st);
        assert_eq!(st.model, "gpt-5.3-codex");

        let huge_resp = "r".repeat(MAX_CODEX_META_BYTES + 64);
        let line_huge_resp = format!(
            "{{\"type\":\"token_usage_record\",\"timestamp\":\"2026-11-18T10:00:03Z\",\"payload\":{{\"response_id\":\"{huge_resp}\",\"usage\":{{\"input_tokens\":50,\"cached_input_tokens\":0,\"output_tokens\":5,\"total_tokens\":55}}}}}}"
        );
        assert!(parse_codex_line(&line_huge_resp, &mut st).is_empty());
        assert!(st.unreported_requests.is_empty());
        assert_eq!(st.malformed_records, 1);
    }

    #[test]
    fn lagging_initial_zero_last_and_single_pending_metadata_preserved() {
        let mut st = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-init-lag"}}"#,
            &mut st,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"model-a"}}"#,
            &mut st,
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000001000,"payload":{"usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}"#,
                &mut st,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000002000,"payload":{"usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":20,"total_tokens":220}}}"#,
                &mut st,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000003000,"payload":{"usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330}}}"#,
                &mut st,
            )
            .is_empty()
        );

        let r1 = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000004000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
            &mut st,
        );
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].totals.total_tokens(), 110);
        assert_eq!(st.unreported_requests.len(), 2);
        assert_eq!(st.malformed_records, 0);

        let r2 = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000005000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"total_tokens":0},"total_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330}}}}"#,
            &mut st,
        );
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].totals.total_tokens(), 220);
        assert_eq!(st.unreported_requests.len(), 1);
        assert_eq!(st.malformed_records, 0);

        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:06Z","payload":{"model":"model-b"}}"#,
            &mut st,
        );
        let r3 = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000007000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":30,"total_tokens":330},"total_token_usage":{"input_tokens":600,"cached_input_tokens":0,"output_tokens":60,"total_tokens":660}}}}"#,
            &mut st,
        );
        assert_eq!(r3.len(), 1);
        assert_eq!(r3[0].totals.total_tokens(), 330);
        assert_eq!(r3[0].model.as_ref(), "model-a");
        assert!(st.unreported_requests.is_empty());
        assert_eq!(st.malformed_records, 0);
    }

    #[test]
    fn r17_codex_prefix_plus_last_lagging_pending_and_chunked_parity() {
        let mut st_pl = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-pl"}}"#,
            &mut st_pl,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"model-1"}}"#,
            &mut st_pl,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#,
                &mut st_pl,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000002000,"payload":{"usage":{"input_tokens":9,"cached_input_tokens":0,"output_tokens":1,"total_tokens":10}}}"#,
                &mut st_pl,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000003000,"payload":{"usage":{"input_tokens":36,"cached_input_tokens":0,"output_tokens":4,"total_tokens":40}}}"#,
                &mut st_pl,
            )
            .is_empty()
        );
        let bridged = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000004000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":18,"cached_input_tokens":0,"output_tokens":2,"total_tokens":20},"total_token_usage":{"input_tokens":117,"cached_input_tokens":0,"output_tokens":13,"total_tokens":130}}}}"#,
            &mut st_pl,
        );
        assert_eq!(bridged.len(), 2);
        assert_eq!(bridged[0].totals.total_tokens(), 10);
        assert_eq!(bridged[1].totals.total_tokens(), 20);
        assert_eq!(st_pl.unreported_requests.len(), 1);
        assert_eq!(st_pl.unreported_requests[0].usage.total_tokens, 40);

        let mut st_lag = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-lag"}}"#,
            &mut st_lag,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"model-1"}}"#,
            &mut st_lag,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#,
                &mut st_lag,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000002000,"payload":{"usage":{"input_tokens":45,"cached_input_tokens":0,"output_tokens":5,"total_tokens":50}}}"#,
                &mut st_lag,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000003000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#,
                &mut st_lag,
            )
            .is_empty()
        );
        assert_eq!(st_lag.unreported_requests.len(), 1);
        assert_eq!(st_lag.unreported_requests[0].usage.total_tokens, 50);

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000004000,"payload":{"usage":{"input_tokens":18,"cached_input_tokens":0,"output_tokens":2,"total_tokens":20}}}"#,
                &mut st_lag,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000005000,"payload":{"usage":{"input_tokens":27,"cached_input_tokens":0,"output_tokens":3,"total_tokens":30}}}"#,
                &mut st_lag,
            )
            .is_empty()
        );
        st_lag.unreported_requests.pop_front();
        let restarted_lag = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000006000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":18,"cached_input_tokens":0,"output_tokens":2,"total_tokens":20},"total_token_usage":{"input_tokens":18,"cached_input_tokens":0,"output_tokens":2,"total_tokens":20}}}}"#,
            &mut st_lag,
        );
        assert_eq!(restarted_lag.len(), 1);
        assert_eq!(restarted_lag[0].totals.total_tokens(), 20);
        assert_eq!(st_lag.unreported_requests.len(), 1);
        assert_eq!(st_lag.unreported_requests[0].usage.total_tokens, 30);

        let mut st_meta = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-meta"}}"#,
            &mut st_meta,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"model-old"}}"#,
            &mut st_meta,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#,
                &mut st_meta,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000002000,"payload":{"usage":{"input_tokens":9,"cached_input_tokens":0,"output_tokens":1,"total_tokens":10}}}"#,
                &mut st_meta,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000003000,"payload":{"usage":{"input_tokens":18,"cached_input_tokens":0,"output_tokens":2,"total_tokens":20}}}"#,
                &mut st_meta,
            )
            .is_empty()
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:04Z","payload":{"model":"model-new"}}"#,
            &mut st_meta,
        );
        let tail_meta = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000005000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":18,"cached_input_tokens":0,"output_tokens":2,"total_tokens":20},"total_token_usage":{"input_tokens":117,"cached_input_tokens":0,"output_tokens":13,"total_tokens":130}}}}"#,
            &mut st_meta,
        );
        assert_eq!(tail_meta.len(), 2);
        assert_eq!(tail_meta[0].model.as_ref(), "model-old");
        assert_eq!(tail_meta[1].model.as_ref(), "model-old");
        assert_eq!(tail_meta[1].timestamp_ms, 1795000003000);

        let lines = [
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-chunk"}}"#,
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"gpt-5.3-codex"}}"#,
            r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100},"total_token_usage":{"input_tokens":90,"cached_input_tokens":0,"output_tokens":10,"total_tokens":100}}}}"#,
            r#"{"type":"token_usage_record","timestamp":1795000002000,"payload":{"usage":{"input_tokens":45,"cached_input_tokens":0,"output_tokens":5,"total_tokens":50}}}"#,
            r#"{"type":"event_msg","timestamp":1795000003000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":45,"cached_input_tokens":0,"output_tokens":5,"total_tokens":50},"total_token_usage":{"input_tokens":135,"cached_input_tokens":0,"output_tokens":15,"total_tokens":150}}}}"#,
        ];
        let tmp =
            std::env::temp_dir().join(format!("ai_usage_codex_chunk_{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let mut inc_state = CodexScanState::default();
        let mut inc_recs = Vec::new();
        let mut offset = 0u64;
        let mut guard: Option<u64> = None;
        let mut content = String::new();
        for line in lines {
            content.push_str(line);
            content.push('\n');
            std::fs::write(&tmp, &content).unwrap();
            let res = crate::usage::transcript::read_transcript_file_stateful(
                &tmp,
                CODEX_MARKERS,
                offset,
                guard,
                &mut inc_state,
                |s| *s = CodexScanState::default(),
                parse_codex_line,
            )
            .unwrap();
            assert!(!res.reset_occurred);
            offset = res.next_offset;
            guard = res.guard_hash;
            inc_recs.extend(res.records);
        }
        let mut full_state = CodexScanState::default();
        let full_res = crate::usage::transcript::read_transcript_file_stateful(
            &tmp,
            CODEX_MARKERS,
            0,
            None,
            &mut full_state,
            |s| *s = CodexScanState::default(),
            parse_codex_line,
        )
        .unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(inc_recs.len(), full_res.records.len());
        let inc_tot: u64 = inc_recs.iter().map(|r| r.totals.total_tokens()).sum();
        let full_tot: u64 = full_res
            .records
            .iter()
            .map(|r| r.totals.total_tokens())
            .sum();
        assert_eq!(inc_tot, full_tot);
        assert_eq!(inc_tot, 150);
    }

    #[test]
    fn r18_codex_exact_prefix_precedence_last_gt_tail_and_reconciled_prefix_or_middle_drain() {
        let mut st_pref = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-pref"}}"#,
            &mut st_pref,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"m1"}}"#,
            &mut st_pref,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100}}}}"#,
                &mut st_pref,
            )
            .len(),
            1
        );
        for (ts, inp) in [
            (1795000002000i64, 10u64),
            (1795000003000, 20),
            (1795000004000, 40),
        ] {
            let line = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":{ts},\"payload\":{{\"usage\":{{\"input_tokens\":{inp},\"cached_input_tokens\":0,\"output_tokens\":0,\"total_tokens\":{inp}}}}}}}"
            );
            assert!(parse_codex_line(&line, &mut st_pref).is_empty());
        }
        let bridged = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000005000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":20,"cached_input_tokens":0,"output_tokens":0,"total_tokens":20},"total_token_usage":{"input_tokens":130,"cached_input_tokens":0,"output_tokens":0,"total_tokens":130}}}}"#,
            &mut st_pref,
        );
        assert_eq!(bridged.len(), 2);
        assert_eq!(bridged[0].totals.total_tokens(), 10);
        assert_eq!(bridged[1].totals.total_tokens(), 20);
        assert_eq!(st_pref.unreported_requests.len(), 1);
        assert_eq!(st_pref.unreported_requests[0].usage.total_tokens, 40);

        let mut st_gt = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-gt"}}"#,
            &mut st_gt,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"m1"}}"#,
            &mut st_gt,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100}}}}"#,
                &mut st_gt,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000002000,"payload":{"usage":{"input_tokens":20,"cached_input_tokens":0,"output_tokens":0,"total_tokens":20}}}"#,
                &mut st_gt,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000003000,"payload":{"usage":{"input_tokens":30,"cached_input_tokens":0,"output_tokens":0,"total_tokens":30}}}"#,
                &mut st_gt,
            )
            .is_empty()
        );
        let gt_recs = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000004000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":40,"cached_input_tokens":0,"output_tokens":0,"total_tokens":40},"total_token_usage":{"input_tokens":150,"cached_input_tokens":0,"output_tokens":0,"total_tokens":150}}}}"#,
            &mut st_gt,
        );
        assert_eq!(gt_recs.len(), 2);
        assert_eq!(gt_recs[0].totals.total_tokens(), 20);
        assert_eq!(gt_recs[1].totals.total_tokens(), 30);
        assert!(st_gt.unreported_requests.is_empty());
        assert_eq!(st_gt.malformed_records, 0);

        let mut st_rec = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-rec"}}"#,
            &mut st_rec,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"m-old"}}"#,
            &mut st_rec,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000001000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100}}}}"#,
                &mut st_rec,
            )
            .len(),
            1
        );
        for (ts, inp) in [
            (1795000002000i64, 10u64),
            (1795000003000, 20),
            (1795000004000, 40),
        ] {
            let line = format!(
                "{{\"type\":\"token_usage_record\",\"timestamp\":{ts},\"payload\":{{\"usage\":{{\"input_tokens\":{inp},\"cached_input_tokens\":0,\"output_tokens\":0,\"total_tokens\":{inp}}}}}}}"
            );
            assert!(parse_codex_line(&line, &mut st_rec).is_empty());
        }
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:05Z","payload":{"model":"m-new"}}"#,
            &mut st_rec,
        );
        let rec_pref = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000006000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":30,"cached_input_tokens":0,"output_tokens":0,"total_tokens":30},"total_token_usage":{"input_tokens":130,"cached_input_tokens":0,"output_tokens":0,"total_tokens":130}}}}"#,
            &mut st_rec,
        );
        assert_eq!(rec_pref.len(), 2);
        assert_eq!(rec_pref[0].model.as_ref(), "m-old");
        assert_eq!(rec_pref[1].model.as_ref(), "m-old");
        assert_eq!(st_rec.unreported_requests.len(), 1);
        assert_eq!(st_rec.unreported_requests[0].usage.total_tokens, 40);

        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000007000,"payload":{"usage":{"input_tokens":25,"cached_input_tokens":0,"output_tokens":0,"total_tokens":25}}}"#,
                &mut st_rec,
            )
            .is_empty()
        );
        let rec_mid = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000008000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":25,"cached_input_tokens":0,"output_tokens":0,"total_tokens":25},"total_token_usage":{"input_tokens":155,"cached_input_tokens":0,"output_tokens":0,"total_tokens":155}}}}"#,
            &mut st_rec,
        );
        assert_eq!(rec_mid.len(), 1);
        assert_eq!(rec_mid[0].totals.total_tokens(), 25);
        assert_eq!(st_rec.unreported_requests.len(), 1);
        assert_eq!(st_rec.unreported_requests[0].usage.total_tokens, 40);

        let keyed_after_stale = parse_codex_line(
            r#"{"type":"token_usage_record","timestamp":1795000009000,"payload":{"response_id":"resp-keyed-1","usage":{"input_tokens":15,"cached_input_tokens":0,"output_tokens":0,"total_tokens":15}}}"#,
            &mut st_rec,
        );
        assert_eq!(keyed_after_stale.len(), 1);
        assert_eq!(keyed_after_stale[0].totals.total_tokens(), 15);
        assert!(st_rec.unreported_requests.is_empty());
        assert_eq!(st_rec.malformed_records, 1);
        assert_eq!(
            st_rec.last_cumulative_usage.map(|u| u.total_tokens),
            Some(170)
        );

        let mut st_rst = CodexScanState::default();
        parse_codex_line(
            r#"{"type":"session_meta","timestamp":"2026-11-18T10:00:00Z","payload":{"id":"s-rst"}}"#,
            &mut st_rst,
        );
        parse_codex_line(
            r#"{"type":"turn_context","timestamp":"2026-11-18T10:00:01Z","payload":{"model":"m1"}}"#,
            &mut st_rst,
        );
        assert_eq!(
            parse_codex_line(
                r#"{"type":"event_msg","timestamp":1795000005000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100},"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":0,"total_tokens":100}}}}"#,
                &mut st_rst,
            )
            .len(),
            1
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000004000,"payload":{"usage":{"input_tokens":40,"cached_input_tokens":0,"output_tokens":0,"total_tokens":40}}}"#,
                &mut st_rst,
            )
            .is_empty()
        );
        assert!(
            parse_codex_line(
                r#"{"type":"token_usage_record","timestamp":1795000006000,"payload":{"usage":{"input_tokens":25,"cached_input_tokens":0,"output_tokens":0,"total_tokens":25}}}"#,
                &mut st_rst,
            )
            .is_empty()
        );
        let rst_recs = parse_codex_line(
            r#"{"type":"event_msg","timestamp":1795000007000,"payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":25,"cached_input_tokens":0,"output_tokens":0,"total_tokens":25},"total_token_usage":{"input_tokens":25,"cached_input_tokens":0,"output_tokens":0,"total_tokens":25}}}}"#,
            &mut st_rst,
        );
        assert_eq!(rst_recs.len(), 1);
        assert_eq!(rst_recs[0].totals.total_tokens(), 25);
        assert!(st_rst.unreported_requests.is_empty());
        assert_eq!(st_rst.malformed_records, 1);
    }
}
