// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// WDA HTTP client: session lifecycle, element lookup, tap/swipe/type/button.
// Transports:
//   - usbmuxd (TCP localhost 27015 → forwarded from USB device)
//   - Wi-Fi HTTP (direct to WDA listen port on device)

use std::sync::Arc;
use parking_lot::Mutex;

use crate::wda::protocol::{
    WdaAction, WdaButton, WdaCapabilities, WdaCreateSessionRequest, WdaElementQuery,
    WdaEndpoint, WdaOrientation, WdaStatus,
};

#[derive(Debug, thiserror::Error)]
pub enum WdaError {
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("WDA responded with error: {0}")]
    Remote(String),
    #[error("device not connected: {0}")]
    NotConnected(String),
    #[error("no active session")]
    NoSession,
    #[error("element not found")]
    ElementNotFound,
    #[error("serialisation error: {0}")]
    Serde(String),
    #[error("transport unavailable: {0}")]
    Transport(String),
}

impl WdaError {
    pub fn http(e: reqwest::Error) -> Self { Self::Http(e.to_string()) }
    pub fn remote(s: impl Into<String>) -> Self { Self::Remote(s.into()) }
    pub fn not_connected(s: impl Into<String>) -> Self { Self::NotConnected(s.into()) }
    pub fn transport(s: impl Into<String>) -> Self { Self::Transport(s.into()) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WdaTransport {
    UsbMuxd,
    Wifi,
}

#[derive(Clone)]
pub struct WdaClient {
    endpoint: Arc<Mutex<Option<WdaEndpoint>>>,
    transport: WdaTransport,
    http: reqwest::Client,
}

impl WdaClient {
    pub fn new(transport: WdaTransport) -> Self {
        Self {
            endpoint: Arc::new(Mutex::new(None)),
            transport,
            http: reqwest::Client::new(),
        }
    }

    pub fn wifi(url: impl Into<String>, udid: impl Into<String>) -> Self {
        let ep = WdaEndpoint { url: url.into(), udid: udid.into(), connected: true };
        Self {
            endpoint: Arc::new(Mutex::new(Some(ep))),
            transport: WdaTransport::Wifi,
            http: reqwest::Client::new(),
        }
    }

    pub fn set_endpoint(&self, ep: Option<WdaEndpoint>) {
        *self.endpoint.lock() = ep;
    }

    pub fn endpoint(&self) -> Option<WdaEndpoint> {
        self.endpoint.lock().clone()
    }

    pub fn connected(&self) -> bool {
        self.endpoint.lock().as_ref().map(|e| e.connected).unwrap_or(false)
    }

    /// Discover a WDA session over usbmuxd. Without real usbmuxd protobuf support
    /// this attempts a TCP connection to localhost:27015 (port-forwarded via
    /// `iproxy` / `tidevice`) and queries `/status`. Caller is responsible for
    /// establishing the port-forward.
    pub async fn discover_via_usbmuxd(&self, udid: &str) -> Result<WdaEndpoint, WdaError> {
        let url = format!("http://127.0.0.1:27015");
        let ep = WdaEndpoint { url, udid: udid.into(), connected: true };
        let status = self.http.get(ep.status_url()).send().await
            .map_err(|e| WdaError::transport(format!("usbmuxd forward unreachable: {e}")))?;
        if !status.status().is_success() {
            return Err(WdaError::not_connected("WDA not listening on forwarded port"));
        }
        *self.endpoint.lock() = Some(ep.clone());
        Ok(ep)
    }

    /// Probe the status endpoint and parse device info.
    pub async fn status(&self) -> Result<WdaStatus, WdaError> {
        let ep = self.require_endpoint()?;
        let resp = self.http.get(ep.status_url()).send().await.map_err(WdaError::http)?;
        let body = resp.text().await.map_err(WdaError::http)?;
        let parsed: crate::wda::protocol::WdaStatusResponse =
            serde_json::from_str(&body).map_err(|e| WdaError::Serde(e.to_string()))?;
        Ok(parsed.value)
    }

    /// Create a new WDA session and return the session id.
    pub async fn create_session(
        &self,
        bundle_id: Option<String>,
    ) -> Result<String, WdaError> {
        let ep = self.require_endpoint()?;
        let body = WdaCreateSessionRequest {
            capabilities: WdaCapabilities {
                bundle_id,
                should_use_singleton_test_manager: true,
                arguments: Vec::new(),
                environment: std::collections::HashMap::new(),
            },
        };
        let url = format!("{}/session", ep.url.trim_end_matches('/'));
        let resp = self.http.post(&url)
            .json(&body)
            .send()
            .await
            .map_err(WdaError::http)?;
        let txt = resp.text().await.map_err(WdaError::http)?;
        let parsed: crate::wda::protocol::WdaCreateSessionResponse =
            serde_json::from_str(&txt).map_err(|e| WdaError::Serde(e.to_string()))?;
        Ok(parsed.session_id)
    }

    /// Execute an action against the active session.
    pub async fn execute(&self, sid: &str, action: WdaAction) -> Result<serde_json::Value, WdaError> {
        let ep = self.require_endpoint()?;
        let url = format!("{}/actions", ep.url.trim_end_matches('/'));
        let mut payload = serde_json::json!({ "sessionId": sid });
        let action_value = serde_json::to_value(&action)
            .map_err(|e| WdaError::Serde(e.to_string()))?;
        if let Some(map) = payload.as_object_mut() {
            map.extend(action_value.as_object().cloned().unwrap_or_default());
        }
        let resp = self.http.post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(WdaError::http)?;
        let txt = resp.text().await.map_err(WdaError::http)?;
        let v: serde_json::Value = serde_json::from_str(&txt)
            .map_err(|e| WdaError::Serde(e.to_string()))?;
        if let Some(val) = v.get("value") {
            if let Some(err) = val.get("error").and_then(|e| e.as_str()) {
                if !err.is_empty() && err != "no error" {
                    return Err(WdaError::remote(err));
                }
            }
        }
        Ok(v)
    }

    /// High-level: tap at (x, y).
    pub async fn tap(&self, sid: &str, x: f64, y: f64) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::tap(x, y)).await?;
        Ok(())
    }

