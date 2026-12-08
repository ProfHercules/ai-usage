use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use rune::{
    Cx, El, Image, ImageCache, Key, KeyEvent, SystemMaterial, Tx, Waker, col, el, icon, row, text,
};
use rune_kit::{Menu, MenuItem};

use crate::platform::TrayCommand;
use crate::usage::aggregate::{aggregate_records, merge_buckets, resolve_model_aliases};
use crate::usage::demo::{demo_6m_records, demo_rates, demo_window};
use crate::usage::format::{
    HOUR_MS, format_count, format_percent, format_tokens, format_usd, make_window,
    window_range_label,
};
use crate::usage::project::ProjectRootResolver;
use crate::usage::scanner::{compute_view_data, hours_for_window, periods_for_window};
use crate::usage::settings::{AutoRefreshInterval, ThemePreset, TrayDisplayMode};
use crate::usage::types::{
    ChartMode, ChartStacking, ChartStyle, MergedUsage, UsageMetric, UsageProviderKind,
    UsageWindow, WindowPreset,
};

use super::chart::{
    ChartHover, ChartPeriods, ChartProps, render_provider_chart, render_series_swatch,
};
use super::glass::GlassPalette;
use super::icons::{
    ANTIGRAVITY_PNG_BYTES, EXPAND_APP_ICON, MORE_HORIZONTAL_ICON, REFRESH_ICON, provider_icon_el,
};
use super::theme::{UsageTheme, num_font, render_keycap, ui_font};

pub const POPOVER_WIDTH: f32 = 392.0;
pub const POPOVER_INITIAL_HEIGHT: f32 = 576.0;

const POPOVER_WINDOW_PRESETS: [WindowPreset; 5] = [
    WindowPreset::Past24h,
    WindowPreset::Days7,
    WindowPreset::Days30,
    WindowPreset::Days90,
    WindowPreset::AllTime,
];

#[derive(Clone)]
pub struct PopoverSnapshot {
    pub theme: ThemePreset,
    pub metric: UsageMetric,
    pub chart_mode: ChartMode,
    pub chart_style: ChartStyle,
    pub chart_stacking: ChartStacking,
    pub window: UsageWindow,
    pub periods: Vec<String>,
    pub hours: Vec<i64>,
    pub merged: MergedUsage,
    pub active_providers: Vec<UsageProviderKind>,
    pub today_cost_usd: f64,
    pub today_tokens: u64,
    pub today_sessions: u64,
    pub filter_label: Option<String>,
    pub tray_display: TrayDisplayMode,
    pub auto_refresh: AutoRefreshInterval,
    pub menu_bar_only: bool,
    pub is_scanning: bool,
    pub is_computing: bool,
    pub has_data: bool,
    pub last_refreshed_at_ms: Option<i64>,
    pub window_visible: bool,
    pub demo_now_ms: Option<i64>,
}

impl Default for PopoverSnapshot {
    fn default() -> Self {
        let now_ms = Utc::now().timestamp_millis();
        let window = make_window(WindowPreset::Days7, now_ms, None, None, None);
        let periods = periods_for_window(&window);
        let hours = hours_for_window(&window);
        Self {
            theme: ThemePreset::System,
            metric: UsageMetric::Tokens,
            chart_mode: ChartMode::Periodic,
            chart_style: ChartStyle::default(),
            chart_stacking: ChartStacking::default(),
            window,
            periods,
            hours,
            merged: MergedUsage::default(),
            active_providers: Vec::new(),
            today_cost_usd: 0.0,
            today_tokens: 0,
            today_sessions: 0,
            filter_label: None,
            tray_display: TrayDisplayMode::default(),
            auto_refresh: AutoRefreshInterval::default(),
            menu_bar_only: false,
            is_scanning: false,
            is_computing: false,
            has_data: false,
            last_refreshed_at_ms: None,
            window_visible: true,
            demo_now_ms: None,
        }
    }
}

pub struct PopoverState {
    pub data: PopoverSnapshot,
    pub hover: Option<ChartHover>,
    pub menu_open: bool,
    pub is_open: bool,
    pub now_ms: i64,
    pub appearance_override: Option<bool>,
    pub contrast_override: Option<bool>,
    pub on_cmd: Option<Arc<dyn Fn(TrayCommand) + Send + Sync + 'static>>,
    pub on_blur: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    pub images: Option<ImageCache>,
    pub antigravity_img: Option<Image>,
}

impl Default for PopoverState {
    fn default() -> Self {
        Self::new()
    }
}

impl PopoverState {
    pub fn new() -> Self {
        Self::with_callbacks(None, None)
    }

    pub fn with_callbacks(
        on_cmd: Option<Arc<dyn Fn(TrayCommand) + Send + Sync + 'static>>,
        on_blur: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) -> Self {
        Self {
            data: PopoverSnapshot::default(),
            hover: None,
            menu_open: false,
            is_open: false,
            now_ms: Utc::now().timestamp_millis(),
            appearance_override: None,
            contrast_override: None,
            on_cmd,
            on_blur,
            images: None,
            antigravity_img: None,
        }
    }

    pub fn setup(state: &mut Self, waker: Waker) {
        let cache = ImageCache::new(waker);
        let img = cache.load(ANTIGRAVITY_PNG_BYTES);
        if rune::tooling::is_headless() {
            let _ = img.wait();
        }
        state.images = Some(cache);
        state.antigravity_img = Some(img);
    }

