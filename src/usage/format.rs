use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use std::collections::BTreeSet;

use super::FxHashMap;
use super::types::{ChartResolution, UsageWindow, WindowPreset};

pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 86_400_000;
pub const MIN_VALID_TIMESTAMP_MS: i64 = 946_684_800_000; // 2000-01-01T00:00:00Z
pub const MAX_VALID_TIMESTAMP_MS: i64 = 4_102_444_800_000; // 2100-01-01T00:00:00Z

pub fn validate_timestamp_ms(ms: i64) -> Option<i64> {
    (MIN_VALID_TIMESTAMP_MS..=MAX_VALID_TIMESTAMP_MS)
        .contains(&ms)
        .then_some(ms)
}

pub fn format_usd(value: f64) -> String {
    if value.is_nan() {
        return "$0.00".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-$∞".to_string()
        } else {
            "$∞".to_string()
        };
    }
    let negative = value < 0.0;
    let abs = value.abs();
    let scaled = (abs * 100.0).round();
    let cents = if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    };
    let dollars = cents / 100;
    let rem = cents % 100;
    let grouped = format_u64_commas(dollars);
    if negative && cents > 0 {
        format!("-${grouped}.{rem:02}")
    } else {
        format!("${grouped}.{rem:02}")
    }
}

pub fn format_count(value: u64) -> String {
    format_u64_commas(value)
}

fn format_u64_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

const TOKEN_SUFFIXES: [&str; 4] = ["K", "M", "B", "T"];

pub fn format_tokens(value: u64) -> String {
    format_tokens_f64(value as f64)
}

pub fn format_tokens_f64(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_string();
    }
    if value.round().abs() < 1_000.0 {
        let neg = value < 0.0 && value.round() != 0.0;
        let grouped = format_u64_commas(value.round().abs() as u64);
        return if neg { format!("-{grouped}") } else { grouped };
    }
    let mut scaled = value / 1_000.0;
    let mut unit = 0usize;
    while trim_scaled(scaled)
        .parse::<f64>()
        .is_ok_and(|n| n.abs() >= 1_000.0)
        && unit < TOKEN_SUFFIXES.len() - 1
    {
        scaled /= 1_000.0;
        unit += 1;
    }
    format!("{}{}", trim_scaled(scaled), TOKEN_SUFFIXES[unit])
}

fn trim_scaled(value: f64) -> String {
    let abs = value.abs();
    let formatted = if abs >= 100.0 {
        format!("{value:.0}")
    } else if abs >= 10.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    };
    if formatted.contains('.') {
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        trimmed.to_string()
    } else {
        formatted
    }
}

pub fn format_percent(share: f64) -> String {
    format_percent_digits(share, 1)
}

pub fn format_percent_digits(share: f64, digits: usize) -> String {
    if !share.is_finite() || share <= 0.0 {
        return format!("{:.prec$}%", 0.0, prec = digits);
    }
    let percent = share * 100.0;
    let smallest = 10f64.powi(-(digits as i32));
    if percent > 0.0 && percent < smallest {
        return format!("<{:.prec$}%", smallest, prec = digits);
    }
    format!("{:.prec$}%", percent, prec = digits)
}

const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[cfg(test)]
pub fn format_day_short(day: &str) -> String {
    format_day_short_with_year(day, false)
}

pub fn format_day_short_with_year(day: &str, include_year: bool) -> String {
    let mut parts = day.split('-');
    let (year, month, dom) = match (parts.next(), parts.next(), parts.next()) {
        (Some(y), Some(m), Some(d)) => (
            y.parse::<i32>().ok(),
            m.parse::<usize>().ok(),
            d.parse::<u32>().ok(),
        ),
        _ => return day.to_string(),
    };
    match (year, month, dom) {
        (Some(y), Some(m), Some(d)) if (1..=12).contains(&m) => {
            if include_year {
                format!("{} {} '{:02}", MONTHS_SHORT[m - 1], d, y.rem_euclid(100))
            } else {
                format!("{} {}", MONTHS_SHORT[m - 1], d)
            }
        }
        _ => day.to_string(),
    }
}

#[cfg(test)]
pub fn format_day_axis(day: &str) -> String {
    format_day_short_with_year(day, false).to_ascii_uppercase()
}

pub fn format_day_axis_with_year(day: &str, include_year: bool) -> String {
    format_day_short_with_year(day, include_year).to_ascii_uppercase()
}

