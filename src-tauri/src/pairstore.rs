// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Paired computers, kept across restarts.
//
// The full state is what the window reads, and it deliberately never carries a pairing
// token (see PairedPeer::token, skip_serializing). The token lives here, in a small file
// only this process reads, so a paired computer stays paired next time GlideDesk opens
// instead of asking for a new code every launch.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::state::PairedPeer;

/// One writer at a time.
///
/// `save`, `save_peers` and `save_forgotten` each read the whole file, change one part of it and
/// write it back. Two of those in flight at once can lose each other's change — found on the desk:
/// pairing the phone recorded it in the primary slot at its real address, and the hello that
/// arrived a moment later put the loopback address back while listing the same phone at the real
/// one beside it. The lock makes each read-change-write whole.
static WRITE: Mutex<()> = Mutex::new(());

fn with_file_lock<T>(f: impl FnOnce() -> T) -> T {
    let guard = WRITE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let out = f();
    drop(guard);
    out
}

/// Write one settings file so a reader never sees half of it.
///
/// Every store used a bare `fs::write`, which truncates first: a crash between the truncation and
/// the last byte left a file `load_*` could only treat as unreadable and replace with defaults,
/// and two writers (the tray and a page) could interleave into the same file. The temporary is
/// written beside the target, flushed to the disk, then renamed over it. On Unix it carries
/// `0600`: `pairs.json` holds the tokens that prove a peer, and none of these files is another
/// user's business.
fn write_atomic(path: &std::path::Path, text: &str) {
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            log::warn!("[Store] Could not create {}: {}", dir.display(), e);
            return;
        }
    }
    // One temporary per write, hidden, in the same directory as the target (a rename across
    // filesystems is a copy, and would not be atomic). Two writers of the same store — the tray
    // and a page — get two temporaries, so neither can publish the other's half-written file;
    // the last rename decides the content, whole either way.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "store".to_string());
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{}.{}.{}.tmp", base, std::process::id(), seq));
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
    };
    #[cfg(not(unix))]
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp);

    match opened {
        Ok(mut file) => {
            use std::io::Write;
            if let Err(e) = file.write_all(text.as_bytes()).and_then(|_| file.sync_all()) {
                log::warn!("[Store] Could not write {}: {}", tmp.display(), e);
                let _ = std::fs::remove_file(&tmp);
                return;
            }
            drop(file);
            if let Err(e) = std::fs::rename(&tmp, path) {
                log::warn!("[Store] Could not replace {}: {}", path.display(), e);
                let _ = std::fs::remove_file(&tmp);
                return;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // A file that was already there can keep its old mode through the rename on some
                // systems; the store must never be group- or world-readable either way.
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
        Err(e) => log::warn!("[Store] Could not open {}: {}", tmp.display(), e),
    }
}

/// One paired computer as it is written to disk. The token is included here and only here.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPeer {
    #[serde(rename = "macId")]
    mac_id: String,
    #[serde(rename = "macName", default)]
    mac_name: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(rename = "tlsFingerprint", default)]
    tls_fingerprint: Option<String>,
}

impl From<&PairedPeer> for StoredPeer {
    fn from(p: &PairedPeer) -> Self {
        Self {
            mac_id: p.mac_id.clone(),
            mac_name: p.mac_name.clone(),
            os: p.os.clone(),
            address: p.address.clone(),
            token: p.token.clone(),
            tls_fingerprint: p.tls_fingerprint.clone(),
        }
    }
}

impl StoredPeer {
    fn into_peer(self) -> PairedPeer {
        PairedPeer {
            mac_id: self.mac_id,
            mac_name: self.mac_name,
            os: self.os,
            address: self.address,
            token: self.token,
            tls_fingerprint: self.tls_fingerprint,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PairFile {
    #[serde(default)]
    paired: Option<StoredPeer>,
    #[serde(rename = "peerFingerprints", default)]
    peer_fingerprints: HashMap<String, String>,
    /// Every device this app has paired with, so a desk of several screens comes back after a
    /// restart without a new code on each one. Additive: an older build reads `paired` as it
    /// always did and ignores this list (`../specs/001-multi-device-mesh`, pairs.json stays the single
    /// source of pairing trust).
    #[serde(default)]
    peers: Vec<StoredPeer>,
    /// Devices the person removed here. Kept so a roster update from another computer cannot
    /// quietly bring one back into the list.
    #[serde(default)]
    forgotten: Vec<String>,
}

/// Where the pairing file lives: the same per-user place on every platform.
pub fn store_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Library/Application Support/GlideDesk").join("pairs.json");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("GlideDesk").join("pairs.json");
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("glidedesk").join("pairs.json");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config").join("glidedesk").join("pairs.json");
        }
    }
    PathBuf::from("pairs.json")
}

