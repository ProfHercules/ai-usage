#[cfg(target_os = "macos")]
mod macos_tray;

#[cfg(target_os = "macos")]
pub use macos_tray::MacTrayController;

use crate::usage::format::{format_count, format_tokens, format_usd};
use crate::usage::settings::{AutoRefreshInterval, ThemePreset, TrayDisplayMode};
use crate::usage::types::{ChartMode, ChartStacking, ChartStyle, UsageMetric, WindowPreset};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    TogglePopover,
    HidePopover,
    ShowWindow,
    HideWindow,
    OpenSettings,
    HideSettings,
    OpenPrices,
    Refresh,
    SetMetric(UsageMetric),
    SetWindow(WindowPreset),
    SetChartMode(ChartMode),
    SetChartStyle(ChartStyle),
    SetChartStacking(ChartStacking),
    SetTheme(ThemePreset),
    SetScalePercent(u16),
    SetTrayDisplay(TrayDisplayMode),
    SetAutoRefresh(AutoRefreshInterval),
    SetMenuBarOnly(bool),
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TraySnapshot {
    pub today_cost_usd: f64,
    pub today_tokens: u64,
    pub today_sessions: u64,
    pub window_label: String,
    pub window_cost_usd: f64,
    pub window_tokens: u64,
    pub window_sessions: u64,
    pub filter_label: Option<String>,
    pub top_providers: Vec<(String, String)>,
    pub is_scanning: bool,
    pub has_data: bool,
    pub window_visible: bool,
    pub metric: UsageMetric,
    pub window_preset: WindowPreset,
    pub tray_display: TrayDisplayMode,
    pub auto_refresh: AutoRefreshInterval,
    pub menu_bar_only: bool,
}

impl Default for TraySnapshot {
    fn default() -> Self {
        Self {
            today_cost_usd: 0.0,
            today_tokens: 0,
            today_sessions: 0,
            window_label: WindowPreset::Days30.short_label().to_string(),
            window_cost_usd: 0.0,
            window_tokens: 0,
            window_sessions: 0,
            filter_label: None,
            top_providers: Vec::new(),
            is_scanning: false,
            has_data: false,
            window_visible: true,
            metric: UsageMetric::Cost,
            window_preset: WindowPreset::Days30,
            tray_display: TrayDisplayMode::default(),
            auto_refresh: AutoRefreshInterval::default(),
            menu_bar_only: false,
        }
    }
}

/// Formats the compact Menu Bar readout displayed beside the monochrome template icon.
pub fn format_tray_title(snap: &TraySnapshot) -> String {
    if snap.tray_display == TrayDisplayMode::IconOnly {
        return String::new();
    }
    if snap.is_scanning && !snap.has_data {
        return " …".to_string();
    }
    let value = match snap.tray_display {
        TrayDisplayMode::TodayCost => format_usd(snap.today_cost_usd),
        TrayDisplayMode::TodayTokens => format_tokens(snap.today_tokens),
        TrayDisplayMode::ActiveWindow => match snap.metric {
            UsageMetric::Cost => format_usd(snap.window_cost_usd),
            UsageMetric::Tokens => format_tokens(snap.window_tokens),
        },
        TrayDisplayMode::IconOnly => return String::new(),
    };
    format!(" {value}")
}

