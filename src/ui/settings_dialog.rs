use std::sync::Arc;

use rune::{Color, Cx, El, Key, KeyEvent, ScrollSpec, Shadow, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize};

use crate::platform::TrayCommand;
use crate::usage::settings::{AutoRefreshInterval, ThemePreset, TrayDisplayMode};
use crate::usage::types::{ChartStacking, ChartStyle};

use super::theme::{UsageTheme, num_font, ui_font};

pub const SETTINGS_WIDTH: f32 = 560.0;
pub const SETTINGS_HEIGHT: f32 = 752.0;

const SCALE_OPTIONS: [(&str, f32); 4] = [
    ("90%", 0.90),
    ("100%", 1.00),
    ("115%", 1.15),
    ("125%", 1.25),
];

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsSnapshot {
    pub theme: ThemePreset,
    pub ui_scale: f32,
    pub chart_style: ChartStyle,
    pub chart_stacking: ChartStacking,
    pub auto_refresh: AutoRefreshInterval,
    pub tray_display: TrayDisplayMode,
    pub menu_bar_only: bool,
    pub custom_rate_count: usize,
    pub custom_alias_count: usize,
    pub save_error: Option<String>,
}

impl Default for SettingsSnapshot {
    fn default() -> Self {
        Self {
            theme: ThemePreset::System,
            ui_scale: 1.0,
            chart_style: ChartStyle::default(),
            chart_stacking: ChartStacking::default(),
            auto_refresh: AutoRefreshInterval::default(),
            tray_display: TrayDisplayMode::default(),
            menu_bar_only: false,
            custom_rate_count: 0,
            custom_alias_count: 0,
            save_error: None,
        }
    }
}

pub struct SettingsWindowState {
    pub data: SettingsSnapshot,
    pub appearance_override: Option<bool>,
    pub on_command: Option<Arc<dyn Fn(TrayCommand) + Send + Sync>>,
}

impl Default for SettingsWindowState {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsWindowState {
    pub fn new() -> Self {
        Self {
            data: SettingsSnapshot::default(),
            appearance_override: None,
            on_command: None,
        }
    }

    pub fn with_callback(on_command: Option<Arc<dyn Fn(TrayCommand) + Send + Sync>>) -> Self {
        Self {
            data: SettingsSnapshot::default(),
            appearance_override: None,
            on_command,
        }
    }

    pub fn apply_snapshot(&mut self, snap: SettingsSnapshot) {
        self.data = snap;
    }

    pub fn notify_closed(&mut self) {
        if let Some(ref cb) = self.on_command {
            cb(TrayCommand::HideSettings);
        }
    }

    fn dispatch(&mut self, cmd: TrayCommand) {
        if let Some(ref cb) = self.on_command {
            cb(cmd);
        } else {
            match cmd {
                TrayCommand::SetTheme(preset) => self.data.theme = preset,
                TrayCommand::SetScalePercent(pct) => {
                    self.data.ui_scale = (f32::from(pct) / 100.0).clamp(0.85, 1.60);
                }
                TrayCommand::SetChartStyle(style) => self.data.chart_style = style,
                TrayCommand::SetChartStacking(stacking) => self.data.chart_stacking = stacking,
                TrayCommand::SetAutoRefresh(iv) => self.data.auto_refresh = iv,
                TrayCommand::SetTrayDisplay(mode) => self.data.tray_display = mode,
                TrayCommand::SetMenuBarOnly(on) => self.data.menu_bar_only = on,
                _ => {}
            }
        }
    }

