use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDate, TimeZone, Utc};
use rune::{
    Color, Cx, El, Image, ImageCache, Key, KeyEvent, SystemMaterial, Tx, Waker, col, el, icon, row,
    text,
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
use crate::usage::scanner::{hours_for_window, periods_for_window};
use crate::usage::settings::{AutoRefreshInterval, ThemePreset, TrayDisplayMode};
use crate::usage::types::{
    ChartMode, ChartResolution, MergedUsage, UsageMetric, UsageProviderKind, UsageWindow,
    WindowPreset,
};

use super::chart::{ChartHover, ChartPeriods, ChartProps, render_provider_chart};
use super::glass::GlassPalette;
use super::icons::{
    ANTIGRAVITY_PNG_BYTES, EXPAND_APP_ICON, MORE_HORIZONTAL_ICON, REFRESH_ICON, provider_icon_el,
};
use super::theme::{UsageTheme, tnum};

pub const POPOVER_WIDTH: f32 = 396.0;
pub const POPOVER_INITIAL_HEIGHT: f32 = 530.0;

const POPOVER_WINDOW_PRESETS: [WindowPreset; 5] = [
    WindowPreset::Past24h,
    WindowPreset::Days7,
    WindowPreset::Days30,
    WindowPreset::Days90,
    WindowPreset::AllTime,
];

#[derive(Clone)]
pub struct PopoverSnapshot {
    pub metric: UsageMetric,
    pub chart_mode: ChartMode,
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
            metric: UsageMetric::Tokens,
            chart_mode: ChartMode::Periodic,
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
            state.dispatch(TrayCommand::HidePopover);
            return true;
        }
        if ev.is_command('q') {
            state.dispatch(TrayCommand::Quit);
            return true;
        }
        if ev.is_command('o') || ev.key == Key::Enter {
            state.dispatch(TrayCommand::ShowWindow);
            return true;
        }
        if ev.is_command('r') {
            state.dispatch(TrayCommand::Refresh);
            return true;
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
            TrayCommand::ShowWindow | TrayCommand::HidePopover | TrayCommand::Quit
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
        let periods = periods_for_window(&window);
        let hours = hours_for_window(&window);
        let mut resolver = ProjectRootResolver::pure();
        let aliases = resolve_model_aliases(&Default::default());
        let buckets = aggregate_records(&records, &window, &rates, None, &aliases, &mut resolver);
        let merged = merge_buckets(&buckets, &Default::default(), |_| true);

        let mut active_providers: Vec<UsageProviderKind> = merged
            .providers
            .iter()
            .filter(|p| p.total_tokens > 0 || p.cost_usd > 0.0)
            .map(|p| p.provider)
            .collect();
        active_providers.sort_by(|a, b| {
            let pa = merged.provider_totals(*a);
            let pb = merged.provider_totals(*b);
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

        let today_window = UsageWindow {
            preset: WindowPreset::Custom,
            resolution: ChartResolution::Day,
            since_day: "2026-11-20".to_string(),
            until_day: "2026-11-20".to_string(),
            since_time_ms: None,
            until_time_ms: None,
        };
        let today_buckets = aggregate_records(
            &records,
            &today_window,
            &rates,
            None,
            &aliases,
            &mut resolver,
        );
        let today_merged = merge_buckets(&today_buckets, &Default::default(), |_| true);

        self.now_ms = demo_now;
        self.is_open = true;
        self.appearance_override = Some(theme != ThemePreset::Light);
        self.contrast_override = Some(false);
        self.data = PopoverSnapshot {
            metric,
            chart_mode: ChartMode::Periodic,
            window,
            periods,
            hours,
            merged,
            active_providers,
            today_cost_usd: today_merged.cost_usd,
            today_tokens: today_merged.total_tokens,
            today_sessions: today_merged.sessions,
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
    auto_refresh: AutoRefreshInterval,
) -> String {
    if is_scanning {
        return "Refreshing usage…".to_string();
    }
    let ago = match last_refreshed_at_ms {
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
    };
    match auto_refresh {
        AutoRefreshInterval::Off => format!("{ago} · Manual"),
        interval => format!("{ago} · Auto {}", interval.short_label()),
    }
}

fn active_window_heading(window: &UsageWindow) -> String {
    match window.preset {
        WindowPreset::Past24h => "PAST 24 HOURS".to_string(),
        WindowPreset::Days7 => "LAST 7 DAYS".to_string(),
        WindowPreset::Days30 => "LAST 30 DAYS".to_string(),
        WindowPreset::Days90 => "LAST 90 DAYS".to_string(),
        WindowPreset::Months6 => "LAST 6 MONTHS".to_string(),
        WindowPreset::Year1 => "LAST YEAR".to_string(),
        WindowPreset::AllTime => "ALL TIME".to_string(),
        WindowPreset::Custom => window_range_label(window).to_ascii_uppercase(),
    }
}

fn glass_platter_col(key: &str, glass: &GlassPalette) -> El {
    let border_w = if glass.increased_contrast { 1.25 } else { 1.0 };
    col()
        .key(key)
        .w_full()
        .radius(12.0)
        .continuous_corners()
        .fill(glass.platter_fill)
        .gradient(glass.platter_sheen, Color::TRANSPARENT)
        .border_gradient(border_w, glass.platter_rim_top, glass.platter_rim_bottom)
}

pub fn popover_view(state: &PopoverState, cx: &mut Cx<PopoverState>) -> El {
    let data = &state.data;
    let dark = state
        .appearance_override
        .unwrap_or_else(|| cx.system_dark());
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
        .unwrap_or(314.0);

    let mut layer: Vec<El> = Vec::new();

    let header = render_popover_header(state, &glass, &theme, &mut layer);
    let hero = render_popover_hero(data, &glass);
    let chart_card = render_popover_chart_card(state, &glass, &theme, plot_w);
    let providers_section = render_popover_providers(state, &glass);
    let footer = render_popover_footer(data, &glass);

    let mut body = col()
        .w_full()
        .px(14.0)
        .pb(10.0)
        .gap(9.0)
        .opacity(if data.is_computing { 0.72 } else { 1.0 })
        .child(hero)
        .child(chart_card);

    if let Some(providers_el) = providers_section {
        body = body.child(providers_el);
    }

    let card_border_w = if glass.increased_contrast { 1.25 } else { 1.0 };
    let mut card = col()
        .key("popover-card")
        .w_full()
        .radius(16.0)
        .continuous_corners()
        .clip_rounded(16.0)
        .fill(glass.frost_veil)
        .gradient(glass.top_sheen, Color::TRANSPARENT)
        .border_gradient(card_border_w, glass.rim_top, glass.rim_bottom)
        .child(header)
        .child(body)
        .child(footer);

    if state.menu_open {
        card = card.min_h(530.0);
    }

    el().key("popover-root")
        .w(POPOVER_WIDTH)
        .radius(16.0)
        .continuous_corners()
        .system_material(SystemMaterial::Glass)
        .fill(glass.headless_backdrop)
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
    let status_dot_color: Color = if data.is_scanning {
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
        data.auto_refresh,
    );

    let mut title_row = row().center_y().gap(6.0).child(
        text("AI Usage")
            .font(tnum(14.0, 620.0, 17.5))
            .color(glass.label),
    );

    if let Some(ref filter) = data.filter_label
        && !filter.trim().is_empty()
    {
        title_row = title_row.child(
            row()
                .h(18.0)
                .px(6.5)
                .max_w(134.0)
                .center_y()
                .radius(5.5)
                .continuous_corners()
                .fill(glass.seg_track)
                .border(1.0, glass.seg_track_border)
                .child(
                    text(filter.clone())
                        .font(tnum(10.0, 500.0, 12.0))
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
                .center_y()
                .gap(5.0)
                .child(el().size(6.0, 6.0).radius(3.0).fill(status_dot_color))
                .child(
                    text(freshness)
                        .font(tnum(10.5, 450.0, 13.0))
                        .color(glass.tertiary_label)
                        .truncate(),
                ),
        );

    let metric_seg = render_glass_segmented(
        "pop-metric",
        &["Cost", "Tokens"],
        match data.metric {
            UsageMetric::Cost => 0,
            UsageMetric::Tokens => 1,
        },
        8.0,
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
        .size(26.0, 26.0)
        .center()
        .radius(7.0)
        .continuous_corners()
        .hover(glass.control_hover)
        .opacity(if data.is_scanning { 0.48 } else { 1.0 })
        .on_press(|s: &mut PopoverState| s.dispatch(TrayCommand::Refresh))
        .child(icon(&REFRESH_ICON, 13.0).color(glass.secondary_label));

    let mut menu_trigger = row()
        .key("pop-menu-trigger")
        .role("button")
        .label("More options")
        .size(26.0, 26.0)
        .center()
        .radius(7.0)
        .continuous_corners()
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
        .min_width(220.0)
        .open(state.menu_open)
        .on_close(|s: &mut PopoverState| s.menu_open = false)
        .item(
            MenuItem::new("Show Full App")
                .icon(&EXPAND_APP_ICON)
                .badge("⌘O")
                .on_select(|s: &mut PopoverState| s.dispatch(TrayCommand::ShowWindow)),
        );

    if data.window_visible {
        menu = menu.item(
            MenuItem::new("Hide Full App")
                .on_select(|s: &mut PopoverState| s.dispatch(TrayCommand::HideWindow)),
        );
    }

    menu = menu.separator().group_label("Auto-Refresh");
    for &interval in AutoRefreshInterval::ALL {
        menu = menu.item(
            MenuItem::new(interval.label())
                .checked(data.auto_refresh == interval)
                .on_select(move |s: &mut PopoverState| {
                    s.menu_open = false;
                    s.dispatch(TrayCommand::SetAutoRefresh(interval));
                }),
        );
    }

    menu = menu.separator().group_label("Menu Bar Display");
    for &mode in TrayDisplayMode::ALL {
        menu = menu.item(
            MenuItem::new(mode.label())
                .checked(data.tray_display == mode)
                .on_select(move |s: &mut PopoverState| {
                    s.menu_open = false;
                    s.dispatch(TrayCommand::SetTrayDisplay(mode));
                }),
        );
    }

    menu = menu
        .separator()
        .item(
            MenuItem::new("Menu Bar Only (Hide Dock)")
                .checked(data.menu_bar_only)
                .on_select(|s: &mut PopoverState| {
                    let next = !s.data.menu_bar_only;
                    s.menu_open = false;
                    s.dispatch(TrayCommand::SetMenuBarOnly(next));
                }),
        )
        .item(
            MenuItem::new("Quit AI Usage")
                .badge("⌘Q")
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
        .px(14.0)
        .pt(12.0)
        .pb(9.0)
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
                "{} · {}",
                format_tokens(data.today_tokens),
                short_sessions(data.today_sessions),
            ),
            UsageMetric::Tokens => format!(
                "{} · {}",
                format_usd(data.today_cost_usd),
                short_sessions(data.today_sessions),
            ),
        }
    } else {
        "No usage yet".to_string()
    };

    let window_col = col()
        .key("pop-hero-window")
        .grow(1.3)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(
            text(active_window_heading(&data.window))
                .font(tnum(10.0, 620.0, 13.0).tracking(0.5))
                .color(glass.tertiary_label)
                .truncate(),
        )
        .child(
            text(window_primary)
                .font(tnum(25.0, 650.0, 29.0).tracking(-0.55))
                .color(glass.label)
                .truncate(),
        )
        .child(
            text(window_secondary)
                .font(tnum(11.0, 450.0, 14.5))
                .color(glass.secondary_label)
                .truncate(),
        );

    let mut today_label_row = row().center_y().gap(5.0);
    if today_has_activity {
        today_label_row = today_label_row.child(el().size(5.5, 5.5).radius(3.0).fill(glass.accent));
    }
    today_label_row = today_label_row.child(
        text("TODAY")
            .font(tnum(10.0, 620.0, 13.0).tracking(0.5))
            .color(glass.tertiary_label),
    );

    let today_col = col()
        .key("pop-hero-today")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .pl(12.0)
        .gap(2.0)
        .child(today_label_row)
        .child(
            text(today_primary)
                .font(tnum(19.5, 620.0, 24.5).tracking(-0.35))
                .color(glass.label)
                .truncate(),
        )
        .child(
            text(today_secondary)
                .font(tnum(11.0, 450.0, 14.5))
                .color(glass.secondary_label)
                .truncate(),
        );

    row()
        .key("popover-hero")
        .w_full()
        .px(13.0)
        .py(10.0)
        .radius(12.0)
        .continuous_corners()
        .fill(glass.platter_fill)
        .gradient(glass.platter_sheen, Color::TRANSPARENT)
        .border_gradient(
            if glass.increased_contrast { 1.25 } else { 1.0 },
            glass.platter_rim_top,
            glass.platter_rim_bottom,
        )
        .items_center()
        .child(window_col)
        .child(el().w(1.0).h(42.0).fill(glass.separator))
        .child(today_col)
}

fn render_popover_chart_card(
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
        &range_labels,
        selected_range,
        6.5,
        glass,
        |s: &mut PopoverState, idx| {
            if let Some(&preset) = POPOVER_WINDOW_PRESETS.get(idx) {
                s.dispatch(TrayCommand::SetWindow(preset));
            }
        },
    );

    let mut left_controls = row().center_y().gap(5.0).child(range_seg);
    if selected_range.is_none() {
        let mut custom_badge = row()
            .h(22.0)
            .px(7.0)
            .center()
            .radius(6.5)
            .continuous_corners()
            .fill(glass.seg_active)
            .border(1.0, glass.seg_border)
            .child(
                text(data.window.preset.short_label())
                    .font(tnum(10.5, 550.0, 13.0))
                    .color(glass.label),
            );
        if let Some(sh) = glass.seg_shadow {
            custom_badge = custom_badge.box_shadow(sh);
        }
        left_controls = left_controls.child(custom_badge);
    }

    let mode_first = match data.window.resolution {
        ChartResolution::Hour => "Hr",
        ChartResolution::Day => "Day",
        ChartResolution::Week => "Wk",
        ChartResolution::Month => "Mo",
    };
    let mode_seg = render_glass_segmented(
        "pop-chart-mode",
        &[mode_first, "Cumul."],
        match data.chart_mode {
            ChartMode::Periodic => 0,
            ChartMode::Cumulative => 1,
        },
        6.5,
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
        .gap(6.0)
        .child(left_controls)
        .child(mode_seg);

    let plot_area = if !data.has_data && data.is_scanning {
        row()
            .key("popover-chart-loading")
            .w_full()
            .h(128.0)
            .center()
            .child(
                text("Scanning local AI transcripts…")
                    .font(tnum(12.0, 450.0, 16.0))
                    .color(glass.secondary_label),
            )
    } else if data.active_providers.is_empty() {
        row()
            .key("popover-chart-empty")
            .w_full()
            .h(128.0)
            .center()
            .child(
                text("No local AI usage in this window")
                    .font(tnum(12.0, 450.0, 16.0))
                    .color(glass.secondary_label),
            )
    } else {
        let include_year = data.window.since_day.get(..4) != data.window.until_day.get(..4);
        let chart_periods = match data.window.resolution {
            ChartResolution::Hour => ChartPeriods::Hours {
                hours: &data.hours,
                hourly: &data.merged.hourly,
            },
            ChartResolution::Day => ChartPeriods::Days {
                days: &data.periods,
                daily: &data.merged.daily,
                include_year,
            },
            ChartResolution::Week => ChartPeriods::Weeks {
                weeks: &data.periods,
                weekly: &data.merged.daily,
                include_year,
            },
            ChartResolution::Month => ChartPeriods::Months {
                months: &data.periods,
                monthly: &data.merged.daily,
            },
        };

        render_provider_chart(
            ChartProps {
                key: "popover-chart",
                providers: &data.active_providers,
                periods: chart_periods,
                metric: data.metric,
                mode: data.chart_mode,
                plot_width_hint: plot_w,
                plot_height: 112.0,
                hover: state.hover,
                antigravity_img: state.antigravity_img.as_ref(),
                compact: true,
            },
            theme,
            |s: &mut PopoverState, idx, lx, ly, tx| {
                tx.instant();
                s.hover = Some(ChartHover {
                    index: idx,
                    local_x: lx,
                    local_y: ly,
                });
            },
            |s: &mut PopoverState, tx| {
                tx.instant();
                s.hover = None;
            },
        )
    };

    glass_platter_col("popover-chart-card", glass)
        .px(12.0)
        .py(10.0)
        .gap(8.0)
        .child(controls_row)
        .child(plot_area)
}

fn render_popover_providers(state: &PopoverState, glass: &GlassPalette) -> Option<El> {
    let data = &state.data;
    if data.active_providers.is_empty() {
        return None;
    }

    let mut bar = row().w_full().h(6.0).gap(2.0).clip_rounded(3.0);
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
                .min_w(4.0)
                .h(6.0)
                .radius(2.0)
                .fill(glass.provider_color(provider)),
        );
    }

    let mut rows_col = col().w_full().gap(4.5);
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
                .h(22.0)
                .justify_between()
                .center_y()
                .gap(8.0)
                .child(
                    row()
                        .center_y()
                        .gap(6.0)
                        .shrink()
                        .min_w(0.0)
                        .child(el().size(6.5, 6.5).radius(3.25).fill(p_color))
                        .child(provider_icon_el(
                            provider,
                            13.5,
                            glass.label,
                            state.antigravity_img.as_ref(),
                        ))
                        .child(
                            text(provider.label())
                                .font(tnum(12.0, 520.0, 15.0))
                                .color(glass.label)
                                .truncate(),
                        )
                        .child(
                            text(short_sessions(pt.sessions))
                                .font(tnum(10.5, 450.0, 13.0))
                                .color(glass.tertiary_label),
                        ),
                )
                .child(
                    row()
                        .center_y()
                        .gap(8.0)
                        .child(
                            text(value_str)
                                .font(tnum(12.0, 560.0, 15.0))
                                .color(glass.label),
                        )
                        .child(
                            row().w(40.0).justify_end().child(
                                text(share_str)
                                    .font(tnum(11.0, 450.0, 14.0))
                                    .color(glass.secondary_label),
                            ),
                        ),
                ),
        );
    }

    let mut card = glass_platter_col("popover-providers", glass)
        .px(12.0)
        .py(10.0)
        .gap(7.5)
        .child(bar)
        .child(rows_col);

    let top_model = top_model_name(data);
    let cache_note = if data.merged.cost_quality.cache_savings_usd >= 0.01 {
        Some(format!(
            "Cache saved {}",
            format_usd(data.merged.cost_quality.cache_savings_usd)
        ))
    } else {
        let prompt = data.merged.totals.prompt_tokens();
        (prompt > 0 && data.merged.totals.cached_input_tokens > 0).then(|| {
            format!(
                "Cache hit {}",
                format_percent(data.merged.totals.cached_input_tokens as f64 / prompt as f64)
            )
        })
    };

    if top_model.is_some() || cache_note.is_some() {
        let mut meta = row()
            .w_full()
            .pt(7.0)
            .border_sides([1.0, 0.0, 0.0, 0.0], glass.separator)
            .justify_between()
            .center_y()
            .gap(8.0);
        if let Some(model) = top_model {
            meta = meta.child(
                row()
                    .center_y()
                    .gap(4.5)
                    .shrink()
                    .min_w(0.0)
                    .child(
                        text("Top")
                            .font(tnum(10.5, 450.0, 13.0))
                            .color(glass.tertiary_label),
                    )
                    .child(
                        text(model)
                            .font(tnum(10.5, 550.0, 13.0))
                            .color(glass.secondary_label)
                            .truncate(),
                    ),
            );
        }
        if let Some(note) = cache_note {
            meta = meta.child(
                text(note)
                    .font(tnum(10.5, 500.0, 13.0))
                    .color(glass.tertiary_label),
            );
        }
        card = card.child(meta);
    }

    Some(card)
}

fn render_popover_footer(data: &PopoverSnapshot, glass: &GlassPalette) -> El {
    let show_app_btn = row()
        .key("pop-show-full-app")
        .role("button")
        .label("Show Full App")
        .grow(1.0)
        .h(32.0)
        .px(12.0)
        .radius(9.0)
        .continuous_corners()
        .fill(glass.accent_tint)
        .border(1.0, glass.accent_border)
        .hover(glass.accent_hover)
        .justify_between()
        .center_y()
        .on_press(|s: &mut PopoverState| s.dispatch(TrayCommand::ShowWindow))
        .child(
            row()
                .center_y()
                .gap(7.0)
                .child(icon(&EXPAND_APP_ICON, 13.5).color(glass.accent_text))
                .child(
                    text("Show Full App")
                        .font(tnum(12.0, 560.0, 15.0))
                        .color(glass.label),
                ),
        )
        .child(
            text("⌘O")
                .font(tnum(10.5, 550.0, 13.0))
                .color(glass.tertiary_label),
        );

    let auto_lbl = match data.auto_refresh {
        AutoRefreshInterval::Off => "Auto: Off".to_string(),
        iv => format!("Auto: {}", iv.short_label()),
    };
    let auto_btn = row()
        .key("pop-auto-refresh-cycle")
        .role("button")
        .label("Cycle auto-refresh interval")
        .h(32.0)
        .px(11.0)
        .radius(9.0)
        .continuous_corners()
        .fill(glass.button_fill)
        .border(1.0, glass.button_border)
        .hover(glass.button_hover)
        .center()
        .on_press(|s: &mut PopoverState| {
            let next = s.data.auto_refresh.next();
            s.dispatch(TrayCommand::SetAutoRefresh(next));
        })
        .child(
            text(auto_lbl)
                .font(tnum(11.0, 520.0, 14.0))
                .color(glass.secondary_label),
        );

    row()
        .key("popover-footer")
        .w_full()
        .px(14.0)
        .py(9.5)
        .gap(8.0)
        .border_sides([1.0, 0.0, 0.0, 0.0], glass.separator)
        .center_y()
        .child(show_app_btn)
        .child(auto_btn)
}

fn render_glass_segmented<S: 'static>(
    key: &str,
    labels: &[&str],
    selected: usize,
    pill_px: f32,
    glass: &GlassPalette,
    on_pick: impl Fn(&mut S, usize) + Clone + 'static,
) -> El {
    render_glass_segmented_opt(key, labels, Some(selected), pill_px, glass, on_pick)
}

