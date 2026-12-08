use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const UNASSIGNED_PROJECT_KEY: &str = "__unassigned__";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageProviderKind {
    Claude,
    Antigravity,
    Codex,
    OpenCode,
    Grok,
    Pi,
    Muse,
}

impl UsageProviderKind {
    pub const LOCAL_SCANNED: &'static [UsageProviderKind] = &[
        UsageProviderKind::Claude,
        UsageProviderKind::Antigravity,
        UsageProviderKind::Codex,
        UsageProviderKind::OpenCode,
        UsageProviderKind::Grok,
        UsageProviderKind::Pi,
        UsageProviderKind::Muse,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Grok => "grok",
            Self::Pi => "pi",
            Self::Muse => "muse",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "antigravity" => Some(Self::Antigravity),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            "grok" => Some(Self::Grok),
            "pi" => Some(Self::Pi),
            "muse" => Some(Self::Muse),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Antigravity => "Antigravity",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Grok => "Grok Build",
            Self::Pi => "Pi",
            Self::Muse => "Muse Code",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageSpeed {
    #[default]
    Standard,
    Fast,
    Ultrafast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct UsageTokenTotals {
    pub uncached_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
}

impl UsageTokenTotals {
    pub fn total_tokens(self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.cache_creation_tokens)
            .saturating_add(self.output_tokens)
    }

    pub fn prompt_tokens(self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.cache_creation_tokens)
    }