pub fn format_week_short(day: &str, include_year: bool) -> String {
    format_day_short_with_year(day, include_year)
}

pub fn format_month_short(ym: &str) -> String {
    let mut parts = ym.split('-');
    let (Some(y), Some(m)) = (
        parts.next().and_then(|s| s.parse::<i32>().ok()),
        parts.next().and_then(|s| s.parse::<usize>().ok()),
    ) else {
        return ym.to_string();
    };
    if (1..=12).contains(&m) {
        format!("{} '{:02}", MONTHS_SHORT[m - 1], y.rem_euclid(100))
    } else {
        ym.to_string()
    }
}

pub fn format_month_axis(ym: &str) -> String {
    let mut parts = ym.split('-');
    let (Some(y), Some(m)) = (
        parts.next().and_then(|s| s.parse::<i32>().ok()),
        parts.next().and_then(|s| s.parse::<usize>().ok()),
    ) else {
        return ym.to_ascii_uppercase();
    };
    if (1..=12).contains(&m) {
        format!(
            "{} {:02}",
            MONTHS_SHORT[m - 1].to_ascii_uppercase(),
            y.rem_euclid(100)
        )
    } else {
        ym.to_ascii_uppercase()
    }
}

pub fn format_hour_short(hour_start_ms: i64) -> String {
    match Local.timestamp_millis_opt(hour_start_ms).single() {
        Some(dt) => {
            let base = if dt.minute() == 0 {
                dt.format("%-I %p").to_string()
            } else {
                dt.format("%-I:%M %p").to_string()
            };
            let cur_off = dt.offset().local_minus_utc();
            let prev_off = Local
                .timestamp_millis_opt(hour_start_ms.saturating_sub(HOUR_MS))
                .single()
                .map(|d| d.offset().local_minus_utc());
            let next_off = Local
                .timestamp_millis_opt(hour_start_ms.saturating_add(HOUR_MS))
                .single()
                .map(|d| d.offset().local_minus_utc());
            if prev_off.is_some_and(|o| o != cur_off) || next_off.is_some_and(|o| o != cur_off) {
                let tz = dt.format("%Z").to_string();
                if !tz.is_empty() {
                    format!("{base} {tz}")
                } else {
                    format!("{base} {}", dt.format("%:z"))
                }
            } else {
                base
            }
        }
        None => format!("{hour_start_ms}"),
    }
}

pub fn format_hour_axis(hour_start_ms: i64) -> String {
    format_hour_short(hour_start_ms).to_ascii_uppercase()
}

pub fn format_datetime_short(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%b %-d, %-I %p").to_string(),
        None => format!("{ms}"),
    }
}

pub fn local_day_string(timestamp_ms: i64) -> String {
    match Local.timestamp_millis_opt(timestamp_ms).single() {
        Some(dt) => dt.format("%Y-%m-%d").to_string(),
        None => {
            let utc = DateTime::from_timestamp_millis(timestamp_ms).unwrap_or_default();
            utc.format("%Y-%m-%d").to_string()
        }
    }
}

pub struct LocalDayCache {
    slot_to_day: FxHashMap<i64, u32>,
    days: Vec<String>,
    day_to_idx: FxHashMap<String, u32>,
    day_to_week: Vec<u32>,
    weeks: Vec<String>,
    week_to_idx: FxHashMap<String, u32>,
    day_to_month: Vec<u32>,
    months: Vec<String>,
    month_to_idx: FxHashMap<String, u32>,
    last_slot: i64,
    last_day_idx: u32,
}

impl Default for LocalDayCache {
    fn default() -> Self {
        Self {
            slot_to_day: FxHashMap::default(),
            days: Vec::new(),
            day_to_idx: FxHashMap::default(),
            day_to_week: Vec::new(),
            weeks: Vec::new(),
            week_to_idx: FxHashMap::default(),
            day_to_month: Vec::new(),
            months: Vec::new(),
            month_to_idx: FxHashMap::default(),
            last_slot: i64::MIN,
            last_day_idx: u32::MAX,
        }
    }
}