/// Where this install's TLS identity (certificate and key) is kept.
pub fn identity_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("identity.json");
    p
}

/// Where the screen arrangement is kept: the edge this computer shares with the other
/// one. Without it the pair would fall back to its default on every launch and could
/// come up mirrored, with the pointer crossing towards the wall.
pub fn layout_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("layout.json");
    p
}

/// Where the Files page's choices are kept: the folder this computer shares, whether
/// it is sharing, where received files go, and the direction switches. Without it a
/// restart made everyone pick the folder again.
pub fn files_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("files.json");
    p
}

/// Where the Bluetooth switches are kept. They are choices, not runtime state: a
/// switch that comes back off after every restart looks broken, and the person who
/// turned it on goes looking for the fault somewhere else.
pub fn net_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("net.json");
    p
}

fn yes() -> bool {
    true
}

/// The Files page choices as written to disk. Runtime fields (the transfer bar, the
/// peer's answer, the browse list) are deliberately not here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilesFile {
    #[serde(rename = "shareOn", default)]
    pub share_on: bool,
    #[serde(default)]
    pub folder: String,
    #[serde(rename = "mountMac", default)]
    pub mount_mac: bool,
    #[serde(rename = "receivedFolder", default)]
    pub received_folder: String,
    #[serde(default)]
    pub shortcuts: bool,
    #[serde(rename = "edgeDrag", default)]
    pub edge_drag: bool,
    #[serde(rename = "macDrags", default = "yes")]
    pub mac_drags: bool,
    #[serde(rename = "acceptFromMac", default = "yes")]
    pub accept_from_mac: bool,
    #[serde(rename = "dropToMac", default = "yes")]
    pub drop_to_mac: bool,
}

/// The text of a store file, without a leading byte-order mark.
///
/// This app writes these files as UTF-8 with no BOM, but they are also edited by other tools —
/// on Windows, PowerShell 5.1's `Set-Content -Encoding UTF8` puts a BOM in front, and a BOM makes
/// `serde_json` fail on its very first byte. That failure is silent by design (an unreadable
/// store means "no preferences yet"), which is right for a corrupt file and wrong for a BOM: on
/// 2026-11-17 a BOM in the PC's `pairs.json` dropped every pairing, so the app logged one warning
/// and then refused every device that dialled it (`T076`).
fn read_stripped(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.trim_start_matches('\u{feff}').to_string())
}

/// The last Files page choices, if any were ever made.
pub fn load_files() -> Option<FilesFile> {
    let path = files_path();
    let text = read_stripped(&path)?;
    match serde_json::from_str::<FilesFile>(&text) {
        Ok(f) => Some(f),
        Err(e) => {
            log::warn!("[Files] Ignoring unreadable {}: {}", path.display(), e);
            None
        }
    }
}

/// Remember the Files page choices, so a restart comes back sharing the same folder.
pub fn save_files(files: &crate::state::FilesState) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    let path = files_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = FilesFile {
        share_on: files.share_on,
        folder: files.smb.folder.clone(),
        mount_mac: files.mount_mac,
        received_folder: files.received_folder.clone(),
        shortcuts: files.shortcuts,
        edge_drag: files.edge_drag,
        mac_drags: files.mac_drags,
        accept_from_mac: files.accept_from_mac,
        drop_to_mac: files.drop_to_mac,
    };
    match serde_json::to_string_pretty(&file) {
        Ok(text) => write_atomic(&path, &text),
        Err(e) => log::warn!("[Files] Could not encode files store: {}", e),
    }
}