    pub fn add_assign(&mut self, other: UsageTokenTotals) {
        self.uncached_input_tokens = self
            .uncached_input_tokens
            .saturating_add(other.uncached_input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }
}

#[derive(Debug, Clone)]
pub struct UsageRecord {
    pub provider: UsageProviderKind,
    pub timestamp_ms: i64,
    pub model: Arc<str>,
    pub rate_model: Option<Arc<str>>,
    pub session_id: Arc<str>,
    pub project: Option<Arc<str>>,
    pub totals: UsageTokenTotals,
    pub cache_creation_1h_tokens: u64,
    pub reported_cost_usd: Option<f64>,
    pub speed: UsageSpeed,
    pub dedupe_key: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageMetric {
    Cost,
    Tokens,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BreakdownMode {
    Model,
    Project,
    Time,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartMode {
    #[default]
    Periodic,
    Cumulative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartStyle {
    #[default]
    Line,
    Bar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChartStacking {
    #[default]
    Unstacked,
    Stacked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChartResolution {
    Hour,
    Day,
    Week,
    Month,
}

impl ChartResolution {
    pub fn period_noun(self) -> &'static str {
        match self {
            Self::Hour => "Hour",
            Self::Day => "Day",
            Self::Week => "Week",
            Self::Month => "Month",
        }
    }

    pub fn adjective(self) -> &'static str {
        match self {
            Self::Hour => "Hourly",
            Self::Day => "Daily",
            Self::Week => "Weekly",
            Self::Month => "Monthly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowPreset {
    Past24h,
    Days7,
    Days30,
    Days90,
    Months6,
    Year1,
    AllTime,
    Custom,
}

impl WindowPreset {
    pub const PRESET_PILLS: &'static [WindowPreset] = &[
        WindowPreset::Past24h,
        WindowPreset::Days7,
        WindowPreset::Days30,
        WindowPreset::Days90,
        WindowPreset::Months6,
        WindowPreset::Year1,
        WindowPreset::AllTime,
        WindowPreset::Custom,
    ];

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Past24h => "24h",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::Days90 => "90d",
            Self::Months6 => "6m",
            Self::Year1 => "1y",
            Self::AllTime => "All",
            Self::Custom => "Custom",
        }
    }

    pub fn fixed_days(self) -> Option<i64> {
        match self {
            Self::Past24h => Some(1),
            Self::Days7 => Some(7),
            Self::Days30 => Some(30),
            Self::Days90 => Some(90),
            Self::Months6 => Some(180),
            Self::Year1 => Some(365),
            Self::AllTime | Self::Custom => None,
        }
    }

    pub fn is_hourly(self) -> bool {
        matches!(self, Self::Past24h)
    }

    pub fn index(self) -> usize {
        match self {
            Self::Past24h => 0,
            Self::Days7 => 1,
            Self::Days30 => 2,
            Self::Days90 => 3,
            Self::Months6 => 4,
            Self::Year1 => 5,
            Self::AllTime => 6,
            Self::Custom => 7,
        }
    }

    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Past24h,
            1 => Self::Days7,
            2 => Self::Days30,
            3 => Self::Days90,
            4 => Self::Months6,
            5 => Self::Year1,
            6 => Self::AllTime,
            _ => Self::Custom,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageWindow {
    pub preset: WindowPreset,
    pub resolution: ChartResolution,
    /// Inclusive start day in local timezone (`YYYY-MM-DD`).
    pub since_day: String,
    /// Inclusive end day in local timezone (`YYYY-MM-DD`).
    pub until_day: String,
    /// For hourly windows: exact inclusive start timestamp (ms).
    pub since_time_ms: Option<i64>,
    /// For hourly windows: exact exclusive end timestamp (ms).
    pub until_time_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CategoryCost {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
    pub unsplit: f64,
}

pub(crate) fn saturating_add_f64(acc: &mut f64, delta: f64) {
    if !delta.is_finite() {
        return;
    }
    let next = *acc + delta;
    *acc = if next.is_finite() { next } else { f64::MAX };
}

impl CategoryCost {
    pub fn add_assign(&mut self, other: CategoryCost) {
        saturating_add_f64(&mut self.input, other.input);
        saturating_add_f64(&mut self.cache_read, other.cache_read);
        saturating_add_f64(&mut self.cache_write, other.cache_write);
        saturating_add_f64(&mut self.output, other.output);
        saturating_add_f64(&mut self.unsplit, other.unsplit);
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SpeedCost {
    pub standard: f64,
    pub fast: f64,
    pub ultrafast: f64,
    pub premium: f64,
}

impl SpeedCost {
    pub fn add_assign(&mut self, other: SpeedCost) {
        saturating_add_f64(&mut self.standard, other.standard);
        saturating_add_f64(&mut self.fast, other.fast);
        saturating_add_f64(&mut self.ultrafast, other.ultrafast);
        saturating_add_f64(&mut self.premium, other.premium);
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CostQuality {
    pub provider_reported_records: u64,
    pub model_priced_records: u64,
    pub unpriced_records: u64,
    pub cache_savings_usd: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PeriodProviderValue {
    pub cost_usd: f64,
    pub total_tokens: u64,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ProviderTotals {
    pub provider: UsageProviderKind,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub records: u64,
    pub sessions: u64,
    pub cost_share: f64,
    pub token_share: f64,
}

#[derive(Debug, Clone)]
pub struct ModelTotals {
    pub model: String,
    pub provider: UsageProviderKind,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub tokens: UsageTokenTotals,
    pub records: u64,
    pub unpriced_records: u64,
    pub unpriced_tokens: u64,
    pub cost_share: f64,
    pub token_share: f64,
}

impl ModelTotals {
    pub fn is_cost_unknown(&self) -> bool {
        self.records > 0 && self.unpriced_records >= self.records
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        let input = self.tokens.prompt_tokens();
        if input == 0 {
            None
        } else {
            Some(self.tokens.cached_input_tokens as f64 / input as f64)
        }
    }

    pub fn cost_per_million_tokens(&self) -> Option<f64> {
        let priced_tokens = self.total_tokens.saturating_sub(self.unpriced_tokens);
        if priced_tokens == 0 || self.is_cost_unknown() {
            None
        } else {
            Some((self.cost_usd / priced_tokens as f64) * 1_000_000.0)
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ProjectTotals {
    pub project_key: String,
    pub display_name: String,
    pub display_path: Option<String>,
    pub providers: Vec<UsageProviderKind>,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub tokens: UsageTokenTotals,
    pub records: u64,
    pub sessions: u64,
    pub cost_share: f64,
    pub token_share: f64,
}

#[derive(Debug, Clone)]
pub struct DailyTotals {
    pub day: String,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub by_provider: BTreeMap<UsageProviderKind, PeriodProviderValue>,
}

#[derive(Debug, Clone)]
pub struct HourlyTotals {
    pub hour_start_ms: i64,
    pub cost_usd: f64,
    pub total_tokens: u64,
    pub by_provider: BTreeMap<UsageProviderKind, PeriodProviderValue>,
}

#[derive(Debug, Clone)]
pub struct UsageBucket {
    pub day: String,
    pub hour_start_ms: Option<i64>,
    pub provider: UsageProviderKind,
    pub model: String,
    pub project: Option<String>,
    pub totals: UsageTokenTotals,
    pub cost_usd: f64,
    pub cache_savings_usd: f64,
    pub category_cost: CategoryCost,
    pub speed_cost: SpeedCost,
    pub records: u64,
    pub unpriced_records: u64,
    pub unpriced_tokens: u64,
    pub provider_reported_records: u64,
    pub sessions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSourceState {
    Ok,
    Missing,
    Partial,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSourceStatus {
    pub provider: UsageProviderKind,
    pub state: ProviderSourceState,
    pub files_scanned: usize,
    pub malformed_records: u64,
    pub message: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct MergedUsage {
    pub cost_usd: f64,
    pub totals: UsageTokenTotals,
    pub total_tokens: u64,
    pub records: u64,
    pub sessions: u64,
    pub providers: Vec<ProviderTotals>,
    pub models: Vec<ModelTotals>,
    pub projects: Vec<ProjectTotals>,
    pub daily: Vec<DailyTotals>,
    pub hourly: Vec<HourlyTotals>,
    pub cost_quality: CostQuality,
    pub category_cost: CategoryCost,
    pub speed_cost: SpeedCost,
}

impl MergedUsage {
    pub fn provider_totals(&self, provider: UsageProviderKind) -> Option<&ProviderTotals> {
        self.providers.iter().find(|p| p.provider == provider)
    }

    pub fn active_providers_ranked(&self, metric: UsageMetric) -> Vec<UsageProviderKind> {
        let mut active: Vec<UsageProviderKind> = self
            .providers
            .iter()
            .filter(|p| p.total_tokens > 0 || p.cost_usd > 0.0)
            .map(|p| p.provider)
            .collect();
        active.sort_by(|a, b| {
            let pa = self.provider_totals(*a);
            let pb = self.provider_totals(*b);
            match metric {
                UsageMetric::Tokens => pb
                    .map_or(0, |p| p.total_tokens)
                    .cmp(&pa.map_or(0, |p| p.total_tokens)),
                UsageMetric::Cost => pb
                    .map_or(0.0, |p| p.cost_usd)
                    .total_cmp(&pa.map_or(0.0, |p| p.cost_usd)),
            }
            .then_with(|| a.cmp(b))
        });
        active
    }
}

#[derive(Debug, Clone)]
pub struct ViewData {
    pub window: UsageWindow,
    pub periods: Vec<String>,
    pub hours: Vec<i64>,
    pub buckets: Vec<UsageBucket>,
    pub today_buckets: Vec<UsageBucket>,
    pub merged: MergedUsage,
    pub all_projects: Vec<ProjectTotals>,
    pub today_cost_usd: f64,
    pub today_tokens: u64,
    pub today_sessions: u64,
}
