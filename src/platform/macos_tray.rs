#![allow(unsafe_code)]

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSCellImagePosition, NSControlStateValueOff,
    NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSFont,
    NSFontWeightRegular, NSImage, NSMenu, NSMenuItem, NSScreen, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSView,
};
use objc2_foundation::{NSData, NSInteger, NSObject, NSPoint, NSRect, NSSize, NSString};

use crate::usage::settings::{AutoRefreshInterval, TrayDisplayMode};
use crate::usage::types::{UsageMetric, WindowPreset};

use super::{
    PopoverAnchorMetrics, TrayCommand, TraySnapshot, compute_popover_top_left,
    format_menu_summary_lines, format_tray_title, format_tray_tooltip, snapshots_equal,
};

static TRAY_ICON_PNG: &[u8] = include_bytes!("../../assets/tray-icon.png");

const MENU_WINDOW_PRESETS: [WindowPreset; 7] = [
    WindowPreset::Past24h,
    WindowPreset::Days7,
    WindowPreset::Days30,
    WindowPreset::Days90,
    WindowPreset::Months6,
    WindowPreset::Year1,
    WindowPreset::AllTime,
];

const TAG_SHOW_WINDOW: NSInteger = 1;
const TAG_HIDE_WINDOW: NSInteger = 2;
const TAG_REFRESH: NSInteger = 3;
const TAG_QUIT: NSInteger = 4;
const TAG_METRIC_COST: NSInteger = 10;
const TAG_METRIC_TOKENS: NSInteger = 11;
const TAG_WINDOW_BASE: NSInteger = 20;
const TAG_DISPLAY_BASE: NSInteger = 30;
const TAG_MENU_BAR_ONLY_ON: NSInteger = 40;
const TAG_MENU_BAR_ONLY_OFF: NSInteger = 41;
const TAG_AUTO_REFRESH_BASE: NSInteger = 50;

fn tag_for_window(preset: WindowPreset) -> Option<NSInteger> {
    match preset {
        WindowPreset::Past24h => Some(TAG_WINDOW_BASE),
        WindowPreset::Days7 => Some(TAG_WINDOW_BASE + 1),
        WindowPreset::Days30 => Some(TAG_WINDOW_BASE + 2),
        WindowPreset::Days90 => Some(TAG_WINDOW_BASE + 3),
        WindowPreset::Months6 => Some(TAG_WINDOW_BASE + 4),
        WindowPreset::Year1 => Some(TAG_WINDOW_BASE + 5),
        WindowPreset::AllTime => Some(TAG_WINDOW_BASE + 6),
        WindowPreset::Custom => None,
    }
}

fn tag_for_display(mode: TrayDisplayMode) -> NSInteger {
    match mode {
        TrayDisplayMode::TodayCost => TAG_DISPLAY_BASE,
        TrayDisplayMode::TodayTokens => TAG_DISPLAY_BASE + 1,
        TrayDisplayMode::ActiveWindow => TAG_DISPLAY_BASE + 2,
        TrayDisplayMode::IconOnly => TAG_DISPLAY_BASE + 3,
    }
}

fn tag_for_auto_refresh(interval: AutoRefreshInterval) -> NSInteger {
    match interval {
        AutoRefreshInterval::Off => TAG_AUTO_REFRESH_BASE,
        AutoRefreshInterval::Seconds15 => TAG_AUTO_REFRESH_BASE + 1,
        AutoRefreshInterval::Seconds30 => TAG_AUTO_REFRESH_BASE + 2,
        AutoRefreshInterval::Minute1 => TAG_AUTO_REFRESH_BASE + 3,
        AutoRefreshInterval::Minutes5 => TAG_AUTO_REFRESH_BASE + 4,
    }
}