fn resolve_window_label(snap: &TraySnapshot) -> &str {
    let trimmed = snap.window_label.trim();
    if trimmed.is_empty() {
        snap.window_preset.short_label()
    } else {
        trimmed
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn format_tray_tooltip(snap: &TraySnapshot) -> String {
    if snap.is_scanning && !snap.has_data {
        return "AI Usage — Scanning local usage…".to_string();
    }
    let filter_suffix = snap
        .filter_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if snap.tray_display == TrayDisplayMode::ActiveWindow {
        let win_label = resolve_window_label(snap);
        match filter_suffix {
            Some(f) => format!(
                "AI Usage — {win_label} · {f}: {} · {} tokens",
                format_usd(snap.window_cost_usd),
                format_tokens(snap.window_tokens),
            ),
            None => format!(
                "AI Usage — {win_label}: {} · {} tokens",
                format_usd(snap.window_cost_usd),
                format_tokens(snap.window_tokens),
            ),
        }
    } else {
        match filter_suffix {
            Some(f) => format!(
                "AI Usage — Today · {f}: {} · {} tokens",
                format_usd(snap.today_cost_usd),
                format_tokens(snap.today_tokens),
            ),
            None => format!(
                "AI Usage — Today: {} · {} tokens",
                format_usd(snap.today_cost_usd),
                format_tokens(snap.today_tokens),
            ),
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn format_menu_summary_lines(snap: &TraySnapshot) -> Vec<String> {
    if snap.is_scanning && !snap.has_data {
        return vec!["Scanning local AI usage…".to_string()];
    }

    let filter_note = snap
        .filter_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let session_noun = if snap.today_sessions == 1 {
        "session"
    } else {
        "sessions"
    };
    let today_line = match filter_note {
        Some(f) => format!(
            "Today ({f}) · {} · {} tokens ({} {session_noun})",
            format_usd(snap.today_cost_usd),
            format_tokens(snap.today_tokens),
            format_count(snap.today_sessions),
        ),
        None => format!(
            "Today · {} · {} tokens ({} {session_noun})",
            format_usd(snap.today_cost_usd),
            format_tokens(snap.today_tokens),
            format_count(snap.today_sessions),
        ),
    };

    let win_label = resolve_window_label(snap);
    let window_line = match filter_note {
        Some(f) => format!(
            "{win_label} ({f}) · {} · {} tokens",
            format_usd(snap.window_cost_usd),
            format_tokens(snap.window_tokens),
        ),
        None => format!(
            "{win_label} · {} · {} tokens",
            format_usd(snap.window_cost_usd),
            format_tokens(snap.window_tokens),
        ),
    };

    let mut lines = Vec::with_capacity(2 + snap.top_providers.len().min(3));
    if snap.tray_display == TrayDisplayMode::ActiveWindow {
        lines.push(window_line);
        lines.push(today_line);
    } else {
        lines.push(today_line);
        lines.push(window_line);
    }
    for (provider, value) in snap.top_providers.iter().take(3) {
        lines.push(format!("   {provider} · {value}"));
    }
    lines
}

/// Screen & status bar geometry (in AppKit bottom-up points) for anchoring the menu bar popover.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct PopoverAnchorMetrics {
    pub button_x: f64,
    pub button_y: f64,
    pub button_width: f64,
    pub screen_x: f64,
    pub screen_width: f64,
    pub visible_top_y: f64,
    pub popover_width: f64,
    pub edge_margin: f64,
    pub vertical_gap: f64,
}

/// Computes the AppKit bottom-up `(x, top_y)` top-left point for anchoring a floating popover
/// directly beneath the macOS status bar item button, clamped cleanly inside the active screen.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn compute_popover_top_left(m: PopoverAnchorMetrics) -> (f64, f64) {
    let btn_center_x = m.button_x + m.button_width * 0.5;
    let min_x = m.screen_x + m.edge_margin;
    let max_x = (m.screen_x + m.screen_width - m.popover_width - m.edge_margin).max(min_x);
    let x = (btn_center_x - m.popover_width * 0.5).clamp(min_x, max_x);
    let menu_bar_bottom = m.button_y.min(m.visible_top_y);
    let top_y = menu_bar_bottom - m.vertical_gap;
    (x.round(), top_y.round())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn snapshots_equal(a: &TraySnapshot, b: &TraySnapshot) -> bool {
    a.today_cost_usd.to_bits() == b.today_cost_usd.to_bits()
        && a.today_tokens == b.today_tokens
        && a.today_sessions == b.today_sessions
        && a.window_label == b.window_label
        && a.window_cost_usd.to_bits() == b.window_cost_usd.to_bits()
        && a.window_tokens == b.window_tokens
        && a.window_sessions == b.window_sessions
        && a.filter_label == b.filter_label
        && a.top_providers == b.top_providers
        && a.is_scanning == b.is_scanning
        && a.has_data == b.has_data
        && a.window_visible == b.window_visible
        && a.metric == b.metric
        && a.window_preset == b.window_preset
        && a.tray_display == b.tray_display
        && a.auto_refresh == b.auto_refresh
        && a.menu_bar_only == b.menu_bar_only
}

#[cfg(not(target_os = "macos"))]
pub struct MacTrayController;

#[cfg(not(target_os = "macos"))]
impl MacTrayController {
    pub fn install(_on_cmd: impl Fn(TrayCommand) + Send + Sync + 'static) -> Option<Self> {
        None
    }

    pub fn update(&mut self, _snap: &TraySnapshot) {}

    pub fn apply_activation_policy(_menu_bar_only: bool, _dock_icon_png: &[u8]) {}

    pub fn position_popover(&self, _popover_wh: &rune::WindowHandle, _fallback_width: f64) {}

    pub fn is_mouse_in_status_item(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> TraySnapshot {
        TraySnapshot {
            today_cost_usd: 18.4,
            today_tokens: 420_000_000,
            today_sessions: 7,
            window_label: "30d".to_string(),
            window_cost_usd: 312.75,
            window_tokens: 8_400_000_000,
            window_sessions: 94,
            filter_label: None,
            top_providers: vec![
                ("Claude Code".to_string(), "$210.50".to_string()),
                ("Codex".to_string(), "$78.25".to_string()),
                ("Antigravity".to_string(), "$24.00".to_string()),
                ("OpenCode".to_string(), "$1.00".to_string()),
            ],
            is_scanning: false,
            has_data: true,
            window_visible: true,
            metric: UsageMetric::Cost,
            window_preset: WindowPreset::Days30,
            tray_display: TrayDisplayMode::ActiveWindow,
            auto_refresh: AutoRefreshInterval::Seconds30,
            menu_bar_only: false,
        }
    }

    #[test]
    fn format_tray_title_handles_all_display_modes() {
        let mut snap = sample_snapshot();

        assert_eq!(
            TraySnapshot::default().tray_display,
            TrayDisplayMode::ActiveWindow
        );
        assert_eq!(format_tray_title(&snap), " $312.75");

        snap.metric = UsageMetric::Tokens;
        assert_eq!(format_tray_title(&snap), " 8.40B");

        snap.tray_display = TrayDisplayMode::TodayCost;
        assert_eq!(format_tray_title(&snap), " $18.40");

        snap.tray_display = TrayDisplayMode::TodayTokens;
        assert_eq!(format_tray_title(&snap), " 420M");

        snap.tray_display = TrayDisplayMode::IconOnly;
        assert_eq!(format_tray_title(&snap), "");
    }

    #[test]
    fn format_tray_title_handles_scanning_states() {
        let mut snap = sample_snapshot();
        snap.is_scanning = true;
        snap.has_data = false;

        snap.tray_display = TrayDisplayMode::TodayCost;
        assert_eq!(format_tray_title(&snap), " …");

        snap.tray_display = TrayDisplayMode::TodayTokens;
        assert_eq!(format_tray_title(&snap), " …");

        snap.tray_display = TrayDisplayMode::ActiveWindow;
        assert_eq!(format_tray_title(&snap), " …");

        // IconOnly stays empty even while initially scanning.
        snap.tray_display = TrayDisplayMode::IconOnly;
        assert_eq!(format_tray_title(&snap), "");

        // Once data is hydrated, background refreshes still show live numbers.
        snap.has_data = true;
        snap.tray_display = TrayDisplayMode::ActiveWindow;
        assert_eq!(format_tray_title(&snap), " $312.75");
    }

    #[test]
    fn format_menu_summary_and_tooltip_include_filters_and_active_order() {
        let mut snap = sample_snapshot();
        let lines = format_menu_summary_lines(&snap);
        assert_eq!(lines.len(), 5);
        // ActiveWindow puts the active window summary first
        assert_eq!(lines[0], "30d · $312.75 · 8.40B tokens");
        assert_eq!(lines[1], "Today · $18.40 · 420M tokens (7 sessions)");
        assert_eq!(lines[2], "   Claude Code · $210.50");
        assert_eq!(lines[3], "   Codex · $78.25");
        assert_eq!(lines[4], "   Antigravity · $24.00");
        assert_eq!(
            format_tray_tooltip(&snap),
            "AI Usage — 30d: $312.75 · 8.40B tokens"
        );

        // Filter label appears in both menu summary and tooltip
        snap.filter_label = Some("wave-rewrite +1 · 2 providers".to_string());
        let filtered_lines = format_menu_summary_lines(&snap);
        assert_eq!(
            filtered_lines[0],
            "30d (wave-rewrite +1 · 2 providers) · $312.75 · 8.40B tokens"
        );
        assert_eq!(
            filtered_lines[1],
            "Today (wave-rewrite +1 · 2 providers) · $18.40 · 420M tokens (7 sessions)"
        );
        assert_eq!(
            format_tray_tooltip(&snap),
            "AI Usage — 30d · wave-rewrite +1 · 2 providers: $312.75 · 8.40B tokens"
        );

        // Today modes keep Today summary first
        snap.tray_display = TrayDisplayMode::TodayCost;
        snap.today_sessions = 1;
        let today_lines = format_menu_summary_lines(&snap);
        assert_eq!(
            today_lines[0],
            "Today (wave-rewrite +1 · 2 providers) · $18.40 · 420M tokens (1 session)"
        );
        assert_eq!(
            today_lines[1],
            "30d (wave-rewrite +1 · 2 providers) · $312.75 · 8.40B tokens"
        );
        assert_eq!(
            format_tray_tooltip(&snap),
            "AI Usage — Today · wave-rewrite +1 · 2 providers: $18.40 · 420M tokens"
        );

        snap.is_scanning = true;
        snap.has_data = false;
        assert_eq!(
            format_menu_summary_lines(&snap),
            vec!["Scanning local AI usage…"]
        );
    }

    #[test]
    fn compute_popover_top_left_centers_and_clamps_to_screen() {
        // Centered under status item on 1512pt MacBook screen
        let (x, y) = compute_popover_top_left(PopoverAnchorMetrics {
            button_x: 1000.0,
            button_y: 945.0,
            button_width: 72.0,
            screen_x: 0.0,
            screen_width: 1512.0,
            visible_top_y: 945.0,
            popover_width: 396.0,
            edge_margin: 8.0,
            vertical_gap: 6.0,
        });
        assert_eq!(x, 838.0);
        assert_eq!(y, 939.0);

        // Near right edge: clamps cleanly with 8pt margin
        let (x_right, y_right) = compute_popover_top_left(PopoverAnchorMetrics {
            button_x: 1440.0,
            button_y: 945.0,
            button_width: 64.0,
            screen_x: 0.0,
            screen_width: 1512.0,
            visible_top_y: 945.0,
            popover_width: 396.0,
            edge_margin: 8.0,
            vertical_gap: 6.0,
        });
        assert_eq!(x_right, 1512.0 - 396.0 - 8.0);
        assert_eq!(y_right, 939.0);

        // Secondary display on the left (negative origin)
        let (x_ext, y_ext) = compute_popover_top_left(PopoverAnchorMetrics {
            button_x: -200.0,
            button_y: 1050.0,
            button_width: 80.0,
            screen_x: -1920.0,
            screen_width: 1920.0,
            visible_top_y: 1050.0,
            popover_width: 396.0,
            edge_margin: 8.0,
            vertical_gap: 6.0,
        });
        assert_eq!(x_ext, -396.0 - 8.0);
        assert_eq!(y_ext, 1044.0);
    }
}