    pub fn poll(state: &mut Self, _t: f64, tx: &mut Tx) -> bool {
        if rune::tooling::is_headless() || !state.is_open {
            return false;
        }
        let now = Utc::now().timestamp_millis();
        let changed = (now - state.now_ms).abs() >= 10_000;
        if changed {
            state.now_ms = now;
        }
        tx.wake_after(Duration::from_secs(15));
        changed
    }

    pub fn on_focus(state: &mut Self, focused: bool, _tx: &mut Tx) {
        if focused {
            state.is_open = true;
            state.now_ms = state
                .data
                .demo_now_ms
                .unwrap_or_else(|| Utc::now().timestamp_millis());
        } else if state.is_open {
            state.is_open = false;
            state.menu_open = false;
            state.hover = None;
            if let Some(ref cb) = state.on_blur {
                cb();
            }
        }
    }

    pub fn on_key(state: &mut Self, ev: &KeyEvent, _tx: &mut Tx) -> bool {
        if ev.key == Key::Escape {
            if state.menu_open {
                state.menu_open = false;
                return true;
            }
            if state.hover.is_some() {
                state.hover = None;
                return true;
            }
            state.dispatch(TrayCommand::HidePopover);
            return true;
        }
        if ev.is_command('q') {
            state.dispatch(TrayCommand::Quit);
            return true;
        }
        if ev.is_command(',') {
            state.dispatch(TrayCommand::OpenSettings);
            return true;
        }
        if ev.is_command('o') {
            state.dispatch(TrayCommand::ShowWindow);
            return true;
        }
        if ev.is_command('r') {
            state.dispatch(TrayCommand::Refresh);
            return true;
        }
        if state.menu_open {
            return false;
        }
        if !ev.mods.cmd
            && !ev.mods.ctrl
            && !ev.mods.alt
            && let Key::Text(ref ch) = ev.key
        {
            match ch.to_ascii_lowercase().as_str() {
                "c" => {
                    state.dispatch(TrayCommand::SetMetric(UsageMetric::Cost));
                    return true;
                }
                "t" => {
                    state.dispatch(TrayCommand::SetMetric(UsageMetric::Tokens));
                    return true;
                }
                "r" => {
                    state.dispatch(TrayCommand::Refresh);
                    return true;
                }
                "1" => {
                    state.dispatch(TrayCommand::SetWindow(WindowPreset::Past24h));
                    return true;
                }
                "2" => {
                    state.dispatch(TrayCommand::SetWindow(WindowPreset::Days7));
                    return true;
                }
                "3" => {
                    state.dispatch(TrayCommand::SetWindow(WindowPreset::Days30));
                    return true;
                }
                "4" => {
                    state.dispatch(TrayCommand::SetWindow(WindowPreset::Days90));
                    return true;
                }
                "5" => {
                    state.dispatch(TrayCommand::SetWindow(WindowPreset::AllTime));
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    pub fn apply_snapshot(&mut self, snap: PopoverSnapshot) {
        self.now_ms = snap
            .demo_now_ms
            .unwrap_or_else(|| Utc::now().timestamp_millis());
        if self.data.window != snap.window {
            self.hover = None;
        }
        self.data = snap;
    }

    fn dispatch(&mut self, cmd: TrayCommand) {
        if matches!(
            cmd,
            TrayCommand::ShowWindow
                | TrayCommand::OpenSettings
                | TrayCommand::HidePopover
                | TrayCommand::Quit
        ) {
            self.menu_open = false;
            self.hover = None;
            self.is_open = false;
        }
        if let Some(ref cb) = self.on_cmd {
            cb(cmd);
        } else {
            match cmd {
                TrayCommand::SetMetric(m) => self.data.metric = m,
                TrayCommand::SetChartMode(cm) => self.data.chart_mode = cm,
                TrayCommand::SetChartStyle(cs) => self.data.chart_style = cs,
                TrayCommand::SetChartStacking(st) => self.data.chart_stacking = st,
                TrayCommand::SetAutoRefresh(iv) => self.data.auto_refresh = iv,
                TrayCommand::SetTrayDisplay(td) => self.data.tray_display = td,
                TrayCommand::SetMenuBarOnly(v) => self.data.menu_bar_only = v,
                _ => {}
            }
        }
    }

    pub fn load_demo(&mut self, metric: UsageMetric, theme: ThemePreset, preset: WindowPreset) {
        let demo_now = Utc
            .from_utc_datetime(
                &NaiveDate::from_ymd_opt(2026, 11, 20)
                    .expect("valid demo date")
                    .and_hms_opt(18, 0, 0)
                    .expect("valid demo time"),
            )
            .timestamp_millis();
        let records = demo_6m_records();
        let rates = demo_rates();
        let window = if preset == WindowPreset::Days7 {
            demo_window()
        } else {
            make_window(preset, demo_now, None, None, None)
        };
        let mut resolver = ProjectRootResolver::pure();
        let view = compute_view_data(
            &records,
            window,
            "2026-11-20".to_string(),
            &rates,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &mut resolver,
        );
        let active_providers = view.merged.active_providers_ranked(metric);

        self.now_ms = demo_now;
        self.is_open = true;
        self.appearance_override = Some(theme != ThemePreset::Light);
        self.contrast_override = Some(false);
        self.data = PopoverSnapshot {
            theme,
            metric,
            chart_mode: ChartMode::Periodic,
            chart_style: ChartStyle::Line,
            chart_stacking: ChartStacking::Unstacked,
            window: view.window,
            periods: view.periods,
            hours: view.hours,
            merged: view.merged,
            active_providers,
            today_cost_usd: view.today_cost_usd,
            today_tokens: view.today_tokens,
            today_sessions: view.today_sessions,
            filter_label: None,
            tray_display: TrayDisplayMode::ActiveWindow,
            auto_refresh: AutoRefreshInterval::Seconds30,
            menu_bar_only: false,
            is_scanning: false,
            is_computing: false,
            has_data: true,
            last_refreshed_at_ms: Some(demo_now - 8_000),
            window_visible: true,
            demo_now_ms: Some(demo_now),
        };
    }
}

pub fn format_freshness_label(
    last_refreshed_at_ms: Option<i64>,
    now_ms: i64,
    is_scanning: bool,
    is_computing: bool,
) -> String {
    if is_scanning {
        return "Refreshing usage…".to_string();
    }
    if is_computing {
        return "Updating…".to_string();
    }
    match last_refreshed_at_ms {
        None => "Waiting for first scan".to_string(),
        Some(ts) => {
            let elapsed_s = ((now_ms - ts).max(0)) / 1000;
            if elapsed_s < 45 {
                "Updated just now".to_string()
            } else if elapsed_s < 3600 {
                format!("Updated {}m ago", (elapsed_s + 30) / 60)
            } else {
                format!("Updated {}h ago", elapsed_s / 3600)
            }
        }
    }
}

fn active_window_heading(window: &UsageWindow) -> String {
    match window.preset {
        WindowPreset::Past24h => "Past 24 hours".to_string(),
        WindowPreset::Days7 => "Last 7 days".to_string(),
        WindowPreset::Days30 => "Last 30 days".to_string(),
        WindowPreset::Days90 => "Last 90 days".to_string(),
        WindowPreset::Months6 => "Last 6 months".to_string(),
        WindowPreset::Year1 => "Last year".to_string(),
        WindowPreset::AllTime => "All time".to_string(),
        WindowPreset::Custom => window_range_label(window),
    }
}

pub fn popover_view(state: &PopoverState, cx: &mut Cx<PopoverState>) -> El {
    let data = &state.data;
    let dark = state.appearance_override.unwrap_or_else(|| match data.theme {
        ThemePreset::System => cx.system_dark(),
        ThemePreset::Light => false,
        ThemePreset::Dark | ThemePreset::IrisDark | ThemePreset::T3ChatDark => true,
    });
    let increased_contrast = state
        .contrast_override
        .unwrap_or_else(|| cx.system_increased_contrast());
    let glass = GlassPalette::resolve(dark, increased_contrast, cx.accent(), cx.system_contrast());
    let theme = glass.to_usage_theme();

    cx.foreground(glass.label);
    cx.focus_ring(2.0, 2.0, glass.focus_color);

    let plot_w = cx
        .layout_size("popover-chart-plot")
        .map(|s| s[0])
        .unwrap_or(316.0);

    let mut layer: Vec<El> = Vec::new();

    let header = render_popover_header(state, &glass, &theme, &mut layer);
    let hero = render_popover_hero(data, &glass);
    let chart_section = render_popover_chart(state, &glass, &theme, plot_w);
    let providers_section = render_popover_providers(state, &glass);
    let footer = render_popover_footer(data, &glass, &theme);

    let divider = || el().w_full().h(1.0).fill(glass.separator);

    let card_border_w = if glass.increased_contrast { 1.25 } else { 1.0 };
    let mut card = col()
        .key("popover-card")
        .w_full()
        .radius(16.0)
        .continuous_corners()
        .clip_rounded(16.0)
        .fill(glass.frost_veil)
        .border(card_border_w, glass.rim_top)
        .child(header)
        .child(divider())
        .child(hero)
        .child(divider())
        .child(chart_section);

    if let Some(providers_el) = providers_section {
        card = card.child(divider()).child(providers_el);
    }

    card = card.child(divider()).child(footer);

    el().key("popover-root")
        .w(POPOVER_WIDTH)
        .radius(16.0)
        .continuous_corners()
        .system_material(SystemMaterial::Glass)
        .fill(glass.headless_backdrop)
        .on_background_press(|s: &mut PopoverState| {
            if s.hover.is_some_and(|h| h.keyboard) {
                s.hover = None;
            }
        })
        .child(card)
        .children(layer)
}

fn render_popover_header(
    state: &PopoverState,
    glass: &GlassPalette,
    theme: &UsageTheme,
    layer: &mut Vec<El>,
) -> El {
    let data = &state.data;
    let status_dot_color = if data.is_scanning || data.is_computing {
        glass.status_scanning
    } else if data.auto_refresh != AutoRefreshInterval::Off {
        glass.status_live
    } else {
        glass.tertiary_label
    };

    let freshness = format_freshness_label(
        data.last_refreshed_at_ms,
        state.now_ms,
        data.is_scanning,
        data.is_computing,
    );

    let mut title_row = row().center_y().gap(8.0).child(
        text("AI Usage")
            .role("heading")
            .level(1)
            .font(ui_font(14.0, 500.0, 20.0))
            .color(glass.label),
    );

    if let Some(ref filter) = data.filter_label
        && !filter.trim().is_empty()
    {
        title_row = title_row.child(
            row()
                .h(20.0)
                .px(8.0)
                .max_w(136.0)
                .center_y()
                .radius(6.0)
                .fill(glass.seg_track)
                .border(1.0, glass.seg_track_border)
                .child(
                    text(filter.clone())
                        .font(ui_font(11.0, 500.0, 14.0))
                        .color(glass.secondary_label)
                        .truncate(),
                ),
        );
    }

    let left = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(title_row)
        .child(
            row()
                .role("status")
                .center_y()
                .gap(6.0)
                .child(el().size(6.0, 6.0).radius(3.0).fill(status_dot_color))
                .child(
                    text(freshness)
                        .font(ui_font(12.0, 400.0, 16.0))
                        .color(glass.tertiary_label)
                        .truncate(),
                ),
        );

    let metric_seg = render_glass_segmented(
        "pop-metric",
        "Metric",
        &["Cost", "Tokens"],
        match data.metric {
            UsageMetric::Cost => 0,
            UsageMetric::Tokens => 1,
        },
        8.0,
        false,
        glass,
        |s: &mut PopoverState, idx| {
            s.dispatch(TrayCommand::SetMetric(if idx == 0 {
                UsageMetric::Cost
            } else {
                UsageMetric::Tokens
            }));
        },
    );

    let refresh_btn = row()
        .key("pop-refresh-btn")
        .role("button")
        .label("Refresh usage")
        .help("Refresh usage (⌘R)")
        .shortcut_hint("⌘R")
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .radius(6.0)
        .hover(glass.control_hover)
        .opacity(if data.is_scanning { 0.45 } else { 1.0 })
        .on_press(|s: &mut PopoverState| s.dispatch(TrayCommand::Refresh))
        .child(icon(&REFRESH_ICON, 14.0).color(glass.secondary_label));

    let mut menu_trigger = row()
        .key("pop-menu-trigger")
        .role("button")
        .label("More options")
        .help("More options")
        .expanded(state.menu_open)
        .focusable(true)
        .size(28.0, 28.0)
        .center()
        .radius(6.0)
        .hover(glass.control_hover)
        .on_press(|s: &mut PopoverState| {
            s.menu_open = !s.menu_open;
        })
        .child(icon(&MORE_HORIZONTAL_ICON, 14.0).color(glass.secondary_label));
    if state.menu_open {
        menu_trigger = menu_trigger
            .fill(glass.seg_active)
            .border(1.0, glass.seg_border);
    }

    let mut menu = Menu::new("pop-actions-menu")
        .trigger(menu_trigger)
        .min_width(184.0)
        .open(state.menu_open)
        .on_close(|s: &mut PopoverState| s.menu_open = false);

    if data.window_visible {
        menu = menu.item(
            MenuItem::new("Hide AI Usage")
                .on_select(|s: &mut PopoverState| s.dispatch(TrayCommand::HideWindow)),
        );
    }

    menu = menu
        .item(
            MenuItem::new("Settings…")
                .shortcut("⌘,")
                .on_select(|s: &mut PopoverState| s.dispatch(TrayCommand::OpenSettings)),
        )
        .separator()
        .item(
            MenuItem::new("Quit AI Usage")
                .shortcut("⌘Q")
                .on_select(|s: &mut PopoverState| s.dispatch(TrayCommand::Quit)),
        );

    let menu_el = menu.build(&theme.kit, layer);

    let right = row()
        .center_y()
        .gap(4.0)
        .child(metric_seg)
        .child(refresh_btn)
        .child(menu_el);

    row()
        .key("popover-header")
        .w_full()
        .px(16.0)
        .py(12.0)
        .justify_between()
        .center_y()
        .gap(8.0)
        .child(left)
        .child(right)
}

fn render_popover_hero(data: &PopoverSnapshot, glass: &GlassPalette) -> El {
    let metric = data.metric;
    let window_primary = match metric {
        UsageMetric::Cost => format_usd(data.merged.cost_usd),
        UsageMetric::Tokens => format_tokens(data.merged.total_tokens),
    };
    let window_secondary = match metric {
        UsageMetric::Cost => format!(
            "{} tokens · {}",
            format_tokens(data.merged.total_tokens),
            plural_sessions(data.merged.sessions),
        ),
        UsageMetric::Tokens => format!(
            "{} · {}",
            format_usd(data.merged.cost_usd),
            plural_sessions(data.merged.sessions),
        ),
    };

    let today_has_activity = data.today_tokens > 0 || data.today_cost_usd > 0.0;
    let today_primary = match metric {
        UsageMetric::Cost => format_usd(data.today_cost_usd),
        UsageMetric::Tokens => format_tokens(data.today_tokens),
    };
    let today_secondary = if today_has_activity {
        match metric {
            UsageMetric::Cost => format!(
                "{} tokens · {}",
                format_tokens(data.today_tokens),
                plural_sessions(data.today_sessions),
            ),
            UsageMetric::Tokens => format!(
                "{} · {}",
                format_usd(data.today_cost_usd),
                plural_sessions(data.today_sessions),
            ),
        }
    } else {
        "No usage yet".to_string()
    };

    let window_heading = if metric == UsageMetric::Cost {
        format!("{} · Estimated", active_window_heading(&data.window))
    } else {
        active_window_heading(&data.window)
    };

    let window_col = col()
        .key("pop-hero-window")
        .grow(1.1)
        .shrink()
        .min_w(0.0)
        .pr(12.0)
        .gap(4.0)
        .child(
            text(window_heading)
                .font(ui_font(12.0, 500.0, 16.0))
                .color(glass.secondary_label)
                .truncate(),
        )
        .child(
            text(window_primary)
                .font(num_font(26.0, 600.0, 30.0))
                .color(glass.label)
                .truncate(),
        )
        .child(
            text(window_secondary)
                .font(num_font(11.0, 400.0, 16.0))
                .color(glass.tertiary_label)
                .truncate(),
        );

    let today_col = col()
        .key("pop-hero-today")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .pl(12.0)
        .gap(4.0)
        .child(
            text("Today")
                .font(ui_font(12.0, 500.0, 16.0))
                .color(glass.secondary_label),
        )
        .child(
            text(today_primary)
                .font(num_font(20.0, 500.0, 30.0))
                .color(glass.label)
                .truncate(),
        )
        .child(
            text(today_secondary)
                .font(num_font(11.0, 400.0, 16.0))
                .color(glass.tertiary_label)
                .truncate(),
        );

    row()
        .key("popover-hero")
        .w_full()
        .px(16.0)
        .py(12.0)
        .items_start()
        .child(window_col)
        .child(el().w(1.0).h(54.0).mt(4.0).fill(glass.separator))
        .child(today_col)
}

fn render_popover_chart(
    state: &PopoverState,
    glass: &GlassPalette,
    theme: &UsageTheme,
    plot_w: f32,
) -> El {
    let data = &state.data;
    let range_labels: Vec<&str> = POPOVER_WINDOW_PRESETS
        .iter()
        .map(|p| p.short_label())
        .collect();
    let selected_range = POPOVER_WINDOW_PRESETS
        .iter()
        .position(|&p| p == data.window.preset);

    let range_seg = render_glass_segmented_opt(
        "pop-range",
        "Time range",
        &range_labels,
        selected_range,
        6.0,
        true,
        glass,
        |s: &mut PopoverState, idx| {
            if let Some(&preset) = POPOVER_WINDOW_PRESETS.get(idx) {
                s.dispatch(TrayCommand::SetWindow(preset));
            }
        },
    );

    let mode_first = data.window.resolution.adjective();
    let mode_seg = render_glass_segmented(
        "pop-chart-mode",
        "Chart mode",
        &[mode_first, "Cumulative"],
        match data.chart_mode {
            ChartMode::Periodic => 0,
            ChartMode::Cumulative => 1,
        },
        8.0,
        false,
        glass,
        |s: &mut PopoverState, idx| {
            s.dispatch(TrayCommand::SetChartMode(if idx == 0 {
                ChartMode::Periodic
            } else {
                ChartMode::Cumulative
            }));
        },
    );

    let controls_row = row()
        .w_full()
        .justify_between()
        .center_y()
        .gap(8.0)
        .child(range_seg)
        .child(mode_seg);

    let plot_area = if !data.has_data && data.is_scanning {
        row()
            .key("popover-chart-loading")
            .w_full()
            .h(116.0)
            .center()
            .child(
                text("Scanning local AI transcripts…")
                    .font(ui_font(12.0, 400.0, 16.0))
                    .color(glass.secondary_label),
            )
    } else if data.active_providers.is_empty() {
        row()
            .key("popover-chart-empty")
            .w_full()
            .h(116.0)
            .center()
            .child(
                text("No local AI usage in this window")
                    .font(ui_font(12.0, 400.0, 16.0))
                    .color(glass.secondary_label),
            )
    } else {
        let chart_periods = ChartPeriods::from_window(
            &data.window,
            &data.periods,
            &data.hours,
            &data.merged.daily,
            &data.merged.hourly,
        );

        render_provider_chart(
            ChartProps {
                key: "popover-chart",
                providers: &data.active_providers,
                periods: chart_periods,
                metric: data.metric,
                mode: data.chart_mode,
                style: data.chart_style,
                stacking: data.chart_stacking,
                plot_width_hint: plot_w,
                plot_height: 116.0,
                hover: state.hover,
                antigravity_img: state.antigravity_img.as_ref(),
                compact: true,
            },
            theme,
            |s: &mut PopoverState, idx, lx, ly, keyboard, tx| {
                if s.hover
                    .is_some_and(|h| h.index == idx && h.keyboard == keyboard)
                {
                    tx.live_only();
                    return;
                }
                tx.instant();
                s.hover = Some(ChartHover {
                    index: idx,
                    local_x: lx,
                    local_y: ly,
                    keyboard,
                });
            },
            |s: &mut PopoverState, tx| {
                if s.hover.is_none() {
                    tx.live_only();
                    return;
                }
                tx.instant();
                s.hover = None;
            },
        )
    };

    col()
        .key("popover-chart-section")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .child(controls_row)
        .child(plot_area)
}

fn render_popover_providers(state: &PopoverState, glass: &GlassPalette) -> Option<El> {
    let data = &state.data;
    if data.active_providers.is_empty() {
        return None;
    }

    let mut bar = row()
        .w_full()
        .h(6.0)
        .gap(1.5)
        .radius(3.0)
        .clip_rounded(3.0);
    for &provider in &data.active_providers {
        let Some(pt) = data.merged.provider_totals(provider) else {
            continue;
        };
        let share = match data.metric {
            UsageMetric::Cost => pt.cost_share,
            UsageMetric::Tokens => pt.token_share,
        };
        if share <= 0.0 {
            continue;
        }
        let weight = ((share as f32) * 1000.0).max(1.0);
        bar = bar.child(
            el().key(format!("pop-share-{}", provider.id()))
                .grow(weight)
                .shrink()
                .min_w(3.0)
                .h(6.0)
                .fill(glass.provider_color(provider)),
        );
    }

    let mut rows_col = col().w_full().gap(4.0);
    for &provider in data.active_providers.iter().take(4) {
        let Some(pt) = data.merged.provider_totals(provider) else {
            continue;
        };
        let p_color = glass.provider_color(provider);
        let value_str = match data.metric {
            UsageMetric::Cost => format_usd(pt.cost_usd),
            UsageMetric::Tokens => format_tokens(pt.total_tokens),
        };
        let share_str = match data.metric {
            UsageMetric::Cost => format_percent(pt.cost_share),
            UsageMetric::Tokens => format_percent(pt.token_share),
        };

        rows_col = rows_col.child(
            row()
                .key(format!("pop-prov-{}", provider.id()))
                .w_full()
                .h(24.0)
                .justify_between()
                .center_y()
                .gap(8.0)
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .shrink()
                        .min_w(0.0)
                        .child(
                            row()
                                .min_w(132.0)
                                .center_y()
                                .gap(6.0)
                                .child(render_series_swatch(provider, p_color, data.chart_style))
                                .child(provider_icon_el(
                                    provider,
                                    14.0,
                                    p_color,
                                    state.antigravity_img.as_ref(),
                                ))
                                .child(
                                    text(provider.label())
                                        .font(ui_font(13.0, 500.0, 18.0))
                                        .color(glass.label)
                                        .truncate(),
                                ),
                        )
                        .child(
                            text(plural_sessions(pt.sessions))
                                .font(num_font(11.0, 400.0, 16.0))
                                .color(glass.tertiary_label),
                        ),
                )
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            text(value_str)
                                .font(num_font(13.0, 500.0, 18.0))
                                .color(glass.label),
                        )
                        .child(
                            row().w(44.0).justify_end().child(
                                text(share_str)
                                    .font(num_font(12.0, 400.0, 16.0))
                                    .color(glass.secondary_label),
                            ),
                        ),
                ),
        );
    }

    if data.active_providers.len() > 4 {
        let mut other_cost = 0.0;
        let mut other_tokens = 0u64;
        let mut other_sessions = 0u64;
        let mut other_share = 0.0;
        for &provider in data.active_providers.iter().skip(4) {
            if let Some(pt) = data.merged.provider_totals(provider) {
                crate::usage::types::saturating_add_f64(&mut other_cost, pt.cost_usd);
                other_tokens = other_tokens.saturating_add(pt.total_tokens);
                other_sessions = other_sessions.saturating_add(pt.sessions);
                other_share += match data.metric {
                    UsageMetric::Cost => pt.cost_share,
                    UsageMetric::Tokens => pt.token_share,
                };
            }
        }
        let other_val = match data.metric {
            UsageMetric::Cost => format_usd(other_cost),
            UsageMetric::Tokens => format_tokens(other_tokens),
        };
        rows_col = rows_col.child(
            row()
                .key("pop-prov-other")
                .w_full()
                .h(24.0)
                .justify_between()
                .center_y()
                .gap(8.0)
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            row().min_w(132.0).center_y().child(
                                text("Other providers")
                                    .font(ui_font(12.0, 400.0, 16.0))
                                    .color(glass.secondary_label),
                            ),
                        )
                        .child(
                            text(plural_sessions(other_sessions))
                                .font(num_font(11.0, 400.0, 16.0))
                                .color(glass.tertiary_label),
                        ),
                )
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            text(other_val)
                                .font(num_font(12.0, 500.0, 16.0))
                                .color(glass.secondary_label),
                        )
                        .child(
                            row().w(44.0).justify_end().child(
                                text(format_percent(other_share))
                                    .font(num_font(12.0, 400.0, 16.0))
                                    .color(glass.tertiary_label),
                            ),
                        ),
                ),
        );
    }

    let mut section = col()
        .key("popover-providers")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .child(bar)
        .child(rows_col);

    let top_model = top_model_name(data);
    let cache_note: Option<(&'static str, String)> =
        if data.merged.cost_quality.cache_savings_usd >= 0.01 {
            Some((
                "Cache savings",
                format_usd(data.merged.cost_quality.cache_savings_usd),
            ))
        } else {
            let prompt = data.merged.totals.prompt_tokens();
            (prompt > 0 && data.merged.totals.cached_input_tokens > 0).then(|| {
                (
                    "Cache hit",
                    format_percent(data.merged.totals.cached_input_tokens as f64 / prompt as f64),
                )
            })
        };

    if top_model.is_some() || cache_note.is_some() {
        let mut meta = row()
            .w_full()
            .pt(8.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], glass.separator)
            .justify_between()
            .center_y()
            .gap(8.0);
        if let Some(model) = top_model {
            meta = meta.child(
                row()
                    .center_y()
                    .gap(6.0)
                    .shrink()
                    .min_w(0.0)
                    .child(
                        text("Top model")
                            .font(ui_font(11.0, 400.0, 16.0))
                            .color(glass.tertiary_label),
                    )
                    .child(
                        text(model)
                            .font(ui_font(11.0, 500.0, 16.0))
                            .color(glass.secondary_label)
                            .truncate(),
                    ),
            );
        }
        if let Some((label, value)) = cache_note {
            meta = meta.child(
                row()
                    .center_y()
                    .gap(6.0)
                    .child(
                        text(label)
                            .font(ui_font(11.0, 400.0, 16.0))
                            .color(glass.tertiary_label),
                    )
                    .child(
                        text(value)
                            .font(num_font(11.0, 500.0, 16.0))
                            .color(glass.secondary_label),
                    ),
            );
        }
        section = section.child(meta);
    }

    Some(section)
}