fn command_from_tag(tag: NSInteger) -> Option<TrayCommand> {
    match tag {
        TAG_SHOW_WINDOW => Some(TrayCommand::ShowWindow),
        TAG_HIDE_WINDOW => Some(TrayCommand::HideWindow),
        TAG_REFRESH => Some(TrayCommand::Refresh),
        TAG_QUIT => Some(TrayCommand::Quit),
        TAG_METRIC_COST => Some(TrayCommand::SetMetric(UsageMetric::Cost)),
        TAG_METRIC_TOKENS => Some(TrayCommand::SetMetric(UsageMetric::Tokens)),
        t if (TAG_WINDOW_BASE..TAG_WINDOW_BASE + MENU_WINDOW_PRESETS.len() as NSInteger)
            .contains(&t) =>
        {
            let idx = (t - TAG_WINDOW_BASE) as usize;
            MENU_WINDOW_PRESETS
                .get(idx)
                .copied()
                .map(TrayCommand::SetWindow)
        }
        t if t == TAG_DISPLAY_BASE => Some(TrayCommand::SetTrayDisplay(TrayDisplayMode::TodayCost)),
        t if t == TAG_DISPLAY_BASE + 1 => {
            Some(TrayCommand::SetTrayDisplay(TrayDisplayMode::TodayTokens))
        }
        t if t == TAG_DISPLAY_BASE + 2 => {
            Some(TrayCommand::SetTrayDisplay(TrayDisplayMode::ActiveWindow))
        }
        t if t == TAG_DISPLAY_BASE + 3 => {
            Some(TrayCommand::SetTrayDisplay(TrayDisplayMode::IconOnly))
        }
        t if (TAG_AUTO_REFRESH_BASE
            ..TAG_AUTO_REFRESH_BASE + AutoRefreshInterval::ALL.len() as NSInteger)
            .contains(&t) =>
        {
            let idx = (t - TAG_AUTO_REFRESH_BASE) as usize;
            AutoRefreshInterval::ALL
                .get(idx)
                .copied()
                .map(TrayCommand::SetAutoRefresh)
        }
        TAG_MENU_BAR_ONLY_ON => Some(TrayCommand::SetMenuBarOnly(true)),
        TAG_MENU_BAR_ONLY_OFF => Some(TrayCommand::SetMenuBarOnly(false)),
        _ => None,
    }
}

#[derive(Default)]
struct MenuRebuildGate {
    menu_open: bool,
    pending: Option<TraySnapshot>,
}

impl MenuRebuildGate {
    fn begin_tracking(&mut self) {
        self.menu_open = true;
    }

    fn request_rebuild(&mut self, snap: &TraySnapshot) -> bool {
        if self.menu_open {
            self.pending = Some(snap.clone());
            false
        } else {
            true
        }
    }

    fn end_tracking(&mut self) -> Option<TraySnapshot> {
        self.menu_open = false;
        self.pending.take()
    }
}

struct TrayHandlerIvars {
    on_cmd: Arc<dyn Fn(TrayCommand) + Send + Sync + 'static>,
    status_item: Retained<NSStatusItem>,
    menu: RefCell<Retained<NSMenu>>,
    rebuild_gate: RefCell<MenuRebuildGate>,
}

struct TrackingResetGuard<'a>(&'a RefCell<MenuRebuildGate>);

