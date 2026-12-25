// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// gRPC server (tonic + HTTP/2) — Phase 2 transport replacing WebSocket MeshServer.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use parking_lot::RwLock;
use prost::Message;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio::time::interval;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

use crate::network::{
    self, ActiveClientSession, FileRoute, HeartbeatTracker, PendingPairSession, WireMessage,
};
use crate::proto::v1 as proto_gen;
use crate::state::AppState;
use crate::transport::grpc_auth::{self, AuthOutcome};
use crate::transport::tls::LocalTlsIdentity;

pub use proto_gen::audio_stream_server::{AudioStream, AudioStreamServer};
pub use proto_gen::file_transfer_server::{FileTransfer, FileTransferServer};
pub use proto_gen::glide_desk_control_server::{GlideDeskControl, GlideDeskControlServer};
pub use proto_gen::screen_stream_server::{ScreenStream, ScreenStreamServer};
pub use proto_gen::{
    AppsLaunch, AppsList, AppsWant, AudioAck, AudioChunk, AudioFrame, Bye, ClipSet, ClipboardGet,
    Envelope, ErrorMsg, FileAccept, FileAck, FileCancel, FileChunk, FileEnd, FileOffer, FilePull,
    FileRefuse, FilesBatch, FilesChunk, FilesDone, Gesture, Hello, KeyDown, KeyUp, KeyVk,
    KvmAccept, KvmHome, KvmInput, KvmLayout, KvmLock, KvmNext, KvmRefuse, KvmRelease, KvmTake,
    MeshHello, MeshRefused, MeshRoster, MeshStamps, MouseButton, MouseMove, NotifAction, NotifPolicy,
    OkMsg, PacketPayload, PacketType, PairCancel, PairConfirm, PairNonce, PairOk, PairReveal,
    PairStart, Ping, Pong, RawJson, RezumeAction, ScreenCtl, ScreenFrame, ScreenState,
    SharedFolder, StreamAck, TerminalRequest, Welcome, Wheel,
};

pub const INITIAL_CONNECTION_WINDOW_SIZE: u32 = 16 * 1024 * 1024;
pub const INITIAL_STREAM_WINDOW_SIZE: u32 = 4 * 1024 * 1024;
pub const MAX_DECODING_MESSAGE_SIZE: usize = crate::protocol::MAX_PAYLOAD;
pub const MAX_ENCODING_MESSAGE_SIZE: usize = crate::protocol::MAX_PAYLOAD;

pub struct GrpcServer {
    pub app: AppHandle,
    pub state: AppState,
    pub tls_identity: Arc<LocalTlsIdentity>,
    pub port: u16,
    pub local_id: String,
    pub local_name: String,
    pub active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
    pub pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
}

impl GrpcServer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        app: AppHandle,
        state: AppState,
        tls_identity: Arc<LocalTlsIdentity>,
        port: u16,
        local_id: String,
        local_name: String,
        active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
        pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
    ) -> Self {
        Self {
            app,
            state,
            tls_identity,
            port,
            local_id,
            local_name,
            active_clients,
            pending_pair,
        }
    }

    /// Build the tonic router for this server's gRPC services.
    ///
    /// `MeshServer` owns the single TCP listener; the acceptor peeks ALPN and dispatches
    /// h2 connections to this router so gRPC and WebSocket share one port.
    pub fn into_services(self: Arc<Self>) -> tonic::transport::server::Router {
        let control_svc = GlideDeskControlServer::new(ControlServiceImpl {
            app: self.app.clone(),
            state: self.state.clone(),
            local_id: self.local_id.clone(),
            local_name: self.local_name.clone(),
            active_clients: Arc::clone(&self.active_clients),
            pending_pair: Arc::clone(&self.pending_pair),
            tls_fingerprint: self.tls_identity.fingerprint_sha256.clone(),
        })
        .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE)
        .max_encoding_message_size(MAX_ENCODING_MESSAGE_SIZE);

        let file_svc = FileTransferServer::new(FileTransferServiceImpl)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_ENCODING_MESSAGE_SIZE);
        let screen_svc = ScreenStreamServer::new(ScreenStreamServiceImpl)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_ENCODING_MESSAGE_SIZE);
        let audio_svc = AudioStreamServer::new(AudioStreamServiceImpl)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_ENCODING_MESSAGE_SIZE);

        tonic::transport::Server::builder()
            .tcp_nodelay(true)
            .initial_connection_window_size(Some(INITIAL_CONNECTION_WINDOW_SIZE))
            .initial_stream_window_size(Some(INITIAL_STREAM_WINDOW_SIZE))
            .add_service(control_svc)
            .add_service(file_svc)
            .add_service(screen_svc)
            .add_service(audio_svc)
    }

    /// Construct the gRPC router without owning state; used by `MeshServer::start` so
    /// the unified listener can dispatch h2 connections to gRPC.
    pub fn build_router(
        app: AppHandle,
        state: AppState,
        tls_identity: Arc<LocalTlsIdentity>,
        local_id: String,
        local_name: String,
        active_clients: Arc<RwLock<HashMap<String, crate::network::ActiveClientSession>>>,
        pending_pair: Arc<RwLock<Option<crate::network::PendingPairSession>>>,
    ) -> Option<tonic::transport::server::Router> {
        let server = GrpcServer {
            app,
            state,
            tls_identity,
            port: 0,
            local_id,
            local_name,
            active_clients,
            pending_pair,
        };
        Some(Arc::new(server).into_services())
    }

    pub fn start(self: Arc<Self>) {
        tauri::async_runtime::spawn(async move {
            if let Err(e) = self.run().await {
                log::warn!("[GrpcServer] Server stopped: {}", e);
            }
        });
    }

    async fn run(self: Arc<Self>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let addr: SocketAddr = ([0, 0, 0, 0], self.port).into();
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                log::error!("[GrpcServer] gRPC port {} is already in use: {}", self.port, e);
                let _ = self.app.emit("port-conflict", serde_json::json!({ "port": self.port }));
                return Err(e.into());
            }
        };
        let tls_cfg = Arc::new(self.tls_identity.server_config_h2()?);
        let acceptor = tokio_rustls::TlsAcceptor::from(tls_cfg);
        let state = self.state.clone();
        log::info!("[GrpcServer] Listening on {} (gRPC HTTP/2 + TLS h2)", addr);

        let (tx, rx) = mpsc::channel::<Result<GrpcIncomingStream, std::io::Error>>(64);
        tauri::async_runtime::spawn(async move {
            loop {
                let (stream, peer_addr) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        log::warn!("[GrpcServer] Accept error: {}", e);
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let connect_info = tonic::transport::server::Connected::connect_info(&stream);
                let acceptor = acceptor.clone();
                let state = state.clone();
                let tx = tx.clone();

                tauri::async_runtime::spawn(async move {
                    let mut peek = [0u8; 3];
                    let is_tls = stream
                        .peek(&mut peek)
                        .await
                        .map(|n| n >= 3 && peek[0] == 0x16 && peek[1] == 0x03)
                        .unwrap_or(false);

                    let allow_plaintext = state.inner.read().net.allow_plaintext;
                    let inner = if is_tls {
                        match acceptor.accept(stream).await {
                            Ok(tls_s) => network::ServerStream::Tls(tls_s),
                            Err(e) => {
                                log::warn!("[GrpcServer] TLS handshake failed for {}: {}", peer_addr, e);
                                return;
                            }
                        }
                    } else if allow_plaintext {
                        log::warn!(
                            "[GrpcServer] INSECURE: Accepting plaintext HTTP/2 from {} (allow_plaintext=true)",
                            peer_addr
                        );
                        network::ServerStream::Plain(stream)
                    } else {
                        log::warn!(
                            "[GrpcServer] Refusing plaintext HTTP/2 from {} (TLS required)",
                            peer_addr
                        );
                        return;
                    };

                    let _ = tx.send(Ok(GrpcIncomingStream { inner, connect_info })).await;
                });
            }
        });

        self.into_services()
            .serve_with_incoming(ReceiverStream::new(rx))
            .await?;
        Ok(())
    }
}