fn render_glass_segmented_opt<S: 'static>(
    key: &str,
    labels: &[&str],
    selected: Option<usize>,
    pill_px: f32,
    glass: &GlassPalette,
    on_pick: impl Fn(&mut S, usize) + Clone + 'static,
) -> El {
    let mut group = row()
        .key(key)
        .padding(2.0)
        .gap(1.5)
        .radius(8.0)
        .continuous_corners()
        .fill(glass.seg_track)
        .border(1.0, glass.seg_track_border);

    for (i, &label) in labels.iter().enumerate() {
        let active = selected == Some(i);
        let pick = on_pick.clone();
        let mut pill = row()
            .key(format!("{key}-opt-{i}"))
            .role("button")
            .label(label)
            .h(20.0)
            .px(pill_px)
            .center()
            .radius(6.0)
            .continuous_corners()
            .on_press(move |s: &mut S| pick(s, i))
            .child(
                text(label)
                    .font(tnum(10.5, if active { 580.0 } else { 460.0 }, 13.0))
                    .color(if active {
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
        UsageMetric::Cost => data
            .merged
            .models
            .iter()
            .max_by(|a, b| a.cost_usd.total_cmp(&b.cost_usd)),
        UsageMetric::Tokens => data.merged.models.iter().max_by_key(|m| m.total_tokens),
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

fn short_sessions(count: u64) -> String {
    format!("{} sess.", format_count(count))
}

#[allow(clippy::type_complexity)]
pub fn popover_scenes() -> &'static [(&'static str, fn(&mut PopoverState))] {
    &[
        ("demo", |s| {
            s.load_demo(
                UsageMetric::Tokens,
                ThemePreset::IrisDark,
                WindowPreset::Days7,
            );
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
        }),
        ("demo-cost", |s| {
            s.load_demo(
                UsageMetric::Cost,
                ThemePreset::IrisDark,
                WindowPreset::Days7,
            );
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
        }),
        ("demo-hover", |s| {
            s.load_demo(
                UsageMetric::Cost,
                ThemePreset::IrisDark,
                WindowPreset::Days7,
            );
            s.appearance_override = Some(true);
            s.contrast_override = Some(false);
            s.hover = Some(ChartHover {
                index: 5,
                local_x: 248.0,
                local_y: 44.0,
            });
        }),
        ("demo-24h", |s| {
            s.load_demo(
                UsageMetric::Cost,
                ThemePreset::IrisDark,
                WindowPreset::Past24h,
            );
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
                    session_id: format!("h-cl-{h}"),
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
                        session_id: format!("h-ag-{h}"),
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
            s.load_demo(
                UsageMetric::Cost,
                ThemePreset::IrisDark,
                WindowPreset::Days7,
            );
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
            s.load_demo(
                UsageMetric::Cost,
                ThemePreset::IrisDark,
                WindowPreset::Days7,
            );
            s.appearance_override = Some(true);
            s.contrast_override = Some(true);
        }),
        ("demo-light-contrast", |s| {
            s.load_demo(UsageMetric::Cost, ThemePreset::Light, WindowPreset::Days7);
            s.appearance_override = Some(false);
            s.contrast_override = Some(true);
        }),
        ("demo-empty", |s| {
            s.load_demo(
                UsageMetric::Cost,
                ThemePreset::IrisDark,
                WindowPreset::Days7,
            );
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
            format_freshness_label(Some(now), now, true, AutoRefreshInterval::Seconds30),
            "Refreshing usage…"
        );
        assert_eq!(
            format_freshness_label(
                Some(now - 10_000),
                now,
                false,
                AutoRefreshInterval::Seconds30
            ),
            "Updated just now · Auto 30s"
        );
        assert_eq!(
            format_freshness_label(Some(now - 180_000), now, false, AutoRefreshInterval::Off),
            "Updated 3m ago · Manual"
        );
        assert_eq!(
            format_freshness_label(None, now, false, AutoRefreshInterval::Minute1),
            "Waiting for first scan · Auto 1m"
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
}
