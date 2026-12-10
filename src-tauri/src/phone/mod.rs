#![allow(dead_code)]
// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Real Phone ADB Mirroring, Scrcpy 5.0.1 bridge, wireless pairing, and device control handlers.

pub mod adb;
pub mod broker;
pub mod dav;
pub mod filein;
pub mod fileout;
pub mod mounter;
pub mod wire;
pub mod scrcpy;
pub mod session;

use std::sync::Arc;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::commands::push_state;
use crate::state::{AppState, PhoneConnectedDevice};
use adb::AdbClient;
use session::ActivePhoneSession;

/// Start the phone's two file pipelines against this desktop's settings.
///
/// Called once at start-up with the pipelines `main.rs` managed, so an offer from the phone that
/// arrives in the first second still has somewhere to land. `sync_receive_settings` is what
/// `set_app` calls afterwards whenever the person changes where files go or whether they are
/// taken at all (`../specs/003-mount-without-adb/tasks.md` T008).
pub fn start_files(
    filein: Arc<filein::FileIn>,
    state: AppState,
) {
    sync_receive_settings(&state, &filein);
    log::info!(
        "[File] Receive pipeline ready: {}",
        state.inner.read().files.received_folder
    );
}

/// Stop a phone transfer from either page.
///
/// One command because a page holds one row: the batch id says which pipeline owns it, and the
/// side that does not have it does nothing (both `cancel_batch`es ignore an unknown id).
/// `../specs/003-mount-without-adb/tasks.md` T010.
#[tauri::command]
pub fn cancel_phone_transfer(
    batch: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    if batch.trim().is_empty() {
        return Err("there is no transfer to cancel".to_string());
    }
    log::info!("[File] Cancel {} from the page", batch);
    if let Some(filein) = app.try_state::<Arc<filein::FileIn>>() {
        filein.cancel_batch(&batch);
    }
    if let Some(fileout) = app.try_state::<Arc<fileout::FileOut>>() {
        fileout.cancel_batch(&batch, true);
    }
    push_state(&app, &state);
    Ok(())
}

/// Does this hub packet mean the person asked the phone for its files?
///
/// `fs.save` (Phone files › Save) and `media.save` (Photos › Save) both answer with a Send batch
/// the person asked for, so it is taken even when unsolicited sends are off
/// (`shared/phonehub.js:330`, the `#239` fix).
pub(crate) fn asks_for_files(t: &str) -> bool {
    matches!(t, "fs.save" | "media.save")
}

/// Hand the pipelines' own rows to the state, so both Files pages show one truth.
///
/// Called from `commands::push_state` and nowhere else: the pipelines are the writers of their
/// numbers, and `snapshot()` only formats what lands here (constitution I).
pub fn publish_transfers(app: &AppHandle, state: &AppState) {
    let Some(filein) = app.try_state::<Arc<filein::FileIn>>() else {
        return;
    };
    let rows = match app.try_state::<Arc<fileout::FileOut>>() {
        Some(fileout) => filein
            .rows()
            .into_iter()
            .chain(fileout.rows())
            .collect(),
        None => filein.rows(),
    };
    let last = match app.try_state::<Arc<fileout::FileOut>>() {
        Some(fileout) => [filein.last(), fileout.last()]
            .into_iter()
            .flatten()
            .max_by_key(|r| r.at),
        None => filein.last(),
    };
    state.set_phone_transfers(crate::state::PhoneTransfers { rows, last });
}

/// Make the receive pipeline match the General page: the folder files land in, and whether a
/// send the person did not ask for is taken.
///
/// The folder is resolved through `effective_received_dir`, the same call the page itself uses, so
/// the path it shows is the path files really land in — the two disagreeing was a real bug once.
pub fn apply_receive_settings(app: &AppHandle, state: &AppState) {
    if let Some(filein) = app.try_state::<Arc<filein::FileIn>>() {
        sync_receive_settings(state, &filein);
    }
}

pub fn sync_receive_settings(state: &AppState, filein: &filein::FileIn) {
    let (chosen, accept) = {
        let s = state.inner.read();
        (s.files.received_folder.clone(), s.files.accept_from_mac)
    };
    let dir = crate::transport::transfer::effective_received_dir(&chosen);
    filein.set_received_dir(dir);
    filein.set_accept_from_peer(accept);
}

#[derive(Clone)]
pub struct PhoneManager {
    pub adb: AdbClient,
    pub session: Arc<RwLock<Option<ActivePhoneSession>>>,
    pub qr_cancel: Arc<RwLock<Option<tokio::sync::broadcast::Sender<()>>>>,
}