impl Drop for TrackingResetGuard<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().menu_open = false;
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing invariants violated here; `MainThreadOnly` guarantees
    // all AppKit access and `RefCell` borrows happen strictly on the macOS main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TrayHandlerIvars]
    struct TrayActionHandler;

    impl TrayActionHandler {
        // SAFETY: Matches AppKit target-action selector signature `-(void)onStatusBarClick:(id)sender`.
        #[unsafe(method(onStatusBarClick:))]
        fn on_status_bar_click(&self, _sender: Option<&AnyObject>) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let mtm = self.mtm();
                let is_context_click = NSApplication::sharedApplication(mtm)
                    .currentEvent()
                    .is_some_and(|event| {
                        let ty = event.r#type();
                        let flags = event.modifierFlags();
                        ty == NSEventType::RightMouseUp
                            || ty == NSEventType::RightMouseDown
                            || flags.contains(NSEventModifierFlags::Control)
                    });

                if is_context_click {
                    (self.ivars().on_cmd)(TrayCommand::HidePopover);
                    let menu = self.ivars().menu.borrow().clone();
                    self.ivars().rebuild_gate.borrow_mut().begin_tracking();
                    let pending = {
                        let _guard = TrackingResetGuard(&self.ivars().rebuild_gate);
                        #[allow(deprecated)]
                        self.ivars().status_item.popUpStatusItemMenu(&menu);
                        self.ivars().rebuild_gate.borrow_mut().end_tracking()
                    };
                    if let Some(snap) = pending {
                        self.rebuild_menu(mtm, &snap);
                    }
                } else {
                    (self.ivars().on_cmd)(TrayCommand::TogglePopover);
                }
            }));
        }

        // SAFETY: Matches AppKit menu item target-action signature `-(void)onMenuItemAction:(NSMenuItem *)sender`.
        #[unsafe(method(onMenuItemAction:))]
        fn on_menu_item_action(&self, sender: Option<&NSMenuItem>) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let Some(item) = sender else {
                    return;
                };
                if let Some(cmd) = command_from_tag(item.tag()) {
                    (self.ivars().on_cmd)(cmd);
                }
            }));
        }
    }
);

impl TrayActionHandler {
    fn new(
        mtm: MainThreadMarker,
        on_cmd: Arc<dyn Fn(TrayCommand) + Send + Sync + 'static>,
        status_item: Retained<NSStatusItem>,
        menu: Retained<NSMenu>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TrayHandlerIvars {
            on_cmd,
            status_item,
            menu: RefCell::new(menu),
            rebuild_gate: RefCell::new(MenuRebuildGate::default()),
        });
        // SAFETY: `-[NSObject init]` is the designated initializer for `NSObject` subclasses
        // and `ivars` have been initialized via `set_ivars`.
        unsafe { msg_send![super(this), init] }
    }

    fn request_rebuild_menu(&self, mtm: MainThreadMarker, snap: &TraySnapshot) {
        if self.ivars().rebuild_gate.borrow_mut().request_rebuild(snap) {
            self.rebuild_menu(mtm, snap);
        }
    }

    fn rebuild_menu(&self, mtm: MainThreadMarker, snap: &TraySnapshot) {
        let menu = self.ivars().menu.borrow();
        menu.removeAllItems();
        menu.setAutoenablesItems(false);

        for line in format_menu_summary_lines(snap) {
            let item = make_disabled_row(mtm, &line);
            menu.addItem(&item);
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        menu.addItem(&self.make_action_item(mtm, "Show Full App", "o", TAG_SHOW_WINDOW, false));
        if snap.window_visible {
            menu.addItem(&self.make_action_item(mtm, "Hide Full App", "", TAG_HIDE_WINDOW, false));
        }
        menu.addItem(&self.make_action_item(mtm, "Refresh Usage", "r", TAG_REFRESH, false));

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let refresh_menu =
            NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Auto-Refresh"));
        refresh_menu.setAutoenablesItems(false);
        for &interval in AutoRefreshInterval::ALL {
            refresh_menu.addItem(&self.make_action_item(
                mtm,
                interval.label(),
                "",
                tag_for_auto_refresh(interval),
                snap.auto_refresh == interval,
            ));
        }
        menu.addItem(&make_submenu_item(mtm, "Auto-Refresh", &refresh_menu));

        let metric_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Metric"));
        metric_menu.setAutoenablesItems(false);
        metric_menu.addItem(&self.make_action_item(
            mtm,
            "Cost",
            "",
            TAG_METRIC_COST,
            snap.metric == UsageMetric::Cost,
        ));
        metric_menu.addItem(&self.make_action_item(
            mtm,
            "Tokens",
            "",
            TAG_METRIC_TOKENS,
            snap.metric == UsageMetric::Tokens,
        ));
        menu.addItem(&make_submenu_item(mtm, "Metric", &metric_menu));

        let range_menu =
            NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Time Range"));
        range_menu.setAutoenablesItems(false);
        for preset in MENU_WINDOW_PRESETS {
            if let Some(tag) = tag_for_window(preset) {
                range_menu.addItem(&self.make_action_item(
                    mtm,
                    preset.short_label(),
                    "",
                    tag,
                    snap.window_preset == preset,
                ));
            }
        }
        menu.addItem(&make_submenu_item(mtm, "Time Range", &range_menu));

        let display_menu =
            NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Menu Bar Display"));
        display_menu.setAutoenablesItems(false);
        for &mode in TrayDisplayMode::ALL {
            display_menu.addItem(&self.make_action_item(
                mtm,
                mode.label(),
                "",
                tag_for_display(mode),
                snap.tray_display == mode,
            ));
        }
        menu.addItem(&make_submenu_item(mtm, "Menu Bar Display", &display_menu));

        let next_menu_bar_only_tag = if snap.menu_bar_only {
            TAG_MENU_BAR_ONLY_OFF
        } else {
            TAG_MENU_BAR_ONLY_ON
        };
        menu.addItem(&self.make_action_item(
            mtm,
            "Menu Bar Only (Hide Dock Icon)",
            "",
            next_menu_bar_only_tag,
            snap.menu_bar_only,
        ));

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        menu.addItem(&self.make_action_item(mtm, "Quit AI Usage", "q", TAG_QUIT, false));
    }

    fn make_action_item(
        &self,
        mtm: MainThreadMarker,
        title: &str,
        key_equivalent: &str,
        tag: NSInteger,
        checked: bool,
    ) -> Retained<NSMenuItem> {
        // SAFETY: `onMenuItemAction:` is implemented on `TrayActionHandler` with matching ABI,
        // and `self` outlives all menu items owned by `self.ivars().menu`.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(sel!(onMenuItemAction:)),
                &NSString::from_str(key_equivalent),
            )
        };
        // SAFETY: `self` is a valid `TrayActionHandler` target implementing `onMenuItemAction:`.
        unsafe {
            item.setTarget(Some(self));
        }
        if !key_equivalent.is_empty() {
            item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        }
        item.setTag(tag);
        item.setEnabled(true);
        item.setState(if checked {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        item
    }
}