/// The Bluetooth switches as written to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetFile {
    #[serde(default)]
    pub ble: bool,
    #[serde(rename = "blePc", default)]
    pub ble_pc: bool,
    #[serde(rename = "bleWifiOff", default = "yes")]
    pub ble_wifi_off: bool,
}

/// The last Bluetooth choices, if any were ever made.
pub fn load_net() -> Option<NetFile> {
    let path = net_path();
    let text = read_stripped(&path)?;
    match serde_json::from_str::<NetFile>(&text) {
        Ok(n) => Some(n),
        Err(e) => {
            log::warn!("[Net] Ignoring unreadable {}: {}", path.display(), e);
            None
        }
    }
}

/// Remember the Bluetooth switches, so a restart comes back as the person left it.
pub fn save_net(net: &crate::state::NetState) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    let path = net_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = NetFile {
        ble: net.ble,
        ble_pc: net.ble_pc,
        ble_wifi_off: net.ble_wifi_off,
    };
    match serde_json::to_string_pretty(&file) {
        Ok(text) => write_atomic(&path, &text),
        Err(e) => log::warn!("[Net] Could not encode net store: {}", e),
    }
}

/// Where the pointer settings are kept: pointer speed, scroll direction, gestures
/// and edge resistance.
///
/// These are the person's preferences, not runtime state. They used to live only in
/// memory, so a slider that was moved came back at its old position after every
/// restart and looked like it had done nothing.
pub fn kvm_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("kvm.json");
    p
}

/// The KVM preferences kept across restarts (`kvm.json`).
///
/// The reference persists its whole `kvm` settings object (`TwinDesk/mac/store.js`, the `kvm` key
/// merged over `DEFAULT_SETTINGS`). This is that set minus the three fields that are not
/// preferences: `locked` is a momentary toggle, `pcSide` is owned by `layout.json`, and
/// `peerScreen` is learned from the other machine each session.
///
/// `#[serde(default)]` is on the container, so a `kvm.json` written by an older build — or one
/// with a key removed — fills the missing keys from `Default`, which is `KvmSettings::default()`.
/// That is what makes "absent" mean the old behaviour instead of `false` or `0.0`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KvmFile {
    pub speed: f32,
    #[serde(rename = "reverseScroll")]
    pub reverse_scroll: bool,
    pub gestures: bool,
    #[serde(rename = "resistanceMs")]
    pub resistance_ms: u32,
    pub mouse: bool,
    pub keyboard: bool,
    pub linked: bool,
    #[serde(rename = "beDriven")]
    pub be_driven: bool,
    #[serde(rename = "driveOther")]
    pub drive_other: bool,
    #[serde(rename = "hotkeySwitch")]
    pub hotkey_switch: bool,
    #[serde(rename = "lockScreen")]
    pub lock_screen: bool,
    pub ble: bool,
    #[serde(rename = "portalsOn")]
    pub portals_on: bool,
    #[serde(rename = "portalKeys")]
    pub portal_keys: String,
    #[serde(rename = "portalsByPeer")]
    pub portals_by_peer: std::collections::HashMap<String, Vec<crate::portals::PortalRule>>,
}

impl Default for KvmFile {
    /// Exactly the values `KvmSettings::default()` starts from, so a missing key in the file is
    /// the same thing as never having moved that control.
    fn default() -> Self {
        Self::from_settings(&crate::state::KvmSettings::default())
    }
}

impl KvmFile {
    /// The persisted subset of the live settings.
    pub fn from_settings(kvm: &crate::state::KvmSettings) -> Self {
        Self {
            speed: kvm.speed,
            reverse_scroll: kvm.reverse_scroll,
            gestures: kvm.gestures,
            resistance_ms: kvm.resistance_ms,
            mouse: kvm.mouse,
            keyboard: kvm.keyboard,
            linked: kvm.linked,
            be_driven: kvm.be_driven,
            drive_other: kvm.drive_other,
            hotkey_switch: kvm.hotkey_switch,
            lock_screen: kvm.lock_screen,
            ble: kvm.ble,
            portals_on: kvm.portals_on,
            portal_keys: kvm.portal_keys.clone(),
            portals_by_peer: kvm.portals_by_peer.clone(),
        }
    }

