# GlideDesk gRPC Migration Plan (BS-25)
**Status:** In Progress — Architecture analysis complete, ready for phased implementation
**Port:** 47800 (preserved; gRPC over HTTP/2 on the same port)

---

## Current Architecture (Baseline)

### Control Channel
- `tokio-tungstenite` WebSocket on TCP port 47800
- TLS via `tokio-rustls` with self-signed certs + SHA-256 pinning (`transport/tls.rs`)
- Auth: `hello` / `welcome` handshake with `BEAM_AUTH_V1:<secret>:<fingerprint>` token
- JSON `WireMessage` (serde struct, ~100 fields) for every packet type
- Session-oriented: one `tokio_tungstenite::WebSocketStream` per peer

### Protocol Constants (`protocol.rs`)
| Constant | Value |
|---|---|
| `PORT` | 47800 |
| `DISCOVERY_PORT` | 47801 (UDP — unchanged) |
| `TIMEOUT_MS` | 8000 |
| `MAX_PAYLOAD` | 16 MiB |
| `FILE_CHUNK_BYTES` | 64 KiB |
| `FILE_MAX_BYTES` | 16 TiB |

### Message Families (WireMessage.t)
| Family | Types |
|---|---|
| KVM input | `k.mm`, `k.md`, `k.mu`, `k.wh`, `k.kd`, `k.ku`, `k.kp` |
| Handover | `kvm.take`, `kvm.next`, `kvm.home`, `kvm.release`, `kvm.accept`, `kvm.refuse` |
| Pairing | `pair.start`, `pair.nonce`, `pair.reveal`, `pair.confirm`, `pair.cancel`, `pair.ok` |
| Layout | `kvm.layout` |
| Clipboard | `clip`, `clipboard.*` |
| Screen | `screen.state`, `screen.ctl`, `screen.frame` |
| Audio | `audio.*` |
| Files (desktop) | `files.batch`, `files.chunk`, `files.done`, `file.offer`, `file.accept`, `file.refuse`, `file.cancel` |
| Files (phone) | `file.offer`, `file.chunk`, `file.end`, `file.accept`, `file.refuse`, `file.done`, `file.cancel`, `file.pull` |
| Notifications | `notif.*` |
| Chat | `chat.*` |
| Mesh | `mesh.*`, `mesh.roster`, `mesh.hello` |
| Heartbeat | `ping`, `pong` |
| Terminal | `terminal.*` |
| Discovery | `probe`, `beacon` (UDP — unchanged) |

### Key Risks Identified
1. **4 MiB gRPC default message size** — MAX_PAYLOAD=16 MiB and CLIP_IMAGE_MAX_BYTES=10 MiB both exceed this
2. **BLE/USB loopback** — current code forwards raw WS frames; HTTP/2 framing + flow control changes buffer behavior
3. **Android client parity** — Kotlin codegen must match Rust exactly; field names, enums, and defaults must agree
4. **WebSocket fallback** — keep behind feature flag until Phase 6 passes E2E
5. **File transfer chunking** — 64 KiB chunks over bidi-stream RPC, not unary; preserves backpressure semantics

---

## Phase 1 — Protobuf Schema & Codegen

### Files to create
| File | Purpose |
|---|---|
| `proto/glidedesk.proto` | Master schema — all WireMessage fields as protobuf |
| `proto/BUILD.bazel` (optional) | Bazel build for multi-language codegen |
| `build.rs` updates | `tonic_build` invocation for Rust codegen |
| `android/build.gradle.kts` updates | `protobuf-kotlin` + `grpc-okhttp` plugin |
| `.claude/` spec updates | Cross-language contract parity checks |

### Proto Design Decisions