pub struct MacTrayController {
    status_item: Retained<NSStatusItem>,
    handler: Retained<TrayActionHandler>,
    last_snapshot: Option<TraySnapshot>,
}

impl MacTrayController {
    pub fn install(on_cmd: impl Fn(TrayCommand) + Send + Sync + 'static) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let _app = NSApplication::sharedApplication(mtm);

        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
        let Some(button) = status_item.button(mtm) else {
            status_bar.removeStatusItem(&status_item);
            return None;
        };

        if let Some(image) = load_template_icon() {
            button.setImage(Some(&image));
        }
        button.setImagePosition(NSCellImagePosition::ImageOnly);
        button.setTitle(&NSString::from_str(""));
        button.setToolTip(Some(&NSString::from_str("AI Usage")));

        // SAFETY: `NSFontWeightRegular` is an immutable AppKit constant linked from AppKit.
        let font =
            NSFont::monospacedDigitSystemFontOfSize_weight(12.0, unsafe { NSFontWeightRegular });
        button.setFont(Some(&font));

        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("AI Usage"));
        menu.setAutoenablesItems(false);

        let handler = TrayActionHandler::new(mtm, Arc::new(on_cmd), status_item.clone(), menu);

        button.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
        // SAFETY: `handler` is strongly owned by `MacTrayController` for the lifetime of the
        // `status_item`, `Drop` clears target/action before deallocation, and `onStatusBarClick:`
        // is declared on `TrayActionHandler` with matching ABI.
        unsafe {
            button.setTarget(Some(&handler));
            button.setAction(Some(sel!(onStatusBarClick:)));
        }

