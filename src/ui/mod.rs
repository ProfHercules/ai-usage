pub mod chart;
pub mod custom_range_dialog;
pub mod glass;
pub mod icons;
pub mod model_dialog;
pub mod popover;
pub mod price_dialog;
pub mod project_picker;
pub mod share_bar;
pub mod theme;

use std::collections::{BTreeMap, BTreeSet};

type QueryInputsKey = (
    WindowPreset,
    Option<String>,
    Option<String>,
    BTreeSet<UsageProviderKind>,
    BTreeSet<String>,
    BTreeMap<String, crate::usage::settings::ModelPriceOverride>,
    BTreeMap<String, String>,
);
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{NaiveDate, TimeZone, Utc};
use rune::{
    AppHandle, Cx, El, Image, ImageCache, Key, KeyEvent, ScrollSpec, Tx, Waker, WindowHandle, col,
    el, icon, row, text,
};
use rune_kit::{Menu, MenuItem, root as kit_root};

use crate::platform::{MacTrayController, TrayCommand, TraySnapshot};
use crate::usage::aggregate::merge_buckets;
use crate::usage::demo::{demo_6m_records, demo_6m_window, demo_rates, demo_statuses, demo_window};
use crate::usage::format::{
    format_count, format_day_short_with_year, format_hour_short, format_month_short,
    format_percent, format_tokens, format_tokens_f64, format_usd, format_week_short, local_today,
    make_window, window_range_label,
};
use crate::usage::pricing::RateTable;
use crate::usage::project::ProjectRootResolver;
use crate::usage::scanner::{
    BackgroundScannerHandle, UiMailbox, UsageWorkerHandle, ViewQuery, compute_view_data,
    hours_for_window, periods_for_window, spawn_background_scanner, spawn_compute_worker,
};
use crate::usage::settings::{
    AppSettings, AutoRefreshInterval, SavedWindowPlacement, ThemePreset, TrayDisplayMode,
};
use crate::usage::types::{
    BreakdownMode, ChartMode, ChartResolution, MergedUsage, ProviderSourceState,
    ProviderSourceStatus, UNASSIGNED_PROJECT_KEY, UsageMetric, UsageProviderKind, UsageRecord,
    ViewData, WindowPreset,
};

use self::chart::{ChartHover, ChartPeriods, ChartProps, render_provider_chart};
use self::custom_range_dialog::{CustomRangeForm, build_custom_range_dialog};
use self::icons::{
    ANTIGRAVITY_PNG_BYTES, CHEVRON_DOWN_ICON, CLOSE_ICON, FOLDER_ICON, PALETTE_ICON, REFRESH_ICON,
    SLIDERS_ICON, provider_icon_el,
};
use self::model_dialog::{build_model_dialog, render_speed_premium};
use self::popover::{POPOVER_WIDTH, PopoverSnapshot, PopoverState};
use self::price_dialog::{PriceDialogForm, build_price_dialog};
use self::project_picker::{ProjectPickerState, build_project_picker, project_breadcrumb_label};
use self::share_bar::{ShareSegment, render_share_bar};
use self::theme::{UsageTheme, tnum};

pub struct UsageApp {
    pub settings: AppSettings,
    pub view: ViewData,
    pub is_scanning: bool,
    pub has_scanned_once: bool,
    pub has_hydrated_data: bool,
    pub scan_scanned_files: usize,
    pub scan_total_files: usize,
    pub scan_active_provider: Option<UsageProviderKind>,
    pub active_scan_id: u64,
    pub demo_mode: bool,
    pub demo_records: Vec<UsageRecord>,
    pub statuses: Vec<ProviderSourceStatus>,
    pub rates: Arc<RateTable>,
    pub earliest_record_ms: Option<i64>,
    pub providers_with_data: BTreeSet<UsageProviderKind>,

    // Rebuilding / shimmer state
    pub pending_query_gen: u64,
    pub applied_query_gen: u64,
    pub anim_phase: f32,

    // UI transient state
    pub env_menu_open: bool,
    pub project_picker: ProjectPickerState,
    pub provider_menu_open: bool,
    pub theme_menu_open: bool,
    pub selected_model: Option<(UsageProviderKind, String)>,
    pub price_form: PriceDialogForm,
    pub custom_range_form: CustomRangeForm,
    pub main_chart_hover: Option<ChartHover>,
    pub modal_chart_hover: Option<ChartHover>,
    pub settings_save_error: Option<String>,

    // Runtime & native tray handles
    pub window_visible: bool,
    pub popover_visible: bool,
    pub last_refreshed_at_ms: Option<i64>,
    pub suppress_popover_toggle_until: Option<Instant>,
    pub app_handle: Option<AppHandle<UsageApp>>,
    pub window_handle: Arc<Mutex<Option<WindowHandle>>>,
    pub popover_app_handle: Option<AppHandle<PopoverState>>,
    pub popover_window_handle: Option<WindowHandle>,
    pub tray: Option<MacTrayController>,
    pub waker: Option<Waker>,
    pub mailbox: Arc<Mutex<UiMailbox>>,
    pub worker: Option<UsageWorkerHandle>,
    pub scanner: Option<BackgroundScannerHandle>,
    pub images: Option<ImageCache>,
    pub antigravity_img: Option<Image>,
}

impl Default for UsageApp {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageApp {
    pub fn new() -> Self {
        let settings = if rune::tooling::is_headless() {
            AppSettings::default()
        } else {
            AppSettings::load()
        };
        Self::with_runtime(settings, None, Arc::new(Mutex::new(None)), None, true)
    }

    pub fn with_runtime(
        settings: AppSettings,
        app_handle: Option<AppHandle<UsageApp>>,
        window_handle: Arc<Mutex<Option<WindowHandle>>>,
        popover_handles: Option<(AppHandle<PopoverState>, WindowHandle)>,
        window_visible: bool,
    ) -> Self {
        let now_ms = Utc::now().timestamp_millis();
        let window = make_window(
            settings.window,
            now_ms,
            None,
            settings.custom_since_day.as_deref(),
            settings.custom_until_day.as_deref(),
        );
        let periods = periods_for_window(&window);
        let hours = hours_for_window(&window);
        let (popover_app_handle, popover_window_handle) = match popover_handles {
            Some((ah, wh)) => (Some(ah), Some(wh)),
            None => (None, None),
        };
        Self {
            settings,
            view: ViewData {
                window,
                periods,
                hours,
                buckets: Vec::new(),
                today_buckets: Vec::new(),
                merged: MergedUsage::default(),
                all_projects: Vec::new(),
                today_cost_usd: 0.0,
                today_tokens: 0,
                today_sessions: 0,
            },
            is_scanning: false,
            has_scanned_once: false,
            has_hydrated_data: false,
            scan_scanned_files: 0,
            scan_total_files: 0,
            scan_active_provider: None,
            active_scan_id: 0,
            demo_mode: false,
            demo_records: Vec::new(),
            statuses: Vec::new(),
            rates: Arc::new(RateTable::built_in_fallback()),
            earliest_record_ms: None,
            providers_with_data: BTreeSet::new(),
            pending_query_gen: 0,
            applied_query_gen: 0,
            anim_phase: 0.0,
            env_menu_open: false,
            project_picker: ProjectPickerState::default(),
            provider_menu_open: false,
            theme_menu_open: false,
            selected_model: None,
            price_form: PriceDialogForm::default(),
            custom_range_form: CustomRangeForm::default(),
            main_chart_hover: None,
            modal_chart_hover: None,
            settings_save_error: None,
            window_visible,
            popover_visible: false,
            last_refreshed_at_ms: None,
            suppress_popover_toggle_until: None,
            app_handle,
            window_handle,
            popover_app_handle,
            popover_window_handle,
            tray: None,
            waker: None,
            mailbox: Arc::new(Mutex::new(UiMailbox::default())),
            worker: None,
            scanner: None,
            images: None,
            antigravity_img: None,
        }
    }

    pub fn is_computing(&self) -> bool {
        self.pending_query_gen > self.applied_query_gen
    }

    fn query_inputs_key(s: &AppSettings) -> QueryInputsKey {
        (
            s.window,
            s.custom_since_day.clone(),
            s.custom_until_day.clone(),
            s.hidden_providers.clone(),
            s.selected_projects.clone(),
            s.price_overrides.clone(),
            s.model_aliases.clone(),
        )
    }

    pub(super) fn try_update_settings_if_live<E>(
        &mut self,
        apply: impl FnOnce(&mut AppSettings) -> Result<(), E>,
    ) -> Result<bool, E> {
        self.try_update_settings_inner(true, apply)
    }

    pub(super) fn update_settings_if_live(&mut self, apply: impl FnOnce(&mut AppSettings)) -> bool {
        self.try_update_settings_inner(true, |s| {
            apply(s);
            Ok::<(), ()>(())
        })
        .unwrap_or(false)
    }

    fn try_update_settings_inner<E>(
        &mut self,
        caller_recomputes: bool,
        apply: impl FnOnce(&mut AppSettings) -> Result<(), E>,
    ) -> Result<bool, E> {
        if !self.demo_mode && !rune::tooling::is_headless() {
            let prev_auto_refresh = self.settings.auto_refresh;
            let prev_retention = self.settings.retention_days;
            let prev_menu_bar_only = self.settings.menu_bar_only;
            let prev_query = Self::query_inputs_key(&self.settings);
            let prev_display = (
                self.settings.metric,
                self.settings.chart_mode,
                self.settings.tray_display,
                self.settings.theme,
            );
            let status = self.settings.try_update_and_save_status(apply)?;
            let saved = status.persisted();
            if saved {
                self.settings_save_error = match status {
                    crate::usage::settings::SettingsSaveStatus::Saved => None,
                    crate::usage::settings::SettingsSaveStatus::SavedWithoutDirSync => Some(
                        "Saved settings.json, but directory sync failed — durability not guaranteed."
                            .to_string(),
                    ),
                    crate::usage::settings::SettingsSaveStatus::Failed => unreachable!(),
                };
                if (self.settings.auto_refresh != prev_auto_refresh
                    || self.settings.retention_days != prev_retention)
                    && let Some(ref scanner) = self.scanner
                {
                    scanner.configure(self.settings.auto_refresh, self.settings.retention_days);
                    if self.settings.retention_days != prev_retention {
                        scanner.scan_now(0, false, true);
                    }
                }
                if self.settings.menu_bar_only != prev_menu_bar_only {
                    if let Some(ref handle) = self.app_handle {
                        handle.set_dock_icon(!self.settings.menu_bar_only);
                    }
                    MacTrayController::apply_activation_policy(
                        self.settings.menu_bar_only,
                        crate::APP_ICON_PNG,
                    );
                }
                let query_changed = Self::query_inputs_key(&self.settings) != prev_query;
                let display_changed = (
                    self.settings.metric,
                    self.settings.chart_mode,
                    self.settings.tray_display,
                    self.settings.theme,
                ) != prev_display;
                if query_changed && !caller_recomputes {
                    self.main_chart_hover = None;
                    self.recompute();
                    self.reconcile_selected_model();
                }
                if (query_changed || display_changed) && !caller_recomputes {
                    self.sync_tray();
                }
            }
            Ok(saved)
        } else {
            apply(&mut self.settings)?;
            Ok(true)
        }
    }

    fn mutate_view_setting(
        &mut self,
        caller_recomputes: bool,
        apply: impl FnOnce(&mut AppSettings),
    ) -> bool {
        let saved = self
            .try_update_settings_inner(caller_recomputes, |s| {
                apply(s);
                Ok::<(), ()>(())
            })
            .unwrap_or(false);
        if !saved {
            self.settings_save_error =
                Some("Could not save settings.json — check permissions or retry.".to_string());
        }
        saved
    }

