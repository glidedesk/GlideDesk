#![allow(dead_code)]
// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Real Native Parity Implementations for Apps, Drive/Mount, Notifications, Terminal, Screen, Network, and Misc.

use std::path::PathBuf;
use std::process::Command;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::commands::push_state;
use crate::network::{NetworkManager, WireMessage};
use crate::state::AppState;

// ==========================================
// 1. APPS MANAGEMENT
// ==========================================

pub fn scan_installed_apps() -> Vec<String> {
    let mut apps = Vec::new();

    #[cfg(target_os = "macos")]
    {
        let dirs = ["/Applications", "/System/Applications"];
        for d in dirs {
            if let Ok(entries) = std::fs::read_dir(d) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() && path.extension().map_or(false, |ext| ext == "app") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            apps.push(stem.to_string());
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let dirs = [
            "C:\\Program Files",
            "C:\\Program Files (x86)",
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs",
        ];
        for d in dirs {
            if let Ok(entries) = std::fs::read_dir(d) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        apps.push(stem.to_string());
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/usr/share/applications") {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map_or(false, |ext| ext == "desktop") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        apps.push(stem.to_string());
                    }
                }
            }
        }
    }

    apps.sort();
    apps.dedup();
    apps
}

/// What the other computer's Apps page shows. The id is what `launch_app_here`
/// needs (a bundle or shortcut name, a `.desktop` id, an executable); the name is
/// what people read. On Linux the file name is not a name — `vim` is "Vim" and
/// `org.gnome.Nautilus` is "Files" — so the `Name=` line is read too.
pub fn scan_app_entries() -> Vec<crate::state::AppEntry> {
    #[cfg(target_os = "linux")]
    {
        let mut out: Vec<crate::state::AppEntry> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut dirs = vec![
            "/usr/share/applications".to_string(),
            "/usr/local/share/applications".to_string(),
        ];
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(format!("{}/.local/share/applications", home));
        }
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                    continue;
                }
                let id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                if id.is_empty() || !seen.insert(id.clone()) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else { continue };
                let mut name = String::new();
                let mut hidden = false;
                let mut in_main = false;
                let mut is_app = false;
                for line in text.lines() {
                    let line = line.trim();
                    if line.starts_with('[') {
                        in_main = line == "[Desktop Entry]";
                        continue;
                    }
                    if !in_main {
                        continue;
                    }
                    if let Some(v) = line.strip_prefix("Type=") {
                        is_app = v.trim() == "Application";
                    } else if let Some(v) = line.strip_prefix("Name=") {
                        if name.is_empty() {
                            name = v.trim().to_string();
                        }
                    } else if let Some(v) = line.strip_prefix("NoDisplay=") {
                        hidden = v.trim().eq_ignore_ascii_case("true");
                    }
                }
                if hidden || !is_app {
                    continue;
                }
                if name.is_empty() {
                    name = id.clone();
                }
                out.push(crate::state::AppEntry { id, name, icon: String::new() });
            }
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        return out;
    }
    #[cfg(not(target_os = "linux"))]
    {
        scan_installed_apps()
            .into_iter()
            .map(|name| crate::state::AppEntry {
                id: name.clone(),
                name,
                icon: String::new(),
            })
            .collect()
    }
}

/// Fill the Apps page with the *other* computer's apps. The card is titled with
/// the peer's name, so listing this computer's own programs there showed the wrong
/// thing; ask the peer instead and receive the answer as an `apps.list` packet.
#[tauri::command]
pub async fn list_apps(
    state: State<'_, AppState>,
    network: State<'_, NetworkManager>,
    app: AppHandle,
) -> Result<(), String> {
    let connected = state.inner.read().link.state == "connected";
    if !connected {
        let mut s = state.inner.write();
        s.apps.loading = false;
        s.apps.message = "Connect to the other computer to see its apps".to_string();
        drop(s);
        push_state(&app, &state);
        return Ok(());
    }
    log::info!("[Apps] Asking the other computer for its apps");
    {
        let mut s = state.inner.write();
        s.apps.loading = true;
        s.apps.message = String::new();
        // The old list belonged to this computer; don't show it under the peer's
        // name while the answer is on its way.
        s.apps.list.clear();
    }
    push_state(&app, &state);
    network.send_packet_sync(WireMessage {
        t: "apps.want".to_string(),
        v: Some(1),
        ..Default::default()
    });
    // A peer running an older version does not know `apps.want`, so nothing comes
    // back. Stop the spinner after a moment instead of leaving it turning forever.
    let inner = state.inner.clone();
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        let waiting = {
            let mut s = inner.write();
            if s.apps.loading {
                s.apps.loading = false;
                s.apps.message =
                    "The other computer did not answer; it may be an older version".to_string();
                true
            } else {
                false
            }
        };
        if waiting {
            let snap = inner.read().clone();
            let _ = app2.emit("state-change", &snap);
        }
    });
    Ok(())
}

/// Open an app on this computer. Called either by the peer's `apps.launch`
/// request or by `launch_app` when the app belongs to the computer being used.
pub fn launch_app_here(name: &str) -> Result<(), String> {
    log::info!("[Apps] Launching application: {}", name);
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .args(["-a", name])
            .spawn()
            .map_err(|e| format!("Failed to launch app '{}': {}", name, e))?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", name])
            .spawn()
            .map_err(|e| format!("Failed to launch app '{}': {}", name, e))?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("gtk-launch")
            .arg(name)
            .spawn()
            .map_err(|e| format!("Failed to launch app '{}': {}", name, e))?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err(format!("Launching app '{}' is not supported on this platform", name))
}