impl LocalDayCache {
    #[inline]
    pub fn day_idx_for_ms(&mut self, timestamp_ms: i64) -> u32 {
        let slot = timestamp_ms.div_euclid(900_000);
        if self.last_day_idx != u32::MAX && self.last_slot == slot {
            return self.last_day_idx;
        }
        let idx = if let Some(&cached) = self.slot_to_day.get(&slot) {
            cached
        } else {
            let day = local_day_string(timestamp_ms);
            let id = if let Some(&existing) = self.day_to_idx.get(&day) {
                existing
            } else {
                let id = self.days.len() as u32;
                self.day_to_idx.insert(day.clone(), id);
                self.days.push(day);
                self.day_to_week.push(u32::MAX);
                self.day_to_month.push(u32::MAX);
                id
            };
            self.slot_to_day.insert(slot, id);
            id
        };
        self.last_slot = slot;
        self.last_day_idx = idx;
        idx
    }

    #[inline]
    pub fn day_str(&self, day_idx: u32) -> &str {
        &self.days[day_idx as usize]
    }

    #[inline]
    pub fn day_for_ms(&mut self, timestamp_ms: i64) -> &str {
        let idx = self.day_idx_for_ms(timestamp_ms);
        &self.days[idx as usize]
    }

    #[inline]
    pub fn week_idx_for_day(&mut self, day_idx: u32) -> u32 {
        let cached = self.day_to_week[day_idx as usize];
        if cached != u32::MAX {
            return cached;
        }
        let week = week_start_day(&self.days[day_idx as usize]);
        let wid = if let Some(&existing) = self.week_to_idx.get(&week) {
            existing
        } else {
            let wid = self.weeks.len() as u32;
            self.week_to_idx.insert(week.clone(), wid);
            self.weeks.push(week);
            wid
        };
        self.day_to_week[day_idx as usize] = wid;
        wid
    }

    #[inline]
    pub fn week_str(&self, week_idx: u32) -> &str {
        &self.weeks[week_idx as usize]
    }

    pub fn week_for_ms(&mut self, timestamp_ms: i64) -> &str {
        let day_idx = self.day_idx_for_ms(timestamp_ms);
        let wid = self.week_idx_for_day(day_idx);
        &self.weeks[wid as usize]
    }

    #[inline]
    pub fn month_idx_for_day(&mut self, day_idx: u32) -> u32 {
        let cached = self.day_to_month[day_idx as usize];
        if cached != u32::MAX {
            return cached;
        }
        let m = month_key(&self.days[day_idx as usize]);
        let mid = if let Some(&existing) = self.month_to_idx.get(m) {
            existing
        } else {
            let mid = self.months.len() as u32;
            self.month_to_idx.insert(m.to_string(), mid);
            self.months.push(m.to_string());
            mid
        };
        self.day_to_month[day_idx as usize] = mid;
        mid
    }

    #[inline]
    pub fn month_str(&self, month_idx: u32) -> &str {
        &self.months[month_idx as usize]
    }

    pub fn into_days(self) -> Vec<String> {
        self.days
    }
}

pub fn local_today(now_ms: i64) -> NaiveDate {
    Local
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|dt| dt.date_naive())
        .unwrap_or_else(|| {
            DateTime::from_timestamp_millis(now_ms)
                .unwrap_or_default()
                .date_naive()
        })
}

pub fn parse_ymd(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok()
}

pub fn make_window(
    preset: WindowPreset,
    now_ms: i64,
    earliest_record_ms: Option<i64>,
    custom_since: Option<&str>,
    custom_until: Option<&str>,
) -> UsageWindow {
    if preset.is_hourly() {
        // Exact rolling 24h window aligned to the next minute boundary so live turns appear
        // immediately while matching T3 Code's rolling 24h horizon (never dropping up to 59m).
        let until_time_ms = (now_ms.div_euclid(60_000) + 1) * 60_000;
        let since_time_ms = until_time_ms - 24 * HOUR_MS;
        let since_day = local_day_string(since_time_ms);
        let until_day = local_day_string(until_time_ms - 1);
        return UsageWindow {
            preset,
            resolution: ChartResolution::Hour,
            since_day,
            until_day,
            since_time_ms: Some(since_time_ms),
            until_time_ms: Some(until_time_ms),
        };
    }

    let today = local_today(now_ms);
    let (since, until) = if let Some(days) = preset.fixed_days() {
        (today - Duration::days(days - 1), today)
    } else if preset == WindowPreset::AllTime {
        let earliest = earliest_record_ms
            .map(local_day_string)
            .and_then(|s| parse_ymd(&s))
            .map(|d| d.min(today))
            .unwrap_or_else(|| today - Duration::days(29));
        (earliest, today)
    } else {
        // Custom date range
        match (
            custom_since.and_then(parse_ymd),
            custom_until.and_then(parse_ymd),
        ) {
            (Some(a), Some(b)) => {
                if a <= b {
                    (a, b)
                } else {
                    (b, a)
                }
            }
            (Some(a), None) => (a.min(today), today),
            (None, Some(b)) => (b - Duration::days(29), b),
            (None, None) => (today - Duration::days(29), today),
        }
    };

    let span_days = (until - since).num_days() + 1;
    let resolution = if span_days <= 95 {
        ChartResolution::Day
    } else if span_days <= 730 {
        ChartResolution::Week
    } else {
        ChartResolution::Month
    };

    UsageWindow {
        preset,
        resolution,
        since_day: since.format("%Y-%m-%d").to_string(),
        until_day: until.format("%Y-%m-%d").to_string(),
        since_time_ms: None,
        until_time_ms: None,
    }
}