    /// High-level: swipe from (x1,y1) to (x2,y2) in `duration` seconds.
    pub async fn swipe(
        &self,
        sid: &str,
        from_x: f64, from_y: f64,
        to_x: f64, to_y: f64,
        duration: f64,
    ) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::swipe(from_x, from_y, to_x, to_y, duration)).await?;
        Ok(())
    }

    /// High-level: double-tap.
    pub async fn double_tap(&self, sid: &str, x: f64, y: f64, dur: f64) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::double_tap(x, y, dur)).await?;
        Ok(())
    }

    /// High-level: type text.
    pub async fn type_text(&self, sid: &str, text: impl Into<String>) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::type_text(text.into())).await?;
        Ok(())
    }

    /// High-level: press a hardware button.
    pub async fn press_button(&self, sid: &str, btn: WdaButton) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::PressButton { name: btn }).await?;
        Ok(())
    }

    pub async fn press_home(&self, sid: &str) -> Result<(), WdaError> {
        self.press_button(sid, WdaButton::Home).await
    }

    pub async fn volume_up(&self, sid: &str) -> Result<(), WdaError> {
        self.press_button(sid, WdaButton::VolumeUp).await
    }

    pub async fn volume_down(&self, sid: &str) -> Result<(), WdaError> {
        self.press_button(sid, WdaButton::VolumeDown).await
    }

    /// Set device orientation.
    pub async fn set_orientation(&self, sid: &str, orient: WdaOrientation) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::orientation(orient)).await?;
        Ok(())
    }

    /// Launch an app by bundle id.
    pub async fn launch_app(&self, sid: &str, bundle_id: impl Into<String>) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::launch(bundle_id.into())).await?;
        Ok(())
    }

    /// Terminate an app by bundle id.
    pub async fn terminate_app(&self, sid: &str, bundle_id: impl Into<String>) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::terminate(bundle_id.into())).await?;
        Ok(())
    }

    /// Activate (foreground) an app by bundle id.
    pub async fn activate_app(&self, sid: &str, bundle_id: impl Into<String>) -> Result<(), WdaError> {
        self.execute(sid, WdaAction::activate(bundle_id.into())).await?;
        Ok(())
    }

    /// Find an element by various strategies.
    pub async fn find_element(
        &self,
        sid: &str,
        query: WdaElementQuery,
    ) -> Result<crate::wda::protocol::WdaElement, WdaError> {
        let ep = self.require_endpoint()?;
        let payload = serde_json::json!({
            "using": match &query {
                WdaElementQuery::Id { .. } => "id",
                WdaElementQuery::XPath { .. } => "xpath",
                WdaElementQuery::Predicate { .. } => "predicate string",
                WdaElementQuery::Name { .. } => "name",
                WdaElementQuery::ClassName { .. } => "class name",
                WdaElementQuery::IosPredicate { .. } => "-ios predicate string",
                WdaElementQuery::IosClassChain { .. } => "-ios class chain",
            },
            "value": match &query {
                WdaElementQuery::Id { value } => value,
                WdaElementQuery::XPath { value } => value,
                WdaElementQuery::Predicate { value } => value,
                WdaElementQuery::Name { value } => value,
                WdaElementQuery::ClassName { value } => value,
                WdaElementQuery::IosPredicate { value } => value,
                WdaElementQuery::IosClassChain { value } => value,
            },
        });
        let url = format!("{}/element", ep.url.trim_end_matches('/'));
        let resp = self.http.post(&url)
            .json(&payload)
            .send()
            .await
            .map_err(WdaError::http)?;
        let txt = resp.text().await.map_err(WdaError::http)?;
        let parsed: crate::wda::protocol::WdaFindElementResponse =
            serde_json::from_str(&txt).map_err(|e| WdaError::Serde(e.to_string()))?;
        // Now get element properties via GET
        let eurl = format!("{}/element/{}", ep.url.trim_end_matches('/'), parsed.value.element_id);
        let eresp = self.http.get(&eurl).send().await.map_err(WdaError::http)?;
        let etxt = eresp.text().await.map_err(WdaError::http)?;
        let einfo: crate::wda::protocol::WdaFindElementResponse =
            serde_json::from_str(&etxt).map_err(|e| WdaError::Serde(e.to_string()))?;
        let val = einfo.value;
        Ok(crate::wda::protocol::WdaElement {
            element_id: val.element_id,
            visible: true,
            enabled: true,
            label: None,
            value: None,
            name: None,
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        })
    }

    fn require_endpoint(&self) -> Result<WdaEndpoint, WdaError> {
        self.endpoint.lock().clone().ok_or(WdaError::NoSession)
    }
}

impl Default for WdaClient {
    fn default() -> Self { Self::new(WdaTransport::Wifi) }
}