/// Open one of the other computer's apps. The Apps page lists what the other
/// computer has, so the click has to travel there; opening a same-named app here
/// would be a different program.
#[tauri::command]
pub fn launch_app(
    name: String,
    state: State<'_, AppState>,
    network: State<'_, NetworkManager>,
) -> Result<(), String> {
    if state.inner.read().link.state != "connected" {
        return Err("Connect to the other computer first".to_string());
    }
    log::info!("[Apps] Asking the other computer to open '{}'", name);
    network.send_packet_sync(WireMessage {
        t: "apps.launch".to_string(),
        v: Some(1),
        name: Some(name),
        ..Default::default()
    });
    Ok(())
}

#[tauri::command]
pub fn pin_app(name: String, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Apps] Pinning app: {}", name);
    {
        let mut s = state.inner.write();
        if !s.apps.pinned.contains(&name) {
            s.apps.pinned.push(name);
        }
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn set_mac_apps(partial: serde_json::Value, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Apps] set_mac_apps: {:?}", partial);
    {
        let mut s = state.inner.write();
        if let Some(on) = partial.get("on").and_then(|v| v.as_bool()) {
            s.mac_apps.on = on;
        }
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn set_pc_apps(partial: serde_json::Value, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Apps] set_pc_apps: {:?}", partial);
    {
        let mut s = state.inner.write();
        if let Some(allow) = partial.get("allow").and_then(|v| v.as_bool()) {
            s.pc_apps.allow = allow;
        }
    }
    push_state(&app, &state);
    Ok(())
}

// ==========================================
// 2. DRIVE / MOUNT
// ==========================================

#[tauri::command]
pub fn open_mac_drive() -> Result<(), String> {
    log::info!("[Drive] Opening shared drive in system file explorer");
    // When the other computer is sharing a folder, that is what "Open" means:
    // its page opens in the browser, with every file a link. There is no drive to
    // mount and nothing to install. Otherwise fall back to this computer's drives.
    if crate::sharefolder::open_peer_folder().is_ok() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("/Volumes")
            .spawn()
            .map_err(|e| format!("Failed to open /Volumes: {}", e))?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg("shell:MyComputerFolder")
            .spawn()
            .map_err(|e| format!("Failed to open explorer: {}", e))?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg("/media")
            .spawn()
            .map_err(|e| format!("Failed to open /media: {}", e))?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// Ask for a folder with the system's own picker. `None` means the person closed
/// it without choosing, which must leave the setting as it was.
fn pick_folder(app: &AppHandle, prompt: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        // Our own process shows the panel: an `osascript` sheet would be handed to
        // whichever app is frontmost, which cannot answer for us and leaves the
        // dialog open with a dead button.
        use tauri_plugin_dialog::DialogExt;
        // A sheet on our own window, for the same reason as the file picker: the
        // free-floating panel's browser is hosted elsewhere and goes dead on use.
        let mut dialog = app.dialog().file().set_title(prompt);
        if let Some(window) = app.get_webview_window("main") {
            dialog = dialog.set_parent(&window);
        }
        let picked = dialog.blocking_pick_folder()?;
        let p = picked.into_path().ok()?.to_string_lossy().to_string();
        return if p.is_empty() { None } else { Some(p.trim_end_matches('/').to_string()) };
    }
    #[cfg(target_os = "windows")]
    {
        let ps = format!(
            "[System.Reflection.Assembly]::LoadWithPartialName('System.windows.forms') | Out-Null; $d = New-Object System.Windows.Forms.FolderBrowserDialog; $d.Description = '{}'; if ($d.ShowDialog() -eq 'OK') {{ $d.SelectedPath }}",
            prompt.replace('\'', " ")
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return if p.is_empty() { None } else { Some(p) };
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("zenity")
            .args(["--file-selection", "--directory", "--title", prompt])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return if p.is_empty() { None } else { Some(p) };
    }
    #[allow(unreachable_code)]
    None
}

#[tauri::command]
pub fn open_received_folder(state: State<'_, AppState>) -> Result<(), String> {
    // Open the folder files actually land in, not one they might have moved past.
    let chosen = state.inner.read().files.received_folder.clone();
    let dir = crate::transport::transfer::effective_received_dir(&chosen);
    if !dir.exists() {
        std::fs::create_dir_all(&dir).ok();
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(&dir).spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer").arg(&dir).spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(&dir).spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// Run the folder picker without blocking the thread that pumps this app's windows.
///
/// The picker waits for a person, and doing that on the main thread freezes the
/// dialog it just opened: the click that should dismiss it cannot be delivered.
async fn pick_folder_in_background(app: &AppHandle, prompt: &str) -> Option<String> {
    let prompt = prompt.to_string();
    let picker = app.clone();
    tauri::async_runtime::spawn_blocking(move || pick_folder(&picker, &prompt))
        .await
        .ok()
        .flatten()
}

#[tauri::command]
pub async fn choose_received_folder(state: State<'_, AppState>, app: AppHandle) -> Result<String, String> {
    // Change… on the General page: where files sent to this computer are saved.
    //
    // The picker has to run off the main thread: it blocks until the person
    // chooses, and a main thread stuck in that wait cannot even deliver the
    // click that dismisses the dialog.
    let picked = match pick_folder_in_background(&app, "Choose where received files are saved").await {
        Some(p) => p,
        None => return Ok(state.inner.read().files.received_folder.clone()),
    };
    {
        let mut s = state.inner.write();
        s.files.received_folder = picked.clone();
        s.files.received = picked.clone();
    }
    // The receive pipeline lands files where the page says it will (`T008`).
    crate::phone::apply_receive_settings(&app, &state);
    push_state(&app, &state);
    {
        let files = state.inner.read().files.clone();
        crate::pairstore::save_files(&files);
    }
    Ok(picked)
}

#[tauri::command]
pub async fn choose_share_folder(state: State<'_, AppState>, app: AppHandle) -> Result<String, String> {
    // Choose… on the Files page: the folder this computer offers the other one.
    let picked = match pick_folder_in_background(&app, "Choose a folder to share with the other computer").await {
        Some(p) => p,
        None => return Ok(state.inner.read().files.path.clone()),
    };
    {
        let mut s = state.inner.write();
        s.files.path = picked.clone();
        s.files.smb.folder = picked.clone();
        s.files.share_on = true;
    }
    push_state(&app, &state);
    {
        let files = state.inner.read().files.clone();
        crate::pairstore::save_files(&files);
    }
    Ok(picked)
}

#[tauri::command]
pub fn reset_received_folder(state: State<'_, AppState>, app: AppHandle) -> Result<String, String> {
    let dir = crate::transport::transfer::default_download_dir();
    {
        let mut s = state.inner.write();
        s.files.received_folder = String::new();
        s.files.received = dir.to_string_lossy().to_string();
    }
    crate::phone::apply_receive_settings(&app, &state);
    push_state(&app, &state);
    {
        let files = state.inner.read().files.clone();
        crate::pairstore::save_files(&files);
    }
    Ok(dir.to_string_lossy().to_string())
}

#[tauri::command]
pub fn set_mount(partial: serde_json::Value, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Mount] set_mount: {:?}", partial);
    let on = partial.get("on").and_then(|v| v.as_bool());
    {
        let mut s = state.inner.write();
        if let Some(on) = on {
            s.mount.on = on;
        }
    }
    // Off means off: the switch is the whole tab's, and a drive that keeps answering after it was
    // switched off is the same silent disagreement the row used to have (`linux/ipc.js` stops the
    // drive on the same change).
    if on == Some(false) {
        if let Some(drive) = app.try_state::<std::sync::Arc<crate::phone::PhoneDrive>>() {
            let drive = drive.inner().clone();
            let st = state.inner().clone();
            let handle = app.clone();
            {
                // The row says the drive is being taken down, so a second press cannot start a
                // second take-down of the same volume and the page is not idle while it happens.
                let mut s = state.inner.write();
                if s.mount.mounted.is_empty() {
                    s.mount.busy = String::new();
                } else {
                    s.mount.busy = "unmounting".to_string();
                }
            }
            push_state(&app, &state);
            tauri::async_runtime::spawn(async move {
                log::info!("[Mount] Off: taking the drive down");
                crate::phone::unmount_drive(&drive, &st, &handle).await;
                push_state(&handle, &st);
            });
        } else {
            log::warn!("[Mount] Off, but no drive state is registered to take down");
        }
    }
    push_state(&app, &state);
    Ok(())
}

// ==========================================
// 3. NOTIFICATIONS
// ==========================================

#[tauri::command]
pub fn clear_notif_history(state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Notifs] Clearing notification history");
    {
        let mut s = state.inner.write();
        s.notifs.history.clear();
    }
    push_state(&app, &state);
    Ok(())
}

pub fn toggle_app_mute(muted: &mut Vec<String>, name: &str) -> bool {
    if let Some(pos) = muted.iter().position(|x| x.eq_ignore_ascii_case(name)) {
        muted.remove(pos);
        false
    } else {
        muted.push(name.to_string());
        true
    }
}

#[tauri::command]
pub fn mute_notif_app(
    app: Option<serde_json::Value>,
    app_name: Option<String>,
    muted: Option<bool>,
    state: State<'_, AppState>,
    app_handle: AppHandle,
) -> Result<(), String> {
    let name = app.as_ref()
        .and_then(|v| {
            if let Some(s) = v.as_str() {
                Some(s.to_string())
            } else if let Some(obj) = v.as_object() {
                obj.get("app").or_else(|| obj.get("appName")).and_then(|x| x.as_str()).map(|s| s.to_string())
            } else {
                None
            }
        })
        .or(app_name)
        .unwrap_or_default();

    if name.trim().is_empty() {
        return Err("App name cannot be empty".to_string());
    }

    log::info!("[Notifs] Setting mute state for app notifications: {}", name);
    {
        let mut s = state.inner.write();
        // The switch says which way it should end up (muted / not muted); without it, toggle.
        let is_muted = match muted {
            Some(want) => {
                let has = s.notifs.muted.iter().any(|x| x.eq_ignore_ascii_case(&name));
                if want && !has {
                    s.notifs.muted.push(name.clone());
                } else if !want && has {
                    s.notifs.muted.retain(|x| !x.eq_ignore_ascii_case(&name));
                }
                want
            }
            None => toggle_app_mute(&mut s.notifs.muted, &name),
        };
        log::info!("[Notifs] App '{}' is now {}", name, if is_muted { "muted" } else { "unmuted" });
    }
    push_state(&app_handle, &state);
    Ok(())
}

#[tauri::command]
pub fn open_notified_app(id: String) -> Result<(), String> {
    log::info!("[Notifs] Opening notified app: {}", id);
    launch_app_here(&id)
}

// ==========================================
// 5. REMOTE SCREEN / MONITOR
// ==========================================

#[tauri::command]
pub fn open_monitor(state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Monitor] Opening remote monitor / projection view");
    if app.get_webview_window("projection").is_none() {
        return Err("Projection window not found in application manifest".to_string());
    }
    // Placed beside the app and shaped like the other screen before it appears.
    crate::projection::show(&app, crate::projection::Kind::Computer);

    {
        // `stream.state` is derived from `watching` in `snapshot()`, so this is the one thing
        // to set: the window is up and we are watching.
        state.inner.write().stream.watching = true;
    }

    // When the other computer lets us start it, ask for the picture now; its answer
    // (screen.state) and the frames it sends arrive on the same session.
    let (allowed, mode) = {
        let s = state.inner.read();
        let remote = s.stream.remote.as_ref();
        (
            remote
                .and_then(|r| r.get("remote"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            remote
                .and_then(|r| r.get("mode"))
                .and_then(|v| v.as_str())
                .filter(|m| *m == "mirror" || *m == "extend")
                .unwrap_or("mirror")
                .to_string(),
        )
    };
    if allowed {
        if let Some(net) = app.try_state::<NetworkManager>() {
            net.send_packet_sync(WireMessage {
                t: "screen.ctl".to_string(),
                v: Some(1),
                on: Some(true),
                mode: Some(mode),
                ..Default::default()
            });
        }
    }
    push_state(&app, &state);
    Ok(())
}

/// Ask the other computer to stop sharing (when we may), and stop watching here.
pub(crate) fn stop_watching(state: &AppState, app: &AppHandle) {
    let (allowed, was_on) = {
        let s = state.inner.read();
        (
            s.stream
                .remote
                .as_ref()
                .and_then(|r| r.get("remote"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            s.stream.state == "on",
        )
    };
    state.inner.write().stream.watching = false;
    if allowed && was_on {
        if let Some(net) = app.try_state::<NetworkManager>() {
            net.send_packet_sync(WireMessage {
                t: "screen.ctl".to_string(),
                v: Some(1),
                on: Some(false),
                ..Default::default()
            });
        }
    }
    if let Some(win) = app.get_webview_window("projection") {
        let _ = win.hide();
    }
    push_state(app, state);
}

#[tauri::command]
pub fn remote_screen(
    share: Option<bool>,
    mode: Option<String>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[Monitor] remote_screen: share={:?}, mode={:?}", share, mode);
    if share == Some(false) {
        stop_watching(&state, &app);
        return Ok(());
    }
    open_monitor(state.clone(), app.clone())?;
    if let Some(m) = mode.filter(|m| m == "mirror" || m == "extend") {
        // This is the other computer's mode, so it is only reported to it; ours stays
        // as it is on the Share screen page.
        if let Some(net) = app.try_state::<NetworkManager>() {
            net.send_packet_sync(WireMessage {
                t: "screen.ctl".to_string(),
                v: Some(1),
                on: Some(true),
                mode: Some(m),
                ..Default::default()
            });
        }
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn set_remote(partial: serde_json::Value, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Monitor] set_remote: {:?}", partial);
    {
        let mut s = state.inner.write();
        // There is no `active` here: whether we are watching the other screen is `watching`,
        // which `open_monitor`/`stop_watching` own. This command only carries the Remote
        // page's own switches.
        if let Some(allow) = partial.get("allow").and_then(|v| v.as_bool()) {
            s.remote.allow = allow;
            if !allow {
                s.remote.using = false;
            }
            s.remote.why = String::new();
        }
        if let Some(pad) = partial.get("pad").and_then(|v| v.as_bool()) {
            s.remote.pad.on = pad;
            s.remote.pad.busy = String::new();
            s.remote.pad.live = pad && s.remote.pad.supported;
        }
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn set_pc_screen(mode: serde_json::Value, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    // The Share page sends one setting at a time, e.g. {"monitor": "display-0"} or
    // {"mbps": 30}. A bare string is still accepted as the mode, for older callers.
    log::info!("[Sharing] set_pc_screen: {}", mode);
    let mut wants_mode: Option<String> = None;
    {
        let mut s = state.inner.write();
        if let Some(obj) = mode.as_object() {
            if let Some(m) = obj.get("mode").and_then(|v| v.as_str()) {
                wants_mode = Some(m.to_string());
            }
            if let Some(m) = obj.get("monitor").and_then(|v| v.as_str()) {
                s.pc_screen.monitor = if m.is_empty() { None } else { Some(m.to_string()) };
            }
            if let Some(h) = obj
                .get("maxHeight")
                .or_else(|| obj.get("max_height"))
                .and_then(|v| v.as_u64())
            {
                if crate::streaming::validate_stream_max_height(h as u32).is_ok() {
                    s.pc_screen.max_height = h as u32;
                    s.stream.max_height = h as u32;
                }
            }
            if let Some(mbps) = obj.get("mbps").and_then(|v| v.as_u64()) {
                if crate::streaming::validate_bitrate(mbps as u32).is_ok() {
                    s.pc_screen.mbps = mbps as u32;
                    s.stream.bitrate_mbps = mbps as u32;
                }
            }
            if let Some(sound) = obj.get("sound").and_then(|v| v.as_bool()) {
                s.pc_screen.sound = sound;
                s.stream.audio = sound;
            }
            if let Some(input) = obj.get("input").and_then(|v| v.as_bool()) {
                s.pc_screen.input = input;
                s.stream.stream_input = input;
            }
            if let Some(remote) = obj.get("remote").and_then(|v| v.as_bool()) {
                s.pc_screen.remote = remote;
            }
            if let Some(size) = obj.get("extendSize").and_then(|v| v.as_str()) {
                s.pc_screen.extend_size = size.to_string();
                s.pc_screen.extend_px = match size {
                    "1920x1080" => (1920, 1080),
                    "3840x2160" => (3840, 2160),
                    _ => (2560, 1440),
                };
            }
        } else if let Some(m) = mode.as_str() {
            wants_mode = Some(m.to_string());
        }
    }
    match wants_mode.as_deref() {
        Some(m @ ("mirror" | "extend" | "off")) => {
            crate::streaming::apply_sharing(Some(m), m != "off", &state, &app);
        }
        _ => {
            // Only a detail changed: Picture settings go straight to the capture
            // engine, and the other computer is told so its page agrees with ours.
            if let Some(bridge) = app.try_state::<crate::media::NativeBridgeManager>() {
                let (h, mbps) = {
                    let s = state.inner.read();
                    (s.pc_screen.max_height, s.pc_screen.mbps)
                };
                bridge.screen_engine.set_settings(
                    crate::media::screen::CaptureSettings::from_choices(h, mbps),
                );
            }
            crate::streaming::announce_screen_state(&state, &app);
            push_state(&app, &state);
        }
    }
    Ok(())
}

#[tauri::command]
pub fn set_phone_remote(on: bool, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[Monitor] Setting phone remote mode: {}", on);
    {
        let mut s = state.inner.write();
        s.phone.settings.input = if on { "phone".to_string() } else { "adb".to_string() };
    }
    push_state(&app, &state);
    Ok(())
}

// ==========================================
// 6. NETWORK & FIREWALL
// ==========================================

/// What to report about the firewall: `(ok, message)`.
///
/// `active` is the system firewall being on, `verified` whether the platform could actually list the
/// rules, and `allowed` whether one of them lets GlideDesk through. A firewall that is on and could
/// not be inspected is **not** `ok`: the check this replaces answered `ok` for a machine nobody
/// could reach, because it only asked whether the firewall was on.
fn firewall_verdict(active: bool, verified: bool, allowed: bool) -> (bool, &'static str) {
    if !active {
        (true, "The firewall is off")
    } else if verified && allowed {
        (true, "The firewall is on and GlideDesk is allowed through")
    } else {
        (
            false,
            "The firewall is on and GlideDesk has no rule: add one, or this computer cannot be reached",
        )
    }
}

#[tauri::command]
pub fn check_firewall(state: State<'_, AppState>, app: AppHandle) -> Result<serde_json::Value, String> {
    log::info!("[Firewall] Checking system firewall configuration");
    let mut active = false;
    let mut status = String::new();
    // Whether a rule actually lets GlideDesk through. A firewall being on says nothing about
    // that, which is why the check used to report `ok` for a machine nobody could reach.
    let mut allowed = false;
    let mut verified = false;
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/libexec/ApplicationFirewall/socketfilterfw")
            .arg("--getglobalstate")
            .output();
        if let Ok(o) = out {
            let text = String::from_utf8_lossy(&o.stdout);
            active = text.contains("enabled");
            status = text.trim().to_string();
        }
        if let Ok(o) = Command::new("/usr/libexec/ApplicationFirewall/socketfilterfw")
            .arg("--listapps")
            .output()
        {
            let listed = String::from_utf8_lossy(&o.stdout);
            allowed = listed.contains("GlideDesk") || listed.contains("com.glidedesk.desktop");
            verified = true;
        }
    }
    #[cfg(target_os = "windows")]
    {
        let out = Command::new("netsh")
            .args(["advfirewall", "show", "currentprofile", "state"])
            .output();
        if let Ok(o) = out {
            let text = String::from_utf8_lossy(&o.stdout);
            active = text.contains("ON");
            status = text.trim().to_string();
        }
        if let Ok(o) = Command::new("netsh")
            .args(["advfirewall", "firewall", "show", "rule", "name=all", "dir=in"])
            .output()
        {
            let rules = String::from_utf8_lossy(&o.stdout);
            allowed = rules.contains("GlideDesk");
            verified = true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        status = "not inspected on this platform".to_string();
    }
    {
        let mut s = state.inner.write();
        s.firewall.checking = false;
        if cfg!(target_os = "linux") {
            // Nothing was inspected, so there is no problem to report either way.
            s.firewall.ok = true;
            s.firewall.message = "This platform's firewall was not inspected".to_string();
        } else {
            let (ok, message) = firewall_verdict(active, verified, allowed);
            s.firewall.ok = ok;
            s.firewall.message = message.to_string();
        }
        s.firewall.error = if s.firewall.ok {
            String::new()
        } else {
            s.firewall.message.clone()
        };
    }
    push_state(&app, &state);
    Ok(serde_json::json!({
        "active": active,
        "status": status
    }))
}

#[tauri::command]
pub fn fix_firewall() -> Result<(), String> {
    log::info!("[Firewall] Opening firewall settings for rule configuration");
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Firewall")
            .spawn()
            .map_err(|e| format!("Failed to open macOS firewall settings: {}", e))?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "windowsdefender:firewall"])
            .spawn()
            .map_err(|e| format!("Failed to open Windows firewall settings: {}", e))?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        // There is no portable rule API here: the distribution owns the firewall. Reporting
        // success told the page a rule had been added when nothing had changed.
        return Err(
            "GlideDesk does not drive this distribution's firewall. Allow the app's port with \
             firewalld or ufw."
                .to_string(),
        );
    }
    #[allow(unreachable_code)]
    Ok(())
}

pub fn execute_net_wifi(on: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let status = if on { "on" } else { "off" };
        let output = Command::new("networksetup")
            .args(["-setairportpower", "en0", status])
            .output()
            .map_err(|e| format!("networksetup execution failed: {}", e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Failed to set Wi-Fi power to {}: {}", status, stderr.trim()));
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let status = if on { "admin=enable" } else { "admin=disable" };
        let output = Command::new("netsh")
            .args(["interface", "set", "interface", "Wi-Fi", status])
            .output()
            .map_err(|e| format!("netsh execution failed: {}", e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Failed to configure Windows Wi-Fi: {}", stderr.trim()));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let status = if on { "on" } else { "off" };
        let output = Command::new("nmcli")
            .args(["radio", "wifi", status])
            .output()
            .map_err(|e| format!("nmcli execution failed: {}", e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Failed to toggle Wi-Fi radio via nmcli: {}", stderr.trim()));
        }
        Ok(())
    }
}

pub fn generate_launchagent_plist(exe_path: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.glidedesk.desktop</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>"#,
        exe_path
    )
}

pub fn is_startup_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let plist_path = PathBuf::from(home).join("Library/LaunchAgents/com.glidedesk.desktop.plist");
            return plist_path.exists();
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("reg")
            .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "GlideDesk"])
            .output();
        if let Ok(out) = output {
            return out.status.success();
        }
        false
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(home) = std::env::var("HOME") {
            let desktop_file = PathBuf::from(home).join(".config/autostart/glidedesk.desktop");
            return desktop_file.exists();
        }
        false
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    false
}

pub fn execute_set_startup(on: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").map_err(|e| format!("Cannot locate HOME environment: {}", e))?;
        let launch_agents = PathBuf::from(home).join("Library/LaunchAgents");
        std::fs::create_dir_all(&launch_agents).map_err(|e| e.to_string())?;
        let plist_path = launch_agents.join("com.glidedesk.desktop.plist");

        if on {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let plist_content = generate_launchagent_plist(&exe.to_string_lossy());
            std::fs::write(&plist_path, plist_content).map_err(|e| format!("Failed to write LaunchAgent plist: {}", e))?;
            // Intentionally avoid calling `launchctl load` when the app is already running:
            // with RunAtLoad=true, launchctl load executes the binary immediately, spawning a duplicate instance!
            // macOS launchd automatically discovers and executes LaunchAgents on user login.
        } else if plist_path.exists() {
            let _ = Command::new("launchctl").args(["unload", &plist_path.to_string_lossy()]).output();
            let _ = std::fs::remove_file(plist_path);
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_str = exe.to_string_lossy();
        if on {
            let formatted_path = format!("\"{}\"", exe_str);
            let output = Command::new("reg")
                .args(["add", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "GlideDesk", "/t", "REG_SZ", "/d", &formatted_path, "/f"])
                .output()
                .map_err(|e| format!("Failed to configure Windows Run registry: {}", e))?;
            if !output.status.success() {
                return Err("Failed to register Windows startup key".to_string());
            }
        } else {
            let output = Command::new("reg")
                .args(["delete", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "GlideDesk", "/f"])
                .output()
                .map_err(|e| format!("Failed to delete Windows Run registry: {}", e))?;
            if !output.status.success() {
                return Err("Failed to remove Windows startup key".to_string());
            }
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let home = std::env::var("HOME").map_err(|e| format!("Cannot locate HOME environment: {}", e))?;
        let autostart_dir = PathBuf::from(home).join(".config/autostart");
        let desktop_file = autostart_dir.join("glidedesk.desktop");
        if on {
            std::fs::create_dir_all(&autostart_dir).map_err(|e| e.to_string())?;
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let content = format!(
                "[Desktop Entry]\nType=Application\nName=GlideDesk\nExec={}\nHidden=false\nNoDisplay=false\nX-GNOME-Autostart-enabled=true\n",
                exe.to_string_lossy()
            );
            std::fs::write(desktop_file, content).map_err(|e| e.to_string())?;
        } else if desktop_file.exists() {
            let _ = std::fs::remove_file(desktop_file);
        }
        Ok(())
    }
}

pub fn parse_wifi_toggle(arg: &serde_json::Value) -> bool {
    if let Some(b) = arg.as_bool() {
        b
    } else if let Some(b) = arg.get("on").and_then(|v| v.as_bool()) {
        b
    } else if let Some(s) = arg.get("power").and_then(|v| v.as_str()) {
        s.eq_ignore_ascii_case("on")
    } else {
        true
    }
}

#[tauri::command]
pub fn net_wifi(arg: serde_json::Value) -> Result<(), String> {
    log::info!("[Network] net_wifi toggle: {:?}", arg);
    let on = parse_wifi_toggle(&arg);
    execute_net_wifi(on)
}

#[tauri::command]
pub fn net_location() -> Result<serde_json::Value, String> {
    log::info!("[Network] net_location requested");
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_LocationServices")
            .spawn();

        let out = Command::new("defaults")
            .args(["read", "/var/db/locationd/Library/Preferences/ByHost/com.apple.locationd.notbackedup", "LocationServicesEnabled"])
            .output();

        let enabled = match out {
            Ok(o) if o.status.success() => {
                let s = String::from_utf8_lossy(&o.stdout);
                s.trim() == "1"
            }
            _ => false,
        };

        if enabled {
            Ok(serde_json::json!({ "status": "authorized", "enabled": true }))
        } else {
            Err("Location Services disabled on host system. Please enable Location Services in System Settings to allow Wi-Fi SSID discovery.".to_string())
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "ms-settings:privacy-location"])
            .spawn();
        Ok(serde_json::json!({ "status": "prompted", "settings": "ms-settings:privacy-location" }))
    }
    #[cfg(target_os = "linux")]
    {
        Err("Location settings not applicable on Linux".to_string())
    }
}

#[tauri::command]
pub fn net_join_hotspot(ssid: String, key: String) -> Result<(), String> {
    log::info!("[Network] Joining hotspot: ssid={}", ssid);
    // One implementation, in transport/wifi.rs. The old macOS-only copy fell through to
    // `Ok(())` on Windows and Linux, so the page reported a join that never happened.
    crate::transport::wifi::join(&ssid, &key)
}

/// What this computer can do about a direct network (host / join), and where it is.
#[tauri::command]
pub fn wifi_caps() -> serde_json::Value {
    crate::transport::wifi::caps()
}

/// Start a small network of our own for the paired computer to join.
#[tauri::command]
pub async fn wifi_host_start() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(crate::transport::wifi::host_start)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn wifi_host_stop() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(crate::transport::wifi::host_stop)
        .await
        .map_err(|e| e.to_string())?
}

/// Join the other computer's network, then let discovery find it there.
#[tauri::command]
pub async fn wifi_join(ssid: String, key: String) -> Result<serde_json::Value, String> {
    let joined = tauri::async_runtime::spawn_blocking(move || {
        crate::transport::wifi::join(&ssid, &key)
    })
    .await
    .map_err(|e| e.to_string())?;
    joined?;
    Ok(crate::transport::wifi::state())
}

#[tauri::command]
pub async fn wifi_leave() -> Result<serde_json::Value, String> {
    let left = tauri::async_runtime::spawn_blocking(crate::transport::wifi::leave)
        .await
        .map_err(|e| e.to_string())?;
    if let Err(why) = left {
        log::warn!("[Wifi] Leaving the direct network did not finish: {}", why);
    }
    Ok(crate::transport::wifi::state())
}

// ------------------------------------------------------------------
// Bluetooth between computers (transport/bt.rs)
// ------------------------------------------------------------------

/// Where the app keeps its files, so the Bluetooth helper can be found beside it.
fn resource_dir(app: &AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager as _;
    app.path().resource_dir().ok()
}

/// What this computer can do over Bluetooth, and whether it is offering now.
#[tauri::command]
pub async fn bt_caps(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let dir = resource_dir(&app);
    let caps = tauri::async_runtime::spawn_blocking(move || crate::transport::bt::caps(dir.as_deref()))
        .await
        .map_err(|e| e.to_string())?;
    // The General page's Bluetooth line reads this; before it was only Windows
    // that ever answered, so a Mac said "Unknown" while it worked. "missing" is
    // this app's packaging, not the radio, so it stays "Unknown" and does not
    // claim the radio is broken.
    let radio = match caps.get("state").and_then(|s| s.as_str()) {
        Some("on") => Some("on"),
        Some("off") => Some("off"),
        Some("unsupported") => Some("unsupported"),
        _ => None,
    };
    if let Some(radio) = radio {
        let changed = {
            let mut s = state.inner.write();
            if s.net.radio == radio {
                false
            } else {
                s.net.radio = radio.to_string();
                true
            }
        };
        if changed {
            push_state(&app, &state);
        }
    }
    Ok(caps)
}

/// Offer a direct network over Bluetooth, so the other computer need not type it.
#[tauri::command]
pub async fn bt_offer(
    app: AppHandle,
    ssid: String,
    key: String,
    addr: String,
    port: u16,
    name: String,
) -> Result<serde_json::Value, String> {
    let dir = resource_dir(&app);
    tauri::async_runtime::spawn_blocking(move || {
        let offer = crate::transport::bt::DirectOffer::new(
            &name,
            &ssid,
            &key,
            &addr,
            if port == 0 { 47800 } else { port },
        );
        crate::transport::bt::offer(dir.as_deref(), &offer)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Stop offering over Bluetooth.
#[tauri::command]
pub async fn bt_stop() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(crate::transport::bt::stop)
        .await
        .map_err(|e| e.to_string())
}

/// Read a direct network from a nearby computer over Bluetooth.
#[tauri::command]
pub async fn bt_read(app: AppHandle, seconds: Option<u64>) -> Result<serde_json::Value, String> {
    let dir = resource_dir(&app);
    tauri::async_runtime::spawn_blocking(move || {
        crate::transport::bt::read(dir.as_deref(), seconds.unwrap_or(12))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Nearby devices that offer a direct network, for showing what was found.
#[tauri::command]
pub async fn bt_scan(app: AppHandle, seconds: Option<u64>) -> Result<serde_json::Value, String> {
    let dir = resource_dir(&app);
    tauri::async_runtime::spawn_blocking(move || {
        crate::transport::bt::scan(dir.as_deref(), seconds.unwrap_or(6))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn net_cancel(_app: AppHandle) -> Result<(), String> {
    log::info!("[Network] Cancelling pending network operation");
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("netsh").args(["wlan", "disconnect"]).output();
        let _ = output;
    }
    #[cfg(target_os = "linux")]
    {
        let output = Command::new("nmcli").args(["device", "disconnect"]).output();
        let _ = output;
    }
    Ok(())
}

// ==========================================
// 7. MISC & SYSTEM
// ==========================================

#[tauri::command]
pub fn open_bluetooth_settings() -> Result<(), String> {
    log::info!("[Bluetooth] Opening OS Bluetooth settings");
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("x-apple.systempreferences:com.apple.BluetoothSettings")
            .spawn()
            .map_err(|e| format!("Failed to open Bluetooth preferences: {}", e))?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "ms-settings:bluetooth"])
            .spawn()
            .map_err(|e| format!("Failed to open Bluetooth settings: {}", e))?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

#[tauri::command]
pub fn cancel_drop(_app: AppHandle) -> Result<(), String> {
    log::info!("[Files] File drop cancelled");
    Ok(())
}

#[tauri::command]
pub fn set_startup(on: bool, state: State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    log::info!("[System] Setting run at startup: {}", on);
    execute_set_startup(on)?;
    {
        let mut s = state.inner.write();
        s.startup = on;
    }
    push_state(&app, &state);
    Ok(())
}

pub fn get_settings_url(kind: &str) -> Option<&'static str> {
    match kind {
        "screen" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"),
        "accessibility" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"),
        "inputMonitoring" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"),
        "localNetwork" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork"),
        "fullDisk" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"),
        "bluetooth" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_Bluetooth"),
        "location" => Some("x-apple.systempreferences:com.apple.preference.security?Privacy_LocationServices"),
        "extensions" => Some("x-apple.systempreferences:com.apple.ExtensionsPreferences?Sharing"),
        _ => None,
    }
}

#[tauri::command]
pub fn allow_permission(kind: String) -> Result<(), String> {
    log::info!("[Permissions] allow_permission: {}", kind);
    #[cfg(target_os = "macos")]
    {
        if let Some(url) = get_settings_url(&kind) {
            Command::new("open")
                .arg(url)
                .spawn()
                .map_err(|e| format!("Failed to open Settings for '{}': {}", kind, e))?;
            Ok(())
        } else {
            Err(format!("Unsupported permission kind: '{}'", kind))
        }
    }
    #[cfg(target_os = "windows")]
    {
        let setting = match kind.as_str() {
            "screen" | "display" => "ms-settings:display",
            "bluetooth" => "ms-settings:bluetooth",
            "location" => "ms-settings:privacy-location",
            _ => "ms-settings:",
        };
        Command::new("cmd")
            .args(["/C", "start", setting])
            .spawn()
            .map_err(|e| format!("Failed to open Windows settings: {}", e))?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("gnome-control-center")
            .spawn()
            .map_err(|e| format!("Failed to open Linux control center: {}", e))?;
        Ok(())
    }
}

#[tauri::command]
pub fn allow_full_disk() -> Result<(), String> {
    log::info!("[Permissions] allow_full_disk requested");
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
            .spawn()
            .map_err(|e| format!("Failed to open Full Disk Access settings: {}", e))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("Full Disk Access permission is macOS-specific".to_string())
    }
}

#[tauri::command]
pub fn open_settings(kind: Option<String>) -> Result<(), String> {
    log::info!("[Settings] open_settings: {:?}", kind);
    #[cfg(target_os = "macos")]
    {
        let url = kind
            .as_deref()
            .and_then(get_settings_url)
            .unwrap_or("x-apple.systempreferences:com.apple.preference");
        Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("Failed to open settings: {}", e))?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "ms-settings:"])
            .spawn()
            .map_err(|e| format!("Failed to open Windows settings: {}", e))?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("gnome-control-center")
            .spawn()
            .map_err(|e| format!("Failed to open Linux settings: {}", e))?;
        Ok(())
    }
}

#[tauri::command]
pub fn relaunch(app: AppHandle) -> Result<(), String> {
    log::info!("[System] Relaunching application via Tauri runtime");
    app.restart();
}

#[cfg(test)]
mod tests;
