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

use crate::network::{HeartbeatTracker, WireMessage};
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
    pub async fn dial(
        target_addr: &str,
        tls_fingerprint: Option<&str>,
        local_id: String,
        local_name: String,
        token: Option<&str>,
    ) -> Result<Self, String> {
        let decision = tls::decide_client_transport(target_addr, tls_fingerprint, false)?;

        let (host, port) = match decision {
            ClientTransportDecision::Tls { host, port, .. } => (host, port),
            ClientTransportDecision::Plaintext { .. } => {
                return Err("plaintext requires WebSocket fallback".into());
            }
        };

        let uri = format!("http://{}:{}", host, port);
        let endpoint = Endpoint::from_shared(uri)
            .map_err(|e| format!("invalid gRPC endpoint: {}", e))?
            .tcp_nodelay(true)
            .initial_connection_window_size(Some(grpc_server::INITIAL_CONNECTION_WINDOW_SIZE))
            .initial_stream_window_size(Some(grpc_server::INITIAL_STREAM_WINDOW_SIZE))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15));

        let channel = endpoint
            .connect()
            .await
            .map_err(|e| format!("gRPC dial failed: {}", e))?;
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
        let mut rx_stream = response.into_inner();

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

        tokio::spawn(async move {
            let mut tracker = HeartbeatTracker::new();
            while let Some(result) = rx_stream.next().await {
                match result {
                    Ok(_envelope) => {
                        tracker.record_ping();
                    }
                    Err(e) => {
                        log::warn!("[GrpcClient] Stream error: {}", e);
                        break;
                    }
                }
            }
        });

        Ok(Self {
            local_id,
            local_name,
            peer_id: Arc::new(RwLock::new(None)),
            authenticated: Arc::new(RwLock::new(false)),
            out_tx,
            peer_addr: format!("{}:{}", host, port),
        })
    }

    pub fn sender(&self) -> mpsc::Sender<WireMessage> {
        self.out_tx.clone()
    }
}