    pub fn persist_window_placement(&mut self) {
        if self.demo_mode || rune::tooling::is_headless() {
            return;
        }
        let placement = self
            .window_handle
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|wh| wh.placement()));
        let Some(p) = placement else {
            return;
        };
        if p.minimized || p.full_screen || p.content_size.0 == 0 || p.content_size.1 == 0 {
            return;
        }
        let saved = SavedWindowPlacement {
            x: p.position.0,
            y: p.position.1,
            width: p.content_size.0,
            height: p.content_size.1,
            scale: p.scale,
            maximized: p.maximized,
        };
        if self.settings.window_placement != Some(saved) {
            let _ = self.try_update_settings_inner(false, |settings| {
                settings.window_placement = Some(saved);
                Ok::<(), ()>(())
            });
        }
    }

    pub fn set_window_visible(&mut self, visible: bool) {
        if self.window_visible != visible {
            self.window_visible = visible;
            self.sync_tray();
        }
    }

    fn tray_filter_label(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if !self.settings.selected_projects.is_empty() {
            parts.push(project_breadcrumb_label(
                &self.settings.selected_projects,
                &self.view.all_projects,
            ));
        }
        if !self.settings.hidden_providers.is_empty() {
            let known = self.known_providers();
            let visible = known
                .iter()
                .filter(|p| !self.settings.hidden_providers.contains(p))
                .count();
            if visible < known.len() {
                parts.push(if visible == 1 {
                    "1 provider".to_string()
                } else {
                    format!("{visible} providers")
                });
            }
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn build_tray_snapshot(&self) -> TraySnapshot {
        let top_providers = self
            .active_providers_ranked()
            .into_iter()
            .take(3)
            .filter_map(|p| {
                let pt = self.view.merged.provider_totals(p)?;
                let value = match self.settings.metric {
                    UsageMetric::Cost => format_usd(pt.cost_usd),
                    UsageMetric::Tokens => format_tokens(pt.total_tokens),
                };
                Some((p.label().to_string(), value))
            })
            .collect();

        let window_label = if self.view.window.preset == WindowPreset::Custom {
            window_range_label(&self.view.window)
        } else {
            self.view.window.preset.short_label().to_string()
        };

        TraySnapshot {
            today_cost_usd: self.view.today_cost_usd,
            today_tokens: self.view.today_tokens,
            today_sessions: self.view.today_sessions,
            window_label,
            window_cost_usd: self.view.merged.cost_usd,
            window_tokens: self.view.merged.total_tokens,
            window_sessions: self.view.merged.sessions,
            filter_label: self.tray_filter_label(),
            top_providers,
            is_scanning: self.is_scanning,
            has_data: self.has_hydrated_data || self.has_scanned_once,
            window_visible: self.window_visible,
            metric: self.settings.metric,
            window_preset: self.settings.window,
            tray_display: self.settings.tray_display,
            auto_refresh: self.settings.auto_refresh,
            menu_bar_only: self.settings.menu_bar_only,
        }
    }

    fn effective_last_refreshed_at_ms(&self) -> Option<i64> {
        let from_scanner = self.scanner.as_ref().and_then(|s| s.last_refreshed_at_ms());
        match (self.last_refreshed_at_ms, from_scanner) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    fn build_popover_snapshot(&self) -> PopoverSnapshot {
        PopoverSnapshot {
            metric: self.settings.metric,
            chart_mode: self.settings.chart_mode,
            window: self.view.window.clone(),
            periods: self.view.periods.clone(),
            hours: self.view.hours.clone(),
            merged: self.view.merged.clone(),
            active_providers: self.active_providers_ranked(),
            today_cost_usd: self.view.today_cost_usd,
            today_tokens: self.view.today_tokens,
            today_sessions: self.view.today_sessions,
            filter_label: self.tray_filter_label(),
            tray_display: self.settings.tray_display,
            auto_refresh: self.settings.auto_refresh,
            menu_bar_only: self.settings.menu_bar_only,
            is_scanning: self.is_scanning,
            is_computing: self.is_computing(),
            has_data: self.has_hydrated_data || self.has_scanned_once,
            last_refreshed_at_ms: self.effective_last_refreshed_at_ms(),
            window_visible: self.window_visible,
            demo_now_ms: None,
        }
    }

    pub fn sync_popover(&self, force: bool) {
        if !force && !self.popover_visible {
            return;
        }
        let Some(ref handle) = self.popover_app_handle else {
            return;
        };
        let snap = self.build_popover_snapshot();
        handle.update(move |p: &mut PopoverState, _tx| {
            p.apply_snapshot(snap);
        });
    }

    pub fn open_popover(&mut self) {
        let Some(ref pop_handle) = self.popover_app_handle else {
            return;
        };
        let snap = self.build_popover_snapshot();
        pop_handle.update(move |p: &mut PopoverState, _tx| {
            p.apply_snapshot(snap);
            p.is_open = true;
            p.menu_open = false;
        });
        if let (Some(tray), Some(pop_wh)) =
            (self.tray.as_ref(), self.popover_window_handle.as_ref())
        {
            tray.position_popover(pop_wh, f64::from(POPOVER_WIDTH));
        }
        pop_handle.open();
        self.popover_visible = true;

        // Kick a fast silent incremental refresh if it's been >5s since the last check so
        // clicking the top bar always reflects the very latest local AI activity.
        let now_ms = Utc::now().timestamp_millis();
        let stale = self
            .effective_last_refreshed_at_ms()
            .is_none_or(|ts| now_ms - ts >= 5_000);
        if stale {
            self.trigger_background_refresh();
        }
    }

    pub fn hide_popover(&mut self) {
        if !self.popover_visible {
            return;
        }
        self.popover_visible = false;
        if let Some(ref pop_handle) = self.popover_app_handle {
            pop_handle.update(|p: &mut PopoverState, _tx| {
                p.is_open = false;
                p.menu_open = false;
                p.hover = None;
            });
            pop_handle.hide();
        }
    }

    pub fn toggle_popover(&mut self) {
        if self
            .suppress_popover_toggle_until
            .take()
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        if self.popover_visible {
            self.hide_popover();
        } else {
            self.open_popover();
        }
    }

    pub fn on_popover_blurred(&mut self) {
        let clicked_status_item = self
            .tray
            .as_ref()
            .is_some_and(|t| t.is_mouse_in_status_item());
        if clicked_status_item {
            self.suppress_popover_toggle_until = Some(Instant::now() + Duration::from_millis(650));
        }
        self.hide_popover();
    }

    pub fn sync_tray(&mut self) {
        if self.tray.is_some() {
            let snap = self.build_tray_snapshot();
            if let Some(ref mut tray) = self.tray {
                tray.update(&snap);
            }
        }
        self.sync_popover(false);
    }

    pub fn handle_tray_command(&mut self, cmd: TrayCommand, tx: &mut Tx) {
        match cmd {
            TrayCommand::TogglePopover => {
                self.toggle_popover();
            }
            TrayCommand::HidePopover => {
                self.hide_popover();
            }
            TrayCommand::ShowWindow => {
                self.hide_popover();
                if let Some(ref handle) = self.app_handle {
                    handle.open();
                    handle.focus();
                }
                self.set_window_visible(true);
            }
            TrayCommand::HideWindow => {
                self.persist_window_placement();
                if let Some(ref handle) = self.app_handle {
                    handle.hide();
                }
                self.set_window_visible(false);
            }
            TrayCommand::Refresh => {
                self.trigger_scan(true);
            }
            TrayCommand::SetMetric(metric) => {
                self.select_metric(metric);
            }
            TrayCommand::SetWindow(preset) => {
                self.select_window(preset);
            }
            TrayCommand::SetChartMode(mode) => {
                self.select_chart_mode(mode);
            }
            TrayCommand::SetTrayDisplay(mode) => {
                self.select_tray_display(mode);
            }
            TrayCommand::SetAutoRefresh(interval) => {
                self.select_auto_refresh(interval);
            }
            TrayCommand::SetMenuBarOnly(menu_bar_only) => {
                self.set_menu_bar_only(menu_bar_only);
            }
            TrayCommand::Quit => {
                self.hide_popover();
                self.persist_window_placement();
                tx.quit();
            }
        }
    }

    pub fn setup(state: &mut Self, waker: Waker) {
        let cache = ImageCache::new(waker.clone());
        let img = cache.load(ANTIGRAVITY_PNG_BYTES);
        if rune::tooling::is_headless() {
            let _ = img.wait();
        }
        state.images = Some(cache);
        state.antigravity_img = Some(img);
        state.waker = Some(waker.clone());

        if !state.demo_mode && !rune::tooling::is_headless() {
            if let Some(handle) = state.app_handle.clone()
                && let Some(mut tray) = MacTrayController::install(move |cmd| {
                    handle.update(move |app: &mut UsageApp, tx: &mut Tx| {
                        app.handle_tray_command(cmd, tx);
                    });
                })
            {
                tray.update(&state.build_tray_snapshot());
                state.tray = Some(tray);
            }

            let worker =
                spawn_compute_worker(state.current_query(), state.mailbox.clone(), waker.clone());
            let scanner = spawn_background_scanner(
                state.settings.auto_refresh,
                state.settings.retention_days,
                worker.sender(),
                state.mailbox.clone(),
                waker,
            );
            state.worker = Some(worker);
            state.scanner = Some(scanner);
            state.trigger_scan(false);
            state.sync_tray();
        }
    }

    pub fn load_demo(&mut self) {
        self.demo_mode = true;
        self.is_scanning = false;
        self.has_scanned_once = true;
        self.has_hydrated_data = true;
        self.scan_scanned_files = 0;
        self.scan_total_files = 0;
        self.scan_active_provider = None;
        self.pending_query_gen = 0;
        self.applied_query_gen = 0;
        self.anim_phase = 0.0;
        self.settings.theme = ThemePreset::IrisDark;
        self.settings.metric = UsageMetric::Tokens;
        self.settings.chart_mode = ChartMode::Periodic;
        self.settings.window = WindowPreset::Days7;
        self.settings.ui_scale = 1.15;
        self.settings.hidden_providers.clear();
        self.settings.breakdown = BreakdownMode::Model;
        self.settings.selected_projects.clear();
        self.project_picker.close();
        self.view.window = demo_window();
        self.demo_records = demo_6m_records();
        self.statuses = demo_statuses();
        self.rates = Arc::new(demo_rates());
        self.recompute();
    }

    fn current_query(&self) -> ViewQuery {
        ViewQuery {
            query_gen: self.pending_query_gen,
            window_preset: self.settings.window,
            custom_since_day: self.settings.custom_since_day.clone(),
            custom_until_day: self.settings.custom_until_day.clone(),
            hidden_providers: self.settings.hidden_providers.clone(),
            selected_projects: self.settings.selected_projects.clone(),
            price_overrides: self.settings.price_overrides.clone(),
            model_aliases: self.settings.model_aliases.clone(),
        }
    }

    pub(super) fn earliest_record_ms(&self) -> Option<i64> {
        self.earliest_record_ms
    }

    pub(super) fn reference_now_ms(&self) -> i64 {
        if self.demo_mode {
            Utc.from_utc_datetime(
                &NaiveDate::from_ymd_opt(2026, 11, 20)
                    .expect("valid demo date")
                    .and_hms_opt(18, 0, 0)
                    .expect("valid demo time"),
            )
            .timestamp_millis()
        } else {
            Utc::now().timestamp_millis()
        }
    }

    fn rebuild_demo_window(&mut self, now_ms: i64) {
        self.view.window = make_window(
            self.settings.window,
            now_ms,
            self.earliest_record_ms(),
            self.settings.custom_since_day.as_deref(),
            self.settings.custom_until_day.as_deref(),
        );
    }

    fn ensure_background_workers(&mut self) -> bool {
        let Some(waker) = self.waker.clone() else {
            return false;
        };
        let worker_tx = match self.worker {
            Some(ref w) => w.sender(),
            None => {
                let w =
                    spawn_compute_worker(self.current_query(), self.mailbox.clone(), waker.clone());
                let tx = w.sender();
                self.worker = Some(w);
                tx
            }
        };
        if self.scanner.is_none() {
            self.scanner = Some(spawn_background_scanner(
                self.settings.auto_refresh,
                self.settings.retention_days,
                worker_tx,
                self.mailbox.clone(),
                waker,
            ));
        }
        true
    }

    pub fn trigger_scan(&mut self, fetch_rates: bool) {
        if self.demo_mode || self.is_scanning {
            return;
        }
        if !self.ensure_background_workers() {
            return;
        }
        self.active_scan_id = self.active_scan_id.wrapping_add(1).max(1);
        self.is_scanning = true;
        self.scan_scanned_files = 0;
        self.scan_total_files = 0;
        self.scan_active_provider = None;
        self.sync_tray();
        if let Some(ref scanner) = self.scanner {
            if !scanner.scan_now(self.active_scan_id, fetch_rates, false) {
                self.is_scanning = false;
                self.sync_tray();
            }
        } else {
            self.is_scanning = false;
            self.sync_tray();
        }
    }

    pub fn trigger_background_refresh(&mut self) {
        if self.demo_mode || self.is_scanning {
            return;
        }
        if !self.ensure_background_workers() {
            return;
        }
        if let Some(ref scanner) = self.scanner {
            scanner.scan_now(0, false, true);
        }
    }

    pub fn poll(state: &mut Self, t: f64, tx: &mut Tx) -> bool {
        let (progress, snapshot, failed_query_gen, completed) = {
            let Ok(mut mb) = state.mailbox.lock() else {
                return false;
            };
            if mb.dirty {
                mb.dirty = false;
                (
                    mb.progress.take(),
                    mb.snapshot.take(),
                    mb.failed_query_gen.take(),
                    mb.completed.take(),
                )
            } else {
                (None, None, None, None)
            }
        };

        let mut changed = false;
        let mut tray_dirty = false;

        if let Some(ref scanner) = state.scanner
            && let Some(ts) = scanner.last_refreshed_at_ms()
            && state.last_refreshed_at_ms.is_none_or(|prev| ts > prev)
        {
            state.last_refreshed_at_ms = Some(ts);
            tray_dirty = true;
        }

        if let Some(failed_gen) = failed_query_gen {
            state.applied_query_gen = state.applied_query_gen.max(failed_gen);
            changed = true;
            tray_dirty = true;
        }

        if let Some(p) = progress
            && p.scan_id == state.active_scan_id
            && state.is_scanning
        {
            state.scan_scanned_files = p.scanned_files;
            state.scan_total_files = p.total_files;
            state.scan_active_provider = p.active_provider;
            changed = true;
        }

        if let Some(snap) = snapshot {
            state.earliest_record_ms = snap.earliest_record_ms;
            state.providers_with_data = snap.providers_with_data;
            if snap.query_gen >= state.pending_query_gen {
                if snap.has_records {
                    state.has_hydrated_data = true;
                }
                state.view = snap.view;
                state.applied_query_gen = state.applied_query_gen.max(snap.query_gen);
                state.reconcile_selected_model();
                tx.instant();
                changed = true;
                tray_dirty = true;
            }
        }

        if let Some(done) = completed {
            if done.scanned_at_ms > 0 {
                state.last_refreshed_at_ms = Some(
                    state
                        .last_refreshed_at_ms
                        .map_or(done.scanned_at_ms, |prev| prev.max(done.scanned_at_ms)),
                );
            }
            if !done.silent && done.scan_id >= state.active_scan_id {
                state.is_scanning = false;
                state.scan_active_provider = None;
                state.scan_scanned_files = 0;
                state.scan_total_files = 0;
            }
            if done.silent || done.scan_id >= state.active_scan_id {
                state.has_scanned_once = true;
                state.has_hydrated_data = true;
                state.statuses = done.statuses;
                changed = true;
                tray_dirty = true;
            }
        }

        if tray_dirty {
            state.sync_tray();
        }

        if (state.is_computing() || state.is_scanning) && !rune::tooling::is_headless() {
            state.anim_phase = ((t * 0.85) % 1.0) as f32;
            tx.wake_after(Duration::from_millis(33));
            tx.instant();
            changed = true;
        }

        changed
    }

    fn remerge_current_buckets(&mut self) {
        let unfiltered = merge_buckets(&self.view.buckets, &self.settings.hidden_providers, |_| {
            true
        });
        self.view.all_projects = unfiltered.projects;
        self.view.merged =
            merge_buckets(&self.view.buckets, &self.settings.hidden_providers, |b| {
                self.settings.selected_projects.is_empty()
                    || self
                        .settings
                        .selected_projects
                        .contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
            });
        let today_merged = merge_buckets(
            &self.view.today_buckets,
            &self.settings.hidden_providers,
            |b| {
                self.settings.selected_projects.is_empty()
                    || self
                        .settings
                        .selected_projects
                        .contains(b.project.as_deref().unwrap_or(UNASSIGNED_PROJECT_KEY))
            },
        );
        self.view.today_cost_usd = today_merged.cost_usd;
        self.view.today_tokens = today_merged.total_tokens;
        self.view.today_sessions = today_merged.sessions;
    }

    pub fn recompute(&mut self) {
        if !self.demo_mode {
            if let Some(ref worker) = self.worker {
                self.pending_query_gen = self.pending_query_gen.wrapping_add(1).max(1);
                if !worker.send_query(self.current_query()) {
                    self.applied_query_gen = self.pending_query_gen;
                }
            }
            return;
        }

        self.earliest_record_ms = self.demo_records.iter().map(|r| r.timestamp_ms).min();
        self.providers_with_data = self.demo_records.iter().map(|r| r.provider).collect();
        let today_str = local_today(self.reference_now_ms())
            .format("%Y-%m-%d")
            .to_string();
        let mut resolver = ProjectRootResolver::pure();
        self.view = compute_view_data(
            &self.demo_records,
            self.view.window.clone(),
            today_str,
            &self.rates,
            &self.settings.hidden_providers,
            &self.settings.selected_projects,
            &self.settings.price_overrides,
            &self.settings.model_aliases,
            &mut resolver,
        );
    }

    pub fn select_window(&mut self, preset: WindowPreset) {
        if preset == WindowPreset::Custom {
            self.custom_range_form
                .open_with(&self.view.window.since_day, &self.view.window.until_day);
            return;
        }
        if !self.mutate_view_setting(true, |s| s.window = preset) {
            return;
        }
        if self.demo_mode {
            if preset == WindowPreset::Days7 {
                self.view.window = demo_window();
            } else {
                let now_ms = self.reference_now_ms();
                self.rebuild_demo_window(now_ms);
            }
        }
        self.main_chart_hover = None;
        self.recompute();
        self.sync_tray();
    }

    pub fn apply_custom_range(&mut self, since_day: String, until_day: String) {
        if !self.mutate_view_setting(true, |s| {
            s.custom_since_day = Some(since_day.clone());
            s.custom_until_day = Some(until_day.clone());
            s.window = WindowPreset::Custom;
        }) {
            self.settings_save_error = None;
            self.custom_range_form.error = Some(
                "Could not save settings.json — check file permissions and retry.".to_string(),
            );
            return;
        }
        self.custom_range_form.open = false;
        self.custom_range_form.error = None;
        if self.demo_mode {
            let now_ms = self.reference_now_ms();
            self.rebuild_demo_window(now_ms);
        }
        self.main_chart_hover = None;
        self.recompute();
        self.sync_tray();
    }

    fn reconcile_selected_model(&mut self) {
        if let Some((prov, ref model_name)) = self.selected_model
            && !self
                .view
                .merged
                .models
                .iter()
                .any(|m| m.provider == prov && m.model == *model_name)
        {
            self.selected_model = None;
            self.modal_chart_hover = None;
        }
    }

    fn finish_project_selection(&mut self) {
        self.main_chart_hover = None;
        if !self.demo_mode {
            self.remerge_current_buckets();
        }
        self.recompute();
        self.reconcile_selected_model();
        self.sync_tray();
    }

    pub fn toggle_project(&mut self, project_key: String) {
        let want_selected = !self.settings.selected_projects.contains(&project_key);
        if !self.mutate_view_setting(true, |s| {
            if want_selected {
                s.selected_projects.insert(project_key.clone());
            } else {
                s.selected_projects.remove(&project_key);
            }
        }) {
            return;
        }
        self.finish_project_selection();
    }

    pub fn solo_project(&mut self, project_key: String) {
        self.project_picker.close();
        if !self.mutate_view_setting(true, |s| {
            s.selected_projects.clear();
            s.selected_projects.insert(project_key.clone());
        }) {
            return;
        }
        self.finish_project_selection();
    }

    pub fn select_projects_many(&mut self, keys: Vec<String>) {
        if !self.mutate_view_setting(true, |s| {
            for key in &keys {
                s.selected_projects.insert(key.clone());
            }
        }) {
            return;
        }
        self.finish_project_selection();
    }

    pub fn clear_projects(&mut self) {
        if self.settings.selected_projects.is_empty() {
            return;
        }
        if !self.mutate_view_setting(true, |s| s.selected_projects.clear()) {
            return;
        }
        self.finish_project_selection();
    }

    pub fn select_breakdown(&mut self, mode: BreakdownMode) {
        if self.settings.breakdown != mode {
            self.mutate_view_setting(false, |s| s.breakdown = mode);
        }
    }

    pub fn select_tray_display(&mut self, mode: TrayDisplayMode) {
        self.env_menu_open = false;
        if self.mutate_view_setting(false, |s| s.tray_display = mode) {
            self.sync_tray();
        }
    }

    pub fn select_auto_refresh(&mut self, interval: AutoRefreshInterval) {
        self.env_menu_open = false;
        if !self.mutate_view_setting(false, |s| s.auto_refresh = interval) {
            return;
        }
        if let Some(ref scanner) = self.scanner {
            scanner.configure(self.settings.auto_refresh, self.settings.retention_days);
        }
        self.sync_tray();
    }

    pub fn set_menu_bar_only(&mut self, menu_bar_only: bool) {
        self.env_menu_open = false;
        if !self.mutate_view_setting(false, |s| s.menu_bar_only = menu_bar_only) {
            return;
        }
        if !self.demo_mode && !rune::tooling::is_headless() {
            if let Some(ref handle) = self.app_handle {
                handle.set_dock_icon(!self.settings.menu_bar_only);
            }
            MacTrayController::apply_activation_policy(
                self.settings.menu_bar_only,
                crate::APP_ICON_PNG,
            );
        }
        self.sync_tray();
    }

    pub fn set_zoom(&mut self, scale: f32) {
        let clamped = (scale.clamp(0.85, 1.60) * 100.0).round() / 100.0;
        self.mutate_view_setting(false, |s| s.ui_scale = clamped);
    }

    pub fn adjust_zoom(&mut self, delta: f32) {
        self.set_zoom(self.settings.ui_scale + delta);
    }

    pub fn select_metric(&mut self, metric: UsageMetric) {
        if self.mutate_view_setting(false, |s| s.metric = metric) {
            self.sync_tray();
        }
    }

    pub fn select_chart_mode(&mut self, mode: ChartMode) {
        if self.mutate_view_setting(false, |s| s.chart_mode = mode) {
            self.sync_popover(false);
        }
    }

    pub fn select_theme(&mut self, theme: ThemePreset) {
        self.theme_menu_open = false;
        if self.mutate_view_setting(false, |s| s.theme = theme) {
            self.sync_popover(false);
        }
    }

    pub fn toggle_provider(&mut self, provider: UsageProviderKind) {
        let want_hidden = !self.settings.hidden_providers.contains(&provider);
        if !self.mutate_view_setting(true, |s| {
            if want_hidden {
                s.hidden_providers.insert(provider);
            } else {
                s.hidden_providers.remove(&provider);
            }
        }) {
            return;
        }
        if !self.demo_mode {
            self.remerge_current_buckets();
        }
        self.recompute();
        self.reconcile_selected_model();
        self.sync_tray();
    }

    pub fn active_providers_ranked(&self) -> Vec<UsageProviderKind> {
        self.view
            .merged
            .active_providers_ranked(self.settings.metric)
    }

    pub fn known_providers(&self) -> Vec<UsageProviderKind> {
        let mut set: BTreeSet<UsageProviderKind> = BTreeSet::new();
        for p in UsageProviderKind::LOCAL_SCANNED {
            if self
                .statuses
                .iter()
                .any(|s| s.provider == *p && s.state != ProviderSourceState::Missing)
                || self.providers_with_data.contains(p)
            {
                set.insert(*p);
            }
        }
        if set.is_empty() {
            set.insert(UsageProviderKind::Claude);
            set.insert(UsageProviderKind::Antigravity);
            set.insert(UsageProviderKind::Codex);
        }
        set.into_iter().collect()
    }

    pub fn on_key(state: &mut Self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        if ev.is_command('q') && !state.demo_mode && !rune::tooling::is_headless() {
            state.persist_window_placement();
            tx.quit();
            return true;
        }

        if ev.key == Key::Escape {
            if state.custom_range_form.open {
                state.custom_range_form.open = false;
                return true;
            }
            if state.price_form.open {
                state.price_form.open = false;
                return true;
            }
            if state.selected_model.is_some() {
                state.selected_model = None;
                state.modal_chart_hover = None;
                return true;
            }
            if state.project_picker.open {
                state.project_picker.close();
                return true;
            }
            if state.env_menu_open || state.provider_menu_open || state.theme_menu_open {
                state.env_menu_open = false;
                state.provider_menu_open = false;
                state.theme_menu_open = false;
                return true;
            }
            return false;
        }

        // Don't hijack typing while any modal form or search popover is open
        if state.price_form.open || state.custom_range_form.open || state.project_picker.open {
            return false;
        }

        let cmd_or_ctrl = ev.mods.cmd || ev.mods.ctrl;
        if ev.is_command('=')
            || ev.is_command('+')
            || (cmd_or_ctrl && matches!(&ev.key, Key::Text(s) if s == "=" || s == "+"))
        {
            state.adjust_zoom(0.10);
            return true;
        }
        if ev.is_command('-')
            || ev.is_command('_')
            || (cmd_or_ctrl && matches!(&ev.key, Key::Text(s) if s == "-" || s == "_"))
        {
            state.adjust_zoom(-0.10);
            return true;
        }
        if ev.is_command('0') || (cmd_or_ctrl && matches!(&ev.key, Key::Text(s) if s == "0")) {
            state.set_zoom(1.15);
            return true;
        }

        if ev.is_command('r') {
            state.trigger_scan(true);
            return true;
        }

        if !ev.mods.cmd
            && !ev.mods.ctrl
            && !ev.mods.alt
            && let Key::Text(ref ch) = ev.key
        {
            match ch.to_ascii_lowercase().as_str() {
                "c" => {
                    state.select_metric(UsageMetric::Cost);
                    return true;
                }
                "t" => {
                    state.select_metric(UsageMetric::Tokens);
                    return true;
                }
                "1" => {
                    state.select_window(WindowPreset::Past24h);
                    return true;
                }
                "2" => {
                    state.select_window(WindowPreset::Days7);
                    return true;
                }
                "3" => {
                    state.select_window(WindowPreset::Days30);
                    return true;
                }
                "4" => {
                    state.select_window(WindowPreset::Days90);
                    return true;
                }
                "5" => {
                    state.select_window(WindowPreset::Months6);
                    return true;
                }
                "6" => {
                    state.select_window(WindowPreset::Year1);
                    return true;
                }
                "7" => {
                    state.select_window(WindowPreset::AllTime);
                    return true;
                }
                "r" => {
                    state.trigger_scan(false);
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

pub fn view(state: &UsageApp, cx: &mut Cx<UsageApp>) -> El {
    cx.zoom(state.settings.ui_scale.clamp(0.85, 1.60));
    let theme = UsageTheme::build(state.settings.theme);
    cx.foreground(theme.text);
    let win_w = cx
        .layout_size("usage-shell")
        .map(|s| s[0])
        .unwrap_or(1148.0);
    let main_plot_w = cx
        .layout_size("main-usage-chart-plot")
        .map(|s| s[0])
        .unwrap_or(620.0);
    let modal_plot_w = cx
        .layout_size("model-dialog-chart-plot")
        .map(|s| s[0])
        .unwrap_or(596.0);
    let titlebar_inset = cx.titlebar_inset();
    let mut layer: Vec<El> = Vec::new();

    let header = render_header(state, &theme, titlebar_inset, win_w, &mut layer);
    let content = render_body(state, &theme, main_plot_w);

    // Mount multi-select Project Picker popover if open
    build_project_picker(
        &state.project_picker,
        &state.view.all_projects,
        &state.settings.selected_projects,
        state.settings.metric,
        "proj-trigger",
        state.antigravity_img.as_ref(),
        &theme,
        &mut layer,
        |s: &mut UsageApp| &mut s.project_picker,
        |s: &mut UsageApp| s.project_picker.close(),
        |s: &mut UsageApp, key| s.toggle_project(key),
        |s: &mut UsageApp, key| s.solo_project(key),
        |s: &mut UsageApp, keys| s.select_projects_many(keys),
        |s: &mut UsageApp| s.clear_projects(),
    );

    // Mount Model Detail Dialog if open
    if let Some((prov, ref model_name)) = state.selected_model
        && let Some(model) = state
            .view
            .merged
            .models
            .iter()
            .find(|m| m.provider == prov && m.model == *model_name)
    {
        let open_model = model.model.clone();
        build_model_dialog(
            model,
            &state.view.buckets,
            &state.settings.selected_projects,
            &state.view.window,
            &state.view.periods,
            &state.view.hours,
            state.settings.metric,
            state.settings.chart_mode,
            modal_plot_w,
            state.modal_chart_hover,
            state.antigravity_img.as_ref(),
            &theme,
            &mut layer,
            |s: &mut UsageApp| {
                s.selected_model = None;
                s.modal_chart_hover = None;
            },
            move |s: &mut UsageApp| {
                s.selected_model = None;
                s.modal_chart_hover = None;
                s.price_form.open_for(
                    Some(&open_model),
                    &s.settings.price_overrides,
                    &s.settings.model_aliases,
                );
            },
            |s: &mut UsageApp, idx, lx, ly, tx| {
                tx.instant();
                s.modal_chart_hover = Some(ChartHover {
                    index: idx,
                    local_x: lx,
                    local_y: ly,
                });
            },
            |s: &mut UsageApp, tx| {
                tx.instant();
                s.modal_chart_hover = None;
            },
        );
    }

    build_custom_range_dialog(state, &theme, &mut layer);
    build_price_dialog(state, &theme, &mut layer);

    let scroll_area = col()
        .key("usage-scroll")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .items_center()
        .child(content);

    let mut shell = col()
        .key("usage-shell")
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(theme.canvas)
        .child(header);
    if let Some(ref err_msg) = state.settings_save_error {
        shell = shell.child(
            row()
                .key("settings-save-error")
                .w_full()
                .px(16.0)
                .py(6.0)
                .fill(theme.kit.c.danger.bg)
                .justify_between()
                .center_y()
                .child(
                    text(err_msg.clone())
                        .font(tnum(12.0, 500.0, 16.0))
                        .color(theme.kit.c.danger.fg),
                )
                .child(
                    rune_kit::Button::new("Dismiss")
                        .variant(rune_kit::ButtonVariant::Ghost)
                        .control_size(rune_kit::ControlSize::Small)
                        .on_press(|s: &mut UsageApp| {
                            s.settings_save_error = None;
                        })
                        .build(&theme.kit),
                ),
        );
    }
    shell = shell.child(scroll_area);

    kit_root(shell, layer)
}

fn render_segmented_pills_styled<S: 'static>(
    key: &str,
    labels: &[&str],
    selected: usize,
    pill_px: f32,
    font_size: f32,
    theme: &UsageTheme,
    on_pick: impl Fn(&mut S, usize) + Clone + 'static,
) -> El {
    let mut group = row()
        .key(key)
        .padding(2.0)
        .gap(1.0)
        .radius(8.0)
        .fill(theme.seg_track)
        .border(1.0, theme.border_subtle);

    for (i, &label) in labels.iter().enumerate() {
        let active = i == selected;
        let pick = on_pick.clone();
        let mut pill = row()
            .key(format!("{key}-opt-{i}"))
            .h(24.0)
            .px(pill_px)
            .center()
            .radius(6.0)
            .no_window_drag()
            .on_press(move |s: &mut S| pick(s, i))
            .child(
                text(label)
                    .font(tnum(font_size, if active { 500.0 } else { 400.0 }, 14.0))
                    .color(if active { theme.text } else { theme.text_muted }),
            );
        if active {
            pill = pill.fill(theme.seg_active).border(1.0, theme.seg_border);
        } else {
            pill = pill.hover(theme.row_hover);
        }
        group = group.child(pill);
    }
    group
}

fn render_segmented_pills<S: 'static>(
    key: &str,
    labels: &[&str],
    selected: usize,
    theme: &UsageTheme,
    on_pick: impl Fn(&mut S, usize) + Clone + 'static,
) -> El {
    render_segmented_pills_styled(key, labels, selected, 10.0, 12.0, theme, on_pick)
}

fn render_header(
    state: &UsageApp,
    theme: &UsageTheme,
    titlebar_inset: f32,
    win_w: f32,
    layer: &mut Vec<El>,
) -> El {
    let left_pad = if titlebar_inset > 0.0 {
        titlebar_inset + 14.0
    } else {
        18.0
    };

    // Environment / Local menu
    let env_trigger = row()
        .key("env-trigger")
        .h(26.0)
        .px(6.0)
        .radius(6.0)
        .center_y()
        .gap(4.0)
        .no_window_drag()
        .hover(theme.row_hover)
        .on_press(|s: &mut UsageApp| {
            s.env_menu_open = !s.env_menu_open;
            s.project_picker.close();
            s.provider_menu_open = false;
            s.theme_menu_open = false;
        })
        .child(
            text("Local")
                .font(tnum(13.0, 500.0, 16.0))
                .color(theme.text),
        )
        .child(icon(&CHEVRON_DOWN_ICON, 12.0).color(theme.text_muted));

    let mut env_menu = Menu::new("env-menu")
        .trigger(env_trigger)
        .min_width(248.0)
        .open(state.env_menu_open)
        .on_close(|s: &mut UsageApp| s.env_menu_open = false)
        .group_label("Local log sources");

    let status_summary = if state.is_scanning {
        if state.scan_total_files > 0 {
            format!("{}/{}", state.scan_scanned_files, state.scan_total_files)
        } else {
            "Scanning…".to_string()
        }
    } else if state.demo_mode {
        "Demo snapshot".to_string()
    } else {
        "Ready".to_string()
    };
    env_menu = env_menu.item(
        MenuItem::new("This machine")
            .badge(status_summary)
            .checked(true)
            .on_select(|s: &mut UsageApp| s.env_menu_open = false),
    );
    env_menu = env_menu.separator().item(
        MenuItem::new("Custom model prices…")
            .icon(&SLIDERS_ICON)
            .on_select(|s: &mut UsageApp| {
                s.env_menu_open = false;
                s.price_form
                    .open_for(None, &s.settings.price_overrides, &s.settings.model_aliases);
            }),
    );

    env_menu = env_menu.separator().group_label("Auto-Refresh");
    for &interval in AutoRefreshInterval::ALL {
        env_menu = env_menu.item(
            MenuItem::new(interval.label())
                .checked(state.settings.auto_refresh == interval)
                .on_select(move |s: &mut UsageApp| s.select_auto_refresh(interval)),
        );
    }

    env_menu = env_menu.separator().group_label("Menu Bar");
    for &mode in TrayDisplayMode::ALL {
        env_menu = env_menu.item(
            MenuItem::new(mode.label())
                .checked(state.settings.tray_display == mode)
                .on_select(move |s: &mut UsageApp| s.select_tray_display(mode)),
        );
    }
    env_menu = env_menu.separator().item(
        MenuItem::new("Menu Bar Only (Hide Dock Icon)")
            .checked(state.settings.menu_bar_only)
            .on_select(|s: &mut UsageApp| {
                let next = !s.settings.menu_bar_only;
                s.set_menu_bar_only(next);
            }),
    );
    let env_el = env_menu.build(&theme.kit, layer);

    // Multi-select Project Picker trigger
    let proj_label =
        project_breadcrumb_label(&state.settings.selected_projects, &state.view.all_projects);
    let proj_active = !state.settings.selected_projects.is_empty();
    let proj_el = row()
        .key("proj-trigger")
        .h(26.0)
        .max_w(192.0)
        .px(6.0)
        .radius(6.0)
        .center_y()
        .gap(4.0)
        .no_window_drag()
        .fill(if proj_active || state.project_picker.open {
            theme.seg_active
        } else {
            rune::Color::TRANSPARENT
        })
        .hover(theme.row_hover)
        .on_press(|s: &mut UsageApp| {
            s.project_picker.toggle();
            s.env_menu_open = false;
            s.provider_menu_open = false;
            s.theme_menu_open = false;
        })
        .child(
            text(proj_label)
                .font(tnum(13.0, 500.0, 16.0))
                .color(theme.text)
                .truncate(),
        )
        .child(icon(&CHEVRON_DOWN_ICON, 12.0).color(theme.text_muted));

    // Providers filter menu
    let known = state.known_providers();
    let visible_count = known
        .iter()
        .filter(|p| !state.settings.hidden_providers.contains(p))
        .count();
    let prov_label = if visible_count == 1 {
        "1 provider".to_string()
    } else {
        format!("{visible_count} providers")
    };

    let prov_trigger = row()
        .key("prov-trigger")
        .h(26.0)
        .px(6.0)
        .radius(6.0)
        .center_y()
        .gap(4.0)
        .no_window_drag()
        .hover(theme.row_hover)
        .on_press(|s: &mut UsageApp| {
            s.provider_menu_open = !s.provider_menu_open;
            s.env_menu_open = false;
            s.project_picker.close();
            s.theme_menu_open = false;
        })
        .child(
            text(prov_label)
                .font(tnum(13.0, 500.0, 16.0))
                .color(theme.text),
        )
        .child(icon(&CHEVRON_DOWN_ICON, 12.0).color(theme.text_muted));

    let mut prov_menu = Menu::new("prov-menu")
        .trigger(prov_trigger)
        .min_width(196.0)
        .open(state.provider_menu_open)
        .on_close(|s: &mut UsageApp| s.provider_menu_open = false);

    for &provider in UsageProviderKind::LOCAL_SCANNED {
        let checked = !state.settings.hidden_providers.contains(&provider);
        let has_data = state.providers_with_data.contains(&provider);
        let mut item = MenuItem::new(provider.label())
            .lead(
                el().size(7.0, 7.0)
                    .radius(4.0)
                    .fill(theme.provider_color(provider)),
            )
            .checked(checked)
            .on_select(move |s: &mut UsageApp| s.toggle_provider(provider));
        if !has_data {
            item = item.badge("no logs");
        }
        prov_menu = prov_menu.item(item);
    }
    let prov_el = prov_menu.build(&theme.kit, layer);

    // Theme & Display Scale menu trigger
    let theme_trigger = row()
        .key("theme-trigger")
        .size(28.0, 28.0)
        .center()
        .radius(6.0)
        .no_window_drag()
        .hover(theme.row_hover)
        .on_press(|s: &mut UsageApp| {
            s.theme_menu_open = !s.theme_menu_open;
            s.env_menu_open = false;
            s.project_picker.close();
            s.provider_menu_open = false;
        })
        .child(icon(&PALETTE_ICON, 14.0).color(theme.text_muted));

    let mut theme_menu = Menu::new("theme-menu")
        .trigger(theme_trigger)
        .min_width(204.0)
        .open(state.theme_menu_open)
        .on_close(|s: &mut UsageApp| s.theme_menu_open = false)
        .group_label("Appearance");

    for &preset in ThemePreset::ALL {
        theme_menu = theme_menu.item(
            MenuItem::new(preset.label())
                .checked(state.settings.theme == preset)
                .on_select(move |s: &mut UsageApp| s.select_theme(preset)),
        );
    }

    theme_menu = theme_menu
        .separator()
        .group_label("Display scale")
        .item(
            MenuItem::new("Zoom in")
                .badge("⌘+")
                .on_select(|s: &mut UsageApp| s.adjust_zoom(0.10)),
        )
        .item(
            MenuItem::new("Zoom out")
                .badge("⌘−")
                .on_select(|s: &mut UsageApp| s.adjust_zoom(-0.10)),
        )
        .separator();

    for (label, scale) in [
        ("100%", 1.00f32),
        ("115% (Default)", 1.15f32),
        ("125%", 1.25f32),
        ("140%", 1.40f32),
    ] {
        let checked = (state.settings.ui_scale - scale).abs() < 0.02;
        theme_menu = theme_menu.item(
            MenuItem::new(label)
                .checked(checked)
                .on_select(move |s: &mut UsageApp| s.set_zoom(scale)),
        );
    }
    let theme_el = theme_menu.build(&theme.kit, layer);

    let sep = || {
        text("/")
            .font(tnum(13.0, 400.0, 16.0))
            .color(theme.text_faint)
    };

    let mut left_group = row()
        .center_y()
        .gap(4.0)
        .child(
            text("Usage")
                .font(tnum(13.0, 500.0, 16.0))
                .color(theme.text_muted),
        )
        .child(sep())
        .child(env_el)
        .child(sep())
        .child(proj_el);

    if proj_active {
        left_group = left_group.child(
            row()
                .key("clear-project-btn")
                .size(20.0, 20.0)
                .center()
                .radius(5.0)
                .no_window_drag()
                .hover(theme.row_hover)
                .on_press(|s: &mut UsageApp| s.clear_projects())
                .child(icon(&CLOSE_ICON, 11.0).color(theme.text_muted)),
        );
    }

    left_group = left_group.child(sep()).child(prov_el);

    let period_labels: Vec<&str> = WindowPreset::PRESET_PILLS
        .iter()
        .map(|p| p.short_label())
        .collect();
    let period_seg = render_segmented_pills_styled(
        "period-seg",
        &period_labels,
        state.settings.window.index(),
        7.5,
        11.5,
        theme,
        |s: &mut UsageApp, idx| s.select_window(WindowPreset::from_index(idx)),
    );

    // Cost & Tokens only (no Limits tab!)
    let metric_labels = ["Cost", "Tokens"];
    let metric_idx = match state.settings.metric {
        UsageMetric::Cost => 0,
        UsageMetric::Tokens => 1,
    };
    let metric_seg = render_segmented_pills_styled(
        "metric-seg",
        &metric_labels,
        metric_idx,
        9.0,
        11.5,
        theme,
        |s: &mut UsageApp, idx| {
            s.select_metric(if idx == 0 {
                UsageMetric::Cost
            } else {
                UsageMetric::Tokens
            });
        },
    );

    let refresh_btn = row()
        .key("refresh-btn")
        .size(28.0, 28.0)
        .center()
        .radius(6.0)
        .no_window_drag()
        .hover(theme.row_hover)
        .opacity(if state.is_scanning { 0.45 } else { 1.0 })
        .on_press(|s: &mut UsageApp| s.trigger_scan(true))
        .child(icon(&REFRESH_ICON, 14.0).color(theme.text_muted));

    let mut right_group = row().center_y().gap(6.0);
    if state.is_scanning {
        let label = if state.scan_total_files > 0 {
            format!("{}/{}", state.scan_scanned_files, state.scan_total_files)
        } else {
            "Scanning…".to_string()
        };
        right_group = right_group.child(
            row()
                .key("scan-status-pill")
                .h(24.0)
                .px(8.0)
                .radius(6.0)
                .fill(theme.seg_track)
                .border(1.0, theme.border_subtle)
                .center_y()
                .gap(5.0)
                .child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(theme.provider_color(UsageProviderKind::Claude)),
                )
                .child(
                    text(label)
                        .font(tnum(11.0, 500.0, 14.0))
                        .color(theme.text_muted),
                ),
        );
    } else if state.is_computing() {
        let label = if state.settings.window == WindowPreset::Custom {
            "Rebuilding…".to_string()
        } else {
            format!("Updating {}…", state.settings.window.short_label())
        };
        right_group = right_group.child(
            row()
                .key("rebuilding-status-pill")
                .h(24.0)
                .px(8.0)
                .radius(6.0)
                .fill(theme.seg_track)
                .border(1.0, theme.border_subtle)
                .center_y()
                .gap(5.0)
                .child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(theme.provider_color(UsageProviderKind::Antigravity)),
                )
                .child(
                    text(label)
                        .font(tnum(11.0, 500.0, 14.0))
                        .color(theme.text_muted),
                ),
        );
    }

    right_group = right_group
        .child(period_seg)
        .child(metric_seg)
        .child(refresh_btn)
        .child(theme_el);

    let top_row = row()
        .w_full()
        .h(46.0)
        .pl(left_pad)
        .pr(14.0)
        .center_y()
        .justify_between()
        .window_drag()
        .child(left_group)
        .child(right_group);

    let mut header = el()
        .key("header-bar")
        .w_full()
        .h(46.0)
        .fill(theme.header_bg)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
        .window_drag()
        .child(top_row);

    if state.is_scanning {
        if state.scan_total_files > 0 {
            let frac =
                (state.scan_scanned_files as f32 / state.scan_total_files as f32).clamp(0.08, 1.0);
            let fill_w = (win_w * frac).max(24.0);
            header = header.child(
                el().key("scan-progress-track")
                    .absolute(0.0, 44.0)
                    .w_full()
                    .h(2.0)
                    .fill(theme.border_subtle)
                    .child(
                        el().key("scan-progress-fill")
                            .w(fill_w)
                            .h(2.0)
                            .fill(theme.provider_color(UsageProviderKind::Claude)),
                    ),
            );
        } else {
            let bar_w = (win_w * 0.24).clamp(120.0, 320.0);
            let raw_x = -bar_w + state.anim_phase * (win_w + bar_w);
            let start_x = raw_x.max(0.0);
            let visible_w = ((raw_x + bar_w).min(win_w) - start_x).max(0.0);
            header = header.child(
                el().key("scan-progress-track")
                    .absolute(0.0, 44.0)
                    .w_full()
                    .h(2.0)
                    .fill(theme.border_subtle)
                    .child(
                        el().key("scan-shimmer-bar")
                            .absolute(start_x, 0.0)
                            .w(visible_w)
                            .h(2.0)
                            .radius(1.0)
                            .fill(theme.provider_color(UsageProviderKind::Claude)),
                    ),
            );
        }
    } else if state.is_computing() {
        let bar_w = (win_w * 0.26).clamp(130.0, 340.0);
        let raw_x = -bar_w + state.anim_phase * (win_w + bar_w);
        let start_x = raw_x.max(0.0);
        let visible_w = ((raw_x + bar_w).min(win_w) - start_x).max(0.0);
        header = header.child(
            el().key("rebuild-shimmer-track")
                .absolute(0.0, 44.0)
                .w_full()
                .h(2.0)
                .fill(theme.border_subtle)
                .child(
                    el().key("rebuild-shimmer-bar")
                        .absolute(start_x, 0.0)
                        .w(visible_w)
                        .h(2.0)
                        .radius(1.0)
                        .fill(theme.provider_color(UsageProviderKind::Antigravity)),
                ),
        );
    }

    header
}

fn render_body(state: &UsageApp, theme: &UsageTheme, main_plot_w: f32) -> El {
    let active_providers = state.active_providers_ranked();

    // Empty / initial cold scanning state before cache or streaming snapshots arrive
    if !state.has_hydrated_data && !state.has_scanned_once && state.is_scanning {
        let sub = if state.scan_total_files > 0 {
            format!(
                "Indexed {} of {} local log files across Claude Code, Codex, Antigravity, OpenCode, Grok, Pi, and Muse Code…",
                state.scan_scanned_files, state.scan_total_files
            )
        } else {
            "Checking Claude Code, Codex, Antigravity, OpenCode, Grok, Pi, and Muse Code logs locally.".to_string()
        };
        return col()
            .w_full()
            .max_w(1040.0)
            .px(32.0)
            .py(72.0)
            .items_center()
            .gap(8.0)
            .child(
                text("Scanning local AI transcripts…")
                    .font(tnum(16.0, 500.0, 22.0))
                    .color(theme.text),
            )
            .child(
                text(sub)
                    .font(tnum(13.0, 400.0, 18.0))
                    .color(theme.text_muted),
            );
    }

    let hero_section = render_hero_and_chart(state, theme, &active_providers, main_plot_w);
    let totals_section = render_totals_strip(state, theme);
    let share_section = render_share_section(state, theme);
    let breakdown_section = render_breakdown_section(state, theme, &active_providers);

    let mut page = col()
        .key("usage-content")
        .w_full()
        .max_w(1040.0)
        .px(32.0)
        .py(28.0)
        .gap(36.0)
        .opacity(if state.is_computing() { 0.65 } else { 1.0 })
        .child(hero_section)
        .child(totals_section);

    if let Some(share) = share_section {
        page = page.child(share);
    }

    page = page.child(breakdown_section);
    page
}

fn render_hero_and_chart(
    state: &UsageApp,
    theme: &UsageTheme,
    active_providers: &[UsageProviderKind],
    plot_width_hint: f32,
) -> El {
    let metric = state.settings.metric;
    let hero_value = match metric {
        UsageMetric::Tokens => format_tokens(state.view.merged.total_tokens),
        UsageMetric::Cost => format_usd(state.view.merged.cost_usd),
    };
    let sessions_str = if state.view.merged.sessions == 1 {
        "1 session".to_string()
    } else {
        format!("{} sessions", format_count(state.view.merged.sessions))
    };
    let hero_sub =
        if metric == UsageMetric::Cost && state.view.merged.cost_quality.model_priced_records > 0 {
            format!("{sessions_str} · API estimate")
        } else {
            sessions_str
        };

    let mut left_col = col()
        .key("hero-left")
        .w(292.0)
        .child(
            text(hero_value)
                .font(tnum(38.0, 600.0, 44.0).tracking(-0.8))
                .color(theme.text),
        )
        .child(
            text(hero_sub)
                .mt(3.0)
                .font(tnum(12.5, 400.0, 16.0))
                .color(theme.text_muted),
        );

    let mut provider_list = col().mt(22.0).gap(16.0).w_full();
    for &provider in active_providers {
        let Some(pt) = state.view.merged.provider_totals(provider) else {
            continue;
        };
        let p_color = theme.provider_color(provider);
        let p_sessions = if pt.sessions == 1 {
            "1 session".to_string()
        } else {
            format!("{} sessions", format_count(pt.sessions))
        };
        let right_val = match metric {
            UsageMetric::Tokens => format_tokens(pt.total_tokens),
            UsageMetric::Cost => format_usd(pt.cost_usd),
        };
        let subline = match metric {
            UsageMetric::Tokens => format!(
                "{} of tokens · {}",
                format_percent(pt.token_share),
                format_usd(pt.cost_usd)
            ),
            UsageMetric::Cost => format!(
                "{} of cost · {} tokens",
                format_percent(pt.cost_share),
                format_tokens(pt.total_tokens)
            ),
        };

        provider_list = provider_list.child(
            col()
                .key(format!("prov-card-{}", provider.id()))
                .w_full()
                .gap(3.0)
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .center_y()
                        .gap(8.0)
                        .child(
                            row()
                                .center_y()
                                .gap(7.0)
                                .child(el().size(7.0, 7.0).radius(3.5).fill(p_color))
                                .child(provider_icon_el(
                                    provider,
                                    15.0,
                                    theme.text,
                                    state.antigravity_img.as_ref(),
                                ))
                                .child(
                                    text(provider.label())
                                        .font(tnum(13.5, 500.0, 18.0))
                                        .color(theme.text),
                                )
                                .child(
                                    text(p_sessions)
                                        .font(tnum(11.0, 400.0, 14.0))
                                        .color(theme.text_faint),
                                ),
                        )
                        .child(
                            text(right_val)
                                .font(tnum(13.5, 500.0, 18.0))
                                .color(theme.text),
                        ),
                )
                .child(
                    text(subline)
                        .font(tnum(11.5, 400.0, 15.0))
                        .color(theme.text_muted),
                ),
        );
    }

    if active_providers.is_empty() && state.has_scanned_once {
        provider_list = provider_list.child(
            text("No local AI usage found in this window.")
                .font(tnum(12.5, 400.0, 18.0))
                .color(theme.text_muted),
        );
    }

    left_col = left_col.child(provider_list);

    let chart_title = match state.settings.chart_mode {
        ChartMode::Periodic => format!(
            "{} {}",
            state.view.window.resolution.adjective(),
            match metric {
                UsageMetric::Tokens => "processed tokens",
                UsageMetric::Cost => "cost",
            }
        ),
        ChartMode::Cumulative => format!(
            "Cumulative {}",
            match metric {
                UsageMetric::Tokens => "processed tokens",
                UsageMetric::Cost => "cost",
            }
        ),
    };

    let chart_periods = ChartPeriods::from_window(
        &state.view.window,
        &state.view.periods,
        &state.view.hours,
        &state.view.merged.daily,
        &state.view.merged.hourly,
    );

    let chart_el = render_provider_chart(
        ChartProps {
            key: "main-usage-chart",
            providers: active_providers,
            periods: chart_periods,
            metric,
            mode: state.settings.chart_mode,
            plot_width_hint,
            plot_height: 224.0,
            hover: state.main_chart_hover,
            antigravity_img: state.antigravity_img.as_ref(),
            compact: false,
        },
        theme,
        |s: &mut UsageApp, idx, lx, ly, tx| {
            tx.instant();
            s.main_chart_hover = Some(ChartHover {
                index: idx,
                local_x: lx,
                local_y: ly,
            });
        },
        |s: &mut UsageApp, tx| {
            tx.instant();
            s.main_chart_hover = None;
        },
    );

    let range_caption = if !state.settings.selected_projects.is_empty() {
        format!(
            "{} · {}",
            window_range_label(&state.view.window),
            project_breadcrumb_label(&state.settings.selected_projects, &state.view.all_projects)
        )
    } else {
        window_range_label(&state.view.window)
    };

    let mode_labels = [state.view.window.resolution.adjective(), "Cumulative"];
    let mode_idx = match state.settings.chart_mode {
        ChartMode::Periodic => 0,
        ChartMode::Cumulative => 1,
    };
    let chart_mode_seg = render_segmented_pills_styled(
        "chart-mode-seg",
        &mode_labels,
        mode_idx,
        8.0,
        11.0,
        theme,
        |s: &mut UsageApp, idx| {
            s.select_chart_mode(if idx == 0 {
                ChartMode::Periodic
            } else {
                ChartMode::Cumulative
            });
        },
    );

    let right_col = col()
        .key("hero-chart")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(12.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .center_y()
                .gap(12.0)
                .child(
                    text(chart_title)
                        .font(tnum(13.5, 500.0, 18.0))
                        .color(theme.text)
                        .truncate()
                        .shrink(),
                )
                .child(
                    row()
                        .center_y()
                        .gap(10.0)
                        .shrink()
                        .min_w(0.0)
                        .child(
                            text(range_caption)
                                .font(tnum(11.5, 400.0, 16.0))
                                .color(theme.text_faint)
                                .truncate()
                                .shrink(),
                        )
                        .child(chart_mode_seg),
                ),
        )
        .child(chart_el);

    row()
        .key("hero-section")
        .w_full()
        .gap(44.0)
        .items_start()
        .child(left_col)
        .child(right_col)
}

fn render_totals_strip(state: &UsageApp, theme: &UsageTheme) -> El {
    let metric_cell = |key: &str, label: &str, value: String| {
        col()
            .key(key)
            .grow(1.0)
            .shrink()
            .gap(4.0)
            .child(
                text(label)
                    .font(tnum(12.0, 400.0, 16.0))
                    .color(theme.text_muted),
            )
            .child(text(value).font(tnum(16.0, 500.0, 21.0)).color(theme.text))
    };

    col()
        .key("totals-section")
        .w_full()
        .gap(10.0)
        .child(
            text("Totals")
                .font(tnum(13.5, 500.0, 18.0))
                .color(theme.text),
        )
        .child(
            row()
                .w_full()
                .gap(20.0)
                .child(metric_cell(
                    "tot-processed",
                    "Processed tokens",
                    format_tokens(state.view.merged.total_tokens),
                ))
                .child(metric_cell(
                    "tot-cached",
                    "Cached input",
                    format_tokens(state.view.merged.totals.cached_input_tokens),
                ))
                .child(metric_cell(
                    "tot-uncached",
                    "Uncached input",
                    format_tokens(state.view.merged.totals.uncached_input_tokens),
                ))
                .child(metric_cell(
                    "tot-output",
                    "Output",
                    format_tokens(state.view.merged.totals.output_tokens),
                ))
                .child(metric_cell(
                    "tot-savings",
                    "Cache savings",
                    format_usd(state.view.merged.cost_quality.cache_savings_usd),
                )),
        )
}

fn render_share_section(state: &UsageApp, theme: &UsageTheme) -> Option<El> {
    if state.view.merged.total_tokens == 0 {
        return None;
    }
    match state.settings.metric {
        UsageMetric::Tokens => {
            let segs = [
                ShareSegment {
                    label: "Input",
                    value: state.view.merged.totals.uncached_input_tokens as f64,
                    color: theme.ink_mix(60.0),
                },
                ShareSegment {
                    label: "Cache read",
                    value: state.view.merged.totals.cached_input_tokens as f64,
                    color: theme.ink_mix(30.0),
                },
                ShareSegment {
                    label: "Cache write",
                    value: state.view.merged.totals.cache_creation_tokens as f64,
                    color: theme.ink_mix(72.0),
                },
                ShareSegment {
                    label: "Output",
                    value: state.view.merged.totals.output_tokens as f64,
                    color: theme.ink_mix(100.0),
                },
            ];
            let bar = render_share_bar(
                "tokens-by-type",
                "Tokens by type",
                &segs,
                format_tokens_f64,
                None,
                theme,
            )?;
            // Matches T3 Code's `lg:grid-cols-2` where Tokens by type spans the left column
            Some(
                row()
                    .key("share-section")
                    .w_full()
                    .gap(48.0)
                    .child(col().grow(1.0).shrink().child(bar))
                    .child(el().grow(1.0).shrink()),
            )
        }
        UsageMetric::Cost => {
            let cost_segs = [
                ShareSegment {
                    label: "Input",
                    value: state.view.merged.category_cost.input,
                    color: theme.ink_mix(60.0),
                },
                ShareSegment {
                    label: "Cache read",
                    value: state.view.merged.category_cost.cache_read,
                    color: theme.ink_mix(30.0),
                },
                ShareSegment {
                    label: "Cache write",
                    value: state.view.merged.category_cost.cache_write,
                    color: theme.ink_mix(72.0),
                },
                ShareSegment {
                    label: "Output",
                    value: state.view.merged.category_cost.output,
                    color: theme.ink_mix(100.0),
                },
                ShareSegment {
                    label: "Other",
                    value: if state.view.merged.category_cost.unsplit >= 0.005 {
                        state.view.merged.category_cost.unsplit
                    } else {
                        0.0
                    },
                    color: theme.ink_mix(44.0),
                },
            ];
            let left = render_share_bar(
                "cost-by-type",
                "Cost by type",
                &cost_segs,
                format_usd,
                None,
                theme,
            );
            let right =
                if state.view.merged.speed_cost.fast + state.view.merged.speed_cost.ultrafast > 0.0
                {
                    let speed_segs = [
                        ShareSegment {
                            label: "Standard",
                            value: state.view.merged.speed_cost.standard,
                            color: theme.ink_mix(34.0),
                        },
                        ShareSegment {
                            label: "Fast",
                            value: state.view.merged.speed_cost.fast,
                            color: theme.ink_mix(66.0),
                        },
                        ShareSegment {
                            label: "Ultrafast",
                            value: state.view.merged.speed_cost.ultrafast,
                            color: theme.ink_mix(100.0),
                        },
                    ];
                    render_share_bar(
                        "cost-by-speed",
                        "Cost by speed",
                        &speed_segs,
                        format_usd,
                        Some(render_speed_premium(
                            state.view.merged.speed_cost.premium,
                            theme,
                        )),
                        theme,
                    )
                } else {
                    None
                };
            if left.is_none() && right.is_none() {
                return None;
            }
            let mut grid = row().key("share-section").w_full().gap(48.0);
            if let Some(l) = left {
                grid = grid.child(col().grow(1.0).shrink().child(l));
            }
            if let Some(r) = right {
                grid = grid.child(col().grow(1.0).shrink().child(r));
            } else {
                grid = grid.child(el().grow(1.0).shrink());
            }
            Some(grid)
        }
    }
}

fn render_breakdown_section(
    state: &UsageApp,
    theme: &UsageTheme,
    active_providers: &[UsageProviderKind],
) -> El {
    let time_label = state.view.window.resolution.period_noun();
    let toggle = render_segmented_pills(
        "breakdown-seg",
        &["Model", "Project", time_label],
        match state.settings.breakdown {
            BreakdownMode::Model => 0,
            BreakdownMode::Project => 1,
            BreakdownMode::Time => 2,
        },
        theme,
        |s: &mut UsageApp, idx| {
            let mode = match idx {
                0 => BreakdownMode::Model,
                1 => BreakdownMode::Project,
                _ => BreakdownMode::Time,
            };
            s.select_breakdown(mode);
        },
    );

    let header = row()
        .w_full()
        .justify_between()
        .center_y()
        .child(
            text("Breakdown")
                .font(tnum(13.5, 500.0, 18.0))
                .color(theme.text),
        )
        .child(toggle);

    let table = match state.settings.breakdown {
        BreakdownMode::Model => render_model_table(state, theme),
        BreakdownMode::Project => render_project_table(state, theme),
        BreakdownMode::Time => render_time_table(state, theme, active_providers),
    };

    col()
        .key("breakdown-section")
        .w_full()
        .gap(12.0)
        .child(header)
        .child(table)
}

fn render_model_table(state: &UsageApp, theme: &UsageTheme) -> El {
    let metric = state.settings.metric;
    let mut models = state.view.merged.models.clone();
    if metric == UsageMetric::Tokens {
        models.sort_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| b.cost_usd.total_cmp(&a.cost_usd))
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.provider.cmp(&b.provider))
        });
    }
    let peak = models
        .iter()
        .map(|m| match metric {
            UsageMetric::Tokens => m.total_tokens as f64,
            UsageMetric::Cost => m.cost_usd,
        })
        .fold(0.0f64, f64::max);

    let header_row = row()
        .w_full()
        .py(8.0)
        .px(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .center_y()
        .child(
            el().w(28.0).child(
                text("#")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            el().grow(1.0).shrink().child(
                text("Model")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(108.0).justify_end().child(
                text("Cost")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(76.0).justify_end().child(
                text("Share")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(86.0).justify_end().child(
                text("Tokens")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        );

    let mut table = col().w_full().child(header_row);

    if models.is_empty() {
        return table.child(
            row().w_full().py(28.0).center().child(
                text("No activity in this window.")
                    .font(tnum(13.0, 400.0, 18.0))
                    .color(theme.text_muted),
            ),
        );
    }

    for (idx, model) in models.into_iter().enumerate() {
        let val = match metric {
            UsageMetric::Tokens => model.total_tokens as f64,
            UsageMetric::Cost => model.cost_usd,
        };
        let bar_px = if val > 0.0 && peak > 0.0 {
            Some(((val / peak) as f32 * 192.0).clamp(8.0, 192.0))
        } else {
            None
        };
        let share_str = match metric {
            UsageMetric::Tokens => format_percent(model.token_share),
            UsageMetric::Cost => {
                if model.is_cost_unknown() {
                    String::new()
                } else {
                    format_percent(model.cost_share)
                }
            }
        };
        let cost_el = if model.is_cost_unknown() {
            text("Unpriced")
                .font(tnum(13.0, 400.0, 18.0))
                .color(theme.text_muted)
        } else {
            text(format_usd(model.cost_usd))
                .font(tnum(13.0, 400.0, 18.0))
                .color(theme.text)
        };

        let mut model_cell = col().grow(1.0).shrink().gap(6.0).child(
            row()
                .center_y()
                .gap(8.0)
                .child(provider_icon_el(
                    model.provider,
                    14.0,
                    theme.text,
                    state.antigravity_img.as_ref(),
                ))
                .child(
                    text(model.model.clone())
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text)
                        .truncate(),
                ),
        );
        if let Some(w_px) = bar_px {
            model_cell = model_cell.child(
                el().w(w_px)
                    .h(2.0)
                    .radius(1.0)
                    .fill(theme.provider_color(model.provider)),
            );
        }

        let sel_prov = model.provider;
        let sel_name = model.model.clone();
        let row_el = row()
            .key(format!("model-row-{}-{}", sel_prov.id(), sel_name))
            .w_full()
            .py(11.0)
            .px(8.0)
            .radius(4.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
            .center_y()
            .hover(theme.row_hover)
            .on_press(move |s: &mut UsageApp| {
                s.selected_model = Some((sel_prov, sel_name.clone()));
                s.modal_chart_hover = None;
            })
            .child(
                el().w(28.0).child(
                    text(format!("{}", idx + 1))
                        .font(tnum(11.5, 400.0, 15.0))
                        .color(theme.text_faint),
                ),
            )
            .child(model_cell)
            .child(row().w(108.0).justify_end().child(cost_el))
            .child(
                row().w(76.0).justify_end().child(
                    text(share_str)
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            )
            .child(
                row().w(86.0).justify_end().child(
                    text(format_tokens(model.total_tokens))
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            );
        table = table.child(row_el);
    }

    table
}

fn render_project_table(state: &UsageApp, theme: &UsageTheme) -> El {
    let metric = state.settings.metric;
    let mut projects = state.view.merged.projects.clone();
    if metric == UsageMetric::Tokens {
        projects.sort_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| b.cost_usd.total_cmp(&a.cost_usd))
                .then_with(|| a.display_name.cmp(&b.display_name))
                .then_with(|| a.project_key.cmp(&b.project_key))
        });
    }
    let peak = projects
        .iter()
        .map(|p| match metric {
            UsageMetric::Tokens => p.total_tokens as f64,
            UsageMetric::Cost => p.cost_usd,
        })
        .fold(0.0f64, f64::max);

    let header_row = row()
        .w_full()
        .py(8.0)
        .px(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .center_y()
        .child(
            el().w(28.0).child(
                text("#")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            el().grow(1.0).shrink().child(
                text("Project")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(108.0).justify_end().child(
                text("Cost")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(76.0).justify_end().child(
                text("Share")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(86.0).justify_end().child(
                text("Tokens")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        );

    let mut table = col().w_full().child(header_row);

    if projects.is_empty() {
        if state.settings.selected_projects.is_empty() {
            return table.child(
                row().w_full().py(28.0).center().child(
                    text("No project activity in this window.")
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            );
        }
        let msg = if state.settings.selected_projects.len() == 1 {
            "No activity for the selected project in this window."
        } else {
            "No activity for the selected projects in this window."
        };
        return table.child(
            col()
                .w_full()
                .py(28.0)
                .center()
                .gap(10.0)
                .child(
                    text(msg)
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                )
                .child(
                    row()
                        .key("project-table-empty-clear")
                        .h(26.0)
                        .px(10.0)
                        .center()
                        .radius(6.0)
                        .fill(theme.seg_track)
                        .border(1.0, theme.border_subtle)
                        .hover(theme.row_hover)
                        .on_press(|s: &mut UsageApp| s.clear_projects())
                        .child(
                            text("Show all projects")
                                .font(tnum(12.0, 500.0, 15.0))
                                .color(theme.text),
                        ),
                ),
        );
    }

    let shown_count = projects.len();

    for (idx, proj) in projects.into_iter().enumerate() {
        let val = match metric {
            UsageMetric::Tokens => proj.total_tokens as f64,
            UsageMetric::Cost => proj.cost_usd,
        };
        let bar_px = if val > 0.0 && peak > 0.0 {
            Some(((val / peak) as f32 * 220.0).clamp(8.0, 220.0))
        } else {
            None
        };
        let share_str = match metric {
            UsageMetric::Tokens => format_percent(proj.token_share),
            UsageMetric::Cost => format_percent(proj.cost_share),
        };
        let dominant = proj
            .providers
            .first()
            .copied()
            .unwrap_or(UsageProviderKind::Claude);

        let mut title_row = row().center_y().gap(7.0);
        if proj.providers.is_empty() {
            title_row = title_row.child(icon(&FOLDER_ICON, 13.5).color(theme.text_muted));
        } else {
            let mut icons_row = row().center_y().gap(4.0);
            for &prov in proj.providers.iter().take(3) {
                icons_row = icons_row.child(provider_icon_el(
                    prov,
                    13.5,
                    theme.text,
                    state.antigravity_img.as_ref(),
                ));
            }
            title_row = title_row.child(icons_row);
        }

        title_row = title_row.child(
            text(proj.display_name.clone())
                .font(tnum(13.0, 500.0, 18.0))
                .color(theme.text)
                .truncate(),
        );

        let sessions_lbl = if proj.sessions == 1 {
            "1 session".to_string()
        } else {
            format!("{} sessions", format_count(proj.sessions))
        };
        title_row = title_row.child(
            text(sessions_lbl)
                .font(tnum(11.0, 400.0, 14.0))
                .color(theme.text_faint),
        );

        let mut proj_cell = col().grow(1.0).shrink().gap(4.0).child(title_row);
        if let Some(ref path) = proj.display_path {
            proj_cell = proj_cell.child(
                text(path.clone())
                    .font(tnum(11.0, 400.0, 14.0))
                    .color(theme.text_faint)
                    .truncate(),
            );
        }
        if let Some(w_px) = bar_px {
            proj_cell = proj_cell.child(
                el().mt(2.0)
                    .w(w_px)
                    .h(2.0)
                    .radius(1.0)
                    .fill(theme.provider_color(dominant)),
            );
        }

        let pk = proj.project_key.clone();
        let row_el = row()
            .key(format!("breakdown-project-row-{}", proj.project_key))
            .w_full()
            .py(11.0)
            .px(8.0)
            .radius(4.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
            .center_y()
            .hover(theme.row_hover)
            .on_press(move |s: &mut UsageApp| {
                s.toggle_project(pk.clone());
            })
            .child(
                el().w(28.0).child(
                    text(format!("{}", idx + 1))
                        .font(tnum(11.5, 400.0, 15.0))
                        .color(theme.text_faint),
                ),
            )
            .child(proj_cell)
            .child(
                row().w(108.0).justify_end().child(
                    text(format_usd(proj.cost_usd))
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text),
                ),
            )
            .child(
                row().w(76.0).justify_end().child(
                    text(share_str)
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            )
            .child(
                row().w(86.0).justify_end().child(
                    text(format_tokens(proj.total_tokens))
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            );

        table = table.child(row_el);
    }

    if !state.settings.selected_projects.is_empty() {
        let total_projects = state.view.all_projects.len();
        let footer_label = if shown_count == state.settings.selected_projects.len() {
            format!("Showing {shown_count} of {total_projects} projects")
        } else {
            format!(
                "Showing {shown_count} of {total_projects} projects ({} selected)",
                state.settings.selected_projects.len()
            )
        };
        table = table.child(
            row()
                .key("project-table-filter-footer")
                .w_full()
                .py(10.0)
                .px(8.0)
                .justify_between()
                .center_y()
                .child(
                    text(footer_label)
                        .font(tnum(11.5, 400.0, 15.0))
                        .color(theme.text_muted),
                )
                .child(
                    row()
                        .key("project-table-clear-filter")
                        .h(21.0)
                        .px(8.0)
                        .center()
                        .radius(6.0)
                        .fill(theme.seg_track)
                        .border(1.0, theme.border_subtle)
                        .hover(theme.row_hover)
                        .on_press(|s: &mut UsageApp| s.clear_projects())
                        .child(
                            text("Show all")
                                .font(tnum(11.0, 500.0, 13.0))
                                .color(theme.text_muted),
                        ),
                ),
        );
    }

    table
}

fn render_time_table(
    state: &UsageApp,
    theme: &UsageTheme,
    active_providers: &[UsageProviderKind],
) -> El {
    let col_label = state.view.window.resolution.period_noun();
    let provider_col_w = match active_providers.len() {
        0..=3 => 112.0,
        4 => 98.0,
        5 => 86.0,
        _ => 76.0,
    };
    let total_col_w = if active_providers.len() >= 6 {
        86.0
    } else {
        104.0
    };
    let tokens_col_w = if active_providers.len() >= 6 {
        72.0
    } else {
        88.0
    };
    let mut header_row = row()
        .w_full()
        .py(8.0)
        .px(8.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
        .center_y()
        .child(
            el().grow(1.0).shrink().min_w(104.0).child(
                text(col_label)
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        );

    for &provider in active_providers {
        header_row = header_row.child(
            row().w(provider_col_w).shrink().justify_end().child(
                text(provider.label())
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted)
                    .truncate(),
            ),
        );
    }
    header_row = header_row
        .child(
            row().w(total_col_w).shrink().justify_end().child(
                text("Total")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        )
        .child(
            row().w(tokens_col_w).shrink().justify_end().child(
                text("Tokens")
                    .font(tnum(11.5, 400.0, 15.0))
                    .color(theme.text_muted),
            ),
        );

    let mut table = col().w_full().child(header_row);
    let include_year = state.view.window.since_day.get(..4) != state.view.window.until_day.get(..4);

    let rows_data: Vec<(String, f64, u64, Vec<f64>)> =
        if state.view.window.resolution == ChartResolution::Hour {
            state
                .view
                .merged
                .hourly
                .iter()
                .rev()
                .map(|h| {
                    let per_p = active_providers
                        .iter()
                        .map(|p| h.by_provider.get(p).map_or(0.0, |v| v.cost_usd))
                        .collect();
                    (
                        format_hour_short(h.hour_start_ms),
                        h.cost_usd,
                        h.total_tokens,
                        per_p,
                    )
                })
                .collect()
        } else {
            state
                .view
                .merged
                .daily
                .iter()
                .rev()
                .map(|d| {
                    let per_p = active_providers
                        .iter()
                        .map(|p| d.by_provider.get(p).map_or(0.0, |v| v.cost_usd))
                        .collect();
                    let label = match state.view.window.resolution {
                        ChartResolution::Hour | ChartResolution::Day => {
                            format_day_short_with_year(&d.day, include_year)
                        }
                        ChartResolution::Week => {
                            format!("Week of {}", format_week_short(&d.day, include_year))
                        }
                        ChartResolution::Month => format_month_short(&d.day),
                    };
                    (label, d.cost_usd, d.total_tokens, per_p)
                })
                .collect()
        };

    if rows_data.is_empty() {
        return table.child(
            row().w_full().py(28.0).center().child(
                text("No activity in this window.")
                    .font(tnum(13.0, 400.0, 18.0))
                    .color(theme.text_muted),
            ),
        );
    }

    for (idx, (label, total_cost, total_toks, per_provider)) in rows_data.into_iter().enumerate() {
        let mut r = row()
            .key(format!("time-row-{idx}"))
            .w_full()
            .py(10.0)
            .px(8.0)
            .radius(4.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], theme.border_subtle)
            .center_y()
            .hover(theme.row_hover)
            .child(
                el().grow(1.0)
                    .shrink()
                    .min_w(104.0)
                    .child(text(label).font(tnum(13.0, 400.0, 18.0)).color(theme.text)),
            );
        for cost in per_provider {
            r = r.child(
                row().w(provider_col_w).shrink().justify_end().child(
                    text(format_usd(cost))
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            );
        }
        r = r
            .child(
                row().w(total_col_w).shrink().justify_end().child(
                    text(format_usd(total_cost))
                        .font(tnum(13.0, 500.0, 18.0))
                        .color(theme.text),
                ),
            )
            .child(
                row().w(tokens_col_w).shrink().justify_end().child(
                    text(format_tokens(total_toks))
                        .font(tnum(13.0, 400.0, 18.0))
                        .color(theme.text_muted),
                ),
            );
        table = table.child(r);
    }

    table
}

pub type SceneEntry = (&'static str, fn(&mut UsageApp));

pub fn scenes() -> &'static [SceneEntry] {
    &[
        ("demo", |s| {
            s.load_demo();
        }),
        ("demo-cost", |s| {
            s.load_demo();
            s.settings.metric = UsageMetric::Cost;
        }),
        ("demo-day", |s| {
            s.load_demo();
            s.settings.breakdown = BreakdownMode::Time;
        }),
        ("demo-projects", |s| {
            s.load_demo();
            s.settings.breakdown = BreakdownMode::Project;
        }),
        ("demo-project-filtered", |s| {
            s.load_demo();
            s.settings.selected_projects = BTreeSet::from([
                "/Users/demo/dev/ai_usage".to_string(),
                "/Users/demo/dev/t3code".to_string(),
            ]);
            s.settings.breakdown = BreakdownMode::Project;
            s.recompute();
        }),
        ("demo-project-picker", |s| {
            s.load_demo();
            s.settings.selected_projects = BTreeSet::from([
                "/Users/demo/dev/ai_usage".to_string(),
                "/Users/demo/dev/t3code".to_string(),
            ]);
            s.project_picker.open();
            s.recompute();
        }),
        ("demo-rebuilding", |s| {
            s.load_demo();
            s.settings.window = WindowPreset::Year1;
            s.pending_query_gen = 2;
            s.applied_query_gen = 1;
            s.anim_phase = 0.38;
        }),
        ("demo-custom-range", |s| {
            s.load_demo();
            s.custom_range_form.open_with("2026-06-01", "2026-11-20");
        }),
        ("demo-scanning", |s| {
            s.load_demo();
            s.demo_mode = false;
            s.is_scanning = true;
            s.scan_scanned_files = 148;
            s.scan_total_files = 320;
            s.scan_active_provider = Some(UsageProviderKind::Claude);
        }),
        ("demo-6m", |s| {
            s.load_demo();
            s.settings.window = WindowPreset::Months6;
            s.view.window = demo_6m_window();
            s.demo_records = demo_6m_records();
            s.recompute();
        }),
        ("demo-hover", |s| {
            s.load_demo();
            s.main_chart_hover = Some(ChartHover {
                index: 5,
                local_x: 495.0,
                local_y: 95.0,
            });
        }),
        ("demo-cumulative", |s| {
            s.load_demo();
            s.settings.chart_mode = ChartMode::Cumulative;
        }),
        ("demo-cumulative-hover", |s| {
            s.load_demo();
            s.settings.chart_mode = ChartMode::Cumulative;
            s.main_chart_hover = Some(ChartHover {
                index: 5,
                local_x: 495.0,
                local_y: 95.0,
            });
        }),
        ("demo-model", |s| {
            s.load_demo();
            s.selected_model = Some((UsageProviderKind::Claude, "claude-opus-5-5".to_string()));
        }),
        ("demo-prices", |s| {
            s.load_demo();
            s.price_form.open_for(
                Some("claude-opus-5-5"),
                &s.settings.price_overrides,
                &s.settings.model_aliases,
            );
        }),
        ("demo-light", |s| {
            s.load_demo();
            s.settings.theme = ThemePreset::Light;
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::scanner::{ComputedSnapshot, ScanCompletedMeta};

    #[test]
    fn remerge_current_buckets_updates_today_totals_synchronously() {
        let mut app = UsageApp::with_runtime(
            AppSettings::default(),
            None,
            Arc::new(Mutex::new(None)),
            None,
            true,
        );
        app.load_demo();
        let full_today_tokens = app.view.today_tokens;
        assert!(full_today_tokens > 0);

        let project = app
            .view
            .all_projects
            .first()
            .expect("demo has projects")
            .project_key
            .clone();
        app.settings.selected_projects.insert(project);
        app.remerge_current_buckets();
        assert!(app.view.today_tokens < full_today_tokens);

        app.settings.selected_projects.clear();
        app.remerge_current_buckets();
        assert_eq!(app.view.today_tokens, full_today_tokens);

        app.settings
            .hidden_providers
            .insert(UsageProviderKind::Claude);
        app.remerge_current_buckets();
        assert!(app.view.today_tokens < full_today_tokens);
    }

    #[test]
    fn poll_clears_scanning_when_completed_matches_active_scan_id() {
        let mut app = UsageApp::with_runtime(
            AppSettings::default(),
            None,
            Arc::new(Mutex::new(None)),
            None,
            true,
        );
        app.is_scanning = true;
        app.active_scan_id = 3;
        {
            let mut mb = app.mailbox.lock().unwrap();
            mb.completed = Some(ScanCompletedMeta {
                scan_id: 3,
                silent: false,
                statuses: Vec::new(),
                scanned_at_ms: 1_795_200_000_000,
            });
            mb.dirty = true;
        }
        let mut tx = Tx::default();
        let changed = UsageApp::poll(&mut app, 0.0, &mut tx);
        assert!(changed);
        assert!(!app.is_scanning);
        assert!(app.has_scanned_once);
        assert_eq!(app.last_refreshed_at_ms, Some(1_795_200_000_000));
    }

    #[test]
    fn poll_ignores_stale_query_gen_and_reconciles_missing_selected_model() {
        let mut app = UsageApp::with_runtime(
            AppSettings::default(),
            None,
            Arc::new(Mutex::new(None)),
            None,
            true,
        );
        app.load_demo();
        let initial_tokens = app.view.merged.total_tokens;
        let first_model = app.view.merged.models[0].clone();
        app.selected_model = Some((first_model.provider, first_model.model.clone()));

        app.pending_query_gen = 5;
        let stale_view = ViewData {
            merged: MergedUsage::default(),
            ..app.view.clone()
        };
        {
            let mut mb = app.mailbox.lock().unwrap();
            mb.snapshot = Some(ComputedSnapshot {
                query_gen: 4,
                view: stale_view,
                earliest_record_ms: app.earliest_record_ms,
                providers_with_data: app.providers_with_data.clone(),
                has_records: true,
            });
            mb.dirty = true;
        }
        let mut tx = Tx::default();
        let _ = UsageApp::poll(&mut app, 0.0, &mut tx);
        assert_eq!(app.view.merged.total_tokens, initial_tokens);
        assert!(app.selected_model.is_some());

        app.settings.hidden_providers.insert(first_model.provider);
        app.remerge_current_buckets();
        app.reconcile_selected_model();
        assert_eq!(app.selected_model, None);
    }

    #[test]
    fn poll_clears_computing_on_failed_query_gen() {
        let mut app = UsageApp::with_runtime(
            AppSettings::default(),
            None,
            Arc::new(Mutex::new(None)),
            None,
            true,
        );
        app.pending_query_gen = 5;
        app.applied_query_gen = 2;
        assert!(app.is_computing());
        {
            let mut mb = app.mailbox.lock().unwrap();
            mb.failed_query_gen = Some(5);
            mb.dirty = true;
        }
        let mut tx = Tx::default();
        let changed = UsageApp::poll(&mut app, 0.0, &mut tx);
        assert!(changed);
        assert!(!app.is_computing());
        assert_eq!(app.applied_query_gen, 5);
    }

    #[test]
    fn poll_does_not_hydrate_from_stale_query_gen_snapshot() {
        let mut app = UsageApp::with_runtime(
            AppSettings::default(),
            None,
            Arc::new(Mutex::new(None)),
            None,
            true,
        );
        app.pending_query_gen = 2;
        assert!(!app.has_hydrated_data);
        {
            let mut mb = app.mailbox.lock().unwrap();
            mb.snapshot = Some(ComputedSnapshot {
                query_gen: 1,
                view: app.view.clone(),
                earliest_record_ms: None,
                providers_with_data: BTreeSet::new(),
                has_records: true,
            });
            mb.dirty = true;
        }
        let mut tx = Tx::default();
        let _ = UsageApp::poll(&mut app, 0.0, &mut tx);
        assert!(!app.has_hydrated_data);

        {
            let mut mb = app.mailbox.lock().unwrap();
            mb.snapshot = Some(ComputedSnapshot {
                query_gen: 2,
                view: app.view.clone(),
                earliest_record_ms: None,
                providers_with_data: BTreeSet::new(),
                has_records: true,
            });
            mb.dirty = true;
        }
        let _ = UsageApp::poll(&mut app, 0.0, &mut tx);
        assert!(app.has_hydrated_data);

        app.view.window.preset = WindowPreset::Days30;
        app.settings.window = WindowPreset::Days7;
        assert_eq!(app.build_tray_snapshot().window_label, "30d");
    }
}
