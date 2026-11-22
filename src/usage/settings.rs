use chrono::Datelike;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use super::format::parse_ymd;
use super::types::{BreakdownMode, ChartMode, UsageMetric, UsageProviderKind, WindowPreset};

pub const CURRENT_SETTINGS_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemePreset {
    #[default]
    IrisDark,
    T3ChatDark,
    Dark,
    Light,
}

impl ThemePreset {
    pub const ALL: &'static [ThemePreset] = &[
        ThemePreset::IrisDark,
        ThemePreset::T3ChatDark,
        ThemePreset::Dark,
        ThemePreset::Light,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::IrisDark => "Iris (Dark)",
            Self::T3ChatDark => "T3 Chat (Dark)",
            Self::Dark => "Default Dark",
            Self::Light => "Light",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrayDisplayMode {
    TodayCost,
    TodayTokens,
    #[default]
    ActiveWindow,
    IconOnly,
}

#[allow(dead_code)]
impl TrayDisplayMode {
    pub const ALL: &'static [TrayDisplayMode] = &[
        TrayDisplayMode::ActiveWindow,
        TrayDisplayMode::TodayCost,
        TrayDisplayMode::TodayTokens,
        TrayDisplayMode::IconOnly,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::ActiveWindow => "Match app filters",
            Self::TodayCost => "Today's spend",
            Self::TodayTokens => "Today's tokens",
            Self::IconOnly => "Icon only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoRefreshInterval {
    Off,
    Seconds15,
    #[default]
    Seconds30,
    Minute1,
    Minutes5,
}

#[allow(dead_code)]
impl AutoRefreshInterval {
    pub const ALL: &'static [AutoRefreshInterval] = &[
        AutoRefreshInterval::Off,
        AutoRefreshInterval::Seconds15,
        AutoRefreshInterval::Seconds30,
        AutoRefreshInterval::Minute1,
        AutoRefreshInterval::Minutes5,
    ];

    pub fn duration(self) -> Option<Duration> {
        match self {
            Self::Off => None,
            Self::Seconds15 => Some(Duration::from_secs(15)),
            Self::Seconds30 => Some(Duration::from_secs(30)),
            Self::Minute1 => Some(Duration::from_secs(60)),
            Self::Minutes5 => Some(Duration::from_secs(300)),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Seconds15 => "Every 15s",
            Self::Seconds30 => "Every 30s",
            Self::Minute1 => "Every 1m",
            Self::Minutes5 => "Every 5m",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Seconds15 => "15s",
            Self::Seconds30 => "30s",
            Self::Minute1 => "1m",
            Self::Minutes5 => "5m",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Seconds15,
            Self::Seconds15 => Self::Seconds30,
            Self::Seconds30 => Self::Minute1,
            Self::Minute1 => Self::Minutes5,
            Self::Minutes5 => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_display_scale")]
    pub scale: f64,
    #[serde(default)]
    pub maximized: bool,
}

fn default_display_scale() -> f64 {
    1.0
}

pub type DisplayRect = ((i32, i32), (u32, u32));

#[allow(dead_code)]
impl SavedWindowPlacement {
    pub fn logical_size(&self) -> (f32, f32) {
        let scale = if self.scale.is_finite() {
            self.scale.clamp(0.5, 4.0)
        } else {
            default_display_scale()
        };
        let width = (self.width as f64 / scale).clamp(840.0, 3840.0) as f32;
        let height = (self.height as f64 / scale).clamp(580.0, 2400.0) as f32;
        (width, height)
    }

    pub fn clamp_to_displays(&self, displays: &[DisplayRect]) -> Option<SavedWindowPlacement> {
        if self.width == 0 || self.height == 0 || !self.scale.is_finite() || self.scale <= 0.0 {
            return None;
        }

        if displays.is_empty() {
            return (self.width >= 400 && self.height >= 300).then_some(*self);
        }

        let wx0 = self.x as i64;
        let wy0 = self.y as i64;
        let wx1 = wx0 + self.width as i64;
        let wy1 = wy0 + self.height as i64;

        let visible = displays.iter().any(|&((dx, dy), (dw, dh))| {
            if dw == 0 || dh == 0 {
                return false;
            }
            let dx0 = dx as i64;
            let dy0 = dy as i64;
            let dx1 = dx0 + dw as i64;
            let dy1 = dy0 + dh as i64;

            let overlap_w = wx1.min(dx1) - wx0.max(dx0);
            let overlap_h = wy1.min(dy1) - wy0.max(dy0);
            let top_bar_reachable = wy0 >= dy0 && wy0 < dy1 - 60;

            overlap_w >= 80 && overlap_h >= 60 && top_bar_reachable
        });

        visible.then_some(*self)
    }
}

pub const MAX_PRICE_PER_MILLION_USD: f64 = 1_000_000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPriceOverride {
    pub input_per_million: f64,
    pub output_per_million: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
}

impl ModelPriceOverride {
    pub fn is_valid(&self) -> bool {
        let valid_rate = |v: f64| v.is_finite() && (0.0..=MAX_PRICE_PER_MILLION_USD).contains(&v);
        valid_rate(self.input_per_million)
            && valid_rate(self.output_per_million)
            && self.cache_read_per_million.is_none_or(valid_rate)
            && self.cache_write_per_million.is_none_or(valid_rate)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub settings_version: u32,
    #[serde(default)]
    pub theme: ThemePreset,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    #[serde(default = "default_metric")]
    pub metric: UsageMetric,
    #[serde(default)]
    pub chart_mode: ChartMode,
    #[serde(default = "default_window")]
    pub window: WindowPreset,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_since_day: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_until_day: Option<String>,
    #[serde(default = "default_breakdown")]
    pub breakdown: BreakdownMode,
    #[serde(
        default,
        alias = "selected_project",
        deserialize_with = "deserialize_selected_projects"
    )]
    pub selected_projects: BTreeSet<String>,
    #[serde(default)]
    pub hidden_providers: BTreeSet<UsageProviderKind>,
    #[serde(default)]
    pub price_overrides: BTreeMap<String, ModelPriceOverride>,
    #[serde(default)]
    pub model_aliases: BTreeMap<String, String>,
    /// Days to retain cached usage records from deleted local transcripts.
    /// `None` means unlimited retention.
    #[serde(default = "default_retention_days")]
    pub retention_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_placement: Option<SavedWindowPlacement>,
    #[serde(default)]
    pub tray_display: TrayDisplayMode,
    #[serde(default)]
    pub auto_refresh: AutoRefreshInterval,
    #[serde(default)]
    pub menu_bar_only: bool,
    #[serde(flatten)]
    extra_fields: BTreeMap<String, serde_json::Value>,
    #[serde(skip)]
    save_guard_state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

const SAVE_GUARD_OPEN: u8 = 0;
const SAVE_GUARD_UNBACKED_CORRUPT: u8 = 1;
const SAVE_GUARD_UNREAD_IO_ERROR: u8 = 2;

pub fn default_ui_scale() -> f32 {
    1.15
}

fn default_metric() -> UsageMetric {
    UsageMetric::Tokens
}

fn default_window() -> WindowPreset {
    WindowPreset::Days7
}

fn default_breakdown() -> BreakdownMode {
    BreakdownMode::Model
}

fn deserialize_selected_projects<'de, D>(deserializer: D) -> Result<BTreeSet<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(BTreeSet<String>),
    }

