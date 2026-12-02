// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Tauri v2 + Rust: Full System Tray & Menu Bar Integration (full feature set)

use tauri::{
    image::Image,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager,
};
use crate::state::AppState;

pub fn setup_tray(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    // 1. Status header
    let status_i = MenuItem::with_id(app, "status", "GlideDesk: Ready", false, None::<&str>)?;

    // 2. Connect To Submenu
    let addr_i = MenuItem::with_id(app, "by_address", "Connect by Address…", true, None::<&str>)?;
    let look_i = MenuItem::with_id(app, "look_again", "Look Again", true, None::<&str>)?;
    let connect_menu = Submenu::with_items(app, "Connect To", true, &[&addr_i, &look_i])?;

    // 3. Quick Cursor Sharing toggle
    let cursor_sharing_i = CheckMenuItem::with_id(app, "cursor_sharing", "Cursor Sharing", true, true, None::<&str>)?;

    // 4. Mouse and Keyboard Submenu
    let share_kb_i = CheckMenuItem::with_id(app, "share_keyboard", "Share Keyboard", true, true, None::<&str>)?;
    let lock_cursor_i = CheckMenuItem::with_id(app, "lock_cursor", "Lock Cursor to Screen", true, false, None::<&str>)?;
    let sep_mk1 = PredefinedMenuItem::separator(app)?;
    let drive_other_i = CheckMenuItem::with_id(app, "drive_other", "Control Other Computer", true, true, None::<&str>)?;
    let be_driven_i = CheckMenuItem::with_id(app, "be_driven", "Allow Being Controlled", true, true, None::<&str>)?;
    let sep_mk2 = PredefinedMenuItem::separator(app)?;
    let show_popup_i = CheckMenuItem::with_id(app, "show_popup", "Show a Popup When Switching", true, true, None::<&str>)?;
    let mk_menu = Submenu::with_items(
        app,
        "Mouse and Keyboard",
        true,
        &[&share_kb_i, &lock_cursor_i, &sep_mk1, &drive_other_i, &be_driven_i, &sep_mk2, &show_popup_i],
    )?;

    // 5. Screen Submenu
    let share_screen_i = CheckMenuItem::with_id(app, "share_screen", "Share Screen", true, false, None::<&str>)?;
    let recv_screen_i = CheckMenuItem::with_id(app, "receive_screen", "Receive Screen", true, false, None::<&str>)?;
    let screen_menu = Submenu::with_items(app, "Screen", true, &[&share_screen_i, &recv_screen_i])?;

    // 6. Clipboard and Sound Submenu
    let share_clip_i = CheckMenuItem::with_id(app, "share_clipboard", "Share Clipboard", true, true, None::<&str>)?;
    let send_sound_i = CheckMenuItem::with_id(app, "send_sound", "Send Sound", true, true, None::<&str>)?;
    let clip_menu = Submenu::with_items(app, "Clipboard and Sound", true, &[&share_clip_i, &send_sound_i])?;

    // 7. Files Submenu
    let drag_files_i = CheckMenuItem::with_id(app, "drag_files", "Drag Files Across the Screen Edge", true, true, None::<&str>)?;
    let mount_files_i = CheckMenuItem::with_id(app, "mount_files", "Mount Shared Drives", true, false, None::<&str>)?;
    let files_menu = Submenu::with_items(app, "Files", true, &[&drag_files_i, &mount_files_i])?;

    // 8. General actions
    let sep_top = PredefinedMenuItem::separator(app)?;
    let sep_mid = PredefinedMenuItem::separator(app)?;
    let sep_bot = PredefinedMenuItem::separator(app)?;
    let show_i = MenuItem::with_id(app, "show", "Open GlideDesk…", true, None::<&str>)?;
    let updates_i = MenuItem::with_id(app, "check_updates", "Check for Updates…", true, None::<&str>)?;
    let logs_i = MenuItem::with_id(app, "open_logs", "Open Log Folder", true, None::<&str>)?;
    let quit_i = MenuItem::with_id(app, "quit", "Quit GlideDesk", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &status_i,
            &connect_menu,
            &sep_top,
            &cursor_sharing_i,
            &mk_menu,
            &screen_menu,
            &clip_menu,
            &files_menu,
            &sep_mid,
            &show_i,
            &updates_i,
            &logs_i,
            &sep_bot,
            &quit_i,
        ],
    )?;

    let tray_icon = if let Ok(rgba) = image::load_from_memory(include_bytes!("../../ui/assets/trayTemplate@2x.png"))
        .map(|img| img.to_rgba8())
    {
        let (w, h) = rgba.dimensions();
        Image::new_owned(rgba.into_raw(), w, h)
    } else {
        app.default_window_icon().unwrap().clone()
    };

    let _tray = TrayIconBuilder::new()
        .icon(tray_icon)
        .icon_as_template(true)
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                crate::platform::set_window_visible_policy(app, true);
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            "by_address" => {
                crate::platform::set_window_visible_policy(app, true);
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                    let _ = window.emit("go", "overview");
                }
            }
            "look_again" => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app_handle.state::<AppState>();
                    let network = app_handle.state::<crate::network::NetworkManager>();
                    let _ = crate::commands::refresh_found(state, network, app_handle.clone()).await;
                });
            }
            "cursor_sharing" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                // The tray is another writer of the same master switch: it goes through the same
                // function as `set_kvm`, or the page and the backend disagree about whether mouse
                // and keyboard sharing are on.
                let on = !full.kvm.linked;
                crate::state::apply_input_sharing(&mut full.kvm, on);
                // A switch that comes back on after every restart looks like it did nothing.
                crate::pairstore::save_kvm(&full.kvm);
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "share_keyboard" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.kvm.keyboard = !full.kvm.keyboard;
                crate::pairstore::save_kvm(&full.kvm);
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "lock_cursor" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.kvm.locked = !full.kvm.locked;
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "drive_other" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.kvm.drive_other = !full.kvm.drive_other;
                crate::pairstore::save_kvm(&full.kvm);
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "be_driven" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.kvm.be_driven = !full.kvm.be_driven;
                crate::pairstore::save_kvm(&full.kvm);
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "share_screen" => {
                // The tray is another control for the same switch, so it takes the same path as
                // the Share page instead of flipping a field of its own: `apply_sharing` starts
                // or stops the capture, tells the other computer, and pushes the new state.
                let state = app.state::<AppState>();
                let sharing = state.inner.read().pc_screen.mode != "off";
                crate::streaming::apply_sharing(None, !sharing, &state, app);
            }
            "receive_screen" => {
                // Likewise for watching: open the projection window and ask for the picture, or
                // stop watching and tell the other computer it may stop sending.
                let state = app.state::<AppState>();
                let watching = state.inner.read().stream.watching;
                if watching {
                    crate::parity::stop_watching(&state, app);
                } else if let Err(e) = crate::parity::open_monitor(state.clone(), app.clone()) {
                    log::warn!("[Tray] cannot open the screen window: {}", e);
                }
            }
            "share_clipboard" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.clipboard.share = !full.clipboard.share;
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "send_sound" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.audio.share = !full.audio.share;
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "drag_files" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.files.share_mac = !full.files.share_mac;
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "mount_files" => {
                let state = app.state::<AppState>();
                let mut full = state.inner.write();
                full.files.mount_mac = !full.files.mount_mac;
                drop(full);
                // `push_state` recomputes the derived fields a raw clone left stale.
                crate::commands::push_state(app, &state);
            }
            "check_updates" => {
                crate::platform::set_window_visible_policy(app, true);
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app_handle.state::<AppState>();
                    let _ = crate::commands::check_updates(state, app_handle.clone()).await;
                });
            }
            "open_logs" => {
                let dir = crate::applog::dir();
                let _ = std::fs::create_dir_all(&dir);
                #[cfg(target_os = "macos")]
                let _ = std::process::Command::new("open").arg(&dir).spawn();
                #[cfg(target_os = "windows")]
                let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                #[cfg(target_os = "linux")]
                let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
            }
            "quit" => {
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    Ok(())
}