**Envelope** — Replace `WireMessage.t: String` with proper enum:
```protobuf
enum PacketType {
  PKT_UNSPECIFIED = 0;
  PKT_K_MM = 1;           // mouse motion
  PKT_K_MD = 2;           // mouse down
  PKT_K_MU = 3;           // mouse up
  PKT_K_WH = 4;           // wheel
  PKT_K_KD = 5;           // key down
  PKT_KU = 6;             // key up
  PKT_KVK = 7;            // key with vk+ch
  PKT_GESTURE = 8;
  PKT_KVM_CAPS = 9;
  PKT_KVM_LOCK = 10;
  PKT_KVM_TAKE = 11;
  PKT_KVM_NEXT = 12;
  PKT_KVM_HOME = 13;
  PKT_KVM_RELEASE = 14;
  PKT_KVM_ACCEPT = 15;
  PKT_KVM_REFUSE = 16;
  PKT_KVM_LAYOUT = 17;
  PKT_HELLO = 18;
  PKT_WELCOME = 19;
  PKT_PAIR_START = 20;
  PKT_PAIR_NONCE = 21;
  PKT_PAIR_REVEAL = 22;
  PKT_PAIR_CONFIRM = 23;
  PKT_PAIR_CANCEL = 24;
  PKT_PAIR_OK = 25;
  PKT_PING = 26;
  PKT_PONG = 27;
  PKT_BYE = 28;
  PKT_CLIP = 29;
  PKT_CLIPBOARD_GET = 30;
  PKT_CLIPBOARD_SET = 31;
  PKT_SCREEN_STATE = 32;
  PKT_SCREEN_CTL = 33;
  PKT_AUDIO = 34;
  PKT_FILES_BATCH = 35;
  PKT_FILES_CHUNK = 36;
  PKT_FILES_DONE = 37;
  PKT_FILE_OFFER = 38;
  PKT_FILE_ACCEPT = 39;
  PKT_FILE_REFUSE = 40;
  PKT_FILE_END = 41;
  PKT_FILE_CANCEL = 42;
  PKT_FILE_PULL = 43;
  PKT_NOTIF_POLICY = 44;
  PKT_NOTIF_ACTION = 45;
  PKT_CHAT = 46;
  PKT_MESH_ROSTER = 47;
  PKT_MESH_HELLO = 48;
  PKT_TERMINAL = 49;
  PKT_APPS_WANT = 50;
  PKT_APPS_LIST = 51;
  PKT_APPS_LAUNCH = 52;
  PKT_SHARED_FOLDER = 53;
  PKT_REZUME = 54;
  PKT_ERROR = 55;
  PKT_OK = 56;
}
```

**Well-known fields** — Common header in every message:
```protobuf
message Envelope {
  PacketType type = 1;
  uint32 version = 2;       // v = 1
  string id = 3;            // session / device id
  string target = 4;        // d: destination list
  bytes payload = 5;        // typed sub-message (see below)
}
```

**Typed payloads** — Oneof per family:
```protobuf
message PacketPayload {
  oneof body {
    KvmLayout layout = 1;
    PairStart pair_start = 2;
    PairNonce pair_nonce = 3;
    PairReveal pair_reveal = 4;
    PairConfirm pair_confirm = 5;
    PairOk pair_ok = 6;
    ClipSet clip_set = 7;
    ClipboardGet clipboard_get = 8;
    ScreenState screen_state = 9;
    AudioFrame audio_frame = 10;
    FilesBatch files_batch = 11;
    FilesChunk files_chunk = 12;
    FilesDone files_done = 13;
    FileOffer file_offer = 14;
    FileAccept file_accept = 15;
    FileRefuse file_refuse = 16;
    FileEnd file_end = 17;
    FileCancel file_cancel = 18;
    NotifPolicy notif_policy = 19;
    NotifAction notif_action = 20;
    ChatMessage chat_message = 21;
    MeshRoster mesh_roster = 22;
    MeshHello mesh_hello = 23;
    TerminalRequest terminal_request = 24;
    AppsWant apps_want = 25;
    AppsList apps_list = 26;
    AppsLaunch apps_launch = 27;
    SharedFolder shared_folder = 28;
    RezumeAction rezume_action = 29;
    ErrorMsg error_msg = 30;
    Hello hello = 31;
    Welcome welcome = 32;
    KvmInput kvm_input = 33;
    MeshStamps mesh_stamps = 34;
    FilePull file_pull = 35;
    // Raw extras for forward-compat
    map<string, bytes> extra = 36;
  }
}
```