    match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Ok(BTreeSet::new()),
        Some(OneOrMany::One(single)) => {
            let mut set = BTreeSet::new();
            if !single.is_empty() {
                set.insert(single);
            }
            Ok(set)
        }
        Some(OneOrMany::Many(many)) => Ok(many),
    }
}

fn default_retention_days() -> Option<u32> {
    None
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            settings_version: CURRENT_SETTINGS_VERSION,
            theme: ThemePreset::default(),
            ui_scale: default_ui_scale(),
            metric: default_metric(),
            chart_mode: ChartMode::default(),
            window: default_window(),
            custom_since_day: None,
            custom_until_day: None,
            breakdown: default_breakdown(),
            selected_projects: BTreeSet::new(),
            hidden_providers: BTreeSet::new(),
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
            retention_days: default_retention_days(),
            window_placement: None,
            tray_display: TrayDisplayMode::default(),
            auto_refresh: AutoRefreshInterval::default(),
            menu_bar_only: false,
            extra_fields: BTreeMap::new(),
            save_guard_state: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
                SAVE_GUARD_OPEN,
            )),
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AI_USAGE_DATA_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".ai-usage")
}

pub fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

impl AppSettings {
    fn sanitize(&mut self) {
        if self.settings_version < CURRENT_SETTINGS_VERSION {
            if self.tray_display == TrayDisplayMode::TodayCost {
                self.tray_display = TrayDisplayMode::ActiveWindow;
            }
            self.settings_version = CURRENT_SETTINGS_VERSION;
        }

        if !self.ui_scale.is_finite() {
            self.ui_scale = default_ui_scale();
        } else {
            self.ui_scale = self.ui_scale.clamp(0.85, 1.60);
        }

        if let Some(mut placement) = self.window_placement {
            if placement.width == 0
                || placement.height == 0
                || !placement.scale.is_finite()
                || placement.scale <= 0.0
            {
                self.window_placement = None;
            } else {
                placement.scale = placement.scale.clamp(0.5, 4.0);
                self.window_placement = Some(placement);
            }
        }

        let clean_day = |opt: &Option<String>| {
            opt.as_deref()
                .and_then(parse_ymd)
                .filter(|d| (2000..=2100).contains(&d.year()))
                .map(|d| d.format("%Y-%m-%d").to_string())
        };
        let valid_since = clean_day(&self.custom_since_day);
        let valid_until = clean_day(&self.custom_until_day);
        match (valid_since, valid_until) {
            (Some(s), Some(u)) if s <= u => {
                self.custom_since_day = Some(s);
                self.custom_until_day = Some(u);
            }
            (Some(s), Some(u)) => {
                self.custom_since_day = Some(u);
                self.custom_until_day = Some(s);
            }
            (s, u) => {
                self.custom_since_day = s;
                self.custom_until_day = u;
            }
        }

        if self.retention_days == Some(0) {
            self.retention_days = None;
        }

        let raw_overrides = std::mem::take(&mut self.price_overrides);
        let mut clean_overrides: BTreeMap<String, ModelPriceOverride> = BTreeMap::new();
        for (k, v) in raw_overrides {
            let trimmed = k.trim();
            if trimmed.is_empty() || !v.is_valid() {
                continue;
            }
            let norm = trimmed.to_ascii_lowercase();
            if trimmed == norm || !clean_overrides.contains_key(&norm) {
                clean_overrides.insert(norm, v);
            }
        }
        self.price_overrides = clean_overrides;

        let raw_aliases = std::mem::take(&mut self.model_aliases);
        let mut clean_aliases: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in raw_aliases {
            let key = k.trim();
            let val = v.trim();
            if key.is_empty() || val.is_empty() || key.eq_ignore_ascii_case(val) {
                continue;
            }
            let norm = key.to_ascii_lowercase();
            if key == norm || !clean_aliases.contains_key(&norm) {
                clean_aliases.insert(norm, val.to_string());
            }
        }
        let acyclic_keys = crate::usage::aggregate::resolve_model_aliases(&clean_aliases);
        self.model_aliases = clean_aliases
            .into_iter()
            .filter(|(k, _)| acyclic_keys.contains_key(k))
            .collect();
    }

    pub fn load() -> Self {
        Self::load_from(&settings_path())
    }

    fn append_suffix(path: &std::path::Path, suffix: &str) -> PathBuf {
        let mut os = path.as_os_str().to_os_string();
        os.push(suffix);
        PathBuf::from(os)
    }

    fn parse_corrupt_backup_order(name: &str, prefix: &str, path: &std::path::Path) -> (u64, u64) {
        if let Some(rest) = name.strip_prefix(prefix) {
            let mut parts = rest.split('-');
            if let Some(ts) = parts.next().and_then(|s| s.parse::<u64>().ok()) {
                let seq = parts
                    .next_back()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                return (ts, seq);
            }
        }
        let mtime = fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        (mtime, 0)
    }

