// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Tauri v2 + Rust: Phase 2 Async Networking & Mesh Engine
// Replaces Node.js WebSocket with native async Tokio + Tungstenite (zero-GC latency, bounded backpressure).

use crate::state::{AppState, PeerInfo};
use crate::proto::v1 as proto_gen;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::accept_async;
use crate::transport::route::select_transport;

pub const DEFAULT_PORT: u16 = 47800;
pub const DISCOVERY_PORT: u16 = 47801;
pub const BEACON_INTERVAL: Duration = Duration::from_millis(2000);
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(12000);

/// A UDP socket bound to an arbitrary free port on every interface.
///
/// Two unrelated jobs needed one: `is_own_listen_addr` asks the routing table which source
/// address this machine would use, and Wake-on-LAN broadcasts its magic packet. Both wrote
/// `bind("0.0.0.0:0")` themselves, so the bind lives here once and a change lands in both.
pub(crate) fn ephemeral_udp_socket() -> std::io::Result<std::net::UdpSocket> {
    std::net::UdpSocket::bind("0.0.0.0:0")
}

/// Would dialling `ip:port` reach this computer's own listening socket?
///
/// Pairing with ourselves is not obviously wrong-looking: both ends of the socket
/// are this process, so the handshake matches itself and every pointer move and
/// clipboard change comes straight back. A peer that reached us through a
/// translation layer (a virtual machine, a container, a port forward) records the
/// translated source address — often `127.0.0.1` — as its address, so the next
/// reconnect would otherwise dial our own port.
fn is_own_listen_addr(ip: &str, port: u16) -> bool {
    if port != DEFAULT_PORT {
        return false;
    }
    let Ok(target) = ip.parse::<std::net::IpAddr>() else {
        return false;
    };
    // Our server binds 0.0.0.0, which includes every loopback address.
    if target.is_loopback() {
        return true;
    }
    // And every address of ours: ask the routing table which source it would use.
    ephemeral_udp_socket()
        .ok()
        .and_then(|s| {
            // UDP `connect` sends nothing; it only picks the route.
            s.connect("192.0.2.1:9").ok()?;
            s.local_addr().ok()
        })
        .map(|local| local.ip() == target)
        .unwrap_or(false)
}

/// Parse the address a dial was made to, or say why it is not one.
///
/// The old code fell back to `0.0.0.0:0`, which every later comparison would miss and which
/// made the session untraceable back to the device the person named. If the address cannot be
/// turned into a host and port after a connection was made to it, that is worth an error, not a
/// silent placeholder.
fn resolve_dial_addr(target_addr: &str) -> Result<std::net::SocketAddr, String> {
    let bare = target_addr
        .trim_start_matches("ws://")
        .trim_start_matches("wss://");
    bare.parse::<std::net::SocketAddr>()
        .or_else(|_| {
            let host = bare.split(':').next().unwrap_or(bare);
            format!("{}:{}", host, DEFAULT_PORT).parse::<std::net::SocketAddr>()
        })
        .map_err(|_| format!("Cannot work out the host and port of {}", target_addr))
}

/// Pointer-motion coalescing.
const MOTION_BACKLOG_LIMIT: u64 = 64 * 1024;
const MOTION_MAX_WAIT: Duration = Duration::from_millis(16);
const MOTION_RETRY_MS: u64 = 2;

/// How many messages may be waiting before a screen frame is skipped.
///
/// Screen frames are the only traffic that can be thrown away without anyone
/// noticing: every one is replaced a moment later by the next capture, while a
/// pointer move held behind a queue of them is felt immediately. A slow link used
/// to let the queue fill with frames, and the pointer then crawled on the other
/// computer even though the moves themselves were tiny.
const SCREEN_MAX_BACKLOG: usize = 4;

/// Peer ids are host names; macOS uses typographic apostrophes in some names while
/// the same computer can report a straight one elsewhere. Compare them leniently.
fn same_peer_id(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        s.trim()
            .chars()
            .map(|c| match c {
                '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{2032}' => '\'',
                '\u{201C}' | '\u{201D}' => '"',
                _ => c,
            })
            .collect::<String>()
            .to_lowercase()
    }
    a.eq_ignore_ascii_case(b) || norm(a) == norm(b)
}

/// Which pipeline a phone `file.*` packet belongs to.
///
/// The decision is a pure function of the type so it can be tested without an app handle: a whole
/// family of packets once reached the dispatcher's `_ =>` and nothing said so (**T089**).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FileRoute {
    /// `file.offer`, `file.chunk`, `file.end`: bytes landing on this computer.
    Receive,
    /// `file.accept`, `file.refuse`, `file.done`: this computer's answers about what it offered.
    Send,
    /// `file.cancel`: either side may cancel, and neither pipeline knows which side holds it.
    Both,
    /// `file.pull`: fast files, which this build does not serve.
    Pull,
    /// Not a phone file packet.
    No,
}

pub fn file_route(t: &str) -> FileRoute {
    match t {
        "file.offer" | "file.chunk" | "file.end" => FileRoute::Receive,
        "file.accept" | "file.refuse" | "file.done" => FileRoute::Send,
        "file.cancel" => FileRoute::Both,
        "file.pull" => FileRoute::Pull,
        _ => FileRoute::No,
    }
}

/// Whether a phone `file.*` packet may be handled on this session.
///
/// The file family is answered before the dispatcher's default-deny arm, so it used to be the one
/// set of packets that skipped the authentication gate entirely: any host that reached the port
/// could offer bytes and have them written into the received folder. A pipeline has no session of
/// its own to check against — `FileIn` only knows its files — so the rule lives here, beside the
/// routing decision.
pub fn phone_file_allowed(authenticated: bool) -> bool {
    authenticated
}

/// A wire-supplied identifier reduced to something that can only ever be one path component.
///
/// `batch_id` and `file_id` name a file in the transfer temp directory, and both arrive from the
/// peer. A value like `../../x` is a path, not an id, so anything outside this whitelist becomes
/// `_`: the result can never contain a separator, a parent segment or a leading dot, and it is
/// never empty.
pub fn safe_file_token(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if out.is_empty() {
        out.push('x');
    }
    out
}

/// Where `files.chunk` writes while a batch is arriving.
///
/// One function for the three places that need the path (`files.batch` registers it,
/// `files.chunk` and `files.done` fall back to it when the batch is not in the registry), so the
/// name a chunk is written to is always the name the batch was opened with.
fn transfer_part_path(batch_id: &str, file_id: &str) -> std::path::PathBuf {
    crate::transport::transfer::default_temp_dir().join(format!(
        "{}_{}.part",
        safe_file_token(batch_id),
        safe_file_token(file_id)
    ))
}

/// Whether a `files.chunk` may be written at `offset`.
///
/// `written` is how many bytes this file already has, and `total` is what the batch declared.
/// A range past the declared size would grow the file beyond what was agreed, and a gap would
/// leave zeros in the middle of it. A range that starts before `written` but ends after it would
/// rewrite bytes the receiver already accepted under a different chunk, so it is refused too.
/// A pure re-send (`end <= written`) stays allowed: the sender retries the same chunk when its
/// acknowledgement is lost.
pub fn chunk_fits(offset: u64, len: u64, written: u64, total: u64) -> bool {
    let Some(end) = offset.checked_add(len) else {
        return false;
    };
    end <= total && (offset == written || end <= written)
}

/// The answer to a `file.pull` this build cannot serve (`Files.kt` falls back to `file.offer`).
///
/// Answering beats silence: a sender waiting for a stream that never opens has no way to tell a
/// slow start from a refusal.
pub fn file_pull_refusal(pkt: &WireMessage) -> WireMessage {
    WireMessage {
        t: "file.pull".to_string(),
        id: pkt.id.clone(),
        failed: Some(true),
        ..Default::default()
    }
}

/// The debug line for a packet no arm answered. One function because the type name in it is what
/// diagnoses a missing family, and a test asserts on the exact sentence (`SC-006`).
pub fn unhandled_packet_line(t: &str) -> String {
    format!("[Wire] {} was not handled", t)
}

/// The hub answers arm: the page sees every answer, and the Rust broker gets the one it asked for.
///
/// `claim` and `emit` are given the same packet, in that order, because claiming an answer must
/// never take it off the page: a listing the mount asked for is also a listing a page may be
/// waiting on, and the reference forwards every answer to its windows
/// (`a_claimed_answer_is_still_forwarded_to_the_page`).
pub(crate) fn route_hub_answer(
    pkt: &WireMessage,
    claim: impl FnOnce(&WireMessage) -> bool,
    emit: impl FnOnce(serde_json::Value),
) {
    claim(pkt);
    if let Ok(value) = serde_json::to_value(pkt) {
        emit(value);
    }
}

/// Hand a hub answer to the broker, if one is managed and somebody is waiting for this key.
///
/// One function for both arms that can answer a Rust waiter: the hub answers above, and the
/// phone's `files.done` (a batch's end, which is how a PUT on the mounted drive learns it landed).
fn claim_hub_answer(app: &AppHandle, pkt: &WireMessage) -> bool {
    match app.try_state::<Arc<crate::phone::broker::HubBroker>>() {
        Some(broker) => broker.deliver(pkt).is_some(),
        None => false,
    }
}

pub fn current_os() -> &'static str {
    #[cfg(target_os = "macos")]
    return "mac";
    #[cfg(target_os = "linux")]
    return "linux";
    #[cfg(target_os = "windows")]
    return "win";
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    return "win";
}

pub enum ServerStream {
    Plain(TcpStream),
    Tls(tokio_rustls::server::TlsStream<TcpStream>),
}