pub fn week_start_day(day: &str) -> String {
    let Some(date) = parse_ymd(day) else {
        return day.to_string();
    };
    let offset = i64::from(date.weekday().num_days_from_monday());
    (date - Duration::days(offset))
        .format("%Y-%m-%d")
        .to_string()
}

pub fn month_key(day: &str) -> &str {
    day.get(..7).unwrap_or(day)
}

pub fn enumerate_days(since_day: &str, until_day: &str) -> Vec<String> {
    let Some(start) = parse_ymd(since_day) else {
        return Vec::new();
    };
    let Some(end) = parse_ymd(until_day) else {
        return Vec::new();
    };
    if end < start {
        return Vec::new();
    }
    let mut days = Vec::new();
    let mut cursor = start;
    while cursor <= end {
        days.push(cursor.format("%Y-%m-%d").to_string());
        cursor += Duration::days(1);
    }
    days
}

pub fn enumerate_weeks(since_day: &str, until_day: &str) -> Vec<String> {
    let Some(start) = parse_ymd(since_day) else {
        return Vec::new();
    };
    let Some(end) = parse_ymd(until_day) else {
        return Vec::new();
    };
    if end < start {
        return Vec::new();
    }
    let mut cursor = start - Duration::days(i64::from(start.weekday().num_days_from_monday()));
    let mut out = Vec::new();
    while cursor <= end {
        out.push(cursor.format("%Y-%m-%d").to_string());
        cursor += Duration::days(7);
    }
    out
}

pub fn enumerate_months(since_day: &str, until_day: &str) -> Vec<String> {
    let Some(start) = parse_ymd(since_day) else {
        return Vec::new();
    };
    let Some(end) = parse_ymd(until_day) else {
        return Vec::new();
    };
    if end < start {
        return Vec::new();
    }
    let mut y = start.year();
    let mut m = start.month();
    let end_y = end.year();
    let end_m = end.month();
    let mut out = BTreeSet::new();
    while (y, m) <= (end_y, end_m) {
        out.insert(format!("{y:04}-{m:02}"));
        if m == 12 {
            y += 1;
            m = 1;
        } else {
            m += 1;
        }
    }
    out.into_iter().collect()
}

pub fn enumerate_hour_starts(since_time_ms: i64, until_time_ms: i64) -> Vec<i64> {
    if until_time_ms <= since_time_ms {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = since_time_ms;
    while cursor < until_time_ms {
        out.push(cursor);
        cursor += HOUR_MS;
    }
    out
}

pub fn window_range_label(window: &UsageWindow) -> String {
    if let (Some(start), Some(end)) = (window.since_time_ms, window.until_time_ms) {
        format!(
            "{} to {}",
            format_datetime_short(start),
            format_datetime_short(end)
        )
    } else {
        let include_year = window.since_day.get(..4) != window.until_day.get(..4);
        format!(
            "{} to {}",
            format_day_short_with_year(&window.since_day, include_year),
            format_day_short_with_year(&window.until_day, include_year)
        )
    }
}

pub fn parse_timestamp_str_or_num_ms(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64().and_then(parse_timestamp_f64_ms),
        serde_json::Value::String(s) => parse_timestamp_str_ms(s),
        _ => None,
    }
}