fn render_popover_footer(data: &PopoverSnapshot, glass: &GlassPalette, theme: &UsageTheme) -> El {
    let cta_label = if data.window_visible {
        "Show AI Usage"
    } else {
        "Open AI Usage"
    };
    let open_btn = row()
        .key("pop-show-full-app")
        .role("button")
        .label(cta_label)
        .shortcut_hint("⌘O")
        .focusable(true)
        .w_full()
        .h(32.0)
        .px(12.0)
        .radius(8.0)
        .fill(glass.button_fill)
        .border(1.0, glass.button_border)
        .hover(glass.button_hover)
        .justify_between()
        .center_y()
        .on_press(|s: &mut PopoverState| s.dispatch(TrayCommand::ShowWindow))
        .child(
            row()
                .center_y()
                .gap(8.0)
                .child(icon(&EXPAND_APP_ICON, 14.0).color(glass.secondary_label))
                .child(
                    text(cta_label)
                        .font(ui_font(13.0, 500.0, 18.0))
                        .color(glass.label),
                ),
        )
        .child(render_keycap("⌘O", theme));

    row()
        .key("popover-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .center_y()
        .child(open_btn)
}

#[allow(clippy::too_many_arguments)]
fn render_glass_segmented<S: 'static>(
    key: &str,
    aria_label: &str,
    labels: &[&str],
    selected: usize,
    pill_px: f32,
    numeric: bool,
    glass: &GlassPalette,
    on_pick: impl Fn(&mut S, usize) + Clone + 'static,
) -> El {
    render_glass_segmented_opt(
        key,
        aria_label,
        labels,
        Some(selected),
        pill_px,
        numeric,
        glass,
        on_pick,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_glass_segmented_opt<S: 'static>(
    key: &str,
    aria_label: &str,
    labels: &[&str],
    selected: Option<usize>,
    pill_px: f32,
    numeric: bool,
    glass: &GlassPalette,
    on_pick: impl Fn(&mut S, usize) + Clone + 'static,
) -> El {
    let n = labels.len().max(1);
    let mut group = row()
        .key(key)
        .role("radiogroup")
        .label(aria_label)
        .focus_group()
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(glass.seg_track)
        .border(1.0, glass.seg_track_border);

    for (i, &label) in labels.iter().enumerate() {
        let active = selected == Some(i);
        let pick = on_pick.clone();
        let font = if numeric {
            num_font(11.0, 500.0, 14.0)
        } else {
            ui_font(11.0, 500.0, 14.0)
        };
        let mut pill = row()
            .key(format!("{key}-opt-{i}"))
            .role("radio")
            .label(label)
            .checked(active)
            .focusable(true)
            .focus_selected(active)
            .position_in_set(i + 1, n)
            .h(22.0)
            .px(pill_px)
            .center()
            .radius(6.0)
            .on_press(move |s: &mut S| pick(s, i))
            .child(
                text(label).font(font).color(if active {
                    glass.label
                } else {
                    glass.secondary_label
                }),
            );
        if active {
            pill = pill.fill(glass.seg_active).border(1.0, glass.seg_border);
            if let Some(sh) = glass.seg_shadow {
                pill = pill.box_shadow(sh);
            }
        } else {
            pill = pill.hover(glass.control_hover);
        }
        group = group.child(pill);
    }
    group
}

fn top_model_name(data: &PopoverSnapshot) -> Option<String> {
    let best = match data.metric {
        UsageMetric::Cost => data.merged.models.iter().min_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| b.total_tokens.cmp(&a.total_tokens))
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.provider.cmp(&b.provider))
        }),
        UsageMetric::Tokens => data.merged.models.iter().min_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| b.cost_usd.total_cmp(&a.cost_usd))
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.provider.cmp(&b.provider))
        }),
    };
    best.map(|m| m.model.clone())
}