**KVM input** — The hot path; must be compact:
```protobuf
message KvmInput {
  oneof event {
    MouseMove mm = 1;
    MouseButton md = 2;
    MouseButton mu = 3;
    Wheel wh = 4;
    KeyDown kd = 5;
    KeyUp ku = 6;
    KeyVk kvk = 7;
    Gesture gesture = 8;
  }
}
message MouseMove { double dx = 1; double dy = 2; }
message MouseButton { int32 button = 1; }
message Wheel { double delta = 1; }
message KeyDown { uint32 vk = 1; optional uint32 mods = 2; }
message KeyUp { uint32 vk = 1; optional uint32 mods = 2; }
message KeyVk { uint32 vk = 1; string ch = 2; string im = 3; uint32 mods = 4; }
message Gesture { string direction = 1; }
```

**File transfer** — Stream via bidi-stream, not unary (avoids 4 MiB limit):
```protobuf
service FileTransfer {
  rpc Transfer(stream FileChunk) returns (stream FileAck);
}
message FileChunk {
  string batch_id = 1;
  string file_id = 2;
  uint64 offset = 3;
  uint32 seq = 4;
  bytes data = 5;
  bytes sha256 = 6;
  bool last = 7;
}
message FileAck {
  string batch_id = 1;
  string file_id = 2;
  uint64 offset = 3;
  bool accepted = 4;
}
```

**Control channel** — Unary + server-streaming:
```protobuf
service GlideDeskControl {
  // Bidirectional streaming for the control channel (replaces WebSocket)
  rpc Session(stream Envelope) returns (stream Envelope);

  // Large-screen frame streaming (separate from control)
  rpc ScreenStream(stream ScreenFrame) returns (stream StreamAck);

  // Audio streaming
  rpc AudioStream(stream AudioChunk) returns (stream AudioAck);
}
```

### Codegen Targets
- **Rust:** `tonic_build::configure().build_server(true).build_client(true).out_dir("src/proto")` — generates `glidedesk.rs`
- **Kotlin (Android):** `protobuf-kotlin` + `grpc-okhttp` plugin in `android/build.gradle.kts`
- **Cross-language parity test:** Extend `constants_agree` test to include proto field numbers

### Dependencies to add (Cargo.toml)
```toml
tonic = { version = "0.12", features = ["tls", "tls-roots", "transport"] }
prost = "0.13"
prost-types = "0.13"
bytes = "1"
http = "1"
http-body-util = "0.1"
hyper-util = { version = "0.1", features = ["tokio", "server-auto", "client-legacy"] }
h2 = { version = "0.4", features = ["unstable"] }  # for increased max frame size
```

---

## Phase 2 — Rust gRPC Server & TLS Pinning

### New file: `src-tauri/src/transport/grpc_server.rs`

**Dual-transport flag** — configurable via `AppState.net.grpc_only`:
```rust
pub struct GrpcServer {
    app: AppHandle,
    state: AppState,
    tls_identity: Arc<crate::transport::tls::LocalTlsIdentity>,
    port: u16,
}
```

**Server startup** — Replace `MeshServer::start` with `GrpcServer::start`:
```rust
impl GrpcServer {
    pub fn start(self: Arc<Self>) {
        tauri::async_runtime::spawn(async move {
            if let Err(e) = self.run().await { ... }
        });
    }

    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let identity = self.tls_identity.server_config()?;
        let tls_acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(identity));

        // ALPN: h2 for gRPC
        let mut tls_config = (*self.tls_identity.server_config()?).clone();
        tls_config.alpn_protocols = vec![b"h2".to_vec()];

        let addr = SocketAddr::from(([0, 0, 0, 0], self.port));
        let incoming = {
            let config = Arc::new(tls_config);
            let tls_incoming = TlsAcceptor::from(config).accept(stream)
                .then(|r| async move { r.map(|s| ServerStream::Tls(s)).map_err(|e| e.into()) });
            // Also accept plaintext if allow_plaintext
            Pin::from(Box::pin(tls_incoming))
        };

        let router = tonic::transport::Server::builder()
            .add_service(GlideDeskControlServer::new(ControlServiceImpl::new(...)))
            .add_service(FileTransferServer::new(FileTransferServiceImpl::new(...)))
            .add_service(ScreenStreamServer::new(ScreenStreamServiceImpl::new(...)))
            .add_service(AudioStreamServer::new(AudioStreamServiceImpl::new(...)))
            .into_service();

        // ... serve via hyper
    }
}
```