pub fn parse_timestamp_f64_ms(f: f64) -> Option<i64> {
    if !f.is_finite() || f <= 0.0 {
        return None;
    }
    if f >= MIN_VALID_TIMESTAMP_MS as f64 && f <= MAX_VALID_TIMESTAMP_MS as f64 {
        return validate_timestamp_ms(f.trunc() as i64);
    }
    let ms = f * 1000.0;
    if ms >= MIN_VALID_TIMESTAMP_MS as f64 && ms <= MAX_VALID_TIMESTAMP_MS as f64 {
        return validate_timestamp_ms(ms.trunc() as i64);
    }
    None
}

pub fn parse_timestamp_str_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return validate_timestamp_ms(dt.timestamp_millis());
    }
    if let Ok(n) = s.parse::<f64>()
        && n.is_finite()
    {
        return parse_timestamp_f64_ms(n);
    }
    None
}

pub fn token_count_f64(value: Option<f64>) -> u64 {
    const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;
    match value {
        Some(f) if f.is_finite() && f > 0.0 && f < MAX_EXACT_F64_INT => f.trunc() as u64,
        _ => 0,
    }
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Normalizes a project workspace path (`cwd` or `file://` URI) into a canonical path string.
pub fn normalize_project_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let decoded = if let Some(rest) = trimmed.strip_prefix("file://localhost/") {
        format!("/{}", percent_decode(rest))
    } else if let Some(rest) = trimmed.strip_prefix("file://") {
        percent_decode(rest)
    } else {
        trimmed.to_string()
    };
    let clean = decoded.trim();
    if clean.is_empty() {
        return None;
    }
    if clean == "/" {
        return Some("/".to_string());
    }
    let no_trail = clean.trim_end_matches(['/', '\\']);
    if no_trail.is_empty() {
        Some("/".to_string())
    } else if std::path::Path::new(no_trail)
        .components()
        .all(|c| matches!(c, std::path::Component::CurDir))
    {
        None
    } else {
        Some(no_trail.to_string())
    }
}