    pub fn on_key(state: &mut Self, ev: &KeyEvent, _tx: &mut Tx) -> bool {
        if ev.key == Key::Escape || ev.is_command('w') {
            state.dispatch(TrayCommand::HideSettings);
            return true;
        }
        if ev.is_command('q') {
            state.dispatch(TrayCommand::Quit);
            return true;
        }
        let cmd_or_ctrl = ev.mods.cmd || ev.mods.ctrl;
        if ev.is_command('=')
            || ev.is_command('+')
            || (cmd_or_ctrl && matches!(&ev.key, Key::Text(s) if s == "=" || s == "+"))
        {
            let next = ((state.data.ui_scale + 0.10).clamp(0.85, 1.60) * 100.0).round() as u16;
            state.dispatch(TrayCommand::SetScalePercent(next));
            return true;
        }
        if ev.is_command('-')
            || ev.is_command('_')
            || (cmd_or_ctrl && matches!(&ev.key, Key::Text(s) if s == "-" || s == "_"))
        {
            let next = ((state.data.ui_scale - 0.10).clamp(0.85, 1.60) * 100.0).round() as u16;
            state.dispatch(TrayCommand::SetScalePercent(next));
            return true;
        }
        if ev.is_command('0') || (cmd_or_ctrl && matches!(&ev.key, Key::Text(s) if s == "0")) {
            state.dispatch(TrayCommand::SetScalePercent(100));
            return true;
        }
        false
    }
}

fn setting_row(label: &str, subtitle: Option<&str>, control: El, theme: &UsageTheme) -> El {
    let mut left = col().grow(1.0).shrink().min_w(0.0).gap(2.0).child(
        text(label)
            .font(ui_font(13.0, 500.0, 18.0))
            .color(theme.text),
    );
    if let Some(sub) = subtitle {
        left = left.child(
            text(sub)
                .font(ui_font(12.0, 400.0, 16.0))
                .color(theme.text_muted),
        );
    }
    row()
        .w_full()
        .px(16.0)
        .py(12.0)
        .justify_between()
        .center_y()
        .gap(16.0)
        .child(left)
        .child(control)
}

fn settings_segmented<S: 'static>(
    key: &str,
    aria_label: &str,
    labels: &[&str],
    selected: Option<usize>,
    numeric: bool,
    theme: &UsageTheme,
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
        .fill(theme.seg_track)
        .border(1.0, theme.border_subtle);