    /// Put the stored preferences back. The three fields this file does not hold are left alone:
    /// `locked` belongs to this session, `pcSide` to `layout.json`, `peerScreen` to the peer.
    pub fn apply(&self, kvm: &mut crate::state::KvmSettings) {
        kvm.speed = self.speed;
        kvm.reverse_scroll = self.reverse_scroll;
        kvm.gestures = self.gestures;
        kvm.resistance_ms = self.resistance_ms;
        kvm.mouse = self.mouse;
        kvm.keyboard = self.keyboard;
        kvm.linked = self.linked;
        kvm.be_driven = self.be_driven;
        kvm.drive_other = self.drive_other;
        kvm.hotkey_switch = self.hotkey_switch;
        kvm.lock_screen = self.lock_screen;
        kvm.ble = self.ble;
        kvm.portals_on = self.portals_on;
        if matches!(self.portal_keys.as_str(), "there" | "back" | "both") {
            kvm.portal_keys = self.portal_keys.clone();
        }
        kvm.portals_by_peer = self.portals_by_peer.clone();
    }
}

/// The last pointer settings, if any were ever made.
pub fn load_kvm() -> Option<KvmFile> {
    let path = kvm_path();
    let text = read_stripped(&path)?;
    match serde_json::from_str::<KvmFile>(&text) {
        Ok(k) => Some(k),
        Err(e) => {
            log::warn!("[KVM] Ignoring unreadable {}: {}", path.display(), e);
            None
        }
    }
}

/// Remember the pointer settings, so a restart comes back as the person left them.
pub fn save_kvm(kvm: &crate::state::KvmSettings) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    let path = kvm_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = KvmFile::from_settings(kvm);
    match serde_json::to_string_pretty(&file) {
        Ok(text) => write_atomic(&path, &text),
        Err(e) => log::warn!("[KVM] Could not encode pointer settings: {}", e),
    }
}

/// Where the App switches are kept. `state.rs` says these are kept "so switches survive a
/// restart", but until T082 nothing wrote them anywhere and every launch started from
/// `AppUiState::default()` — the popup switch turned off came back on after a restart.
pub fn app_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("app.json");
    p
}

/// The App switches as written to disk. Only choices belong here: a field that is learned
/// from the other computer or is true only while something runs would fight the code that
/// owns it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppFile {
    pub hud: bool,
}

impl Default for AppFile {
    /// The same values `AppUiState::default()` starts from, so a missing key in the file
    /// means the default behaviour rather than `false`.
    fn default() -> Self {
        Self::from_state(&crate::state::AppUiState::default())
    }
}

impl AppFile {
    pub fn from_state(app: &crate::state::AppUiState) -> Self {
        Self { hud: app.hud }
    }

    pub fn apply(&self, app: &mut crate::state::AppUiState) {
        app.hud = self.hud;
    }
}

/// The last App switches, if any were ever moved.
pub fn load_app() -> Option<AppFile> {
    let path = app_path();
    let text = read_stripped(&path)?;
    match serde_json::from_str::<AppFile>(&text) {
        Ok(a) => Some(a),
        Err(e) => {
            log::warn!("[App] Ignoring unreadable {}: {}", path.display(), e);
            None
        }
    }
}