        let controller = Self {
            status_item,
            handler,
            last_snapshot: None,
        };
        let initial = TraySnapshot::default();
        controller.handler.rebuild_menu(mtm, &initial);
        Some(controller)
    }

    pub fn update(&mut self, snap: &TraySnapshot) {
        if self
            .last_snapshot
            .as_ref()
            .is_some_and(|prev| snapshots_equal(prev, snap))
        {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };

        self.last_snapshot = Some(snap.clone());

        if let Some(button) = self.status_item.button(mtm) {
            let title = format_tray_title(snap);
            button.setTitle(&NSString::from_str(&title));
            button.setImagePosition(if title.is_empty() {
                NSCellImagePosition::ImageOnly
            } else {
                NSCellImagePosition::ImageLeading
            });
            let tooltip = format_tray_tooltip(snap);
            button.setToolTip(Some(&NSString::from_str(&tooltip)));
        }

        self.handler.request_rebuild_menu(mtm, snap);
    }

    fn status_item_screen_geometry(
        &self,
        mtm: MainThreadMarker,
    ) -> Option<(NSRect, NSRect, NSRect)> {
        let button = self.status_item.button(mtm)?;
        let btn_window = button.window()?;
        let rect_in_win = button.convertRect_toView(button.bounds(), None);
        let btn_screen = btn_window.convertRectToScreen(rect_in_win);
        let screen = btn_window.screen().or_else(|| NSScreen::mainScreen(mtm))?;
        Some((btn_screen, screen.frame(), screen.visibleFrame()))
    }

    /// Positions the Rune menu bar popover panel centered directly underneath this status bar item.
    pub fn position_popover(&self, popover_wh: &rune::WindowHandle, fallback_width: f64) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let Some((btn_rect, screen_frame, visible_frame)) = self.status_item_screen_geometry(mtm)
        else {
            return;
        };
        let visible_top = visible_frame.origin.y + visible_frame.size.height;

        let _ = popover_wh.with_raw_handle(|raw| {
            let rune::raw_window_handle::RawWindowHandle::AppKit(handle) = raw.as_raw() else {
                return;
            };
            // SAFETY: We are on the AppKit main thread (`mtm` proven above) and `raw` borrows
            // the live `NSView` for the duration of this closure without retaining it past return.
            let view_ref: &NSView = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
            let Some(panel) = view_ref.window() else {
                return;
            };
            let current_w = panel.frame().size.width;
            let width = if current_w > 40.0 {
                current_w
            } else {
                fallback_width
            };
            let (x, top_y) = compute_popover_top_left(PopoverAnchorMetrics {
                button_x: btn_rect.origin.x,
                button_y: btn_rect.origin.y,
                button_width: btn_rect.size.width,
                screen_x: screen_frame.origin.x,
                screen_width: screen_frame.size.width,
                visible_top_y: visible_top,
                popover_width: width,
                edge_margin: 8.0,
                vertical_gap: 6.0,
            });
            panel.setFrameTopLeftPoint(NSPoint::new(x, top_y));
        });
    }

    /// Returns true if the current macOS pointer location is over this status bar item button.
    /// Used to avoid double-toggling when clicking the status bar icon dismisses an open popover.
    pub fn is_mouse_in_status_item(&self) -> bool {
        let Some(mtm) = MainThreadMarker::new() else {
            return false;
        };
        let Some((btn_rect, _, _)) = self.status_item_screen_geometry(mtm) else {
            return false;
        };
        let pt = NSEvent::mouseLocation();
        let pad = 4.0;
        pt.x >= btn_rect.origin.x - pad
            && pt.x <= btn_rect.origin.x + btn_rect.size.width + pad
            && pt.y >= btn_rect.origin.y - pad
            && pt.y <= btn_rect.origin.y + btn_rect.size.height + pad
    }

    pub fn apply_activation_policy(menu_bar_only: bool, dock_icon_png: &[u8]) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let desired = if menu_bar_only {
            NSApplicationActivationPolicy::Accessory
        } else {
            NSApplicationActivationPolicy::Regular
        };
        if app.activationPolicy() != desired {
            let _ = app.setActivationPolicy(desired);
        }
        if !menu_bar_only && !dock_icon_png.is_empty() {
            let _ = rune::set_app_icon(dock_icon_png);
        }
    }
}