pub fn shorten_home_path(path: &str, home: Option<&str>) -> String {
    if let Some(h) = home.filter(|h| !h.is_empty())
        && let Some(rest) = path.strip_prefix(h)
    {
        if rest.is_empty() {
            return "~".to_string();
        }
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    path.to_string()
}

/// Best-effort fallback project name derived from Claude's hyphen-encoded project dir
/// when JSONL lines omit `cwd`.
pub fn decode_claude_project_dir_fallback(dir_name: &str) -> Option<String> {
    let trimmed = dir_name.trim().trim_start_matches('-');
    if trimmed.is_empty() {
        return None;
    }
    // Check if an obvious `/Users/<name>/...` layout converts nicely only if no real cwd exists
    let replaced = format!("/{}", trimmed.replace('-', "/"));
    Some(replaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_tokens_matching_t3code() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1K");
        assert_eq!(format_tokens(999_999), "1M");
        assert_eq!(format_tokens(64_200_000), "64.2M");
        assert_eq!(format_tokens(175_000_000), "175M");
        assert_eq!(format_tokens(250_000_000), "250M");
        assert_eq!(format_tokens(2_040_000_000), "2.04B");
        assert_eq!(format_tokens(14_200_000_000), "14.2B");
        assert_eq!(format_tokens(17_500_000_000), "17.5B");
    }

    #[test]
    fn formats_usd_and_percent() {
        assert_eq!(format_usd(0.0), "$0.00");
        assert_eq!(format_usd(12345.67), "$12,345.67");
        assert_eq!(format_usd(1234.564), "$1,234.56");
        assert_eq!(format_percent(0.974), "97.4%");
        assert_eq!(format_percent(0.0001), "<0.1%");
        assert_eq!(format_day_short("2026-11-14"), "Nov 14");
        assert_eq!(format_day_axis("2026-11-14"), "NOV 14");
        assert_eq!(format_day_short_with_year("2026-11-14", true), "Nov 14 '26");
        assert_eq!(format_month_short("2026-06"), "Jun '26");
        assert_eq!(format_month_axis("2026-06"), "JUN 26");
    }

    #[test]
    fn window_resolutions_and_custom_ranges() {
        let now_ms = chrono::Utc
            .with_ymd_and_hms(2026, 11, 20, 12, 8, 30)
            .unwrap()
            .timestamp_millis();
        let w_24h = make_window(WindowPreset::Past24h, now_ms, None, None, None);
        assert_eq!(w_24h.resolution, ChartResolution::Hour);
        let since_24h = w_24h.since_time_ms.unwrap();
        let until_24h = w_24h.until_time_ms.unwrap();
        assert_eq!(until_24h - since_24h, 24 * HOUR_MS);
        assert_eq!(enumerate_hour_starts(since_24h, until_24h).len(), 24);
        // Includes both a live record at now_ms and a record from 23h50m ago
        assert!(now_ms >= since_24h && now_ms < until_24h);
        let prev_23h50m = now_ms - (23 * HOUR_MS + 50 * 60_000);
        assert!(prev_23h50m >= since_24h && prev_23h50m < until_24h);

        let w_6m = make_window(WindowPreset::Months6, now_ms, None, None, None);
        assert_eq!(w_6m.resolution, ChartResolution::Week);

        let w_all = make_window(
            WindowPreset::AllTime,
            now_ms,
            Some(
                chrono::Utc
                    .with_ymd_and_hms(2023, 5, 1, 0, 0, 0)
                    .unwrap()
                    .timestamp_millis(),
            ),
            None,
            None,
        );
        assert_eq!(w_all.resolution, ChartResolution::Month);

        // Inverted custom dates should normalize cleanly
        let w_custom = make_window(
            WindowPreset::Custom,
            now_ms,
            None,
            Some("2026-10-15"),
            Some("2026-09-01"),
        );
        assert_eq!(w_custom.since_day, "2026-09-01");
        assert_eq!(w_custom.until_day, "2026-10-15");
        assert_eq!(w_custom.resolution, ChartResolution::Day);
    }

    #[test]
    fn normalizes_project_uris_and_paths() {
        assert_eq!(
            normalize_project_path("file:///Users/alice/my%20repo/"),
            Some("/Users/alice/my repo".to_string())
        );
        assert_eq!(
            normalize_project_path("file://localhost/Users/alice/dev/"),
            Some("/Users/alice/dev".to_string())
        );
        assert_eq!(
            shorten_home_path("/Users/alice/dev/ai_usage", Some("/Users/alice")),
            "~/dev/ai_usage"
        );
    }

    #[test]
    fn local_day_cache_matches_local_day_string() {
        let mut cache = LocalDayCache::default();
        let samples = [
            1_704_067_199_000i64, // Dec 31 2023 23:59:59 UTC
            1_704_067_200_000,    // Jan 01 2024 00:00:00 UTC
            1_704_067_500_000,    // Jan 01 2024 00:05:00 UTC (same 15m slot)
            1_763_600_000_000,    // Nov 2025
            1_795_120_000_000,    // Nov 2026
            1_795_120_123_456,
        ];
        for ts in samples {
            let expected = local_day_string(ts);
            assert_eq!(cache.day_for_ms(ts), expected);
            assert_eq!(cache.week_for_ms(ts), week_start_day(&expected));
        }
    }

    #[test]
    fn format_usd_avoids_negative_zero_and_timestamp_validator_rejects_corrupt_values() {
        assert_eq!(format_usd(-0.001), "$0.00");
        assert_eq!(format_usd(-0.004), "$0.00");
        assert_eq!(format_usd(-0.01), "-$0.01");
        assert_eq!(format_usd(f64::NAN), "$0.00");
        assert_eq!(parse_timestamp_f64_ms(0.0), None);
        assert_eq!(parse_timestamp_f64_ms(-1000.0), None);
        assert_eq!(parse_timestamp_f64_ms(1.0), None);
        assert_eq!(parse_timestamp_f64_ms(1e30), None);
        assert_eq!(parse_timestamp_str_ms("1970-01-01T00:00:00Z"), None);
        assert_eq!(
            parse_timestamp_f64_ms(1_795_000_000.0),
            Some(1_795_000_000_000)
        );
        assert_eq!(
            parse_timestamp_f64_ms(978_307_200_000.0),
            Some(978_307_200_000)
        );
        assert_eq!(token_count_f64(Some(123.9)), 123);
        assert_eq!(token_count_f64(Some(-5.0)), 0);
        assert_eq!(token_count_f64(Some(9_007_199_254_740_992.0)), 0);
        assert_eq!(token_count_f64(Some(1e25)), 0);
    }
}