struct GrpcIncomingStream {
    inner: network::ServerStream,
    connect_info: tonic::transport::server::TcpConnectInfo,
}

impl tonic::transport::server::Connected for GrpcIncomingStream {
    type ConnectInfo = tonic::transport::server::TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.connect_info.clone()
    }
}

impl tokio::io::AsyncRead for GrpcIncomingStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for GrpcIncomingStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone, Default)]
struct FileTransferServiceImpl;

#[tonic::async_trait]
impl FileTransfer for FileTransferServiceImpl {
    type TransferStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<FileAck, Status>> + Send + 'static>>;

    async fn transfer(
        &self,
        req: Request<Streaming<FileChunk>>,
    ) -> Result<Response<Self::TransferStream>, Status> {
        let mut incoming = req.into_inner();
        let (tx, rx) = mpsc::channel::<Result<FileAck, Status>>(256);
        tauri::async_runtime::spawn(async move {
            while let Some(item) = incoming.next().await {
                match item {
                    Ok(chunk) => {
                        let ack = FileAck {
                            batch_id: chunk.batch_id,
                            file_id: chunk.file_id,
                            offset: chunk.offset.saturating_add(chunk.data.len() as u64),
                            accepted: chunk.data.len() <= crate::protocol::FILE_CHUNK_BYTES,
                        };
                        if tx.send(Ok(ack)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });
        Ok(Response::new(
            Box::pin(ReceiverStream::new(rx)) as Self::TransferStream,
        ))
    }
}

#[derive(Clone, Default)]
struct ScreenStreamServiceImpl;

#[tonic::async_trait]
impl ScreenStream for ScreenStreamServiceImpl {
    type StreamStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<StreamAck, Status>> + Send + 'static>>;

    async fn stream(
        &self,
        req: Request<Streaming<ScreenFrame>>,
    ) -> Result<Response<Self::StreamStream>, Status> {
        let mut incoming = req.into_inner();
        let (tx, rx) = mpsc::channel::<Result<StreamAck, Status>>(64);
        tauri::async_runtime::spawn(async move {
            while let Some(item) = incoming.next().await {
                match item {
                    Ok(frame) => {
                        let ack = StreamAck {
                            pts: frame.pts,
                            accepted: frame.data.len() <= MAX_DECODING_MESSAGE_SIZE,
                        };
                        if tx.send(Ok(ack)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });
        Ok(Response::new(
            Box::pin(ReceiverStream::new(rx)) as Self::StreamStream,
        ))
    }
}

#[derive(Clone, Default)]
struct AudioStreamServiceImpl;

#[tonic::async_trait]
impl AudioStream for AudioStreamServiceImpl {
    type StreamStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<AudioAck, Status>> + Send + 'static>>;

    async fn stream(
        &self,
        req: Request<Streaming<AudioChunk>>,
    ) -> Result<Response<Self::StreamStream>, Status> {
        let mut incoming = req.into_inner();
        let (tx, rx) = mpsc::channel::<Result<AudioAck, Status>>(128);
        tauri::async_runtime::spawn(async move {
            while let Some(item) = incoming.next().await {
                match item {
                    Ok(chunk) => {
                        let ack = AudioAck {
                            pts: chunk.pts,
                            accepted: chunk.data.len() <= MAX_DECODING_MESSAGE_SIZE,
                        };
                        if tx.send(Ok(ack)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });
        Ok(Response::new(
            Box::pin(ReceiverStream::new(rx)) as Self::StreamStream,
        ))
    }
}

#[derive(Clone)]
struct ControlServiceImpl {
    app: AppHandle,
    state: AppState,
    local_id: String,
    local_name: String,
    active_clients: Arc<RwLock<HashMap<String, ActiveClientSession>>>,
    pending_pair: Arc<RwLock<Option<PendingPairSession>>>,
    tls_fingerprint: String,
}

#[tonic::async_trait]
impl GlideDeskControl for ControlServiceImpl {
    type SessionStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<Envelope, Status>> + Send + 'static>>;

    async fn session(
        &self,
        req: Request<Streaming<Envelope>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let peer_addr_sa = req
            .remote_addr()
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
        let peer_addr = peer_addr_sa.to_string();

        let mut incoming = req.into_inner();
        let (env_tx, env_rx) = mpsc::channel::<Result<Envelope, Status>>(2048);
        let wire_tx = wire_tx_from_grpc(
            env_tx.clone(),
            self.local_id.clone(),
            self.local_name.clone(),
            self.tls_fingerprint.clone(),
        );

        let first = match incoming.next().await {
            Some(Ok(env)) => env,
            _ => return Err(Status::unauthenticated("no hello envelope")),
        };

        let payload = PacketPayload::decode(first.payload.as_slice())
            .map_err(|e| Status::invalid_argument(format!("invalid hello payload: {}", e)))?;
        if !matches!(payload.body, Some(proto_gen::packet_payload::Body::Hello(_))) {
            return Err(Status::unauthenticated("first message must be Hello"));
        }

        // Keep the shared mesh handshake as the single source of truth. In particular, do not
        // manufacture a Welcome here: MeshServer::dispatch_incoming performs token + fingerprint
        // validation, records the authenticated peer, and emits the same layout/roster sync as the
        // WebSocket path. The gRPC stream starts default-deny and only that dispatch can promote it.
        let first_wire = envelope_to_wire(&first, &self.local_id, &self.local_name, &self.tls_fingerprint)
            .map_err(|e| Status::invalid_argument(format!("invalid hello envelope: {}", e)))?;
        let peer_id_holder = Arc::new(RwLock::new(None));
        let authenticated_arc = Arc::new(RwLock::new(false));
        {
            let mut clients = self.active_clients.write();
            clients.insert(
                peer_addr.clone(),
                ActiveClientSession {
                    id: peer_addr.clone(),
                    peer_id: Arc::clone(&peer_id_holder),
                    peer_addr: peer_addr_sa,
                    tx: wire_tx.clone(),
                    authenticated: Arc::clone(&authenticated_arc),
                    outbound: false,
                },
            );
        }

        // Process Hello immediately so the shared handshake emits Welcome only after auth and
        // records the peer before any control packet can be accepted.
        dispatch_incoming_grpc(
            &first_wire,
            peer_addr_sa,
            &self.app,
            &self.state,
            &self.local_id,
            &self.local_name,
            &self.tls_fingerprint,
            &peer_id_holder,
            &authenticated_arc,
            &wire_tx,
            &self.active_clients,
            &self.pending_pair,
        ).await;

        let app2 = self.app.clone();
        let state2 = self.state.clone();
        let local_id2 = self.local_id.clone();
        let local_name2 = self.local_name.clone();
        let active_clients2 = Arc::clone(&self.active_clients);
        let pending_pair2 = Arc::clone(&self.pending_pair);
        let tls_fingerprint2 = self.tls_fingerprint.clone();
        let peer_addr2 = peer_addr.clone();

        tauri::async_runtime::spawn(async move {
            let mut tracker = HeartbeatTracker::new();
            let mut heartbeat = interval(Duration::from_millis(1000));

            loop {
                tokio::select! {
                    _ = heartbeat.tick() => {
                        let prompt = {
                            let s = state2.inner.read();
                            s.pairing.as_ref().map(|p| p.phase.clone())
                        };
                        if tracker.is_stale() && !pairing_prompt_open(prompt.as_deref()) {
                            log::warn!("[GrpcServer] Peer {} heartbeat timeout", peer_addr2);
                            break;
                        }
                    }

                    envelope_result = incoming.next() => {
                        match envelope_result {
                            Some(Ok(env)) => {
                                tracker.record_ping();

                                if env.r#type == PacketType::PktPing as i32 {
                                    // Ping is a liveness signal, not an auth exemption. Do not let an
                                    // unauthenticated stream use the gRPC shortcut to exercise control.
                                    if !*authenticated_arc.read() {
                                        continue;
                                    }
                                    let pong_payload = PacketPayload {
                                        body: Some(proto_gen::packet_payload::Body::Pong(Pong { nonce: 0 })),
                                    };
                                    let _ = env_tx.send(Ok(Envelope {
                                        r#type: PacketType::PktPong.into(),
                                        version: 1,
                                        id: local_id2.clone(),
                                        target: String::new(),
                                        payload: encode_payload(&pong_payload),
                                    })).await;
                                    continue;
                                }
                                if env.r#type == PacketType::PktBye as i32 {
                                    break;
                                }

                                let wire_msg = match envelope_to_wire(&env, &local_id2, &local_name2, &tls_fingerprint2) {
                                    Ok(m) => m,
                                    Err(e) => {
                                        log::warn!("[GrpcServer] Failed to decode envelope: {}", e);
                                        continue;
                                    }
                                };

                                dispatch_incoming_grpc(
                                    &wire_msg,
                                    peer_addr_sa,
                                    &app2,
                                    &state2,
                                    &local_id2,
                                    &local_name2,
                                    &tls_fingerprint2,
                                    &peer_id_holder,
                                    &authenticated_arc,
                                    &wire_tx,
                                    &active_clients2,
                                    &pending_pair2,
                                ).await;
                            }
                            Some(Err(e)) => {
                                log::warn!("[GrpcServer] Stream error from {}: {}", peer_addr2, e);
                                break;
                            }
                            None => break,
                        }
                    }
                }
            }

            let recorded_peer_id = peer_id_holder.read().clone();
            {
                let mut guard = active_clients2.write();
                guard.remove(&peer_addr2);
            }
            if let Some(ref pid) = recorded_peer_id {
                state2.remove_client(pid);
            }
            state2.remove_client(&peer_addr2);
            state2.remove_client(&peer_addr_sa.ip().to_string());

            if let Some(net) = app2.try_state::<network::NetworkManager>() {
                net.broadcast_roster();
                net.set_notif_accept(false);
                net.set_audio_accept(false);
            }
            crate::media::bridge::apply_audio(&app2, &state2);
            crate::kvm::NativeInputInjector::release_all_keys();

            let snap = state2.snapshot();
            let _ = app2.emit("state-change", &snap);

            let window_reg = app2.state::<crate::window_manager::ParkedWindowRegistry>();
            let restored = window_reg.restore_all();
            if !restored.is_empty() {
                log::info!("[GrpcServer] Disconnect: restored {} parked window(s)", restored.len());
            }
        });

        Ok(Response::new(
            Box::pin(ReceiverStream::new(env_rx)) as Self::SessionStream,
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_incoming_grpc(
    pkt: &WireMessage,
    peer_addr: SocketAddr,
    app: &AppHandle,
    state: &AppState,
    local_id: &str,
    local_name: &str,
    tls_fingerprint: &str,
    peer_id_holder: &Arc<RwLock<Option<String>>>,
    authenticated: &Arc<RwLock<bool>>,
    wire_tx: &mpsc::Sender<WireMessage>,
    active_clients: &Arc<RwLock<HashMap<String, ActiveClientSession>>>,
    pending_pair: &Arc<RwLock<Option<PendingPairSession>>>,
) {
    let route = network::file_route(pkt.t.as_str());
    if route != FileRoute::No && !network::phone_file_allowed(*authenticated.read()) {
        log::warn!(
            "[GrpcAuth] Dropping unauthenticated phone file packet '{}' from {}",
            pkt.t,
            peer_addr
        );
        return;
    }
    match route {
        FileRoute::Receive => {
            if let Some(filein) = app.try_state::<Arc<crate::phone::filein::FileIn>>() {
                filein.handle(pkt);
            }
            return;
        }
        FileRoute::Send => {
            if let Some(fileout) = app.try_state::<Arc<crate::phone::fileout::FileOut>>() {
                fileout.handle(pkt);
            }
            return;
        }
        FileRoute::Both => {
            if let Some(filein) = app.try_state::<Arc<crate::phone::filein::FileIn>>() {
                filein.handle(pkt);
            }
            if let Some(fileout) = app.try_state::<Arc<crate::phone::fileout::FileOut>>() {
                fileout.handle(pkt);
            }
            return;
        }
        FileRoute::Pull => {
            let _ = wire_tx.send(network::file_pull_refusal(pkt)).await;
            return;
        }
        FileRoute::No => {}
    }

    network::MeshServer::dispatch_incoming(
        pkt,
        &peer_addr,
        app,
        state,
        peer_id_holder,
        pending_pair,
        authenticated,
        Some(active_clients),
        wire_tx,
        local_id,
        local_name,
        tls_fingerprint,
    )
    .await;
}

pub fn wire_tx_from_grpc(
    tx: mpsc::Sender<Result<Envelope, Status>>,
    local_id: String,
    _local_name: String,
    _tls_fingerprint: String,
) -> mpsc::Sender<WireMessage> {
    let (inner_tx, mut inner_rx) = mpsc::channel::<WireMessage>(2048);
    tauri::async_runtime::spawn(async move {
        while let Some(wire) = inner_rx.recv().await {
            if let Ok(env) = wire_to_envelope(&wire, &local_id) {
                if tx.send(Ok(env)).await.is_err() {
                    break;
                }
            }
        }
    });
    inner_tx
}

pub fn envelope_to_wire(
    env: &Envelope,
    local_id: &str,
    local_name: &str,
    tls_fp: &str,
) -> Result<WireMessage, String> {
    // Lossless fast path: a `RawJson` body carries the whole WireMessage as JSON, so every
    // wire field (including the flattened `extra`) round-trips without a typed model.
    let payload = if !env.payload.is_empty() {
        PacketPayload::decode(env.payload.as_slice()).ok()
    } else {
        None
    };
    if let Some(ref payload) = payload {
        if let Some(proto_gen::packet_payload::Body::RawJson(raw)) = &payload.body {
            if let Ok(wire) = serde_json::from_slice::<WireMessage>(raw.json.as_slice()) {
                if !wire.t.is_empty() {
                    return Ok(wire);
                }
            }
        }
    }

    let pkt_type = PacketType::try_from(env.r#type)
        .map_err(|e| format!("unknown packet type: {}", e))?;

    let mut wire = WireMessage::new(packet_type_to_str(pkt_type));
    wire.v = Some(env.version);
    wire.id = if env.id.is_empty() {
        Some(local_id.to_string())
    } else {
        Some(env.id.clone())
    };
    wire.name = Some(local_name.to_string());
    wire.os = Some(network::current_os().to_string());
    wire.fingerprint = Some(tls_fp.to_string());

    if let Some(payload) = payload {
        apply_payload_to_wire(&mut wire, payload);
    }

    Ok(wire)
}

pub fn wire_to_envelope(wire: &WireMessage, local_id: &str) -> Result<Envelope, String> {
    let pkt_type = str_to_packet_type(wire.t.as_str());
    let payload = wire_to_payload(wire);
    Ok(Envelope {
        r#type: pkt_type.into(),
        version: wire.v.unwrap_or(1),
        id: wire.id.clone().unwrap_or_else(|| local_id.to_string()),
        target: wire.target.clone().unwrap_or_default(),
        payload: encode_payload(&payload),
    })
}

fn packet_type_to_str(pkt: PacketType) -> &'static str {
    match pkt {
        PacketType::PktUnspecified => "unspecified",
        PacketType::PktKMm => "k.mm",
        PacketType::PktKMd => "k.md",
        PacketType::PktKMu => "k.mu",
        PacketType::PktKWh => "k.wh",
        PacketType::PktKKd => "k.kd",
        PacketType::PktKKu => "k.ku",
        PacketType::PktKKvk => "k.kvk",
        PacketType::PktGesture => "k.gesture",
        PacketType::PktKvmCaps => "kvm.caps",
        PacketType::PktKvmLock => "kvm.lock",
        PacketType::PktKvmTake => "kvm.take",
        PacketType::PktKvmNext => "kvm.next",
        PacketType::PktKvmHome => "kvm.home",
        PacketType::PktKvmRelease => "kvm.release",
        PacketType::PktKvmAccept => "kvm.accept",
        PacketType::PktKvmRefuse => "kvm.refuse",
        PacketType::PktKvmLayout => "kvm.layout",
        PacketType::PktHello => "hello",
        PacketType::PktWelcome => "welcome",
        PacketType::PktPairStart => "pair.start",
        PacketType::PktPairNonce => "pair.nonce",
        PacketType::PktPairReveal => "pair.reveal",
        PacketType::PktPairConfirm => "pair.confirm",
        PacketType::PktPairOk => "pair.ok",
        PacketType::PktPairCancel => "pair.cancel",
        PacketType::PktPing => "ping",
        PacketType::PktPong => "pong",
        PacketType::PktBye => "bye",
        PacketType::PktClip => "clip",
        PacketType::PktClipboardGet => "clipboard.get",
        PacketType::PktClipboardSet => "clipboard.set",
        PacketType::PktScreenState => "screen.state",
        PacketType::PktScreenCtl => "screen.ctl",
        PacketType::PktAudio => "audio.data",
        PacketType::PktFilesBatch => "files.batch",
        PacketType::PktFilesChunk => "files.chunk",
        PacketType::PktFilesDone => "files.done",
        PacketType::PktFileOffer => "file.offer",
        PacketType::PktFileAccept => "file.accept",
        PacketType::PktFileRefuse => "file.refuse",
        PacketType::PktFileEnd => "file.end",
        PacketType::PktFileCancel => "file.cancel",
        PacketType::PktFilePull => "file.pull",
        PacketType::PktNotifPolicy => "notif.policy",
        PacketType::PktNotifAction => "notif.action",
        PacketType::PktChat => "chat",
        PacketType::PktMeshRoster => "mesh.roster",
        PacketType::PktMeshHello => "mesh.hello",
        PacketType::PktTerminal => "terminal",
        PacketType::PktAppsWant => "apps.want",
        PacketType::PktAppsList => "apps.list",
        PacketType::PktAppsLaunch => "apps.launch",
        PacketType::PktSharedFolder => "shared.folder",
        PacketType::PktRezume => "rezume",
        PacketType::PktError => "error",
        PacketType::PktOk => "ok",
        // BS-31 full-vocabulary parity.
        PacketType::PktMeshRefused => "mesh.refused",
        PacketType::PktKvmDisplays => "kvm.displays",
        PacketType::PktClipRequest => "clip.request",
        PacketType::PktClipImage => "clip.image",
        PacketType::PktFclipPaste => "fclip.paste",
        PacketType::PktClipboardShare => "clipboard.share",
        PacketType::PktAudioPolicy => "audio.policy",
        PacketType::PktFilesAck => "files.ack",
        PacketType::PktMediaAudio => "media.audio",
        PacketType::PktMediaScreen => "media.screen",
        PacketType::PktPhoneMediaCtl => "phone.media.ctl",
        PacketType::PktHubPolicy => "hub.policy",
        PacketType::PktHubSet => "hub.set",
        PacketType::PktHubState => "hub.state",
        PacketType::PktRzOffer => "rz.offer",
        PacketType::PktRzTake => "rz.take",
        PacketType::PktGamepadEvent => "gamepad.event",
        PacketType::PktProbe => "probe",
        PacketType::PktNotif => "notif",
        PacketType::PktNotifReply => "notif.reply",
        PacketType::PktChatConv => "chat.conv",
        PacketType::PktChatWant => "chat.want",
        PacketType::PktTerminalKey => "terminal.key",
        PacketType::PktTerminalOk => "terminal.ok",
        PacketType::PktFsDo => "fs.do",
        PacketType::PktFsDone => "fs.done",
        PacketType::PktFsExpect => "fs.expect",
        PacketType::PktFsList => "fs.list",
        PacketType::PktFsSave => "fs.save",
        PacketType::PktDevDo => "dev.do",
        PacketType::PktWindowHandoffOffer => "window.handoff.offer",
        PacketType::PktWindowHandoffReturn => "window.handoff.return",
        PacketType::PktWifi => "wifi",
        PacketType::PktBeacon => "beacon",
        PacketType::PktHome => "home",
        PacketType::PktObs => "obs",
        PacketType::PktPairSync => "pair.sync",
    }
}

fn str_to_packet_type(t: &str) -> PacketType {
    match t {
        "k.mm" => PacketType::PktKMm,
        "k.md" => PacketType::PktKMd,
        "k.mu" => PacketType::PktKMu,
        "k.wh" => PacketType::PktKWh,
        "k.kd" => PacketType::PktKKd,
        "k.ku" => PacketType::PktKKu,
        "k.kvk" => PacketType::PktKKvk,
        "k.gesture" => PacketType::PktGesture,
        "kvm.caps" => PacketType::PktKvmCaps,
        "kvm.lock" => PacketType::PktKvmLock,
        "kvm.take" => PacketType::PktKvmTake,
        "kvm.next" => PacketType::PktKvmNext,
        "kvm.home" => PacketType::PktKvmHome,
        "kvm.release" => PacketType::PktKvmRelease,
        "kvm.accept" => PacketType::PktKvmAccept,
        "kvm.refuse" => PacketType::PktKvmRefuse,
        "kvm.layout" => PacketType::PktKvmLayout,
        "hello" => PacketType::PktHello,
        "welcome" => PacketType::PktWelcome,
        "pair.start" => PacketType::PktPairStart,
        "pair.nonce" => PacketType::PktPairNonce,
        "pair.reveal" => PacketType::PktPairReveal,
        "pair.confirm" => PacketType::PktPairConfirm,
        "pair.ok" => PacketType::PktPairOk,
        "pair.cancel" => PacketType::PktPairCancel,
        "ping" => PacketType::PktPing,
        "pong" => PacketType::PktPong,
        "bye" => PacketType::PktBye,
        "clip" => PacketType::PktClip,
        "clipboard.get" => PacketType::PktClipboardGet,
        "clipboard.set" => PacketType::PktClipboardSet,
        "screen.state" => PacketType::PktScreenState,
        "screen.ctl" => PacketType::PktScreenCtl,
        "audio.data" => PacketType::PktAudio,
        "files.batch" => PacketType::PktFilesBatch,
        "files.chunk" => PacketType::PktFilesChunk,
        "files.done" => PacketType::PktFilesDone,
        "file.offer" => PacketType::PktFileOffer,
        "file.accept" => PacketType::PktFileAccept,
        "file.refuse" => PacketType::PktFileRefuse,
        "file.end" => PacketType::PktFileEnd,
        "file.cancel" => PacketType::PktFileCancel,
        "file.pull" => PacketType::PktFilePull,
        "notif.policy" => PacketType::PktNotifPolicy,
        "notif.action" => PacketType::PktNotifAction,
        "chat" => PacketType::PktChat,
        "mesh.roster" => PacketType::PktMeshRoster,
        "mesh.hello" => PacketType::PktMeshHello,
        "terminal" => PacketType::PktTerminal,
        "apps.want" => PacketType::PktAppsWant,
        "apps.list" => PacketType::PktAppsList,
        "apps.launch" => PacketType::PktAppsLaunch,
        "shared.folder" => PacketType::PktSharedFolder,
        "rezume" => PacketType::PktRezume,
        "error" => PacketType::PktError,
        "ok" => PacketType::PktOk,
        // BS-31 full-vocabulary parity.
        "mesh.refused" => PacketType::PktMeshRefused,
        "kvm.displays" => PacketType::PktKvmDisplays,
        "clip.request" => PacketType::PktClipRequest,
        "clip.image" => PacketType::PktClipImage,
        "fclip.paste" => PacketType::PktFclipPaste,
        "clipboard.share" => PacketType::PktClipboardShare,
        "audio.policy" => PacketType::PktAudioPolicy,
        "files.ack" => PacketType::PktFilesAck,
        "media.audio" => PacketType::PktMediaAudio,
        "media.screen" => PacketType::PktMediaScreen,
        "phone.media.ctl" => PacketType::PktPhoneMediaCtl,
        "hub.policy" => PacketType::PktHubPolicy,
        "hub.set" => PacketType::PktHubSet,
        "hub.state" => PacketType::PktHubState,
        "rz.offer" => PacketType::PktRzOffer,
        "rz.take" => PacketType::PktRzTake,
        "gamepad.event" => PacketType::PktGamepadEvent,
        "probe" => PacketType::PktProbe,
        "notif" => PacketType::PktNotif,
        "notif.reply" => PacketType::PktNotifReply,
        "chat.conv" => PacketType::PktChatConv,
        "chat.want" => PacketType::PktChatWant,
        "terminal.key" => PacketType::PktTerminalKey,
        "terminal.ok" => PacketType::PktTerminalOk,
        "fs.do" => PacketType::PktFsDo,
        "fs.done" => PacketType::PktFsDone,
        "fs.expect" => PacketType::PktFsExpect,
        "fs.list" => PacketType::PktFsList,
        "fs.save" => PacketType::PktFsSave,
        "dev.do" => PacketType::PktDevDo,
        "window.handoff.offer" => PacketType::PktWindowHandoffOffer,
        "window.handoff.return" => PacketType::PktWindowHandoffReturn,
        "wifi" => PacketType::PktWifi,
        "beacon" => PacketType::PktBeacon,
        "home" => PacketType::PktHome,
        "obs" => PacketType::PktObs,
        "pair.sync" => PacketType::PktPairSync,
        _ => PacketType::PktUnspecified,
    }
}

fn apply_payload_to_wire(wire: &mut WireMessage, payload: PacketPayload) {
    use proto_gen::packet_payload::Body;
    let Some(body) = payload.body else { return };
    match body {
        Body::Hello(h) => {
            wire.t = "hello".to_string();
            wire.v = Some(h.version);
            wire.token = Some(h.auth_token);
            wire.fx = if h.fx { Some(1) } else { None };
            if !h.id.is_empty() { wire.id = Some(h.id); }
            wire.name = (!h.name.is_empty()).then_some(h.name);
            wire.os = (!h.os.is_empty()).then_some(h.os);
            wire.port = u16::try_from(h.port).ok().filter(|p| *p != 0);
            wire.mesh = Some(h.mesh);
            wire.sw = (h.sw > 0.0).then_some(h.sw);
            wire.sh = (h.sh > 0.0).then_some(h.sh);
            wire.fingerprint = (!h.fingerprint.is_empty()).then_some(h.fingerprint);
        }
        Body::Welcome(w) => {
            wire.t = "welcome".to_string();
            wire.v = Some(w.version);
            if !w.id.is_empty() { wire.id = Some(w.id); }
            wire.name = (!w.name.is_empty()).then_some(w.name);
            wire.os = (!w.os.is_empty()).then_some(w.os);
            wire.port = u16::try_from(w.port).ok().filter(|p| *p != 0);
            wire.role = (!w.role.is_empty()).then_some(w.role);
            wire.token = (!w.auth_token.is_empty()).then_some(w.auth_token);
            wire.sw = (w.sw > 0.0).then_some(w.sw);
            wire.sh = (w.sh > 0.0).then_some(w.sh);
            wire.fingerprint = (!w.fingerprint.is_empty()).then_some(w.fingerprint);
        }
        Body::Bye(_) => wire.t = "bye".to_string(),
        Body::Ping(_) => wire.t = "ping".to_string(),
        Body::Pong(_) => wire.t = "pong".to_string(),
        Body::PairStart(p) => wire.code = Some(p.code),
        Body::PairNonce(p) => wire.nonce = Some(p.nonce_hex),
        Body::PairReveal(p) => {
            wire.nonce = Some(p.nonce_hex);
            wire.commit = Some(p.commit_hex);
            wire.fingerprint = Some(p.fingerprint);
            wire.name = Some(p.name);
            wire.os = Some(p.os);
        }
        Body::PairConfirm(p) => wire.accept = Some(p.accept),
        Body::PairOk(p) => {
            wire.token = Some(p.token);
            wire.mac_id = Some(p.mac_id);
            wire.mac_name = Some(p.mac_name);
            wire.os = Some(p.os);
        }
        Body::PairCancel(p) => wire.why = Some(p.reason),
        Body::KvmInput(k) => {
            if let Some(inner) = k.event {
                match inner {
                    proto_gen::kvm_input::Event::Mm(m) => {
                        wire.t = "k.mm".to_string();
                        wire.dx = Some(m.dx);
                        wire.dy = Some(m.dy);
                    }
                    proto_gen::kvm_input::Event::Md(m) => {
                        wire.t = "k.md".to_string();
                        wire.b = Some(m.button);
                    }
                    proto_gen::kvm_input::Event::Mu(m) => {
                        wire.t = "k.mu".to_string();
                        wire.b = Some(m.button);
                    }
                    proto_gen::kvm_input::Event::Wh(w) => {
                        wire.t = "k.wh".to_string();
                        wire.dx = Some(w.delta);
                    }
                    proto_gen::kvm_input::Event::Kd(kd) => {
                        wire.t = "k.kd".to_string();
                        wire.vk = Some(kd.vk);
                        wire.mods = if kd.mods != 0 { Some(kd.mods) } else { None };
                    }
                    proto_gen::kvm_input::Event::Ku(ku) => {
                        wire.t = "k.ku".to_string();
                        wire.vk = Some(ku.vk);
                        wire.mods = if ku.mods != 0 { Some(ku.mods) } else { None };
                    }
                    proto_gen::kvm_input::Event::Kvk(kv) => {
                        wire.t = "k.kvk".to_string();
                        wire.vk = Some(kv.vk);
                        wire.ch = Some(kv.ch.clone());
                        wire.code = Some(kv.ch);
                        wire.im = Some(kv.im);
                        wire.mods = if kv.mods != 0 { Some(kv.mods) } else { None };
                    }
                    proto_gen::kvm_input::Event::Gesture(g) => {
                        wire.t = "k.gesture".to_string();
                        wire.k = Some(g.direction);
                    }
                }
            }
        }
        Body::KvmTake(k) => {
            wire.t = "kvm.take".to_string();
            wire.mouse = Some(k.mouse);
            wire.keyboard = Some(k.keyboard);
            wire.via = Some(k.via);
            wire.edge_at = Some(k.edge_at);
        }
        Body::KvmAccept(_) => wire.t = "kvm.accept".to_string(),
        Body::KvmRefuse(r) => {
            wire.t = "kvm.refuse".to_string();
            wire.why = Some(r.why);
        }
        Body::KvmRelease(_) => wire.t = "kvm.release".to_string(),
        Body::KvmHome(_) => wire.t = "kvm.home".to_string(),
        Body::KvmNext(n) => {
            wire.t = "kvm.next".to_string();
            wire.route = n.route.parse().ok();
            wire.to = Some(n.to);
            wire.edge_at = Some(n.offset);
        }
        Body::KvmLock(l) => {
            wire.t = "kvm.lock".to_string();
            wire.on = Some(l.on);
        }
        Body::KvmLayout(l) => {
            wire.t = "kvm.layout".to_string();
            wire.side = Some(l.side);
            wire.sw = Some(l.screen_w);
            wire.sh = Some(l.screen_h);
        }
        Body::ClipSet(c) => {
            wire.t = "clip".to_string();
            wire.text = Some(c.text);
            wire.ts = Some(c.timestamp);
            wire.o = Some(c.origin);
        }
        Body::ClipboardGet(_) => wire.t = "clipboard.get".to_string(),
        Body::ScreenState(s) => {
            wire.t = "screen.state".to_string();
            wire.on = Some(s.on);
            wire.mode = Some(s.mode);
            wire.remote = Some(s.remote);
        }
        Body::ScreenCtl(s) => {
            wire.t = "screen.ctl".to_string();
            wire.on = Some(s.share);
            wire.mode = Some(s.mode);
        }
        Body::FilesBatch(b) => {
            wire.t = "files.batch".to_string();
            wire.batch_id = Some(b.batch_id);
            wire.target = Some(b.target);
            wire.total_bytes = Some(b.total_bytes);
            wire.d = if b.direct_links.is_empty() {
                None
            } else {
                Some(b.direct_links)
            };
        }
        Body::FilesChunk(c) => {
            wire.t = "files.chunk".to_string();
            wire.batch_id = Some(c.batch_id);
            wire.file_id = Some(c.file_id);
            wire.offset = Some(c.offset);
            wire.len = Some(c.length);
            wire.sha256_chunk = Some(c.sha256_chunk);
            wire.target = Some(c.target);
        }
        Body::FilesDone(d) => {
            wire.t = "files.done".to_string();
            wire.batch_id = Some(d.batch_id);
            wire.file_id = Some(d.file_id);
            wire.sha256_total = Some(d.sha256_total);
            wire.path = Some(d.path);
            wire.error = Some(d.error_detail);
        }
        Body::FileOffer(f) => {
            wire.t = "file.offer".to_string();
            wire.file_id = Some(f.id);
            wire.name = Some(f.name);
            wire.size = Some(f.size);
            wire.drop = Some(f.drop);
            wire.batch = Some(f.batch);
            wire.rel = Some(f.rel_path);
            wire.index = Some(f.index);
            wire.count = Some(f.count);
        }
        Body::FileAccept(f) => {
            wire.t = "file.accept".to_string();
            wire.file_id = Some(f.id);
        }
        Body::FileRefuse(r) => {
            wire.t = "file.refuse".to_string();
            wire.file_id = Some(r.id);
            wire.why = Some(r.why);
        }
        Body::FileEnd(e) => {
            wire.t = "file.end".to_string();
            wire.file_id = Some(e.id);
            wire.sha256 = Some(e.sha256);
        }
        Body::FileCancel(c) => {
            wire.t = "file.cancel".to_string();
            wire.batch_id = Some(c.batch_id);
            wire.pause = Some(c.pause);
        }
        Body::FilePull(p) => {
            wire.t = "file.pull".to_string();
            wire.file_id = Some(p.id);
            wire.failed = Some(p.failed);
        }
        Body::NotifPolicy(n) => {
            wire.t = "notif.policy".to_string();
            wire.accept = Some(n.accept);
        }
        Body::NotifAction(a) => {
            wire.t = "notif.action".to_string();
            wire.id = Some(a.id);
            wire.text = Some(a.text);
        }
        Body::ChatMessage(c) => {
            wire.t = "chat".to_string();
            wire.id = Some(c.id);
            wire.text = Some(c.text);
            wire.ts = Some(c.timestamp);
        }
        Body::MeshRoster(r) => {
            wire.t = "mesh.roster".to_string();
            wire.peers = Some(r.peers);
        }
        Body::MeshHello(h) => {
            wire.t = "mesh.hello".to_string();
            wire.token = Some(h.token);
        }
        Body::TerminalRequest(t) => {
            wire.t = "terminal".to_string();
            wire.vk = Some(t.vk);
            wire.on = Some(t.down);
        }
        Body::AppsWant(_) => wire.t = "apps.want".to_string(),
        Body::AppsList(l) => {
            wire.t = "apps.list".to_string();
            wire.ok = Some(l.apps);
        }
        Body::AppsLaunch(l) => {
            wire.t = "apps.launch".to_string();
            wire.name = Some(l.name);
            wire.id = Some(l.id);
        }
        Body::SharedFolder(s) => {
            wire.t = "shared.folder".to_string();
            wire.on = Some(s.on);
            wire.port = Some(s.port as u16);
        }
        Body::RezumeAction(r) => {
            wire.t = "rezume".to_string();
            wire.on = Some(r.on);
        }
        Body::ErrorMsg(e) => {
            wire.t = "error".to_string();
            wire.code = Some(e.code);
            wire.error = Some(e.message);
        }
        Body::OkMsg(o) => {
            wire.t = "ok".to_string();
            wire.ok = Some(o.ok);
        }
        Body::MeshStamps(s) => {
            wire.t = "mesh.stamps".to_string();
            wire.d = Some(s.peers);
        }
        Body::MeshRefused(m) => {
            wire.t = "mesh.refused".to_string();
            wire.why = Some(m.why);
            wire.name = Some(m.name);
            wire.message = Some(m.message);
        }
        Body::RawJson(_) => {
            // Inbound RawJson is unwrapped by `envelope_to_wire` before we get here;
            // nothing to merge on the typed wire.
        }
        _ => {}
    }
}

fn wire_to_payload(wire: &WireMessage) -> PacketPayload {
    use proto_gen::packet_payload::Body;
    let body = match wire.t.as_str() {
        "hello" => Body::Hello(Hello {
            version: wire.v.unwrap_or(1),
            session_key: String::new(),
            resume: false,
            fx: wire.fx.unwrap_or(0) > 0,
            fx_plain: false,
            auth_token: match &wire.token { Some(value) => value.to_owned(), None => String::new() },
            id: wire.id.clone().unwrap_or_default(),
            name: wire.name.clone().unwrap_or_default(),
            os: wire.os.clone().unwrap_or_default(),
            port: wire.port.unwrap_or_default().into(),
            mesh: wire.mesh.unwrap_or(false),
            sw: wire.sw.unwrap_or_default(),
            sh: wire.sh.unwrap_or_default(),
            fingerprint: wire.fingerprint.clone().unwrap_or_default(),
        }),
        "welcome" => Body::Welcome(Welcome {
            version: wire.v.unwrap_or(1),
            session_key: String::new(),
            resumed: false,
            id: wire.id.clone().unwrap_or_default(),
            name: wire.name.clone().unwrap_or_default(),
            os: wire.os.clone().unwrap_or_default(),
            port: wire.port.unwrap_or_default().into(),
            role: wire.role.clone().unwrap_or_default(),
            auth_token: match &wire.token { Some(value) => value.to_owned(), None => String::new() },
            sw: wire.sw.unwrap_or_default(),
            sh: wire.sh.unwrap_or_default(),
            fingerprint: wire.fingerprint.clone().unwrap_or_default(),
        }),
        "bye" => Body::Bye(Bye {}),
        "ping" => Body::Ping(Ping { nonce: 0 }),
        "pong" => Body::Pong(Pong { nonce: 0 }),
        "k.mm" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Mm(MouseMove {
                dx: wire.dx.unwrap_or(0.0),
                dy: wire.dy.unwrap_or(0.0),
            })),
        }),
        "k.md" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Md(MouseButton {
                button: wire.b.unwrap_or(0),
            })),
        }),
        "k.mu" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Mu(MouseButton {
                button: wire.b.unwrap_or(0),
            })),
        }),
        "k.wh" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Wh(Wheel {
                delta: wire.dx.unwrap_or(0.0),
            })),
        }),
        "k.kd" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Kd(KeyDown {
                vk: wire.vk.unwrap_or(0),
                mods: wire.mods.unwrap_or(0),
            })),
        }),
        "k.ku" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Ku(KeyUp {
                vk: wire.vk.unwrap_or(0),
                mods: wire.mods.unwrap_or(0),
            })),
        }),
        "k.kvk" => Body::KvmInput(KvmInput {
            event: Some(proto_gen::kvm_input::Event::Kvk(KeyVk {
                vk: wire.vk.unwrap_or(0),
                ch: wire.ch.clone().unwrap_or_default(),
                im: wire.im.clone().unwrap_or_default(),
                mods: wire.mods.unwrap_or(0),
            })),
        }),
        "pair.start" => Body::PairStart(PairStart {
            code: wire.code.clone().unwrap_or_default(),
        }),
        "pair.nonce" => Body::PairNonce(PairNonce {
            nonce_hex: wire.nonce.clone().unwrap_or_default(),
        }),
        "pair.reveal" => Body::PairReveal(PairReveal {
            nonce_hex: wire.nonce.clone().unwrap_or_default(),
            commit_hex: wire.commit.clone().unwrap_or_default(),
            fingerprint: wire.fingerprint.clone().unwrap_or_default(),
            name: wire.name.clone().unwrap_or_default(),
            os: wire.os.clone().unwrap_or_default(),
        }),
        "pair.confirm" => Body::PairConfirm(PairConfirm {
            accept: wire.accept.unwrap_or(true),
        }),
        "pair.cancel" => Body::PairCancel(PairCancel {
            reason: wire.why.clone().unwrap_or_default(),
        }),
        "mesh.roster" => Body::MeshRoster(MeshRoster {
            peers: wire.peers.clone().unwrap_or_default(),
            members: vec![],
        }),
        "mesh.refused" => Body::MeshRefused(MeshRefused {
            why: wire.why.clone().unwrap_or_default(),
            name: wire.name.clone().unwrap_or_default(),
            message: wire.message.clone().unwrap_or_default(),
        }),
        "clip" => Body::ClipSet(ClipSet {
            text: wire.text.clone().unwrap_or_default(),
            timestamp: wire.ts.unwrap_or(0),
            origin: wire.o.clone().unwrap_or_default(),
            kind: wire.k.clone().unwrap_or_default(),
        }),
        "screen.state" => Body::ScreenState(ScreenState {
            on: wire.on.unwrap_or(false),
            mode: wire.mode.clone().unwrap_or_default(),
            remote: wire.remote.unwrap_or(false),
        }),
        // Lossless fallback: the whole WireMessage as JSON. Every wire type the mesh
        // dispatch understands — not just the ones modelled as a typed body — reaches
        // the other side byte-for-byte instead of degrading to an "UNKNOWN" error.
        _ => {
            let json = serde_json::to_vec(wire).unwrap_or_else(|_| b"{}".to_vec());
            Body::RawJson(RawJson { json })
        }
    };

    PacketPayload { body: Some(body) }
}