impl Drop for MacTrayController {
    fn drop(&mut self) {
        if let Some(mtm) = MainThreadMarker::new() {
            if let Some(button) = self.status_item.button(mtm) {
                // SAFETY: Clearing target and action to `None` is always valid before teardown.
                unsafe {
                    button.setTarget(None);
                    button.setAction(None);
                }
            }
            self.handler.ivars().menu.borrow().removeAllItems();
            NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
        }
    }
}

fn load_template_icon() -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(TRAY_ICON_PNG);
    let image = NSImage::initWithData(NSImage::alloc(), &data)?;
    image.setSize(NSSize::new(18.0, 18.0));
    image.setTemplate(true);
    Some(image)
}

fn make_disabled_row(mtm: MainThreadMarker, title: &str) -> Retained<NSMenuItem> {
    // SAFETY: Passing `None` as selector creates a standard non-actionable `NSMenuItem`.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            None,
            &NSString::from_str(""),
        )
    };
    item.setEnabled(false);
    item
}

fn make_submenu_item(mtm: MainThreadMarker, title: &str, submenu: &NSMenu) -> Retained<NSMenuItem> {
    // SAFETY: Passing `None` as selector creates a standard submenu container item.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            None,
            &NSString::from_str(""),
        )
    };
    item.setEnabled(true);
    item.setSubmenu(Some(submenu));
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_action_tags_round_trip() {
        assert_eq!(
            command_from_tag(TAG_SHOW_WINDOW),
            Some(TrayCommand::ShowWindow)
        );
        assert_eq!(
            command_from_tag(TAG_HIDE_WINDOW),
            Some(TrayCommand::HideWindow)
        );
        assert_eq!(command_from_tag(TAG_REFRESH), Some(TrayCommand::Refresh));
        assert_eq!(command_from_tag(TAG_QUIT), Some(TrayCommand::Quit));
        assert_eq!(
            command_from_tag(TAG_METRIC_COST),
            Some(TrayCommand::SetMetric(UsageMetric::Cost))
        );
        assert_eq!(
            command_from_tag(TAG_METRIC_TOKENS),
            Some(TrayCommand::SetMetric(UsageMetric::Tokens))
        );
        for preset in MENU_WINDOW_PRESETS {
            assert_eq!(
                tag_for_window(preset).and_then(command_from_tag),
                Some(TrayCommand::SetWindow(preset))
            );
        }
        assert_eq!(tag_for_window(WindowPreset::Custom), None);
        for &mode in TrayDisplayMode::ALL {
            assert_eq!(
                command_from_tag(tag_for_display(mode)),
                Some(TrayCommand::SetTrayDisplay(mode))
            );
        }
        for &interval in AutoRefreshInterval::ALL {
            assert_eq!(
                command_from_tag(tag_for_auto_refresh(interval)),
                Some(TrayCommand::SetAutoRefresh(interval))
            );
        }
        assert_eq!(
            command_from_tag(TAG_MENU_BAR_ONLY_ON),
            Some(TrayCommand::SetMenuBarOnly(true))
        );
        assert_eq!(
            command_from_tag(TAG_MENU_BAR_ONLY_OFF),
            Some(TrayCommand::SetMenuBarOnly(false))
        );
        assert_eq!(command_from_tag(999), None);
    }

    #[test]
    fn menu_rebuild_gate_defers_while_tracking_and_coalesces_to_latest() {
        let mut gate = MenuRebuildGate::default();
        let snap1 = TraySnapshot {
            today_tokens: 100,
            ..Default::default()
        };
        let snap2 = TraySnapshot {
            today_tokens: 200,
            ..Default::default()
        };
        let snap3 = TraySnapshot {
            today_tokens: 300,
            ..Default::default()
        };

        assert!(gate.request_rebuild(&snap1));
        gate.begin_tracking();
        assert!(!gate.request_rebuild(&snap2));
        assert!(!gate.request_rebuild(&snap3));
        let flushed = gate.end_tracking().expect("latest snapshot should flush");
        assert_eq!(flushed.today_tokens, 300);
        assert!(gate.request_rebuild(&snap1));
    }
}