/// Remember the App switches, so a restart comes back as the person left them.
pub fn save_app(app: &crate::state::AppUiState) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    let path = app_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = AppFile::from_state(app);
    match serde_json::to_string_pretty(&file) {
        Ok(text) => write_atomic(&path, &text),
        Err(e) => log::warn!("[App] Could not encode the App switches: {}", e),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LayoutFile {
    #[serde(default = "default_layout_side")]
    side: String,
    #[serde(default)]
    along: f64,
    /// Which device is behind each side (`mesh/edges.rs`). Absent in files written before the
    /// mesh, which is why it defaults: an older file must still load, and an older build must
    /// still find the `side`/`along` it expects.
    #[serde(default)]
    edges: crate::mesh::Edges,
}

fn default_layout_side() -> String {
    // Matches LayoutState::default: Windows keeps the pointer's right edge, a Mac the
    // left one, so the two screens meet where they physically sit.
    if cfg!(target_os = "windows") {
        "right".to_string()
    } else {
        "left".to_string()
    }
}

/// The last arrangement chosen, if one was ever chosen: the two-device seam and the per-device
/// edges, which share the file so a restart comes back on the same screen.
pub fn load_layout() -> Option<(String, f64, crate::mesh::Edges)> {
    let text = read_stripped(&layout_path())?;
    match serde_json::from_str::<LayoutFile>(&text) {
        Ok(f) => Some((f.side, f.along, f.edges.normalize())),
        Err(e) => {
            log::warn!("[Layout] Ignoring unreadable layout file: {}", e);
            None
        }
    }
}

/// Remember the arrangement, so a restart comes back on the same edge.
///
/// Both halves are written every time: writing the seam without the edges would silently drop
/// every device the person placed, the next time anything touched the seam.
pub fn save_layout(side: &str, along: f64, edges: &crate::mesh::Edges) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    let path = layout_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = LayoutFile { side: side.to_string(), along, edges: edges.clone() };
    if let Ok(text) = serde_json::to_string_pretty(&file) {
        write_atomic(&path, &text);
    }
}

/// Every device this app has paired with besides the primary one, from the last run.
///
/// The primary `paired` slot is read on its own (`load`) and is deliberately not repeated here: a
/// device in both slots would be dialled twice and written back twice. An entry that does name
/// the primary is dropped, which also tidies a file written before this rule existed.
pub fn load_peers() -> Vec<PairedPeer> {
    let f = read_file();
    let primary_id = f.paired.as_ref().map(|p| p.mac_id.clone()).unwrap_or_default();
    unique_peers(f.peers)
        .into_iter()
        .filter(|p| !p.mac_id.eq_ignore_ascii_case(&primary_id))
        .collect()
}

/// One entry per device, in the order they were met.
fn unique_peers(peers: Vec<StoredPeer>) -> Vec<PairedPeer> {
    let mut out: Vec<PairedPeer> = Vec::with_capacity(peers.len());
    for stored in peers {
        let peer = stored.into_peer();
        if peer.mac_id.is_empty() {
            continue;
        }
        if out.iter().any(|p| p.mac_id.eq_ignore_ascii_case(&peer.mac_id)) {
            continue;
        }
        out.push(peer);
    }
    out
}

/// Remember every paired device. The rest of the file is left exactly as it was.
pub fn save_peers(peers: &[PairedPeer]) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    with_file_lock(|| {
        let mut file = read_file();
        file.peers = peers.iter().map(StoredPeer::from).collect();
        write_file(&file);
    });
}

/// The devices the person removed here, from the last run.
pub fn load_forgotten() -> Vec<String> {
    read_file().forgotten
}

/// Remember the devices the person removed, so a roster update cannot reintroduce one.
pub fn save_forgotten(ids: &[String]) {
    if cfg!(test) {
        return;
    }
    with_file_lock(|| {
        let mut file = read_file();
        file.forgotten = ids.to_vec();
        write_file(&file);
    });
}

fn write_file(file: &PairFile) {
    let path = store_path();
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            log::warn!("[Pairs] Could not create {}: {}", dir.display(), e);
            return;
        }
    }
    match serde_json::to_string_pretty(file) {
        Ok(text) => write_atomic(&path, &text),
        Err(e) => log::warn!("[Pairs] Could not encode pair store: {}", e),
    }
}

fn read_file() -> PairFile {
    let path = store_path();
    let Some(text) = read_stripped(&path) else {
        return PairFile::default();
    };
    match serde_json::from_str::<PairFile>(&text) {
        Ok(f) => f,
        Err(e) => {
            log::warn!("[Pairs] Ignoring unreadable {}: {}", path.display(), e);
            PairFile::default()
        }
    }
}

/// The paired computer and the fingerprints already trusted, from the last run.
pub fn load() -> (Option<PairedPeer>, HashMap<String, String>) {
    let f = read_file();
    (f.paired.map(StoredPeer::into_peer), f.peer_fingerprints)
}

