#![deny(unsafe_code)]
// A release build on Windows opens no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};

use rune::{App, AppSpec, Chrome, RunOptions, WindowHandle, WindowOptions, WindowSpec};

use ai_usage::APP_ICON_PNG;
use ai_usage::platform::TrayCommand;
use ai_usage::ui;
use ai_usage::ui::UsageApp;
use ai_usage::ui::popover::{POPOVER_INITIAL_HEIGHT, POPOVER_WIDTH, PopoverState};
use ai_usage::ui::settings_dialog::{SETTINGS_HEIGHT, SETTINGS_WIDTH, SettingsWindowState};
use ai_usage::usage::settings::AppSettings;

fn split_cli_args() -> (bool, Vec<String>) {
    let mut start_in_tray = false;
    let mut rune_args = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--tray" || arg == "--menu-bar" {
            start_in_tray = true;
        } else {
            rune_args.push(arg);
        }
    }
    (start_in_tray, rune_args)
}

fn main() {
    let (start_in_tray, rune_args) = split_cli_args();
    let headless = rune::tooling::is_headless();

    let startup_settings = if headless {
        AppSettings::default()
    } else {
        AppSettings::load()
    };

    let start_windowless = !headless && start_in_tray;
    let start_accessory = !headless && (start_in_tray || startup_settings.menu_bar_only);

    if !headless && !start_accessory {
        let _ = rune::set_app_icon(APP_ICON_PNG);
    }

    rune::run_windows_with_args(
        RunOptions {
            accessory: start_accessory,
        },
        rune_args,
        move |displays| {
            let display_rects: Vec<((i32, i32), (u32, u32))> =
                displays.iter().map(|d| (d.position, d.size)).collect();

            let clamped_placement = if headless {
                None
            } else {
                startup_settings
                    .window_placement
                    .and_then(|p| p.clamp_to_displays(&display_rects))
            };

            let initial_logical_size = clamped_placement
                .map(|p| p.logical_size())
                .unwrap_or((1320.0, 920.0));

            let spec = AppSpec {
                min_size: Some((840.0, 580.0)),
                scenes: ui::scenes(),
                setup: Some(UsageApp::setup),
                poll: Some(UsageApp::poll),
                on_key: Some(UsageApp::on_key),
                ..AppSpec::new("AI Usage", initial_logical_size, UsageApp::new, ui::view)
            };

            let window_options = WindowOptions {
                resizable: true,
                position: clamped_placement.map(|p| (p.x, p.y)),
                physical_size: clamped_placement.map(|p| (p.width, p.height)),
                ..WindowOptions::default()
            };

            let mut app = App::new(spec)
                .titlebar(rune::Titlebar::new(52.0))
                .window_options(window_options);

            if clamped_placement.is_some_and(|p| p.maximized) {
                app = app.maximized(true);
            }

            let app_handle = app.handle();
            let window_handle_slot: Arc<Mutex<Option<WindowHandle>>> = Arc::new(Mutex::new(None));

            // Secondary Menu Bar Popover window (non-activating macOS NSPanel with continuous
            // rounded corners, native shadow, and frosted system popover material).
            let popover_spec = AppSpec {
                min_size: Some((POPOVER_WIDTH, 240.0)),
                scenes: ui::popover::popover_scenes(),
                setup: Some(PopoverState::setup),
                poll: Some(PopoverState::poll),
                on_key: Some(PopoverState::on_key),
                ..AppSpec::new(
                    "AI Usage Summary",
                    (POPOVER_WIDTH, POPOVER_INITIAL_HEIGHT),
                    PopoverState::new,
                    ui::popover::popover_view,
                )
            };
            let popover_options = WindowOptions::launcher_panel().macos(|native| {
                native
                    .corner_radius(16.0)
                    .shadow(true)
                    // NSStatusWindowLevel (25): floats cleanly below the menu bar over all apps
                    .level(25)
            });
            let mut popover_win = WindowSpec::new("popover", popover_spec)
                .configured_options(popover_options)
                .srgb_blend(true)
                .fit_content_height()
                .on_focus(PopoverState::on_focus);

            if !headless {
                let cmd_handle = app_handle.clone();
                let on_cmd = Arc::new(move |cmd: TrayCommand| {
                    cmd_handle.update(move |s: &mut UsageApp, tx| {
                        s.handle_tray_command(cmd, tx);
                    });
                });
                let blur_handle = app_handle.clone();
                let on_blur = Arc::new(move || {
                    blur_handle.update(|s: &mut UsageApp, _tx| {
                        s.on_popover_blurred();
                    });
                });
                popover_win =
                    popover_win.state(PopoverState::with_callbacks(Some(on_cmd), Some(on_blur)));
            }

            let (popover_app_handle, popover_window_handle) = app.window(popover_win);

            // Dedicated native macOS Settings window (⌘,), independent of the main window so
            // preferences can be opened even when the main window is hidden or menu-bar-only.
            let settings_spec = AppSpec {
                min_size: Some((SETTINGS_WIDTH, 420.0)),
                scenes: ui::settings_dialog::settings_scenes(),
                on_key: Some(SettingsWindowState::on_key),
                ..AppSpec::new(
                    "Settings",
                    (SETTINGS_WIDTH, SETTINGS_HEIGHT),
                    SettingsWindowState::new,
                    ui::settings_dialog::settings_view,
                )
            };
            let settings_options = WindowOptions {
                resizable: false,
                ..WindowOptions::default()
            };
            let mut settings_win = WindowSpec::new("settings", settings_spec)
                .chrome(Chrome {
                    full_size_content: true,
                    traffic_lights: Some((16.0, 15.0)),
                    drag_regions: true,
                })
                .on_close(|s: &mut SettingsWindowState, _tx| {
                    s.notify_closed();
                })
                .configured_options(settings_options.into());

            if !headless {
                let settings_cmd_handle = app_handle.clone();
                let on_settings_cmd = Arc::new(move |cmd: TrayCommand| {
                    settings_cmd_handle.update(move |s: &mut UsageApp, tx| {
                        s.handle_tray_command(cmd, tx);
                    });
                });
                settings_win =
                    settings_win.state(SettingsWindowState::with_callback(Some(on_settings_cmd)));
            }
            let (settings_app_handle, settings_window_handle) = app.window(settings_win);

            let init_settings = startup_settings;
            let init_app_handle = (!headless).then(|| app_handle.clone());
            let init_window_slot = window_handle_slot.clone();
            let init_popover = (!headless).then_some((popover_app_handle, popover_window_handle));
            let init_settings_win =
                (!headless).then_some((settings_app_handle, settings_window_handle));
            let init_visible = !start_windowless;

            app = app.init(move || {
                UsageApp::with_runtime(
                    init_settings,
                    init_app_handle,
                    init_window_slot,
                    init_popover,
                    init_settings_win,
                    init_visible,
                )
            });

            if let Ok(shortcut) = "mod+comma".parse::<rune::Shortcut>() {
                app = app.menu_item(
                    rune::MenuItem::new("Settings…", |s: &mut UsageApp, _tx: &mut rune::Tx| {
                        s.open_settings();
                    })
                    .id("app-settings")
                    .key_equivalent(shortcut),
                );
            }

            if !headless {
                let on_win_slot = window_handle_slot;
                let on_win_handle = app_handle;
                app = app
                    .keep_running()
                    .standard_menus()
                    .on_window(move |wh: &WindowHandle| {
                        if let Ok(mut guard) = on_win_slot.lock() {
                            *guard = Some(wh.clone());
                        }
                        on_win_handle.update(|s: &mut UsageApp, _tx| {
                            s.set_window_visible(true);
                        });
                    })
                    .on_close(|s: &mut UsageApp, _tx| {
                        s.persist_window_placement();
                        s.set_window_visible(false);
                    })
                    .on_quit(|s: &mut UsageApp, _tx| {
                        s.persist_window_placement();
                    })
                    .on_focus(|s: &mut UsageApp, focused: bool, _tx| {
                        if focused {
                            s.set_window_visible(true);
                        } else {
                            s.persist_window_placement();
                        }
                    })
                    .on_reopen(|s: &mut UsageApp, _has_visible: bool, _tx| {
                        s.set_window_visible(true);
                        if s.settings.menu_bar_only {
                            if let Some(ref handle) = s.app_handle {
                                handle.open();
                            }
                            return true;
                        }
                        false
                    });

                if start_windowless {
                    app = app.windowless();
                }
                if start_accessory {
                    app = app.accessory();
                }
            }

            [WindowSpec::from_app("main", app)]
        },
    );
}