    fn sync_parent_dir(path: &std::path::Path) -> bool {
        let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return true;
        };
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .is_ok()
    }

    fn acquire_settings_lock(
        target: &std::path::Path,
        timeout_ms: u64,
    ) -> std::io::Result<fs::File> {
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let lock_path = Self::append_suffix(target, ".lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "timed out waiting for settings lock",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    fn clone_with_guard(&self, guard: u8) -> Self {
        let mut cloned = self.clone();
        cloned.save_guard_state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(guard));
        cloned
    }

    fn resolve_write_target(path: &std::path::Path) -> PathBuf {
        if let Ok(canon) = fs::canonicalize(path) {
            return canon;
        }
        let mut cur = path.to_path_buf();
        for _ in 0..16 {
            if !fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
                break;
            }
            let Ok(link_target) = fs::read_link(&cur) else {
                break;
            };
            cur = if link_target.is_absolute() {
                link_target
            } else if let Some(parent) = cur.parent() {
                parent.join(link_target)
            } else {
                link_target
            };
            if let Ok(canon) = fs::canonicalize(&cur) {
                return canon;
            }
        }
        cur
    }

    fn write_corrupt_backup(path: &std::path::Path, bytes: &[u8]) -> bool {
        static BACKUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ts = chrono::Utc::now().timestamp_millis();
        let seq = BACKUP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let backup = Self::append_suffix(
            path,
            &format!(".corrupt-{ts:016}-{}-{seq:04}", std::process::id()),
        );
        let ok = fs::File::create(&backup)
            .and_then(|mut f| {
                use std::io::Write;
                f.write_all(bytes)?;
                f.sync_all()
            })
            .is_ok();
        if !ok || !Self::sync_parent_dir(&backup) {
            let _ = fs::remove_file(&backup);
            return false;
        }
        if let (Some(parent), Some(base_name)) =
            (path.parent(), path.file_name().and_then(|n| n.to_str()))
            && let Ok(rd) = fs::read_dir(parent)
        {
            let prefix = format!("{base_name}.corrupt-");
            let keep_name = backup
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string);
            let mut backups: Vec<(u64, u64, String, PathBuf)> = rd
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name();
                    let name_str = name.to_str()?;
                    if !name_str.starts_with(&prefix) {
                        return None;
                    }
                    let p = e.path();
                    let (bts, bseq) = Self::parse_corrupt_backup_order(name_str, &prefix, &p);
                    Some((bts, bseq, name_str.to_string(), p))
                })
                .collect();
            backups.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
            let mut to_drop = backups.len().saturating_sub(3);
            for (_, _, name, old) in backups {
                if to_drop == 0 {
                    break;
                }
                if keep_name.as_deref() == Some(name.as_str()) {
                    continue;
                }
                let _ = fs::remove_file(old);
                to_drop -= 1;
            }
        }
        true
    }

    pub fn load_from(path: &std::path::Path) -> Self {
        let target = Self::resolve_write_target(path);
        let bytes = match fs::read(&target) {
            Ok(b) => b,
            Err(err) => {
                let s = Self::default();
                if err.kind() != std::io::ErrorKind::NotFound {
                    s.save_guard_state.store(
                        SAVE_GUARD_UNREAD_IO_ERROR,
                        std::sync::atomic::Ordering::Release,
                    );
                }
                return s;
            }
        };
        if let Ok(raw) = std::str::from_utf8(&bytes)
            && let Ok(mut parsed) = serde_json::from_str::<Self>(raw)
        {
            parsed.sanitize();
            return parsed;
        }

        let Ok(_lock) = Self::acquire_settings_lock(&target, 150) else {
            let mut s = match std::str::from_utf8(&bytes) {
                Ok(raw) => Self::recover_fields_from_json(raw),
                Err(_) => Self::default(),
            };
            s.sanitize();
            s.save_guard_state.store(
                SAVE_GUARD_UNBACKED_CORRUPT,
                std::sync::atomic::Ordering::Release,
            );
            return s;
        };
        let fresh_bytes = match fs::read(&target) {
            Ok(b) => b,
            Err(err) => {
                let s = Self::default();
                if err.kind() != std::io::ErrorKind::NotFound {
                    s.save_guard_state.store(
                        SAVE_GUARD_UNREAD_IO_ERROR,
                        std::sync::atomic::Ordering::Release,
                    );
                }
                return s;
            }
        };
        if let Ok(raw) = std::str::from_utf8(&fresh_bytes)
            && let Ok(mut parsed) = serde_json::from_str::<Self>(raw)
        {
            parsed.sanitize();
            return parsed;
        }
        let backed_up = Self::write_corrupt_backup(&target, &fresh_bytes);
        let mut s = match std::str::from_utf8(&fresh_bytes) {
            Ok(raw) => Self::recover_fields_from_json(raw),
            Err(_) => Self::default(),
        };
        s.sanitize();
        if backed_up {
            s.save_to_unlocked(&target);
        } else {
            s.save_guard_state.store(
                SAVE_GUARD_UNBACKED_CORRUPT,
                std::sync::atomic::Ordering::Release,
            );
        }
        s
    }

    fn recover_fields_from_json(raw: &str) -> Self {
        let mut s = Self::default();
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw)
        else {
            return s;
        };
        s.settings_version = 0;
        let parse_field = |k: &str| map.get(k).cloned();
        if let Some(v) =
            parse_field("settings_version").and_then(|v| serde_json::from_value::<u32>(v).ok())
        {
            s.settings_version = v;
        }
        if let Some(v) =
            parse_field("theme").and_then(|v| serde_json::from_value::<ThemePreset>(v).ok())
        {
            s.theme = v;
        }
        if let Some(v) = parse_field("ui_scale").and_then(|v| serde_json::from_value::<f32>(v).ok())
        {
            s.ui_scale = v;
        }
        if let Some(v) =
            parse_field("metric").and_then(|v| serde_json::from_value::<UsageMetric>(v).ok())
        {
            s.metric = v;
        }
        if let Some(v) =
            parse_field("chart_mode").and_then(|v| serde_json::from_value::<ChartMode>(v).ok())
        {
            s.chart_mode = v;
        }
        if let Some(v) =
            parse_field("window").and_then(|v| serde_json::from_value::<WindowPreset>(v).ok())
        {
            s.window = v;
        }
        if let Some(v) = parse_field("custom_since_day")
            .and_then(|v| serde_json::from_value::<Option<String>>(v).ok())
        {
            s.custom_since_day = v;
        }
        if let Some(v) = parse_field("custom_until_day")
            .and_then(|v| serde_json::from_value::<Option<String>>(v).ok())
        {
            s.custom_until_day = v;
        }
        if let Some(v) =
            parse_field("breakdown").and_then(|v| serde_json::from_value::<BreakdownMode>(v).ok())
        {
            s.breakdown = v;
        }
        if let Some(serde_json::Value::Array(arr)) = map.get("selected_projects") {
            s.selected_projects = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        } else if let Some(serde_json::Value::String(one)) = map
            .get("selected_projects")
            .or_else(|| map.get("selected_project"))
        {
            let trimmed = one.trim();
            if !trimmed.is_empty() {
                s.selected_projects.insert(trimmed.to_string());
            }
        }
        if let Some(serde_json::Value::Array(arr)) = map.get("hidden_providers") {
            s.hidden_providers = arr
                .iter()
                .filter_map(|v| serde_json::from_value::<UsageProviderKind>(v.clone()).ok())
                .collect();
        }
        if let Some(serde_json::Value::Object(ov_map)) = map.get("price_overrides") {
            for (k, v) in ov_map {
                if let Ok(ov) = serde_json::from_value::<ModelPriceOverride>(v.clone()) {
                    s.price_overrides.insert(k.clone(), ov);
                }
            }
        }
        if let Some(serde_json::Value::Object(al_map)) = map.get("model_aliases") {
            for (k, v) in al_map {
                if let Some(target) = v.as_str() {
                    s.model_aliases.insert(k.clone(), target.to_string());
                }
            }
        }
        if let Some(v) = parse_field("retention_days")
            .and_then(|v| serde_json::from_value::<Option<u32>>(v).ok())
        {
            s.retention_days = v;
        }
        if let Some(v) = parse_field("window_placement")
            .and_then(|v| serde_json::from_value::<Option<SavedWindowPlacement>>(v).ok())
        {
            s.window_placement = v;
        }
        if let Some(v) = parse_field("tray_display")
            .and_then(|v| serde_json::from_value::<TrayDisplayMode>(v).ok())
        {
            s.tray_display = v;
        }
        if let Some(v) = parse_field("auto_refresh")
            .and_then(|v| serde_json::from_value::<AutoRefreshInterval>(v).ok())
        {
            s.auto_refresh = v;
        }
        if let Some(v) =
            parse_field("menu_bar_only").and_then(|v| serde_json::from_value::<bool>(v).ok())
        {
            s.menu_bar_only = v;
        }
        const KNOWN_KEYS: &[&str] = &[
            "settings_version",
            "theme",
            "ui_scale",
            "metric",
            "chart_mode",
            "window",
            "custom_since_day",
            "custom_until_day",
            "breakdown",
            "selected_projects",
            "selected_project",
            "hidden_providers",
            "price_overrides",
            "model_aliases",
            "retention_days",
            "window_placement",
            "tray_display",
            "auto_refresh",
            "menu_bar_only",
        ];
        for (k, v) in map {
            if !KNOWN_KEYS.contains(&k.as_str()) {
                s.extra_fields.insert(k, v);
            }
        }
        s
    }

    pub fn save(&self) -> bool {
        self.save_to(&settings_path())
    }

    pub fn update_and_save(&mut self, apply: impl FnOnce(&mut Self)) -> bool {
        self.update_and_save_to(&settings_path(), apply)
    }

    pub fn try_update_and_save<E>(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Result<bool, E> {
        self.try_update_and_save_to(&settings_path(), apply)
    }

    pub fn try_update_and_save_status<E>(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Result<SettingsSaveStatus, E> {
        self.try_update_and_save_status_to(&settings_path(), apply)
    }

    pub fn update_and_save_to(
        &mut self,
        path: &std::path::Path,
        apply: impl FnOnce(&mut Self),
    ) -> bool {
        self.try_update_and_save_to(path, |s| {
            apply(s);
            Ok::<(), ()>(())
        })
        .unwrap_or_default()
    }

    pub fn try_update_and_save_to<E>(
        &mut self,
        path: &std::path::Path,
        apply: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Result<bool, E> {
        Ok(self.try_update_and_save_status_to(path, apply)?.persisted())
    }

    pub fn try_update_and_save_status_to<E>(
        &mut self,
        path: &std::path::Path,
        apply: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Result<SettingsSaveStatus, E> {
        let target = Self::resolve_write_target(path);
        let Ok(_lock) = Self::acquire_settings_lock(&target, 1500) else {
            return Ok(SettingsSaveStatus::Failed);
        };
        let mut candidate = match fs::read(&target) {
            Ok(bytes) => {
                if let Ok(raw) = std::str::from_utf8(&bytes)
                    && let Ok(mut parsed) = serde_json::from_str::<Self>(raw)
                {
                    parsed.sanitize();
                    parsed
                } else {
                    if !Self::write_corrupt_backup(&target, &bytes) {
                        return Ok(SettingsSaveStatus::Failed);
                    }
                    let mut recovered = match std::str::from_utf8(&bytes) {
                        Ok(raw) => Self::recover_fields_from_json(raw),
                        Err(_) => Self::default(),
                    };
                    recovered.sanitize();
                    recovered
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.clone_with_guard(SAVE_GUARD_OPEN)
            }
            Err(_) => return Ok(SettingsSaveStatus::Failed),
        };
        apply(&mut candidate)?;
        candidate.sanitize();
        let status = candidate.save_to_unlocked_status(&target);
        if status.persisted() {
            *self = candidate;
        }
        Ok(status)
    }

    pub fn save_to(&self, path: &std::path::Path) -> bool {
        let target = Self::resolve_write_target(path);
        let Ok(_lock) = Self::acquire_settings_lock(&target, 1500) else {
            return false;
        };
        self.save_to_unlocked_status(&target).persisted()
    }

    fn save_to_unlocked(&self, target: &std::path::Path) -> bool {
        self.save_to_unlocked_status(target).persisted()
    }

    fn save_to_unlocked_status(&self, target: &std::path::Path) -> SettingsSaveStatus {
        match self
            .save_guard_state
            .load(std::sync::atomic::Ordering::Acquire)
        {
            SAVE_GUARD_OPEN => {}
            SAVE_GUARD_UNBACKED_CORRUPT => {
                match fs::read(target) {
                    Ok(existing) => {
                        if !Self::write_corrupt_backup(target, &existing) {
                            return SettingsSaveStatus::Failed;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return SettingsSaveStatus::Failed,
                }
                self.save_guard_state
                    .store(SAVE_GUARD_OPEN, std::sync::atomic::Ordering::Release);
            }
            _ => match fs::symlink_metadata(target) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    self.save_guard_state
                        .store(SAVE_GUARD_OPEN, std::sync::atomic::Ordering::Release);
                }
                _ => return SettingsSaveStatus::Failed,
            },
        }
        let mut sanitized = self.clone();
        sanitized.sanitize();
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(&sanitized) else {
            return SettingsSaveStatus::Failed;
        };
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = Self::append_suffix(target, &format!(".{}.{seq}.tmp", std::process::id()));
        let wrote = fs::File::create(&tmp).and_then(|mut f| {
            use std::io::Write;
            f.write_all(json.as_bytes())?;
            f.sync_all()
        });
        if wrote.is_ok() {
            if fs::rename(&tmp, target).is_err() {
                let _ = fs::remove_file(&tmp);
                return SettingsSaveStatus::Failed;
            }
            if Self::sync_parent_dir(target) {
                SettingsSaveStatus::Saved
            } else {
                SettingsSaveStatus::SavedWithoutDirSync
            }
        } else {
            let _ = fs::remove_file(&tmp);
            SettingsSaveStatus::Failed
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSaveStatus {
    Saved,
    SavedWithoutDirSync,
    Failed,
}

impl SettingsSaveStatus {
    pub fn persisted(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_json_deserializes_with_defaults() {
        let legacy = r#"{
            "theme": "t3-chat-dark",
            "ui_scale": 1.25,
            "metric": "cost",
            "window": "Days30",
            "custom_since_day": "2026-01-01",
            "custom_until_day": "2026-01-31",
            "hidden_providers": ["codex"],
            "price_overrides": {},
            "model_aliases": {},
            "retention_days": 90
        }"#;

        let mut settings: AppSettings =
            serde_json::from_str(legacy).expect("legacy settings JSON should deserialize");
        settings.sanitize();

        assert_eq!(settings.theme, ThemePreset::T3ChatDark);
        assert_eq!(settings.ui_scale, 1.25);
        assert_eq!(settings.metric, UsageMetric::Cost);
        assert_eq!(settings.window, WindowPreset::Days30);
        assert_eq!(settings.custom_since_day.as_deref(), Some("2026-01-01"));
        assert_eq!(settings.custom_until_day.as_deref(), Some("2026-01-31"));
        assert!(
            settings
                .hidden_providers
                .contains(&UsageProviderKind::Codex)
        );
        assert_eq!(settings.retention_days, Some(90));

        // New fields default cleanly & migrate implicit v1 tray default
        assert_eq!(settings.settings_version, CURRENT_SETTINGS_VERSION);
        assert_eq!(settings.chart_mode, ChartMode::Periodic);
        assert_eq!(settings.breakdown, BreakdownMode::Model);
        assert!(settings.selected_projects.is_empty());
        assert_eq!(settings.window_placement, None);
        assert_eq!(settings.tray_display, TrayDisplayMode::ActiveWindow);
        assert_eq!(settings.auto_refresh, AutoRefreshInterval::Seconds30);
        assert!(!settings.menu_bar_only);
    }

    #[test]
    fn tray_display_v1_to_v2_migration_preserves_explicit_choices() {
        // v1 settings that wrote the old `today-cost` default migrate to `active-window` ("Match app filters")
        let v1_default_json = r#"{"tray_display": "today-cost"}"#;
        let mut v1_default: AppSettings = serde_json::from_str(v1_default_json).unwrap();
        v1_default.sanitize();
        assert_eq!(v1_default.tray_display, TrayDisplayMode::ActiveWindow);
        assert_eq!(v1_default.settings_version, CURRENT_SETTINGS_VERSION);

        // v1 non-default choice is preserved untouched
        let v1_icon_only_json = r#"{"tray_display": "icon-only"}"#;
        let mut v1_icon_only: AppSettings = serde_json::from_str(v1_icon_only_json).unwrap();
        v1_icon_only.sanitize();
        assert_eq!(v1_icon_only.tray_display, TrayDisplayMode::IconOnly);
        assert_eq!(v1_icon_only.settings_version, CURRENT_SETTINGS_VERSION);

        // Explicit v2 choice of `today-cost` is respected
        let v2_explicit_json = r#"{"settings_version": 2, "tray_display": "today-cost"}"#;
        let mut v2_explicit: AppSettings = serde_json::from_str(v2_explicit_json).unwrap();
        v2_explicit.sanitize();
        assert_eq!(v2_explicit.tray_display, TrayDisplayMode::TodayCost);
        assert_eq!(v2_explicit.settings_version, CURRENT_SETTINGS_VERSION);
    }

    #[test]
    fn legacy_single_selected_project_migrates_into_set() {
        let single_json = r#"{"selected_project": "/Users/dev/wave"}"#;
        let settings: AppSettings =
            serde_json::from_str(single_json).expect("legacy selected_project should deserialize");
        assert_eq!(
            settings.selected_projects,
            BTreeSet::from(["/Users/dev/wave".to_string()])
        );

        let null_json = r#"{"selected_project": null}"#;
        let settings_null: AppSettings =
            serde_json::from_str(null_json).expect("null selected_project should deserialize");
        assert!(settings_null.selected_projects.is_empty());
    }

    #[test]
    fn full_settings_round_trip() {
        let mut hidden = BTreeSet::new();
        hidden.insert(UsageProviderKind::Grok);

        let selected_projects = BTreeSet::from([
            "/Users/dev/ai_usage".to_string(),
            "/Users/dev/wave-rewrite".to_string(),
        ]);

        let placement = SavedWindowPlacement {
            x: 120,
            y: 80,
            width: 2640,
            height: 1840,
            scale: 2.0,
            maximized: true,
        };

        let original = AppSettings {
            settings_version: CURRENT_SETTINGS_VERSION,
            theme: ThemePreset::Light,
            ui_scale: 1.3,
            metric: UsageMetric::Cost,
            chart_mode: ChartMode::Cumulative,
            window: WindowPreset::Custom,
            custom_since_day: Some("2026-03-01".to_string()),
            custom_until_day: Some("2026-03-15".to_string()),
            breakdown: BreakdownMode::Project,
            selected_projects,
            hidden_providers: hidden,
            price_overrides: BTreeMap::new(),
            model_aliases: BTreeMap::new(),
            retention_days: Some(30),
            window_placement: Some(placement),
            tray_display: TrayDisplayMode::TodayCost,
            auto_refresh: AutoRefreshInterval::Minute1,
            menu_bar_only: true,
            ..AppSettings::default()
        };

        let json = serde_json::to_string_pretty(&original).expect("serialize settings");
        assert!(json.contains("\"cumulative\""));
        assert!(json.contains("\"today-cost\""));
        assert!(json.contains("\"minute1\""));

        let mut restored: AppSettings =
            serde_json::from_str(&json).expect("deserialize round-trip settings");
        restored.sanitize();

        assert_eq!(restored.settings_version, original.settings_version);
        assert_eq!(restored.theme, original.theme);
        assert_eq!(restored.ui_scale, original.ui_scale);
        assert_eq!(restored.metric, original.metric);
        assert_eq!(restored.chart_mode, original.chart_mode);
        assert_eq!(restored.window, original.window);
        assert_eq!(restored.custom_since_day, original.custom_since_day);
        assert_eq!(restored.custom_until_day, original.custom_until_day);
        assert_eq!(restored.breakdown, original.breakdown);
        assert_eq!(restored.selected_projects, original.selected_projects);
        assert_eq!(restored.hidden_providers, original.hidden_providers);
        assert_eq!(restored.window_placement, original.window_placement);
        assert_eq!(restored.tray_display, original.tray_display);
        assert_eq!(restored.auto_refresh, original.auto_refresh);
        assert_eq!(restored.menu_bar_only, original.menu_bar_only);
    }

    #[test]
    fn auto_refresh_interval_durations_labels_and_cycle() {
        assert_eq!(
            AutoRefreshInterval::default(),
            AutoRefreshInterval::Seconds30
        );
        assert_eq!(AutoRefreshInterval::Off.duration(), None);
        assert_eq!(
            AutoRefreshInterval::Seconds15.duration(),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            AutoRefreshInterval::Seconds30.duration(),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            AutoRefreshInterval::Minute1.duration(),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            AutoRefreshInterval::Minutes5.duration(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(AutoRefreshInterval::Seconds30.label(), "Every 30s");
        assert_eq!(AutoRefreshInterval::Seconds30.short_label(), "30s");
        assert_eq!(
            AutoRefreshInterval::Off.next().next().next().next().next(),
            AutoRefreshInterval::Off
        );
    }

    #[test]
    fn tray_display_mode_all_and_labels() {
        assert_eq!(TrayDisplayMode::ALL.len(), 4);
        assert_eq!(TrayDisplayMode::ALL[0], TrayDisplayMode::ActiveWindow);
        assert_eq!(TrayDisplayMode::ActiveWindow.label(), "Match app filters");
        assert_eq!(TrayDisplayMode::TodayCost.label(), "Today's spend");
        assert_eq!(TrayDisplayMode::TodayTokens.label(), "Today's tokens");
        assert_eq!(TrayDisplayMode::IconOnly.label(), "Icon only");

        let serialized = serde_json::to_string(&TrayDisplayMode::IconOnly).unwrap();
        assert_eq!(serialized, "\"icon-only\"");
    }

    #[test]
    fn saved_window_placement_logical_size_and_clamping() {
        let retina = SavedWindowPlacement {
            x: 100,
            y: 100,
            width: 2640,
            height: 1840,
            scale: 2.0,
            maximized: false,
        };
        assert_eq!(retina.logical_size(), (1320.0, 920.0));

        let tiny = SavedWindowPlacement {
            x: 0,
            y: 0,
            width: 400,
            height: 300,
            scale: 1.0,
            maximized: false,
        };
        assert_eq!(tiny.logical_size(), (840.0, 580.0));

        let huge = SavedWindowPlacement {
            x: 0,
            y: 0,
            width: 10000,
            height: 8000,
            scale: 1.0,
            maximized: false,
        };
        assert_eq!(huge.logical_size(), (3840.0, 2400.0));

        // Scale clamped to 0.5..=4.0
        let high_scale = SavedWindowPlacement {
            x: 0,
            y: 0,
            width: 8000,
            height: 4000,
            scale: 8.0,
            maximized: false,
        };
        assert_eq!(high_scale.logical_size(), (2000.0, 1000.0));
    }

    #[test]
    fn clamp_to_displays_accepts_on_screen_and_rejects_disconnected_monitor() {
        let laptop = ((0, 0), (2560, 1600));
        let external = ((2560, 0), (3840, 2160));

        let on_laptop = SavedWindowPlacement {
            x: 200,
            y: 120,
            width: 2200,
            height: 1400,
            scale: 2.0,
            maximized: false,
        };
        assert_eq!(on_laptop.clamp_to_displays(&[laptop]), Some(on_laptop));

        // Window placed on external monitor
        let on_external = SavedWindowPlacement {
            x: 2700,
            y: 100,
            width: 2400,
            height: 1500,
            scale: 2.0,
            maximized: false,
        };
        assert_eq!(
            on_external.clamp_to_displays(&[laptop, external]),
            Some(on_external)
        );
        // External monitor disconnected -> rejected so caller centers on primary
        assert_eq!(on_external.clamp_to_displays(&[laptop]), None);

        // Top bar above display (unreachable) -> rejected
        let above_top = SavedWindowPlacement {
            x: 200,
            y: -20,
            width: 1200,
            height: 800,
            scale: 1.0,
            maximized: false,
        };
        assert_eq!(above_top.clamp_to_displays(&[laptop]), None);

        // Top bar too close to bottom edge (y >= dy + dh - 60) -> rejected
        let below_bottom = SavedWindowPlacement {
            x: 200,
            y: 1540,
            width: 1200,
            height: 800,
            scale: 1.0,
            maximized: false,
        };
        assert_eq!(below_bottom.clamp_to_displays(&[laptop]), None);

        // Zero size -> rejected
        let zero = SavedWindowPlacement {
            x: 100,
            y: 100,
            width: 0,
            height: 800,
            scale: 1.0,
            maximized: false,
        };
        assert_eq!(zero.clamp_to_displays(&[laptop]), None);

        // Empty display list -> accepts >= 400x300, rejects smaller
        assert_eq!(on_laptop.clamp_to_displays(&[]), Some(on_laptop));
        let too_small = SavedWindowPlacement {
            x: 0,
            y: 0,
            width: 399,
            height: 300,
            scale: 1.0,
            maximized: false,
        };
        assert_eq!(too_small.clamp_to_displays(&[]), None);
    }

    #[test]
    fn sanitize_clamps_ui_scale_and_clears_invalid_placement() {
        let mut settings = AppSettings {
            ui_scale: f32::NAN,
            window_placement: Some(SavedWindowPlacement {
                x: 10,
                y: 10,
                width: 1200,
                height: 800,
                scale: f64::NAN,
                maximized: false,
            }),
            ..AppSettings::default()
        };
        settings.sanitize();
        assert_eq!(settings.ui_scale, default_ui_scale());
        assert_eq!(settings.window_placement, None);

        settings.ui_scale = 2.5;
        settings.window_placement = Some(SavedWindowPlacement {
            x: 10,
            y: 10,
            width: 0,
            height: 800,
            scale: 2.0,
            maximized: false,
        });
        settings.sanitize();
        assert_eq!(settings.ui_scale, 1.60);
        assert_eq!(settings.window_placement, None);
    }

    #[test]
    fn sanitize_strips_invalid_price_overrides_and_self_aliases() {
        let mut settings = AppSettings::default();
        settings.price_overrides.insert(
            "  good-model ".into(),
            ModelPriceOverride {
                input_per_million: 1.0,
                output_per_million: 2.0,
                cache_read_per_million: Some(0.1),
                cache_write_per_million: None,
            },
        );
        settings.price_overrides.insert(
            "bad-neg".into(),
            ModelPriceOverride {
                input_per_million: -1.0,
                output_per_million: 2.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        settings.price_overrides.insert(
            "bad-nan".into(),
            ModelPriceOverride {
                input_per_million: 1.0,
                output_per_million: f64::NAN,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        settings
            .model_aliases
            .insert(" self-map ".into(), "self-map".into());
        settings
            .model_aliases
            .insert(" src ".into(), " dst ".into());

        settings.sanitize();
        assert_eq!(settings.price_overrides.len(), 1);
        assert!(settings.price_overrides.contains_key("good-model"));
        assert_eq!(
            settings.model_aliases.get("src").map(String::as_str),
            Some("dst")
        );
        assert!(!settings.model_aliases.contains_key("self-map"));

        settings.custom_since_day = Some("0026-01-01".into());
        settings.custom_until_day = Some("2026-03-01".into());
        settings.price_overrides.insert(
            "GOOD-MODEL".into(),
            ModelPriceOverride {
                input_per_million: 9.0,
                output_per_million: 9.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        settings.model_aliases.insert("c1".into(), "c2".into());
        settings.model_aliases.insert("c2".into(), "c1".into());
        settings.sanitize();
        assert_eq!(settings.custom_since_day, None);
        assert_eq!(settings.custom_until_day.as_deref(), Some("2026-03-01"));
        assert_eq!(settings.price_overrides.len(), 1);
        assert_eq!(
            settings.price_overrides["good-model"].input_per_million,
            1.0
        );
        assert!(!settings.model_aliases.contains_key("c1"));
        assert!(!settings.model_aliases.contains_key("c2"));

        settings.retention_days = Some(0);
        settings.price_overrides.insert(
            "huge-rate".into(),
            ModelPriceOverride {
                input_per_million: 1e308,
                output_per_million: 2.0,
                cache_read_per_million: None,
                cache_write_per_million: None,
            },
        );
        settings.sanitize();
        assert_eq!(settings.retention_days, None);
        assert!(!settings.price_overrides.contains_key("huge-rate"));
    }

    #[test]
    fn load_from_recovers_valid_fields_and_backs_up_partially_invalid_settings_json() {
        let dir = std::env::temp_dir().join(format!(
            "ai_usage_settings_recover_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");

        let partial_bad = r#"{
            "window": "FutureWindowPresetV9",
            "tray_display": "today-cost",
            "ui_scale": null,
            "hidden_providers": ["codex", "future-provider"],
            "selected_projects": ["/Users/demo/dev/app"],
            "price_overrides": {
                "my-model": { "input_per_million": 2.5, "output_per_million": 10.0 }
            },
            "model_aliases": { "custom-a": "claude-opus-4-6" },
            "retention_days": 0
        }"#;
        fs::write(&path, partial_bad).unwrap();

        let loaded = AppSettings::load_from(&path);
        assert_eq!(loaded.window, default_window());
        assert_eq!(loaded.tray_display, TrayDisplayMode::ActiveWindow);
        assert_eq!(loaded.ui_scale, default_ui_scale());
        assert_eq!(loaded.retention_days, None);
        assert!(loaded.hidden_providers.contains(&UsageProviderKind::Codex));
        assert!(loaded.selected_projects.contains("/Users/demo/dev/app"));
        assert_eq!(loaded.price_overrides["my-model"].input_per_million, 2.5);
        assert_eq!(
            loaded.model_aliases.get("custom-a").map(String::as_str),
            Some("claude-opus-4-6")
        );

        let backup_count = |d: &std::path::Path| -> usize {
            fs::read_dir(d)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains("corrupt-"))
                .count()
        };
        assert_eq!(backup_count(&dir), 1);

        let second_load = AppSettings::load_from(&path);
        assert_eq!(backup_count(&dir), 1);
        assert_eq!(
            second_load.price_overrides["my-model"].input_per_million,
            2.5
        );
        assert_eq!(
            second_load
                .model_aliases
                .get("custom-a")
                .map(String::as_str),
            Some("claude-opus-4-6")
        );

        let utf8_dir = dir.join("bad_utf8");
        fs::create_dir_all(&utf8_dir).unwrap();
        let bad_utf8_path = utf8_dir.join("settings.json");
        fs::write(&bad_utf8_path, [0xFFu8, 0xFE, 0x00, 0x7B]).unwrap();
        let fallback = AppSettings::load_from(&bad_utf8_path);
        assert_eq!(fallback.window, default_window());
        assert_eq!(backup_count(&utf8_dir), 1);
        let second_utf8 = AppSettings::load_from(&bad_utf8_path);
        assert_eq!(second_utf8.window, default_window());
        assert_eq!(backup_count(&utf8_dir), 1);

        let blocked_dir = dir.join("blocked_backup");
        fs::create_dir_all(&blocked_dir).unwrap();
        let blocked_path = blocked_dir.join("settings.json");
        let original_bad = br#"{"window":"BadFuture","ui_scale":1.25}"#;
        fs::write(&blocked_path, original_bad).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            struct RestorePerms(PathBuf, u32);
            impl Drop for RestorePerms {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
                }
            }

            let _blocked_guard = RestorePerms(blocked_dir.clone(), 0o755);
            fs::set_permissions(&blocked_dir, fs::Permissions::from_mode(0o555)).unwrap();
            let dir_enforces_ro = fs::File::create(blocked_dir.join(".perm_probe")).is_err();
            if dir_enforces_ro {
                let mut blocked_loaded = AppSettings::load_from(&blocked_path);
                assert_eq!(blocked_loaded.ui_scale, 1.25);
                assert_eq!(backup_count(&blocked_dir), 0);
                assert!(!blocked_loaded.update_and_save_to(&blocked_path, |s| {
                    s.model_aliases.insert("unsaved-m".into(), "target".into());
                }));
                assert!(!blocked_loaded.model_aliases.contains_key("unsaved-m"));
                blocked_loaded.save_to(&blocked_path);
                assert_eq!(fs::read(&blocked_path).unwrap(), original_bad);
                assert_eq!(backup_count(&blocked_dir), 0);

                fs::set_permissions(&blocked_dir, fs::Permissions::from_mode(0o755)).unwrap();
                blocked_loaded.save_to(&blocked_path);
                assert_eq!(backup_count(&blocked_dir), 1);
                blocked_loaded.save_to(&blocked_path);
                assert_eq!(backup_count(&blocked_dir), 1);
            } else {
                let _ = fs::remove_file(blocked_dir.join(".perm_probe"));
            }
            drop(_blocked_guard);

            let unread_dir = dir.join("unread_io");
            fs::create_dir_all(&unread_dir).unwrap();
            let unread_path = unread_dir.join("settings.json");
            let valid_settings = br#"{"settings_version":2,"ui_scale":1.4}"#;
            fs::write(&unread_path, valid_settings).unwrap();
            let _unread_guard = RestorePerms(unread_path.clone(), 0o644);
            fs::set_permissions(&unread_path, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&unread_path).is_err() {
                let mut unread_loaded = AppSettings::load_from(&unread_path);
                assert_eq!(unread_loaded.ui_scale, default_ui_scale());
                assert!(!unread_loaded.update_and_save_to(&unread_path, |s| {
                    s.model_aliases.insert("m1".into(), "m2".into());
                }));
                assert!(!unread_loaded.model_aliases.contains_key("m1"));
                fs::set_permissions(&unread_path, fs::Permissions::from_mode(0o644)).unwrap();
                assert!(!unread_loaded.save_to(&unread_path));
                assert_eq!(fs::read(&unread_path).unwrap(), valid_settings);
                assert_eq!(backup_count(&unread_dir), 0);
                assert!(unread_loaded.update_and_save_to(&unread_path, |s| {
                    s.model_aliases.insert("m1".into(), "m2".into());
                }));
                assert_eq!(unread_loaded.ui_scale, 1.4);
                let merged_disk = AppSettings::load_from(&unread_path);
                assert_eq!(merged_disk.ui_scale, 1.4);
                assert_eq!(
                    merged_disk.model_aliases.get("m1").map(String::as_str),
                    Some("m2")
                );
            }
            drop(_unread_guard);

            let sym_dir = dir.join("symlink_settings");
            fs::create_dir_all(&sym_dir).unwrap();
            let real_target = sym_dir.join("real-settings.json");
            let sym_link = sym_dir.join("settings.json");
            fs::write(&real_target, r#"{"settings_version":2,"ui_scale":1.1}"#).unwrap();
            std::os::unix::fs::symlink(&real_target, &sym_link).unwrap();
            let mut inst_a = AppSettings::load_from(&sym_link);
            let mut inst_b = AppSettings::load_from(&sym_link);
            assert!(inst_b.update_and_save_to(&sym_link, |s| {
                s.model_aliases.insert("peer-a".into(), "peer-b".into());
            }));
            assert!(inst_a.update_and_save_to(&sym_link, |s| {
                s.ui_scale = 1.3;
            }));
            assert!(
                fs::symlink_metadata(&sym_link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                inst_a.model_aliases.get("peer-a").map(String::as_str),
                Some("peer-b")
            );
            let final_sym = AppSettings::load_from(&real_target);
            assert_eq!(final_sym.ui_scale, 1.3);
            assert_eq!(
                final_sym.model_aliases.get("peer-a").map(String::as_str),
                Some("peer-b")
            );

            let corrupt_post_dir = dir.join("corrupt_post_startup");
            fs::create_dir_all(&corrupt_post_dir).unwrap();
            let corrupt_post_path = corrupt_post_dir.join("settings.json");
            let mut running = AppSettings {
                ui_scale: 1.2,
                ..AppSettings::default()
            };
            assert!(running.save_to(&corrupt_post_path));
            let hand_edited =
                br#"{"window":"BadHandEdit","model_aliases":{"kept-a":"kept-b"},"future_key":7}"#;
            fs::write(&corrupt_post_path, hand_edited).unwrap();
            assert!(running.update_and_save_to(&corrupt_post_path, |s| {
                s.ui_scale = 1.35;
            }));
            assert_eq!(backup_count(&corrupt_post_dir), 1);
            assert_eq!(
                running.model_aliases.get("kept-a").map(String::as_str),
                Some("kept-b")
            );
            let reloaded_post: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&corrupt_post_path).unwrap()).unwrap();
            assert_eq!(reloaded_post["future_key"], 7);
            assert_eq!(reloaded_post["model_aliases"]["kept-a"], "kept-b");

            let unrd_post_path = corrupt_post_dir.join("unreadable_post.json");
            let mut open_inst = AppSettings::default();
            assert!(open_inst.save_to(&unrd_post_path));
            let _unrd_post_guard = RestorePerms(unrd_post_path.clone(), 0o644);
            fs::set_permissions(&unrd_post_path, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&unrd_post_path).is_err() {
                assert!(!open_inst.update_and_save_to(&unrd_post_path, |s| {
                    s.ui_scale = 1.5;
                }));
                assert_ne!(open_inst.ui_scale, 1.5);
            }
            drop(_unrd_post_guard);

            let conc_dir = dir.join("concurrent_saves");
            fs::create_dir_all(&conc_dir).unwrap();
            let conc_path = conc_dir.join("settings.json");
            AppSettings::default().save_to(&conc_path);
            let p1 = conc_path.clone();
            let p2 = conc_path.clone();
            let t1 = std::thread::spawn(move || {
                let mut s = AppSettings::load_from(&p1);
                for i in 0..8 {
                    assert!(s.update_and_save_to(&p1, |cfg| {
                        cfg.model_aliases.insert(format!("t1-{i}"), "target".into());
                    }));
                }
            });
            let t2 = std::thread::spawn(move || {
                let mut s = AppSettings::load_from(&p2);
                for i in 0..8 {
                    assert!(s.update_and_save_to(&p2, |cfg| {
                        cfg.selected_projects.insert(format!("proj-{i}"));
                    }));
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();
            let merged_conc = AppSettings::load_from(&conc_path);
            assert_eq!(merged_conc.model_aliases.len(), 8);
            assert_eq!(merged_conc.selected_projects.len(), 8);

            let race_dir = dir.join("startup_repair_race");
            fs::create_dir_all(&race_dir).unwrap();
            let race_path = race_dir.join("settings.json");
            fs::write(&race_path, b"{corrupt").unwrap();
            let lock_guard = AppSettings::acquire_settings_lock(&race_path, 1500).unwrap();
            let race_p = race_path.clone();
            let loader = std::thread::spawn(move || AppSettings::load_from(&race_p));
            std::thread::sleep(std::time::Duration::from_millis(40));
            let peer_valid = AppSettings {
                ui_scale: 1.45,
                ..AppSettings::default()
            };
            assert!(peer_valid.save_to_unlocked(&race_path));
            drop(lock_guard);
            let loaded_after_race = loader.join().unwrap();
            assert_eq!(loaded_after_race.ui_scale, 1.45);
            assert_eq!(backup_count(&race_dir), 0);
            assert_eq!(AppSettings::load_from(&race_path).ui_scale, 1.45);

            let sym_corrupt_dir = dir.join("sym_corrupt_real");
            let sym_link_dir = dir.join("sym_corrupt_link");
            fs::create_dir_all(&sym_corrupt_dir).unwrap();
            fs::create_dir_all(&sym_link_dir).unwrap();
            let sym_real = sym_corrupt_dir.join("settings.json");
            let sym_link = sym_link_dir.join("settings.json");
            fs::write(&sym_real, br#"{"window":"BadSym","ui_scale":1.25}"#).unwrap();
            std::os::unix::fs::symlink(&sym_real, &sym_link).unwrap();
            let sym_loaded = AppSettings::load_from(&sym_link);
            assert_eq!(sym_loaded.ui_scale, 1.25);
            assert_eq!(backup_count(&sym_corrupt_dir), 1);
            assert_eq!(backup_count(&sym_link_dir), 0);

            let unbacked_dir = dir.join("unbacked_repaired_ext");
            fs::create_dir_all(&unbacked_dir).unwrap();
            let unbacked_path = unbacked_dir.join("settings.json");
            fs::write(&unbacked_path, b"{broken").unwrap();
            let _ro_unb = RestorePerms(unbacked_dir.clone(), 0o755);
            fs::set_permissions(&unbacked_dir, fs::Permissions::from_mode(0o555)).unwrap();
            if fs::File::create(unbacked_dir.join(".probe")).is_err() {
                let mut guarded = AppSettings::load_from(&unbacked_path);
                assert_eq!(
                    guarded
                        .save_guard_state
                        .load(std::sync::atomic::Ordering::Acquire),
                    SAVE_GUARD_UNBACKED_CORRUPT
                );
                drop(_ro_unb);
                let mut ext = AppSettings::default();
                ext.selected_projects.insert("/Users/dev/ext".to_string());
                assert!(ext.save_to(&unbacked_path));
                assert!(guarded.update_and_save_to(&unbacked_path, |s| {
                    s.ui_scale = 1.3;
                }));
                assert_eq!(backup_count(&unbacked_dir), 0);
                assert!(guarded.selected_projects.contains("/Users/dev/ext"));
                assert_eq!(guarded.ui_scale, 1.3);
            } else {
                let _ = fs::remove_file(unbacked_dir.join(".probe"));
                drop(_ro_unb);
            }
        }

        let mix_dir = dir.join("mixed_old_backups");
        fs::create_dir_all(&mix_dir).unwrap();
        let mix_path = mix_dir.join("settings.json");
        let old_a = mix_dir.join("settings.json.corrupt-1700000000000");
        let old_b = mix_dir.join("settings.json.corrupt-1700000001000");
        let old_c = mix_dir.join("settings.json.corrupt-1700000002000");
        fs::write(&old_a, b"old-a").unwrap();
        fs::write(&old_b, b"old-b").unwrap();
        fs::write(&old_c, b"old-c").unwrap();
        let newest_bad = br#"{"window":"BadNewest","sentinel":"must_survive"}"#;
        fs::write(&mix_path, newest_bad).unwrap();
        let _ = AppSettings::load_from(&mix_path);
        assert!(!old_a.exists());
        assert!(old_b.exists());
        assert!(old_c.exists());
        assert_eq!(backup_count(&mix_dir), 3);
        let newest_preserved = fs::read_dir(&mix_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("corrupt-"))
            .any(|e| fs::read(e.path()).ok().as_deref() == Some(newest_bad.as_slice()));
        assert!(newest_preserved);

        let future_dir = dir.join("future_fields");
        fs::create_dir_all(&future_dir).unwrap();
        let future_path = future_dir.join("settings.json");
        fs::write(
            &future_path,
            r#"{"settings_version":3,"ui_scale":1.2,"future_feature_flag":{"enabled":true,"threshold":42}}"#,
        )
        .unwrap();
        let future_loaded = AppSettings::load_from(&future_path);
        assert_eq!(future_loaded.settings_version, 3);
        future_loaded.save_to(&future_path);
        let resaved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&future_path).unwrap()).unwrap();
        assert_eq!(resaved["settings_version"], 3);
        assert_eq!(resaved["future_feature_flag"]["enabled"], true);
        assert_eq!(resaved["future_feature_flag"]["threshold"], 42);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_multi_hop_symlink_resolves_without_replacing_links() {
        let dir =
            std::env::temp_dir().join(format!("ai_usage_settings_multihop_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let real_dir = dir.join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let target = real_dir.join("target.json");
        let hop1 = dir.join("hop1.json");
        let entry_link = dir.join("settings.json");
        std::os::unix::fs::symlink(&target, &hop1).unwrap();
        std::os::unix::fs::symlink(&hop1, &entry_link).unwrap();

        let s = AppSettings {
            ui_scale: 1.35,
            ..AppSettings::default()
        };
        assert!(s.save_to(&entry_link));
        assert!(target.exists());
        assert!(
            fs::symlink_metadata(&entry_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(&hop1)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(AppSettings::load_from(&entry_link).ui_scale, 1.35);

        let _ = fs::remove_dir_all(&dir);
    }
}
