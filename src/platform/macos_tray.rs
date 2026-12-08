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

use super::{
    PopoverAnchorMetrics, TrayCommand, TraySnapshot, compute_popover_top_left,
    format_menu_summary_lines, format_tray_title, format_tray_tooltip, snapshots_equal,
};

static TRAY_ICON_PNG: &[u8] = include_bytes!("../../assets/tray-icon.png");

const TAG_SHOW_WINDOW: NSInteger = 1;
const TAG_HIDE_WINDOW: NSInteger = 2;
const TAG_REFRESH: NSInteger = 3;
const TAG_QUIT: NSInteger = 4;
const TAG_SETTINGS: NSInteger = 5;

fn command_from_tag(tag: NSInteger) -> Option<TrayCommand> {
    match tag {
        TAG_SHOW_WINDOW => Some(TrayCommand::ShowWindow),
        TAG_HIDE_WINDOW => Some(TrayCommand::HideWindow),
        TAG_REFRESH => Some(TrayCommand::Refresh),
        TAG_QUIT => Some(TrayCommand::Quit),
        TAG_SETTINGS => Some(TrayCommand::OpenSettings),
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

        if snap.window_visible {
            menu.addItem(&self.make_action_item(mtm, "Hide AI Usage", "", TAG_HIDE_WINDOW, false));
        } else {
            menu.addItem(&self.make_action_item(
                mtm,
                "Open AI Usage",
                "o",
                TAG_SHOW_WINDOW,
                false,
            ));
        }
        menu.addItem(&self.make_action_item(mtm, "Refresh Usage", "r", TAG_REFRESH, false));
        menu.addItem(&self.make_action_item(mtm, "Settings…", ",", TAG_SETTINGS, false));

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
        assert_eq!(
            command_from_tag(TAG_SETTINGS),
            Some(TrayCommand::OpenSettings)
        );
        assert_eq!(command_from_tag(TAG_QUIT), Some(TrayCommand::Quit));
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