    for (i, &label) in labels.iter().enumerate() {
        let active = selected == Some(i);
        let pick = on_pick.clone();
        let font = if numeric {
            num_font(12.0, 500.0, 16.0)
        } else {
            ui_font(12.0, 500.0, 16.0)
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
            .px(10.0)
            .center()
            .radius(6.0)
            .on_press(move |s: &mut S| pick(s, i))
            .child(
                text(label)
                    .font(font)
                    .color(if active { theme.text } else { theme.text_muted }),
            );
        if active {
            pill = pill.fill(theme.seg_active).border(1.0, theme.seg_border);
            if let Some(sh) = theme.seg_shadow {
                pill = pill.box_shadow(sh);
            }
        } else {
            pill = pill.hover(theme.row_hover);
        }
        group = group.child(pill);
    }
    group
}

fn grouped_section(title: &str, rows: Vec<El>, theme: &UsageTheme) -> El {
    let mut card = col()
        .w_full()
        .radius(10.0)
        .continuous_corners()
        .fill(theme.surface)
        .border(1.0, theme.border);
    let total = rows.len();
    for (idx, r) in rows.into_iter().enumerate() {
        card = card.child(r);
        if idx + 1 < total {
            card = card.child(
                el().w_full()
                    .px(16.0)
                    .child(el().w_full().h(1.0).fill(theme.border_subtle)),
            );
        }
    }

    col()
        .w_full()
        .gap(8.0)
        .child(
            text(title)
                .pl(4.0)
                .font(ui_font(12.0, 500.0, 16.0))
                .color(theme.text_muted),
        )
        .child(card)
}

pub fn settings_view(state: &SettingsWindowState, cx: &mut Cx<SettingsWindowState>) -> El {
    let system_dark = state
        .appearance_override
        .unwrap_or_else(|| cx.system_dark());
    let theme = UsageTheme::resolve_with_system(
        state.data.theme,
        system_dark,
        cx.system_increased_contrast(),
        Some(cx.accent()),
    );
    cx.foreground(theme.text);
    cx.focus_ring(2.0, 2.0, theme.focus_ring);

    let titlebar = row()
        .key("settings-titlebar")
        .w_full()
        .h(44.0)
        .px(16.0)
        .center()
        .fill(theme.header_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
        .window_drag()
        .child(
            text("Settings")
                .role("heading")
                .level(1)
                .font(ui_font(13.0, 600.0, 18.0))
                .color(theme.text),
        );

    let appearance_idx = match state.data.theme {
        ThemePreset::System => 0,
        ThemePreset::Light => 2,
        ThemePreset::Dark | ThemePreset::IrisDark | ThemePreset::T3ChatDark => 1,
    };
    let appearance_seg = settings_segmented(
        "settings-appearance",
        "Appearance",
        &["System", "Dark", "Light"],
        Some(appearance_idx),
        false,
        &theme,
        |s: &mut SettingsWindowState, idx| {
            let preset = match idx {
                0 => ThemePreset::System,
                2 => ThemePreset::Light,
                _ => ThemePreset::Dark,
            };
            s.dispatch(TrayCommand::SetTheme(preset));
        },
    );
    let theme_subtitle = match state.data.theme {
        ThemePreset::System => Some("Follows macOS appearance"),
        ThemePreset::Light => Some("Always use light appearance"),
        ThemePreset::Dark | ThemePreset::IrisDark | ThemePreset::T3ChatDark => {
            Some("Always use dark graphite")
        }
    };

    let exact_scale_idx = SCALE_OPTIONS
        .iter()
        .position(|(_, sc)| (*sc - state.data.ui_scale).abs() < 0.005);
    let scale_labels: Vec<&str> = SCALE_OPTIONS.iter().map(|(l, _)| *l).collect();
    let scale_seg = settings_segmented(
        "settings-scale",
        "Window scale",
        &scale_labels,
        exact_scale_idx,
        true,
        &theme,
        |s: &mut SettingsWindowState, idx| {
            if let Some(&(_, sc)) = SCALE_OPTIONS.get(idx) {
                s.dispatch(TrayCommand::SetScalePercent((sc * 100.0).round() as u16));
            }
        },
    );

    let current_pct = (state.data.ui_scale * 100.0).round() as u16;
    let scale_control = if exact_scale_idx.is_none() {
        row()
            .center_y()
            .gap(10.0)
            .child(
                text(format!("{current_pct}%"))
                    .font(num_font(12.0, 500.0, 16.0))
                    .color(theme.text_muted),
            )
            .child(scale_seg)
    } else {
        scale_seg
    };
    let scale_sub = "Scales the main window · ⌘+ / ⌘− / ⌘0";

    let refresh_labels: Vec<&str> = AutoRefreshInterval::ALL
        .iter()
        .map(|iv| iv.short_label())
        .collect();
    let refresh_idx = AutoRefreshInterval::ALL
        .iter()
        .position(|&iv| iv == state.data.auto_refresh)
        .unwrap_or(2);
    let refresh_seg = settings_segmented(
        "settings-refresh",
        "Auto-refresh interval",
        &refresh_labels,
        Some(refresh_idx),
        true,
        &theme,
        |s: &mut SettingsWindowState, idx| {
            if let Some(&iv) = AutoRefreshInterval::ALL.get(idx) {
                s.dispatch(TrayCommand::SetAutoRefresh(iv));
            }
        },
    );

    let tray_labels = ["Match filters", "Today's cost", "Today's tokens", "Icon only"];
    let tray_idx = TrayDisplayMode::ALL
        .iter()
        .position(|&m| m == state.data.tray_display)
        .unwrap_or(0);
    let tray_seg = settings_segmented(
        "settings-tray-display",
        "Menu bar readout",
        &tray_labels,
        Some(tray_idx),
        false,
        &theme,
        |s: &mut SettingsWindowState, idx| {
            if let Some(&mode) = TrayDisplayMode::ALL.get(idx) {
                s.dispatch(TrayCommand::SetTrayDisplay(mode));
            }
        },
    );

    let dock_on = state.data.menu_bar_only;
    let switch_track = if dock_on {
        theme.accent
    } else if theme.is_dark {
        theme.text.alpha(0.24)
    } else {
        theme.text.alpha(0.22)
    };
    let switch_border = if dock_on && !theme.increased_contrast {
        theme.accent
    } else {
        theme.control_border
    };
    let thumb = el()
        .w(16.0)
        .h(16.0)
        .radius(8.0)
        .fill(Color::WHITE)
        .box_shadow(Shadow {
            y: 1.0,
            blur: 2.0,
            color: Color::BLACK.alpha(0.22),
            ..Shadow::default()
        });
    let mut dock_switch = row()
        .key("settings-menu-bar-only")
        .role("switch")
        .label("Hide Dock icon")
        .checked(dock_on)
        .focusable(true)
        .w(38.0)
        .h(22.0)
        .px(2.0)
        .center_y()
        .radius(11.0)
        .fill(switch_track)
        .border(1.0, switch_border)
        .on_press(|s: &mut SettingsWindowState| {
            let next = !s.data.menu_bar_only;
            s.dispatch(TrayCommand::SetMenuBarOnly(next));
        });
    dock_switch = if dock_on {
        dock_switch.justify_end().child(thumb)
    } else {
        dock_switch.justify_start().child(thumb)
    };

    let pricing_sub = match (state.data.custom_rate_count, state.data.custom_alias_count) {
        (0, 0) => "Using LiteLLM and built-in fallback rates".to_string(),
        (1, 0) => "1 custom rate saved".to_string(),
        (r, 0) => format!("{r} custom rates saved"),
        (0, 1) => "1 custom alias saved".to_string(),
        (0, a) => format!("{a} custom aliases saved"),
        (r, a) => {
            let r_lbl = if r == 1 { "rate" } else { "rates" };
            let a_lbl = if a == 1 { "alias" } else { "aliases" };
            format!("{r} custom {r_lbl} and {a} {a_lbl} saved")
        }
    };

    let manage_prices_btn = Button::new("Manage prices…")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|s: &mut SettingsWindowState| {
            s.dispatch(TrayCommand::OpenPrices);
        })
        .build(&theme.kit)
        .key("settings-open-prices");

    let tray_row = col()
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .child(
            col()
                .w_full()
                .gap(2.0)
                .child(
                    text("Menu bar readout")
                        .font(ui_font(13.0, 500.0, 18.0))
                        .color(theme.text),
                )
                .child(
                    text("Value shown beside the menu bar icon")
                        .font(ui_font(12.0, 400.0, 16.0))
                        .color(theme.text_muted),
                ),
        )
        .child(row().w_full().child(tray_seg));

    let chart_style_seg = settings_segmented(
        "settings-chart-style",
        "Chart style",
        &["Line", "Bar"],
        Some(match state.data.chart_style {
            ChartStyle::Line => 0,
            ChartStyle::Bar => 1,
        }),
        false,
        &theme,
        |s: &mut SettingsWindowState, idx| {
            s.dispatch(TrayCommand::SetChartStyle(if idx == 0 {
                ChartStyle::Line
            } else {
                ChartStyle::Bar
            }));
        },
    );

    let chart_stacking_seg = settings_segmented(
        "settings-chart-stacking",
        "Series layout",
        &["Unstacked", "Stacked"],
        Some(match state.data.chart_stacking {
            ChartStacking::Unstacked => 0,
            ChartStacking::Stacked => 1,
        }),
        false,
        &theme,
        |s: &mut SettingsWindowState, idx| {
            s.dispatch(TrayCommand::SetChartStacking(if idx == 0 {
                ChartStacking::Unstacked
            } else {
                ChartStacking::Stacked
            }));
        },
    );

    let appearance_group = grouped_section(
        "Appearance",
        vec![
            setting_row("Theme", theme_subtitle, appearance_seg, &theme),
            setting_row("Window scale", Some(scale_sub), scale_control, &theme),
        ],
        &theme,
    );

    let charts_group = grouped_section(
        "Charts",
        vec![
            setting_row(
                "Chart style",
                Some("Plot usage trends as smooth lines or bars"),
                chart_style_seg,
                &theme,
            ),
            setting_row(
                "Series layout",
                Some("Compare providers separately or stack totals"),
                chart_stacking_seg,
                &theme,
            ),
        ],
        &theme,
    );

    let menubar_group = grouped_section(
        "Menu bar",
        vec![
            setting_row(
                "Auto-refresh",
                Some("Background log scan interval"),
                refresh_seg,
                &theme,
            ),
            tray_row,
            setting_row(
                "Hide Dock icon",
                Some("Run quietly in the macOS menu bar"),
                dock_switch,
                &theme,
            ),
        ],
        &theme,
    );

    let pricing_group = grouped_section(
        "Pricing",
        vec![setting_row(
            "Custom model prices",
            Some(&pricing_sub),
            manage_prices_btn,
            &theme,
        )],
        &theme,
    );

    let mut scroll_body = col()
        .key("settings-scroll")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .px(20.0)
        .py(16.0)
        .gap(16.0);

    if let Some(ref err_msg) = state.data.save_error {
        scroll_body = scroll_body.child(
            row()
                .key("settings-window-save-error")
                .role("alert")
                .w_full()
                .px(12.0)
                .py(8.0)
                .radius(8.0)
                .fill(theme.kit.c.danger.bg)
                .border(1.0, theme.kit.c.danger.fg.alpha(0.35))
                .child(
                    text(err_msg.clone())
                        .font(ui_font(12.0, 500.0, 16.0))
                        .color(theme.kit.c.danger.fg),
                ),
        );
    }

    scroll_body = scroll_body
        .child(appearance_group)
        .child(charts_group)
        .child(menubar_group)
        .child(pricing_group);

    let scroll_area = theme
        .kit
        .scroll_bar(scroll_body)
        .grow(1.0)
        .min_h(0.0)
        .w_full();

    col()
        .key("settings-shell")
        .w_full()
        .h_full()
        .fill(theme.canvas)
        .child(titlebar)
        .child(scroll_area)
}

pub type SettingsSceneEntry = (&'static str, fn(&mut SettingsWindowState));

pub fn settings_scenes() -> &'static [SettingsSceneEntry] {
    &[
        ("demo-settings", |s| {
            s.appearance_override = Some(true);
            s.data = SettingsSnapshot {
                theme: ThemePreset::System,
                ui_scale: 1.0,
                chart_style: ChartStyle::Line,
                chart_stacking: ChartStacking::Unstacked,
                auto_refresh: AutoRefreshInterval::Seconds30,
                tray_display: TrayDisplayMode::ActiveWindow,
                menu_bar_only: false,
                custom_rate_count: 0,
                custom_alias_count: 0,
                save_error: None,
            };
        }),
        ("demo-light", |s| {
            s.appearance_override = Some(false);
            s.data = SettingsSnapshot {
                theme: ThemePreset::Light,
                ui_scale: 1.0,
                chart_style: ChartStyle::Bar,
                chart_stacking: ChartStacking::Stacked,
                auto_refresh: AutoRefreshInterval::Seconds30,
                tray_display: TrayDisplayMode::ActiveWindow,
                menu_bar_only: false,
                custom_rate_count: 2,
                custom_alias_count: 0,
                save_error: None,
            };
        }),
        ("demo-custom-scale", |s| {
            s.appearance_override = Some(true);
            s.data = SettingsSnapshot {
                theme: ThemePreset::Dark,
                ui_scale: 1.10,
                chart_style: ChartStyle::Bar,
                chart_stacking: ChartStacking::Unstacked,
                auto_refresh: AutoRefreshInterval::Minute1,
                tray_display: TrayDisplayMode::TodayCost,
                menu_bar_only: true,
                custom_rate_count: 1,
                custom_alias_count: 1,
                save_error: None,
            };
        }),
    ]
}