**Auth interceptor** — Default-deny, same BEAM_AUTH_V1 handshake:
```rust
#[tonic::async_trait]
impl GlideDeskControl for ControlServiceImpl {
    type SessionStream = Pin<Box<dyn Stream<Item = Result<Envelope, Status>> + Send + 'static>>;

    async fn session(&self, req: Request<Streaming<Envelope>>) -> Result<Response<Self::SessionStream>, Status> {
        let peer = req.remote_addr();
        let mut incoming = req.into_inner();
        let (out_tx, out_rx) = mpsc::channel(2048);

        // Check auth on first message
        let first = match incoming.next().await {
            Some(Ok(env)) => env,
            _ => return Err(Status::unauthenticated("no hello")),
        };

        let session = match self.authenticate(first, peer).await {
            Ok(s) => s,
            Err(e) => return Err(Status::unauthenticated(e)),
        };

        // Spawn read pump
        let app = self.app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(Ok(env)) = incoming.next().await {
                Self::dispatch_incoming(env, &app, &session).await;
            }
        });

        // Return write pump
        let output = tokio_stream::wrappers::ReceiverStream::new(out_rx);
        Ok(Response::new(Box::pin(output)))
    }
}
```

**Message size limits** — Raise gRPC defaults:
```rust
// In server builder:
let router = Server::builder()
    .initial_stream_window_size(Some(4 * 1024 * 1024))   // 4 MiB HTTP/2 flow control
    .initial_connection_window_size(Some(16 * 1024 * 1024)) // 16 MiB
    .add_service(...);

// Per-RPC send/recv limits (override 4 MiB default):
// For KVM (small messages): keep default
// For file chunks (up to 16 MiB):
Server::builder()
    .max_frame_size(16 * 1024 * 1024)  // 16 MiB
```

**Auth flow (unchanged semantics):**
1. Client sends `Hello` envelope with `token` (BEAM_AUTH_V1)
2. Server verifies against stored pairing
3. Server sends `Welcome` + `pair.ok` on success
4. Unauthenticated: default-deny for everything except `pair.start`, `pair.nonce`, `pair.reveal`, `pair.confirm`, `pair.cancel`

### Migration of existing `dispatch_incoming`
- Copy the existing `dispatch_incoming` logic (lines 2169–2900+) verbatim
- Replace `serde_json::from_str::<WireMessage>` with `prost::Message::decode` or manual enum dispatch
- Replace `serde_json::to_string` + `write.send(Message::Text(...))` with `out_tx.send(Envelope { ... }).await`

---

## Phase 3 — Rust gRPC Client & Transport Routing

### New file: `src-tauri/src/transport/grpc_client.rs`

```rust
pub struct GrpcClient {
    channel: tonic::transport::Channel,
    local_id: String,
    peer_id: Arc<RwLock<Option<String>>>,
    authenticated: Arc<RwLock<bool>>,
    out_tx: mpsc::Sender<Envelope>,
    session: Option<tonic::Response<Self::SessionStream>>,
}
```

### Transport routing (`transport/route.rs` update)
```rust
pub enum TransportKind {
    Grpc,
    WebSocket,   // fallback
}

pub fn select_transport(state: &AppState) -> TransportKind {
    if state.net.grpc_preferred && peer_supports_grpc() {
        TransportKind::Grpc
    } else {
        TransportKind::WebSocket
    }
}
```