/// Write both back. Called whenever either changes (paired, forgotten, fingerprint learned).
pub fn save(paired: &Option<PairedPeer>, fingerprints: &HashMap<String, String>) {
    // The peers and the forgotten list are written by functions of their own: read them back
    // first so saving the primary pair does not erase them.
    with_file_lock(|| {
        let previous = read_file();
        let file = PairFile {
            paired: paired.as_ref().map(StoredPeer::from),
            peer_fingerprints: fingerprints.clone(),
            peers: previous.peers,
            forgotten: previous.forgotten,
        };
        write_file(&file);
    });
}

/// Where the projection window was last put by hand (`projection.rs`). One frame per kind of
/// stream: a phone and the other computer's screen are different shapes and usually live in
/// different places.
pub fn projection_path() -> PathBuf {
    let mut p = store_path();
    p.set_file_name("projection.json");
    p
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectionFile {
    pub phone: Option<crate::projection::Rect>,
    pub computer: Option<crate::projection::Rect>,
}

impl ProjectionFile {
    pub fn get(&self, kind: crate::projection::Kind) -> Option<crate::projection::Rect> {
        match kind {
            crate::projection::Kind::Phone => self.phone,
            crate::projection::Kind::Computer => self.computer,
        }
    }
}

pub fn load_projection() -> Option<ProjectionFile> {
    let path = projection_path();
    let text = read_stripped(&path)?;
    match serde_json::from_str::<ProjectionFile>(&text) {
        Ok(f) => Some(f),
        Err(e) => {
            log::warn!("[Projection] Ignoring unreadable {}: {}", path.display(), e);
            None
        }
    }
}

pub fn save_projection(kind: crate::projection::Kind, frame: crate::projection::Rect) {
    if cfg!(test) {
        return; // tests never touch the developer's real files
    }
    with_file_lock(|| {
        let mut file = load_projection().unwrap_or_default();
        match kind {
            crate::projection::Kind::Phone => file.phone = Some(frame),
            crate::projection::Kind::Computer => file.computer = Some(frame),
        }
        match serde_json::to_string_pretty(&file) {
            Ok(text) => write_atomic(&projection_path(), &text),
            Err(e) => log::warn!("[Projection] Could not encode the window frame: {}", e),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_peer_keeps_the_token_that_the_window_never_sees() {
        let peer = PairedPeer {
            mac_id: "peer-1".to_string(),
            mac_name: "VASANTH".to_string(),
            os: "Windows".to_string(),
            address: Some("192.168.4.11".to_string()),
            token: Some("secret".to_string()),
            tls_fingerprint: Some("AA:BB".to_string()),
        };
        // The window's copy hides the token...
        let visible = serde_json::to_value(&peer).unwrap();
        assert!(visible.get("token").is_none());
        // ...but the stored copy round-trips it.
        let stored = serde_json::to_string(&StoredPeer::from(&peer)).unwrap();
        assert!(stored.contains("secret"));
        let back: StoredPeer = serde_json::from_str(&stored).unwrap();
        let back = back.into_peer();
        assert_eq!(back.token.as_deref(), Some("secret"));
        assert_eq!(back.mac_id, "peer-1");
    }

    #[test]
    fn missing_file_is_simply_no_pairs() {
        let f = PairFile::default();
        assert!(f.paired.is_none());
        assert!(f.peer_fingerprints.is_empty());
    }

    fn stored(id: &str, token: &str) -> StoredPeer {
        StoredPeer {
            mac_id: id.to_string(),
            mac_name: id.to_uppercase(),
            os: "win".to_string(),
            address: None,
            token: Some(token.to_string()),
            tls_fingerprint: None,
        }
    }

    #[test]
    fn the_list_has_one_entry_per_device() {
        // Two sightings of the same phone in the list (a reconnect that learned it again) must
        // not become two rows, and two dials, on the next launch.
        let peers = unique_peers(vec![stored("PHONE", "tok-old"), stored("phone", "tok-new")]);
        assert_eq!(peers.len(), 1, "one entry per device");
        assert_eq!(peers[0].token.as_deref(), Some("tok-old"), "the first sighting is kept");
    }

    #[test]
    fn the_primary_slot_is_not_repeated_in_the_list() {
        // Found on the desk: the phone was in the primary slot at its loopback address and again
        // in the list at its Wi-Fi one, so the same device was written twice and dialled twice.
        let mut f = PairFile {
            paired: Some(stored("phone", "tok-phone")),
            ..Default::default()
        };
        f.peers = vec![stored("phone", "tok-phone"), stored("desktop", "tok-desktop")];
        let primary_id = f.paired.as_ref().map(|p| p.mac_id.clone()).unwrap_or_default();
        let peers: Vec<PairedPeer> = unique_peers(f.peers)
            .into_iter()
            .filter(|p| !p.mac_id.eq_ignore_ascii_case(&primary_id))
            .collect();
        assert_eq!(peers.len(), 1, "only the other device is listed");
        assert_eq!(peers[0].mac_id, "desktop");
    }

    #[test]
    fn a_peer_without_an_id_is_skipped() {
        let peers = unique_peers(vec![stored("", "tok"), stored("desktop", "tok-desktop")]);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].mac_id, "desktop");
    }

    #[test]
    fn net_store_keeps_the_switches_and_defaults_the_rest() {
        // A file written before a switch existed still loads, with that switch at
        // its default, so an upgrade does not turn Bluetooth on by surprise.
        let old: NetFile = serde_json::from_str(r#"{"ble":true}"#).unwrap();
        assert!(old.ble);
        assert!(!old.ble_pc, "companions stay off until switched on");
        assert!(old.ble_wifi_off, "Bluetooth off on Wi-Fi is the default");

        let all: NetFile =
            serde_json::from_str(r#"{"ble":true,"blePc":true,"bleWifiOff":false}"#).unwrap();
        assert!(all.ble && all.ble_pc && !all.ble_wifi_off);
    }

    #[test]
    fn every_kvm_preference_survives_a_round_trip() {
        // §T026: `kvm.json` held four of the switches, so the Keyboard tab's and the Cursor
        // tab's other controls came back at their defaults after every restart even though the
        // page had written them. This parses what `save_kvm` writes and applies it, which is the
        // whole path minus the file system.
        let mut kvm = crate::state::KvmSettings::default();
        kvm.speed = 1.75;
        kvm.reverse_scroll = true;
        kvm.gestures = false;
        kvm.resistance_ms = 250;
        kvm.mouse = false;
        kvm.keyboard = false;
        kvm.linked = false;
        kvm.be_driven = false;
        kvm.drive_other = false;
        kvm.hotkey_switch = true;
        kvm.lock_screen = false;
        kvm.ble = false;

        // Not preferences: writing them must not put them in the file at all.
        kvm.locked = true;
        kvm.pc_side = Some("top".to_string());
        kvm.peer_screen = Some((2560.0, 1440.0));

        let text = serde_json::to_string(&KvmFile::from_settings(&kvm)).expect("encode kvm.json");
        let parsed: KvmFile = serde_json::from_str(&text).expect("decode kvm.json");

        let mut back = crate::state::KvmSettings::default();
        parsed.apply(&mut back);

        assert_eq!(back.speed, 1.75);
        assert!(back.reverse_scroll);
        assert!(!back.gestures);
        assert_eq!(back.resistance_ms, 250);
        assert!(!back.mouse);
        assert!(!back.keyboard);
        assert!(!back.linked);
        assert!(!back.be_driven);
        assert!(!back.drive_other);
        assert!(back.hotkey_switch);
        assert!(!back.lock_screen);
        assert!(!back.ble);

        // The three fields the file does not own keep what the session had.
        assert!(!back.locked, "`locked` is a momentary toggle, not a stored preference");
        assert_eq!(
            back.pc_side,
            crate::state::KvmSettings::default().pc_side,
            "`pc_screen` is stored in layout.json"
        );
        assert_eq!(back.peer_screen, None, "the peer's size is learned each session");

        for absent in ["locked", "pcSide", "peerScreen"] {
            assert!(
                !text.contains(absent),
                "{absent} must not be written to kvm.json: {text}"
            );
        }
    }

    #[test]
    fn a_kvm_json_from_before_a_switch_existed_still_loads() {
        // The file this replaces had exactly these four keys. Every key added since must default
        // to the old behaviour, not to `false` — an upgrade must not silently stop input sharing.
        let old = r#"{"speed":1.5,"reverseScroll":true,"gestures":false,"resistanceMs":40}"#;
        let file: KvmFile = serde_json::from_str(old).expect("the old file still parses");

        assert_eq!(file.speed, 1.5);
        assert!(file.reverse_scroll);
        assert!(!file.gestures);
        assert_eq!(file.resistance_ms, 40);
        assert!(file.mouse, "absent `mouse` is the default, not off");
        assert!(file.keyboard);
        assert!(file.linked);
        assert!(file.be_driven);
        assert!(file.drive_other);
        assert!(!file.hotkey_switch);
        assert!(file.lock_screen);
        assert!(file.ble);

        let mut kvm = crate::state::KvmSettings::default();
        crate::state::apply_input_sharing(&mut kvm, false);
        file.apply(&mut kvm);
        assert!(kvm.linked && kvm.mouse, "the stored value is what wins");
    }

    #[test]
    fn a_pairs_file_with_a_byte_order_mark_still_loads() {
        // `T076`, found on the Windows PC: PowerShell 5.1 writes UTF-8 with a BOM by default, and
        // `serde_json` refuses the first byte. The whole pairing file was dropped — every peer
        // became "unauthenticated" — while the app's only trace was one warning at startup.
        let dir = std::env::temp_dir().join(format!(
            "glidedesk-bom-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pairs.json");
        let body = r#"{"paired":{"macId":"vasanth","token":"BEAM_AUTH_V1:aa:bb"}}"#;
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(body.as_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let text = read_stripped(&path).expect("a file with a BOM is still a file");
        let parsed: PairFile = serde_json::from_str(&text).expect("the BOM is not part of the JSON");
        let paired = parsed.paired.expect("the pairing survived");
        assert_eq!(paired.token.as_deref(), Some("BEAM_AUTH_V1:aa:bb"));
        assert_eq!(paired.mac_id, "vasanth");

        // A BOM-free file is unchanged, byte for byte.
        std::fs::write(&path, body).unwrap();
        assert_eq!(read_stripped(&path).as_deref(), Some(body));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_switch_round_trips_through_the_store_file() {
        // T082: the General page's switch is a choice. The file is the only thing that
        // survives a restart, so a switch turned off has to come back off.
        let mut off = crate::state::AppUiState::default();
        off.hud = false;
        let text = serde_json::to_string(&AppFile::from_state(&off)).unwrap();
        let back: AppFile = serde_json::from_str(&text).unwrap();
        let mut loaded = crate::state::AppUiState::default();
        back.apply(&mut loaded);
        assert!(!loaded.hud, "a switch stored as off must load as off");

        // A file written before the key existed, or emptied by hand, keeps the default
        // instead of reading as `false` — the same rule `kvm.json` follows.
        let older: AppFile = serde_json::from_str("{}").unwrap();
        assert!(older.hud);
        assert!(AppFile::default().hud);
    }

    #[test]
    fn a_store_file_is_replaced_whole_and_never_left_public() {
        // Every store used a bare `fs::write`, which truncates in place: a crash left half a
        // file and `load_*` then replaced the person's settings with defaults. The temporary is
        // written beside and renamed over the target, so a reader sees the old file or the new
        // one and nothing in between.
        let dir = std::env::temp_dir().join(format!("gd-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("pairs.json");

        write_atomic(&path, "{\"one\":1}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"one\":1}");
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "the temporary must not be left behind");

        // Replacing an existing file keeps working, and the result is the new text only.
        write_atomic(&path, "{\"two\":2}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"two\":2}");

        // The directory did not exist: `write_atomic` creates it.
        let nested = dir.join("nested").join("files.json");
        write_atomic(&nested, "{}");
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "{}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // `pairs.json` holds the tokens that prove a peer; no other local user may read it.
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "store files are private to their owner");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