pub fn encode_payload(payload: &PacketPayload) -> Vec<u8> {
    let mut buf = Vec::with_capacity(payload.encoded_len());
    let _ = payload.encode(&mut buf);
    buf
}

fn pairing_prompt_open(phase: Option<&str>) -> bool {
    matches!(phase, Some(p) if p != "failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_round_trip_kvm_and_clip() {
        let mut mm = WireMessage::new("k.mm");
        mm.dx = Some(12.5);
        mm.dy = Some(-3.25);
        let env = wire_to_envelope(&mm, "local-1").expect("encode k.mm");
        assert_eq!(env.r#type, PacketType::PktKMm as i32);
        let decoded = envelope_to_wire(&env, "local-1", "Local", "AA:BB").expect("decode k.mm");
        assert_eq!(decoded.t, "k.mm");
        assert_eq!(decoded.dx, Some(12.5));
        assert_eq!(decoded.dy, Some(-3.25));

        let mut clip = WireMessage::new("clip");
        clip.text = Some("hello grpc".to_string());
        clip.ts = Some(42);
        let env_c = wire_to_envelope(&clip, "local-1").expect("encode clip");
        let dec_c = envelope_to_wire(&env_c, "local-1", "Local", "AA:BB").expect("decode clip");
        assert_eq!(dec_c.t, "clip");
        assert_eq!(dec_c.text.as_deref(), Some("hello grpc"));
        assert_eq!(dec_c.ts, Some(42));
    }

    #[test]
    fn unknown_packet_round_trips_all_wire_metadata() {
        let mut packet = WireMessage::new("future.packet");
        packet.id = Some("peer-7".into());
        packet.batch = Some("batch-9".into());
        packet.path = Some("/tmp/file".into());
        packet.extra.insert("futureField".into(), serde_json::json!({"nested": true}));
        let env = wire_to_envelope(&packet, "local-1").expect("encode future packet");
        let decoded = envelope_to_wire(&env, "local-1", "Local", "AA:BB").expect("decode future packet");
        assert_eq!(decoded.t, packet.t);
        assert_eq!(decoded.batch, packet.batch);
        assert_eq!(decoded.path, packet.path);
        assert_eq!(decoded.extra.get("futureField"), packet.extra.get("futureField"));
    }

    // BS-27 exit criteria: unauthenticated packets are rejected before dispatch.
    #[test]
    fn hello_without_token_returns_unauthenticated() {
        let state = AppState::new();
        let pending = Arc::new(RwLock::new(None));
        let outcome =
            grpc_auth::verify_beam_token("", &crate::transport::tls::LocalTlsIdentity::generate()
                .expect("identity")
                .fingerprint_sha256, &state, &pending);
        assert_eq!(outcome, AuthOutcome::Unauthenticated);
    }

    #[test]
    fn hello_with_wrong_token_is_rejected() {
        let identity =
            crate::transport::tls::LocalTlsIdentity::generate().expect("generate identity");
        let state = AppState::new();
        {
            let mut s = state.inner.write();
            s.paired = Some(crate::state::PairedPeer {
                mac_id: "macpro".to_string(),
                mac_name: "Mac Pro".to_string(),
                os: "macos".to_string(),
                address: None,
                token: Some("BEAM_AUTH_V1:real_secret:deadbeef".to_string()),
                tls_fingerprint: Some(identity.fingerprint_sha256.clone()),
            });
        }
        let pending = Arc::new(RwLock::new(None));
        let outcome =
            grpc_auth::verify_beam_token("BEAM_AUTH_V1:wrong:deadbeef", &identity.fingerprint_sha256, &state, &pending);
        assert!(matches!(outcome, AuthOutcome::Rejected(_)));
    }

    // BS-27 exit criteria: self-signed cert fingerprint mismatch drops the TLS connection.
    #[test]
    fn tls_fingerprint_mismatch_rejects_connection() {
        use crate::transport::tls::{create_pinned_client_config, LocalTlsIdentity};
        use rustls::pki_types::ServerName;
        use tokio_rustls::TlsConnector;

        crate::transport::tls::ensure_crypto_provider();

        let server_identity =
            LocalTlsIdentity::generate().expect("generate server identity for mismatch test");
        let client_cfg = Arc::new(create_pinned_client_config(
            // Completely wrong 32-byte hex fingerprint.
            "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99",
        ));
        let connector = TlsConnector::from(client_cfg);

        let server_cfg = Arc::new(server_identity.server_config().expect("server config"));
        let acceptor = tokio_rustls::TlsAcceptor::from(server_cfg);

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral listener");
            let addr = listener.local_addr().expect("local addr");

            let srv = tokio::spawn(async move {
                let mut accepted = 0u32;
                while accepted < 1 {
                    if let Ok((stream, _)) = listener.accept().await {
                        accepted += 1;
                        let acc = acceptor.clone();
                        tokio::spawn(async move {
                            let _ = acc.accept(stream).await;
                        });
                    }
                }
            });

            let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let name = ServerName::try_from("localhost").unwrap();
            let res = connector.connect(name, stream).await;
            assert!(res.is_err(), "fingerprint mismatch must drop the TLS connection");

            let _ = srv.await;
        });
    }
}