**Client dial** — Replaces `dial_peer_client`:
```rust
pub async fn dial_grpc(
    target: &str,
    fingerprint: Option<&str>,
) -> Result<GrpcClient, String> {
    let decision = crate::transport::tls::decide_client_transport(target, fingerprint, false)?;

    match decision {
        ClientTransportDecision::Tls { host, port, expected_fingerprint, .. } => {
            let tls = crate::transport::tls::create_pinned_client_config_with_peer(
                expected_fingerprint.as_deref().unwrap_or(""), None, None
            );
            let endpoint = Endpoint::from(format!("https://{}:{}", host, port))
                .tls_config(TlsChannel::new().rustls_client_config(tls).domain_name("glidedesk.local")?)
                .tcp_nodelay(true)
                .initial_connection_window_size(16 * 1024 * 1024)
                .initial_stream_window_size(4 * 1024 * 1024);

            let channel = endpoint.connect().await?;
            let mut client = GlideDeskControlClient::new(channel);
            let session = client.session(Request::new(Stream::empty())).await?;

            // Send hello in the stream
            let (mut tx, rx) = session.into_inner().split();
            // ...

            Ok(GrpcClient { channel, ... })
        }
        ClientTransportDecision::Plaintext { ws_url, .. } => {
            // Fall through to WebSocket dial_peer_client
            Err("plaintext requires WebSocket fallback".into())
        }
    }
}
```

---

## Phase 4 — Android gRPC Client

### New files
| File | Purpose |
|---|---|
| `android/app/src/main/java/com/glidedesk/android/grpc/GrpcSession.kt` | gRPC channel + session management |
| `android/app/src/main/java/com/glidedesk/android/grpc/GrpcBridge.kt` | Maps gRPC envelopes to existing Android UI events |
| `android/proto/` (generated) | Protobuf/Kotlin codegen output |

### Key Android changes
- Replace `Link.kt` WebSocket (`OkHttp WS`) with `grpc-okhttp` channel
- Certificate pinning: `OkHttp` interceptor that hashes server cert SHA-256, same `BEAM_AUTH_V1` token
- Reconnect/resume: `ManagedChannel` with `IdleChannel` + exponential backoff
- File transfers: bidi-stream `FileTransfer/Transfer` instead of WebSocket JSON chunks
- Screen frames: bidi-stream `ScreenStream` instead of base64 over WS

### Android dependency additions (`android/build.gradle.kts`)
```kotlin
dependencies {
    implementation("io.grpc:grpc-okhttp:1.62.0")
    implementation("io.grpc:grpc-protobuf-lite:1.62.0")
    implementation("io.grpc:grpc-kotlin-stub:1.4.0")
    implementation("com.google.protobuf:protobuf-kotlin:3.25.3")
}
protobuf {
    protoc { artifact = "com.google.protobuf:protoc:3.25.3" }
}
```

---

## Phase 5 — BLE/USB Loopback & Payload Limits

### Problem
Current BLE/USB transports forward raw WebSocket frames. gRPC uses HTTP/2 frames with length prefixes, HPACK headers, and flow control windows — all of which change buffer behavior on slow links.

### Mitigations
1. **BLE framing test:** bench on real hardware; `BLE_TIMEOUT_MS=20000` must cover worst-case HTTP/2 handshake + first stream
2. **HTTP/2 max frame size:** raise from default 16 KiB to 64 KiB via `SETTINGS_MAX_FRAME_SIZE` (already matches `FILE_CHUNK_BYTES`)
3. **Stream window sizing:** `initial_connection_window_size(16 MiB)` prevents premature backpressure on BLE
4. **Chunked file streaming:** use bidi-stream `FileTransfer/Transfer` so the transport never buffers a full 16 MiB message
5. **Large clipboard images (10 MiB):** stream as bidi-stream `ClipboardImage/Stream` instead of unary message

### BLE loopback transport (`transport/bt.rs`)
- Minimal change: instead of `ws.send(Message::Binary(frame))`, write HTTP/2 frames to the pipe
- `hyper-util::server::auto::Builder` handles framing automatically
- Key: disable Nagle's algorithm on the BLE socket (already done via `set_nodelay`)

