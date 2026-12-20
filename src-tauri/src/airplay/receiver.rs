// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// AirPlay receiver: RTSP pairing + HTTP POST /streaming control state machine.

use std::collections::HashMap;
use std::str::FromStr;

use crate::airplay::{AirPlayDevice, AirPlayError, StreamStatus};
use crate::airplay::discovery::DiscoveredService;

pub const AIRPLAY_PORT: u16 = 7000;
pub const RTSP_METHOD: &str = "POST /streaming";

#[derive(Debug, Clone)]
pub struct PairingContext {
    pub device: AirPlayDevice,
    pub client_process_name: String,
    pub client_ip: String,
    pub content_hash: Option<String>,
    pub session_id: Option<String>,
    pub timing_port: u16,
    pub control_port: u16,
}

impl PairingContext {
    pub fn new(device: AirPlayDevice, client_ip: String) -> Self {
        Self {
            device,
            client_process_name: "AirPlay".into(),
            client_ip,
            content_hash: None,
            session_id: None,
            timing_port: 6001,
            control_port: 6002,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SessionState {
    Idle,
    Pairing(PairingContext),
    Active {
        device: AirPlayDevice,
        session_id: String,
        timing_port: u16,
        control_port: u16,
    }
}

impl SessionState {
    pub fn is_pairing(&self) -> bool {
        matches!(self, SessionState::Pairing(_))
    }

    pub fn is_active(&self) -> bool {
        matches!(self, SessionState::Active { .. })
    }
}

#[derive(Clone)]
pub struct AirPlayReceiver {
    state: std::sync::Arc<parking_lot::Mutex<SessionState>>,
}

impl AirPlayReceiver {
    pub fn new() -> Self {
        Self {
            state: std::sync::Arc::new(parking_lot::Mutex::new(SessionState::Idle)),
        }
    }

    pub fn begin_pairing(&self, device: AirPlayDevice, client_ip: String) {
        let ctx = PairingContext::new(device, client_ip);
        *self.state.lock() = SessionState::Pairing(ctx);
    }

    pub fn state(&self) -> SessionState {
        self.state.lock().clone()
    }

    pub fn has_active_session(&self) -> bool {
        matches!(&*self.state.lock(), SessionState::Active { .. })
    }

    pub fn stop_session(&self) {
        *self.state.lock() = SessionState::Idle;
    }

    /// Parse a minimal AirPlay HTTP header blob into a HashMap.
    pub fn parse_headers(raw: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                out.insert(k.trim().to_lowercase(), v.trim().to_string());
            }
        }
        out
    }

    /// Produce the Content-Hash header from a pairing context.
    pub fn content_hash(&self) -> Option<String> {
        match &*self.state.lock() {
            SessionState::Pairing(ctx) => ctx.content_hash.clone(),
            _ => None,
        }
    }

    /// Build a pairing response body (binary plist when full,
    /// JSON fallback for testing).
    pub fn build_pairing_response(&self, fmt: PairingFormat) -> Result<Vec<u8>, AirPlayError> {
        match fmt {
            PairingFormat::Plist => {
                #[cfg(feature = "plist-encode")]
                {
                    use plist::Value;
                    let mut map = std::collections::HashMap::new();
                    map.insert("status".into(), Value::Integer(200.into()));
                    map.insert("session-id".into(), Value::String("session".into()));
                    let buf = Vec::new();
                    let mut encoder = plist::Encoder::new(buf);
                    encoder.encode_value(&Value::Dictionary(map))
                        .map_err(|e| AirPlayError::Pairing(format!("plist encode: {e}")))?;
                    Ok(encoder.into_output().to_vec())
                }
                #[cfg(not(feature = "plist-encode"))]
                Ok(Self::pairing_json_body())
            }
            PairingFormat::Json => Ok(Self::pairing_json_body()),
        }
    }

    fn pairing_json_body() -> Vec<u8> {
        serde_json::json!({
            "status": 200,
            "session-id": "session",
        }).to_string().into_bytes()
    }

    /// Transition pairing -> active once the session has been negotiated.
    pub fn activate(&self, session_id: impl Into<String>) {
        let mut st = self.state.lock();
        if let SessionState::Pairing(ctx) = &*st {
            let SessionState::Pairing(ctx) = std::mem::replace(
                &mut *st,
                SessionState::Idle,
            ) else { unreachable!() };
            *st = SessionState::Active {
                device: ctx.device.clone(),
                session_id: session_id.into(),
                timing_port: ctx.timing_port,
                control_port: ctx.control_port,
            };
        }
    }

    /// Build the RTSP /streaming control body.
    pub fn build_streaming_control(
        &self,
        latencies: Option<(u32, u32)>,
    ) -> Result<Vec<u8>, AirPlayError> {
        let body = serde_json::json!({
            "latency": latencies.unwrap_or((100, 100)),
            "session-id": match &*self.state.lock() {
                SessionState::Active { session_id, .. } => session_id.as_str(),
                _ => return Err(AirPlayError::Rtsp("no active session".into())),
            },
        });
        Ok(body.to_string().into_bytes())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum PairingFormat {
    Plist,
    Json,
}

impl Default for AirPlayReceiver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_starts_idle() {
        let r = AirPlayReceiver::new();
        match r.state() { SessionState::Idle => {} other => panic!("expected Idle got {:?}", other) };
    }

    #[test]
    fn pairing_transitions_state() {
        let r = AirPlayReceiver::new();
        let dev = AirPlayDevice {
            name: "TV".into(), host: "1.2.3.4".into(), port: 7000,
            mac: None, model: None, source_version: None, status_flags: None,
            features: None, supports_video: false, supports_audio: true, supports_encrypted: false,
        };
        r.begin_pairing(dev, "10.0.0.5".into());
        assert!(r.state().is_pairing());
        assert!(!r.has_active_session());
    }

    #[test]
    fn active_session_is_detected() {
        let r = AirPlayReceiver::new();
        *r.state.lock() = SessionState::Active {
            device: AirPlayDevice {
                name: "TV".into(), host: "1.2.3.4".into(), port: 7000,
                mac: None, model: None, source_version: None, status_flags: None,
                features: None, supports_video: true, supports_audio: true, supports_encrypted: false,
            },
            session_id: "abc".into(),
            timing_port: 6001,
            control_port: 6002,
        };
        assert!(r.has_active_session());
    }

    #[test]
    fn stop_session_returns_to_idle() {
        let r = AirPlayReceiver::new();
        *r.state.lock() = SessionState::Active {
            device: AirPlayDevice { name: "TV".into(), host: "1.2.3.4".into(), port: 7000,
                mac: None, model: None, source_version: None, status_flags: None,
                features: None, supports_video: true, supports_audio: true, supports_encrypted: false },
            session_id: "x".into(), timing_port: 6001, control_port: 6002,
        };
        r.stop_session();
        match r.state() { SessionState::Idle => {} other => panic!("expected Idle got {:?}", other) };
    }

    #[test]
    fn parse_headers_extracts_lowercase_keys() {
        let hdrs = AirPlayReceiver::parse_headers("Content-Type: application/x-apple-binary-plist\nApple-Device-ID: abc123\n");
        assert_eq!(hdrs.get("content-type").map(String::as_str), Some("application/x-apple-binary-plist"));
        assert_eq!(hdrs.get("apple-device-id").map(String::as_str), Some("abc123"));
        assert!(hdrs.get("missing").is_none());
    }

    #[test]
    fn activate_transitions_pairing_to_active() {
        let r = AirPlayReceiver::new();
        let dev = AirPlayDevice { name: "TV".into(), host: "1.2.3.4".into(), port: 7000,
            mac: None, model: None, source_version: None, status_flags: None,
            features: None, supports_video: false, supports_audio: true, supports_encrypted: false };
        r.begin_pairing(dev, "10.0.0.5".into());
        r.activate("sess-123");
        match r.state() {
            SessionState::Active { session_id, timing_port, control_port, .. } => {
                assert_eq!(session_id, "sess-123");
                assert_eq!(timing_port, 6001);
                assert_eq!(control_port, 6002);
            }
            other => panic!("expected Active, got {:?}", other),
        }
    }

    #[test]
    fn build_pairing_response_json() {
        let r = AirPlayReceiver::new();
        let body = r.build_pairing_response(PairingFormat::Json).unwrap();
        let s = String::from_utf8(body).unwrap();
        assert!(s.contains("\"status\":200"));
    }

    #[test]
    fn streaming_control_requires_active_session() {
        let r = AirPlayReceiver::new();
        assert!(r.build_streaming_control(None).is_err());
    }
}
