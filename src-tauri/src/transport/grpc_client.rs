// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// gRPC client (tonic + HTTP/2) — Phase 3 transport dialer.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Endpoint;
use tonic::Request;

use crate::network::WireMessage;
use crate::proto::v1::glide_desk_control_client::GlideDeskControlClient;
use crate::proto::v1::packet_payload::Body;
use crate::proto::v1::{Envelope, Hello, PacketPayload, PacketType};
use crate::transport::grpc_server;
use crate::transport::tls::{self, ClientTransportDecision};

pub struct GrpcClient {
    pub local_id: String,
    pub local_name: String,
    pub peer_id: Arc<RwLock<Option<String>>>,
    pub authenticated: Arc<RwLock<bool>>,
    pub out_tx: mpsc::Sender<WireMessage>,
    pub peer_addr: String,
}

impl GrpcClient {
    /// Dial the peer over gRPC HTTP/2, send the HELLO envelope, and return the client
    /// together with the inbound `Envelope` streaming response so the caller can drive
    /// the receive loop and dispatch each inbound packet via `MeshServer::dispatch_incoming`.
    pub async fn dial(
        target_addr: &str,
        tls_fingerprint: Option<&str>,
        local_id: String,
        local_name: String,
        token: Option<&str>,
    ) -> Result<(Self, tonic::Streaming<Envelope>), String> {
        let decision = tls::decide_client_transport(target_addr, tls_fingerprint, false)?;

        let (host, port, expected_fingerprint) = match decision {
            ClientTransportDecision::Tls { host, port, expected_fingerprint, .. } => {
                let fingerprint = expected_fingerprint
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| "gRPC TLS requires a pinned certificate fingerprint".to_string())?;
                (host, port, fingerprint)
            }
            ClientTransportDecision::Plaintext { .. } => {
                return Err("plaintext requires WebSocket fallback".into());
            }
        };

        // TLS was selected above; using an http URI silently created a plaintext channel and
        // bypassed the pinned transport contract. Keep the scheme coupled to the decision.
        // The custom connector performs the pinned TLS handshake. The inner Endpoint URI is
        // intentionally HTTP so tonic does not wrap the already-secured stream a second time.
        let uri = format!("http://{}:{}", host, port);
        // The pin is mandatory before dialing. The custom connector below performs TLS even
        // though the inner URI is HTTP, avoiding tonic's inability to inject our leaf verifier.
        let tls_config = std::sync::Arc::new(tls::create_pinned_client_config(&expected_fingerprint));
        let endpoint = Endpoint::from_shared(uri)
            .map_err(|e| format!("invalid gRPC endpoint: {}", e))?
            .tcp_nodelay(true)
            .initial_connection_window_size(Some(grpc_server::INITIAL_CONNECTION_WINDOW_SIZE))
            .initial_stream_window_size(Some(grpc_server::INITIAL_STREAM_WINDOW_SIZE))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15));

        let connector = tower::service_fn(move |uri: http::Uri| {
            let tls_config = tls_config.clone();
            async move {
                let host = uri.host().ok_or_else(|| std::io::Error::new(
                    std::io::ErrorKind::InvalidInput, "gRPC URI has no host"))?;
                let port = uri.port_u16().unwrap_or(443);
                let stream = tokio::net::TcpStream::connect((host, port)).await?;
                stream.set_nodelay(true)?;
                let server_name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|_|
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid TLS server name"))?;
                let tls_stream = tokio_rustls::TlsConnector::from(tls_config)
                    .connect(server_name, stream).await
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls_stream))
            }
        });
        let channel = endpoint
            .connect_with_connector(connector)
            .await
            .map_err(|e| format!("gRPC pinned TLS dial failed: {}", e))?;
        let mut client = GlideDeskControlClient::new(channel)
            .max_decoding_message_size(grpc_server::MAX_DECODING_MESSAGE_SIZE)
            .max_encoding_message_size(grpc_server::MAX_ENCODING_MESSAGE_SIZE);

        let (env_tx, env_rx) = mpsc::channel::<Envelope>(2048);
        let (out_tx, mut out_rx) = mpsc::channel::<WireMessage>(2048);

        let hello_payload = PacketPayload {
            body: Some(Body::Hello(Hello {
                version: 1,
                session_key: String::new(),
                resume: false,
                fx: true,
                fx_plain: false,
                auth_token: token.map(str::to_string).unwrap_or_default(),
                id: local_id.clone(),
                name: local_name.clone(),
                os: std::env::consts::OS.to_string(),
                port: 0,
                mesh: true,
                sw: 0.0,
                sh: 0.0,
                fingerprint: String::new(),
            })),
        };
        let hello_env = Envelope {
            r#type: PacketType::PktHello.into(),
            version: 1,
            id: local_id.clone(),
            target: String::new(),
            payload: grpc_server::encode_payload(&hello_payload),
        };
        env_tx
            .send(hello_env)
            .await
            .map_err(|e| format!("gRPC hello send failed: {}", e))?;

        let response = client
            .session(Request::new(ReceiverStream::new(env_rx)))
            .await
            .map_err(|e| format!("gRPC session establishment failed: {}", e))?;
        let rx_stream = response.into_inner();

        // Spawn the outbound pump: WireMessage → Envelope → gRPC session RPC.
        let local_id_out = local_id.clone();
        let env_tx_out = env_tx.clone();
        tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                if let Ok(env) = grpc_server::wire_to_envelope(&msg, &local_id_out) {
                    if env_tx_out.send(env).await.is_err() {
                        break;
                    }
                }
            }
        });

        Ok((
            Self {
                local_id,
                local_name,
                peer_id: Arc::new(RwLock::new(None)),
                authenticated: Arc::new(RwLock::new(false)),
                out_tx,
                peer_addr: format!("{}:{}", host, port),
            },
            rx_stream,
        ))
    }

    pub fn sender(&self) -> mpsc::Sender<WireMessage> {
        self.out_tx.clone()
    }
}