---

## Phase 6 — Parity, E2E Tests & Cutover

### Parity checks
| Check | Tool |
|---|---|
| Rust proto ↔ Kotlin proto | CI test: proto field numbers match |
| Rust proto ↔ JS protocol constants | Extend `constants_agree` test |
| Command parity (JS → Rust) | `verify-bridge-parity.js` (unchanged) |
| Event parity (Rust → JS) | `npm run test:js` (unchanged) |

### E2E suite additions
| Test | What it validates |
|---|---|
| `grpc_hello_welcome` | Full handshake + auth over gRPC |
| `grpc_kvm_stream` | Mouse motion latency over bidi-stream vs WebSocket |
| `grpc_file_transfer_16mb` | 16 MiB file over bidi-stream FileTransfer |
| `grpc_clip_image_10mb` | 10 MiB clipboard image over gRPC |
| `grpc_dual_transport` | Fallback from gRPC to WebSocket on TLS failure |
| `grpc_ble_loopback` | BLE USB forward with HTTP/2 framing |

### Cutover procedure
1. **Dual-transport mode** (default): try gRPC first, fall back to WebSocket on failure
2. Run full test suite + E2E for 2 weeks
3. Set `grpc_only = true` in AppState (opt-in)
4. Deprecate WebSocket: keep `MeshServer` behind `#[cfg(feature = "ws-fallback")]`
5. After stable period: remove `tokio-tungstenite` dependency entirely

### Feature flag
```rust
// In AppState/net:
pub grpc_preferred: bool,
pub grpc_only: bool,
```
Default: `grpc_preferred=true`, `grpc_only=false` on new installs. Existing installs: `grpc_preferred=false` until they opt in.

---

## File Inventory Summary

### New files
```
proto/glidedesk.proto
src-tauri/src/transport/grpc_server.rs
src-tauri/src/transport/grpc_client.rs
src-tauri/src/proto/glidedesk.rs          (generated)
src-tauri/src/grpc_auth.rs                 (BEAM_AUTH_V1 interceptor)
android/app/src/main/java/.../grpc/GrpcSession.kt
android/app/src/main/java/.../grpc/GrpcBridge.kt
android/proto/                             (generated)
```

### Files to modify
```
src-tauri/Cargo.toml                       (add tonic, prost, h2, bytes, hyper-util)
src-tauri/src/main.rs                      (register GrpcServer alongside MeshServer)
src-tauri/src/network.rs                   (transport routing: gRPC vs WS)
src-tauri/src/commands.rs                  (unchanged — Tauri bridge stays the same)
src-tauri/src/protocol.rs                  (add proto field parity tests)
src-tauri/src/transport/tls.rs             (ensure ALPN h2 in server_config)
src-tauri/src/transport/route.rs           (add transport selection logic)
src-tauri/src/transport/transfer.rs        (use bidi-stream for large files)
android/build.gradle.kts                   (add protobuf + grpc plugins)
.ui/shared/tauri-bridge.js                  (unchanged — bridge layer is transport-agnostic)
```

### Files to deprecate (Phase 6)
```
src-tauri/src/network.rs  — MeshServer (behind feature flag)
src-tauri/Cargo.toml      — remove tokio-tungstenite
```

---

## Risk Register

| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| gRPC message size exceeded (16 MiB) | High | High | Bidi-stream files; raise `max_frame_size` |
| BLE latency spike with HTTP/2 | Medium | High | Bench on hardware; tune flow control windows |
| Proto drift (Rust vs Kotlin) | Medium | Medium | CI test comparing field numbers |
| TLS cert compatibility | Low | High | Same `transport/tls.rs` identity; only wire format changes |
| WebView JS bridge breakage | Low | High | Bridge is transport-agnostic; zero JS changes needed |
| Android Kotlin codegen issues | Medium | Medium | `protobuf-kotlin` stable; test generated stubs |
| Screen frame backpressure | Medium | Medium | Separate `ScreenStream` service with its own flow control |