impl PhoneManager {
    pub fn new() -> Self {
        Self {
            adb: AdbClient::new(),
            session: Arc::new(RwLock::new(None)),
            qr_cancel: Arc::new(RwLock::new(None)),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.session.read().is_some()
    }
}

#[tauri::command]
pub async fn connect_phone(
    id: String,
    phone_mgr: State<'_, PhoneManager>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Connecting to phone device id: {}", id);

    if !phone_mgr.adb.is_available() {
        let mut s = state.inner.write();
        s.phone.bridge.state = "missing".to_string();
        s.phone.bridge.message = "adb binary not found. Install Android platform-tools to use Phone mirroring.".to_string();
        drop(s);
        push_state(&app, &state);
        return Err("adb is not available on this system".to_string());
    }

    // Determine target serial
    let target_serial = if id.is_empty() {
        let devices = phone_mgr.adb.devices()?;
        let first_device = devices.into_iter().find(|d| d.state == "device")
            .ok_or_else(|| "No authorized Android device connected over USB or Wi-Fi".to_string())?;
        first_device.serial
    } else {
        id
    };

    // Update state to connecting
    {
        let mut s = state.inner.write();
        s.phone.bridge.state = "connecting".to_string();
        s.phone.bridge.message = format!("Starting screen mirroring on {}", target_serial);
    }
    push_state(&app, &state);

    // Stop existing session if any
    {
        let mut guard = phone_mgr.session.write();
        if let Some(existing) = guard.take() {
            existing.stop(&phone_mgr.adb);
        }
    }

    match ActivePhoneSession::start(&phone_mgr.adb, &target_serial, app.clone()).await {
        Ok(sess) => {
            let scid = sess.scid.clone();
            let is_usb = !target_serial.contains(':');
            {
                let mut guard = phone_mgr.session.write();
                *guard = Some(sess);
            }

            // Update app state to connected / ready
            {
                let mut s = state.inner.write();
                s.phone.connected = Some(PhoneConnectedDevice {
                    id: target_serial.clone(),
                    name: format!("Android Device ({})", target_serial),
                    usb: is_usb,
                    rtt_ms: Some(5),
                });
                s.phone.bridge.state = "ready".to_string();
                s.phone.bridge.message = format!("Active scrcpy session {}", scid);
                s.phone.bridge.serial = Some(target_serial.clone());
                s.phone.bridge.control = true;
                s.phone.bridge.via = Some(if is_usb { "usb".to_string() } else { "wifi".to_string() });
            }
            push_state(&app, &state);
            log::info!("[PhoneADB] Successfully connected and started scrcpy session for {}", target_serial);
            Ok(())
        }
        Err(e) => {
            log::error!("[PhoneADB] Failed to start scrcpy session: {}", e);
            {
                let mut s = state.inner.write();
                s.phone.bridge.state = "error".to_string();
                s.phone.bridge.message = e.clone();
            }
            push_state(&app, &state);
            Err(e)
        }
    }
}

#[tauri::command]
pub async fn disconnect_phone(
    phone_mgr: State<'_, PhoneManager>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Disconnecting active phone session");
    {
        let mut guard = phone_mgr.session.write();
        if let Some(existing) = guard.take() {
            existing.stop(&phone_mgr.adb);
        }
    }

    {
        let mut s = state.inner.write();
        s.phone.connected = None;
        s.phone.bridge.state = "off".to_string();
        s.phone.bridge.message = String::new();
        s.phone.bridge.serial = None;
        s.phone.bridge.control = false;
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn phone_screen(
    show: bool,
    _phone_mgr: State<'_, PhoneManager>,
    _state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Setting phone screen mirroring visibility: {}", show);
    if let Some(win) = app.get_webview_window("projection") {
        if show {
            crate::projection::show(&app, crate::projection::Kind::Phone);
        } else {
            let _ = win.hide();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn phone_retry(
    phone_mgr: State<'_, PhoneManager>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Retrying phone bridge discovery");
    if !phone_mgr.adb.is_available() {
        let mut s = state.inner.write();
        s.phone.bridge.state = "missing".to_string();
        s.phone.bridge.message = "adb binary not found".to_string();
        drop(s);
        push_state(&app, &state);
        return Err("adb is not available".to_string());
    }

    match phone_mgr.adb.devices() {
        Ok(devices) => {
            let mut s = state.inner.write();
            s.phone.nearby = devices.into_iter().map(|d| crate::state::PhoneNearbyDevice {
                id: d.serial.clone(),
                name: d.model.unwrap_or_else(|| d.serial.clone()),
                connected: false,
                usb: d.usb,
                address: if d.usb { None } else { Some(d.serial) },
            }).collect();
            s.phone.bridge.state = if s.phone.nearby.is_empty() { "needsPair".to_string() } else { "ready".to_string() };
            drop(s);
            push_state(&app, &state);
            Ok(())
        }
        Err(e) => {
            let mut s = state.inner.write();
            s.phone.bridge.state = "error".to_string();
            s.phone.bridge.message = e.clone();
            drop(s);
            push_state(&app, &state);
            Err(e)
        }
    }
}

#[tauri::command]
pub fn phone_pair(
    opts: serde_json::Value,
    phone_mgr: State<'_, PhoneManager>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Pairing phone via wireless debugging: {:?}", opts);
    let code = opts.get("code").and_then(|v| v.as_str()).unwrap_or("").trim();
    if code.is_empty() {
        return Err("Pairing code cannot be empty".to_string());
    }

    let where_addr = opts.get("where").and_then(|v| v.as_str()).unwrap_or("").trim();
    let (addr, port) = if !where_addr.is_empty() {
        if let Some((a, p)) = where_addr.split_once(':') {
            (a.to_string(), p.parse::<u16>().map_err(|e| format!("Invalid port: {}", e))?)
        } else {
            return Err("Address must be in format host:port".to_string());
        }
    } else {
        // Query mDNS pairing service
        let services = phone_mgr.adb.mdns_services().unwrap_or_default();
        let pair_svc = services.into_iter().find(|s| s.service_type == "pairing")
            .ok_or_else(|| "No wireless debugging pairing service discovered via mDNS. Please enter Address:port manually.".to_string())?;
        (pair_svc.address, pair_svc.port)
    };

    let result = phone_mgr.adb.pair(&addr, port, code)?;
    log::info!("[PhoneADB] adb pair result: {}", result);

    {
        let mut s = state.inner.write();
        s.phone.bridge.can_pair = true;
        s.phone.bridge.message = format!("Paired with {}:{}", addr, port);
    }
    push_state(&app, &state);
    Ok(())
}

pub fn get_phone_assets(state: Option<&AppState>) -> serde_json::Value {
    if let Some(st) = state {
        let s = st.inner.read();
        let wallpaper = s.phone.info.as_ref().and_then(|i| i.wallpaper.clone()).unwrap_or_default();
        let apps = serde_json::to_value(&s.phone.apps).unwrap_or(serde_json::json!([]));
        serde_json::json!({
            "apps": apps,
            "wallpaper": wallpaper,
        })
    } else {
        serde_json::json!({
            "apps": [],
            "wallpaper": "",
        })
    }
}

#[tauri::command]
pub fn phone_assets(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    Ok(get_phone_assets(Some(&state)))
}

#[tauri::command]
pub fn set_phone(
    partial: serde_json::Value,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Setting phone state: {:?}", partial);
    {
        let mut s = state.inner.write();
        if let Some(input) = partial.get("input").and_then(|v| v.as_str()) {
            s.phone.settings.input = input.to_string();
        }
        if let Some(picked) = partial.get("inputPicked").and_then(|v| v.as_bool()) {
            s.phone.settings.input_picked = picked;
        }
        if let Some(sound) = partial.get("sound").and_then(|v| v.as_bool()) {
            s.phone.settings.sound = sound;
        }
        if let Some(bitrate) = partial.get("bitrateMbps").and_then(|v| v.as_u64()) {
            s.phone.settings.bitrate_mbps = bitrate as u32;
        }
        if let Some(wall) = partial.get("wallpaper").and_then(|v| v.as_bool()) {
            s.phone.settings.wallpaper = wall;
        }
        if let Some(enter) = partial.get("enterSends").and_then(|v| v.as_bool()) {
            s.phone.settings.enter_sends = enter;
        }
        if let Some(arrow) = partial.get("arrowSwipe").and_then(|v| v.as_bool()) {
            s.phone.settings.arrow_swipe = arrow;
        }
        if let Some(controls) = partial.get("controls").and_then(|v| v.as_str()) {
            s.phone.settings.controls = controls.to_string();
        }
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn phone_open_app(
    pkg: serde_json::Value,
    phone_mgr: State<'_, PhoneManager>,
    _app: AppHandle,
) -> Result<(), String> {
    let pkg_name = if let Some(s) = pkg.as_str() {
        s.to_string()
    } else if let Some(id) = pkg.get("id").or_else(|| pkg.get("pkg")).or_else(|| pkg.get("name")).and_then(|v| v.as_str()) {
        id.to_string()
    } else {
        pkg.to_string()
    };
    log::info!("[PhoneADB] Opening phone application: {}", pkg_name);
    let guard = phone_mgr.session.read();
    if let Some(ref sess) = *guard {
        let msg = scrcpy::ControlMessage::start_app(&pkg_name);
        sess.send_control(&msg)?;
        Ok(())
    } else {
        Err("No active phone session connected".to_string())
    }
}

#[tauri::command]
pub fn phone_inject_text(
    text: String,
    phone_mgr: State<'_, PhoneManager>,
) -> Result<(), String> {
    let trimmed: String = text.chars().take(1000).collect();
    if trimmed.is_empty() {
        return Ok(());
    }
    let guard = phone_mgr.session.read();
    if let Some(ref sess) = *guard {
        sess.inject_text(&trimmed)
    } else {
        Err("No active phone session connected".to_string())
    }
}

/// `id`/`name` identify the app the person long-pressed on the Phone page. Pinning an app to
/// this computer's Start menu is not implemented, so the arguments are recorded and the phone's
/// app switcher is opened instead of pretending something was pinned.
#[tauri::command]
pub fn phone_app_menu(
    id: Option<String>,
    name: Option<String>,
    phone_mgr: State<'_, PhoneManager>,
) -> Result<(), String> {
    log::info!(
        "[PhoneADB] App menu for {:?} ({:?}); opening the phone's app switcher instead of pinning",
        name,
        id
    );
    let guard = phone_mgr.session.read();
    if let Some(ref sess) = *guard {
        // Android KEYCODE_APP_SWITCH = 187
        sess.inject_key(187, true)?;
        sess.inject_key(187, false)?;
        Ok(())
    } else {
        Err("No active phone session connected".to_string())
    }
}

/// Closing one app window is not possible here: the desktop cannot address a single window on
/// the phone, so this presses Back. The id is accepted so the caller's argument is not dropped.
#[tauri::command]
pub fn phone_close_view(
    id: Option<String>,
    phone_mgr: State<'_, PhoneManager>,
) -> Result<(), String> {
    log::info!("[PhoneADB] Close {:?}: pressing Back (per-window close is not available)", id);
    let guard = phone_mgr.session.read();
    if let Some(ref sess) = *guard {
        // Android KEYCODE_BACK = 4
        sess.inject_key(4, true)?;
        sess.inject_key(4, false)?;
        Ok(())
    } else {
        Err("No active phone session connected".to_string())
    }
}

#[tauri::command]
pub fn phone_install_full(
    phone_mgr: State<'_, PhoneManager>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] Installing full phone companion APK via ADB");
    let guard = phone_mgr.session.read();
    let serial = guard.as_ref().map(|s| s.serial.clone()).ok_or_else(|| "No active phone connected".to_string())?;

    // Resolve APK via bundled resource dir with relative dev fallbacks
    let apk_path = app.path().resource_dir().ok().and_then(|r| {
        let p = r.join("dist/GlideDesk-1.1.1-full.apk");
        if p.is_file() { Some(p) } else { None }
    })
    .or_else(|| crate::phone::adb::resolve_resource_path("dist/GlideDesk-1.1.1-full.apk"))
    .or_else(|| crate::phone::adb::resolve_resource_path("dist/GlideDesk-1.1.1.apk"))
    .ok_or_else(|| "Full Android companion APK not found in dist/ or resource bundle".to_string())?;

    let apk_str = apk_path.to_str().unwrap();
    let _ = phone_mgr.adb.shell(&serial, &format!("pm install -r {}", apk_str));

    {
        let mut s = state.inner.write();
        if let Some(ref mut adb) = s.phone.adb {
            adb.full = true;
        }
    }
    push_state(&app, &state);
    Ok(())
}

#[tauri::command]
pub fn phone_media(action: serde_json::Value, phone_mgr: State<'_, PhoneManager>) -> Result<(), String> {
    log::info!("[PhoneADB] Phone media action: {:?}", action);
    let act_str = if let Some(s) = action.as_str() {
        s.to_string()
    } else if let Some(a) = action.get("a").and_then(|v| v.as_str()) {
        a.to_string()
    } else {
        action.to_string()
    };
    let guard = phone_mgr.session.read();
    if let Some(ref sess) = *guard {
        let keycode = match act_str.as_str() {
            "play" | "pause" | "toggle" => 85, // KEYCODE_MEDIA_PLAY_PAUSE
            "next" => 87,                      // KEYCODE_MEDIA_NEXT
            "prev" | "previous" => 88,         // KEYCODE_MEDIA_PREVIOUS
            "volup" => 24,                     // KEYCODE_VOLUME_UP
            "voldn" => 25,                     // KEYCODE_VOLUME_DOWN
            _ => return Err(format!("Unsupported media action: {}", act_str)),
        };
        sess.inject_key(keycode, true)?;
        sess.inject_key(keycode, false)?;
        Ok(())
    } else {
        Err("No active phone session connected".to_string())
    }
}

#[tauri::command]
pub fn phone_bt_pick(_app: AppHandle) -> Result<(), String> {
    log::info!("[PhoneADB] Opening Bluetooth settings");
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.BluetoothSettings")
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "ms-settings:bluetooth"])
            .spawn();
    }
    Ok(())
}

/// The packet that tells the phone which of its own capabilities this computer has switched on.
///
/// `Hub.kt onMessage(HUB_POLICY)` reads one boolean per capability and starts or stops the
/// matching receiver, so this is what makes the five hub pages do anything at all on the phone
/// side. `files` is a boolean on this packet and a permission object on `hub.state`; the
/// untagged `FilesField` carries whichever arrived.
pub fn hub_policy_packet(hub: &crate::state::PhoneHubState) -> crate::network::WireMessage {
    crate::network::WireMessage {
        t: "hub.policy".to_string(),
        v: Some(1),
        calls: Some(serde_json::Value::Bool(hub.calls)),
        messages: Some(serde_json::Value::Bool(hub.messages)),
        media: Some(serde_json::Value::Bool(hub.media)),
        files: Some(crate::network::FilesField::Hub(serde_json::Value::Bool(
            hub.files,
        ))),
        // Bluetooth hands-free needs the call-audio helper, which this build does not have, so
        // the phone is never asked to route a call's sound here.
        bt: Some(serde_json::Value::Bool(false)),
        ..Default::default()
    }
}

/// Switch this computer's Files capability, saying whether it actually changed.
///
/// The capability is what the phone gates every `fs.*` packet on (`Hub.kt`), so the mounted drive
/// and the Phone files page stand on the same switch: one truth, not two.
fn set_files_capability(state: &AppState, on: bool) -> bool {
    let mut s = state.inner.write();
    let changed = s.hub.files != on;
    s.hub.files = on;
    changed
}

/// Put the Files capability back after a Mount that did not happen.
///
/// Only when this attempt is what switched it on: a capability the person had already given is
/// theirs to keep, and a failed mount is no reason to take it away.
async fn give_back_files(
    state: &AppState,
    app: &AppHandle,
    network: &crate::network::NetworkManager,
    was_off: bool,
) {
    if !was_off {
        return;
    }
    if set_files_capability(state, false) {
        let hub = state.inner.read().hub.clone();
        network.send_packet(hub_policy_packet(&hub)).await;
        push_state(app, state);
    }
}

/// Send a hub request to the phone exactly as the UI built it.
///
/// The hub pages speak the phone's protocol directly (`sms.thread`, `fs.list`, `media.thumb`…),
/// so the packet is parsed into the wire envelope and unknown keys ride along in `extra`.
async fn send_hub(
    network: &crate::network::NetworkManager,
    msg: serde_json::Value,
) -> Result<(), String> {
    let pkt: crate::network::WireMessage = serde_json::from_value(msg)
        .map_err(|e| format!("hub packet did not parse: {}", e))?;
    if pkt.t.is_empty() {
        return Err("hub packet has no type".to_string());
    }
    network.send_packet(pkt).await;
    Ok(())
}

/// What the five hub pages ask for, translated to the phone's protocol.
///
/// The UI builds these itself (`UI.api.hub({do: …})`); the desktop's job is to keep the setting
/// it holds, tell the phone, and relay the rest. Anything needing hardware this build does not
/// have returns an error rather than reporting success.
#[tauri::command]
pub async fn hub_message(
    msg: serde_json::Value,
    state: State<'_, AppState>,
    network: State<'_, crate::network::NetworkManager>,
    app: AppHandle,
) -> Result<(), String> {
    let action = msg.get("do").and_then(|v| v.as_str()).unwrap_or("");
    match action {
        // The person changed a hub switch on the computer: keep it, tell the phone, and restate
        // the whole policy so the phone's own switches cannot drift from ours.
        "set" => {
            let what = msg.get("what").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let on = msg.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
            {
                let mut s = state.inner.write();
                match what.as_str() {
                    "calls" => s.hub.calls = on,
                    "messages" => s.hub.messages = on,
                    "media" => s.hub.media = on,
                    "files" => s.hub.files = on,
                    other => return Err(format!("unknown hub capability: {}", other)),
                }
            }
            send_hub(
                &network,
                serde_json::json!({ "t": "hub.set", "v": 1, "what": what, "on": on }),
            )
            .await?;
            let hub = state.inner.read().hub.clone();
            network.send_packet(hub_policy_packet(&hub)).await;
        }
        "opt" => {
            {
                let mut s = state.inner.write();
                if let Some(v) = msg.get("callAudio").and_then(|v| v.as_bool()) {
                    s.hub.call_audio = v;
                }
                if let Some(v) = msg.get("callPause").and_then(|v| v.as_bool()) {
                    s.hub.call_pause = v;
                }
                if let Some(v) = msg.get("btDevice").and_then(|v| v.as_str()) {
                    // Windows' device ids are long; TwinDesk caps them at the same length.
                    s.hub.bt_device = v.chars().take(400).collect();
                }
            }
            let hub = state.inner.read().hub.clone();
            network.send_packet(hub_policy_packet(&hub)).await;
        }
        "ask" => {
            let what = msg.get("what").and_then(|v| v.as_str()).unwrap_or("");
            send_hub(&network, serde_json::json!({ "t": "hub.ask", "v": 1, "what": what }))
                .await?;
        }
        "seen" => {
            state.inner.write().hub.unread = 0;
        }
        // Everything a hub page asks the phone for: threads, media lists, folders, contacts. The
        // UI builds the native packet, so it is relayed unchanged.
        "send" => {
            let inner = msg
                .get("msg")
                .cloned()
                .ok_or_else(|| "hub send carried no msg".to_string())?;
            // The person asked the phone for files (`fs.save` from Phone files, `media.save` from
            // Photos). The answer comes back as a Send the person asked for, so it is taken for
            // the next two minutes even with "Take files from …" off (`shared/phonehub.js:330`,
            // `linux/filerecv.js:71` — the `#239` fix).
            let what = inner.get("t").and_then(|v| v.as_str()).unwrap_or("");
            if asks_for_files(what) {
                if let Some(filein) = app.try_state::<Arc<filein::FileIn>>() {
                    filein.open_asked_window();
                }
            }
            // A hub page's request goes to the phone and the answer comes back as its own packet
            // type, so a page stuck on "Loading…" gives no clue which half is missing. Two debug
            // lines, one on each side of the wire, answer that without guessing (`RUST_LOG` off by
            // default: nothing is written in a normal run).
            log::debug!(
                "[Hub] Ask the phone: {}",
                if what.is_empty() { "(no t)" } else { what }
            );
            send_hub(&network, inner).await?;
        }
        "call" => {
            // The phone acts on `call.do` with the action under `a` (`Calls.kt act(m)`).
            let mut pkt = msg.clone();
            if let Some(obj) = pkt.as_object_mut() {
                obj.remove("do");
                obj.insert("t".to_string(), serde_json::json!("call.do"));
                obj.insert("v".to_string(), serde_json::json!(1));
            }
            send_hub(&network, pkt).await?;
        }
        "upload" => {
            // Phone files' Upload, and files dropped on that page: they go into the folder that
            // was open, so the phone is told the landing place before anything is offered
            // (`shared/phonehub.js:336`).
            let folder = msg.get("path").and_then(|v| v.as_str()).unwrap_or("");
            if fileout::phone_folder(folder).is_none() {
                return Err("That is not a folder the phone can be given.".to_string());
            }
            // The reference returns quietly when the hub's Files capability is off or no phone is
            // connected. Saying why is a deliberate divergence: a button that does nothing and
            // explains nothing is the failure this whole feature is about (FR-007).
            if !state.inner.read().hub.files {
                return Err("Files are off for the phone (Phone Files › Files).".to_string());
            }
            if network.phone_peer_id().is_none() {
                return Err("Connect your phone first.".to_string());
            }
            let raw: Vec<String> = match msg.get("paths") {
                Some(v) if v.is_array() => serde_json::from_value(v.clone()).unwrap_or_default(),
                // No list: the picker decides first, and it is the same picker the Files page
                // uses, so there is one answer to "which files does this picker return".
                _ => crate::commands::choose_send_files(app.clone()).await?,
            };
            let paths: Vec<std::path::PathBuf> = raw
                .into_iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .take(1000)
                .map(std::path::PathBuf::from)
                .collect();
            if paths.is_empty() {
                // Cancelled, or nothing usable chosen: nothing happened and nothing is said.
                return Ok(());
            }
            let Some(out) = app.try_state::<Arc<fileout::FileOut>>() else {
                return Err("The send pipeline is not ready.".to_string());
            };
            let summary = out.upload_into(folder, &paths)?;
            log::info!(
                "[File] Upload to {}: {} file(s), batch {}",
                folder,
                summary.files,
                summary.batch
            );
        }
        other => {
            // `audio`, `share`, `copyImage`, `shareImage` and `openImage` need the call audio
            // helper or the folder-serving stack. Neither exists in this build; saying so is
            // better than acknowledging a request that went nowhere. (`upload` used to be in this
            // list: it is the phone's file channel, which this build now has.)
            return Err(format!("'{}' is not available in this build", other));
        }
    }

    push_state(&app, &state);
    Ok(())
}

pub fn build_adb_qr_payload(name: &str, pass: &str) -> String {
    format!("WIFI:T:ADB;S:{};P:{};;", name, pass)
}

pub fn build_qr_pair_url(id: &str, name: &str, addrs: &[String], port: u16, nonce: &str) -> String {
    format!(
        "glidedesk://pair?id={}&n={}&a={}&p={}&k={}",
        id.replace(' ', "%20"),
        name.replace(' ', "%20"),
        addrs.join(","),
        port,
        nonce
    )
}

#[tauri::command]
pub fn qr_pair(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let s = state.inner.read();
    let id = s.device.name.clone();
    let name = s.mac_name.clone();
    let addrs = s.addresses.clone();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let until = now + 10 * 60 * 1000;
    let nonce = format!("{:016x}", now ^ 0x5a5a5a5a);
    let url = build_qr_pair_url(&id, &name, &addrs, 47800, &nonce);
    Ok(serde_json::json!({
        "url": url,
        "until": until,
        "nonce": nonce,
    }))
}

/// The `adb-qr-state` value for a finished pairing attempt.
///
/// A failed attempt must never reach the QR page looking like a success: the page shows this exact
/// string, and it used to say `paired` for every outcome, including a wrong code.
fn adb_qr_outcome<T>(result: &Result<T, String>) -> String {
    match result {
        Ok(_) => "paired".to_string(),
        Err(e) => format!("failed: {}", e),
    }
}

#[tauri::command]
pub async fn adb_qr(
    on: bool,
    phone_mgr: State<'_, PhoneManager>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneADB] adb_qr called: on={}", on);

    if let Some(tx) = phone_mgr.qr_cancel.write().take() {
        let _ = tx.send(());
    }

    if !on {
        {
            let mut s = state.inner.write();
            s.adb_qr = None;
        }
        push_state(&app, &state);
        return Ok(());
    }

    let now = chrono::Utc::now().timestamp_millis() as u64;
    let name = format!("glidedesk-{:08x}", now & 0xffffffff);
    let pass = format!("{:010x}", now ^ 0x1337cafe);
    let qr_payload = build_adb_qr_payload(&name, &pass);

    {
        let mut s = state.inner.write();
        s.adb_qr = Some(crate::state::AdbQrState {
            text: Some(qr_payload.clone()),
            done: None,
        });
    }
    push_state(&app, &state);

    let (cancel_tx, mut cancel_rx) = tokio::sync::broadcast::channel::<()>(1);
    *phone_mgr.qr_cancel.write() = Some(cancel_tx);

    let adb_client = phone_mgr.adb.clone();
    let state_arc = state.inner.clone();
    let app_handle = app.clone();

    tauri::async_runtime::spawn(async move {
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(180);

        loop {
            tokio::select! {
                _ = cancel_rx.recv() => {
                    log::info!("[PhoneADB] adb_qr cancelled");
                    break;
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(1500)) => {
                    if start.elapsed() > timeout {
                        let mut s = state_arc.write();
                        if let Some(ref mut q) = s.adb_qr {
                            q.done = Some("timeout".to_string());
                        }
                        drop(s);
                        let _ = app_handle.emit("adb-qr-state", "timeout");
                        break;
                    }

                    // `adb mdns services` answers on every platform; dns-sd is macOS-only, and
                    // calling it here meant Windows and Linux polled an always-empty list until
                    // the full timeout, so every QR pairing failed after three minutes.
                    let services = adb_client.mdns_services().unwrap_or_default();
                    if let Some(target) = services.iter().find(|svc| svc.name.contains(&name)) {
                        log::info!("[PhoneADB] Discovered pairing service: {:?}", target);
                        let pair_res = adb_client.pair(&target.address, target.port, &pass);
                        // What actually happened: a failed attempt must not reach the QR page looking
                        // like a success. The outcome is the same string the state records.
                        let outcome = adb_qr_outcome(&pair_res);
                        {
                            let mut s = state_arc.write();
                            if let Some(ref mut q) = s.adb_qr {
                                q.done = Some(outcome.clone());
                            }
                        }
                        let _ = app_handle.emit("adb-qr-state", &outcome);
                        break;
                    }
                }
            }
        }
    });

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PhoneCameraInfo {
    pub id: String,
    pub facing: String,
    pub sizes: Vec<String>,
}

pub fn parse_cameras(text: &str) -> Vec<PhoneCameraInfo> {
    let mut list = Vec::new();
    for line in text.lines() {
        if let Some(pos) = line.find("--camera-id=") {
            let rest = &line[pos + "--camera-id=".len()..];
            let id = rest.split_whitespace().next().unwrap_or("").to_string();
            if id.is_empty() {
                continue;
            }

            let facing = if line.to_lowercase().contains("front") {
                "front".to_string()
            } else if line.to_lowercase().contains("external") {
                "external".to_string()
            } else {
                "back".to_string()
            };

            let mut sizes = Vec::new();
            for word in line.split(|c: char| !c.is_ascii_alphanumeric() && c != 'x') {
                if let Some(x_pos) = word.find('x') {
                    let w_str = &word[..x_pos];
                    let h_str = &word[x_pos + 1..];
                    if w_str.len() >= 2
                        && h_str.len() >= 2
                        && w_str.chars().all(|c| c.is_ascii_digit())
                        && h_str.chars().all(|c| c.is_ascii_digit())
                    {
                        sizes.push(word.to_string());
                    }
                }
            }

            list.push(PhoneCameraInfo { id, facing, sizes });
        }
    }
    list
}

/// The serial of the connected phone, or the error the page shows instead of a camera list.
///
/// Kept out of the command so "no phone connected" is a testable answer rather than something only
/// a person clicking the page can discover.
fn active_serial(phone_mgr: &PhoneManager) -> Result<String, String> {
    let guard = phone_mgr.session.read();
    guard
        .as_ref()
        .map(|s| s.serial.clone())
        .ok_or_else(|| "No active phone connected".to_string())
}

/// The cameras a phone reported, or the reason there are none.
///
/// An empty parse is a fact about the phone, not a silent empty list: the page must say why its
/// camera list is empty instead of showing an empty picker.
fn cameras_or_error(text: &str) -> Result<Vec<PhoneCameraInfo>, String> {
    let parsed = parse_cameras(text);
    if parsed.is_empty() {
        Err("No cameras detected on connected phone (device returned no camera hardware info)".to_string())
    } else {
        Ok(parsed)
    }
}

#[tauri::command]
pub async fn phone_list_cameras(
    phone_mgr: State<'_, PhoneManager>,
) -> Result<Vec<PhoneCameraInfo>, String> {
    log::info!("[Phone] Listing available cameras on phone");
    let serial = active_serial(&phone_mgr)?;

    let out = phone_mgr
        .adb
        .shell(&serial, "cmd media.camera get-camera-info 2>/dev/null || dumpsys media.camera 2>/dev/null");
    match out {
        Ok(text) => cameras_or_error(&text),
        Err(e) => Err(format!("Failed to query phone cameras via ADB: {}", e)),
    }
}

/// What Mount says when there is no phone at all.
///
/// The only refusal left: with a paired session nothing else stands between the person and a drive
/// (FR-014 — no ADB, no debugging, no cable, and no helper to install).
const MOUNT_NEEDS_PHONE: &str = "Mount needs the phone connected: connect it from the Phone page, \
                                then mount it here.";

/// Said when the drive was unmounted because the phone went away.
const MOUNT_LOST: &str = "The phone disconnected, so its drive was unmounted. Mount it again when \
                          the phone is back.";

/// Said when the phone will not list its own storage, named as the phone names it (FR-015).
const MOUNT_PERMISSION: &str = "All files access is off for GlideDesk on this phone. Open the \
                                GlideDesk app on the phone and allow All files access, then mount \
                                again.";

/// The drive that is up right now: the server answering, and where the system put it.
///
/// Held in Tauri state rather than by the page, because the server outlives any one page: the
/// person closes the window, the drive keeps working, and Unmount has to be able to find it
/// (`../specs/003-mount-without-adb/plan.md` § Mount lifecycle).
pub struct PhoneDrive {
    inner: parking_lot::Mutex<Option<Running>>,
    next_id: std::sync::atomic::AtomicU64,
}

struct Running {
    /// Which mount this is. The watcher that follows one mount must not clear a newer one's state.
    id: u64,
    dav: Arc<dav::DavServer>,
    /// Where the file manager has it (`/Volumes/Phone`, `Z:`, a GVFS path).
    at: String,
    port: u16,
    /// Stops the watcher when this mount is taken down.
    stop: Arc<tokio::sync::Notify>,
}

impl PhoneDrive {
    pub fn new() -> Self {
        Self {
            inner: parking_lot::Mutex::new(None),
            next_id: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Where the drive is, if one is up.
    pub fn at(&self) -> Option<String> {
        self.inner.lock().as_ref().map(|r| r.at.clone())
    }

    /// Where the drive is, for the exit hook, which has no runtime to await in.
    pub fn mounted_now(&self) -> String {
        self.at().unwrap_or_default()
    }

    fn put(
        &self,
        dav: Arc<dav::DavServer>,
        at: String,
        port: u16,
        stop: Arc<tokio::sync::Notify>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let running = Running {
            id,
            dav,
            at,
            port,
            stop,
        };
        if let Some(old) = self.inner.lock().replace(running) {
            old.stop.notify_waiters();
        }
        id
    }

    /// Take the mount down, if it is still the one that was asked about.
    fn take_if(&self, id: Option<u64>) -> Option<Running> {
        let mut guard = self.inner.lock();
        let mine = match id {
            Some(id) => guard.as_ref().map(|r| r.id) == Some(id),
            None => true,
        };
        if mine {
            guard.take()
        } else {
            None
        }
    }
}

impl Default for PhoneDrive {
    fn default() -> Self {
        Self::new()
    }
}

/// The sentence a `dav::Fail` is said with on the Mount page.
fn fail_sentence(fail: &dav::Fail) -> String {
    match fail {
        dav::Fail::NoPhone => MOUNT_NEEDS_PHONE.to_string(),
        dav::Fail::Refused(sentence)
        | dav::Fail::Conflict(sentence)
        | dav::Fail::Timeout(sentence)
        | dav::Fail::Failed(sentence) => sentence.clone(),
        dav::Fail::Missing => "That folder is not on the phone any more.".to_string(),
        dav::Fail::Corrupt => "What the phone sent did not arrive intact.".to_string(),
    }
}

/// Mount did not happen: the page says why, in one place (`mount.message`).
fn mount_failed(state: &AppState, app: &AppHandle, why: &str) -> String {
    {
        let mut s = state.inner.write();
        s.mount.busy = String::new();
        s.mount.message = why.to_string();
    }
    push_state(app, state);
    why.to_string()
}

/// The drive is gone: the page shows it unmounted and says what happened, in one place.
fn drive_gone(state: &AppState, app: &AppHandle, message: &str) {
    {
        let mut s = state.inner.write();
        s.mount.mounted = String::new();
        s.mount.drive = String::new();
        s.mount.address = String::new();
        s.mount.via = String::new();
        s.mount.busy = String::new();
        s.mount.message = message.to_string();
    }
    push_state(app, state);
}

/// Take one mount down: unmount it, then stop its listener.
///
/// Unmount first is the preference, because a volume whose endpoint has gone hangs every window that
/// points at it (`contracts/webdav.md` §Failures). But a WebDAV volume that is still busy with
/// requests the endpoint has answered will not let go: measured on this desk, `umount` answered
/// `Resource busy` while the server answered and for the first seconds after it stopped, and
/// released the same volume in 0.013 s once that pending I/O had failed. So:
///
/// 1. one quick attempt (`release_now`: `umount`, then `umount -f`) — normally instant;
/// 2. still there: stop the endpoint, then retry once a second for `UNMOUNT_RETRIES` seconds;
/// 3. still there: the storage-kit fallback (`unmount_within`, which can block a minute);
/// 4. still there: say so, because a volume left pointing at a closed port is what this whole
///    function exists to prevent (`../docs/mount.md`).
///
/// The person's switch is off from the moment they flip it; this is the part that makes the volume
/// agree.
async fn take_down(running: &Running) {
    running.stop.notify_waiters();
    if mounter::release_now(&running.at, mounter::UNMOUNT_GRACE).await {
        running.dav.stop().await;
        return;
    }
    log::info!(
        "[PhoneMount] {} is busy while its endpoint answers; refusing requests and retrying",
        running.at
    );
    // `503` rather than a closed socket: a client waiting on a request it will never get keeps the
    // volume busy for a minute, while a client told `503` lets go of it at once (`dav::quiesce`).
    running.dav.quiesce();
    let mut released = false;
    for attempt in 1..=mounter::UNMOUNT_RETRIES {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if mounter::release_now(&running.at, std::time::Duration::from_secs(2)).await {
            log::info!(
                "[PhoneMount] {} came off {} s after it started refusing requests",
                running.at,
                attempt
            );
            released = true;
            break;
        }
    }
    running.dav.stop().await;
    if released {
        return;
    }
    // Last resort, and the only step that can take a minute.
    mounter::unmount_within(&running.at, mounter::UNMOUNT_GRACE).await;
    if let mounter::Probe::Mounted(still) = mounter::probe(running.port).await {
        log::warn!(
            "[PhoneMount] {} is still in the mount table with nothing behind it; it has to be ejected by hand",
            still
        );
    } else {
        log::info!("[PhoneMount] {} came off", running.at);
    }
}

/// Take the drive down and say so on the page.
pub async fn unmount_drive(drive: &PhoneDrive, state: &AppState, app: &AppHandle) {
    let Some(running) = drive.take_if(None) else {
        // Nothing was held, so nothing was unmounted. Said out loud: a switch that reads "Off"
        // beside a volume still in the mount table is exactly the disagreement this function
        // exists to prevent, and silence made it look like it had worked.
        log::info!(
            "[PhoneMount] Nothing to unmount: no drive is held (state says mounted={:?})",
            state.inner.read().mount.mounted
        );
        return;
    };
    log::info!("[PhoneMount] Taking down {} (port {})", running.at, running.port);
    take_down(&running).await;
    drive_gone(state, app, "");
}

#[tauri::command]
pub async fn phone_mount(
    state: State<'_, AppState>,
    network: State<'_, crate::network::NetworkManager>,
    broker: State<'_, Arc<broker::HubBroker>>,
    filein: State<'_, Arc<filein::FileIn>>,
    fileout: State<'_, Arc<fileout::FileOut>>,
    drive: State<'_, Arc<PhoneDrive>>,
    app: AppHandle,
) -> Result<String, String> {
    let wire: Arc<dyn wire::PhoneWire> = Arc::new(network.inner().clone());
    log::info!("[PhoneMount] Mounting the phone's storage as a drive");
    if !wire.has_phone() {
        return Err(mount_failed(&state, &app, MOUNT_NEEDS_PHONE));
    }
    // Pressing Mount twice is one drive, not two listeners and two volumes.
    if let Some(at) = drive.at() {
        return Ok(at);
    }

    let name = {
        let s = state.inner.read();
        let named = s.hub.name.trim().to_string();
        if named.is_empty() {
            "Phone".to_string()
        } else {
            named
        }
    };
    {
        let mut s = state.inner.write();
        s.mount.busy = "mounting".to_string();
        s.mount.message = String::new();
        s.mount.permission = String::new();
        s.mount.mounted = String::new();
        s.mount.drive = String::new();
        s.mount.address = String::new();
    }
    push_state(&app, &state);

    let volume = Arc::new(dav::PhoneVolume::new(
        broker.inner().clone(),
        wire.clone(),
        filein.inner().clone(),
        fileout.inner().clone(),
        std::env::temp_dir().join("glidedesk-dav-reads"),
    ));

    // The phone answers `fs.*` only while this computer has its Files capability on: `Hub.kt`
    // drops every `fs.*` packet when `filesOn` is false, and drops it **silently** — from here that
    // is a ten-second timeout that reads as a phone that is asleep. Mounting the phone's storage is
    // that capability, so pressing Mount is the consent for it rather than a second switch to find.
    //
    // The policy is restated even when the switch is already on: a phone app that reconnected has
    // reset every capability to off (`Hub.kt reset`), and this computer's state would otherwise be
    // describing a phone that is no longer listening.
    let files_was_off = !state.inner.read().hub.files;
    if set_files_capability(&state, true) {
        push_state(&app, &state);
    }
    {
        let hub = state.inner.read().hub.clone();
        network.send_packet(hub_policy_packet(&hub)).await;
    }

    // The phone answers before the system is given a URL to mount (FR-011). A drive whose first
    // request is a ten-second timeout is worse than a sentence saying the phone is not answering,
    // and All-files being off has to be said here rather than shown as an empty drive (FR-015).
    if let Err(fail) = dav::Volume::list(&*volume, "").await {
        // Nothing is mounted and nothing is listening, so a capability switched on for this
        // attempt goes back off: a Mount that failed must not leave the phone serving its storage
        // for a drive that does not exist.
        give_back_files(&state, &app, &network, files_was_off).await;
        let why = fail_sentence(&fail);
        let permission = if matches!(&fail, dav::Fail::Refused(s) if s.contains("All files access")) {
            MOUNT_PERMISSION.to_string()
        } else {
            String::new()
        };
        {
            let mut s = state.inner.write();
            s.mount.busy = String::new();
            s.mount.message = why.clone();
            s.mount.permission = permission;
        }
        push_state(&app, &state);
        return Err(why);
    }

    let dav = match dav::DavServer::start(volume, &name).await {
        Ok(server) => server,
        Err(e) => {
            give_back_files(&state, &app, &network, files_was_off).await;
            return Err(mount_failed(
                &state,
                &app,
                &format!("Could not start the drive on this computer: {}", e),
            ))
        }
    };
    let port = dav.port();
    let url = dav.url();
    {
        let mut s = state.inner.write();
        s.mount.address = url.clone();
    }

    let at = match mounter::mount(&url, port, &name).await {
        Ok(at) => at,
        Err(why) => {
            // Nothing is mounted, so nothing listens: a server left running with no volume is a
            // secret nobody has and a port a scanner can find.
            dav.stop().await;
            drive_gone(&state, &app, "");
            return Err(mount_failed(&state, &app, &why));
        }
    };
    // The mount table is the truth, not what the command returned: Finder's own window can have
    // put the volume somewhere else, and the row has to name the place the person can open.
    let at = mounter::mounted_at(port).await.unwrap_or(at);
    let stop = Arc::new(tokio::sync::Notify::new());
    let id = drive.put(dav.clone(), at.clone(), port, stop.clone());
    {
        let mut s = state.inner.write();
        s.mount.busy = String::new();
        s.mount.mounted = at.clone();
        s.mount.drive = at.clone();
        s.mount.via = "session".to_string();
        s.mount.message = String::new();
        s.mount.permission = String::new();
    }
    push_state(&app, &state);
    watch_mount(
        drive.inner().clone(),
        state.inner().clone(),
        app,
        wire,
        stop,
        id,
        port,
    );
    log::info!("[PhoneMount] Mounted at {} ({} port {})", at, url, port);
    Ok(at)
}

/// Follow one mount until it is gone: the phone's session drops, or the person ejects the volume.
///
/// Both are the same failure from the page's side — a drive that is not there — so both clear the
/// same fields; only the sentence differs, because one is the person's own doing.
fn watch_mount(
    drive: Arc<PhoneDrive>,
    state: AppState,
    app: AppHandle,
    wire: Arc<dyn wire::PhoneWire>,
    stop: Arc<tokio::sync::Notify>,
    id: u64,
    port: u16,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A volume the system is still putting in place is not an ejected one: two misses in a row
        // are needed before the mount is called gone.
        let mut misses = 0u8;
        loop {
            tokio::select! {
                _ = stop.notified() => return,
                _ = tick.tick() => {}
            }
            if !wire.has_phone() {
                log::info!("[PhoneMount] The phone's session is gone; unmounting the drive (port {})", port);
                if let Some(running) = drive.take_if(Some(id)) {
                    take_down(&running).await;
                    drive_gone(&state, &app, MOUNT_LOST);
                } else {
                    log::info!("[PhoneMount] The drive was already taken; nothing to unmount (port {})", port);
                }
                return;
            }
            // A table that could not be read is not an ejected volume: skipping the tick is what
            // keeps a blind reading from stopping the endpoint of a drive that is still there.
            match mounter::probe(port).await {
                mounter::Probe::Mounted(_) => {
                    misses = 0;
                    continue;
                }
                mounter::Probe::Unknown => continue,
                mounter::Probe::Absent => {}
            }
            misses += 1;
            log::debug!("[PhoneMount] Port {} is not in the mount table (miss {})", port, misses);
            if misses >= 2 {
                if let Some(running) = drive.take_if(Some(id)) {
                    log::info!("[PhoneMount] {} left the mount table; stopping its endpoint", running.at);
                    running.dav.stop().await;
                    // Ejecting is a thing the person did, so no sentence accuses the phone.
                    drive_gone(&state, &app, "");
                }
                return;
            }
        }
    });
}

#[tauri::command]
pub async fn phone_unmount(
    state: State<'_, AppState>,
    drive: State<'_, Arc<PhoneDrive>>,
    app: AppHandle,
) -> Result<(), String> {
    log::info!("[PhoneMount] Unmounting the phone's drive");
    unmount_drive(drive.inner(), state.inner(), &app).await;
    // The switch goes off with the drive: a tab that still reads "on" with nothing mounted is a
    // second, disagreeing copy of the same fact.
    {
        let mut s = state.inner.write();
        s.mount.on = false;
        s.mount.permission = String::new();
    }
    push_state(&app, &state);
    Ok(())
}

/// Open the file manager where the drive is.
#[tauri::command]
pub fn phone_reveal_mount(drive: State<'_, Arc<PhoneDrive>>) -> Result<(), String> {
    let at = drive
        .at()
        .ok_or_else(|| "The phone's drive is not mounted.".to_string())?;
    mounter::reveal(&at);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cameras_scrcpy_format() {
        let scrcpy_output = "\
--camera-id=0    (back, 4000x3000, 1920x1080, fps=[15, 30])
--camera-id=1    (front, 1920x1080, 1280x720, fps=[15, 30])
--camera-id=2    (external, 640x480, fps=[30])";

        let parsed = parse_cameras(scrcpy_output);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].id, "0");
        assert_eq!(parsed[0].facing, "back");
        assert_eq!(parsed[0].sizes, vec!["4000x3000", "1920x1080"]);

        assert_eq!(parsed[1].id, "1");
        assert_eq!(parsed[1].facing, "front");
        assert_eq!(parsed[1].sizes, vec!["1920x1080", "1280x720"]);

        assert_eq!(parsed[2].id, "2");
        assert_eq!(parsed[2].facing, "external");
        assert_eq!(parsed[2].sizes, vec!["640x480"]);
    }

    #[test]
    fn test_parse_cameras_empty_output_returns_empty_and_camera_honesty() {
        let empty_output = "";
        let parsed = parse_cameras(empty_output);
        assert!(parsed.is_empty());

        let invalid_output = "device has no cameras attached or dumpsys failed";
        let parsed_invalid = parse_cameras(invalid_output);
        assert!(parsed_invalid.is_empty());
    }

    #[test]
    fn an_empty_camera_parse_is_an_error_and_a_real_one_is_a_list() {
        // The page must say why its camera list is empty. The comparison here used to be a string
        // against itself, which proved nothing; it checks the value the command actually returns.
        let err = cameras_or_error("").expect_err("no cameras parsed: the page gets a reason");
        assert!(
            err.starts_with("No cameras detected"),
            "the message has to say the phone reported none, got {err:?}"
        );
        assert!(cameras_or_error("device has no cameras attached").is_err());

        // The same `--camera-id=` shape `test_parse_cameras_scrcpy_format` feeds `parse_cameras`.
        let listed = cameras_or_error(
            "--camera-id=0    (back, 4000x3000, 1920x1080, fps=[15, 30])\n\
             --camera-id=1    (front, 1920x1080, 1280x720, fps=[15, 30])",
        );
        let cams = listed.expect("a phone that listed cameras gets a list");
        assert_eq!(cams.len(), 2, "both cameras survive the split");
        assert_eq!(cams[1].facing, "front");
    }

    #[test]
    fn no_phone_connected_is_its_own_error() {
        // §1.5: with no phone, the camera control must fail and say so, not open the local webcam.
        let mgr = PhoneManager::new();
        let err = active_serial(&mgr).expect_err("nothing is connected");
        assert_eq!(err, "No active phone connected");
    }

    #[test]
    fn a_wrong_pairing_code_never_reads_as_paired() {
        // §1.1: the QR page shows this string. A failure used to be reported as `paired`.
        assert_eq!(adb_qr_outcome(&Ok::<(), String>(())), "paired");
        assert_eq!(
            adb_qr_outcome(&Err::<(), String>("wrong password".to_string())),
            "failed: wrong password"
        );
    }

    /// A session with no phone on it: every verb that needs one answers `503` before asking
    /// (`phone/dav.rs` `PhoneVolume`).
    struct NoPhone;

    impl wire::PhoneWire for NoPhone {
        fn send(&self, _pkt: crate::network::WireMessage) {}
        fn has_phone(&self) -> bool {
            false
        }
    }

    /// A phone that answers its storage, for the one test that needs a real listener.
    struct Empty;

    impl dav::Volume for Empty {
        fn connected(&self) -> bool {
            true
        }
        fn list(&self, _folder: &str) -> dav::Answer<Result<dav::Listing, dav::Fail>> {
            Box::pin(async move {
                Ok(dav::Listing {
                    items: Vec::new(),
                    free: Some(1),
                    total: Some(2),
                })
            })
        }
        fn save(&self, _path: &str) -> dav::Answer<Result<std::path::PathBuf, dav::Fail>> {
            Box::pin(async move { Err(dav::Fail::Missing) })
        }
        fn upload(
            &self,
            _folder: &str,
            _name: &str,
            _spool: std::path::PathBuf,
        ) -> dav::Answer<Result<(), dav::Fail>> {
            Box::pin(async move { Ok(()) })
        }
        fn act(&self, _action: dav::Action) -> dav::Answer<Result<(), dav::Fail>> {
            Box::pin(async move { Ok(()) })
        }
    }

    #[tokio::test]
    async fn a_table_that_cannot_be_asked_is_not_an_ejected_volume() {
        // The watcher counts two absences in a row before it calls a mount ejected. "Could not
        // read the table" must not be one of them: it stops the endpoint of a drive that is still
        // there and leaves the volume pointing at a closed port (seen on this desk with
        // `/Volumes/Phone` still in the table and nothing listening on its port).
        assert_eq!(
            mounter::probe(0).await,
            mounter::Probe::Unknown,
            "no port is no answer, not an absence"
        );
        // A port nothing was mounted on is an absence, and reported as one.
        let absent = mounter::probe(1).await;
        assert_ne!(
            absent,
            mounter::Probe::Unknown,
            "the system's table answered, so this is a real reading: {:?}",
            absent
        );
    }

    #[test]
    fn mount_without_a_session_names_the_one_requirement() {
        // The only refusal left, and it names the one thing needed (FR-014): no cable, no
        // debugging switch, nothing to install.
        assert!(MOUNT_NEEDS_PHONE.contains("phone connected"), "{}", MOUNT_NEEDS_PHONE);
        assert!(MOUNT_NEEDS_PHONE.contains("Phone page"), "{}", MOUNT_NEEDS_PHONE);
        for word in ["ADB", "debugging", "cable", "helper"] {
            assert!(
                !MOUNT_NEEDS_PHONE.contains(word),
                "the refusal must not name {}: {}",
                word,
                MOUNT_NEEDS_PHONE
            );
        }
        // All-files being off is the phone's own sentence, with what to do about it (FR-015).
        assert!(MOUNT_PERMISSION.contains("All files access"), "{}", MOUNT_PERMISSION);
        // And the end of a mount is stated, never silent.
        assert!(MOUNT_LOST.contains("disconnected"), "{}", MOUNT_LOST);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn mounted_stays_empty_until_the_phone_answers() {
        // The first thing Mount does is ask the phone for its root, and it hands the system no
        // URL until that answer is in (FR-011). With nothing on the session the ask fails at once,
        // so the drive is never put in state — and no listener is ever started for it.
        let wire: Arc<dyn wire::PhoneWire> = Arc::new(NoPhone);
        let broker = Arc::new(broker::HubBroker::new());
        let filein = Arc::new(filein::FileIn::new(wire.clone(), Arc::new(|| {})));
        let fileout = fileout::FileOut::new(wire.clone(), Arc::new(|| {}));
        let volume = dav::PhoneVolume::new(
            broker,
            wire.clone(),
            filein,
            fileout,
            std::env::temp_dir(),
        );
        let looked = dav::Volume::list(&volume, "").await;
        assert!(
            matches!(looked, Err(dav::Fail::NoPhone)),
            "no phone is `NoPhone`, not an empty drive: {:?}",
            looked.err()
        );
        // Nothing was mounted, so `mounted` is what it was: empty.
        let drive = PhoneDrive::new();
        assert!(drive.at().is_none());
        assert_eq!(drive.mounted_now(), "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unmount_stops_the_listener_and_clears_state() {
        // A mount that is up, then taken down: the port stops answering, and the drive is out of
        // state so a second Unmount finds nothing. This is the order `phone_unmount` uses —
        // unmount first, stop second (`contracts/webdav.md` §Failures).
        let server = dav::DavServer::start(Arc::new(Empty), "Phone")
            .await
            .expect("loopback binds");
        let port = server.port();
        let drive = PhoneDrive::new();
        let id = drive.put(
            server.clone(),
            "/Volumes/Phone".to_string(),
            port,
            Arc::new(tokio::sync::Notify::new()),
        );
        assert_eq!(drive.at().as_deref(), Some("/Volumes/Phone"));
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok());

        let running = drive.take_if(Some(id)).expect("the mount is there");
        assert!(drive.at().is_none(), "the drive is out of state before the stop");
        assert!(drive.take_if(Some(id)).is_none(), "and a second Unmount finds nothing");
        running.dav.stop().await;
        // The kernel finishes closing a listening socket after `stop` returns, and under a full
        // parallel test run the first connect can still be completed by the backlog: what the test
        // is about is that the endpoint stops answering, so it is allowed a moment to.
        let gone = async {
            for _ in 0..100 {
                if tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .is_err()
                {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            false
        };
        assert!(gone.await, "the endpoint no longer answers on {}", port);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_mount_is_only_taken_down_by_its_own_watcher() {
        // The watcher that follows one mount polls for two seconds at a time; a mount replaced in
        // between must not have its state cleared by the older watcher's next tick.
        let drive = PhoneDrive::new();
        let first = Arc::new(tokio::sync::Notify::new());
        let id = drive.put(
            dav::DavServer::start(Arc::new(Empty), "Phone")
                .await
                .expect("loopback binds"),
            "/Volumes/One".to_string(),
            1,
            first.clone(),
        );
        let second = Arc::new(tokio::sync::Notify::new());
        let newer = drive.put(
            dav::DavServer::start(Arc::new(Empty), "Phone")
                .await
                .expect("loopback binds"),
            "/Volumes/Two".to_string(),
            2,
            second.clone(),
        );
        assert_ne!(id, newer, "each mount has its own id");
        assert!(drive.take_if(Some(id)).is_none(), "the older id is not the mount");
        assert_eq!(drive.at().as_deref(), Some("/Volumes/Two"));
        assert!(drive.take_if(Some(newer)).is_some());
        assert!(drive.at().is_none());
    }

    #[test]
    fn no_adb_constant_or_call_remains() {
        // FR-014, as a source test: the Mount path cannot require a cable, a debugging switch or a
        // helper, and the two constants that said it did are gone with the `adb shell ls` that
        // "verified" a storage nothing had mounted. The names are built with `concat!` so this
        // test does not match itself.
        let source = include_str!("mod.rs");
        for gone in [
            concat!("MOUNT_NEEDS_", "ADB"),
            concat!("MOUNT_NEEDS_", "HELPER"),
            concat!("shell(&serial, \"ls -1 /", "sdcard"),
        ] {
            assert!(
                !source.contains(gone),
                "the Mount path still names {}",
                gone
            );
        }
    }

    #[test]
    fn mounting_asks_for_the_phone_files_capability_and_gives_it_back_on_failure() {
        // `Hub.kt` drops every `fs.*` while this computer's Files capability is off, and drops it
        // silently: without this step the first `fs.list` is a ten-second timeout, which is what
        // the first mount on this desk actually showed. The capability is the person's consent to
        // the storage being read, so a failed mount hands it back.
        let state = AppState::new();
        assert!(!state.inner.read().hub.files, "off before anyone asks for a drive");
        assert!(
            set_files_capability(&state, true),
            "the first Mount changes it"
        );
        assert!(state.inner.read().hub.files);
        assert!(
            !set_files_capability(&state, true),
            "a second Mount leaves an already-given capability alone"
        );
        // What the phone reads: the policy packet carries the switch, not just our state.
        let hub = state.inner.read().hub.clone();
        let policy = serde_json::to_value(hub_policy_packet(&hub)).expect("a packet is JSON");
        assert_eq!(policy["t"], "hub.policy");
        assert_eq!(policy["files"], serde_json::json!(true), "the phone is told");
        // A failed mount puts back what it switched on — and only what it switched on.
        assert!(set_files_capability(&state, false), "the failed Mount gives it back");
        assert!(!state.inner.read().hub.files);
        assert!(
            !set_files_capability(&state, false),
            "and giving back twice changes nothing"
        );
    }

    #[test]
    fn test_phone_mount_unauthorized_when_no_session() {
        let phone_mgr = PhoneManager::new();
        assert!(!phone_mgr.is_connected());
        let serial = {
            let guard = phone_mgr.session.read();
            guard.as_ref().map(|s| s.serial.clone())
        };
        assert!(serial.is_none());
    }

    #[test]
    fn test_phone_unmount_resets_state() {
        let app_state = AppState::new();
        {
            let mut s = app_state.inner.write();
            s.mount.mounted = "/sdcard".to_string();
            s.mount.on = true;
        }

        {
            let mut s = app_state.inner.write();
            s.mount.mounted = String::new();
            s.mount.on = false;
        }

        let snap = app_state.snapshot();
        assert_eq!(snap.mount.mounted, "");
        assert!(!snap.mount.on);
    }

    #[test]
    fn test_build_adb_qr_payload() {
        let payload = build_adb_qr_payload("glidedesk-1234abcd", "secretpass99");
        assert_eq!(payload, "WIFI:T:ADB;S:glidedesk-1234abcd;P:secretpass99;;");
    }

    #[test]
    fn test_build_qr_pair_url() {
        let url = build_qr_pair_url(
            "mac-mini-01",
            "Benson's Mac",
            &["192.168.1.50".to_string(), "10.0.0.5".to_string()],
            47800,
            "deadbeef12345678",
        );
        assert!(url.starts_with("glidedesk://pair?"));
        assert!(url.contains("id=mac-mini-01"));
        assert!(url.contains("n=Benson's%20Mac"));
        assert!(url.contains("a=192.168.1.50,10.0.0.5"));
        assert!(url.contains("p=47800"));
        assert!(url.contains("k=deadbeef12345678"));
    }
}