impl tokio::io::AsyncRead for ServerStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ServerStream::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            ServerStream::Tls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for ServerStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ServerStream::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            ServerStream::Tls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ServerStream::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            ServerStream::Tls(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ServerStream::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            ServerStream::Tls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub enum ClientStream {
    Plain(TcpStream),
    Tls(tokio_rustls::client::TlsStream<TcpStream>),
}

impl tokio::io::AsyncRead for ClientStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ClientStream::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            ClientStream::Tls(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for ClientStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ClientStream::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            ClientStream::Tls(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ClientStream::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            ClientStream::Tls(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            ClientStream::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            ClientStream::Tls(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub async fn dial_peer_client(
    target_addr: &str,
    expected_fingerprint: Option<&str>,
    peer_id: Option<&str>,
    allow_plaintext: bool,
) -> Result<(tokio_tungstenite::WebSocketStream<ClientStream>, Option<String>), String> {
    let decision = crate::transport::tls::decide_client_transport(
        target_addr,
        expected_fingerprint,
        allow_plaintext,
    )?;

    match decision {
        crate::transport::tls::ClientTransportDecision::Tls { wss_url, host, port, expected_fingerprint } => {
            let tcp_stream = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| format!("Failed to connect to {}:{}: {}", host, port, e))?;
            tcp_stream.set_nodelay(true).ok();

            let captured = Arc::new(parking_lot::Mutex::new(None));
            let client_config = crate::transport::tls::create_pinned_client_config_with_peer(
                expected_fingerprint.as_deref().unwrap_or(""),
                peer_id,
                Some(Arc::clone(&captured)),
            );

            let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
            let server_name = rustls::pki_types::ServerName::try_from("glidedesk.local")
                .map_err(|e| format!("Invalid TLS server name: {}", e))?;

            let tls_stream = match connector.connect(server_name, tcp_stream).await {
                Ok(s) => s,
                Err(e) => {
                    let err_msg = e.to_string();
                    if err_msg.contains("certificate fingerprint changed") {
                        return Err(err_msg);
                    }
                    if !allow_plaintext {
                        return Err("peer does not support encrypted transport; refusing plaintext".to_string());
                    }
                    log::warn!(
                        "[NetworkManager] TLS handshake failed ({}); falling back to plaintext because allow_plaintext=true",
                        e
                    );
                    let plain_tcp = TcpStream::connect((host.as_str(), port)).await
                        .map_err(|pe| format!("Plaintext fallback connect failed: {}", pe))?;
                    plain_tcp.set_nodelay(true).ok();
                    let ws_url = format!("ws://{}:{}", host, port);
                    let (ws, _) = tokio_tungstenite::client_async(ws_url, ClientStream::Plain(plain_tcp))
                        .await
                        .map_err(|we| format!("Plaintext WebSocket handshake failed: {}", we))?;
                    return Ok((ws, None));
                }
            };

            let (ws, _) = tokio_tungstenite::client_async(wss_url, ClientStream::Tls(tls_stream))
                .await
                .map_err(|e| format!("WebSocket handshake over TLS failed: {}", e))?;

            let established_fp = captured.lock().clone();
            Ok((ws, established_fp))
        }
        crate::transport::tls::ClientTransportDecision::Plaintext { ws_url, host, port } => {
            let tcp_stream = TcpStream::connect((host.as_str(), port))
                .await
                .map_err(|e| format!("Failed to connect to {}:{}: {}", host, port, e))?;
            tcp_stream.set_nodelay(true).ok();
            let (ws, _) = tokio_tungstenite::client_async(ws_url, ClientStream::Plain(tcp_stream))
                .await
                .map_err(|e| format!("WebSocket handshake failed: {}", e))?;
            Ok((ws, None))
        }
    }
}

pub fn hex_to_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .filter_map(|i| {
            if i + 2 <= hex.len() {
                u8::from_str_radix(&hex[i..i + 2], 16).ok()
            } else {
                None
            }
        })
        .collect()
}

pub fn random_hex(bytes_count: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes_count];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn commit_of(nonce_hex: &str) -> String {
    use sha2::{Digest, Sha256};
    let bytes = hex_to_bytes(nonce_hex);
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    format!("{:x}", hasher.finalize())
}

/// The six digits both computers show, from inputs that are the same on both sides:
/// `host_fp` is the *host's* TLS certificate fingerprint — the host knows it locally, the guest
/// sees it on the wire during the handshake — `guest_nonce` is the guest's nonce (nw) and
/// `host_nonce` the host's (nm). Hashing each side's own fingerprint instead made the two
/// windows show different codes, so "Codes match" could never be pressed honestly.
pub fn pair_code(host_fp: &str, guest_nonce: &str, host_nonce: &str) -> String {
    sas_code(host_fp, guest_nonce, host_nonce)
}

pub fn sas_code(fp: &str, nw_hex: &str, nm_hex: &str) -> String {
    use sha2::{Digest, Sha256};
    let norm_fp = fp.replace(':', "").to_lowercase();
    let fp_bytes = hex_to_bytes(&norm_fp);
    let nw_bytes = hex_to_bytes(nw_hex);
    let nm_bytes = hex_to_bytes(nm_hex);

    let mut hasher = Sha256::new();
    hasher.update(b"macshare-sas-v1");
    hasher.update(&fp_bytes);
    hasher.update(&nw_bytes);
    hasher.update(&nm_bytes);
    let digest = hasher.finalize();

    let val = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    format!("{:06}", val % 1_000_000)
}

#[derive(Clone)]
pub struct PendingPairSession {
    pub role: String, // "host" | "guest"
    pub peer_id: String,
    pub peer_name: String,
    pub peer_os: String,
    pub nw: Option<String>,
    pub nm: Option<String>,
    pub commit: Option<String>,
    /// The peer's certificate fingerprint: on the guest, the one seen in the TLS handshake
    /// (the host's, whether or not its `pair.nonce` says the same); on the host, the one the
    /// guest claims. The pairing code hashes the host's real certificate, so a machine in the
    /// middle (whose certificate the guest would see instead) makes the two codes differ.
    pub peer_fp: Option<String>,
    pub code: Option<String>,
    pub confirmed: bool,
    pub allowed: bool,
    pub tx: mpsc::Sender<WireMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireFileItem {
    pub file_id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// One device in a `mesh.roster` message: enough for a peer that has no session with it to list it.
///
/// Advisory metadata only (`contracts/wire.md`): a name and a system, never a token and never an
/// address. Trust comes from `pairs.json`; this is what makes a device appear on a screen it was
/// never paired with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRosterMember {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

/// The `files` key carries two unrelated payloads, because two features share the name:
/// a `files.batch` lists file names, while the phone's `hub.state` reports that capability as
/// `{perm, …}`. Parsing it as whichever shape arrived keeps one field instead of inventing a
/// second spelling the phone would have to match.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FilesField {
    Names(Vec<String>),
    Hub(serde_json::Value),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireMessage {
    pub t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx: Option<i32>,           // Fast file transfer capability (fx2)
    /// The sender speaks the multi-device mesh (`hello`, `welcome`): it understands pooled stamps
    /// and addressed mesh messages, so it can be sent them and asked to relay.
    ///
    /// Announced on every hello, not only once two devices are connected: the connection that
    /// makes the mesh active is the one that has to carry it. An older app ignores the field and
    /// stays `mesh: false` here, which is why it is never sent a stamped relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<bool>,

    // Mesh Pooling Stamps (Pool)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub o: Option<String>,         // Origin device id
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s: Option<u64>,            // Origin sequence number
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub d: Option<Vec<String>>,    // Direct links of the origin
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,            // Hop count
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,    // Targeted device ID (e.g. phone remote)

    // The phone's `hub.state` answer (`Hub.kt sendState`): one object per capability, each
    // carrying the phone's own `perm`, plus the Bluetooth picture and whether it may draw
    // overlays. Kept as raw values so a phone that grows a field is understood instead of
    // silently truncated — `UI.hubReady` reads `perm[what].perm` and nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bt: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opens: Option<bool>,

    // Multi-device mesh fields (../docs/mesh.md, ../specs/001-multi-device-mesh/contracts/wire.md).
    // All optional, and only emitted while two or more devices are connected: with one device the
    // wire must be exactly what it was before the mesh (`mesh::strip_if_dormant` enforces it).
    /// This handover's number, monotonic per machine. Absent means the oldest possible route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<u64>,
    /// The device a `kvm.next` or a roster entry is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// A `kvm.take` wants the pointer, not only the keyboard. Absent means wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mouse: Option<bool>,
    /// A `kvm.take` wants keys too. Absent means wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<bool>,
    /// The taker asks the receiver to drive a third device on its behalf (not used for phones).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// The peer's roster revision, so a stale update is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reckon: Option<u64>,
    /// Why a `kvm.refuse` was sent (`not_allowed`, `busy`, `not_connected`, `not_ready`), or why a
    /// `file.refuse` refused an offer (`not_allowed`, `too_big`, `bad_message`, `not_expected`,
    /// `cancelled`). Shown on the page as the reason, never invented by this side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// A `mesh.roster`: the sender's direct links, as device ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<Vec<String>>,
    /// A `mesh.roster`: the devices in `peers`, named, so a device without a session with them can
    /// still list them ("pair once, meet everyone").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<WireRosterMember>>,

    // Input / KVM fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vk: Option<u32>,
    /// What this key types on the sender's layout (`ch`) and the language of the input method it
    /// is typed through (`im`), both read by `inject_key`.
    ///
    /// Receive-only in this build: the reference tags each key it captures from a helper that
    /// reports the layout (`shared/keylayout.js` `KeyLayout.tag`), and nothing here does — there
    /// is no helper on the capture side, so every key travels as its physical place and the other
    /// computer types it with its own layout, which is exactly what a peer that sends no `ch`
    /// gets. `tx` (the letter another alphabet's key types, typed as it is) is not understood at
    /// all, so it is not a field here: it lands in `extra` and is ignored like any unknown key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub im: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mods: Option<u32>,
    /// Where along the screen edge the other computer's pointer entered, 0..1.
    /// Older peers omit it; the pointer then starts in the middle of the edge.
    #[serde(default, rename = "edgeAt", skip_serializing_if = "Option::is_none")]
    pub edge_at: Option<f64>,
    /// The sending computer's whole desktop size, in the units its pointer
    /// works in. Sent with `hello`, `welcome` and `kvm.layout`, so the other
    /// side can scale motion to its own screen instead of moving 1:1. Older
    /// peers omit both fields and get the old 1:1 behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sw: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sh: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smooth: Option<bool>,

    // Clipboard text & image fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub png: Option<String>,       // Base64 PNG picture
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal: Option<serde_json::Value>,
    #[serde(rename = "portalReturns", default, skip_serializing_if = "Option::is_none")]
    pub portal_returns: Option<Vec<crate::portals::PortalExit>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub displays: Option<Vec<crate::portals::Display>>,

    // Chat / Messages fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(rename = "appName", default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<serde_json::Value>,

    // Notification fields: a notification on the sender (`notif`) and whether the
    // receiver wants ours (`notif.policy`). Older peers omit all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept: Option<bool>,

    // Wake-on-LAN fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,

    // Terminal fields: `user` is the login name on the sending computer and `ssh`
    // the public key it offers so the receiver can let it in. Older peers omit both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,

    // Media & Device Action fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<u64>,

    // ReZume Shelf fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rezume_item: Option<crate::state::RezumeItem>,

    // TLS Certificate Fingerprint
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,

    // File transfer protocol fields. `files` is shared with the phone's `hub.state`
    // capability object, so it is parsed as whichever shape arrived — see `FilesField`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<FilesField>,
    #[serde(rename = "batchId", default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(rename = "fileId", default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(rename = "batchFiles", default, skip_serializing_if = "Option::is_none")]
    pub batch_files: Option<Vec<WireFileItem>>,

    // Shared folder announcement: which folder, on which port, behind which token.
    #[serde(rename = "sharedFolder", default, skip_serializing_if = "Option::is_none")]
    pub shared_folder: Option<WireShareFolder>,
    #[serde(rename = "totalBytes", default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,

    /// Keys this build does not name.
    ///
    /// The phone's hub protocol asks for things by name — `sms.thread`'s `n`, `fs.list`'s
    /// `path`, `fs.save`'s `paths`, a call's `number` — and the desktop is a relay for them.
    /// Keeping unknown keys means a newer companion keeps working without a desktop release,
    /// the same reason `hub.perm` is stored raw instead of as a struct.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(rename = "sha256Chunk", default, skip_serializing_if = "Option::is_none")]
    pub sha256_chunk: Option<String>,
    #[serde(rename = "sha256Total", default, skip_serializing_if = "Option::is_none")]
    pub sha256_total: Option<String>,

    // The phone's `file.*` transfer family (`../specs/003-mount-without-adb/contracts/wire-file.md`).
    // Every field is optional and already sent by the shipped companion (`Files.kt`,
    // `FsBrowse.kt`), so a `files.*` packet is unchanged: `batch` and `batchId` are different
    // names on purpose, because they belong to two different families that share this envelope.
    /// Bytes a `file.offer` declares; every chunk is checked against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Where a `file.offer` should land: `send`, `paste` and `rezume` are accepted here;
    /// `point`, `release` and `drag` need the pointer-drag receivers this build does not have and
    /// are refused with a reason rather than dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop: Option<String>,
    /// A file's path inside its batch's top folder (`Photos/2024/a.jpg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel: Option<String>,
    /// The batch a `file.offer` belongs to; the receiver's `files.done` names the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// A hub packet's folder — `fs.list`, `fs.save`, `fs.expect` — which the phone echoes back,
    /// so it is also the key a Rust waiter correlates on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The `ref` a `fs.do` carried, which the phone echoes in its `fs.done` (`FsBrowse.kt:60`).
    ///
    /// Typed for the same reason as `path`: it is the key a Rust waiter correlates a folder action
    /// on (`phone/broker.rs`), and two deletes in one folder cannot be told apart by their path.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
    /// The first batch's id, when this is the rest of a paused or cut-off send. Accepted and
    /// ignored here: this build has no outbox, and refusing it would lose the other side's files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cont: Option<String>,
    /// The whole file's digest, on `file.end`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// A `file.chunk`'s position, from 0, strictly increasing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// A file's place in its batch and how many files the batch holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// `file.done`'s and `files.done`'s verdict, and `fs.done`'s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// The sentence a failed transfer or folder action carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Where a completed batch landed, as the receiving side names it.
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub where_to: Option<String>,
    /// A `file.pull` this build cannot serve (no fast files): answered with `failed: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
    /// A `file.cancel` that is a pause, not a cancel: the batch ends quietly and no `files.done`
    /// follows (reference `linux/filerecv.js:54`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause: Option<bool>,

    // Media & Screen streaming fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_bytes: Option<Vec<u8>>,
    /// One packet of the sender's sound, base64 48 kHz stereo float32.
    #[serde(rename = "audioB64", default, skip_serializing_if = "Option::is_none")]
    pub audio_b64: Option<String>,
    #[serde(rename = "audioRate", default, skip_serializing_if = "Option::is_none")]
    pub audio_rate: Option<u32>,
    #[serde(rename = "audioChs", default, skip_serializing_if = "Option::is_none")]
    pub audio_chs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_png: Option<Vec<u8>>,
    /// One screen frame, ready for `img.src` ("data:image/jpeg;base64,…"). Much
    /// smaller than `frame_png`, which is only kept for older peers.
    #[serde(rename = "frameB64", default, skip_serializing_if = "Option::is_none")]
    pub frame_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,

    // Screen sharing state (screen.state / screen.ctl)
    /// mirror | extend | off
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Whether the sharing computer lets the other one start and switch it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<bool>,
    /// The modes the sharing computer can be switched to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<Vec<String>>,

    // Pairing & Layout fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(rename = "macId", default, skip_serializing_if = "Option::is_none")]
    pub mac_id: Option<String>,
    #[serde(rename = "macName", default, skip_serializing_if = "Option::is_none")]
    pub mac_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,

    // Apps fields: `apps.want` asks the other computer for its installed apps,
    // `apps.list` carries them back, and `apps.launch` asks it to open one by id.
    // Older peers omit the list and get the older behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps: Option<Vec<crate::state::AppEntry>>,
    #[serde(rename = "pcSide", default, skip_serializing_if = "Option::is_none")]
    pub pc_side: Option<String>,
}

/// What the other computer says about the folder it is sharing. Optional: older
/// peers never send it, and this one then simply says nothing is shared.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WireShareFolder {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub files: u32,
}

impl Default for WireMessage {
    fn default() -> Self {
        Self {
            t: String::new(),
            v: Some(1),
            id: None,
            name: None,
            os: None,
            port: None,
            role: None,
            fx: None,
            mesh: None,
            o: None,
            s: None,
            d: None,
            h: None,
            target: None,
            calls: None,
            messages: None,
            media: None,
            bt: None,
            opens: None,
            route: None,
            to: None,
            mouse: None,
            keyboard: None,
            via: None,
            reckon: None,
            why: None,
            peers: None,
            members: None,
            dx: None,
            dy: None,
            b: None,
            k: None,
            code: None,
            vk: None,
            ch: None,
            im: None,
            mods: None,
            edge_at: None,
            sw: None,
            sh: None,
            smooth: None,
            text: None,
            message: None,
            ts: None,
            png: None,
            w: None,
            height: None,
            bytes: None,
            parts: None,
            shot: None,
            on: None,
            num: None,
            portal: None,
            portal_returns: None,
            displays: None,
            app: None,
            key: None,
            app_name: None,
            group: None,
            reply: None,
            items: None,
            title: None,
            subtitle: None,
            body: None,
            at: None,
            accept: None,
            macs: None,
            address: None,
            user: None,
            ssh: None,
            action: None,
            pos: None,
            rezume_item: None,
            fingerprint: None,
            files: None,
            batch_id: None,
            file_id: None,
            batch_files: None,
            shared_folder: None,
            total_bytes: None,
            extra: serde_json::Map::new(),
            offset: None,
            len: None,
            data: None,
            sha256_chunk: None,
            sha256_total: None,
            size: None,
            drop: None,
            rel: None,
            batch: None,
            path: None,
            ref_: None,
            cont: None,
            sha256: None,
            seq: None,
            index: None,
            count: None,
            ok: None,
            error: None,
            where_to: None,
            failed: None,
            pause: None,
            commit: None,
            nonce: None,
            token: None,
            mac_id: None,
            mac_name: None,
            side: None,
            pc_side: None,
            apps: None,
            audio_bytes: None,
            audio_b64: None,
            audio_rate: None,
            audio_chs: None,
            frame_png: None,
            frame_b64: None,
            fps: None,
            mode: None,
            remote: None,
            modes: None,
        }
    }
}

impl WireMessage {
    #[allow(dead_code)]
    pub fn new(t: &str) -> Self {
        Self {
            t: t.to_string(),
            ..Default::default()
        }
    }
}

pub struct HeartbeatTracker {
    last_received: Instant,
}

impl HeartbeatTracker {
    pub fn new() -> Self {
        Self {
            last_received: Instant::now(),
        }
    }

    pub fn record_ping(&mut self) {
        self.last_received = Instant::now();
    }

    pub fn is_stale(&self) -> bool {
        self.last_received.elapsed() > HEARTBEAT_TIMEOUT
    }
}

/// Is a pairing prompt on screen, unanswered, so the quiet peer is a person rather than a socket
/// that died? `None` is no pairing at all; `"failed"` is a pairing already over.
fn pairing_prompt_open(phase: Option<&str>) -> bool {
    matches!(phase, Some(p) if p != "failed")
}

/// Is this `welcome` from the device we dialled?
///
/// A welcome names itself. When it does, the name has to be the device recorded at that address;
/// a welcome that names nothing is taken at its address, because the dial already pinned the
/// certificate. Found on the desk: the side that dials was refusing the answer, since a welcome
/// carries no token to compare (`[Auth] Unauthenticated hello/welcome … not adding client`).
fn welcome_identity(claimed: Option<&str>, known_id: &str) -> bool {
    match claimed.map(|c| c.trim()) {
        Some(c) if !c.is_empty() => c.eq_ignore_ascii_case(known_id),
        _ => true,
    }
}

/// UDP LAN Discovery: broadcasts our beacon and discovers nearby GlideDesk peers.
pub struct DiscoveryService {
    app: AppHandle,
    state: AppState,
    local_id: String,
    local_name: String,
    port: u16,
}

impl DiscoveryService {
    pub fn new(app: AppHandle, state: AppState, local_id: String, local_name: String, port: u16) -> Self {
        Self {
            app,
            state,
            local_id,
            local_name,
            port,
        }
    }

    fn bind_reuse_udp(bind_addr: SocketAddr) -> std::io::Result<UdpSocket> {
        let domain = match bind_addr {
            SocketAddr::V4(_) => socket2::Domain::IPV4,
            SocketAddr::V6(_) => socket2::Domain::IPV6,
        };
        let sock = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        let _ = sock.set_reuse_address(true);
        #[cfg(all(unix, not(target_os = "solaris"), not(target_os = "illumos")))]
        let _ = sock.set_reuse_port(true);
        let _ = sock.set_broadcast(true);
        let _ = sock.set_nonblocking(true);
        sock.bind(&bind_addr.into())?;
        let std_socket: std::net::UdpSocket = sock.into();
        UdpSocket::from_std(std_socket)
    }

    pub fn start(self: Arc<Self>) {
        let s1 = Arc::clone(&self);
        tauri::async_runtime::spawn(async move {
            s1.run_listener().await;
        });

        let s2 = Arc::clone(&self);
        tauri::async_runtime::spawn(async move {
            s2.run_broadcaster().await;
        });

        let s3 = Arc::clone(&self);
        tauri::async_runtime::spawn(async move {
            s3.run_pruner().await;
        });

        let s4 = Arc::clone(&self);
        tauri::async_runtime::spawn(async move {
            s4.send_probe().await;
        });
    }

    pub async fn send_probe(&self) {
        let socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => s,
            Err(e) => {
                log::warn!("[Discovery] Broadcaster probe failed to bind: {}", e);
                return;
            }
        };
        let _ = socket.set_broadcast(true);
        let broadcast_addr: SocketAddr = "255.255.255.255:47801".parse().unwrap();
        let probe = WireMessage {
            t: "probe".to_string(),
            v: Some(1),
            id: Some(self.local_id.clone()),
            name: Some(self.local_name.clone()),
            os: Some(current_os().to_string()),
            port: Some(self.port),
            role: Some("host".to_string()),
            ..Default::default()
        };
        if let Ok(bytes) = serde_json::to_vec(&probe) {
            log::info!("[Discovery] Broadcasting probe to discover nearby peers...");
            let _ = socket.send_to(&bytes, broadcast_addr).await;
            for ip_str in crate::state::local_ip_addresses() {
                if let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() {
                    let octets = ip.octets();
                    let subnet_bcast = SocketAddr::from(([octets[0], octets[1], octets[2], 255], DISCOVERY_PORT));
                    let _ = socket.send_to(&bytes, subnet_bcast).await;
                }
            }
        }
    }

    async fn run_listener(&self) {
        let bind_addr = SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT));
        let socket = match Self::bind_reuse_udp(bind_addr) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("[Discovery] Primary UDP bind with reuse failed on {}: {}. Trying default bind...", DISCOVERY_PORT, e);
                match UdpSocket::bind(bind_addr).await {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("[Discovery] Failed to bind primary UDP port {}: {}. Trying random port...", DISCOVERY_PORT, e);
                        match UdpSocket::bind("0.0.0.0:0").await {
                            Ok(s) => s,
                            Err(e) => {
                                log::error!("[Discovery] Failed to bind any UDP socket: {}", e);
                                return;
                            }
                        }
                    }
                }
            }
        };

        let _ = socket.set_broadcast(true);
        let mut buf = [0u8; 4096];
        log::info!("[Discovery] UDP listener running on {:?}", socket.local_addr());

        loop {
            if let Ok((len, src_addr)) = socket.recv_from(&mut buf).await {
                if let Ok(msg) = serde_json::from_slice::<WireMessage>(&buf[..len]) {
                    if msg.id.as_deref() == Some(&self.local_id) {
                        continue; // Ignore our own beacon
                    }

                    match msg.t.as_str() {
                        "beacon" => {
                            if let (Some(id), Some(name)) = (msg.id, msg.name) {
                                let os = msg.os.unwrap_or_else(|| "unknown".to_string());
                                let address = src_addr.ip().to_string();
                                let port = msg.port.or(Some(DEFAULT_PORT));
                                let peer = PeerInfo {
                                    id,
                                    name: name.clone(),
                                    os: os.clone(),
                                    address: Some(address.clone()),
                                    port,
                                    last_seen: None,
                                    invited: None,
                                };
                                // Only when the roster really changed. Every device on the network
                                // beacons twice every two seconds (the broadcast address and the
                                // subnet one), and logging each one wrote about a line a second
                                // forever: the events the log is read for ended up buried. It did —
                                // a `[Mesh] Clip text … applied` line sat three screens of
                                // `Discovered nearby peer` away from the tail this run was reading.
                                if self.state.update_found_peer(peer) {
                                    log::info!("[Discovery] Discovered nearby peer '{}' ({}) at {}:{:?}", name, os, address, port);
                                    let snap = self.state.snapshot();
                                    let _ = self.app.emit("state-change", &snap);
                                }
                            }
                        }
                        "probe" => {
                            // Unicast answer to probe
                            log::info!("[Discovery] Received probe from {:?}; replying with unicast beacon", src_addr);
                            let reply = WireMessage {
                                t: "beacon".to_string(),
                                v: Some(1),
                                id: Some(self.local_id.clone()),
                                name: Some(self.local_name.clone()),
                                os: Some(current_os().to_string()),
                                port: Some(self.port),
                                role: Some("host".to_string()),
                                ..Default::default()
                            };
                            if let Ok(bytes) = serde_json::to_vec(&reply) {
                                let _ = socket.send_to(&bytes, src_addr).await;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn run_broadcaster(&self) {
        let socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => s,
            Err(e) => {
                log::error!("[Discovery] Broadcaster failed to bind: {}", e);
                return;
            }
        };
        let _ = socket.set_broadcast(true);
        let broadcast_addr: SocketAddr = "255.255.255.255:47801".parse().unwrap();

        let beacon = WireMessage {
            t: "beacon".to_string(),
            v: Some(1),
            id: Some(self.local_id.clone()),
            name: Some(self.local_name.clone()),
            os: Some(current_os().to_string()),
            port: Some(self.port),
            role: Some("host".to_string()),
            ..Default::default()
        };

        let mut interval = tokio::time::interval(BEACON_INTERVAL);
        loop {
            interval.tick().await;
            if let Ok(bytes) = serde_json::to_vec(&beacon) {
                let _ = socket.send_to(&bytes, broadcast_addr).await;
                for ip_str in crate::state::local_ip_addresses() {
                    if let Ok(ip) = ip_str.parse::<std::net::Ipv4Addr>() {
                        let octets = ip.octets();
                        let subnet_bcast = SocketAddr::from(([octets[0], octets[1], octets[2], 255], DISCOVERY_PORT));
                        let _ = socket.send_to(&bytes, subnet_bcast).await;
                    }
                }
            }
        }
    }

    async fn run_pruner(&self) {
        let mut interval = tokio::time::interval(Duration::from_millis(3000));
        loop {
            interval.tick().await;
            if self.state.prune_stale_peers(10000) {
                let snap = self.state.snapshot();
                let _ = self.app.emit("state-change", &snap);
            }
        }
    }
}

/// Snapshot of active client metadata for routing and destination resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub id: String,
    pub peer_id: Option<String>,
    pub peer_ip: String,
    pub authenticated: bool,
}

impl ClientInfo {
    pub fn new(id: impl Into<String>, peer_id: Option<String>, peer_ip: impl Into<String>, authenticated: bool) -> Self {
        Self {
            id: id.into(),
            peer_id,
            peer_ip: peer_ip.into(),
            authenticated,
        }
    }
}

/// Checks whether a packet destination list targets this local node.
///
/// `None` means the sender did not address the packet at all (legacy broadcast
/// semantics); callers decide whether to accept that.
pub fn is_addressed_to_local(dests: &Option<Vec<String>>, local_id: &str) -> bool {
    match dests {
        None => true,
        Some(list) => list.iter().any(|d| same_peer_id(d, local_id)),
    }
}

/// True when this packet names no destination (legacy broadcast) or names this device.
///
/// Two spellings are accepted for this device:
///
/// * its device id — what a mesh-capable sender writes, and what the reference writes
///   (`d: peers.map(p => p.id)`);
/// * one of its own socket addresses — what senders before the mesh wrote, because the `d` stamp was
///   filled from session ids (`<ip>:<port>`). The reference files that form as a bug; it is still
///   accepted here so a device running an older build keeps working (`SC-008`).
pub fn addressed_to_local(pkt: &WireMessage, local_id: &str, local_addrs: &[String]) -> bool {
    let dests = match &pkt.d {
        None => return true,
        Some(list) if list.is_empty() => return true,
        Some(list) => list,
    };
    if dests.iter().any(|d| same_peer_id(d, local_id)) {
        return true;
    }
    dests.iter().any(|d| {
        let host = match d.rsplit_once(':') {
            Some((h, _port)) => h,
            None => d.as_str(),
        };
        local_addrs.iter().any(|a| a.eq_ignore_ascii_case(host))
    })
}

/// Types that carry live input, and therefore belong to whichever device is holding the pointer.
///
/// While a handover is in progress these go to the partner and nowhere else. The distinction is
/// invisible with two devices — the partner is the only session — and is what stops a keystroke
/// from typing on three desks at once once there are more.
///
/// `kvm.take` and `kvm.next` are deliberately absent: they name the device they are for, and that
/// device is not the partner yet.
pub fn is_input_packet(t: &str) -> bool {
    input_packet_flags(t).map(|f| f.is_input).unwrap_or(false)
}

/// What a packet type is, in the one table the two predicates share.
#[derive(Debug, Clone, Copy)]
struct InputPacketFlags {
    /// Carries live input or a handover, so it belongs to the device holding the pointer.
    is_input: bool,
    /// Named for one device: this one, or nobody.
    single_target: bool,
}

/// The one table of input and handover packet types.
///
/// `is_input_packet` and `is_single_target` were two hand-written lists that had drifted: a type
/// could be "input" but not "single target" (or the reverse) and nothing noticed. Everything that
/// belongs to either is classified here once.
fn input_packet_flags(t: &str) -> Option<InputPacketFlags> {
    use InputPacketFlags as F;
    Some(match t {
        // Live input that is not a handover.
        "k.gesture" | "k.caps" | "kvm.caps" | "kvm.lock" => F {
            is_input: true,
            single_target: false,
        },
        // Handover packets named for one device, but not themselves live input.
        "kvm.take" | "kvm.next" => F {
            is_input: false,
            single_target: true,
        },
        // Live input and a handover: the pointer, the keyboard, and the messages that end a take.
        "k.mm" | "remote.mm"
        | "k.md" | "remote.md"
        | "k.mu" | "remote.mu"
        | "k.wh" | "remote.wh"
        | "k.kd" | "remote.kd"
        | "k.ku" | "remote.ku"
        | "kvm.home" | "kvm.release" | "kvm.accept" | "kvm.refuse" => F {
            is_input: true,
            single_target: true,
        },
        _ => return None,
    })
}

/// Whether the mesh stamps a packet carries survive to the wire.
///
/// Two questions are not the same one. "Is this a multi-device desk" is about how many devices are
/// connected; "will the other app read these fields" is about what that app announced in its
/// `hello`. The two-computer desk — the shape this app is mostly used in — answers no and yes, and
/// treating it as legacy stripped the `route` from every handover (`T079`).
fn wire_keeps_mesh_stamps(mesh_active: bool, any_peer_speaks_mesh: bool) -> bool {
    mesh_active || any_peer_speaks_mesh
}

/// Set when a handover is accepted, cleared by the first movement that arrives for it.
///
/// One INFO line per handover, not one per packet: when pointer travel looks wrong the
/// first thing to check is that movement arrives at all and where it lands, and that is
/// invisible in the field today. The send side already reports its count (`[link]`).
static FIRST_MOVE_SINCE_TAKE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Packet types a peer may send before it has proved it is paired.
///
/// Everything else is refused until `authenticate_peer` succeeds. Keep this list to the
/// handshake alone: adding a control packet here re-opens the hole the default-deny arm
/// in the receive loop exists to close.
pub fn auth_exempt(t: &str) -> bool {
    matches!(t, "hello" | "welcome")
}

/// What a just-checked `hello`/`welcome` earns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handshake {
    /// The peer proved itself: a `hello` is answered with our `welcome`, a `welcome` needs no
    /// answer because the dial we sent is already proved to us by the certificate we pinned.
    Accept { answer_welcome: bool },
    /// Nothing proved the peer. Say so and do nothing else.
    Refuse,
}

/// Decide what to do with a `hello`/`welcome` once its token has been checked.
///
/// A `welcome` carries no token by design — it answers a dial that already proved this side to
/// the other one — so the dialling side has to trust it on the pinned certificate alone. That
/// makes *sending* a welcome an act of trust, and it may only follow a `hello` whose token
/// matched. The host used to send one anyway: on 2026-11-17 the Windows PC's `pairs.json` had a
/// byte-order mark (`T076`), every hello failed the token check, and the PC still answered each
/// one with a `welcome`. It logged `0` sessions and dropped 892 packets while the Mac showed
/// `Session with vasanth (win) added; 1 device(s) connected` — a link that looked up on one side
/// and did nothing on the other.
pub fn handshake(kind: &str, authenticated: bool) -> Handshake {
    if !authenticated {
        return Handshake::Refuse;
    }
    Handshake::Accept {
        answer_welcome: kind == "hello",
    }
}

/// Whether one message is small enough to be read at all.
///
/// `protocol::MAX_PAYLOAD` is declared in three places and was read by none: a peer could send a
/// single message of any size and this side would buffer and parse it. The socket library's own
/// default (64 MiB) is not the protocol's limit, so the frame is refused here, before the parse.
fn payload_fits(len: usize, kind: &str, peer: &std::net::SocketAddr) -> bool {
    if len <= crate::protocol::MAX_PAYLOAD {
        return true;
    }
    log::warn!(
        "[Net] Refusing a {} byte {} message from {}: over the {} byte limit",
        len,
        kind,
        peer,
        crate::protocol::MAX_PAYLOAD
    );
    false
}

/// Whether pointer input arriving from a peer may be injected here.
///
/// The keyboard handler has always required this; the mouse handlers did not, so a paired
/// peer could move the pointer, click and scroll on this machine with mouse sharing off and
/// while this machine was not being driven.
fn mouse_accepted(state: &crate::state::AppState) -> bool {
    let s = state.inner.read();
    s.kvm.mouse && s.kvm.linked && s.kvm.be_driven
}

/// Types that carry input or a handover for exactly one device: this one, or nobody.
///
/// With two devices the distinction is invisible, because the only session is also the target. With
/// three it is the difference between "the laptop takes the pointer" and "every device tries to".
fn is_single_target(t: &str) -> bool {
    input_packet_flags(t).map(|f| f.single_target).unwrap_or(false)
}

/// Receiver-side guard for `files.*` packets.
///
/// Addressed packets must name this node. Unaddressed packets are still accepted
/// for compatibility with senders that predate unicast addressing, but they are
/// logged so the remaining broadcast path is observable instead of silent.
fn file_packet_targets_local(pkt: &WireMessage, local_id: &str) -> bool {
    if pkt.d.is_none() {
        log::warn!(
            "[Files] {} has no destination list; accepting for legacy broadcast compatibility (local_id={})",
            pkt.t,
            local_id
        );
        return true;
    }
    is_addressed_to_local(&pkt.d, local_id)
}

/// True when this session is the one a device id or address names.
///
/// The device list is built from the mesh registry, which knows device ids; the connection
/// registry knows session ids (an address) and the id the peer gave in its `hello`. A click on a row
/// has to find the session whichever of those it was given, and never reach a different device: an
/// address that is a prefix of another (`.1` and `.10`) must not match by accident.
fn session_matches(
    target: &str,
    session_id: &str,
    peer_id: Option<&str>,
    peer_addr: &SocketAddr,
    known_address: Option<&str>,
) -> bool {
    if target.is_empty() {
        return false;
    }
    if session_id == target || peer_id.map(|p| same_peer_id(p, target)).unwrap_or(false) {
        return true;
    }
    let ip = peer_addr.ip().to_string();
    if peer_addr.to_string() == target || ip == target {
        return true;
    }
    match known_address {
        Some(known) => known == ip || known == peer_addr.to_string(),
        None => false,
    }
}

/// Resolves a transfer target string to a routing destination list.
pub fn resolve_file_dest(target: Option<&str>, active: &[ClientInfo]) -> Result<Vec<String>, String> {
    if let Some(t) = target {
        if let Some(client) = active.iter().find(|c| {
            c.id == t
                || c.peer_id.as_deref() == Some(t)
                || c.peer_ip == t
        }) {
            if !client.authenticated {
                return Err(format!("target peer '{}' is not authenticated", t));
            }
            if let Some(ref pid) = client.peer_id {
                Ok(vec![pid.clone()])
            } else {
                Err(format!("target peer '{}' has not identified itself yet", t))
            }
        } else {
            Err(format!("target peer '{}' is not connected", t))
        }
    } else {
        // Two computers that dialled each other can hold two sessions at once, so
        // count peers, not sessions: one computer is still one destination.
        let mut peers: Vec<String> = Vec::new();
        let mut unidentified: Option<String> = None;
        for client in active.iter().filter(|c| c.authenticated) {
            match client.peer_id.as_deref().filter(|p| !p.is_empty()) {
                Some(pid) => {
                    if !peers.iter().any(|p| p == pid) {
                        peers.push(pid.to_string());
                    }
                }
                None => unidentified = Some(client.id.clone()),
            }
        }
        if peers.is_empty() {
            match unidentified {
                Some(id) => Err(format!("target peer '{}' has not identified itself yet", id)),
                None => Err("no peers connected".to_string()),
            }
        } else if peers.len() == 1 {
            Ok(peers)
        } else {
            Err("send_files requires a target peer (multiple peers connected)".to_string())
        }
    }
}

/// Which side this computer should sit on, given what the other computer just said.
///
/// `ours` is the edge we cross, `peer_claim` the edge the other computer says it
/// crosses. The two must be opposite: if the other computer is on our left, we are
/// on its right. When both computers claim the same edge (a fresh launch, or a
/// choice made on both sides at once) the computer with the smaller id keeps its
/// choice and the other one turns round, so a pair settles instead of swapping for
/// ever. Returns `Some(side)` only when our side has to change.
pub fn layout_side_to_adopt(
    local_id: &str,
    peer_id: &str,
    ours: &str,
    peer_claim: &str,
) -> Option<&'static str> {
    let expected = crate::commands::opposite_direction(peer_claim);
    if expected == ours {
        return None; // the two screens already meet at the right edge
    }
    if peer_claim == ours && local_id < peer_id {
        return None; // both claim the same edge: the smaller id keeps it
    }
    Some(expected)
}

/// Active client connection to a remote host or guest peer in the mesh.
pub struct ActiveClientSession {
    pub id: String,
    pub peer_id: Arc<RwLock<Option<String>>>,
    pub peer_addr: SocketAddr,
    pub tx: mpsc::Sender<WireMessage>,
    pub authenticated: Arc<RwLock<bool>>,
    /// True when this side dialled the other computer, false when it accepted the call.
    pub outbound: bool,
}

/// Which sessions to actually send on, out of a set that may hold two per peer.
///
/// Two computers can dial each other at the same moment, which leaves a pair of
/// sessions; sending on both would deliver every pointer move and keystroke twice.
/// Both ends keep the session dialled by the computer with the smaller id, a choice
/// each side can make on its own and still agree with the other.
pub fn preferred_session_ids(
    local_id: &str,
    clients: &HashMap<String, ActiveClientSession>,
) -> std::collections::HashSet<String> {
    use std::collections::HashMap as Map;
    let mut chosen: Map<String, &ActiveClientSession> = Map::new();
    for client in clients.values() {
        let peer_id = match client.peer_id.read().clone() {
            Some(pid) if !pid.is_empty() => pid,
            _ => continue, // has not introduced itself yet; it carries no input
        };
        let wanted = (local_id < peer_id.as_str()) == client.outbound;
        match chosen.get(&peer_id) {
            Some(current) => {
                let current_wanted = (local_id < peer_id.as_str()) == current.outbound;
                let better = if wanted != current_wanted {
                    wanted // the agreed direction beats a leftover
                } else {
                    client.id < current.id // a stable tie-break
                };
                if better {
                    chosen.insert(peer_id, client);
                }
            }
            None => {
                chosen.insert(peer_id, client);
            }
        }
    }

    let mut keep: std::collections::HashSet<String> =
        clients.values().map(|c| c.id.clone()).collect();
    for client in clients.values() {
        let Some(peer_id) = client.peer_id.read().clone().filter(|p| !p.is_empty()) else {
            continue;
        };
        if let Some(keep_client) = chosen.get(&peer_id) {
            if keep_client.id != client.id {
                keep.remove(&client.id);
            }
        }
    }
    keep
}

/// Mesh WebSocket Server listening for incoming KVM sessions.
pub struct MeshServer {
    app: AppHandle,
    state: AppState,
    port: u16,
    local_id: String,
    local_name: String,
    active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
    pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
    tls_identity: Arc<crate::transport::tls::LocalTlsIdentity>,
}

impl MeshServer {
    pub fn new(
        app: AppHandle,
        state: AppState,
        port: u16,
        local_id: String,
        local_name: String,
        active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
        pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
        tls_identity: Arc<crate::transport::tls::LocalTlsIdentity>,
    ) -> Self {
        Self {
            app,
            state,
            port,
            local_id,
            local_name,
            active_clients,
            pending_pair,
            tls_identity,
        }
    }

    pub fn start(self: Arc<Self>) {
        tauri::async_runtime::spawn(async move {
            if let Err(e) = self.run().await {
                log::warn!("[MeshServer] Server stopped: {}", e);
            }
        });
    }

    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let addr = SocketAddr::from(([0, 0, 0, 0], self.port));
        let listener = match TcpListener::bind(&addr).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                log::error!("[MeshServer] TCP port {} is already in use", self.port);
                let _ = self.app.emit("port-conflict", serde_json::json!({ "port": self.port }));
                return Err(e.into());
            }
            Err(e) => return Err(e.into()),
        };
        log::info!("[MeshServer] WebSocket server listening on {}", addr);

        // Legacy WebSocket path: only advertise http/1.1 so clients negotiate ws.
        let server_cfg = {
            let mut cfg = self.tls_identity.server_config()?;
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(cfg)
        };
        let acceptor = Arc::new(tokio_rustls::TlsAcceptor::from(server_cfg));

        while let Ok((stream, peer_addr)) = listener.accept().await {
            stream.set_nodelay(true).ok();
            let app = self.app.clone();
            let state = self.state.clone();
            let local_id = self.local_id.clone();
            let local_name = self.local_name.clone();
            let active_clients = Arc::clone(&self.active_clients);
            let pending_pair = Arc::clone(&self.pending_pair);
            let tls_identity = Arc::clone(&self.tls_identity);
            let port = self.port;
            let acceptor = Arc::clone(&acceptor);

            tauri::async_runtime::spawn(async move {
                if let Err(e) = Self::handle_session(stream, peer_addr, app, state, local_id, local_name, port, active_clients, pending_pair, tls_identity, acceptor).await {
                    log::info!("[MeshServer] Peer {} disconnected: {}", peer_addr, e);
                }
            });
        }

        Ok(())
    }

    async fn handle_session(
        stream: TcpStream,
        peer_addr: SocketAddr,
        app: AppHandle,
        state: AppState,
        local_id: String,
        local_name: String,
        _port: u16,
        active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
        pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
        tls_identity: Arc<crate::transport::tls::LocalTlsIdentity>,
        acceptor: Arc<tokio_rustls::TlsAcceptor>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        stream.set_nodelay(true).ok();
        let mut peek_buf = [0u8; 3];
        let is_tls = if let Ok(n) = stream.peek(&mut peek_buf).await {
            n >= 3 && peek_buf[0] == 0x16 && peek_buf[1] == 0x03
        } else {
            false
        };

        let allow_plaintext = state.inner.read().net.allow_plaintext;
        let server_stream = if is_tls {
            match acceptor.accept(stream).await {
                Ok(tls_s) => {
                    log::info!("[MeshServer] Accepted encrypted TLS session from {}", peer_addr);
                    ServerStream::Tls(tls_s)
                }
                Err(e) => {
                    log::warn!("[MeshServer] TLS handshake failed for {}: {}", peer_addr, e);
                    return Err(e.into());
                }
            }
        } else if allow_plaintext {
            log::warn!(
                "[MeshServer] INSECURE: Accepting unencrypted plaintext session from {} (allow_plaintext=true)",
                peer_addr
            );
            ServerStream::Plain(stream)
        } else {
            log::error!(
                "[MeshServer] Downgrade refused for {}: peer does not support encrypted transport; refusing plaintext",
                peer_addr
            );
            return Err("peer does not support encrypted transport; refusing plaintext".into());
        };

        let ws = accept_async(server_stream).await?;
        let (mut write, mut read) = ws.split();

        let session_id = peer_addr.to_string();
        let peer_id_holder = Arc::new(RwLock::new(None));
        let authenticated = Arc::new(RwLock::new(false));
        let (out_tx, mut out_rx) = mpsc::channel::<WireMessage>(2048);
        {
            let mut guard = active_clients.write();
            guard.insert(
                session_id.clone(),
                ActiveClientSession {
                    id: session_id.clone(),
                    peer_id: Arc::clone(&peer_id_holder),
                    peer_addr,
                    tx: out_tx.clone(),
                    authenticated: Arc::clone(&authenticated),
                    outbound: false,
                },
            );
        }

        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        let mut tracker = HeartbeatTracker::new();

        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    // A pairing prompt is a person reading a code on two screens: that is
                    // silence, not a dead peer. Timing it out here pulled the session out from
                    // under the Allow click — found on the desk while pairing a phone that took
                    // nineteen seconds to compare two six-digit codes against a twelve-second
                    // timeout. Once the prompt is answered the ordinary rule applies again.
                    let prompt = {
                        let s = state.inner.read();
                        s.pairing.as_ref().map(|p| p.phase.clone())
                    };
                    if tracker.is_stale() && !pairing_prompt_open(prompt.as_deref()) {
                        log::warn!("[MeshServer] Peer {} heartbeat timeout (12s silence)", peer_addr);
                        break;
                    }
                    let ping = WireMessage {
                        t: "ping".to_string(),
                        v: Some(1),
                        ..Default::default()
                    };
                    if let Ok(json) = serde_json::to_string(&ping) {
                        let _ = write.send(Message::Text(json)).await;
                    }
                }

                Some(pkt) = out_rx.recv() => {
                    if let Ok(json) = serde_json::to_string(&pkt) {
                        if write.send(Message::Text(json)).await.is_err() {
                            log::warn!(
                                "[Net] server session {} write failed ({})",
                                peer_addr, pkt.t
                            );
                            break;
                        }
                    }
                }

                Some(msg_res) = read.next() => {
                    match msg_res {
                        Ok(msg) => {
                            tracker.record_ping();
                            match msg {
                                Message::Text(txt) => {
                                    if !payload_fits(txt.len(), "text", &peer_addr) {
                                        break;
                                    }
                                    if let Ok(pkt) = serde_json::from_str::<WireMessage>(&txt) {
                                        let is_bye = pkt.t == "bye";
                                        Self::dispatch_incoming(
                                            &pkt,
                                            &peer_addr,
                                            &app,
                                            &state,
                                            &peer_id_holder,
                                            &pending_pair,
                                            &authenticated,
                                            Some(&active_clients),
                                            &out_tx,
                                            &local_id,
                                            &local_name,
                                            &tls_identity.fingerprint_sha256,
                                        ).await;
                                        if is_bye {
                                            break;
                                        }
                                    }
                                }
                                Message::Binary(bin) => {
                                    if !payload_fits(bin.len(), "binary", &peer_addr) {
                                        break;
                                    }
                                    if let Ok(pkt) = serde_json::from_slice::<WireMessage>(&bin) {
                                        let is_bye = pkt.t == "bye";
                                        Self::dispatch_incoming(
                                            &pkt,
                                            &peer_addr,
                                            &app,
                                            &state,
                                            &peer_id_holder,
                                            &pending_pair,
                                            &authenticated,
                                            Some(&active_clients),
                                            &out_tx,
                                            &local_id,
                                            &local_name,
                                            &tls_identity.fingerprint_sha256,
                                        ).await;
                                        if is_bye {
                                            break;
                                        }
                                    }
                                }
                                Message::Ping(payload) => {
                                    let _ = write.send(Message::Pong(payload)).await;
                                }
                                Message::Close(_) => break,
                                _ => {}
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        // Read before the removal: `remove_client` puts the desk back home when the device that
        // held the role is the one that left, so the release below must know what we were doing.
        let was_driving = state.inner.read().input == "driving";
        let recorded_peer_id = peer_id_holder.read().clone();
        {
            let mut guard = active_clients.write();
            guard.remove(&session_id);
        }
        if let Some(ref pid) = recorded_peer_id {
            state.remove_client(pid);
        }
        state.remove_client(&session_id);
        state.remove_client(&peer_addr.ip().to_string());
        if let Some(net) = app.try_state::<NetworkManager>() {
            // A device left: the roster the others hold is now wrong, and the screen it was on
            // should not stay assigned to a link that is gone.
            net.broadcast_roster();
            net.set_notif_accept(false);
            net.set_audio_accept(false);
        }
        crate::media::bridge::apply_audio(&app, &state);
        // `remove_client` already sends the pointer home, and only when the device that held the
        // role is the one that left. Overriding it here took the pointer home even while another
        // device still drove the desk.
        crate::kvm::NativeInputInjector::release_all_keys();
        if was_driving {
            crate::kvm::NativeInputInjector::recenter_local_cursor();
        }
        {
            let mut pair_guard = pending_pair.write();
            if let Some(ref sess) = *pair_guard {
                if sess.peer_id == session_id || sess.peer_id == peer_addr.ip().to_string() {
                    *pair_guard = None;
                    state.set_pairing(None);
                }
            }
        }
        let snap = state.snapshot();
        let _ = app.emit("state-change", &snap);

        // Auto-recovery: Restore all parked windows if link drops or peer heartbeat times out
        let window_reg = app.state::<crate::window_manager::ParkedWindowRegistry>();
        let restored = window_reg.restore_all();
        if !restored.is_empty() {
            log::info!("[WindowHandoff] Server disconnect: restored {} parked window(s)", restored.len());
        }

        Ok(())
    }

    pub async fn finish_host_pairing(
        state: &AppState,
        app: &AppHandle,
        pending_pair: &Arc<RwLock<Option<PendingPairSession>>>,
        active_clients: Option<&Arc<RwLock<HashMap<String, ActiveClientSession>>>>,
        local_id: &str,
        local_name: &str,
        tls_fingerprint: &str,
    ) {
        let session = {
            let mut guard = pending_pair.write();
            guard.take()
        };
        if let Some(sess) = session {
            let raw_token = random_hex(16);
            let token = crate::transport::tls::format_beam_auth_token(&raw_token, tls_fingerprint);
            // The guest's address, so this side can reconnect on its own next launch.
            let mut peer_ip: Option<String> = None;
            if let Some(clients_map) = active_clients {
                let guard = clients_map.read();
                for client in guard.values() {
                    let pid = client.peer_id.read().clone();
                    if pid.as_deref() == Some(&sess.peer_id)
                        || client.id == sess.peer_id
                        || client.peer_addr.ip().to_string() == sess.peer_id
                    {
                        *client.authenticated.write() = true;
                        if peer_ip.is_none() {
                            peer_ip = Some(client.peer_addr.ip().to_string());
                        }
                    }
                }
            }
            {
                let mut s = state.inner.write();
                s.pairing = None;
                s.link.state = "connected".to_string();
                s.link.manual_off = false;
                s.link.mac_name = Some(sess.peer_name.clone());
                s.link.peer_name = Some(sess.peer_name.clone());
                let peer = PeerInfo {
                    id: sess.peer_id.clone(),
                    name: sess.peer_name.clone(),
                    os: sess.peer_os.clone(),
                    address: None,
                    port: Some(DEFAULT_PORT),
                    last_seen: Some(chrono::Utc::now().timestamp_millis() as u64),
                    invited: None,
                };
                if !s.guests.iter().any(|g| g.id == sess.peer_id) {
                    s.guests.push(peer.clone());
                }
                let fp = s.peer_fingerprints.get(&sess.peer_id).cloned();
                let addr = peer_ip.clone().or_else(|| {
                    s.found
                        .iter()
                        .find(|f| same_peer_id(&f.id, &sess.peer_id))
                        .and_then(|f| f.address.clone())
                });
                // Whoever held the primary slot before stays on the desk, with its token.
                s.retire_replaced_pair();
                s.paired = Some(crate::state::PairedPeer {
                    mac_id: sess.peer_id.clone(),
                    mac_name: sess.peer_name.clone(),
                    os: sess.peer_os.clone(),
                    address: addr,
                    token: Some(token.clone()),
                    tls_fingerprint: fp,
                });
                s.peer = Some(peer.clone());
                s.client = Some(peer);
            }
            // Paired for good: write it down so the next launch comes up paired.
            state.persist_pairs();
            state.persist_peers();
            let ok_msg = WireMessage {
                t: "pair.ok".to_string(),
                v: Some(1),
                token: Some(token),
                mac_id: Some(local_id.to_string()),
                mac_name: Some(local_name.to_string()),
                os: Some(current_os().to_string()),
                ..Default::default()
            };
            let _ = sess.tx.send(ok_msg).await;

            let welcome = WireMessage {
                t: "welcome".to_string(),
                v: Some(1),
                id: Some(local_id.to_string()),
                name: Some(local_name.to_string()),
                os: Some(current_os().to_string()),
                port: Some(DEFAULT_PORT),
                role: Some("host".to_string()),
                sw: Some(crate::kvm::virtual_desktop_size().0),
                sh: Some(crate::kvm::virtual_desktop_size().1),
                ..Default::default()
            };
            let _ = sess.tx.send(welcome).await;

            // Tell the connecting guest which side we are on; it puts us on the opposite
            // side of its own screen. Our desktop size lets it scale movement to its own.
            let side = state.inner.read().layout.side.clone();
            let (sw, sh) = crate::kvm::virtual_desktop_size();
            let layout_sync = WireMessage {
                t: "kvm.layout".to_string(),
                v: Some(1),
                // The receiver tie-breaks two devices that claim the same edge on the smaller
                // id. Without a sender id that comparison saw "" and the peer always won.
                o: Some(local_id.to_string()),
                side: Some(side.clone()),
                pc_side: Some(side),
                sw: Some(sw),
                sh: Some(sh),
                ..Default::default()
            };
            let _ = sess.tx.send(layout_sync).await;

            let snap = state.snapshot();
            let _ = app.emit("state-change", &snap);
        }
    }

    /// Inject one key on this computer. Kept in one place because macOS has to run both the
    /// input-method switch and the key itself on the main thread, in that order.
    fn inject_key(vk: u16, down: bool, ch: Option<String>, im: Option<String>) {
        log::debug!("[KVM] inject key vk={} down={}", vk, down);
        if down {
            let shortcut = crate::kvm::NativeInputInjector::ctrl_or_meta_held();
            // Only typing keys carry `ch`; an arrow key must not end an input method.
            if ch.is_some() {
                crate::inputmethod::incoming(im.as_deref(), shortcut);
            }
            let mapped = crate::keylayout::resolve(vk, ch.as_deref(), shortcut, true);
            crate::kvm::NativeInputInjector::key_event(mapped, true, false);
        } else {
            let mapped = crate::keylayout::resolve(vk, None, false, false);
            crate::kvm::NativeInputInjector::key_event(mapped, false, false);
        }
    }

    pub async fn dispatch_incoming(
        pkt: &WireMessage,
        peer_addr: &SocketAddr,
        app: &AppHandle,
        state: &AppState,
        peer_id_holder: &Arc<RwLock<Option<String>>>,
        pending_pair: &Arc<RwLock<Option<PendingPairSession>>>,
        authenticated: &Arc<RwLock<bool>>,
        active_clients: Option<&Arc<RwLock<HashMap<String, ActiveClientSession>>>>,
        out_tx: &mpsc::Sender<WireMessage>,
        local_id: &str,
        local_name: &str,
        tls_fingerprint: &str,
    ) {
        // The phone's file family is answered first and by its own pipelines
        // (`../specs/003-mount-without-adb/contracts/wire-file.md`). Left to the big match below
        // it fell into `_ =>` and a Save from Phone files did nothing at all (**T089**).
        //
        // Answered here, it also stood in front of the default-deny arm at the bottom of this
        // function, which is the only place the rest of the protocol checks a pairing token: a
        // host that had never paired could offer bytes and have them written. The families are
        // refused before the dispatch, so no pipeline and no answer is reachable without it.
        let route = file_route(pkt.t.as_str());
        if route != FileRoute::No && !phone_file_allowed(*authenticated.read()) {
            log::warn!(
                "[Auth] Dropping unauthenticated phone file packet '{}' from {}",
                pkt.t,
                peer_addr
            );
            return;
        }
        match route {
            FileRoute::Receive => {
                match app.try_state::<Arc<crate::phone::filein::FileIn>>() {
                    Some(filein) => {
                        filein.handle(pkt);
                    }
                    None => log::warn!(
                        "[File] {} arrived before the receive pipeline was ready",
                        pkt.t
                    ),
                }
                return;
            }
            FileRoute::Send => {
                match app.try_state::<Arc<crate::phone::fileout::FileOut>>() {
                    Some(fileout) => {
                        fileout.handle(pkt);
                    }
                    None => log::warn!(
                        "[File] {} arrived before the send pipeline was ready",
                        pkt.t
                    ),
                }
                return;
            }
            // Either side may cancel: the receive pipeline drops its part file, the send pipeline
            // stops reading. Both are told, because neither knows which one holds the file.
            FileRoute::Both => {
                if let Some(filein) = app.try_state::<Arc<crate::phone::filein::FileIn>>() {
                    filein.handle(pkt);
                }
                if let Some(fileout) = app.try_state::<Arc<crate::phone::fileout::FileOut>>() {
                    fileout.handle(pkt);
                }
                return;
            }
            // Fast files: this build never advertises `fx`, so a pull is answered "send it the
            // usual way" instead of leaving the sender waiting.
            FileRoute::Pull => {
                let _ = out_tx.send(file_pull_refusal(pkt)).await;
                return;
            }
            FileRoute::No => {}
        }
        match pkt.t.as_str() {
            "pair.start" => {
                log::info!("[Pairing] Received pair.start from {:?}", pkt.name);
                let sender_id = pkt.id.clone().unwrap_or_else(|| peer_addr.to_string());
                let sender_name = pkt.name.clone().unwrap_or_else(|| "Remote Device".to_string());
                let sender_os = pkt.os.clone().unwrap_or_else(|| "unknown".to_string());
                let commit = pkt.commit.clone();

                if let Some(commit_val) = commit {
                    let nm = random_hex(16);
                    {
                        let mut pair_guard = pending_pair.write();
                        *pair_guard = Some(PendingPairSession {
                            role: "host".to_string(),
                            peer_id: sender_id.clone(),
                            peer_name: sender_name.clone(),
                            peer_os: sender_os.clone(),
                            nw: None,
                            nm: Some(nm.clone()),
                            commit: Some(commit_val),
                            peer_fp: pkt.fingerprint.clone(),
                            code: None,
                            confirmed: false,
                            allowed: false,
                            tx: out_tx.clone(),
                        });
                    }

                    let nonce_msg = WireMessage {
                        t: "pair.nonce".to_string(),
                        v: Some(1),
                        nonce: Some(nm),
                        os: Some(current_os().to_string()),
                        fingerprint: Some(tls_fingerprint.to_string()),
                        ..Default::default()
                    };
                    let _ = out_tx.send(nonce_msg).await;
                }
            }
            "pair.nonce" => {
                log::info!("[Pairing] Received pair.nonce");
                let mut should_reveal = None;
                {
                    let mut pair_guard = pending_pair.write();
                    if let Some(ref mut session) = *pair_guard {
                        if session.role == "guest" {
                            if let (Some(ref nm_val), Some(ref nw_val)) = (&pkt.nonce, &session.nw) {
                                session.nm = Some(nm_val.clone());
                                // The host's real certificate (seen in the handshake); only a
                                // plaintext link, which has none, falls back to its claim.
                                let fp = session.peer_fp.as_deref()
                                    .filter(|f| !f.is_empty())
                                    .or(pkt.fingerprint.as_deref())
                                    .unwrap_or("");
                                let code = pair_code(fp, nw_val, nm_val);
                                session.code = Some(code.clone());
                                should_reveal = Some((nw_val.clone(), code, session.peer_name.clone(), session.peer_os.clone()));
                            }
                        }
                    }
                }

                if let Some((nw, code, name, os)) = should_reveal {
                    let reveal_msg = WireMessage {
                        t: "pair.reveal".to_string(),
                        v: Some(1),
                        nonce: Some(nw),
                        fingerprint: Some(tls_fingerprint.to_string()),
                        ..Default::default()
                    };
                    let _ = out_tx.send(reveal_msg).await;

                    state.set_pairing(Some(crate::state::PairingState {
                        phase: "code".to_string(),
                        role: "guest".to_string(),
                        mac_name: name,
                        os,
                        code,
                        allowed: false,
                        wired: false,
                        address: peer_addr.ip().to_string(),
                        error: String::new(),
                    }));
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                    crate::platform::set_window_visible_policy(&app, true);
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.show();
                        let _ = win.unminimize();
                        let _ = win.set_focus();
                    }
                }
            }
            "pair.reveal" => {
                log::info!("[Pairing] Received pair.reveal");
                let mut verified = false;
                let mut code_res = String::new();
                let mut peer_name_res = String::new();
                let mut peer_os_res = String::new();

                {
                    let mut pair_guard = pending_pair.write();
                    if let Some(ref mut session) = *pair_guard {
                        if session.role == "host" {
                            if let (Some(ref nw_val), Some(ref nm_val), Some(ref commit_val)) = (&pkt.nonce, &session.nm, &session.commit) {
                                if commit_of(nw_val).eq_ignore_ascii_case(commit_val) {
                                    session.nw = Some(nw_val.clone());
                                    // The host's own certificate fingerprint, not the one the guest
                                    // sends in reveal: the guest hashes the same certificate, which
                                    // it saw during the handshake.
                                    let code = pair_code(tls_fingerprint, nw_val, nm_val);
                                    session.code = Some(code.clone());
                                    verified = true;
                                    code_res = code;
                                    peer_name_res = session.peer_name.clone();
                                    peer_os_res = session.peer_os.clone();
                                } else {
                                    log::warn!("[Pairing] Nonce commitment mismatch!");
                                }
                            }
                        }
                    }
                }

                if verified {
                    state.set_pairing(Some(crate::state::PairingState {
                        phase: "request".to_string(),
                        role: "host".to_string(),
                        mac_name: peer_name_res,
                        os: peer_os_res,
                        code: code_res,
                        allowed: false,
                        wired: false,
                        address: peer_addr.ip().to_string(),
                        error: String::new(),
                    }));
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                    crate::platform::set_window_visible_policy(&app, true);
                    if let Some(win) = app.get_webview_window("main") {
                        let _ = win.show();
                        let _ = win.unminimize();
                        let _ = win.set_focus();
                    }
                }
            }
            "pair.confirm" => {
                log::info!("[Pairing] Received pair.confirm from peer");
                let mut should_finish = false;
                {
                    let mut pair_guard = pending_pair.write();
                    if let Some(ref mut session) = *pair_guard {
                        if session.role == "host" {
                            session.confirmed = true;
                            if session.allowed {
                                should_finish = true;
                            }
                        }
                    }
                }
                if should_finish {
                    Self::finish_host_pairing(state, app, pending_pair, active_clients, local_id, local_name, tls_fingerprint).await;
                }
            }
            "pair.ok" => {
                log::info!("[Pairing] Received pair.ok! Pairing successful.");
                let host_id = pkt.mac_id.clone().unwrap_or_else(|| peer_addr.to_string());
                let host_name = pkt.mac_name.clone().unwrap_or_else(|| "Remote Host".to_string());
                let host_os = pkt.os.clone().unwrap_or_else(|| "unknown".to_string());
                let host_token = pkt.token.clone();

                {
                    let mut s = state.inner.write();
                    s.pairing = None;
                    s.link.state = "connected".to_string();
                    s.link.manual_off = false;
                    s.link.mac_name = Some(host_name.clone());
                    s.link.peer_name = Some(host_name.clone());
                    let p_info = PeerInfo {
                        id: host_id.clone(),
                        name: host_name.clone(),
                        os: host_os.clone(),
                        address: Some(peer_addr.ip().to_string()),
                        port: Some(peer_addr.port()),
                        last_seen: Some(chrono::Utc::now().timestamp_millis() as u64),
                        invited: None,
                    };
                    s.peer = Some(p_info.clone());
                    s.client = Some(p_info);
                    let fp = s.peer_fingerprints.get(&host_id).cloned();
                    // Whoever held the primary slot before stays on the desk, with its token.
                    s.retire_replaced_pair();
                    s.paired = Some(crate::state::PairedPeer {
                        mac_id: host_id.clone(),
                        mac_name: host_name.clone(),
                        os: host_os.clone(),
                        address: Some(peer_addr.ip().to_string()),
                        token: host_token.clone(),
                        tls_fingerprint: fp,
                    });
                }
                *authenticated.write() = true;
                // Paired for good: write it down so the next launch comes up paired.
                state.persist_pairs();
                state.persist_peers();
                {
                    let mut pair_guard = pending_pair.write();
                    *pair_guard = None;
                }
                let hello = WireMessage {
                    t: "hello".to_string(),
                    v: Some(1),
                    mesh: Some(true),
                    id: Some(local_id.to_string()),
                    name: Some(local_name.to_string()),
                    os: Some(current_os().to_string()),
                    port: Some(DEFAULT_PORT),
                    role: Some("guest".to_string()),
                    token: host_token,
                    ..Default::default()
                };
                let _ = out_tx.send(hello).await;

                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "pair.cancel" => {
                log::info!("[Pairing] Received pair.cancel");
                {
                    let mut pair_guard = pending_pair.write();
                    *pair_guard = None;
                }
                state.set_pairing(None);
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "kvm.layout" => {
                // Which edge the other computer sits on, and how big its desktop is. Both are
                // written to `layout.json` and decide where the pointer crosses, so a host that
                // never paired must not be able to set them. This arm sits above the
                // default-deny one and was the only family up there that did not check.
                if !*authenticated.read() {
                    log::warn!(
                        "[Auth] Dropping unauthenticated kvm.layout packet from {}",
                        peer_addr
                    );
                    return;
                }
                // Its desktop size, for scaling pointer movement sent there. This
                // is learned even when the sides already agree.
                if let (Some(w), Some(h)) = (pkt.sw, pkt.sh) {
                    if w >= 2.0 && h >= 2.0 {
                        state.inner.write().kvm.peer_screen = Some((w, h));
                        crate::kvm::log_peer_screen(w, h);
                    }
                }
                let side = pkt.side.clone().or_else(|| pkt.pc_side.clone());
                if let Some(peer_side) = side {
                    let peer_id = pkt.o.clone().unwrap_or_default();
                    let ours = state.inner.read().layout.side.clone();
                    match layout_side_to_adopt(local_id, &peer_id, &ours, &peer_side) {
                        None => {}
                        Some(new_side) => {
                            log::info!(
                                "[KVM] The other computer is on our {}, so we sit on its {}",
                                peer_side,
                                new_side
                            );
                            {
                                let mut s = state.inner.write();
                                s.layout.side = new_side.to_string();
                                s.kvm.pc_side = Some(peer_side.clone());
                            }
                            let (along, edges) = {
                                let s = state.inner.read();
                                (s.layout.along, s.layout.edges.clone())
                            };
                            crate::pairstore::save_layout(new_side, along, &edges);
                            // Tell the other computer where we ended up, so both agree.
                            let (sw, sh) = crate::kvm::virtual_desktop_size();
                            let sync = WireMessage {
                                t: "kvm.layout".to_string(),
                                v: Some(1),
                                o: Some(local_id.to_string()),
                                side: Some(new_side.to_string()),
                                pc_side: Some(new_side.to_string()),
                                sw: Some(sw),
                                sh: Some(sh),
                                ..Default::default()
                            };
                            let _ = out_tx.send(sync).await;
                            let snap = state.snapshot();
                            let _ = app.emit("state-change", &snap);
                        }
                    }
                }
            }
            "media.audio" => {
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated media.audio packet from {}", peer_addr);
                } else {
                    crate::media::bridge::audio_incoming(app, state, pkt);
                }
            }
            "media.screen" => {
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated media.screen packet from {}", peer_addr);
                } else if let Some(ref data) = pkt.frame_b64 {
                    log::info!("[ScreenShare] frame received ({} bytes)", data.len());
                    let _ = app.emit(
                        "media-screen-received",
                        serde_json::json!({
                            "frame": data,
                            "w": pkt.w,
                            "h": pkt.height,
                            "fps": pkt.fps,
                        }),
                    );
                } else if let Some(ref frame) = pkt.frame_png {
                    // Older peers send the picture as bytes; wrap it the same way.
                    use base64::Engine;
                    let b64 = base64::prelude::BASE64_STANDARD.encode(frame);
                    let _ = app.emit(
                        "media-screen-received",
                        serde_json::json!({
                            "frame": format!("data:image/png;base64,{}", b64),
                            "w": pkt.w,
                            "h": pkt.height,
                        }),
                    );
                }
            }
            "files.folder" => {
                // What the other computer is offering to let this one read: a folder
                // name, a port and a one-time token. Turning it off withdraws the
                // address here as well.
                if !*authenticated.read() {
                    log::warn!(
                        "[Auth] Dropping unauthenticated files.folder packet from {}",
                        peer_addr
                    );
                } else {
                    let ip = peer_addr.ip().to_string();
                    let on = pkt.on.unwrap_or(false);
                    let (available, name, count) = match (on, pkt.shared_folder.clone()) {
                        (true, Some(info)) if info.port != 0 && !info.token.trim().is_empty() => {
                            crate::sharefolder::peer_shared(
                                &ip,
                                &info.name,
                                info.port,
                                &info.token,
                                info.files,
                            );
                            (true, info.name.clone(), info.files)
                        }
                        _ => {
                            crate::sharefolder::peer_cleared();
                            (false, String::new(), 0)
                        }
                    };
                    {
                        let mut s = state.inner.write();
                        s.files.smb.peer = Some(crate::state::SmbPeer {
                            mounted: available,
                            error: String::new(),
                            available,
                            name: name.clone(),
                            count,
                        });
                        s.files.smb.mount_message = if !available {
                            String::new()
                        } else {
                            let who = if name.is_empty() { "The other computer" } else { &name };
                            if count == 0 {
                                format!("{} is sharing an empty folder", who)
                            } else {
                                format!(
                                    "{} is sharing {} item{}",
                                    who,
                                    count,
                                    if count == 1 { "" } else { "s" }
                                )
                            }
                        };
                    }
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "terminal.key" => {
                // The other computer asking to be let in. Add its key here, then answer
                // with this computer's login name and whether its SSH server is up —
                // that answer is what the other side's Open Terminal needs.
                if !*authenticated.read() {
                    log::warn!(
                        "[Auth] Dropping unauthenticated terminal.key packet from {}",
                        peer_addr
                    );
                } else if let Some(pubkey) = pkt.ssh.as_deref() {
                    let allow = state.inner.read().terminal.allow_mac;
                    // Say which computer is speaking, because this line is shown on the
                    // other computer's Terminal page.
                    let here = {
                        let host = state.inner.read().about.pc.host.clone();
                        if host.is_empty() {
                            "This computer".to_string()
                        } else {
                            host
                        }
                    };
                    let (granted, message) = if !allow {
                        (
                            false,
                            format!("{} does not let the other computer open a terminal.", here),
                        )
                    } else {
                        match crate::terminal::install_authorized_key(pubkey) {
                            Ok(()) => {
                                let (service, svc_message) = crate::terminal::sshd_service_cached();
                                let running = service == "running";
                                let accepted =
                                    running && crate::terminal::peer_key_accepted(pubkey);
                                {
                                    let mut s = state.inner.write();
                                    s.terminal.server.service = service;
                                    s.terminal.server.message = svc_message.clone();
                                    s.terminal.server.mac_asked = true;
                                    s.terminal.server.info.enabled = accepted;
                                }
                                if accepted {
                                    (true, String::new())
                                } else if running {
                                    (
                                        false,
                                        format!(
                                            "{} needs its one-time setup before a terminal can open there.",
                                            here
                                        ),
                                    )
                                } else {
                                    (false, format!("{}: {}", here, svc_message))
                                }
                            }
                            Err(e) => (false, e),
                        }
                    };
                    let reply = WireMessage {
                        t: "terminal.ok".to_string(),
                        v: Some(1),
                        on: Some(granted),
                        user: Some(crate::terminal::local_user()),
                        port: Some(22),
                        message: Some(message),
                        ..Default::default()
                    };
                    let _ = out_tx.send(reply).await;
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "terminal.ok" => {
                // The other computer's answer: its login name when it will let us in,
                // otherwise why not.
                if !*authenticated.read() {
                    log::warn!(
                        "[Auth] Dropping unauthenticated terminal.ok packet from {}",
                        peer_addr
                    );
                } else {
                    let granted = pkt.on.unwrap_or(false);
                    let user = pkt.user.clone().unwrap_or_default();
                    // The name is the other computer's, and this side puts it on an `ssh` command
                    // line and into `~/.ssh/config`. A name that is not a plain login name is
                    // treated as no answer at all, never stored.
                    let usable = granted && crate::terminal::valid_user(&user);
                    let user = user.trim().to_string();
                    let message = pkt.message.clone().unwrap_or_default();
                    {
                        let mut s = state.inner.write();
                        s.terminal.user = if usable { user } else { String::new() };
                        s.terminal.status = if usable {
                            "ready".to_string()
                        } else {
                            "unavailable".to_string()
                        };
                        s.terminal.message = message;
                    }
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "screen.state" => {
                // What the other computer is sharing, so this page shows the same
                // thing its Share screen page shows.
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated screen.state packet from {}", peer_addr);
                } else {
                    let on = pkt.on.unwrap_or(false);
                    let mode = if on {
                        pkt.mode.clone().unwrap_or_else(|| "mirror".to_string())
                    } else {
                        "off".to_string()
                    };
                    let remote = pkt.remote.unwrap_or(true);
                    let modes = pkt
                        .modes
                        .clone()
                        .unwrap_or_else(|| vec!["mirror".to_string(), "extend".to_string()]);
                    {
                        let mut s = state.inner.write();
                        if let Some(ref name) = pkt.name {
                            if !name.is_empty() {
                                s.stream.name = name.clone();
                            }
                        }
                        s.stream.remote = Some(serde_json::json!({
                            "on": on,
                            "mode": mode,
                            "remote": remote,
                            "modes": modes,
                        }));
                    }
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "screen.ctl" => {
                // The other computer asking to start, stop or switch this screen.
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated screen.ctl packet from {}", peer_addr);
                } else {
                    let want_on = pkt.on.unwrap_or(false);
                    let allowed = state.inner.read().pc_screen.remote;
                    if want_on && !allowed {
                        log::info!("[Sharing] Refused a screen request: remote start is off here");
                        // Say where we stand, so the other page stops waiting.
                        crate::streaming::announce_screen_state(state, app);
                    } else {
                        crate::streaming::apply_sharing(pkt.mode.as_deref(), want_on, state, app);
                    }
                }
            }
            // Default deny: anything that is not the handshake itself needs a peer that has
            // proved it is paired. The old shape listed ~40 types and dropped them when the
            // link was unauthenticated, which left every unlisted type — including six
            // kvm.* control packets — implicitly allowed.
            _ if !auth_exempt(&pkt.t) && !*authenticated.read() => {
                log::warn!(
                    "[Auth] Dropping unauthenticated packet '{}' from {}",
                    pkt.t,
                    peer_addr
                );
            }
            "hello" | "welcome" => {
                // Identity is recorded only after the token proves it, below. Recording it here
                // let an unauthenticated hello dictate the id later used by take/chain routing
                // and by the roster, so "who is driving me" could be forged before any
                // credential was checked.

                // Verify authorization strictly via pairing token. Each paired device holds its
                // own secret, so a desk with several screens does not depend on which one paired
                // last (the mesh keeps every pair, not only the most recent).
                let matched_peer = state.authenticate_peer(
                    pkt.id.as_deref(),
                    pkt.token.as_deref(),
                    Some(&peer_addr.ip().to_string()),
                );
                // A `welcome` carries no token: it is the answer to a dial that already proved
                // this side to the other. What proves the other side here is the certificate we
                // pinned on the way in, so the welcome is trusted only as the device recorded at
                // that address, and only while it names that device.
                let matched_peer = matched_peer.or_else(|| {
                    if pkt.t != "welcome" {
                        return None;
                    }
                    let known = state.paired_at(&peer_addr.ip().to_string())?;
                    welcome_identity(pkt.id.as_deref(), &known.mac_id).then_some(known.mac_id)
                });
                let is_auth = matched_peer.is_some();

                // Refuse before doing anything else, and never answer: a `welcome` we send is
                // trusted by the caller on its pinned certificate alone, so answering a hello
                // whose token failed is what made one side report a session the other had
                // already refused (`handshake`).
                if handshake(&pkt.t, is_auth) == Handshake::Refuse {
                    log::warn!(
                        "[Auth] Unauthenticated {} from {} ({:?}) - not adding client",
                        pkt.t,
                        peer_addr,
                        pkt.id
                    );
                    if pkt.t == "hello" {
                        let name = pkt
                            .name
                            .clone()
                            .unwrap_or_else(|| peer_addr.ip().to_string());
                        let text = crate::mesh::refusal_text("auth", &name);
                        let _ = out_tx
                            .send(WireMessage {
                                t: "mesh.refused".to_string(),
                                v: Some(1),
                                why: Some("auth".to_string()),
                                name: Some(name),
                                message: Some(text),
                                ..Default::default()
                            })
                            .await;
                    }
                    return;
                }

                // Only an authenticated handshake reaches here: the refusal above returned.
                if is_auth {
                    *authenticated.write() = true;
                    // The token proved an identity, and that identity is what the session is
                    // recorded under: a peer that only named its address still gets its real id.
                    if let Some(ref id) = matched_peer {
                        *peer_id_holder.write() = Some(id.clone());
                    }
                    log::info!("[Auth] Peer {} ({:?}) authenticated successfully via pairing token", peer_addr, pkt.id);
                    // How big the other desktop is, so pointer movement sent there
                    // can be scaled to fill it instead of moving 1:1.
                    if let (Some(w), Some(h)) = (pkt.sw, pkt.sh) {
                        if w >= 2.0 && h >= 2.0 {
                            state.inner.write().kvm.peer_screen = Some((w, h));
                            crate::kvm::log_peer_screen(w, h);
                        }
                    }
                }

                let addr_str = if peer_addr.ip().is_unspecified() || peer_addr.ip().is_loopback() {
                    None
                } else {
                    Some(peer_addr.ip().to_string())
                };
                let info = PeerInfo {
                    id: matched_peer
                        .clone()
                        .or_else(|| pkt.id.clone())
                        .unwrap_or_else(|| peer_addr.to_string()),
                    name: pkt.name.clone().unwrap_or_else(|| "Remote Peer".to_string()),
                    os: pkt.os.clone().unwrap_or_else(|| "unknown".to_string()),
                    address: addr_str,
                    port: pkt.port.or(Some(peer_addr.port())),
                    last_seen: Some(chrono::Utc::now().timestamp_millis() as u64),
                    invited: None,
                };

                let mut desk_full = false;
                if is_auth {
                    let recorded = state.add_client(info.clone());
                    if recorded {
                        // One line per session joining, with how many are connected: the desk's
                        // shape is what most reports are about (`T055`).
                        let here = state.inner.read().mesh.sessions.len();
                        log::info!(
                            "[Mesh] Session with {} ({}) added; {} device(s) connected",
                            info.id,
                            info.os,
                            here
                        );
                    }
                    // What the device can do comes from the message that introduced it: a device
                    // that does not say it speaks the mesh is an older app and is treated as one.
                    state.learn_session_capabilities(&info.id, pkt.mesh == Some(true));
                    // Remember the pair, so this screen is found again on the next launch and
                    // the other devices can be introduced to it (`FR-021`).
                    state.remember_peer(
                        &info.id,
                        &info.name,
                        &info.os,
                        info.address.clone(),
                        pkt.token.clone(),
                    );
                    state.set_pairing(None);
                    if let Some(ref macs) = pkt.macs {
                        crate::wol::record_peer_wol_info(
                            state,
                            &info.id,
                            &info.name,
                            &info.os,
                            macs.clone(),
                            info.address.as_deref(),
                        );
                    }
                    if !recorded {
                        // The desk holds its ten devices: say so where the person can act on it,
                        // and do not pretend the link works (`FR-005`).
                        desk_full = true;
                        let text = crate::mesh::refusal_text("limit", &info.name);
                        log::warn!("[Mesh] {} ({} from {})", text, info.id, peer_addr);
                        state.inner.write().link.message = Some(text.clone());
                        let _ = out_tx
                            .send(WireMessage {
                                t: "mesh.refused".to_string(),
                                v: Some(1),
                                why: Some("limit".to_string()),
                                name: Some(info.name.clone()),
                                message: Some(text),
                                ..Default::default()
                            })
                            .await;
                        let snap = state.snapshot();
                        let _ = app.emit("state-change", &snap);
                    }
                }

                if desk_full {
                    // Say goodbye rather than leave a link that would silently do nothing.
                    let _ = out_tx
                        .send(WireMessage {
                            t: "bye".to_string(),
                            v: Some(1),
                            id: Some(local_id.to_string()),
                            ..Default::default()
                        })
                        .await;
                    return;
                }

                // A device joining a mesh should not have to be told what was copied before it
                // arrived: ask every device for the current item, and keep the newest answer
                // (`FR-020`). With two devices there is nothing to ask — both ends send their own
                // copies as they always have.
                if state.mesh_active() {
                    let _ = out_tx
                        .send(WireMessage {
                            t: "clip.request".to_string(),
                            v: Some(1),
                            ..Default::default()
                        })
                        .await;
                }

                if pkt.t == "hello" {
                    // Prove who we are as well: the peer checks this token against the pairing
                    // it stored, the same way we checked theirs. The token is the one shared with
                    // *this* device: with several paired, the primary pair's would be refused,
                    // so there is deliberately no fallback to `state.paired`.
                    let our_token = matched_peer.as_deref().and_then(|id| state.token_for(id));
                    let (welcome_w, welcome_h) = crate::kvm::virtual_desktop_size();
                    let welcome = WireMessage {
                        t: "welcome".to_string(),
                        v: Some(1),
                        mesh: Some(true),
                        id: Some(local_id.to_string()),
                        name: Some(local_name.to_string()),
                        os: Some(current_os().to_string()),
                        port: Some(DEFAULT_PORT),
                        role: Some("host".to_string()),
                        token: our_token,
                        sw: Some(welcome_w),
                        sh: Some(welcome_h),
                        ..Default::default()
                    };
                    let _ = out_tx.send(welcome).await;

                    // A phone that just introduced itself must be told which of its capabilities
                    // this computer has on: `Hub.kt` starts nothing until `hub.policy` says so,
                    // which is why every hub page stayed dead on both sides.
                    if pkt.os.as_deref() == Some("android") {
                        let hub = state.inner.read().hub.clone();
                        let _ = out_tx.send(crate::phone::hub_policy_packet(&hub)).await;
                    }

                    // Tell the connecting peer which side we are on; it flips it for itself.
                    let side = state.inner.read().layout.side.clone();
                    let (sw, sh) = crate::kvm::virtual_desktop_size();
                    let layout_sync = WireMessage {
                        t: "kvm.layout".to_string(),
                        v: Some(1),
                        o: Some(local_id.to_string()),
                        side: Some(side.clone()),
                        pc_side: Some(side),
                        sw: Some(sw),
                        sh: Some(sh),
                        ..Default::default()
                    };
                    let _ = out_tx.send(layout_sync).await;

                    // Share our monitor geometry so cursor portals can target specific displays.
                    let my_displays = {
                        let d = state.local_displays();
                        if d.is_empty() {
                            let fresh = crate::kvm::native_displays();
                            state.set_local_displays(fresh.clone());
                            fresh
                        } else {
                            d
                        }
                    };
                    if !my_displays.is_empty() {
                        let _ = out_tx
                            .send(WireMessage {
                                t: "kvm.displays".to_string(),
                                v: Some(1),
                                displays: Some(my_displays),
                                ..Default::default()
                            })
                            .await;
                    }

                    // And what we share, so its Receive screen page starts out right.
                    let _ = out_tx
                        .send(crate::streaming::screen_state_message(state))
                        .await;

                    // Who we are linked to, so a device that was paired with one computer
                    // appears on the others without a new code (`FR-021`).
                    if state.mesh_active() {
                        let roster = { state.inner.read().mesh.roster_message() };
                        let _ = out_tx.send(roster).await;
                    }
                } else {
                    let my_displays = {
                        let d = state.local_displays();
                        if d.is_empty() {
                            let fresh = crate::kvm::native_displays();
                            state.set_local_displays(fresh.clone());
                            fresh
                        } else {
                            d
                        }
                    };
                    if !my_displays.is_empty() {
                        let _ = out_tx
                            .send(WireMessage {
                                t: "kvm.displays".to_string(),
                                v: Some(1),
                                displays: Some(my_displays),
                                ..Default::default()
                            })
                            .await;
                    }
                }

                // A device joined: everybody else should hear about it, and any paired device
                // that is not here yet is worth dialling once.
                if let Some(net) = app.try_state::<NetworkManager>().map(|n| n.inner().clone()) {
                    net.broadcast_roster();
                    if state.mesh_active() {
                        net.dial_known_peers();
                    }
                }

                // Notifications: tell the other computer whether this one shows its.
                let accept = {
                    let s = state.inner.read();
                    s.notifs.enabled && s.notifs.receive
                };
                let _ = out_tx
                    .send(WireMessage {
                        t: "notif.policy".to_string(),
                        v: Some(1),
                        accept: Some(accept),
                        ..Default::default()
                    })
                    .await;

                // Sound: and whether this one plays the other's.
                let audio_accept = {
                    let s = state.inner.read();
                    s.audio.enabled && s.audio.receive
                };
                let _ = out_tx
                    .send(WireMessage {
                        t: "audio.policy".to_string(),
                        v: Some(1),
                        accept: Some(audio_accept),
                        ..Default::default()
                    })
                    .await;

                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            // The computer we dialled has no room for another device (`FR-005`). Say why where
            // the person can see it, instead of leaving a link that looks connected and does nothing.
            "mesh.refused" => {
                let name = pkt
                    .name
                    .clone()
                    .or_else(|| pkt.id.clone())
                    .unwrap_or_else(|| "The other computer".to_string());
                let why = pkt.why.clone().unwrap_or_else(|| "limit".to_string());
                let text = pkt
                    .message
                    .clone()
                    .unwrap_or_else(|| crate::mesh::refusal_text(&why, &name));
                log::warn!("[Mesh] {}", text);
                {
                    let mut st = state.inner.write();
                    st.mesh.refusal(pkt.id.as_deref().unwrap_or(&name), &why);
                    st.link.message = Some(text);
                }
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "bye" => {
                // Read before the removal; see the note in the client-session teardown.
                let was_driving = state.inner.read().input == "driving";
                if let Some(ref pid) = pkt.id {
                    state.remove_client(pid);
                }
                state.remove_client(&peer_addr.ip().to_string());
                if let Some(net) = app.try_state::<NetworkManager>() {
                    net.broadcast_roster();
                    net.set_notif_accept(false);
                    net.set_audio_accept(false);
                }
                crate::media::bridge::apply_audio(app, &state);
                // `remove_client` already sent the pointer home; see the note above.
                crate::kvm::NativeInputInjector::release_all_keys();
                if was_driving {
                    crate::kvm::NativeInputInjector::recenter_local_cursor();
                }
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
                let window_reg = app.state::<crate::window_manager::ParkedWindowRegistry>();
                let _ = window_reg.restore_all();
            }
            // Input and handovers name exactly one device. With three or more connected, a packet
            // meant for another device must not make this one take the pointer, type, or accept a
            // handover nobody asked it to accept. Pooled messages are excluded on purpose: their
            // `d` is the origin's link list for dedupe and relay, not an address.
            _ if is_single_target(&pkt.t)
                && !addressed_to_local(pkt, local_id, &state.inner.read().addresses) =>
            {
                log::debug!(
                    "[Mesh] Ignoring '{}' from {}: addressed to {:?}, not to this device",
                    pkt.t,
                    peer_addr,
                    pkt.d
                );
            }
            "k.mm" | "remote.mm" if mouse_accepted(&state) => {
                // Inbound relative mouse / phone remote move. The delta can be
                // fractional because the sending side scales it to this screen,
                // so whole pixels are taken here and the remainder is carried
                // into the next packet instead of being rounded away.
                if let (Some(dx), Some(dy)) = (pkt.dx, pkt.dy) {
                    let (ix, iy) = crate::kvm::accumulate_motion(dx, dy);
                    if ix != 0 || iy != 0 {
                        crate::kvm::NativeInputInjector::move_cursor_relative(ix, iy);
                    }
                    if (ix != 0 || iy != 0)
                        && FIRST_MOVE_SINCE_TAKE.swap(false, std::sync::atomic::Ordering::Relaxed)
                    {
                        let now = crate::kvm::NativeInputInjector::cursor_position()
                            .map(|(x, y)| format!("({:.0}, {:.0})", x, y))
                            .unwrap_or_else(|| "(unknown)".to_string());
                        log::info!(
                            "[KVM] Movement from {} arrived: d=({:.1}, {:.1}) -> pointer at {}",
                            peer_addr.ip(),
                            dx,
                            dy,
                            now
                        );
                    }
                    // A chain or portal exit: check if the driven pointer pushed into an armed
                    // return portal first, then fall back to normal edge chaining (`kvm.next`).
                    let chain_hit =
                        crate::mesh::chain::apply(crate::kvm::virtual_desktop_size(), dx, dy);
                    let (portal_only, portal_exit) =
                        crate::kvm::check_driven_portal_return(&state, dx, dy);
                    if let Some(payload) = portal_exit {
                        let from = {
                            let pid = peer_id_holder.read().clone();
                            state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                        };
                        let driven_by_them = {
                            let s = state.inner.read();
                            s.mesh.is_driven_by(&from) || (!state.mesh_active() && s.input == "driven")
                        };
                        if driven_by_them {
                            log::info!(
                                "[Portals] Driven pointer returning via portal '{}' (offset {:.3}) to {}",
                                payload.id,
                                payload.offset,
                                from
                            );
                            let mut home_msg = crate::kvm::release_to_home_with_portal(
                                &state,
                                &app,
                                Some(payload),
                            );
                            home_msg.d = Some(vec![from]);
                            let _ = out_tx.send(home_msg).await;
                            crate::mesh::chain::reset();
                        }
                    } else if !portal_only {
                        if let Some((side, frac)) = chain_hit {
                            let from = {
                                let pid = peer_id_holder.read().clone();
                                state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                            };
                            let driven_by_them = {
                                let s = state.inner.read();
                                s.mesh.is_driven_by(&from)
                            };
                            if driven_by_them {
                                if let crate::mesh::CrossingTarget::Device(to) =
                                    state.crossing_target(side)
                                {
                                    // The device driving us is the one we came from: leaving towards
                                    // it is a return, which it notices from its own movement.
                                    if to != from {
                                        let route = state.inner.read().mesh.peer_route;
                                        log::info!(
                                            "[Mesh] The pointer left on our {} towards {}; asking {} to take it",
                                            side,
                                            to,
                                            from
                                        );
                                        let _ = out_tx
                                            .send(WireMessage {
                                                t: "kvm.next".to_string(),
                                                v: Some(1),
                                                route: Some(route),
                                                to: Some(to),
                                                side: Some(side.to_string()),
                                                edge_at: Some(frac),
                                                d: Some(vec![from.clone()]),
                                                ..Default::default()
                                            })
                                            .await;
                                        crate::mesh::chain::reset();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "k.md" | "remote.md" if mouse_accepted(&state) => {
                // Mouse down
                if let Some(b) = pkt.b {
                    let btn = match b {
                        0 => crate::kvm::MouseButton::Left,
                        1 => crate::kvm::MouseButton::Right,
                        _ => crate::kvm::MouseButton::Middle,
                    };
                    crate::kvm::NativeInputInjector::mouse_button(btn, true);
                }
            }
            "k.mu" | "remote.mu" if mouse_accepted(&state) => {
                // Mouse up
                if let Some(b) = pkt.b {
                    let btn = match b {
                        0 => crate::kvm::MouseButton::Left,
                        1 => crate::kvm::MouseButton::Right,
                        _ => crate::kvm::MouseButton::Middle,
                    };
                    crate::kvm::NativeInputInjector::mouse_button(btn, false);
                }
            }
            "k.wh" | "remote.wh" if mouse_accepted(&state) => {
                // Mouse wheel / trackpad scroll. The direction is decided where the
                // scroll lands: the setting sits with the computer being driven, and
                // that is also the one whose apps move under it.
                //
                // The deltas are the peer's, and an `as i32` cast saturates at the type's
                // limits: one packet could ask an application to scroll by two billion units.
                // A wheel notch is about 100, so ±10 000 leaves every real gesture intact.
                let dx = pkt.dx.unwrap_or(0.0).clamp(-10_000.0, 10_000.0) as i32;
                let dy = pkt.dy.unwrap_or(0.0).clamp(-10_000.0, 10_000.0) as i32;
                let reverse = state.inner.read().kvm.reverse_scroll;
                let (dx, dy) = if reverse { (-dx, -dy) } else { (dx, dy) };
                crate::kvm::NativeInputInjector::mouse_wheel(dx, dy);
            }
            "k.kd" | "remote.kd" => {
                // Typing arrives only while this computer is set to accept it.
                let accepted = {
                    let s = state.inner.read();
                    s.kvm.keyboard && s.kvm.linked && s.kvm.be_driven
                };
                if !accepted {
                    log::debug!("[KVM] Ignoring a key: keyboard sharing is off here");
                } else if let Some(vk) = pkt.vk {
                    crate::kvm::note_driven_key(vk as u16, true);
                    // Ctrl+Alt+V is the file paste: ask the computer the files were
                    // copied on for them, and do not type the V into an app here.
                    if crate::fileclip::note_key(vk as u16, true) {
                        log::info!("[FileClip] Ctrl+Alt+V: asking the other computer for its copied files");
                        let ask = WireMessage {
                            t: "fclip.paste".to_string(),
                            v: Some(1),
                            ..Default::default()
                        };
                        let _ = out_tx.send(ask).await;
                    } else {
                        let ch = pkt.ch.clone();
                        let im = pkt.im.clone();
                        // The input-method switch and the key it applies to both run on the
                        // main thread, in that order: macOS requires it for its text-input
                        // services, and on Windows the worker threads are not guaranteed to
                        // be attached to the interactive desktop, which makes SendInput fail.
                        {
                            let _ = app.run_on_main_thread(move || {
                                Self::inject_key(vk as u16, true, ch, im)
                            });
                        }
                    }
                }
            }
            "k.ku" | "remote.ku" => {
                if let Some(vk) = pkt.vk {
                    crate::kvm::note_driven_key(vk as u16, false);
                    // The release of the V that started a file paste is used up with it.
                    if !crate::fileclip::note_key(vk as u16, false) {
                        let _ = app.run_on_main_thread(move || {
                            Self::inject_key(vk as u16, false, None, None)
                        });
                    }
                }
            }
            "fclip.paste" => {
                // The other computer pressed Ctrl+Alt+V while its pointer is here:
                // the files copied on this computer travel over as a normal batch
                // transfer and land in the receiving computer's received folder.
                if !*authenticated.read() {
                    log::warn!(
                        "[Auth] Dropping unauthenticated fclip.paste packet from {}",
                        peer_addr
                    );
                } else {
                    let copied = crate::fileclip::clipboard_files();
                    if copied.is_empty() {
                        log::info!(
                            "[FileClip] Nothing to paste: no files are copied on this computer"
                        );
                    } else {
                        log::info!(
                            "[FileClip] Sending {} copied file(s) for the paste",
                            copied.len()
                        );
                        let app = app.clone();
                        let state = state.clone();
                        tauri::async_runtime::spawn(async move {
                            let network = app.state::<NetworkManager>().inner().clone();
                            let transfer = app
                                .state::<crate::transport::transfer::TransferManager>()
                                .inner()
                                .clone();
                            let phone = app.state::<crate::phone::PhoneManager>().inner().clone();
                            if let Err(e) = crate::commands::send_files_to_peer(
                                copied, None, &network, &state, &phone, &transfer, &app,
                            )
                            .await
                            {
                                log::warn!("[FileClip] paste failed: {}", e);
                            }
                        });
                    }
                }
            }
            "clip.request" => {
                // A device that has just connected asks what is on the clipboard. The answer is
                // the item as it was published, with its original `ts`/`o`/`s`
                // (`contracts/wire.md`): the requester applies it only if it beats what it already
                // has, so a stale answer changes nothing anywhere.
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated clip.request from {}", peer_addr);
                } else if let Some(net) = app.try_state::<NetworkManager>() {
                    let answer = net.inner().clipboard.lock().last.clone();
                    if let Some(item) = answer {
                        let from = {
                            let pid = peer_id_holder.read().clone();
                            state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                        };
                        if net.inner().send_stamped_to(&from, &item) {
                            log::info!("[Clipboard] Sent the current copy to {}", from);
                        }
                    }
                }
            }
            "mesh.roster" => {
                // Who is connected to whom, from a device we have a session with (`mesh/roster.rs`).
                // Advisory only: it fills the device list, and it is how this device learns of a
                // paired screen to dial. It never grants trust, so a device the person removed is
                // dropped from it (`FR-022`).
                let from = {
                    let pid = peer_id_holder.read().clone();
                    state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                };
                let forgotten = state.forgotten_ids();
                let taken = {
                    let mut s = state.inner.write();
                    s.mesh.handle_roster(&from, &pkt, &forgotten)
                };
                if taken {
                    log::debug!("[Mesh] Roster from {} taken", from);
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                    // The desk is up and this device now knows who else belongs to it: reach the
                    // ones we are paired with but not connected to (`T049`).
                    if let Some(net) = app.try_state::<NetworkManager>() {
                        net.dial_known_peers();
                    }
                }
            }
            "clip" => {
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated clip packet from {}", peer_addr);
                } else if let Some(ref text) = pkt.text {
                    let (on, receive, max_kb) = {
                        let s = state.inner.read();
                        (s.clipboard.enabled, s.clipboard.receive, s.clipboard.max_kb.max(1))
                    };
                    if !on || !receive {
                        log::debug!(
                            "[Clipboard] Ignoring incoming text: clipboard off or receive direction off"
                        );
                    } else if text.len() as u64 > max_kb as u64 * 1024 {
                        log::debug!(
                            "[Clipboard] Ignoring incoming text of {} bytes (limit {} KB)",
                            text.len(),
                            max_kb
                        );
                    } else {
                        // Which device sent it, for the pool stamps and for naming the copy.
                        let from = {
                            let pid = peer_id_holder.read().clone();
                            state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                        };
                        let net = app.try_state::<NetworkManager>().map(|n| n.inner().clone());
                        // Pooled while the mesh is active: deduplicated, relayed one hop further
                        // and applied only when it is newer than the newest copy here (`FR-018`).
                        // With one device this is exactly the two-device path.
                        let item = match net {
                            Some(net) => net.accept_clip_item(
                                &from,
                                &pkt,
                                crate::mesh::clip::Kind::Text,
                                None,
                            ),
                            // No network handle (never in the app): apply it as before.
                            None => Some(pkt.clone()),
                        };
                        if let Some(item) = item {
                            let text = item.text.clone().unwrap_or_else(|| text.clone());
                            crate::kvm::set_shared_clipboard_text(&text);
                            // Let the watcher know this is not a fresh local copy.
                            crate::kvm::note_remote_clipboard_text(&text);
                            if state.record_clipboard_item(
                                text.clone(),
                                "in",
                                text.len() as u64,
                                None,
                            ) {
                                let snap = state.snapshot();
                                let _ = app.emit("state-change", &snap);
                            }
                        }
                    }
                }
            }
            "clip.image" => {
                if !*authenticated.read() {
                    log::warn!("[Auth] Dropping unauthenticated clip.image packet from {}", peer_addr);
                } else if pkt.png.is_some() {
                    let (on, receive, images) = {
                        let s = state.inner.read();
                        (s.clipboard.enabled, s.clipboard.receive, s.clipboard.images)
                    };
                    if !on || !receive || !images {
                        log::debug!(
                            "[Clipboard] Ignoring incoming picture: off, direction off, or pictures off"
                        );
                    } else {
                        let from = {
                            let pid = peer_id_holder.read().clone();
                            state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                        };
                        let net = app.try_state::<NetworkManager>().map(|n| n.inner().clone());
                        // Pooled while the mesh is active: deduplicated, relayed, newest wins
                        // (`FR-018`). A picture and a text share one newest-copy rule, so a
                        // picture copied later wins over text and the other way round.
                        let item = match net {
                            Some(net) => net.accept_clip_item(
                                &from,
                                &pkt,
                                crate::mesh::clip::Kind::Image,
                                pkt.id.clone(),
                            ),
                            None => Some(pkt.clone()),
                        };
                        if let Some(item) = item {
                            if let Some(ref b64) = item.png {
                                use base64::Engine;
                                // The size limit used to be applied after the decode, so a peer
                                // could make this side allocate whatever it liked before the
                                // check ran. Base64 is never more than 4/3 of its bytes, so the
                                // encoded length refuses an oversized picture before decoding,
                                // and the decoded length is checked as well.
                                let max_encoded = crate::kvm::CLIP_IMAGE_MAX_BYTES / 3 * 4 + 8;
                                let decoded = if b64.len() > max_encoded {
                                    log::warn!(
                                        "[Clipboard] Refusing a picture of {} encoded bytes from {} (limit {} bytes)",
                                        b64.len(),
                                        peer_addr,
                                        crate::kvm::CLIP_IMAGE_MAX_BYTES
                                    );
                                    None
                                } else {
                                    base64::prelude::BASE64_STANDARD.decode(b64).ok().filter(|bytes| {
                                        let fits = bytes.len() <= crate::kvm::CLIP_IMAGE_MAX_BYTES;
                                        if !fits {
                                            log::warn!(
                                                "[Clipboard] Refusing a decoded picture of {} bytes from {}",
                                                bytes.len(),
                                                peer_addr
                                            );
                                        }
                                        fits
                                    })
                                };
                                if let Some(png_bytes) = decoded {
                                    if crate::kvm::set_shared_clipboard_image(&png_bytes) {
                                        crate::kvm::note_remote_clipboard_image(&png_bytes);
                                        let w = item.w.unwrap_or(0);
                                        let h = item.height.unwrap_or(0);
                                        let thumb = crate::kvm::clipboard_thumb(
                                            &png_bytes,
                                            w,
                                            h,
                                            item.shot.unwrap_or(false),
                                        );
                                        if state.record_clipboard_item(
                                            format!("Picture · {} × {}", w, h),
                                            "in",
                                            png_bytes.len() as u64,
                                            thumb,
                                        ) {
                                            let snap = state.snapshot();
                                            let _ = app.emit("state-change", &snap);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "apps.want" => {
                // The other computer's Apps page asks what is installed here. Only
                // answer while this computer allows its apps to be opened from there,
                // so turning that direction off really turns it off.
                let allow = state.inner.read().pc_apps.allow;
                if !allow {
                    log::info!("[Apps] Refused the other computer's app list: opening is off here");
                } else {
                    let list = crate::parity::scan_app_entries();
                    log::info!("[Apps] Sending our {} apps to the other computer", list.len());
                    let reply = WireMessage {
                        t: "apps.list".to_string(),
                        v: Some(1),
                        apps: Some(list),
                        ..Default::default()
                    };
                    let _ = out_tx.send(reply).await;
                }
            }
            "apps.list" => {
                let list = pkt.apps.clone().unwrap_or_default();
                log::info!("[Apps] Received {} apps from the other computer", list.len());
                {
                    let mut s = state.inner.write();
                    s.apps.loading = false;
                    s.apps.peer_pc = true;
                    s.apps.message = if list.is_empty() {
                        "The other computer has no apps to show".to_string()
                    } else {
                        String::new()
                    };
                    s.apps.list = list
                        .into_iter()
                        .filter(|x| !x.name.trim().is_empty())
                        .collect();
                }
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "apps.launch" => {
                let allow = state.inner.read().pc_apps.allow;
                // `name` carries the id the other computer's list used, which is what
                // launching needs here (a bundle name, a `.desktop` id, an exe name).
                let id = pkt.name.clone().unwrap_or_default();
                if id.trim().is_empty() {
                    // Nothing to open.
                } else if !allow {
                    log::info!("[Apps] Refused to open '{}': opening is off here", id);
                } else {
                    log::info!("[Apps] The other computer asked to open '{}'", id);
                    let result = crate::parity::launch_app_here(&id);
                    if let Err(e) = &result {
                        log::warn!("[Apps] Could not open '{}': {}", id, e);
                    }
                    {
                        // Show the same thing on this computer's Apps page, so its
                        // "let the other computer use my apps" row says what happened.
                        let mut s = state.inner.write();
                        s.pc_apps.message = match &result {
                            Ok(()) => format!("Opened {} for the other computer", id),
                            Err(e) => format!("Could not open {}: {}", id, e),
                        };
                    }
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "kvm.take" => {
                // Only take the pointer when this computer is set to accept it: the
                // Cursor master switch, the "use the other computer's mouse here"
                // direction, and the overall link must all be on. Otherwise say so, so
                // the other computer hands control straight back instead of hiding its
                // pointer on a screen nobody is driving.
                // A take with no `route` comes from a build without the mesh: it gets the
                // exact answer it has always had.
                let from = {
                    let pid = peer_id_holder.read().clone();
                    state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                };
                let keyboard_only = pkt.mouse == Some(false);
                let (accepted, driving_now, linked, be_driven, keyboard) = {
                    let s = state.inner.read();
                    (
                        s.kvm.mouse && s.kvm.linked && s.kvm.be_driven,
                        s.input == "driving",
                        s.kvm.linked,
                        s.kvm.be_driven,
                        s.kvm.keyboard,
                    )
                };
                if pkt.route.is_none() {
                    if driving_now {
                        // Both computers reached across at the same moment. The one already
                        // driving keeps control and the other goes home, so the pair cannot
                        // end up each waiting for the other with neither taking input.
                        log::info!("[KVM] Ignored the other computer's pointer: this computer is already driving it");
                        let home = WireMessage {
                            t: "kvm.home".to_string(),
                            v: Some(1),
                            ..Default::default()
                        };
                        let _ = out_tx.send(home).await;
                    } else if !accepted {
                        log::info!("[KVM] Refused the other computer's pointer: cursor sharing is off here");
                        let home = WireMessage {
                            t: "kvm.home".to_string(),
                            v: Some(1),
                            ..Default::default()
                        };
                        let _ = out_tx.send(home).await;
                    } else {
                        // No `route`: the sender is an app older than the mesh (or one whose
                        // stamps were stripped for a peer that speaks none). It takes the pointer
                        // and expects no answer, so this is not a failure — but it used to happen
                        // in complete silence, which is how a stripped handover hid itself while
                        // the sending side waited for an answer nobody owed it (`T079`).
                        log::info!(
                            "[KVM] Taking the pointer from {} (no route: the other app does not speak the mesh)",
                            peer_addr.ip()
                        );
                        state.set_where_input("driven");
                        crate::capsync::expect_handover();
                        // The other computer counts movement from the edge it crossed and
                        // gives control back when the movement returns to that point, so
                        // this pointer has to start there too. Any fraction left over from
                        // an earlier move must not nudge it off that point.
                        crate::kvm::reset_pending_motion();
                        let snap = state.snapshot();
                        crate::kvm::place_driven_take(
                            &snap.kvm_state.portals.mine,
                            pkt.portal.as_ref(),
                            pkt.portal_returns.as_deref(),
                            &snap.layout.side,
                            pkt.edge_at.unwrap_or(0.5),
                        );
                        let _ = app.emit("state-change", &snap);
                    }
                } else {
                    let route = pkt.route.unwrap_or(0);
                    // A keyboard-only handover needs keyboard sharing, not cursor sharing: the
                    // person asked to carry the keyboard, and refused only when that is off.
                    let allowed = linked && be_driven && if keyboard_only { keyboard } else { accepted };
                    match state.decide_mesh_take(&from, route, allowed) {
                        crate::mesh::TakeDecision::Ignore => {
                            log::debug!(
                                "[Mesh] Ignoring a duplicate take from {} (route {})",
                                from,
                                route
                            );
                        }
                        crate::mesh::TakeDecision::Refuse(why) => {
                            let name = {
                                let s = state.inner.read();
                                s.mesh
                                    .session(&from)
                                    .map(|m| m.name.clone())
                                    .unwrap_or_else(|| from.clone())
                            };
                            log::info!(
                                "[Mesh] Refusing the pointer from {}: {} (route {})",
                                name,
                                why,
                                route
                            );
                            // Say why here as well, so the person at this desk can see what was
                            // turned away instead of the pointer silently staying put.
                            {
                                let mut s = state.inner.write();
                                s.mesh.refusal(&from, why);
                                s.link.message = Some(crate::mesh::refusal_text(why, &name));
                            }
                            let _ = out_tx
                                .send(WireMessage {
                                    t: "kvm.refuse".to_string(),
                                    v: Some(1),
                                    route: Some(route),
                                    why: Some(why.to_string()),
                                    message: Some(crate::mesh::refusal_text(why, &name)),
                                    d: Some(vec![from.clone()]),
                                    ..Default::default()
                                })
                                .await;
                            let snap = state.snapshot();
                            let _ = app.emit("state-change", &snap);
                        }
                        crate::mesh::TakeDecision::Accept { first } => {
                            state.accept_mesh_take(&from, route);
                            crate::capsync::expect_handover();
                            if first {
                                // Nothing held on the old screen may be held here: a Shift left
                                // down over there would turn the next click into a selection.
                                crate::fileclip::reset();
                                crate::kvm::NativeInputInjector::release_all_keys();
                            }
                            // Movement counts from the edge the other computer crossed, so the
                            // pointer starts on the facing edge, at the same point along it.
                            crate::kvm::reset_pending_motion();
                            let snap = state.snapshot();
                            let place_side = pkt
                                .side
                                .as_deref()
                                .and_then(crate::mesh::opposite)
                                .unwrap_or(snap.layout.side.as_str());
                            let entered = if keyboard_only {
                                // A keyboard-only handover placed no pointer: nothing to track.
                                crate::mesh::chain::reset();
                                crate::kvm::clear_driven_portal_exits();
                                None
                            } else {
                                let at = crate::kvm::place_driven_take(
                                    &snap.kvm_state.portals.mine,
                                    pkt.portal.as_ref(),
                                    pkt.portal_returns.as_deref(),
                                    place_side,
                                    pkt.edge_at.unwrap_or(0.5),
                                );
                                // Track the pointer from this point on, so a hand that keeps going
                                // can carry on into a device beyond this one (`mesh::chain`) or
                                // match a portal exit at the exact entered display coordinate.
                                if pkt.portal.is_some() {
                                    if let Some((ix, iy)) = at {
                                        let (vx, vy, vw, vh) =
                                            crate::kvm::hook_engine::get_virtual_desktop_bounds();
                                        let size = if vw > 0 && vh > 0 {
                                            (vw as f64, vh as f64)
                                        } else {
                                            crate::kvm::virtual_desktop_size()
                                        };
                                        crate::mesh::chain::place_at(
                                            size,
                                            ix as f64 - vx as f64,
                                            iy as f64 - vy as f64,
                                        );
                                    } else {
                                        crate::mesh::chain::place(
                                            crate::kvm::virtual_desktop_size(),
                                            place_side,
                                            pkt.edge_at.unwrap_or(0.5),
                                        );
                                    }
                                } else {
                                    crate::mesh::chain::place(
                                        crate::kvm::virtual_desktop_size(),
                                        place_side,
                                        pkt.edge_at.unwrap_or(0.5),
                                    );
                                }
                                at
                            };
                            FIRST_MOVE_SINCE_TAKE.store(
                                !keyboard_only,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            let placed = entered
                                .map(|(x, y)| format!("({}, {})", x, y))
                                .unwrap_or_else(|| "(no pointer)".to_string());
                            log::info!(
                                "[Mesh] Taking the pointer from {} on our {} (route {}); entering at {}",
                                from,
                                place_side,
                                route,
                                placed
                            );
                            let _ = out_tx
                                .send(WireMessage {
                                    t: "kvm.accept".to_string(),
                                    v: Some(1),
                                    route: Some(route),
                                    d: Some(vec![from.clone()]),
                                    ..Default::default()
                                })
                                .await;
                            let _ = app.emit("state-change", &snap);
                        }
                    }
                }
            }
            "kvm.next" => {
                // A device this one drives reached its own edge and found another device there.
                // It does not drive that one itself: it hands the input back, and the device
                // holding the pointer (this one) takes the next device in the chain.
                //
                // Everything is checked before anything moves. A `to` that is not connected, is
                // the sender, is this machine, or is not a device this app is allowed to drive
                // ends the chain where it stands: nothing is released, nothing is retried.
                let from = {
                    let pid = peer_id_holder.read().clone();
                    state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                };
                let route = pkt.route.unwrap_or(0);
                let to = pkt.to.clone().unwrap_or_default();
                let side = pkt.side.clone().filter(|s| crate::mesh::is_side(s));
                let (ours, from_is_phone, locked, keyboard, mouse) = {
                    let s = state.inner.read();
                    (
                        s.mesh.role == "driving"
                            && s.mesh.partner.as_deref() == Some(from.as_str())
                            && s.mesh.route <= route,
                        s.mesh.session(&from).map(|m| m.is_phone()).unwrap_or(false),
                        s.kvm.locked,
                        s.kvm.keyboard,
                        s.kvm.mouse,
                    )
                };
                let target_connected = {
                    let s = state.inner.read();
                    s.mesh.session(&to).is_some()
                };
                if !ours {
                    log::debug!(
                        "[Mesh] Ignoring kvm.next from {}: this machine is not driving it",
                        from
                    );
                } else if !crate::mesh::chain_allowed(
                    &from,
                    &to,
                    local_id,
                    side.as_deref(),
                    from_is_phone,
                    target_connected,
                ) {
                    log::debug!(
                        "[Mesh] Ignoring kvm.next from {}: '{}' is not a device it can chain to",
                        from,
                        to
                    );
                } else if locked || !mouse || !keyboard {
                    // The person has sharing switched off here; a chain is still sharing.
                    log::debug!("[Mesh] Not chaining past {}: sharing is off here", from);
                } else {
                    let side = side.unwrap_or_else(|| "right".to_string());
                    if !target_connected {
                        // Say why once, and do not retry: the edge leads nowhere until the person
                        // connects that device (`FR-014`).
                        let name = {
                            let s = state.inner.read();
                            s.clients
                                .iter()
                                .find(|c| c.id == to)
                                .map(|c| c.name.clone())
                                .unwrap_or_else(|| to.clone())
                        };
                        let text = crate::mesh::refusal_text("not_connected", &name);
                        log::info!("[Mesh] Cannot chain past {} to {}: {}", from, name, text);
                        {
                            let mut s = state.inner.write();
                            s.mesh.refusal(&to, "not_connected");
                            s.link.message = Some(text);
                        }
                        let snap = state.snapshot();
                        let _ = app.emit("state-change", &snap);
                    } else {
                        // One route for both halves of the move: the device being left and the
                        // device being entered answer to the same handover.
                        let route = state.next_mesh_route();
                        if let Some(net) = app.try_state::<NetworkManager>() {
                            net.send_packet_to(
                                &from,
                                WireMessage {
                                    t: "kvm.release".to_string(),
                                    v: Some(1),
                                    route: Some(route),
                                    ..Default::default()
                                },
                            );
                        }
                        if state.begin_mesh_take_at(&to, route).is_some() {
                            // The pointer now belongs to another device without crossing this
                            // screen: count the travel home from where it entered there.
                            crate::kvm::begin_remote_handover(pkt.edge_at.unwrap_or(0.5));
                            log::info!(
                                "[Mesh] Chaining the pointer from {} to {} on our {} (route {})",
                                from,
                                to,
                                crate::mesh::opposite(&side).unwrap_or(&side),
                                route
                            );
                            if let Some(net) = app.try_state::<NetworkManager>() {
                                net.send_packet_to(
                                    &to,
                                    WireMessage {
                                        t: "kvm.take".to_string(),
                                        v: Some(1),
                                        route: Some(route),
                                        // `side` is the side the sender's pointer left on; the
                                        // device being entered sees it on the opposite side.
                                        side: Some(
                                            crate::mesh::opposite(&side)
                                                .unwrap_or("left")
                                                .to_string(),
                                        ),
                                        edge_at: pkt.edge_at,
                                        mouse: Some(true),
                                        keyboard: Some(true),
                                        ..Default::default()
                                    },
                                );
                            }
                            let snap = state.snapshot();
                            let _ = app.emit("state-change", &snap);
                        }
                    }
                }
            }
            "kvm.accept" => {
                // The device we took has answered: the handover stands, and stops waiting.
                let from = {
                    let pid = peer_id_holder.read().clone();
                    state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                };
                let route = pkt.route.unwrap_or(0);
                // How long the handover waited for this answer. Read into a local and the lock
                // dropped before confirming: `confirm_mesh_take` takes the write lock itself.
                let waited = state.inner.read().mesh.take_waited_ms(crate::mesh::session::now_ms());
                if state.confirm_mesh_take(&from, route) {
                    // `SC-003`: the number to read in S2/S3 is this one, not an estimate.
                    log::info!(
                        "[Mesh] {} accepted the pointer (route {}) after {} ms",
                        from,
                        route,
                        waited.unwrap_or(0)
                    );
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "kvm.refuse" => {
                // The device we took said no. The pointer comes home at once rather than waiting
                // for the timeout, and the reason is shown instead of the edge doing nothing.
                let from = {
                    let pid = peer_id_holder.read().clone();
                    state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                };
                let route = pkt.route.unwrap_or(0);
                let why = pkt.why.as_deref().unwrap_or("refused");
                if state.refuse_mesh_take(&from, route, why) {
                    let name = {
                        let s = state.inner.read();
                        s.mesh
                            .session(&from)
                            .map(|m| m.name.clone())
                            .unwrap_or_else(|| from.clone())
                    };
                    let text = pkt
                        .message
                        .clone()
                        .unwrap_or_else(|| crate::mesh::refusal_text(why, &name));
                    log::info!("[Mesh] {} refused the pointer: {}", name, text);
                    state.inner.write().link.message = Some(text);
                    crate::kvm::reset_pending_motion();
                    crate::kvm::reset_edge_dwell();
                    crate::kvm::NativeInputInjector::keep_cursor_visible();
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "kvm.home" | "kvm.release" => {
                // A mesh peer names the handover it is ending. Only that answer takes the input
                // away: a late message from a device that drove this one a while ago must not.
                // A build without the mesh names nothing and keeps the unconditional reset.
                let from = {
                    let pid = peer_id_holder.read().clone();
                    state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                };
                let ours = match pkt.route {
                    Some(route) => {
                        if state.release_mesh_take(&from, route) {
                            true
                        } else {
                            state.mesh_home_from_driven(&from, route)
                        }
                    }
                    None => true,
                };
                if !ours {
                    log::debug!(
                        "[Mesh] Ignoring '{}' from {}: it is not the handover in progress",
                        pkt.t,
                        peer_addr
                    );
                    return;
                }
                // Which handover ended, and on whose word: the two lines a triage reader pairs
                // with the take above (`T055`).
                log::info!(
                    "[Mesh] Handover with {} ended ({} route {})",
                    from,
                    pkt.t,
                    pkt.route.unwrap_or(0)
                );
                state.set_where_input("home");
                crate::capsync::expect_handover();
                crate::kvm::clear_driving_side();
                crate::kvm::clear_driven_portal_exits();
                crate::kvm::reset_pending_motion();
                crate::mesh::chain::reset();
                // A shortcut held over the link must not survive the pointer leaving,
                // or a later V here would turn into a file paste.
                crate::fileclip::reset();
                crate::kvm::NativeInputInjector::release_all_keys();
                // If the peer returned through a specific portal, place the driver cursor back
                // onto that portal's source stretch rather than clamping the old position.
                let returned_via_portal = pkt
                    .portal
                    .as_ref()
                    .and_then(|v| serde_json::from_value::<crate::portals::PortalHomePayload>(v.clone()).ok())
                    .map(|payload| crate::kvm::return_to_driver_portal(state, &from, &payload))
                    .unwrap_or(false);
                if !returned_via_portal {
                    // This computer may have followed the other pointer just past the edge.
                    // Bringing it in also disarms the edge: control has just changed hands,
                    // so a pointer still resting on the seam must not hand it straight back.
                    crate::kvm::NativeInputInjector::keep_cursor_visible();
                }
                crate::kvm::reset_edge_dwell();
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "kvm.displays" => {
                if let Some(list) = pkt.displays.clone() {
                    let from = {
                        let pid = peer_id_holder.read().clone();
                        state.device_id_for(pid.as_deref(), &peer_addr.to_string())
                    };
                    state.set_peer_displays(&from, list);
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "kvm.caps" => {
                crate::capsync::on_peer_caps(pkt.on, pkt.num);
            }
            "window.handoff.offer" => {
                if let (Some(ref wid), Some(ref wname)) = (&pkt.id, &pkt.name) {
                    let w = pkt.w.unwrap_or(1024);
                    let h = pkt.height.unwrap_or(768);
                    let payload = serde_json::json!({
                        "id": wid,
                        "title": wname,
                        "width": w,
                        "height": h,
                        "peer": peer_addr.to_string(),
                    });
                    let _ = app.emit("window-handoff-received", &payload);

                    if let Some(win) = app.get_webview_window("projection") {
                        let _ = win.set_title(&format!("GlideDesk — {}", wname));
                        let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize {
                            width: (w as f64).clamp(320.0, 3840.0),
                            height: (h as f64).clamp(240.0, 2160.0),
                        }));
                        let _ = win.show();
                        let _ = win.set_focus();
                        let _ = win.emit("projection-setup", &payload);
                    }
                }
            }
            "window.handoff.return" => {
                if let Some(ref wid) = pkt.id {
                    let window_reg = app.state::<crate::window_manager::ParkedWindowRegistry>();
                    window_reg.unpark(wid);
                    let _ = app.emit("window-handoff-returned", serde_json::json!({ "id": wid }));
                    if let Some(win) = app.get_webview_window("projection") {
                        let _ = win.hide();
                    }
                }
            }
            "gamepad.event" => {
                log::info!("[Gamepad] Inbound gamepad event from {}: button={:?}, pressed={:?}", peer_addr, pkt.k, pkt.b);
                log::debug!("[Gamepad] {} events from {}", pkt.t, peer_addr);
            }
            "notif.policy" => {
                if *authenticated.read() {
                    crate::notifications::set_peer_policy(
                        app,
                        state,
                        pkt.accept.unwrap_or(false),
                    );
                }
            }
            "audio.policy" => {
                if *authenticated.read() {
                    crate::media::bridge::set_peer_policy(
                        app,
                        state,
                        pkt.accept.unwrap_or(false),
                    );
                }
            }
            "notif" => {
                if !*authenticated.read() {
                    log::warn!(
                        "[Auth] Dropping unauthenticated notif packet from {}",
                        peer_addr
                    );
                } else {
                    crate::notifications::incoming(app, state, pkt);
                }
            }
            "chat.conv" => {
                if let (Some(app_id), Some(key)) = (pkt.app.clone(), pkt.key.clone()) {
                    let mut s = state.inner.write();
                    let chats_vec = s.chats.get_or_insert_with(Vec::new);
                    let mut found = false;
                    for conv in chats_vec.iter_mut() {
                        if conv.key == key {
                            if let Some(items) = pkt
                                .items
                                .as_ref()
                                .and_then(|v| serde_json::from_value::<Vec<crate::state::ChatItem>>(v.clone()).ok())
                            {
                                for item in items {
                                    if !conv.items.iter().any(|x| x.text == item.text && (x.at as i64 - item.at as i64).abs() < 1500) {
                                        conv.items.push(item);
                                    }
                                }
                                conv.items.sort_by_key(|i| i.at);
                                if conv.items.len() > 150 {
                                    let start = conv.items.len() - 150;
                                    conv.items = conv.items[start..].to_vec();
                                }
                            }
                            if let Some(ref app_name) = pkt.app_name {
                                conv.app_name = app_name.clone();
                            }
                            if let Some(ref name) = pkt.name {
                                conv.name = name.clone();
                            }
                            if let Some(ref id) = pkt.id {
                                conv.id = Some(id.clone());
                            }
                            if let Some(reply) = pkt.reply {
                                conv.reply = reply;
                            }
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        chats_vec.push(crate::state::ChatConversation {
                            key,
                            app: app_id,
                            app_name: pkt.app_name.clone().unwrap_or_default(),
                            name: pkt.name.clone().unwrap_or_default(),
                            group: pkt.group.unwrap_or(false),
                            id: pkt.id.clone(),
                            reply: pkt.reply.unwrap_or(false),
                            at: chrono::Utc::now().timestamp_millis() as u64,
                            items: pkt
                                .items
                                .as_ref()
                                .and_then(|v| serde_json::from_value(v.clone()).ok())
                                .unwrap_or_default(),
                        });
                    }
                    drop(s);
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "rz.offer" => {
                if let Some(item) = pkt.rezume_item.clone() {
                    let mut s = state.inner.write();
                    if s.rezume.on && s.rezume.receive {
                        s.rezume_shelf.incoming = Some(item.clone());
                        let exists = s.rezume_shelf.shelf.iter().any(|x| x.id == item.id);
                        if !exists {
                            s.rezume_shelf.shelf.insert(0, item);
                            if s.rezume_shelf.shelf.len() > 50 {
                                s.rezume_shelf.shelf.truncate(50);
                            }
                        }
                    }
                    drop(s);
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            "hub.set" => {
                // The person switched a hub page on the phone. The computer keeps the setting, so
                // the two pages agree and the `hub.policy` we send back still matches the phone.
                let what = pkt
                    .extra
                    .get("what")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let on = pkt.extra.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                if !what.is_empty() {
                    let mut s = state.inner.write();
                    match what.as_str() {
                        "calls" => s.hub.calls = on,
                        "messages" => s.hub.messages = on,
                        "media" => s.hub.media = on,
                        "files" => s.hub.files = on,
                        _ => {}
                    }
                }
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "hub.state" => {
                // The phone's own answer about what it can do. Stored verbatim and pushed, so
                // the five hub pages show the phone's real permission instead of reading a
                // `hub` object that never existed and staying disabled forever.
                {
                    let mut s = state.inner.write();
                    let hub = &mut s.hub;
                    hub.supported = true;
                    let mut perm = serde_json::Map::new();
                    if let Some(v) = pkt.calls.clone() {
                        perm.insert("calls".to_string(), v);
                    }
                    if let Some(v) = pkt.messages.clone() {
                        perm.insert("messages".to_string(), v);
                    }
                    if let Some(v) = pkt.media.clone() {
                        perm.insert("media".to_string(), v);
                    }
                    if let Some(FilesField::Hub(v)) = pkt.files.clone() {
                        perm.insert("files".to_string(), v);
                    }
                    hub.perm = serde_json::Value::Object(perm);
                    if let Some(v) = pkt.bt.clone() {
                        hub.bt = v;
                    }
                    if let Some(o) = pkt.opens {
                        hub.opens = o;
                    }
                }
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "phone.media" => {
                let mut s = state.inner.write();
                if let Some(ref title) = pkt.name {
                    s.now_playing = Some(crate::state::NowPlayingState {
                        app: pkt.app.clone().unwrap_or_default(),
                        app_name: pkt.app_name.clone().unwrap_or_default(),
                        title: title.clone(),
                        artist: pkt.text.clone().unwrap_or_default(),
                        album: String::new(),
                        playing: pkt.on.unwrap_or(false),
                        duration: 0,
                        position: pkt.pos.unwrap_or(0),
                        speed: 1.0,
                        next: true,
                        prev: true,
                        seek: true,
                        art: pkt.png.clone().unwrap_or_default(),
                    });
                } else {
                    s.now_playing = None;
                }
                drop(s);
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "files.batch" => {
                if !file_packet_targets_local(pkt, local_id) {
                    log::warn!("[Files] Ignoring files.batch not addressed to local peer (dests={:?}, local_id={})", pkt.d, local_id);
                    return;
                }
                log::info!("[Files] Inbound files.batch from {}: batch_id={:?}", peer_addr, pkt.batch_id);
                // The declared size is checked before anything is reserved or written. The limit
                // is `protocol::FILE_MAX_BYTES`, the same number the phone and the webview hold;
                // this side enforced none at all, so a batch could ask for any amount of disk.
                let declared: u64 = pkt
                    .total_bytes
                    .or_else(|| {
                        pkt.batch_files.as_ref().map(|f| {
                            // Saturating: the sizes are the peer's, and a sum that overflows
                            // would panic in a debug build before the limit below is checked.
                            f.iter()
                                .fold(0u64, |sum, item| sum.saturating_add(item.size))
                        })
                    })
                    .unwrap_or(0);
                if declared > crate::protocol::FILE_MAX_BYTES {
                    log::warn!(
                        "[Files] Refusing a batch of {} bytes from {}: over the {} byte limit",
                        declared,
                        peer_addr,
                        crate::protocol::FILE_MAX_BYTES
                    );
                    return;
                }
                let batch_id = pkt.batch_id.clone().or(pkt.id.clone())
                    .unwrap_or_else(|| format!("batch_{}", chrono::Utc::now().timestamp_millis()));
                let transfer_mgr = app.state::<crate::transport::transfer::TransferManager>();

                let batch = if let Some(ref bfiles) = pkt.batch_files {
                    let file_tuples: Vec<(String, u64, String, Option<String>)> = bfiles.iter().map(|f| {
                        // The name is kept as it came for the `file_id`: the sender derives that
                        // id from the same string (`TransferBatch::new_with_checksums`), and a
                        // chunk names the id it is for, so changing it here would make every
                        // chunk of a name this side rewrites unfindable.
                        (f.name.clone(), f.size, f.sha256.clone(), None)
                    }).collect();
                    let mut b = crate::transport::transfer::TransferBatch::new_with_checksums(
                        batch_id.clone(),
                        file_tuples,
                    );
                    for it in &mut b.items {
                        // The name is the peer's, and it becomes a file in the received folder.
                        // One base name, no separators, no reserved device names — the same rule
                        // the phone's own receive pipeline applies to an offer.
                        it.filename = crate::phone::filein::safe_name(&it.filename);
                        it.temp_path = Some(
                            transfer_part_path(&batch_id, &it.file_id)
                                .to_string_lossy()
                                .to_string(),
                        );
                    }
                    b
                } else if let Some(FilesField::Names(ref names)) = pkt.files {
                    let file_tuples: Vec<(String, u64)> = names.iter().map(|f| (f.clone(), 1024)).collect();
                    crate::transport::transfer::TransferBatch::new(batch_id.clone(), file_tuples)
                } else {
                    crate::transport::transfer::TransferBatch::new(batch_id.clone(), Vec::new())
                };

                transfer_mgr.batches.write().insert(batch_id.clone(), batch);
            }
            "files.chunk" => {
                if !file_packet_targets_local(pkt, local_id) {
                    log::warn!("[Files] Ignoring files.chunk not addressed to local peer (dests={:?}, local_id={})", pkt.d, local_id);
                    return;
                }
                let batch_id = match pkt.batch_id.as_deref().or(pkt.id.as_deref()) {
                    Some(b) => b.to_string(),
                    None => return,
                };
                let file_id = match pkt.file_id.as_deref() {
                    Some(f) => f.to_string(),
                    None => return,
                };
                let offset = pkt.offset.unwrap_or(0);
                let chunk_len = pkt.len.unwrap_or(0);
                let data_b64 = match pkt.data.as_deref() {
                    Some(d) => d,
                    None => return,
                };
                let expected_chunk_hash = match pkt.sha256_chunk.as_deref() {
                    Some(h) => h.to_lowercase(),
                    None => return,
                };

                // 1. Decode base64
                let chunk_bytes = match base64::engine::general_purpose::STANDARD.decode(data_b64) {
                    Ok(b) => b,
                    Err(e) => {
                        log::error!("[Files] Failed to decode chunk base64: {}", e);
                        return;
                    }
                };

                if chunk_bytes.len() as u64 != chunk_len {
                    log::error!("[Files] Chunk len mismatch: expected {}, decoded {}", chunk_len, chunk_bytes.len());
                    return;
                }

                // 2. Cryptographic checksum verification
                use sha2::Digest;
                let mut hasher = sha2::Sha256::new();
                hasher.update(&chunk_bytes);
                let computed_hash = format!("{:x}", hasher.finalize());
                if computed_hash != expected_chunk_hash {
                    log::error!(
                        "[Files] Chunk sha256 mismatch! Expected {}, got {}",
                        expected_chunk_hash, computed_hash
                    );
                    return; // Corrupted chunk rejected; do not write to disk, do not ack
                }

                // 3. The batch decides where this chunk goes and how far it may go. A file that
                //    is not in the registry has no declared size, so there is nothing to check
                //    the offset against and nothing to write into.
                let transfer_mgr = app.state::<crate::transport::transfer::TransferManager>();
                let (temp_path, written, total) = {
                    let batches = transfer_mgr.batches.read();
                    match batches
                        .get(&batch_id)
                        .and_then(|b| b.items.iter().find(|it| it.file_id == file_id))
                    {
                        Some(it) => (it.temp_path.clone(), it.transferred_bytes, it.total_bytes),
                        None => {
                            log::warn!(
                                "[Files] Refusing a chunk for unknown file '{}' in batch '{}' from {}",
                                file_id.escape_debug(),
                                batch_id.escape_debug(),
                                peer_addr
                            );
                            return;
                        }
                    }
                };
                if !chunk_fits(offset, chunk_len, written, total) {
                    log::warn!(
                        "[Files] Refusing a chunk at {}..{} ({} of {} written) in batch '{}' from {}",
                        offset,
                        offset + chunk_len,
                        written,
                        total,
                        batch_id.escape_debug(),
                        peer_addr
                    );
                    return;
                }

                let temp_path_buf = temp_path
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| transfer_part_path(&batch_id, &file_id));

                use std::io::{Seek, SeekFrom, Write};
                let write_res = std::fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(&temp_path_buf)
                    .and_then(|mut f| {
                        f.seek(SeekFrom::Start(offset))?;
                        f.write_all(&chunk_bytes)?;
                        f.flush()
                    });

                if let Err(e) = write_res {
                    log::error!("[Files] Failed to write chunk to {:?}: {}", temp_path_buf, e);
                    return;
                }

                // 4. Update progress. A re-sent chunk must not move the file backwards: the
                //    acknowledgement it is waiting for names the furthest byte this file has.
                let new_offset = written.max(offset + chunk_len);
                {
                    let mut batches = transfer_mgr.batches.write();
                    if let Some(b) = batches.get_mut(&batch_id) {
                        let _ = b.set_file_offset(&file_id, new_offset);
                    }
                }

                // 5. Reply files.ack
                let ack_pkt = WireMessage {
                    t: "files.ack".to_string(),
                    v: Some(1),
                    batch_id: Some(batch_id.clone()),
                    file_id: Some(file_id.clone()),
                    offset: Some(new_offset),
                    target: pkt.o.clone(),
                    ..Default::default()
                };
                let _ = out_tx.send(ack_pkt).await;
            }
            "files.done" => {
                // One name, two families: the computer↔computer batch (`files.batch`…`) and the
                // phone's (`../specs/003-mount-without-adb/contracts/wire-file.md`). The phone's
                // names the batch it was offered and carries no `file_id`; the send pipeline
                // answers true only for a batch it knows, so a computer batch falls through to
                // the arm below untouched.
                if let Some(fileout) = app.try_state::<Arc<crate::phone::fileout::FileOut>>() {
                    if fileout.handle(pkt) {
                        // A waiter in Rust (a PUT on the mounted drive) learns the batch ended
                        // here; the page is not sent this one, it reads the pipeline's row.
                        claim_hub_answer(app, pkt);
                        return;
                    }
                }
                if !file_packet_targets_local(pkt, local_id) {
                    log::warn!("[Files] Ignoring files.done not addressed to local peer (dests={:?}, local_id={})", pkt.d, local_id);
                    return;
                }
                let batch_id = match pkt.batch_id.as_deref().or(pkt.id.as_deref()) {
                    Some(b) => b.to_string(),
                    None => return,
                };
                let file_id = match pkt.file_id.as_deref() {
                    Some(f) => f.to_string(),
                    None => return,
                };
                let sender_total_hash = match pkt.sha256_total.as_deref() {
                    Some(h) => h.to_lowercase(),
                    None => return,
                };

                let transfer_mgr = app.state::<crate::transport::transfer::TransferManager>();
                let (filename, temp_path) = {
                    let batches = transfer_mgr.batches.read();
                    if let Some(b) = batches.get(&batch_id) {
                        if let Some(it) = b.items.iter().find(|i| i.file_id == file_id) {
                            (it.filename.clone(), it.temp_path.clone())
                        } else {
                            (file_id.clone(), None)
                        }
                    } else {
                        (file_id.clone(), None)
                    }
                };
                // Even the fallback name is the peer's, so it is reduced to one base name before
                // it is joined to a folder.
                let filename = crate::phone::filein::safe_name(&filename);

                let temp_path_buf = temp_path
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| transfer_part_path(&batch_id, &file_id));

                let computed_res = crate::transport::transfer::compute_file_sha256(&temp_path_buf);
                match computed_res {
                    Ok((_size, actual_total_hash)) => {
                        if actual_total_hash.to_lowercase() == sender_total_hash {
                            let chosen = {
                                let s = app.state::<crate::state::AppState>();
                                let dir = s.inner.read().files.received_folder.clone();
                                dir
                            };
                            let dl_dir =
                                crate::transport::transfer::effective_received_dir(&chosen);
                            let _ = std::fs::create_dir_all(&dl_dir);
                            // `unique_path` is the rule the phone pipeline already uses: a name
                            // that is already there gets " 2", so a peer cannot silently replace
                            // a file the person already received.
                            let dest_path =
                                crate::phone::filein::unique_path(&dl_dir, &filename, &[]);
                            let _ = std::fs::rename(&temp_path_buf, &dest_path)
                                .or_else(|_| {
                                    std::fs::copy(&temp_path_buf, &dest_path)
                                        .and_then(|_| std::fs::remove_file(&temp_path_buf))
                                });

                            {
                                let mut batches = transfer_mgr.batches.write();
                                if let Some(b) = batches.get_mut(&batch_id) {
                                    let _ = b.verify_and_complete_file_path(
                                        &file_id,
                                        &dest_path,
                                        &sender_total_hash,
                                    );
                                }
                            }

                            // The Files page shows what arrived, so the person who was
                            // sent the file can find it again after the bar is gone.
                            {
                                let app_state = app.state::<crate::state::AppState>();
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                let name = dest_path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().to_string())
                                    .unwrap_or_default();
                                {
                                    let mut s = app_state.inner.write();
                                    s.files.incoming.last = Some(crate::state::FilesEvent {
                                        peer: String::new(),
                                        ok: true,
                                        name,
                                        text: dest_path.to_string_lossy().to_string(),
                                        at: now,
                                    });
                                }
                                crate::commands::push_state(&app, &app_state);
                            }
                        } else {
                            log::error!(
                                "[Files] Total checksum mismatch for batch {} file {}! Sender hash: {}, computed: {}",
                                batch_id, file_id, sender_total_hash, actual_total_hash
                            );
                            let _ = std::fs::remove_file(&temp_path_buf);
                            {
                                let mut batches = transfer_mgr.batches.write();
                                if let Some(b) = batches.get_mut(&batch_id) {
                                    b.phase = crate::transport::transfer::TransferPhase::Failed;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("[Files] Failed to compute total checksum: {}", e);
                        let _ = std::fs::remove_file(&temp_path_buf);
                    }
                }
            }
            "files.ack" => {
                if let (Some(ref b_id), Some(ref f_id), Some(ack_offset)) =
                    (&pkt.batch_id, &pkt.file_id, pkt.offset)
                {
                    let transfer_mgr = app.state::<crate::transport::transfer::TransferManager>();
                    let _ = transfer_mgr.ack_tx.send(crate::transport::transfer::AckNotification {
                        batch_id: b_id.clone(),
                        file_id: f_id.clone(),
                        offset: ack_offset,
                    });

                    {
                        let mut batches = transfer_mgr.batches.write();
                        if let Some(b) = batches.get_mut(b_id) {
                            let _ = b.set_file_offset(f_id, ack_offset);
                        }
                    }
                }
            }
            "files.cancel" => {
                if !file_packet_targets_local(pkt, local_id) {
                    log::warn!("[Files] Ignoring files.cancel not addressed to local peer (dests={:?}, local_id={})", pkt.d, local_id);
                    return;
                }
                if let Some(ref b_id) = pkt.batch_id {
                    let transfer_mgr = app.state::<crate::transport::transfer::TransferManager>();
                    transfer_mgr.cancel_batch(b_id);
                }
            }
            "wol.info" => {
                log::info!("[WoL] Inbound wol.info packet from {}", peer_addr);
                let sender_id = pkt
                    .id
                    .clone()
                    .or_else(|| peer_id_holder.read().clone())
                    .unwrap_or_else(|| peer_addr.ip().to_string());
                let sender_name = pkt.name.clone().unwrap_or_else(|| "Remote Peer".to_string());
                let sender_os = pkt.os.clone().unwrap_or_else(|| "unknown".to_string());
                let macs = pkt.macs.clone().unwrap_or_default();
                let address = pkt.address.clone().unwrap_or_else(|| peer_addr.ip().to_string());

                crate::wol::record_peer_wol_info(
                    state,
                    &sender_id,
                    &sender_name,
                    &sender_os,
                    macs,
                    Some(&address),
                );
                let snap = state.snapshot();
                let _ = app.emit("state-change", &snap);
            }
            "version_mismatch" => {
                // A host said it speaks a different protocol version: say which side to update.
                let name = state
                    .inner
                    .read()
                    .pairing
                    .as_ref()
                    .map(|p| p.mac_name.clone())
                    .unwrap_or_else(|| peer_addr.to_string());
                let text = pkt
                    .message
                    .clone()
                    .or_else(|| pkt.text.clone())
                    .unwrap_or_default();
                if let Some(reason) = crate::pairlimit::version_message(&text, &name) {
                    {
                        let mut s = state.inner.write();
                        if let Some(p) = s.pairing.as_mut() {
                            p.phase = "failed".to_string();
                            p.error = reason;
                            p.code.clear();
                            p.allowed = false;
                        }
                    }
                    let snap = state.snapshot();
                    let _ = app.emit("state-change", &snap);
                }
            }
            // Everything the phone's hub answers: a call's state or log, a thread's messages,
            // media list or thumbnail, a folder listing, its shared folder. The hub pages consume
            // these verbatim, so they are forwarded as they arrived rather than re-modelled here.
            "call.state" | "call.done" | "call.log" | "contacts" | "sms.threads"
            | "sms.thread" | "sms.part" | "sms.sent" | "sms.new" | "media.list"
            | "media.thumb" | "media.view" | "media.done" | "fs.list" | "fs.done"
            | "share.offer" | "share.set" => {
                log::debug!("[Hub] Answer from the phone: {}", pkt.t);
                route_hub_answer(
                    pkt,
                    |p| claim_hub_answer(app, p),
                    |value| {
                        let _ = app.emit("hub-message", &value);
                    },
                );
            }
            // A packet that reached the desktop and had nowhere to go is the failure that hid
            // T089 for a whole build: every `file.*` from the phone landed here and nothing said
            // so. It is logged by name, and the name is what a test asserts on.
            _ => log::debug!("{}", unhandled_packet_line(&pkt.t)),
        }
    }
}

/// Motion coalescer accumulating sub-millisecond mouse deltas during high frequency moves
/// or backpressure on the network channel.
///
/// Moves are summed and sent on the next runtime turn instead of one message per OS event.
/// While the outbound queue is above `MOTION_BACKLOG_LIMIT`, moves keep summing rather
/// than queueing stale positions; one goes anyway after `MOTION_MAX_WAIT`. Any non-move
/// message flushes first, so a click lands where the moves took the pointer.
#[derive(Debug, Default)]
pub struct MotionCoalescer {
    pub accum_dx: f64,
    pub accum_dy: f64,
    /// A flush is already scheduled; further adds join it.
    scheduled: bool,
    /// When the first move was held back because the link was backed up.
    held_since: Option<std::time::Instant>,
}

impl MotionCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, dx: f64, dy: f64) {
        self.accum_dx += dx;
        self.accum_dy += dy;
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.accum_dx = 0.0;
        self.accum_dy = 0.0;
    }

    pub fn pending(&self) -> bool {
        self.accum_dx.abs() > 0.001 || self.accum_dy.abs() > 0.001
    }

    pub fn take(&mut self) -> (f64, f64) {
        let res = (self.accum_dx, self.accum_dy);
        self.accum_dx = 0.0;
        self.accum_dy = 0.0;
        res
    }
}

/// The pooled clipboard: the newest copy across the mesh, and the fan-out that carries it.
///
/// Held for the life of the app. While the mesh is dormant (one device) none of it is used: the
/// clipboard keeps the single-target send it has always had (`publish_pooled`).
pub struct MeshedClipboard {
    /// Fan-out, dedupe and relay (`mesh/pool.rs`).
    pub pool: crate::mesh::pool::Pool,
    /// Which copy is the newest, and the clock that stamps a new one (`mesh/clip.rs`).
    pub latest: crate::mesh::clip::Latest,
    /// The newest item exactly as it went on the wire, so `clip.request` is answered with the same
    /// stamp. Re-stamping it would turn an old item into a new one and reorder every device.
    pub last: Option<WireMessage>,
}

impl MeshedClipboard {
    fn new(self_id: &str) -> Self {
        Self {
            pool: crate::mesh::pool::Pool::new(self_id, crate::mesh::session::now_ms()),
            latest: crate::mesh::clip::Latest::new(self_id),
            last: None,
        }
    }
}

#[derive(Clone)]
pub struct NetworkManager {
    app: AppHandle,
    state: AppState,
    active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
    pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
    motion: Arc<Mutex<MotionCoalescer>>,
    local_id: String,
    local_name: String,
    seq: Arc<Mutex<u64>>,
    pair_limit_gen: Arc<AtomicU64>,
    /// The other computer's last `notif.policy`: whether it wants ours.
    notif_accept: Arc<AtomicBool>,
    /// The other computer's last `audio.policy`: whether it plays our sound.
    audio_accept: Arc<AtomicBool>,
    pub tls_identity: Arc<crate::transport::tls::LocalTlsIdentity>,
    discovery: Arc<RwLock<Option<Arc<DiscoveryService>>>>,
    /// The pooled clipboard (`FR-016`–`FR-020`).
    clipboard: Arc<Mutex<MeshedClipboard>>,
    /// When each paired device was last dialled, so a device that is asleep is not asked every
    /// time a roster arrives (`T049`).
    dials: Arc<Mutex<HashMap<String, DialState>>>,
}

/// How often a paired device has been dialled without success, and when it may be tried again.
struct DialState {
    attempts: u32,
    next_at: std::time::Instant,
}

impl NetworkManager {
    pub fn new(app: AppHandle, state: AppState) -> Self {
        let local_id = state.inner.read().about.pc.host.to_lowercase();
        let local_name = state.inner.read().about.pc.host.clone();
        let pending_pair = Arc::new(RwLock::new(None));
        let tls_identity = Arc::new(
            crate::transport::tls::LocalTlsIdentity::load_or_generate()
                .unwrap_or_else(|e| {
                    log::warn!("[TLS] Fallback TLS identity: {}", e);
                    crate::transport::tls::LocalTlsIdentity {
                        cert_der: Vec::new(),
                        key_der: Vec::new(),
                        fingerprint_sha256: "00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00:00".to_string(),
                    }
                }),
        );

        let clipboard = Arc::new(Mutex::new(MeshedClipboard::new(&local_id)));
        let dials = Arc::new(Mutex::new(HashMap::new()));
        Self {
            app,
            state,
            active_clients: Arc::new(RwLock::new(HashMap::new())),
            pending_pair,
            motion: Arc::new(Mutex::new(MotionCoalescer::new())),
            local_id,
            local_name,
            seq: Arc::new(Mutex::new(chrono::Utc::now().timestamp_millis() as u64)),
            pair_limit_gen: Arc::new(AtomicU64::new(0)),
            notif_accept: Arc::new(AtomicBool::new(false)),
            audio_accept: Arc::new(AtomicBool::new(false)),
            tls_identity,
            discovery: Arc::new(RwLock::new(None)),
            clipboard,
            dials,
        }
    }

    /// Send one already-stamped packet to one device, leaving its stamps exactly as they are.
    ///
    /// `send_packet_sync` numbers a packet as if it were ours. A relayed pooled item is not ours:
    /// its `o`/`s` are what every other device deduplicates against, so they must survive the send.
    fn send_stamped_to(&self, dest: &str, pkt: &WireMessage) -> bool {
        self.flush_motion();
        let guard = self.active_clients.read();
        let preferred = preferred_session_ids(&self.local_id, &guard);
        for client in guard.values() {
            let pid = client.peer_id.read().clone();
            let by_session = client.id == dest;
            let by_peer =
                pid.as_deref() == Some(dest) || dest == client.peer_addr.ip().to_string();
            if (by_session || (by_peer && preferred.contains(&client.id)))
                && *client.authenticated.read()
            {
                return client.tx.try_send(pkt.clone()).is_ok();
            }
        }
        false
    }

    /// One copy, on every device: fanned out through the pool, or sent the way the two-device app
    /// has always sent it while the mesh is dormant.
    pub fn publish_pooled(&self, pkt: WireMessage) -> usize {
        if !self.state.mesh_active() {
            // The two-device app: exactly the send it has always done. The item is remembered all
            // the same, so a `clip.request` that arrives later can still be answered.
            let sent = self.send_packet_sync(pkt.clone());
            self.clipboard.lock().last = Some(pkt);
            return sent;
        }
        let peers = self.state.pool_peers();
        let mut cb = self.clipboard.lock();
        let published = cb
            .pool
            .publish(pkt, &peers, &mut |id, msg| self.send_stamped_to(id, msg));
        cb.last = Some(published.msg.clone());
        published.sent.len()
    }

    /// A text copy made here: stamped with the hybrid clock (so a copy made right after receiving
    /// one still orders after it), remembered as the newest, and sent to every device.
    pub fn publish_clip_text(&self, text: String) -> usize {
        let now = crate::mesh::session::now_ms();
        let stamp = {
            let mut cb = self.clipboard.lock();
            cb.latest.copied(crate::mesh::clip::Kind::Text, None, now)
        };
        let pkt = WireMessage {
            t: "clip".to_string(),
            v: Some(1),
            text: Some(text),
            ts: Some(stamp.ts),
            ..Default::default()
        };
        self.publish_pooled(pkt)
    }

    /// A picture copied here, by the same rules as a text copy.
    pub fn publish_clip_image(&self, png: &[u8], w: u32, h: u32, shot: bool) -> usize {
        use base64::Engine;
        let now = crate::mesh::session::now_ms();
        let id = format!("img_{}", now);
        let stamp = {
            let mut cb = self.clipboard.lock();
            cb.latest
                .copied(crate::mesh::clip::Kind::Image, Some(id.clone()), now)
        };
        let pkt = WireMessage {
            t: "clip.image".to_string(),
            v: Some(1),
            id: Some(id),
            ts: Some(stamp.ts),
            png: Some(base64::prelude::BASE64_STANDARD.encode(png)),
            w: Some(w),
            height: Some(h),
            bytes: Some(png.len()),
            parts: Some(1),
            shot: Some(shot),
            ..Default::default()
        };
        self.publish_pooled(pkt)
    }

    /// A pooled item arrived from `from`.
    ///
    /// `None` while the mesh is dormant: the caller keeps the two-device path, byte for byte. The
    /// relay happens here, one hop further, before the caller applies anything.
    fn receive_pooled(&self, from: &str, pkt: &WireMessage) -> Option<crate::mesh::pool::Received> {
        if !self.state.mesh_active() {
            return None;
        }
        let peers = self.state.pool_peers();
        let mut cb = self.clipboard.lock();
        Some(
            cb.pool
                .receive(from, pkt, &peers, &mut |id, msg| self.send_stamped_to(id, msg)),
        )
    }

    /// Decide whether a `clip`/`clip.image` that arrived should be applied here, and return the
    /// packet to apply.
    ///
    /// The caller has already applied the person's own switches (clipboard on, this direction on,
    /// size limit): a copy the person does not accept is never relayed either. What is left is the
    /// pool's own rule — apply each item once, and only when it is newer than the newest copy this
    /// device knows (its own last copy counts) — so a late or repeated push of an older copy can no
    /// longer replace a newer one (`FR-017`, `FR-018`).
    fn accept_clip_item(
        &self,
        from: &str,
        pkt: &WireMessage,
        kind: crate::mesh::clip::Kind,
        id: Option<String>,
    ) -> Option<WireMessage> {
        let msg = match self.receive_pooled(from, pkt) {
            Some(out) if !out.fresh => {
                // Seen before, or our own copy coming back: applying it again would move the
                // clipboard for nothing (`T055` has the line a triage reader greps for).
                log::info!(
                    "[Mesh] Clip {} from {} already seen; not applied",
                    kind.as_str(),
                    from
                );
                return None;
            }
            Some(out) => out.msg,
            None => pkt.clone(),
        };
        let now = crate::mesh::session::now_ms();
        let applied = {
            let mut cb = self.clipboard.lock();
            let newer = cb.latest.accept(msg.ts, msg.o.as_deref(), from, kind, id, now);
            if newer {
                // The item as it will be applied, kept so a device that has just connected can be
                // answered with its original stamp rather than a fresh copy.
                cb.last = Some(msg.clone());
                log::info!(
                    "[Mesh] Clip {} from {} applied (ts {}, origin {})",
                    kind.as_str(),
                    from,
                    msg.ts.unwrap_or(0),
                    msg.o.as_deref().unwrap_or(from)
                );
            } else {
                log::info!(
                    "[Mesh] Clip {} from {} is older than the copy here (ts {}); not applied",
                    kind.as_str(),
                    from,
                    msg.ts.unwrap_or(0)
                );
            }
            newer
        };
        if applied {
            Some(msg)
        } else {
            None
        }
    }

    /// Tell every connected device who this device is linked to, while the mesh is active.
    ///
    /// Sent when a device joins or leaves, which is exactly when the answer changes (`FR-021`).
    /// With one device nothing goes out: nobody needs a roster, and the wire stays as it was.
    pub fn broadcast_roster(&self) {
        let msg = {
            let s = self.state.inner.read();
            if !s.mesh.active {
                return;
            }
            s.mesh.roster_message()
        };
        let sent = self.send_packet_sync(msg);
        log::debug!("[Mesh] Sent the roster to {} device(s)", sent);
    }

    /// True when a session with this device is already up (by id or by the id it dialled with).
    fn is_peer_connected(&self, id: &str) -> bool {
        self.active_clients.read().values().any(|c| {
            c.peer_id
                .read()
                .as_deref()
                .map(|pid| same_peer_id(pid, id))
                .unwrap_or(false)
                || same_peer_id(&c.id, id)
        })
    }

    /// Reach the other paired devices of this desk, once each, with a growing gap between tries.
    ///
    /// This is what makes "pair once, meet everyone" happen without a new code: a device that is
    /// in `pairs.json` and is not connected is dialled when a roster shows the desk is up, and a
    /// device that does not answer is left alone for longer and longer instead of being hammered.
    /// A device the person forgot is never in the list (`AppState::dial_targets`).
    pub fn dial_known_peers(&self) {
        self.dial_known_peers_except(None);
    }

    /// Every paired device except `skip`, which the caller is dialling itself.
    fn dial_known_peers_except(&self, skip: Option<String>) {
        // Dialling must not be part of an incoming packet's own future: a connection attempt
        // starts a session loop, and that loop receives packets. Spawning keeps the two apart.
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            this.dial_known_peers_now(skip).await;
        });
    }

    async fn dial_known_peers_now(&self, skip: Option<String>) {
        // Deliberately not gated on `mesh_active()`: that flag means "two or more sessions", and
        // dialling a second paired device is how the desk gets its second session in the first
        // place. With one pair there is nothing here to dial, so the guard would have been a
        // locked door bolted from the inside (found on the desk: three paired screens, none of
        // them ever dialled the others after a restart).
        for (id, address) in self.state.dial_targets() {
            if skip.as_deref().map(|s| same_peer_id(s, &id)).unwrap_or(false) {
                continue; // the caller has this one in hand
            }
            if self.is_peer_connected(&id) {
                self.dials.lock().remove(&id);
                continue;
            }
            let due = {
                let mut dials = self.dials.lock();
                let now = std::time::Instant::now();
                match dials.get(&id) {
                    Some(state) if state.next_at > now => false,
                    Some(state) => {
                        let attempts = state.attempts.saturating_add(1);
                        // 5 s, 10 s, 20 s … capped at five minutes: a screen that comes back
                        // hours later is still found, and nothing is dialled in a tight loop.
                        let wait = std::time::Duration::from_secs(5u64.saturating_mul(1 << attempts.min(6)))
                            .min(std::time::Duration::from_secs(300));
                        dials.insert(id.clone(), DialState {
                            attempts,
                            next_at: now + wait,
                        });
                        true
                    }
                    None => {
                        dials.insert(id.clone(), DialState {
                            attempts: 1,
                            next_at: now + std::time::Duration::from_secs(10),
                        });
                        true
                    }
                }
            };
            if !due {
                continue;
            }
            log::info!("[Mesh] Dialling the paired device {} at {}", id, address);
            if let Err(e) = self.connect_to(&address).await {
                log::info!("[Mesh] {} did not answer ({}); will try again later", address, e);
            } else {
                self.dials.lock().remove(&id);
            }
        }
    }

    /// Approximate bytes waiting in the outbound queues of every connected session.
    ///
    /// Each queued message is counted at a nominal 2 KiB: KVM traffic is small, file
    /// chunks are the outliers. Precise byte accounting arrives with the kvm-moves port;
    /// what matters for the `[link]` log line is the trend, not the exact figure.
    pub fn queued_bytes(&self) -> u64 {
        let guard = self.active_clients.read();
        guard
            .values()
            .map(|c| {
                let max = c.tx.max_capacity().min(1 << 20);
                let free = c.tx.capacity();
                (max.saturating_sub(free) as u64).saturating_mul(2048)
            })
            .sum()
    }

    /// Put the pairing state into `phase` (guest side) and tell the UI.
    fn set_pairing_phase(&self, phase: &str, role: &str, name: &str, address: &str) {
        self.state.set_pairing(Some(crate::state::PairingState {
            phase: phase.to_string(),
            role: role.to_string(),
            mac_name: name.to_string(),
            os: String::new(),
            code: String::new(),
            allowed: false,
            wired: false,
            address: address.to_string(),
            error: String::new(),
        }));
        let snap = self.state.snapshot();
        let _ = self.app.emit("state-change", snap);
    }

    /// Mark the current pairing failed with a user-facing reason.
    fn fail_pairing(&self, message: String) {
        {
            let mut s = self.state.inner.write();
            if let Some(p) = s.pairing.as_mut() {
                p.phase = "failed".to_string();
                p.error = message;
                p.code.clear();
                p.allowed = false;
            }
        }
        let snap = self.state.snapshot();
        let _ = self.app.emit("state-change", snap);
    }

    /// Arm the time limit for `phase`, replacing any earlier timer. On expiry the phase
    /// becomes "failed" with the reason to show, unless the pairing moved on meanwhile.
    pub fn arm_pair_limit(&self, phase: &str, name: &str, address: &str) {
        let wired = self
            .state
            .inner
            .read()
            .pairing
            .as_ref()
            .map(|p| p.wired)
            .unwrap_or(false);
        let Some(limit) = crate::pairlimit::limit_for(phase, address, wired) else {
            return;
        };
        let generation = self.pair_limit_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let app = self.app.clone();
        let state = self.state.clone();
        let gen_arc = Arc::clone(&self.pair_limit_gen);
        let message = crate::pairlimit::limit_message(phase, name, address);
        let phase = phase.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(limit)).await;
            if gen_arc.load(Ordering::SeqCst) != generation {
                return; // a newer phase replaced this timer
            }
            let expired = {
                let mut s = state.inner.write();
                match s.pairing.as_mut() {
                    Some(p) if p.phase == phase => {
                        p.phase = "failed".to_string();
                        p.error = message.clone();
                        p.code.clear();
                        p.allowed = false;
                        true
                    }
                    _ => false,
                }
            };
            if expired {
                log::warn!("[Pairing] phase '{}' timed out", phase);
                let snap = state.snapshot();
                let _ = app.emit("state-change", snap);
            }
        });
    }

    pub fn start(&self) {
        let local_id = self.local_id.clone();
        let local_name = self.local_name.clone();

        // 1. Start UDP discovery
        let discovery = Arc::new(DiscoveryService::new(
            self.app.clone(),
            self.state.clone(),
            local_id.clone(),
            local_name.clone(),
            DEFAULT_PORT,
        ));
        *self.discovery.write() = Some(Arc::clone(&discovery));
        discovery.start();

        // 2. Start WebSocket mesh server on DEFAULT_PORT.
        let server = Arc::new(MeshServer::new(
            self.app.clone(),
            self.state.clone(),
            DEFAULT_PORT,
            local_id,
            local_name,
            Arc::clone(&self.active_clients),
            Arc::clone(&self.pending_pair),
            Arc::clone(&self.tls_identity),
        ));
        server.start();

        // BS-27: start gRPC server on DEFAULT_PORT+2 so HTTP/2 and WebSocket can coexist
        // without ALPN multiplexing on the same socket.
        let grpc = Arc::new(crate::transport::grpc_server::GrpcServer::new(
            self.app.clone(),
            self.state.clone(),
            Arc::clone(&self.tls_identity),
            DEFAULT_PORT + 2,
            self.local_id.clone(),
            self.local_name.clone(),
            Arc::clone(&self.active_clients),
            Arc::clone(&self.pending_pair),
        ));
        grpc.start();
        log::info!(
            "[Net] Started gRPC server on {}",
            SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT + 2))
        );
    }

    pub async fn refresh_discovery(&self) {
        let disc = self.discovery.read().clone();
        if let Some(d) = disc {
            d.send_probe().await;
        }
    }

    /// Dial the computer paired last time, and keep it connected: called once at startup.
    /// After a restart, or after the other computer sleeps, GlideDesk comes back by itself
    /// instead of asking for a new pairing code (or sitting on "Connecting…" for ever).
    pub async fn connect_last_paired(&self) {
        loop {
            // Let discovery and the listener settle on the very first pass.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let (target, connected, pairing, manual_off) = {
                let s = self.state.inner.read();
                // The stored address, else where discovery last saw that computer.
                let addr = s.paired.as_ref().and_then(|p| {
                    p.address.clone().or_else(|| {
                        s.found
                            .iter()
                            .find(|f| same_peer_id(&f.id, &p.mac_id) || f.name.eq_ignore_ascii_case(&p.mac_name))
                            .and_then(|f| f.address.clone())
                    })
                });
                (
                    addr,
                    s.link.state == "connected",
                    s.pairing.is_some(),
                    s.link.manual_off,
                )
            };
            let Some(addr) = target.filter(|a| !crate::state::is_loopback_address(a)) else {
                // Nothing this side can dial: a forgotten pair, or a device that only ever reaches
                // us from its own loopback (a phone on a cable, an emulator). It dials us.
                self.dial_known_peers_except(None);
                let extra = if manual_off || pairing { 2 } else { 8 };
                tokio::time::sleep(std::time::Duration::from_secs(extra)).await;
                continue;
            };
            if pairing || manual_off {
                // A user-started pairing is in charge, or the user chose Disconnect.
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
            if !connected {
                let addr = if addr.contains(':') { addr } else { format!("{}:{}", addr, DEFAULT_PORT) };
                match self.connect_to(&addr).await {
                    Ok(()) => log::info!("[Startup] Reconnected to the paired computer at {}", addr),
                    Err(e) => {
                        log::info!("[Startup] Could not reconnect to {} yet: {}", addr, e);
                        if e.contains("fingerprint changed") {
                            // The other computer's certificate is not the one we trust:
                            // say so instead of retrying quietly, until it is paired again.
                            {
                                let mut s = self.state.inner.write();
                                s.link.state = "identity_changed".to_string();
                                s.link.message = Some(e.clone());
                            }
                            let _ = self.app.emit("state-change", self.state.snapshot());
                        }
                    }
                }
            }
            // Check again soon while it's down, and now and then once it's up, so a
            // dropped link (the other computer slept, Wi-Fi changed) comes back.
            let wait = if connected { 20 } else { 8 };
            // The rest of the desk, not only the primary pair: a restart with several screens
            // brings them all back from `pairs.json` (mesh, `T049`). The primary is this loop's
            // own business, so it is left out here.
            let primary_id = self.state.inner.read().paired.as_ref().map(|p| p.mac_id.clone());
            self.dial_known_peers_except(primary_id);
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        }
    }

    pub async fn connect_to(&self, target_addr: &str) -> Result<(), String> {
        let clean_addr = target_addr.trim_start_matches("ws://").trim_start_matches("wss://");
        let target_ip = clean_addr.split(':').next().unwrap_or(clean_addr);

        // Somebody asked to connect (the user, or our own retry): not "stay disconnected" any more.
        self.state.inner.write().link.manual_off = false;

        // Never dial our own server: the handshake would match itself and the link
        // would loop its own pointer and clipboard traffic back.
        if is_own_listen_addr(target_ip, DEFAULT_PORT) {
            log::info!(
                "[NetworkManager] Refusing to connect to this computer's own address {}",
                target_addr
            );
            return Err("That address is this computer. Pick the other computer instead.".to_string());
        }

        // Avoid a second session to the same device. This is per peer, not "is the link up":
        // with a mesh, the primary pair can be connected while every other paired screen is
        // still undialled, and a blanket "connected" return here would leave them that way
        // (`dial_known_peers` would stop after the first device).
        {
            let guard = self.active_clients.read();
            if guard.values().any(|c| c.peer_addr.ip().to_string() == target_ip || c.id == target_addr) {
                log::info!("[NetworkManager] Already connected to {}", target_addr);
                return Ok(());
            }
        }

        // Who lives at this address, as far as this desk knows. A dial may be to any paired
        // screen, not only the primary pair, and each keeps its own token and fingerprint.
        let dial_peer = self.state.paired_at(target_addr);
        let fingerprint_here = self
            .state
            .get_peer_fingerprint(target_addr)
            .or_else(|| self.state.get_peer_fingerprint(target_ip));
        let (stored_fp, target_peer_id, saved_token) = {
            let guard = self.state.inner.read();
            let pid = dial_peer
                .as_ref()
                .map(|p| p.mac_id.clone())
                .or_else(|| guard.paired.as_ref().map(|p| p.mac_id.clone()));
            let fp = fingerprint_here
                .or_else(|| dial_peer.as_ref().and_then(|p| p.tls_fingerprint.clone()))
                .or_else(|| guard.paired.as_ref().and_then(|p| p.tls_fingerprint.clone()));
            let token = dial_peer
                .as_ref()
                .and_then(|p| p.token.clone())
                .or_else(|| guard.paired.as_ref().and_then(|p| p.token.clone()));
            (fp, pid, token)
        };

        let allow_plaintext = self.state.inner.read().net.allow_plaintext;

        // Decide transport: gRPC (preferred) or WebSocket fallback.
        // We don't know the peer's gRPC support ahead of time, so we try gRPC first when
        // grpc_preferred is on (the default), and fall back to WebSocket if the connect fails.
        let use_grpc = {
            let s = self.state.inner.read();
            s.net.grpc_preferred
        };

        let resolved_addr = resolve_dial_addr(target_addr)?;
        let session_id = target_addr.to_string();
        let peer_id_holder = Arc::new(RwLock::new(None));
        let authenticated = Arc::new(RwLock::new(false));
        let out_tx = mpsc::channel::<WireMessage>(2048).0;

        if use_grpc {
            match crate::transport::grpc_client::GrpcClient::dial(
                target_addr,
                stored_fp.as_deref(),
                self.local_id.clone(),
                self.local_name.clone(),
                saved_token.as_deref(),
            )
            .await
            {
                Ok((grpc_client, mut rx_stream)) => {
                    log::info!("[Net] gRPC session established to {}", target_addr);

                    {
                        let mut guard = self.active_clients.write();
                        guard.insert(
                            session_id.clone(),
                            ActiveClientSession {
                                id: session_id.clone(),
                                peer_id: Arc::clone(&peer_id_holder),
                                peer_addr: resolved_addr,
                                tx: out_tx.clone(),
                                authenticated: Arc::clone(&authenticated),
                                outbound: true,
                            },
                        );
                    }

                    let app = self.app.clone();
                    let state = self.state.clone();
                    let clients_lock = Arc::clone(&self.active_clients);
                    let pid_holder = Arc::clone(&peer_id_holder);
                    let pending_pair = Arc::clone(&self.pending_pair);
                    let local_id = self.local_id.clone();
                    let local_name = self.local_name.clone();
                    let tls_fingerprint = self.tls_identity.fingerprint_sha256.clone();
                    let client_tx = out_tx.clone();

                    tauri::async_runtime::spawn(async move {
                        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
                        let mut tracker = HeartbeatTracker::new();

                        loop {
                            tokio::select! {
                                _ = heartbeat.tick() => {
                                    if tracker.is_stale() {
                                        log::warn!("[Net] gRPC peer {} heartbeat timeout", session_id);
                                        break;
                                    }
                                }
                                envelope_res = rx_stream.next() => {
                                    match envelope_res {
                                        Some(Ok(env)) => {
                                            tracker.record_ping();
                                            if env.r#type == proto_gen::PacketType::PktBye as i32 {
                                                break;
                                            }
                                            let wire_msg = match crate::transport::grpc_server::envelope_to_wire(&env, &local_id, &local_name, &tls_fingerprint) {
                                                Ok(m) => m,
                                                Err(e) => {
                                                    log::warn!("[Net] gRPC envelope decode failed: {}", e);
                                                    continue;
                                                }
                                            };
                                            let is_bye = wire_msg.t == "bye";
                                            MeshServer::dispatch_incoming(
                                                &wire_msg,
                                                &resolved_addr,
                                                &app,
                                                &state,
                                                &pid_holder,
                                                &pending_pair,
                                                &authenticated,
                                                Some(&clients_lock),
                                                &client_tx,
                                                &local_id,
                                                &local_name,
                                                &tls_fingerprint,
                                            ).await;
                                            if is_bye {
                                                break;
                                            }
                                        }
                                        Some(Err(e)) => {
                                            log::warn!("[Net] gRPC stream error from {}: {}", session_id, e);
                                            break;
                                        }
                                        None => break,
                                    }
                                }
                            }
                        }

                        // Cleanup — mirrors the WebSocket session teardown below.
                        log::debug!("[Net] gRPC session {} ended", session_id);
                        let was_driving = state.inner.read().input == "driving";
                        let recorded_peer_id = pid_holder.read().clone();
                        {
                            let mut guard = clients_lock.write();
                            guard.remove(&session_id);
                        }
                        if let Some(ref pid) = recorded_peer_id {
                            state.remove_client(pid);
                        }
                        state.remove_client(&session_id);
                        state.remove_client(&resolved_addr.ip().to_string());
                        if let Some(net) = app.try_state::<NetworkManager>() {
                            net.broadcast_roster();
                        }
                        crate::kvm::NativeInputInjector::release_all_keys();
                        if was_driving {
                            crate::kvm::NativeInputInjector::recenter_local_cursor();
                        }
                        let snap = state.snapshot();
                        let _ = app.emit("state-change", &snap);
                        let window_reg = app.state::<crate::window_manager::ParkedWindowRegistry>();
                        let restored = window_reg.restore_all();
                        if !restored.is_empty() {
                            log::info!("[WindowHandoff] gRPC disconnect: restored {} parked window(s)", restored.len());
                        }
                    });

                    return Ok(());
                }
                Err(e) => {
                    log::warn!("[Net] gRPC dial to {} failed ({}); falling back to WebSocket", target_addr, e);
                }
            }
        }

        // WebSocket fallback path (always available).
        let (ws, established_fp) = dial_peer_client(
            target_addr,
            stored_fp.as_deref(),
            target_peer_id.as_deref(),
            allow_plaintext,
        ).await?;

        if let (Some(ref pid), Some(ref fp)) = (&target_peer_id, &established_fp) {
            let _ = self.state.record_peer_fingerprint(pid, fp);
        }

        let (mut write, mut read) = ws.split();

        let resolved_addr = resolve_dial_addr(target_addr)?;

        let session_id = target_addr.to_string();
        let peer_id_holder = Arc::new(RwLock::new(None));
        let authenticated = Arc::new(RwLock::new(false));
        let (out_tx, mut out_rx) = mpsc::channel::<WireMessage>(2048);
        {
            let mut guard = self.active_clients.write();
            guard.insert(
                session_id.clone(),
                ActiveClientSession {
                    id: session_id.clone(),
                    peer_id: Arc::clone(&peer_id_holder),
                    peer_addr: resolved_addr,
                    tx: out_tx.clone(),
                    authenticated: Arc::clone(&authenticated),
                    outbound: true,
                },
            );
        }

        // Send hello with the token of the device being dialled (`saved_token` above), so a desk
        // of several screens authenticates each pair with its own secret.
        let (sw, sh) = crate::kvm::virtual_desktop_size();
        let hello = WireMessage {
            t: "hello".to_string(),
            v: Some(1),
            mesh: Some(true),
            id: Some(self.local_id.clone()),
            name: Some(self.local_name.clone()),
            os: Some(current_os().to_string()),
            port: Some(DEFAULT_PORT),
            role: Some("guest".to_string()),
            token: saved_token,
            sw: Some(sw),
            sh: Some(sh),
            ..Default::default()
        };
        let hello_str = serde_json::to_string(&hello).map_err(|e| e.to_string())?;
        write.send(Message::Text(hello_str)).await.map_err(|e| e.to_string())?;

        let app = self.app.clone();
        let state = self.state.clone();
        let clients_lock = Arc::clone(&self.active_clients);
        let cur_id = session_id.clone();
        let pid_holder = Arc::clone(&peer_id_holder);
        let pending_pair = Arc::clone(&self.pending_pair);
        let local_id = self.local_id.clone();
        let local_name = self.local_name.clone();
        let tls_fingerprint = self.tls_identity.fingerprint_sha256.clone();
        let client_tx = out_tx.clone();

        tauri::async_runtime::spawn(async move {
            log::debug!("[Net] client session {} started", cur_id);
            let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
            let mut tracker = HeartbeatTracker::new();

            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        if tracker.is_stale() {
                            log::warn!("[MeshClient] Remote peer heartbeat timeout (12s silence)");
                            break;
                        }
                        let ping = WireMessage {
                            t: "ping".to_string(),
                            v: Some(1),
                            ..Default::default()
                        };
                        if let Ok(json) = serde_json::to_string(&ping) {
                            let _ = write.send(Message::Text(json)).await;
                        }
                    }

                    Some(pkt) = out_rx.recv() => {
                        if let Ok(json) = serde_json::to_string(&pkt) {
                            if write.send(Message::Text(json)).await.is_err() {
                                break;
                            }
                        }
                    }

                    Some(msg_res) = read.next() => {
                        match msg_res {
                            Ok(msg) => {
                                tracker.record_ping();
                                match msg {
                                    Message::Text(txt) => {
                                        if !payload_fits(txt.len(), "text", &resolved_addr) {
                                            break;
                                        }
                                        if let Ok(pkt) = serde_json::from_str::<WireMessage>(&txt) {
                                            let is_bye = pkt.t == "bye";
                                            MeshServer::dispatch_incoming(
                                                &pkt,
                                                &resolved_addr,
                                                &app,
                                                &state,
                                                &pid_holder,
                                                &pending_pair,
                                                &authenticated,
                                                Some(&clients_lock),
                                                &client_tx,
                                                &local_id,
                                                &local_name,
                                                &tls_fingerprint,
                                            ).await;
                                            if is_bye {
                                                break;
                                            }
                                        }
                                    }
                                    Message::Binary(bin) => {
                                        if !payload_fits(bin.len(), "binary", &resolved_addr) {
                                            break;
                                        }
                                        if let Ok(pkt) = serde_json::from_slice::<WireMessage>(&bin) {
                                            let is_bye = pkt.t == "bye";
                                            MeshServer::dispatch_incoming(
                                                &pkt,
                                                &resolved_addr,
                                                &app,
                                                &state,
                                                &pid_holder,
                                                &pending_pair,
                                                &authenticated,
                                                Some(&clients_lock),
                                                &client_tx,
                                                &local_id,
                                                &local_name,
                                                &tls_fingerprint,
                                            ).await;
                                            if is_bye {
                                                break;
                                            }
                                        }
                                    }
                                    Message::Ping(payload) => {
                                        let _ = write.send(Message::Pong(payload)).await;
                                    }
                                    Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }

            log::debug!("[Net] pair/client session {} ended", cur_id);
            // Read before the removal: `remove_client` is what puts the desk back home.
            let was_driving = state.inner.read().input == "driving";
            let recorded_peer_id = pid_holder.read().clone();
            {
                let mut guard = clients_lock.write();
                guard.remove(&cur_id);
            }
            if let Some(ref pid) = recorded_peer_id {
                state.remove_client(pid);
            }
            state.remove_client(&cur_id);
            state.remove_client(&resolved_addr.ip().to_string());
            if let Some(net) = app.try_state::<NetworkManager>() {
                net.broadcast_roster();
            }
            crate::kvm::NativeInputInjector::release_all_keys();
            if was_driving {
                crate::kvm::NativeInputInjector::recenter_local_cursor();
            }
            let snap = state.snapshot();
            let _ = app.emit("state-change", &snap);

            // Auto-recovery: Restore all parked windows if link drops or peer heartbeat times out
            let window_reg = app.state::<crate::window_manager::ParkedWindowRegistry>();
            let restored = window_reg.restore_all();
            if !restored.is_empty() {
                log::info!("[WindowHandoff] Client disconnect: restored {} parked window(s)", restored.len());
            }
        });

        Ok(())
    }

    pub async fn start_pair(&self, target_addr: &str) -> Result<(), String> {
        let clean_addr = target_addr.trim_start_matches("ws://").trim_start_matches("wss://");
        let target_ip = clean_addr.split(':').next().unwrap_or(clean_addr);

        // Pairing with our own server would hand this computer a copy of itself.
        if is_own_listen_addr(target_ip, DEFAULT_PORT) {
            return Err("That address is this computer. Pick the other computer instead.".to_string());
        }

        // Guest pairing: bound the dial, and say what to do if nothing answers.
        self.set_pairing_phase("connecting", "guest", target_ip, target_ip);
        self.arm_pair_limit("connecting", target_ip, target_ip);

        // Drain any existing active client sessions to this peer before starting pairing
        let to_remove: Vec<String> = {
            let guard = self.active_clients.read();
            guard.iter()
                .filter(|(id, c)| c.peer_addr.ip().to_string() == target_ip || *id == target_addr)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in to_remove {
            let sess = {
                let mut guard = self.active_clients.write();
                guard.remove(&id)
            };
            if let Some(s) = sess {
                let bye = WireMessage { t: "bye".to_string(), v: Some(1), ..Default::default() };
                let _ = s.tx.send(bye).await;
            }
        }

        let (stored_fp, target_peer_id) = {
            let guard = self.state.inner.read();
            let pid = guard.paired.as_ref().map(|p| p.mac_id.clone());
            let fp = self.state.get_peer_fingerprint(target_addr)
                .or_else(|| self.state.get_peer_fingerprint(target_ip))
                .or_else(|| guard.paired.as_ref().and_then(|p| p.tls_fingerprint.clone()));
            (fp, pid)
        };
        log::info!("[Pair] start_pair: target = {}, stored_fp = {:?}, target_peer_id = {:?}", target_addr, stored_fp, target_peer_id);

        let allow_plaintext = self.state.inner.read().net.allow_plaintext;
        let dial = dial_peer_client(
            target_addr,
            stored_fp.as_deref(),
            target_peer_id.as_deref(),
            allow_plaintext,
        ).await;
        let (ws, established_fp) = match dial {
            Ok(v) => {
                log::info!("[Pair] dial_peer_client succeeded to {}", target_addr);
                v
            }
            Err(e) => {
                log::error!("[Pair] dial_peer_client FAILED to {}: {}", target_addr, e);
                let reason = crate::pairlimit::limit_message("connecting", target_ip, target_ip);
                self.fail_pairing(reason);
                return Err(e);
            }
        };

        if let (Some(ref pid), Some(ref fp)) = (&target_peer_id, &established_fp) {
            let _ = self.state.record_peer_fingerprint(pid, fp);
        }

        let (mut write, mut read) = ws.split();

        let resolved_addr = resolve_dial_addr(target_addr)?;

        let session_id = target_addr.to_string();
        let peer_id_holder = Arc::new(RwLock::new(None));
        let authenticated = Arc::new(RwLock::new(false));
        let (out_tx, mut out_rx) = mpsc::channel::<WireMessage>(2048);
        {
            let mut guard = self.active_clients.write();
            guard.insert(
                session_id.clone(),
                ActiveClientSession {
                    id: session_id.clone(),
                    peer_id: Arc::clone(&peer_id_holder),
                    peer_addr: resolved_addr,
                    tx: out_tx.clone(),
                    authenticated: Arc::clone(&authenticated),
                    outbound: true,
                },
            );
        }

        let nw = random_hex(16);
        let commit = commit_of(&nw);

        let (target_name, target_os) = {
            let s = self.state.inner.read();
            if let Some(peer) = s.found.iter().find(|p| p.id.eq_ignore_ascii_case(target_addr) || p.address.as_deref() == Some(target_ip)) {
                (peer.name.clone(), peer.os.clone())
            } else {
                (target_ip.to_string(), "unknown".to_string())
            }
        };

        {
            let mut guard = self.pending_pair.write();
            *guard = Some(PendingPairSession {
                role: "guest".to_string(),
                peer_id: target_addr.to_string(),
                peer_name: target_name.clone(),
                peer_os: target_os.clone(),
                nw: Some(nw),
                nm: None,
                commit: Some(commit.clone()),
                // What the guest actually saw on the wire, not what the host claims later.
                peer_fp: established_fp.clone(),
                code: None,
                confirmed: false,
                allowed: false,
                tx: out_tx.clone(),
            });
        }

        self.state.set_pairing(Some(crate::state::PairingState {
            phase: "starting".to_string(),
            role: "guest".to_string(),
            mac_name: target_name.clone(),
            os: target_os,
            code: String::new(),
            allowed: false,
            wired: false,
            address: target_ip.to_string(),
            error: String::new(),
        }));
        let snap = self.state.snapshot();
        let _ = self.app.emit("state-change", &snap);
        // It answered; now bound how long we wait for its half of the code.
        self.arm_pair_limit("starting", &target_name, target_ip);

        let pair_start = WireMessage {
            t: "pair.start".to_string(),
            v: Some(1),
            id: Some(self.local_id.clone()),
            name: Some(self.local_name.clone()),
            os: Some(current_os().to_string()),
            commit: Some(commit),
            ..Default::default()
        };
        let start_str = serde_json::to_string(&pair_start).map_err(|e| e.to_string())?;
        write.send(Message::Text(start_str)).await.map_err(|e| {
            log::error!("[Pair] Failed to send pair.start: {}", e);
            e.to_string()
        })?;
        log::info!("[Pair] Sent pair.start to {}, spawned receiver loop", target_addr);

        let app = self.app.clone();
        let state = self.state.clone();
        let clients_lock = Arc::clone(&self.active_clients);
        let cur_id = session_id.clone();
        let pid_holder = Arc::clone(&peer_id_holder);
        let pending_pair = Arc::clone(&self.pending_pair);
        let local_id = self.local_id.clone();
        let local_name = self.local_name.clone();
        let tls_fingerprint = self.tls_identity.fingerprint_sha256.clone();
        let client_tx = out_tx.clone();

        tauri::async_runtime::spawn(async move {
            let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
            let mut tracker = HeartbeatTracker::new();

            log::debug!("[Net] pair session {} started", cur_id);
            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        if tracker.is_stale() {
                            log::warn!("[NetworkManager] Peer {} heartbeat timeout", resolved_addr);
                            break;
                        }
                        let ping = WireMessage {
                            t: "ping".to_string(),
                            v: Some(1),
                            ..Default::default()
                        };
                        if let Ok(json) = serde_json::to_string(&ping) {
                            let _ = write.send(Message::Text(json)).await;
                        }
                    }

                    Some(pkt) = out_rx.recv() => {
                        if let Ok(json) = serde_json::to_string(&pkt) {
                            if write.send(Message::Text(json)).await.is_err() {
                                log::warn!(
                                    "[Net] pair session {} write failed ({})",
                                    cur_id, pkt.t
                                );
                                break;
                            }
                        }
                    }

                    Some(msg_res) = read.next() => {
                        match msg_res {
                            Ok(msg) => {
                                tracker.record_ping();
                                match msg {
                                    Message::Text(txt) => {
                                        if !payload_fits(txt.len(), "text", &resolved_addr) {
                                            break;
                                        }
                                        if let Ok(pkt) = serde_json::from_str::<WireMessage>(&txt) {
                                            let is_bye = pkt.t == "bye";
                                            MeshServer::dispatch_incoming(
                                                &pkt,
                                                &resolved_addr,
                                                &app,
                                                &state,
                                                &pid_holder,
                                                &pending_pair,
                                                &authenticated,
                                                Some(&clients_lock),
                                                &client_tx,
                                                &local_id,
                                                &local_name,
                                                &tls_fingerprint,
                                            ).await;
                                            if is_bye {
                                                break;
                                            }
                                        }
                                    }
                                    Message::Binary(bin) => {
                                        if !payload_fits(bin.len(), "binary", &resolved_addr) {
                                            break;
                                        }
                                        if let Ok(pkt) = serde_json::from_slice::<WireMessage>(&bin) {
                                            let is_bye = pkt.t == "bye";
                                            MeshServer::dispatch_incoming(
                                                &pkt,
                                                &resolved_addr,
                                                &app,
                                                &state,
                                                &pid_holder,
                                                &pending_pair,
                                                &authenticated,
                                                Some(&clients_lock),
                                                &client_tx,
                                                &local_id,
                                                &local_name,
                                                &tls_fingerprint,
                                            ).await;
                                            if is_bye {
                                                break;
                                            }
                                        }
                                    }
                                    Message::Ping(payload) => {
                                        let _ = write.send(Message::Pong(payload)).await;
                                    }
                                    Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }

            log::debug!("[Net] pair session {} ended", cur_id);
            // Read before the removal: `remove_client` is what puts the desk back home.
            let was_driving = state.inner.read().input == "driving";
            let recorded_peer_id = pid_holder.read().clone();
            {
                let mut guard = clients_lock.write();
                guard.remove(&cur_id);
            }
            if let Some(ref pid) = recorded_peer_id {
                state.remove_client(pid);
            }
            state.remove_client(&cur_id);
            state.remove_client(&resolved_addr.ip().to_string());
            if let Some(net) = app.try_state::<NetworkManager>() {
                net.broadcast_roster();
            }
            crate::kvm::NativeInputInjector::release_all_keys();
            if was_driving {
                crate::kvm::NativeInputInjector::recenter_local_cursor();
            }
            {
                let mut pair_guard = pending_pair.write();
                if let Some(ref sess) = *pair_guard {
                    if sess.peer_id == cur_id || sess.peer_id == resolved_addr.ip().to_string() {
                        *pair_guard = None;
                        state.set_pairing(None);
                    }
                }
            }
            let snap = state.snapshot();
            let _ = app.emit("state-change", &snap);

            let window_reg = app.state::<crate::window_manager::ParkedWindowRegistry>();
            let _ = window_reg.restore_all();
        });

        Ok(())
    }

    pub async fn respond_pair(&self, allowed: bool) -> Result<(), String> {
        if !allowed {
            let session = {
                let mut guard = self.pending_pair.write();
                guard.take()
            };
            if let Some(sess) = session {
                let cancel_msg = WireMessage {
                    t: "pair.cancel".to_string(),
                    v: Some(1),
                    ..Default::default()
                };
                let _ = sess.tx.send(cancel_msg).await;
            }
            self.state.set_pairing(None);
            let snap = self.state.snapshot();
            let _ = self.app.emit("state-change", &snap);
            return Ok(());
        }

        let mut should_finish = false;
        {
            let mut guard = self.pending_pair.write();
            if let Some(ref mut session) = *guard {
                if session.role == "host" {
                    session.allowed = true;
                    if session.confirmed {
                        should_finish = true;
                    }
                }
            }
        }
        if should_finish {
            MeshServer::finish_host_pairing(&self.state, &self.app, &self.pending_pair, Some(&self.active_clients), &self.local_id, &self.local_name, &self.tls_identity.fingerprint_sha256).await;
        } else {
            {
                let mut s = self.state.inner.write();
                if let Some(ref mut p) = s.pairing {
                    p.allowed = true;
                }
            }
            let snap = self.state.snapshot();
            let _ = self.app.emit("state-change", &snap);
        }
        Ok(())
    }

    pub async fn confirm_pair(&self) -> Result<(), String> {
        let tx = {
            let mut guard = self.pending_pair.write();
            if let Some(ref mut session) = *guard {
                if session.role == "guest" {
                    session.confirmed = true;
                    Some(session.tx.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(tx) = tx {
            let confirm_msg = WireMessage {
                t: "pair.confirm".to_string(),
                v: Some(1),
                ..Default::default()
            };
            let _ = tx.send(confirm_msg).await;

            {
                let mut s = self.state.inner.write();
                if let Some(ref mut p) = s.pairing {
                    p.phase = "waiting".to_string();
                }
            }
            let snap = self.state.snapshot();
            let _ = self.app.emit("state-change", &snap);
            // Bound how long the other user has to press Allow.
            let (name, address) = self
                .state
                .inner
                .read()
                .pairing
                .as_ref()
                .map(|p| (p.mac_name.clone(), p.address.clone()))
                .unwrap_or_default();
            self.arm_pair_limit("waiting", &name, &address);
        }
        Ok(())
    }

    pub async fn cancel_pair(&self) -> Result<(), String> {
        let session = {
            let mut guard = self.pending_pair.write();
            guard.take()
        };
        if let Some(sess) = session {
            let cancel_msg = WireMessage {
                t: "pair.cancel".to_string(),
                v: Some(1),
                ..Default::default()
            };
            let _ = sess.tx.send(cancel_msg).await;
        }
        self.state.set_pairing(None);
        let snap = self.state.snapshot();
        let _ = self.app.emit("state-change", &snap);
        Ok(())
    }

    /// Fast non-blocking relative motion dispatch: sum the deltas and send them on the
    /// next runtime turn, so a burst becomes one message with the total motion.
    pub fn send_motion(&self, dx: f64, dy: f64) {
        crate::applog::note_move(1);
        let schedule = {
            let mut motion = self.motion.lock();
            motion.add(dx, dy);
            if motion.scheduled {
                false
            } else {
                motion.scheduled = true;
                true
            }
        };
        if schedule {
            let this = self.clone();
            tauri::async_runtime::spawn(async move {
                tokio::task::yield_now().await;
                this.try_flush_motion();
            });
        }
    }

    /// Send the summed motion if the link has room, or after MOTION_MAX_WAIT; while the
    /// outbound queue is backed up keep summing and look again in MOTION_RETRY_MS.
    fn try_flush_motion(&self) {
        if self.queued_bytes() > MOTION_BACKLOG_LIMIT {
            let retry = {
                let mut motion = self.motion.lock();
                if !motion.pending() {
                    motion.scheduled = false;
                    return;
                }
                let now = std::time::Instant::now();
                let held = *motion.held_since.get_or_insert(now);
                if now.duration_since(held) < MOTION_MAX_WAIT {
                    true
                } else {
                    motion.held_since = None;
                    false
                }
            };
            if retry {
                let this = self.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(MOTION_RETRY_MS)).await;
                    this.try_flush_motion();
                });
                return;
            }
        } else {
            self.motion.lock().held_since = None;
        }
        self.flush_motion_inner();
    }

    /// Flushes any pending accumulated motion prior to sending mouse clicks, wheel, or keystrokes.
    pub fn flush_motion(&self) {
        self.flush_motion_inner();
    }

    fn flush_motion_inner(&self) {
        let (cdx, cdy) = {
            let mut motion = self.motion.lock();
            motion.scheduled = false;
            motion.held_since = None;
            if !motion.pending() {
                return;
            }
            motion.take()
        };
        // The other computer's desktop is rarely the same size. Scale the sum
        // (not each event) so the same fraction of travel here covers the same
        // fraction there; without it a smaller screen could only reach part of
        // a bigger one before its pointer hit its own edge. The person's speed
        // setting is applied on top of that: it is the same movement leaving this
        // computer, so setting it here is what changes how fast the other pointer
        // travels, which is the thing that feels slow.
        let (sx, sy) = {
            let (lw, lh) = crate::kvm::virtual_desktop_size();
            let (peer, speed) = {
                let s = self.state.inner.read();
                (s.kvm.peer_screen.unwrap_or((0.0, 0.0)), s.kvm.speed)
            };
            let (mx, my) = crate::kvm::motion_scale(lw, lh, peer.0, peer.1);
            let boost = crate::kvm::pointer_speed_multiplier(speed);
            (mx * boost, my * boost)
        };
        let msg = WireMessage {
            t: "k.mm".to_string(),
            v: Some(1),
            dx: Some(cdx * sx),
            dy: Some(cdy * sy),
            ..Default::default()
        };
        self.send_packet_sync(msg);
    }

    /// The device ids of every session this machine may send on, for the `d` stamp.
    ///
    /// These are the stable paired device ids, not socket addresses: the receiver compares them with
    /// its own id to decide whether an addressed packet is for it (`addressed_to_local`). A session
    /// whose peer has not yet said who it is falls back to its session id, which still matches on
    /// the sending side.
    fn peer_id_list(&self) -> Vec<String> {
        let guard = self.active_clients.read();
        let preferred = preferred_session_ids(&self.local_id, &guard);
        guard
            .values()
            .filter(|c| preferred.contains(&c.id))
            .map(|c| c.peer_id.read().clone().unwrap_or_else(|| c.id.clone()))
            .collect()
    }

    /// Send one packet to one connected device, and nowhere else.
    ///
    /// The destination may be a device id or a session id; the send path accepts either. Returns how
    /// many sessions took the packet, so a caller holding a keystroke knows whether it left.
    pub fn send_packet_to(&self, device_id: &str, mut pkt: WireMessage) -> usize {
        pkt.d = Some(vec![device_id.to_string()]);
        self.send_packet_sync(pkt)
    }

    /// Broadcast event to all connected mesh peers.
    /// Whether the mesh stamps a packet carries survive to the wire.
    ///
    /// Dormancy is about how many screens there are; understanding is about what the other app can
    /// read. Only a device that never announced the mesh may be sent the older wire, so a
    /// two-computer desk — one session, both apps mesh-capable — keeps `route`, `mouse` and
    /// `keyboard` on a handover. Stripping them there made the other side take the pointer as a
    /// build without the mesh does and answer nothing (`T079`).
    fn keeps_mesh_stamps(&self) -> bool {
        wire_keeps_mesh_stamps(self.state.mesh_active(), self.state.any_peer_speaks_mesh())
    }

    /// Send without waiting, returning how many sessions took the packet.
    ///
    /// A zero means the packet never left: the caller is holding a keystroke that
    /// the person at this desk still expects to see somewhere, so it can let the
    /// local window have the event instead of swallowing it.
    pub fn send_packet_sync(&self, mut pkt: WireMessage) -> usize {
        self.flush_motion();
        let target_dests = pkt.d.clone();
        // Whether the caller named a recipient. A packet that already names one keeps it: a take
        // chained to a third device names that device, which is not the partner yet.
        let unaddressed = pkt.d.is_none();
        if pkt.o.is_none() {
            pkt.o = Some(self.local_id.clone());
            let mut s = self.seq.lock();
            *s += 1;
            pkt.s = Some(*s);
            if pkt.d.is_none() {
                pkt.d = Some(self.peer_id_list());
            }
            pkt.h = Some(0);
        }
        // With one device connected, a packet must be exactly what the previous release sent.
        let active = self.state.mesh_active();
        crate::mesh::strip_if_dormant(&mut pkt, self.keeps_mesh_stamps());
        // Live input belongs to the device holding the pointer; nobody else should act on it.
        if active && unaddressed {
            if let Some(partner) = self.state.mesh_partner() {
                if is_input_packet(&pkt.t) {
                    pkt.d = Some(vec![partner]);
                }
            }
        }

        let is_sensitive = matches!(
            pkt.t.as_str(),
            "k.mm" | "remote.mm" | "k.md" | "remote.md" | "k.mu" | "remote.mu"
                | "k.wh" | "remote.wh" | "k.kd" | "remote.kd" | "k.ku" | "remote.ku"
                | "clip" | "clip.image" | "kvm.take" | "kvm.home" | "kvm.release"
                | "kvm.layout" | "window.handoff.offer" | "window.handoff.return"
                | "gamepad.event" | "chat.conv" | "notif.reply" | "chat.want"
                | "notif" | "notif.policy" | "audio.policy"
                | "apps.want" | "apps.list" | "apps.launch"
                | "rz.offer" | "rz.take" | "phone.media.ctl"
                | "files.batch" | "files.chunk" | "files.done" | "files.ack" | "files.cancel"
        );

        let mut sent = 0usize;
        let mut dropped = 0usize;
        let mut skipped = 0usize;
        {
            let guard = self.active_clients.read();
            // Two computers that dialled each other at the same moment hold a pair of
            // sessions; use only the one both ends agree on.
            let preferred = preferred_session_ids(&self.local_id, &guard);
            for client in guard.values() {
                let pid = client.peer_id.read().clone();
                let matches_dest = match &target_dests {
                    Some(dests) => {
                        let by_session = dests.iter().any(|d| d == &client.id);
                        // Naming the peer rather than the session matches both of its
                        // sessions, so only the agreed one carries the packet.
                        let by_peer = dests.iter().any(|d| {
                            pid.as_deref().map(|p| same_peer_id(d, p)).unwrap_or(false)
                                || d == &client.peer_addr.ip().to_string()
                                || same_peer_id(d, &self.state.device_id_for(pid.as_deref(), &client.peer_addr.to_string()))
                                || same_peer_id(d, &self.state.device_id_for(pid.as_deref(), &client.peer_addr.ip().to_string()))
                        });
                        by_session || (by_peer && preferred.contains(&client.id))
                    }
                    None => preferred.contains(&client.id),
                };

                if matches_dest && (!is_sensitive || *client.authenticated.read()) {
                    match client.tx.try_send(pkt.clone()) {
                        Ok(_) => sent += 1,
                        Err(_) => dropped += 1,
                    }
                } else {
                    skipped += 1;
                }
            }
        }
        if (dropped > 0 || skipped > 0)
            && (pkt.t.starts_with("k.") || pkt.t.starts_with("remote.") || is_sensitive || sent == 0)
        {
            log::debug!(
                "[KVM] send {} -> sent={} dropped={} skipped={}",
                pkt.t, sent, dropped, skipped
            );
        }
        sent
    }

    /// Async send/broadcast to all active mesh peers.
    pub async fn send_packet(&self, mut pkt: WireMessage) {
        self.flush_motion();
        let target_dests = pkt.d.clone();
        // Whether the caller named a recipient. A packet that already names one keeps it: a take
        // chained to a third device names that device, which is not the partner yet.
        let unaddressed = pkt.d.is_none();
        if pkt.o.is_none() {
            pkt.o = Some(self.local_id.clone());
            let mut s = self.seq.lock();
            *s += 1;
            pkt.s = Some(*s);
            if pkt.d.is_none() {
                pkt.d = Some(self.peer_id_list());
            }
            pkt.h = Some(0);
        }
        // With one device connected, a packet must be exactly what the previous release sent.
        let active = self.state.mesh_active();
        crate::mesh::strip_if_dormant(&mut pkt, self.keeps_mesh_stamps());
        // Live input belongs to the device holding the pointer; nobody else should act on it.
        if active && unaddressed {
            if let Some(partner) = self.state.mesh_partner() {
                if is_input_packet(&pkt.t) {
                    pkt.d = Some(vec![partner]);
                }
            }
        }

        let is_sensitive = matches!(
            pkt.t.as_str(),
            "k.mm" | "remote.mm" | "k.md" | "remote.md" | "k.mu" | "remote.mu"
                | "k.wh" | "remote.wh" | "k.kd" | "remote.kd" | "k.ku" | "remote.ku"
                | "clip" | "clip.image" | "kvm.take" | "kvm.home" | "kvm.release"
                | "kvm.layout" | "window.handoff.offer" | "window.handoff.return"
                | "gamepad.event" | "chat.conv" | "notif.reply" | "chat.want"
                | "notif" | "notif.policy" | "audio.policy"
                | "apps.want" | "apps.list" | "apps.launch"
                | "rz.offer" | "rz.take" | "phone.media.ctl"
                | "files.batch" | "files.chunk" | "files.done" | "files.ack" | "files.cancel"
        );

        let senders: Vec<mpsc::Sender<WireMessage>> = {
            let guard = self.active_clients.read();
            // One session per peer; see `preferred_session_ids`.
            let preferred = preferred_session_ids(&self.local_id, &guard);
            guard
                .values()
                .filter_map(|c| {
                    let pid = c.peer_id.read().clone();
                    let matches_dest = match &target_dests {
                        Some(dests) => {
                            let by_session = dests.iter().any(|d| d == &c.id);
                            let by_peer = dests.iter().any(|d| {
                                pid.as_deref() == Some(d.as_str())
                                    || d == &c.peer_addr.ip().to_string()
                            });
                            by_session || (by_peer && preferred.contains(&c.id))
                        }
                        None => preferred.contains(&c.id),
                    };

                    if matches_dest && (!is_sensitive || *c.authenticated.read()) {
                        Some(c.tx.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };

        // A frame the person never sees costs nothing; a keystroke or a pointer
        // move held behind a pile of frames is felt at once. When the queue is
        // more than a few messages deep, let this frame go and keep the next
        // capture, instead of growing the backlog the input is waiting in.
        if pkt.t == "media.screen"
            && senders
                .iter()
                .any(|tx| tx.max_capacity().saturating_sub(tx.capacity()) > SCREEN_MAX_BACKLOG)
        {
            return;
        }

        for tx in senders {
            let _ = tx.send(pkt.clone()).await;
        }
    }

    /// Returns snapshot list of active connected clients.
    /// This install's stable id, the one other computers know it by.
    pub fn local_id(&self) -> &str {
        &self.local_id
    }

    /// The other computer's last `notif.policy`: true when it shows ours.
    pub fn set_notif_accept(&self, on: bool) {
        self.notif_accept.store(on, Ordering::Relaxed);
    }

    pub fn notif_accept(&self) -> bool {
        self.notif_accept.load(Ordering::Relaxed)
    }

    /// The other computer's last `audio.policy`: true when it plays our sound.
    pub fn set_audio_accept(&self, on: bool) {
        self.audio_accept.store(on, Ordering::Relaxed);
    }

    pub fn audio_accept(&self) -> bool {
        self.audio_accept.load(Ordering::Relaxed)
    }

    pub fn get_active_clients_info(&self) -> Vec<ClientInfo> {
        let guard = self.active_clients.read();
        guard
            .values()
            .map(|c| ClientInfo {
                id: c.id.clone(),
                peer_id: c.peer_id.read().clone(),
                peer_ip: c.peer_addr.ip().to_string(),
                authenticated: *c.authenticated.read(),
            })
            .collect()
    }

    /// Send to a specific peer in the mesh, stamped the way every other send is.
    ///
    /// The async sibling of `send_packet_to`: it delivers to the one device named, but the packet
    /// still carries `o`/`s`/`d` (and `h`), because a receiver that cannot tell who sent a packet
    /// — or whether it was addressed to it — drops it. Terminal and file-folder traffic comes
    /// through here, so leaving it unstamped meant those packets arrived anonymous.
    pub async fn send_to(&self, target_id: &str, mut pkt: WireMessage) {
        self.flush_motion();
        if pkt.o.is_none() {
            pkt.o = Some(self.local_id.clone());
            let mut s = self.seq.lock();
            *s += 1;
            pkt.s = Some(*s);
            if pkt.d.is_none() {
                pkt.d = Some(vec![target_id.to_string()]);
            }
            pkt.h = Some(0);
        }
        crate::mesh::strip_if_dormant(&mut pkt, self.keeps_mesh_stamps());
        let tx_opt = {
            let guard = self.active_clients.read();
            guard.get(target_id).map(|c| c.tx.clone()).or_else(|| {
                guard.values().find(|c| {
                    c.id == target_id
                        || c.peer_id.read().as_deref() == Some(target_id)
                        || c.peer_addr.ip().to_string() == target_id
                }).map(|c| c.tx.clone())
            })
        };

        if let Some(tx) = tx_opt {
            let _ = tx.send(pkt).await;
        }
    }

    /// Close one session and leave the others alone.
    ///
    /// With several devices connected, "disconnect" has to mean the device the person picked, not
    /// the whole desk. The device is matched by device id (what the page shows), by the id its
    /// `hello` gave, or by its address, so a row built from any of those closes the right link.
    ///
    /// The peer is told `bye` first, which is what makes it drop the session on its side too, and
    /// only then is the session forgotten here: a link that stayed half-open would keep pinging a
    /// device that believes it is gone. Returns false when nothing matched, so the caller can say so
    /// instead of pretending the click did something.
    pub fn disconnect_device(&self, device_id: &str) -> bool {
        self.flush_motion();
        let target = device_id.trim();
        if target.is_empty() {
            return false;
        }

        // Resolve what the mesh knows about it before touching either registry, so no lock is held
        // while another is taken.
        let known = {
            let s = self.state.inner.read();
            s.mesh
                .session(target)
                .map(|m| (m.address.clone(), m.id.clone()))
        };
        let known_address = known.as_ref().and_then(|(a, _)| a.clone());

        let sessions: Vec<(String, String, mpsc::Sender<WireMessage>)> = {
            let guard = self.active_clients.read();
            guard
                .iter()
                .filter(|(sid, c)| {
                    session_matches(
                        target,
                        sid,
                        c.peer_id.read().as_deref(),
                        &c.peer_addr,
                        known_address.as_deref(),
                    )
                })
                .map(|(sid, c)| {
                    (
                        sid.clone(),
                        c.peer_id.read().clone().unwrap_or_else(|| c.id.clone()),
                        c.tx.clone(),
                    )
                })
                .collect()
        };
        if sessions.is_empty() {
            log::info!("[Mesh] Nothing to disconnect for '{}'", target);
            return false;
        }

        let bye = WireMessage {
            t: "bye".to_string(),
            v: Some(1),
            id: Some(self.local_id.clone()),
            ..Default::default()
        };
        for (sid, _, tx) in &sessions {
            log::info!("[Mesh] Closing the session with {} ({})", target, sid);
            // The session's writer loop is still running: the message goes out before the session is
            // dropped from the registry, so the peer hears why its link ended. A full channel means
            // the writer is already failing, and removing the session closes it anyway.
            if tx.try_send(bye.clone()).is_err() {
                log::debug!("[Mesh] {} could not be told 'bye' (writer busy)", target);
            }
        }

        {
            let mut guard = self.active_clients.write();
            for (sid, _, _) in &sessions {
                guard.remove(sid);
            }
        }
        for (sid, peer, _) in &sessions {
            self.state.remove_client(peer);
            self.state.remove_client(sid);
        }
        self.state.remove_client(target);

        // The device that was driving (or being driven) has gone: nobody holds the pointer.
        {
            let mut s = self.state.inner.write();
            let was_partner = s.mesh.partner.as_deref() == Some(target)
                || sessions
                    .iter()
                    .any(|(_, peer, _)| s.mesh.partner.as_deref() == Some(peer.as_str()));
            if was_partner {
                s.mesh.clear_partner();
                s.input = "home".to_string();
                s.kvm_state.mode = "home".to_string();
            }
            s.mesh.refresh_active();
        }
        let snap = self.state.snapshot();
        let _ = self.app.emit("state-change", &snap);
        true
    }

    pub async fn disconnect(&self) {
        self.flush_motion();
        let bye = WireMessage {
            t: "bye".to_string(),
            v: Some(1),
            id: Some(self.local_id.clone()),
            ..Default::default()
        };
        self.send_packet(bye).await;

        {
            let mut guard = self.active_clients.write();
            guard.clear();
        }
        // One call clears the desk the same way every other teardown does; overriding the
        // individual fields here is how the four paths drifted apart.
        self.state.clear_clients();
        self.state.set_pairing(None);
        // An explicit Disconnect stays disconnected until the user connects again.
        self.state.inner.write().link.manual_off = true;
        let snap = self.state.snapshot();
        let _ = self.app.emit("state-change", &snap);
    }

    /// The phone's device id in the connected roster, or None when no phone is on the desk.
    ///
    /// The session itself does not carry an operating system: the roster does, because it is
    /// built from the `hello` that introduced the device (`network.rs`, `PeerInfo`). That is the
    /// one place that knows which peer is the phone, so it is the one asked.
    pub fn phone_peer_id(&self) -> Option<String> {
        self.state
            .inner
            .read()
            .clients
            .iter()
            .find(|c| c.os.eq_ignore_ascii_case("android"))
            .map(|c| c.id.clone())
    }
}

/// The phone's two file pipelines speak through the session, and this is the session end of it.
///
/// Every packet is **addressed** to the phone: `send_packet_sync` with no `d` broadcasts, and a
/// `file.chunk` of somebody's photo must never reach the other computer. A phone that is no
/// longer connected drops the packet with a warning rather than quietly writing it to the desk.
impl crate::phone::wire::PhoneWire for NetworkManager {
    fn send(&self, mut pkt: WireMessage) {
        if pkt.d.is_none() {
            match self.phone_peer_id() {
                Some(phone) => pkt.d = Some(vec![phone]),
                None => {
                    log::warn!(
                        "[File] {} dropped: no phone is connected to receive it",
                        pkt.t
                    );
                    return;
                }
            }
        }
        let sent = self.send_packet_sync(pkt.clone());
        if sent == 0 {
            // The queue was full or the session went: a chunk that is never written would leave
            // the receiver waiting for it forever, so the failure is said here.
            log::warn!("[File] {} was not queued for the phone", pkt.t);
        }
    }

    fn queued_bytes(&self) -> u64 {
        NetworkManager::queued_bytes(self)
    }

    fn has_phone(&self) -> bool {
        self.phone_peer_id().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_two_computer_desk_keeps_the_handover_fields_its_peer_can_read() {
        // `T079`, found on the desk: the Mac crossed into the Windows PC, the PC took the pointer
        // silently, and a second later the Mac logged `The other device did not answer; the pointer
        // is home again`. Nothing logged on the PC at all. Cause: `mesh_active` counts sessions
        // (`>= 2`), so the ordinary one-peer desk was "dormant" and the send path stripped the
        // take's `route`; the PC then had a legacy take it could not answer, and the Mac's take
        // timeout fired. Both computers were mesh-capable the whole time.
        assert!(
            wire_keeps_mesh_stamps(false, true),
            "one session, a peer that announced the mesh: the stamps must stay"
        );
        assert!(wire_keeps_mesh_stamps(true, false), "two screens are never stripped");
        assert!(wire_keeps_mesh_stamps(true, true));
        assert!(
            !wire_keeps_mesh_stamps(false, false),
            "a device that never announced the mesh is still sent the older wire"
        );
    }

    #[test]
    fn a_hello_that_failed_its_token_is_never_answered() {        // `T077`, found on the Windows PC while redeploying: its pairing file was unreadable
        // (`T076`), so every `hello` failed the token check — and it answered each one with a
        // `welcome` anyway. A `welcome` carries no token, and the dialling side trusts it because
        // it pinned the certificate at that address, so the Mac logged `Session with vasanth
        // (win) added; 1 device(s) connected` while the PC logged `0` sessions and dropped 892
        // packets. One side of the desk said connected; nothing crossed.
        assert_eq!(handshake("hello", false), Handshake::Refuse);
        assert_eq!(handshake("welcome", false), Handshake::Refuse);

        // Proved: a `hello` earns our `welcome`; a `welcome` needs no answer, it is the answer.
        assert_eq!(
            handshake("hello", true),
            Handshake::Accept {
                answer_welcome: true
            }
        );
        assert_eq!(
            handshake("welcome", true),
            Handshake::Accept {
                answer_welcome: false
            }
        );
    }

    #[test]
    fn only_the_handshake_is_allowed_before_auth() {
        // §3.1: a raw socket that sends `kvm.layout`, `kvm.home`, `kvm.next` (or anything else that
        // moves a pointer, changes a setting or reports a file) must be refused until it has proved
        // it is paired. The receive loop is default-deny; this pins the two exemptions to the
        // handshake, so adding a control packet here is a test failure rather than a quiet hole.
        assert!(auth_exempt("hello"));
        assert!(auth_exempt("welcome"));

        // The packet class the review found reaching an authenticated handler's code path, plus the
        // rest of the control plane: none of them may be exempt.
        for t in [
            "kvm.layout",
            "kvm.home",
            "kvm.next",
            "kvm.take",
            "kvm.accept",
            "kvm.refuse",
            "kvm.release",
            "kvm.lock",
            "k.mm",
            "k.md",
            "k.mu",
            "k.wh",
            "k.kd",
            "k.ku",
            "remote.mm",
            "remote.kd",
            "clip",
            "clip.request",
            "clip.image",
            "clip.image.part",
            "files.offer",
            "files.folder",
            "files.batch",
            "screen.state",
            "screen.ctl",
            "media.audio",
            "media.screen",
            "terminal.key",
            "terminal.ok",
            "notif",
            "mesh.roster",
            "pair",
        ] {
            assert!(!auth_exempt(t), "{t} must not be sent before the handshake");
        }

        // Anything unknown is denied too: the arm that uses this is `!auth_exempt(..) && !authed`.
        assert!(!auth_exempt("something.invented.later"));
        assert!(!auth_exempt(""));
    }

    #[test]
    fn a_welcome_is_taken_only_as_the_device_we_dialled() {
        assert!(welcome_identity(Some("vasanth"), "vasanth"));
        assert!(welcome_identity(Some("VASANTH"), "vasanth"), "ids are compared without case");
        assert!(welcome_identity(Some("  vasanth "), "vasanth"), "a padded name is still the name");
        assert!(welcome_identity(None, "vasanth"), "a nameless welcome is taken at its address");
        assert!(welcome_identity(Some(""), "vasanth"), "so is an empty one");
        assert!(!welcome_identity(Some("someone-else"), "vasanth"), "a different name is not it");
    }

    #[test]
    fn a_pairing_prompt_keeps_a_quiet_peer_alive_until_it_is_answered() {
        // The person is comparing two six-digit codes across the room; the socket has nothing to
        // say meanwhile. Timing it out dropped the session under the Allow click.
        assert!(pairing_prompt_open(Some("request")), "waiting for Allow");
        assert!(pairing_prompt_open(Some("waiting")), "waiting for the other screen");
        assert!(!pairing_prompt_open(None), "no pairing: the ordinary rule applies");
        assert!(!pairing_prompt_open(Some("failed")), "a failed pairing is not a person");
    }

    #[test]
    fn motion_coalescer_sums_then_takes() {
        let mut m = MotionCoalescer::new();
        m.add(3.0, -1.0);
        m.add(2.0, 4.0);
        assert!(m.pending());
        assert_eq!(m.take(), (5.0, 3.0));
        assert!(!m.pending());
        assert_eq!(m.take(), (0.0, 0.0));
    }

    #[test]
    fn motion_coalescer_below_epsilon_is_not_pending() {
        let mut m = MotionCoalescer::new();
        m.add(0.0001, -0.0001);
        assert!(!m.pending());
    }

    #[test]
    fn test_wire_message_roundtrip() {
        let original = WireMessage {
            t: "k.mm".to_string(),
            v: Some(1),
            dx: Some(12.5),
            dy: Some(-4.2),
            ..WireMessage::new("k.mm")
        };
        let serialized = serde_json::to_string(&original).expect("serialize wire message");
        let parsed: WireMessage = serde_json::from_str(&serialized).expect("deserialize wire message");
        assert_eq!(parsed.t, "k.mm");
        assert_eq!(parsed.dx, Some(12.5));
        assert_eq!(parsed.dy, Some(-4.2));
    }

    #[test]
    fn test_motion_coalescer_accumulation() {
        let mut coalescer = MotionCoalescer::new();
        assert!(!coalescer.pending());
        coalescer.add(1.5, 2.0);
        coalescer.add(0.5, -1.0);
        assert!(coalescer.pending());
        let (dx, dy) = coalescer.take();
        assert_eq!(dx, 2.0);
        assert_eq!(dy, 1.0);
        assert!(!coalescer.pending());
    }

    #[test]
    fn test_heartbeat_tracker_freshness() {
        let mut tracker = HeartbeatTracker::new();
        assert!(!tracker.is_stale());
        tracker.record_ping();
        assert!(!tracker.is_stale());
    }

    #[test]
    fn test_discovery_probe_message_format() {
        let probe = WireMessage {
            t: "probe".to_string(),
            v: Some(1),
            id: Some("test-peer".to_string()),
            name: Some("Test Peer".to_string()),
            os: Some("macos".to_string()),
            port: Some(47800),
            role: Some("host".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&probe).expect("serialize probe");
        let parsed: WireMessage = serde_json::from_str(&json).expect("deserialize probe");
        assert_eq!(parsed.t, "probe");
        assert_eq!(parsed.id.as_deref(), Some("test-peer"));
        assert_eq!(parsed.port, Some(47800));
    }

    #[test]
    fn test_sas_code_generation_node_parity() {
        let code = sas_code("", "0123456789abcdef0123456789abcdef", "fedcba9876543210fedcba9876543210");
        assert_eq!(code, "286217");
        assert_eq!(code.len(), 6);
    }

    #[test]
    fn test_pair_code_is_the_same_on_both_computers() {
        let host_fp = "aa".repeat(32);
        let guest_nonce = "01".repeat(32);
        let host_nonce = "02".repeat(32);

        let code = pair_code(&host_fp, &guest_nonce, &host_nonce);
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|c| c.is_ascii_digit()));
        // Both roles feed these three values: the host its own certificate, the guest the one
        // it saw on the wire. Nothing in between them, so the same certificate and the same code.
        assert_eq!(code, sas_code(&host_fp, &guest_nonce, &host_nonce));

        // Any other certificate — a middlebox's, or the guest's own (which the host used to
        // hash) — gives different digits, and the two windows would disagree.
        assert_ne!(code, pair_code(&"cc".repeat(32), &guest_nonce, &host_nonce));
        assert_ne!(code, pair_code(&"bb".repeat(32), &guest_nonce, &host_nonce));
        // Nor is it the host's nonce in the guest's place, or the other way round.
        assert_ne!(code, pair_code(&host_fp, &host_nonce, &guest_nonce));
    }

    #[test]
    fn test_commit_of_verification() {
        let nonce = "0123456789abcdef0123456789abcdef";
        let commit = commit_of(nonce);
        assert!(!commit.is_empty());
        assert_eq!(commit_of(nonce), commit);
    }

    #[test]
    fn test_sas_code_with_token_and_deterministic_order() {
        let code1 = sas_code("secret123", "nonce_a_1234567890", "nonce_b_0987654321");
        assert_eq!(code1.len(), 6);
        assert!(code1.chars().all(|c| c.is_ascii_digit()));

        // Nonce ordering is strictly deterministic
        let code2 = sas_code("secret123", "nonce_a_1234567890", "nonce_b_0987654321");
        assert_eq!(code1, code2);
    }

    #[test]
    fn test_wire_message_layout_and_kvm_types() {
        let layout_pkt = WireMessage {
            t: "kvm.layout".to_string(),
            v: Some(1),
            side: Some("right".to_string()),
            pc_side: Some("left".to_string()),
            ..Default::default()
        };
        let s = serde_json::to_string(&layout_pkt).expect("serialize layout");
        assert!(s.contains("\"t\":\"kvm.layout\""));
        assert!(s.contains("\"side\":\"right\""));
        assert!(s.contains("\"pcSide\":\"left\""));

        let take_pkt = WireMessage {
            t: "kvm.take".to_string(),
            v: Some(1),
            ..Default::default()
        };
        let s_take = serde_json::to_string(&take_pkt).expect("serialize take");
        let parsed_take: WireMessage = serde_json::from_str(&s_take).expect("deserialize take");
        assert_eq!(parsed_take.t, "kvm.take");

        let home_pkt = WireMessage {
            t: "kvm.home".to_string(),
            v: Some(1),
            ..Default::default()
        };
        let s_home = serde_json::to_string(&home_pkt).expect("serialize home");
        let parsed_home: WireMessage = serde_json::from_str(&s_home).expect("deserialize home");
        assert_eq!(parsed_home.t, "kvm.home");
    }

    /// The packet a crossing sends, and nothing else.
    ///
    /// With one device connected the mesh must not change the wire (`contracts/wire.md`, rule 2),
    /// so this is the fixture the dormancy gate is checked against. It is also the whole weight
    /// argument: before `skip_serializing_if` every `kvm.move` carried ~90 `"field":null` pairs —
    /// hundreds of bytes per pointer sample — and that, not the mesh, was the wire's real cost.
    const GOLDEN_TAKE: &str = r#"{"t":"kvm.take","v":1,"edgeAt":0.4213}"#;

    #[test]
    fn test_one_session_wire_is_unchanged_by_the_mesh() {
        // What a crossing sends: the fields the previous release set, and nothing else.
        let mut take = WireMessage {
            t: "kvm.take".to_string(),
            v: Some(1),
            edge_at: Some(0.4213),
            ..Default::default()
        };
        // A producer that forgot to gate its fields must still not change the wire while one
        // device is connected: the send path strips them.
        take.route = Some(7);
        take.to = Some("laptop".to_string());
        take.mouse = Some(true);
        take.keyboard = Some(true);
        take.via = Some("phone".to_string());
        take.reckon = Some(3);
        take.why = Some("busy".to_string());

        crate::mesh::strip_if_dormant(&mut take, crate::mesh::mesh_active(1));
        let json = serde_json::to_string(&take).expect("serialize take");
        assert_eq!(
            json, GOLDEN_TAKE,
            "with one device connected the wire must be exactly what it was before the mesh"
        );

        // Stronger than a golden string: no key beyond these three may be on the wire, so a
        // field added later without `skip_serializing_if` fails here instead of silently
        // costing bytes on every packet.
        let wire: serde_json::Value = serde_json::from_str(&json).unwrap();
        let keys: Vec<&str> = wire.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, ["edgeAt", "t", "v"]);
    }

    #[test]
    fn test_mesh_fields_are_optional_and_absent_when_unset() {
        let take = WireMessage {
            t: "kvm.take".to_string(),
            v: Some(1),
            ..Default::default()
        };
        let json = serde_json::to_string(&take).expect("serialize take");
        for key in ["route", "to", "mouse", "keyboard", "via", "reckon", "why"] {
            assert!(
                !json.contains(&format!("\"{}\":", key)),
                "{} must not be on the wire when it is unset",
                key
            );
        }
    }

    #[test]
    fn test_mesh_fields_round_trip_when_active() {
        let take = WireMessage {
            t: "kvm.take".to_string(),
            v: Some(1),
            route: Some(7),
            side: Some("right".to_string()),
            edge_at: Some(0.42),
            mouse: Some(true),
            keyboard: Some(false),
            via: Some("phone-1".to_string()),
            reckon: Some(12),
            why: Some("busy".to_string()),
            to: Some("laptop".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&take).expect("serialize take");
        let back: WireMessage = serde_json::from_str(&json).expect("deserialize take");
        assert_eq!(back.route, Some(7));
        assert_eq!(back.side.as_deref(), Some("right"));
        assert_eq!(back.edge_at, Some(0.42));
        assert_eq!(back.mouse, Some(true));
        assert_eq!(back.keyboard, Some(false));
        assert_eq!(back.via.as_deref(), Some("phone-1"));
        assert_eq!(back.reckon, Some(12));
        assert_eq!(back.why.as_deref(), Some("busy"));
        assert_eq!(back.to.as_deref(), Some("laptop"));
    }

    #[test]
    fn an_oversized_message_is_refused_before_it_is_parsed() {
        // `MAX_PAYLOAD` was declared in protocol.js, Proto.kt and protocol.rs and enforced by
        // none of them: a peer could send one message of any size and this side would allocate
        // and parse it. The limit is the same number in all three files (`constants_agree`).
        let peer: std::net::SocketAddr = "192.168.4.9:47800".parse().unwrap();
        assert!(payload_fits(crate::protocol::MAX_PAYLOAD, "text", &peer));
        assert!(!payload_fits(crate::protocol::MAX_PAYLOAD + 1, "text", &peer));
        assert!(!payload_fits(crate::protocol::MAX_PAYLOAD * 2, "binary", &peer));
    }

    #[test]
    fn test_unknown_keys_are_ignored() {
        // A newer app may add fields this build does not know. They must be ignored, never
        // rejected, or one device with a newer version breaks the whole mesh.
        let json = r#"{"t":"kvm.take","v":1,"route":7,"edgeAt":0.5,
            "somethingFromTheFuture":{"nested":[1,2,3]},"anotherOne":"x"}"#;
        let pkt: WireMessage = serde_json::from_str(json).expect("unknown keys are ignored");
        assert_eq!(pkt.t, "kvm.take");
        assert_eq!(pkt.route, Some(7));
        assert_eq!(pkt.edge_at, Some(0.5));
    }

    #[test]
    fn test_a_handover_addressed_to_another_device_is_ignored() {
        // The defect this closes: with three devices, `kvm.take` used to be accepted by every peer
        // with "be driven" on, because the receiver never looked at `d`.
        let take = WireMessage {
            t: "kvm.take".to_string(),
            v: Some(1),
            route: Some(7),
            d: Some(vec!["laptop".to_string()]),
            ..Default::default()
        };
        assert!(is_single_target(&take.t), "a handover is single-target");
        assert!(
            !addressed_to_local(&take, "desktop", &["192.168.4.10".to_string()]),
            "a device the handover is not for must ignore it"
        );
        assert!(
            addressed_to_local(&take, "laptop", &[]),
            "the device it names must act on it"
        );

        // Input moves are single-target too, for the same reason.
        for t in ["k.mm", "k.md", "k.mu", "k.wh", "k.kd", "k.ku", "kvm.accept", "kvm.next"] {
            assert!(is_single_target(t), "{} must be single-target", t);
        }
        // Pooled messages are not: their `d` is the origin's link list for dedupe and relay.
        for t in ["clip", "clip.image", "mesh.roster", "hello", "welcome"] {
            assert!(!is_single_target(t), "{} must not be address-filtered", t);
        }
    }

    #[test]
    fn disconnecting_one_device_finds_exactly_that_session() {
        // The page lists device ids; the connection registry keys sessions by address. A click has
        // to find the session from either, and must never close a different device's link.
        let addr: SocketAddr = "192.168.4.11:47800".parse().expect("parse address");

        // The device id the peer gave in its hello — what the Multi-device page shows.
        assert!(session_matches("desktop", "192.168.4.11:47800", Some("desktop"), &addr, None));
        // The session id, which is the address:port.
        assert!(session_matches("192.168.4.11:47800", "192.168.4.11:47800", Some("desktop"), &addr, None));
        // The bare address, which older state carries.
        assert!(session_matches("192.168.4.11", "192.168.4.11:47800", Some("desktop"), &addr, None));
        // A peer that has not said who it is yet, matched through the mesh's stored address.
        assert!(session_matches("desktop", "192.168.4.11:47800", None, &addr, Some("192.168.4.11")));

        // Another device, an address that is only a prefix of this one, and an empty click.
        assert!(!session_matches("laptop", "192.168.4.11:47800", Some("desktop"), &addr, None));
        assert!(!session_matches("192.168.4.1", "192.168.4.11:47800", Some("desktop"), &addr, None));
        assert!(!session_matches("", "192.168.4.11:47800", Some("desktop"), &addr, None));
    }

    #[test]
    fn the_per_device_disconnect_reaches_the_app() {
        // A button on the page is only real if the command is registered: an unregistered command
        // fails at the moment a person presses it, which is the worst time to find out.
        assert!(
            include_str!("main.rs").contains("commands::disconnect_device"),
            "disconnect_device must be registered in the invoke handler"
        );
        assert!(
            include_str!("../../ui/shared/tauri-bridge.js").contains("disconnect_device"),
            "the UI must be able to call it"
        );
    }

    #[test]
    fn test_addressing_accepts_the_legacy_socket_spelling() {
        let addrs = vec!["192.168.4.10".to_string()];
        // A sender before the mesh filled `d` with session ids: "<ip>:<port>".
        let legacy = WireMessage {
            t: "k.mm".to_string(),
            d: Some(vec!["192.168.4.10:47800".to_string()]),
            ..Default::default()
        };
        assert!(addressed_to_local(&legacy, "desktop", &addrs));
        assert!(!addressed_to_local(&legacy, "desktop", &["10.0.0.1".to_string()]));

        // No destination at all is still "everyone", as before.
        let broadcast = WireMessage {
            t: "k.mm".to_string(),
            ..Default::default()
        };
        assert!(addressed_to_local(&broadcast, "desktop", &addrs));
        let empty = WireMessage {
            t: "k.mm".to_string(),
            d: Some(Vec::new()),
            ..Default::default()
        };
        assert!(addressed_to_local(&empty, "desktop", &addrs));

        // The id is compared without case, because device ids are host names.
        let by_id = WireMessage {
            t: "k.mm".to_string(),
            d: Some(vec!["Bensons-Mac".to_string()]),
            ..Default::default()
        };
        assert!(addressed_to_local(&by_id, "bensons-mac", &[]));
    }

    #[test]
    fn test_mesh_take_without_new_fields_is_a_plain_crossing() {
        // An older sender knows none of the mesh fields: the defaults must mean today's behaviour.
        let json = r#"{"t":"kvm.take","v":1,"edgeAt":0.25}"#;
        let pkt: WireMessage = serde_json::from_str(json).expect("deserialize legacy take");
        assert_eq!(pkt.route, None, "a route-less take behaves as the oldest route");
        assert_eq!(pkt.mouse, None, "mouse defaults to wanted");
        assert_eq!(pkt.keyboard, None, "keyboard defaults to wanted");
        assert_eq!(pkt.to, None);
        assert_eq!(pkt.via, None);
        assert_eq!(pkt.edge_at, Some(0.25));
    }

    #[test]
    fn test_wire_message_window_handoff_lifecycle() {
        let offer = WireMessage {
            t: "window.handoff.offer".to_string(),
            v: Some(1),
            id: Some("win_123".to_string()),
            name: Some("Calculator".to_string()),
            w: Some(800),
            height: Some(600),
            ..Default::default()
        };
        let s_offer = serde_json::to_string(&offer).expect("serialize offer");
        let parsed_offer: WireMessage = serde_json::from_str(&s_offer).expect("deserialize offer");
        assert_eq!(parsed_offer.t, "window.handoff.offer");
        assert_eq!(parsed_offer.id.as_deref(), Some("win_123"));
        assert_eq!(parsed_offer.w, Some(800));
        assert_eq!(parsed_offer.height, Some(600));

        let ret = WireMessage {
            t: "window.handoff.return".to_string(),
            v: Some(1),
            id: Some("win_123".to_string()),
            ..Default::default()
        };
        let s_ret = serde_json::to_string(&ret).expect("serialize return");
        let parsed_ret: WireMessage = serde_json::from_str(&s_ret).expect("deserialize return");
        assert_eq!(parsed_ret.t, "window.handoff.return");
        assert_eq!(parsed_ret.id.as_deref(), Some("win_123"));
    }

    #[test]
    fn test_motion_coalescer_high_frequency_bursts() {
        let mut coalescer = MotionCoalescer::new();
        for _ in 0..100 {
            coalescer.add(0.25, -0.5);
        }
        assert!(coalescer.pending());
        let (dx, dy) = coalescer.take();
        assert!((dx - 25.0).abs() < 1e-6);
        assert!((dy - (-50.0)).abs() < 1e-6);
        assert!(!coalescer.pending());
    }

    #[test]
    fn test_multidevice_mesh_wire_packet_hops_and_relaying() {
        // Mock multi-device mesh: Device A -> Device B -> Device C
        let msg = WireMessage {
            t: "clipboard.share".to_string(),
            v: Some(1),
            o: Some("device_A".to_string()),
            s: Some(101),
            d: Some(vec!["device_B".to_string()]),
            h: Some(0), // Hop count starts at 0
            text: Some("hello multi-device mesh".to_string()),
            ..Default::default()
        };

        // Serialize across wire A -> B
        let wire_a_to_b = serde_json::to_string(&msg).expect("serialize A to B");
        let mut msg_at_b: WireMessage = serde_json::from_str(&wire_a_to_b).expect("deserialize at B");

        assert_eq!(msg_at_b.o.as_deref(), Some("device_A"));
        assert_eq!(msg_at_b.h, Some(0));

        // Device B relays to Device C: increment hop count
        let hops = msg_at_b.h.unwrap_or(0);
        const MAX_HOPS: u32 = 4;
        assert!(hops < MAX_HOPS);
        msg_at_b.h = Some(hops + 1);

        // Serialize across wire B -> C
        let wire_b_to_c = serde_json::to_string(&msg_at_b).expect("serialize B to C");
        let msg_at_c: WireMessage = serde_json::from_str(&wire_b_to_c).expect("deserialize at C");

        assert_eq!(msg_at_c.o.as_deref(), Some("device_A"));
        assert_eq!(msg_at_c.h, Some(1));
        assert_eq!(msg_at_c.text.as_deref(), Some("hello multi-device mesh"));
    }

    #[test]
    fn layout_sync_puts_each_screen_on_its_own_side() {
        use crate::commands::opposite_direction;
        // Each computer sends the side it sits on; the other flips it once, so the two
        // screens meet at the edge they share and never end up on the same side.
        for ours in ["left", "right", "top", "bottom"] {
            let theirs = opposite_direction(ours);
            assert_ne!(theirs, ours, "{ours} must not put both screens on one side");
            assert_eq!(opposite_direction(theirs), ours);
        }
        assert_eq!(opposite_direction("left"), "right");
        assert_eq!(opposite_direction("top"), "bottom");
    }

    #[test]
    fn layout_converges_when_both_sides_claim_the_same_edge() {
        // Already consistent: the other computer is on our right, so we are on its
        // left. Nothing changes however the ids compare.
        assert_eq!(layout_side_to_adopt("aaa", "zzz", "left", "right"), None);
        assert_eq!(layout_side_to_adopt("zzz", "aaa", "left", "right"), None);

        // Both computers claim "left" (a fresh launch). The smaller id keeps its
        // choice; the larger id turns round, so the pair stops swapping.
        assert_eq!(layout_side_to_adopt("aaa", "zzz", "left", "left"), None);
        assert_eq!(layout_side_to_adopt("zzz", "aaa", "left", "left"), Some("right"));
        // Same rule from the other side of the pair.
        assert_eq!(layout_side_to_adopt("aaa", "zzz", "right", "right"), None);
        assert_eq!(layout_side_to_adopt("zzz", "aaa", "right", "right"), Some("left"));

        // A real rearrangement (the other computer moved above us) is always followed.
        assert_eq!(layout_side_to_adopt("aaa", "zzz", "left", "top"), Some("bottom"));
        assert_eq!(layout_side_to_adopt("zzz", "aaa", "left", "top"), Some("bottom"));

        // An unknown peer id still lets the claim through.
        assert_eq!(layout_side_to_adopt("aaa", "", "right", "right"), Some("left"));
    }

    #[test]
    fn a_claimed_answer_is_still_forwarded_to_the_page() {
        // Two receivers, one answer: the mount's Rust waiter and the page. Claiming it for the
        // waiter must not stop the page being sent it — the page asked for a listing too, and a
        // page stuck on "Loading…" while the drive worked is exactly the split this forbids.
        let mut answer = WireMessage {
            t: "fs.list".to_string(),
            path: Some("DCIM".to_string()),
            ..Default::default()
        };
        answer.items = Some(serde_json::json!([{ "name": "Camera", "dir": true }]));
        let claims = std::cell::Cell::new(0);
        let mut emitted: Option<serde_json::Value> = None;
        route_hub_answer(
            &answer,
            |p| {
                claims.set(claims.get() + 1);
                assert_eq!(p.t, "fs.list");
                true
            },
            |v| emitted = Some(v),
        );
        assert_eq!(claims.get(), 1, "the broker looked at it");
        let value = emitted.expect("and the page is still sent the answer");
        assert_eq!(value["path"], "DCIM");
        assert_eq!(value["items"][0]["name"], "Camera");
    }

    #[test]
    fn a_fs_do_answer_carries_the_ref_it_answers() {
        // The broker keys a folder action on `ref` (`phone/broker.rs`): two deletes in the same
        // folder share a path, so the path cannot tell their answers apart.
        let pkt: WireMessage = serde_json::from_value(serde_json::json!({
            "t": "fs.done", "ref": "fs7", "ok": false, "error": "Read-only", "path": "DCIM"
        }))
        .expect("a folder action answer parses");
        assert_eq!(pkt.ref_.as_deref(), Some("fs7"));
        assert_eq!(pkt.path.as_deref(), Some("DCIM"));
        let again: WireMessage =
            serde_json::from_value(serde_json::to_value(&pkt).unwrap()).expect("round trip");
        assert_eq!(again.ref_.as_deref(), Some("fs7"), "the key survives a round trip");
    }

    #[test]
    fn pull_is_answered_failed_rather_than_ignored() {
        // The phone asks for fast files; this build has none. A refusal that names the file is
        // what makes `Files.kt` fall back to `file.offer` instead of waiting forever.
        assert_eq!(file_route("file.pull"), FileRoute::Pull);
        let ask = WireMessage {
            t: "file.pull".to_string(),
            id: Some("f1".to_string()),
            ..Default::default()
        };
        let answer = file_pull_refusal(&ask);
        assert_eq!(answer.t, "file.pull", "the answer names the same family");
        assert_eq!(answer.id.as_deref(), Some("f1"), "and the same file");
        assert_eq!(answer.failed, Some(true));
        let json = serde_json::to_string(&answer).expect("it serializes");
        assert!(json.contains("\"failed\":true"), "{}", json);
    }

    #[test]
    fn a_phone_file_packet_needs_an_authenticated_session() {
        // The file family is answered before the default-deny arm, which is where every other
        // packet type checks its pairing token. A host that never paired could therefore offer
        // bytes and have them written into the received folder.
        assert!(!phone_file_allowed(false));
        assert!(phone_file_allowed(true));
        for t in [
            "file.offer",
            "file.chunk",
            "file.end",
            "file.accept",
            "file.refuse",
            "file.done",
            "file.cancel",
            "file.pull",
        ] {
            assert_ne!(
                file_route(t),
                FileRoute::No,
                "{} is a packet the gate has to cover",
                t
            );
        }
        assert_eq!(
            file_route("files.batch"),
            FileRoute::No,
            "the computer family is gated by the arm below, not here"
        );
    }

    #[test]
    fn a_wire_identifier_cannot_leave_the_temp_directory() {
        // These two arrive in `files.batch`/`files.chunk` and name a temporary file. A separator,
        // a parent segment or a drive letter must not survive into the path. A dot does not
        // survive either: the id is not a file name, and the landed name is decided by
        // `phone::filein::safe_name`.
        for (raw, want) in [
            ("../../etc/passwd", "______etc_passwd"),
            ("C:\\Windows\\evil", "C__Windows_evil"),
            ("batch_01", "batch_01"),
            ("file-2_photo.jpg", "file-2_photo_jpg"),
            ("", "x"),
        ] {
            let got = safe_file_token(raw);
            assert_eq!(got, want, "{:?} → {}", raw, got);
            assert!(
                !got.contains('/') && !got.contains('\\') && !got.starts_with('.'),
                "{:?} became {:?}, which is still a path",
                raw,
                got
            );
        }
        // The path itself stays under the temp directory for every input.
        let dir = crate::transport::transfer::default_temp_dir();
        for raw in ["../../x", "..", "/etc/passwd", "a/../../b"] {
            let p = transfer_part_path(raw, raw);
            assert!(
                p.starts_with(&dir),
                "{:?} produced {:?}, outside {:?}",
                raw,
                p,
                dir
            );
            assert_eq!(p.parent(), Some(dir.as_path()), "{:?} escaped a level", raw);
        }
    }

    #[test]
    fn a_chunk_must_fit_the_file_and_leave_no_gap() {
        // offset, len, already written, declared total
        assert!(chunk_fits(0, 100, 0, 100), "the first chunk");
        assert!(chunk_fits(100, 100, 100, 200), "the next one");
        assert!(chunk_fits(0, 100, 100, 200), "a re-send of written bytes");
        assert!(!chunk_fits(0, 101, 0, 100), "past the declared size");
        assert!(!chunk_fits(200, 10, 100, 400), "a gap the reader would see as zeros");
        assert!(!chunk_fits(50, 100, 100, 400), "a range that straddles written bytes");
        assert!(!chunk_fits(u64::MAX, 2, 0, u64::MAX), "an overflowing end");
    }

    #[test]
    fn an_unknown_type_is_logged_by_name() {        // SC-006: a packet with no arm is diagnosable from the log alone — the name in the
        // sentence is the whole point, and a family that reached `_ =>` silently is T089.
        assert_eq!(file_route("file.whatever"), FileRoute::No);
        assert_eq!(
            unhandled_packet_line("file.whatever"),
            "[Wire] file.whatever was not handled"
        );
        // Every type the phone's family defines reaches a pipeline, so none of them can log this.
        for t in [
            "file.offer",
            "file.chunk",
            "file.end",
            "file.accept",
            "file.refuse",
            "file.done",
            "file.cancel",
            "file.pull",
        ] {
            assert_ne!(file_route(t), FileRoute::No, "{} has no pipeline", t);
        }
        // And the computer's own `files.*` family is not rerouted into the phone's (they share
        // the `files.done` name, and that is the one that got mixed up before).
        for t in ["files.batch", "files.chunk", "files.done", "files.cancel", "files.ack"] {
            assert_eq!(
                file_route(t),
                FileRoute::No,
                "{} belongs to the computer family",
                t
            );
        }
    }

    #[test]
    fn two_sessions_to_one_peer_use_one_of_them() {
        // Receivers are kept alive for as long as the sessions exist.
        let mut held: Vec<mpsc::Receiver<WireMessage>> = Vec::new();
        fn session(
            id: &str,
            peer: Option<&str>,
            outbound: bool,
            held: &mut Vec<mpsc::Receiver<WireMessage>>,
        ) -> ActiveClientSession {
            let (tx, rx) = mpsc::channel::<WireMessage>(4);
            held.push(rx);
            ActiveClientSession {
                id: id.to_string(),
                peer_id: Arc::new(RwLock::new(peer.map(|p| p.to_string()))),
                peer_addr: "192.168.4.9:47800".parse().unwrap(),
                tx,
                authenticated: Arc::new(RwLock::new(true)),
                outbound,
            }
        }

        // Both computers dialled at the same moment: one session each way.
        let mut clients = HashMap::new();
        clients.insert("inbound".to_string(), session("192.168.4.9:50123", Some("peer"), false, &mut held));
        clients.insert("outbound".to_string(), session("192.168.4.9:47800", Some("peer"), true, &mut held));

        // The computer with the smaller id dials, so it keeps its outbound session.
        let ours = preferred_session_ids("aaa", &clients);
        assert_eq!(ours.len(), 1);
        assert!(ours.contains("192.168.4.9:47800"));

        // The other computer keeps its inbound session, which is the same connection.
        let theirs = preferred_session_ids("zzz", &clients);
        assert_eq!(theirs.len(), 1);
        assert!(theirs.contains("192.168.4.9:50123"));

        // A single session is always used, whatever the ids.
        let mut one = HashMap::new();
        one.insert("only".to_string(), session("192.168.4.9:50123", Some("peer"), false, &mut held));
        assert!(preferred_session_ids("aaa", &one).contains("192.168.4.9:50123"));

        // Sessions that have not introduced themselves are left alone.
        let mut unknown = HashMap::new();
        unknown.insert("fresh".to_string(), session("192.168.4.8:50001", None, false, &mut held));
        assert!(preferred_session_ids("aaa", &unknown).contains("192.168.4.8:50001"));
    }

    #[test]
    fn test_active_session_auth_gate_and_pairing_token() {
        let auth_flag = Arc::new(RwLock::new(false));
        let (tx, _rx) = mpsc::channel::<WireMessage>(10);
        let session = ActiveClientSession {
            id: "192.168.4.15:47800".to_string(),
            peer_id: Arc::new(RwLock::new(Some("unpaired_guest".to_string()))),
            peer_addr: "192.168.4.15:47800".parse().unwrap(),
            tx,
            authenticated: Arc::clone(&auth_flag),
            outbound: false,
        };

        // 1. Session begins unauthenticated
        assert!(!*session.authenticated.read());

        // 2. Generate cryptographically random pairing token
        let token = random_hex(16);
        assert_eq!(token.len(), 32);

        // 3. Simulate successful handshake authentication
        *session.authenticated.write() = true;
        assert!(*session.authenticated.read());
    }

    #[test]
    fn test_resolve_file_dest_exact_rules_and_matching() {
        let clients = vec![
            ClientInfo::new("192.168.1.101:47800", Some("peer_alpha".into()), "192.168.1.101", true),
            ClientInfo::new("192.168.1.102:47800", Some("peer_beta".into()), "192.168.1.102", true),
            ClientInfo::new("192.168.1.103:47800", Some("peer_gamma".into()), "192.168.1.103", false),
        ];

        // 1. Match by client id -> yields peer's stable id
        let res_id = resolve_file_dest(Some("192.168.1.101:47800"), &clients);
        assert_eq!(res_id, Ok(vec!["peer_alpha".to_string()]));

        // 2. Match by peer_id -> yields peer's stable id
        let res_peer = resolve_file_dest(Some("peer_beta"), &clients);
        assert_eq!(res_peer, Ok(vec!["peer_beta".to_string()]));

        // 3. Match by IP -> yields peer's stable id
        let res_ip = resolve_file_dest(Some("192.168.1.101"), &clients);
        assert_eq!(res_ip, Ok(vec!["peer_alpha".to_string()]));

        // 4. Unknown target -> Err
        let res_unknown = resolve_file_dest(Some("non_existent_peer"), &clients);
        assert_eq!(res_unknown, Err("target peer 'non_existent_peer' is not connected".to_string()));

        // 5. Explicit target matching unauthenticated client -> Err
        let res_unauth = resolve_file_dest(Some("peer_gamma"), &clients);
        assert_eq!(
            res_unauth,
            Err("target peer 'peer_gamma' is not authenticated".to_string())
        );

        // 6. Matched client with no identified peer_id -> explicit Err
        let unidentified = vec![
            ClientInfo::new("192.168.1.104:47800", None, "192.168.1.104", true),
        ];
        assert_eq!(
            resolve_file_dest(Some("192.168.1.104"), &unidentified),
            Err("target peer '192.168.1.104' has not identified itself yet".to_string())
        );

        // 7. None + single authenticated client -> use it
        let single_auth = vec![
            ClientInfo::new("192.168.1.102:47800", Some("peer_beta".into()), "192.168.1.102", true),
        ];
        assert_eq!(resolve_file_dest(None, &single_auth), Ok(vec!["peer_beta".to_string()]));

        // 8. None + single unauthenticated client -> Err("no peers connected")
        let single_unauth = vec![
            ClientInfo::new("192.168.1.103:47800", Some("peer_gamma".into()), "192.168.1.103", false),
        ];
        assert_eq!(
            resolve_file_dest(None, &single_unauth),
            Err("no peers connected".to_string())
        );

        // 9. None + zero clients -> distinct Err("no peers connected")
        assert_eq!(
            resolve_file_dest(None, &[]),
            Err("no peers connected".to_string())
        );

        // 10. None + multiple authenticated clients -> Err
        assert_eq!(
            resolve_file_dest(None, &clients),
            Err("send_files requires a target peer (multiple peers connected)".to_string())
        );

        // 11. None + two sessions with the same computer (both dialled at once) ->
        //     still one destination, not "multiple peers connected".
        let two_sessions_one_peer = vec![
            ClientInfo::new("192.168.1.102:47800", Some("peer_beta".into()), "192.168.1.102", true),
            ClientInfo::new("192.168.1.102:50123", Some("peer_beta".into()), "192.168.1.102", true),
        ];
        assert_eq!(
            resolve_file_dest(None, &two_sessions_one_peer),
            Ok(vec!["peer_beta".to_string()])
        );

        // 12. Two different computers are still ambiguous.
        let two_peers = vec![
            ClientInfo::new("192.168.1.102:47800", Some("peer_beta".into()), "192.168.1.102", true),
            ClientInfo::new("192.168.1.104:47800", Some("peer_delta".into()), "192.168.1.104", true),
        ];
        assert!(resolve_file_dest(None, &two_peers).is_err());
    }

    #[test]
    fn test_file_transfer_packet_construction_d_routing() {
        let active = vec![
            ClientInfo::new("client_device_b", Some("peer_b".into()), "192.168.1.50", true),
        ];

        let dest = resolve_file_dest(Some("peer_b"), &active).expect("resolve peer_b");
        assert_eq!(dest, vec!["peer_b".to_string()]);

        // Construct files.batch
        let batch_pkt = WireMessage {
            t: "files.batch".to_string(),
            v: Some(1),
            batch_id: Some("batch_test_01".to_string()),
            target: Some("peer_b".to_string()),
            d: Some(dest.clone()),
            ..Default::default()
        };
        assert_eq!(batch_pkt.d, Some(vec!["peer_b".to_string()]));
        assert!(!batch_pkt.d.as_ref().unwrap().is_empty());

        // Construct files.chunk
        let chunk_pkt = WireMessage {
            t: "files.chunk".to_string(),
            v: Some(1),
            batch_id: Some("batch_test_01".to_string()),
            file_id: Some("file_01".to_string()),
            offset: Some(0),
            len: Some(1024),
            target: Some("peer_b".to_string()),
            d: Some(dest.clone()),
            ..Default::default()
        };
        assert_eq!(chunk_pkt.d, Some(vec!["peer_b".to_string()]));
        assert!(!chunk_pkt.d.as_ref().unwrap().is_empty());

        // Construct files.done
        let done_pkt = WireMessage {
            t: "files.done".to_string(),
            v: Some(1),
            batch_id: Some("batch_test_01".to_string()),
            file_id: Some("file_01".to_string()),
            sha256_total: Some("abcdef123456".to_string()),
            target: Some("peer_b".to_string()),
            d: Some(dest.clone()),
            ..Default::default()
        };
        assert_eq!(done_pkt.d, Some(vec!["peer_b".to_string()]));
        assert!(!done_pkt.d.as_ref().unwrap().is_empty());

        // Construct files.cancel
        let cancel_pkt = WireMessage {
            t: "files.cancel".to_string(),
            v: Some(1),
            batch_id: Some("batch_test_01".to_string()),
            d: Some(dest.clone()),
            ..Default::default()
        };
        assert_eq!(cancel_pkt.d, Some(vec!["peer_b".to_string()]));
        assert!(!cancel_pkt.d.as_ref().unwrap().is_empty());
    }

    #[test]
    fn test_three_peer_unicast_routing_and_observer_isolation() {
        // Setup 3 peers: Host sends to Peer B, while Peer C (authenticated observer) must receive nothing.
        let (tx_b, mut rx_b) = mpsc::channel::<WireMessage>(10);
        let (tx_c, mut rx_c) = mpsc::channel::<WireMessage>(10);

        let session_b = ActiveClientSession {
            id: "192.168.1.102:47800".to_string(),
            peer_id: Arc::new(RwLock::new(Some("peer_beta".to_string()))),
            peer_addr: "192.168.1.102:47800".parse().unwrap(),
            tx: tx_b,
            authenticated: Arc::new(RwLock::new(true)),
            outbound: false,
        };

        let session_c = ActiveClientSession {
            id: "192.168.1.103:47800".to_string(),
            peer_id: Arc::new(RwLock::new(Some("peer_gamma_observer".to_string()))),
            peer_addr: "192.168.1.103:47800".parse().unwrap(),
            tx: tx_c,
            authenticated: Arc::new(RwLock::new(true)),
            outbound: false,
        };

        let active_map = Arc::new(RwLock::new(HashMap::new()));
        {
            let mut map = active_map.write();
            map.insert(session_b.id.clone(), session_b);
            map.insert(session_c.id.clone(), session_c);
        }

        let clients_info = {
            let guard = active_map.read();
            guard.values().map(|c| ClientInfo {
                id: c.id.clone(),
                peer_id: c.peer_id.read().clone(),
                peer_ip: c.peer_addr.ip().to_string(),
                authenticated: *c.authenticated.read(),
            }).collect::<Vec<_>>()
        };

        // Resolve destination for peer_beta -> stable peer_id
        let dest = resolve_file_dest(Some("peer_beta"), &clients_info).expect("resolve peer_beta");
        assert_eq!(dest, vec!["peer_beta".to_string()]);

        // Build file transfer packets addressed strictly to dest
        let packets = vec![
            WireMessage {
                t: "files.batch".to_string(),
                v: Some(1),
                batch_id: Some("batch_unicast_99".to_string()),
                d: Some(dest.clone()),
                ..Default::default()
            },
            WireMessage {
                t: "files.chunk".to_string(),
                v: Some(1),
                batch_id: Some("batch_unicast_99".to_string()),
                file_id: Some("file_0".to_string()),
                offset: Some(0),
                len: Some(512),
                d: Some(dest.clone()),
                ..Default::default()
            },
            WireMessage {
                t: "files.done".to_string(),
                v: Some(1),
                batch_id: Some("batch_unicast_99".to_string()),
                file_id: Some("file_0".to_string()),
                sha256_total: Some("hash123".to_string()),
                d: Some(dest.clone()),
                ..Default::default()
            },
            WireMessage {
                t: "files.cancel".to_string(),
                v: Some(1),
                batch_id: Some("batch_unicast_99".to_string()),
                d: Some(dest.clone()),
                ..Default::default()
            },
        ];

        // Simulate send_packet routing matcher
        for pkt in packets {
            let target_dests = pkt.d.clone();
            let is_sensitive = matches!(
                pkt.t.as_str(),
                "files.batch" | "files.chunk" | "files.done" | "files.cancel"
            );
            assert!(is_sensitive, "File packets must be marked is_sensitive");

            let guard = active_map.read();
            for client in guard.values() {
                let pid = client.peer_id.read().clone();
                let matches_dest = match &target_dests {
                    Some(dests) => dests.iter().any(|d| {
                        d == &client.id
                            || pid.as_deref() == Some(d.as_str())
                            || d == &client.peer_addr.ip().to_string()
                    }),
                    None => true,
                };

                if matches_dest && (!is_sensitive || *client.authenticated.read()) {
                    let _ = client.tx.try_send(pkt.clone());
                }
            }
        }

        // Intended peer B must have received all 4 packets
        assert_eq!(rx_b.try_recv().unwrap().t, "files.batch");
        assert_eq!(rx_b.try_recv().unwrap().t, "files.chunk");
        assert_eq!(rx_b.try_recv().unwrap().t, "files.done");
        assert_eq!(rx_b.try_recv().unwrap().t, "files.cancel");

        // Third peer observer C must have received NO packets
        assert!(
            rx_c.try_recv().is_err(),
            "Observer peer C must receive NO files.batch/chunk/done/cancel packets"
        );
    }

    #[test]
    fn test_destination_contract_sender_and_receiver_agree() {
        let (tx_b, mut rx_b) = mpsc::channel::<WireMessage>(10);
        let (tx_c, mut rx_c) = mpsc::channel::<WireMessage>(10);

        let session_b = ActiveClientSession {
            id: "192.168.1.102:47800".to_string(),
            peer_id: Arc::new(RwLock::new(Some("peer_beta".to_string()))),
            peer_addr: "192.168.1.102:47800".parse().unwrap(),
            tx: tx_b,
            authenticated: Arc::new(RwLock::new(true)),
            outbound: false,
        };

        let session_c = ActiveClientSession {
            id: "192.168.1.103:47800".to_string(),
            peer_id: Arc::new(RwLock::new(Some("peer_gamma_observer".to_string()))),
            peer_addr: "192.168.1.103:47800".parse().unwrap(),
            tx: tx_c,
            authenticated: Arc::new(RwLock::new(true)),
            outbound: false,
        };

        let active_map = Arc::new(RwLock::new(HashMap::new()));
        {
            let mut map = active_map.write();
            map.insert(session_b.id.clone(), session_b);
            map.insert(session_c.id.clone(), session_c);
        }

        let clients_info = {
            let guard = active_map.read();
            guard.values().map(|c| ClientInfo {
                id: c.id.clone(),
                peer_id: c.peer_id.read().clone(),
                peer_ip: c.peer_addr.ip().to_string(),
                authenticated: *c.authenticated.read(),
            }).collect::<Vec<_>>()
        };

        // 1. Sender resolves destination for "peer_beta" -> must yield stable peer_id
        let dest = resolve_file_dest(Some("peer_beta"), &clients_info).expect("resolve peer_beta");
        assert_eq!(dest, vec!["peer_beta".to_string()]);

        // 2. Build WireMessage using sender's actual resolved dest output
        let pkt = WireMessage {
            t: "files.chunk".to_string(),
            v: Some(1),
            batch_id: Some("batch_agree_01".to_string()),
            file_id: Some("file_0".to_string()),
            offset: Some(0),
            len: Some(1024),
            d: Some(dest.clone()),
            ..Default::default()
        };

        // 3. Receiver evaluates is_addressed_to_local against sender's actual pkt.d
        assert!(
            is_addressed_to_local(&pkt.d, "peer_beta"),
            "Intended receiver (peer_beta) must accept packet"
        );
        assert!(
            !is_addressed_to_local(&pkt.d, "peer_gamma_observer"),
            "Observer (peer_gamma_observer) must reject packet"
        );

        // 4. Regression assertion: old bug where d contained socket address while receiver local_id was host name
        let old_bug_d = Some(vec!["192.168.1.102:47800".to_string()]);
        assert!(
            !is_addressed_to_local(&old_bug_d, "bensons-imac"),
            "Receiver must reject socket-address destination (documents the old bug)"
        );

        // 5. Broadcast / legacy compatibility: None dest accepted by all
        assert!(
            is_addressed_to_local(&None, "any_peer"),
            "Unaddressed / broadcast packets remain acceptable"
        );

        // 6. Assert sender routing matcher delivers to peer_beta and NOT to peer_gamma_observer
        let target_dests = pkt.d.clone();
        let guard = active_map.read();
        for client in guard.values() {
            let pid = client.peer_id.read().clone();
            let matches_dest = match &target_dests {
                Some(dests) => dests.iter().any(|d| {
                    d == &client.id
                        || pid.as_deref() == Some(d.as_str())
                        || d == &client.peer_addr.ip().to_string()
                }),
                None => true,
            };
            if matches_dest && *client.authenticated.read() {
                let _ = client.tx.try_send(pkt.clone());
            }
        }

        assert!(rx_b.try_recv().is_ok(), "peer_beta channel must receive packet");
        assert!(rx_c.try_recv().is_err(), "peer_gamma_observer channel must receive NO packets");
    }

    #[test]
    fn test_file_packet_guard_addresses_and_legacy_broadcast() {
        // Addressed packet: only the named receiver accepts it.
        let addressed = WireMessage {
            t: "files.chunk".to_string(),
            d: Some(vec!["peer_beta".to_string()]),
            ..Default::default()
        };
        assert!(file_packet_targets_local(&addressed, "peer_beta"));
        assert!(!file_packet_targets_local(&addressed, "peer_gamma_observer"));

        // Legacy unaddressed packet: still accepted (compatibility), so a sender
        // predating unicast addressing keeps working.
        let legacy = WireMessage {
            t: "files.batch".to_string(),
            ..Default::default()
        };
        assert!(legacy.d.is_none());
        assert!(file_packet_targets_local(&legacy, "peer_beta"));

        // Explicit empty destination list matches nobody.
        let empty = WireMessage {
            t: "files.done".to_string(),
            d: Some(Vec::new()),
            ..Default::default()
        };
        assert!(!file_packet_targets_local(&empty, "peer_beta"));
    }

    #[test]
    fn test_multi_peer_transfer_isolation_loopback() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            use sha2::Digest;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            // 1. Bind loopback server
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
            let srv_addr = listener.local_addr().expect("local addr");

            // 2. Setup server channels to feed packet forwarder
            let (tx_a_in, mut rx_a_in) = mpsc::channel::<WireMessage>(20);
            let (tx_b_in, mut rx_b_in) = mpsc::channel::<WireMessage>(20);

            // Connect Peer Alpha
            let mut client_alpha = tokio::net::TcpStream::connect(srv_addr).await.expect("connect alpha");
            let (mut srv_conn_alpha, addr_alpha) = listener.accept().await.expect("accept alpha");

            // Connect Peer Beta
            let mut client_beta = tokio::net::TcpStream::connect(srv_addr).await.expect("connect beta");
            let (mut srv_conn_beta, addr_beta) = listener.accept().await.expect("accept beta");

            tokio::spawn(async move {
                while let Some(msg) = rx_a_in.recv().await {
                    let json = serde_json::to_vec(&msg).unwrap();
                    let len = (json.len() as u32).to_be_bytes();
                    if srv_conn_alpha.write_all(&len).await.is_err() || srv_conn_alpha.write_all(&json).await.is_err() {
                        break;
                    }
                }
            });

            tokio::spawn(async move {
                while let Some(msg) = rx_b_in.recv().await {
                    let json = serde_json::to_vec(&msg).unwrap();
                    let len = (json.len() as u32).to_be_bytes();
                    if srv_conn_beta.write_all(&len).await.is_err() || srv_conn_beta.write_all(&json).await.is_err() {
                        break;
                    }
                }
            });

            let session_alpha = ActiveClientSession {
                id: addr_alpha.to_string(),
                peer_id: Arc::new(RwLock::new(Some("peer_alpha".to_string()))),
                peer_addr: addr_alpha,
                tx: tx_a_in,
                authenticated: Arc::new(RwLock::new(true)),
                outbound: false,
            };

            let session_beta = ActiveClientSession {
                id: addr_beta.to_string(),
                peer_id: Arc::new(RwLock::new(Some("peer_beta".to_string()))),
                peer_addr: addr_beta,
                tx: tx_b_in,
                authenticated: Arc::new(RwLock::new(true)),
                outbound: false,
            };

            let active_clients = Arc::new(RwLock::new(HashMap::new()));
            {
                let mut guard = active_clients.write();
                guard.insert(session_alpha.id.clone(), session_alpha);
                guard.insert(session_beta.id.clone(), session_beta);
            }

            async fn read_framed(stream: &mut tokio::net::TcpStream) -> Option<WireMessage> {
                let mut len_buf = [0u8; 4];
                stream.read_exact(&mut len_buf).await.ok()?;
                let len = u32::from_be_bytes(len_buf) as usize;
                let mut buf = vec![0u8; len];
                stream.read_exact(&mut buf).await.ok()?;
                serde_json::from_slice(&buf).ok()
            }

            let dispatch_msg = |pkt: WireMessage, clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>| {
                let guard = clients.read();
                let is_sensitive = matches!(
                    pkt.t.as_str(),
                    "files.batch" | "files.chunk" | "files.done" | "files.cancel"
                );
                for client in guard.values() {
                    let pid = client.peer_id.read().clone();
                    let matches_dest = match &pkt.d {
                        Some(dests) => dests.iter().any(|d| {
                            d == &client.id
                                || pid.as_deref() == Some(d.as_str())
                                || d == &client.peer_addr.ip().to_string()
                        }),
                        None => true,
                    };
                    if matches_dest && (!is_sensitive || *client.authenticated.read()) {
                        let _ = client.tx.try_send(pkt.clone());
                    }
                }
            };

            let payload_alpha: Vec<u8> = (0..131072).map(|i| (i * 7 % 255) as u8).collect();
            let hash_alpha = format!("{:x}", sha2::Sha256::digest(&payload_alpha));

            let payload_beta: Vec<u8> = (0..131072).map(|i| (i * 13 % 255) as u8).collect();
            let hash_beta = format!("{:x}", sha2::Sha256::digest(&payload_beta));

            assert_ne!(hash_alpha, hash_beta);

            // Dispatch batch headers
            dispatch_msg(WireMessage {
                t: "files.batch".to_string(),
                v: Some(1),
                batch_id: Some("batch_A".to_string()),
                d: Some(vec!["peer_alpha".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            dispatch_msg(WireMessage {
                t: "files.batch".to_string(),
                v: Some(1),
                batch_id: Some("batch_B".to_string()),
                d: Some(vec!["peer_beta".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            // Dispatch chunk 1 of Alpha (0..65536)
            let chunk_a1 = &payload_alpha[0..65536];
            dispatch_msg(WireMessage {
                t: "files.chunk".to_string(),
                v: Some(1),
                batch_id: Some("batch_A".to_string()),
                file_id: Some("file_alpha".to_string()),
                offset: Some(0),
                len: Some(65536),
                data: Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk_a1)),
                sha256_chunk: Some(format!("{:x}", sha2::Sha256::digest(chunk_a1))),
                d: Some(vec!["peer_alpha".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            // Dispatch chunk of Beta (0..131072)
            let chunk_b = &payload_beta[..];
            dispatch_msg(WireMessage {
                t: "files.chunk".to_string(),
                v: Some(1),
                batch_id: Some("batch_B".to_string()),
                file_id: Some("file_beta".to_string()),
                offset: Some(0),
                len: Some(131072),
                data: Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk_b)),
                sha256_chunk: Some(format!("{:x}", sha2::Sha256::digest(chunk_b))),
                d: Some(vec!["peer_beta".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            dispatch_msg(WireMessage {
                t: "files.done".to_string(),
                v: Some(1),
                batch_id: Some("batch_B".to_string()),
                file_id: Some("file_beta".to_string()),
                sha256_total: Some(hash_beta.clone()),
                d: Some(vec!["peer_beta".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            // Resume chunk 2 of Alpha (65536..131072)
            let chunk_a2 = &payload_alpha[65536..131072];
            dispatch_msg(WireMessage {
                t: "files.chunk".to_string(),
                v: Some(1),
                batch_id: Some("batch_A".to_string()),
                file_id: Some("file_alpha".to_string()),
                offset: Some(65536),
                len: Some(65536),
                data: Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk_a2)),
                sha256_chunk: Some(format!("{:x}", sha2::Sha256::digest(chunk_a2))),
                d: Some(vec!["peer_alpha".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            dispatch_msg(WireMessage {
                t: "files.done".to_string(),
                v: Some(1),
                batch_id: Some("batch_A".to_string()),
                file_id: Some("file_alpha".to_string()),
                sha256_total: Some(hash_alpha.clone()),
                d: Some(vec!["peer_alpha".to_string()]),
                ..Default::default()
            }, active_clients.clone());

            // Read on Peer Alpha
            let pkt_a_batch = read_framed(&mut client_alpha).await.expect("pkt a batch");
            assert_eq!(pkt_a_batch.batch_id.as_deref(), Some("batch_A"));

            let pkt_a_c1 = read_framed(&mut client_alpha).await.expect("pkt a chunk 1");
            assert_eq!(pkt_a_c1.offset, Some(0));

            let pkt_a_c2 = read_framed(&mut client_alpha).await.expect("pkt a chunk 2 (resumed)");
            assert_eq!(pkt_a_c2.offset, Some(65536));

            let pkt_a_done = read_framed(&mut client_alpha).await.expect("pkt a done");
            assert_eq!(pkt_a_done.sha256_total.as_deref(), Some(hash_alpha.as_str()));

            // Read on Peer Beta
            let pkt_b_batch = read_framed(&mut client_beta).await.expect("pkt b batch");
            assert_eq!(pkt_b_batch.batch_id.as_deref(), Some("batch_B"));

            let pkt_b_chunk = read_framed(&mut client_beta).await.expect("pkt b chunk");
            assert_eq!(pkt_b_chunk.batch_id.as_deref(), Some("batch_B"));

            let pkt_b_done = read_framed(&mut client_beta).await.expect("pkt b done");
            assert_eq!(pkt_b_done.sha256_total.as_deref(), Some(hash_beta.as_str()));

            // Verify reassembled data and checksum on Alpha
            let data_a1 = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, pkt_a_c1.data.unwrap()).unwrap();
            let data_a2 = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, pkt_a_c2.data.unwrap()).unwrap();
            let mut assembled_a = data_a1;
            assembled_a.extend_from_slice(&data_a2);
            assert_eq!(assembled_a, payload_alpha);
            assert_eq!(format!("{:x}", sha2::Sha256::digest(&assembled_a)), hash_alpha);

            // Verify reassembled data and checksum on Beta
            let data_b = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, pkt_b_chunk.data.unwrap()).unwrap();
            assert_eq!(data_b, payload_beta);
            assert_eq!(format!("{:x}", sha2::Sha256::digest(&data_b)), hash_beta);
        });
    }

    /// `T087`: a folder listing is a `WireMessage` too.
    ///
    /// `items` was typed `Vec<ChatItem>` (at/from/text/me), and `sms.thread` is not the only
    /// packet that carries `items`: `fs.list` answers carry `{name, dir, at, size}` and
    /// `media.list` answers carry media entries. A packet that does not fit the struct is not
    /// "handled badly" — `serde_json::from_str::<WireMessage>` returns an error and the read loop
    /// drops it with `if let Ok(pkt)`, so the answer vanished before any handler saw it. On the
    /// desk that was Phone Files sitting on "Loading…" while the phone logged
    /// `hub fs.list answer 5282 chars sent=true items=80`.
    #[test]
    fn a_folder_listing_is_a_wire_message() {
        let listing = serde_json::json!({
            "t": "fs.list",
            "path": "",
            "items": [
                { "name": "Download", "dir": true, "at": 1_700_000_000u64, "n": 3 },
                { "name": "notes.txt", "dir": false, "at": 1_700_000_001u64, "size": 12 }
            ],
            "free": 12_345u64,
            "total": 67_890u64
        });
        let pkt: WireMessage =
            serde_json::from_value(listing.clone()).expect("a folder listing parses");
        assert_eq!(pkt.t, "fs.list");
        assert_eq!(pkt.items.as_ref().unwrap().as_array().unwrap().len(), 2);
        // The folder is a typed field now (it is the key a Rust waiter correlates on, and it
        // was the one hub key the desktop read through `extra` in every module).
        assert_eq!(pkt.path.as_deref(), Some(""));
        assert_eq!(pkt.extra.get("free").and_then(|v| v.as_u64()), Some(12_345));

        // A chat conversation still reads back as chat items.
        let chat = serde_json::json!({
            "t": "chat.conv",
            "app": "com.whatsapp",
            "key": "alice",
            "items": [{ "at": 2000u64, "from": "Alice", "text": "Hi", "me": false }]
        });
        let pkt: WireMessage = serde_json::from_value(chat).expect("a conversation parses");
        let items: Vec<crate::state::ChatItem> =
            serde_json::from_value(pkt.items.unwrap()).expect("chat items parse");
        assert_eq!(items[0].text, "Hi");
    }

    /// A phone's `file.offer` (the shape `Files.kt send()` writes) must survive the envelope and
    /// come back out with every key it came in with. Before this, all of them except `id`/`name`
    /// lived in `extra`; `size`, `drop`, `rel`, `batch`, `index`, `count` are typed now, and a
    /// field added to the envelope must not drop the batch total the receiver shows as progress.
    #[test]
    fn file_offer_round_trips_without_losing_extra_keys() {
        let offer = serde_json::json!({
            "t": "file.offer",
            "v": 1,
            "id": "5d6c2a8e",
            "name": "IMG_0001.jpg",
            "size": 5_242_880u64,
            "drop": "send",
            "batch": "b-1",
            "rel": "Photos/2024/IMG_0001.jpg",
            "index": 0,
            "count": 2,
            "bytes": 10_485_760u64
        });
        let pkt: WireMessage = serde_json::from_value(offer.clone()).expect("a file offer parses");
        assert_eq!(pkt.size, Some(5_242_880));
        assert_eq!(pkt.drop.as_deref(), Some("send"));
        assert_eq!(pkt.batch.as_deref(), Some("b-1"));
        assert_eq!(pkt.rel.as_deref(), Some("Photos/2024/IMG_0001.jpg"));
        assert_eq!(pkt.count, Some(2));
        // `bytes` is the batch total, a field the clipboard image also uses; the value survives
        // whichever meaning the packet gives it.
        assert_eq!(pkt.bytes, Some(10_485_760));
        // A key this build does not name still rides along.
        assert!(pkt.extra.get("bytes").is_none(), "typed fields do not duplicate into extra");

        let back = serde_json::to_value(&pkt).expect("a file offer serializes");
        for key in ["t", "id", "name", "size", "drop", "batch", "rel", "index", "count", "bytes"] {
            assert_eq!(back.get(key), offer.get(key), "key {} changed on the way out", key);
        }
    }

    /// `file.cancel` may carry `pause`, and `file.done` may carry `path`/`error`; neither is
    /// named here, and both must survive so a batch's outcome is readable by a peer.
    #[test]
    fn file_done_and_cancel_keep_their_unnamed_keys() {
        let done = serde_json::json!({ "t": "file.done", "id": "a", "ok": true, "path": "Download/a.jpg" });
        let pkt: WireMessage = serde_json::from_value(done).expect("a done parses");
        let back = serde_json::to_value(&pkt).expect("a done serializes");
        assert_eq!(back.get("ok"), Some(&serde_json::json!(true)));
        assert_eq!(back.get("path").and_then(|v| v.as_str()), Some("Download/a.jpg"));

        let cancel = serde_json::json!({ "t": "file.cancel", "id": "a", "pause": true });
        let pkt: WireMessage = serde_json::from_value(cancel).expect("a cancel parses");
        let back = serde_json::to_value(&pkt).expect("a cancel serializes");
        assert_eq!(back.get("pause"), Some(&serde_json::json!(true)));
    }
}