fn plural_sessions(count: u64) -> String {
    if count == 1 {
        "1 session".to_string()
    } else {
        format!("{} sessions", format_count(count))
    }
}

#[allow(clippy::type_complexity)]
pub fn popover_scenes() -> &'static [(&'static str, fn(&mut PopoverState))] {
    &[
        ("demo", |s| {
            s.load_demo(UsageMetric::Tokens, ThemePreset::Dark, WindowPreset::Days7);
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
        }),
        ("demo-cost", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
        }),
        ("demo-bar-stacked", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.data.chart_style = ChartStyle::Bar;
            s.data.chart_stacking = ChartStacking::Stacked;
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
        }),
        ("demo-bar-unstacked", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.data.chart_style = ChartStyle::Bar;
            s.data.chart_stacking = ChartStacking::Unstacked;
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
        }),
        ("demo-hover", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
            s.hover = Some(ChartHover {
                index: 5,
                local_x: 244.0,
                local_y: 44.0,
                keyboard: false,
            });
        }),
        ("demo-24h", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Past24h);
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
            let demo_now = s.now_ms;
            let current_hour = demo_now.div_euclid(HOUR_MS) * HOUR_MS;
            let mut records = Vec::new();
            for h in 0..24i64 {
                let ts = current_hour - (23 - h) * HOUR_MS + 60_000;
                let wave = ((h as f64 * 0.42).sin() + 1.15) * if h > 14 { 1.8 } else { 0.65 };
                records.push(crate::usage::types::UsageRecord {
                    provider: UsageProviderKind::Claude,
                    timestamp_ms: ts,
                    model: "claude-opus-5-5".into(),
                    rate_model: None,
                    session_id: format!("h-cl-{h}").into(),
                    project: Some("/Users/demo/dev/ai_usage".into()),
                    totals: crate::usage::types::UsageTokenTotals {
                        uncached_input_tokens: (900_000.0 * wave) as u64,
                        cached_input_tokens: (18_000_000.0 * wave) as u64,
                        cache_creation_tokens: (450_000.0 * wave) as u64,
                        output_tokens: (120_000.0 * wave) as u64,
                        reasoning_tokens: 0,
                    },
                    cache_creation_1h_tokens: 0,
                    reported_cost_usd: Some(2.4 * wave),
                    speed: crate::usage::types::UsageSpeed::Standard,
                    dedupe_key: None,
                });
                if h % 2 == 0 {
                    records.push(crate::usage::types::UsageRecord {
                        provider: UsageProviderKind::Antigravity,
                        timestamp_ms: ts + 120_000,
                        model: "gemini-4-neon".into(),
                        rate_model: None,
                        session_id: format!("h-ag-{h}").into(),
                        project: Some("/Users/demo/dev/ai_usage".into()),
                        totals: crate::usage::types::UsageTokenTotals {
                            uncached_input_tokens: (300_000.0 * wave) as u64,
                            cached_input_tokens: (4_200_000.0 * wave) as u64,
                            cache_creation_tokens: 0,
                            output_tokens: (60_000.0 * wave) as u64,
                            reasoning_tokens: 0,
                        },
                        cache_creation_1h_tokens: 0,
                        reported_cost_usd: Some(0.85 * wave),
                        speed: crate::usage::types::UsageSpeed::Standard,
                        dedupe_key: None,
                    });
                }
            }
            let rates = demo_rates();
            let mut resolver = ProjectRootResolver::pure();
            let aliases = resolve_model_aliases(&Default::default());
            let buckets = aggregate_records(
                &records,
                &s.data.window,
                &rates,
                None,
                &aliases,
                &mut resolver,
            );
            s.data.merged = merge_buckets(&buckets, &Default::default(), |_| true);
            s.data.active_providers =
                vec![UsageProviderKind::Claude, UsageProviderKind::Antigravity];
            s.data.today_cost_usd = s.data.merged.cost_usd * 0.72;
            s.data.today_tokens = (s.data.merged.total_tokens as f64 * 0.72) as u64;
            s.data.today_sessions = 18;
        }),
        ("demo-menu", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
            s.menu_open = true;
        }),
        ("demo-light", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Light, WindowPreset::Days7);
            s.appearance_override = Some(false);
            s.contrast_override = Some(false);
        }),
        ("demo-contrast", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.appearance_override = Some(true);
            s.contrast_override = Some(true);
        }),
        ("demo-light-contrast", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Light, WindowPreset::Days7);
            s.appearance_override = Some(false);
            s.contrast_override = Some(true);
        }),
        ("demo-empty", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Dark, WindowPreset::Days7);
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
            s.data.merged = MergedUsage::default();
            s.data.active_providers.clear();
            s.data.today_cost_usd = 0.0;
            s.data.today_tokens = 0;
            s.data.today_sessions = 0;
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_label_formats_scanning_recent_and_manual_states() {
        let now = 1_795_200_000_000i64;
        assert_eq!(
            format_freshness_label(Some(now), now, true, false),
            "Refreshing usage…"
        );
        assert_eq!(
            format_freshness_label(Some(now), now, false, true),
            "Updating…"
        );
        assert_eq!(
            format_freshness_label(Some(now - 10_000), now, false, false),
            "Updated just now"
        );
        assert_eq!(
            format_freshness_label(Some(now - 180_000), now, false, false),
            "Updated 3m ago"
        );
        assert_eq!(
            format_freshness_label(None, now, false, false),
            "Waiting for first scan"
        );
    }

    #[test]
    fn popover_shortcuts_dispatch_metric_window_and_lifecycle_commands() {
        use std::sync::Mutex;
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let mut st = PopoverState::with_callbacks(
            Some(Arc::new(move |cmd| {
                log.lock().unwrap().push(format!("{cmd:?}"));
            })),
            None,
        );
        let mut tx = Tx::default();
        assert!(PopoverState::on_key(
            &mut st,
            &KeyEvent {
                key: Key::Text("c".into()),
                mods: Default::default(),
            },
            &mut tx
        ));
        assert!(PopoverState::on_key(
            &mut st,
            &KeyEvent {
                key: Key::Text("1".into()),
                mods: Default::default(),
            },
            &mut tx
        ));
        assert!(PopoverState::on_key(
            &mut st,
            &KeyEvent {
                key: Key::Escape,
                mods: Default::default(),
            },
            &mut tx
        ));
        let recorded = seen.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                "SetMetric(Cost)".to_string(),
                "SetWindow(Past24h)".to_string(),
                "HidePopover".to_string(),
            ]
        );
    }

    #[test]
    fn top_model_name_breaks_cost_ties_by_tokens_and_name() {
        let mut snap = PopoverSnapshot {
            metric: UsageMetric::Cost,
            ..Default::default()
        };
        snap.merged.models = vec![
            crate::usage::types::ModelTotals {
                model: "alpha".into(),
                provider: UsageProviderKind::Claude,
                cost_usd: 0.0,
                total_tokens: 5_000,
                tokens: Default::default(),
                records: 1,
                unpriced_records: 1,
                unpriced_tokens: 5_000,
                cost_share: 0.0,
                token_share: 0.8,
            },
            crate::usage::types::ModelTotals {
                model: "zeta".into(),
                provider: UsageProviderKind::Codex,
                cost_usd: 0.0,
                total_tokens: 1_000,
                tokens: Default::default(),
                records: 1,
                unpriced_records: 1,
                unpriced_tokens: 1_000,
                cost_share: 0.0,
                token_share: 0.2,
            },
        ];
        assert_eq!(top_model_name(&snap).as_deref(), Some("alpha"));
    }
}
