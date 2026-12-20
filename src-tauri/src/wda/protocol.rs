// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// WDA JSON-over-HTTP protocol types: requests and responses mirroring the
// Facebook WebDriverAgent REST endpoints.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Endpoint discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaEndpoint {
    pub url: String,
    pub udid: String,
    pub connected: bool,
}

impl WdaEndpoint {
    pub fn status_url(&self) -> String {
        format!("{}/status", self.url.trim_end_matches('/'))
    }
    pub fn session_url(&self, sid: &str) -> String {
        format!("{}/session/{}", self.url.trim_end_matches('/'), sid)
    }
    pub fn element_url(&self, sid: &str, elem_id: &str) -> String {
        format!("{}/element/{}/{}", self.url.trim_end_matches('/'), sid, elem_id)
    }
    pub fn wda_url(&self, sid: &str) -> String {
        format!("{}/session/{}/wda", self.url.trim_end_matches('/'), sid)
    }
}

// ---------------------------------------------------------------------------
// Shared
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaErrorResponse {
    pub value: WdaErrorDetail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaErrorDetail {
    pub error: String,
    pub message: String,
}

impl std::fmt::Display for WdaErrorDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.error, self.message)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaOkResponse {
    pub value: serde_json::Value,
    pub session_id: Option<String>,
    pub status: u16,
}

// ---------------------------------------------------------------------------
// Status / device info
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaStatusResponse {
    pub value: WdaStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaStatus {
    pub ready: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaDeviceInfo {
    pub udid: String,
    pub model: String,
    pub name: String,
    pub system_name: String,
    pub system_version: String,
    pub orientation: WdaOrientation,
    pub screen_width: u32,
    pub screen_height: u32,
    pub scale: u32,
    pub supports_touch: bool,
}

// ---------------------------------------------------------------------------
// Element
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaElement {
    pub element_id: String,
    pub visible: bool,
    pub enabled: bool,
    pub label: Option<String>,
    pub value: Option<String>,
    pub name: Option<String>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaCreateSessionRequest {
    pub capabilities: WdaCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaCapabilities {
    #[serde(rename = "bundleId")]
    pub bundle_id: Option<String>,
    #[serde(rename = "shouldUseSingletonTestManager")]
    pub should_use_singleton_test_manager: bool,
    pub arguments: Vec<String>,
    pub environment: std::collections::HashMap<String, String>,
}

impl Default for WdaCapabilities {
    fn default() -> Self {
        Self {
            bundle_id: None,
            should_use_singleton_test_manager: true,
            arguments: Vec::new(),
            environment: std::collections::HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaCreateSessionResponse {
    pub value: WdaSessionInfo,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaSessionInfo {
    pub capabilities: std::collections::HashMap<String, serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Element lookup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "using")]
pub enum WdaElementQuery {
    #[serde(rename = "id")]
    Id { value: String },
    #[serde(rename = "xpath")]
    XPath { value: String },
    #[serde(rename = "predicate string")]
    Predicate { value: String },
    #[serde(rename = "name")]
    Name { value: String },
    #[serde(rename = "class name")]
    ClassName { value: String },
    #[serde(rename = "-ios predicate string")]
    IosPredicate { value: String },
    #[serde(rename = "-ios class chain")]
    IosClassChain { value: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaFindElementRequest {
    #[serde(flatten)]
    pub query: WdaElementQuery,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaFindElementResponse {
    pub value: WdaElementRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaElementRef {
    pub element_id: String,
    #[serde(rename = "type")]
    pub kind: String,
}

// ---------------------------------------------------------------------------
// Touch / input
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WdaTouchType {
    Tap,
    Press,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaTapRequest {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaSwipeRequest {
    pub from_x: f64,
    pub from_y: f64,
    pub to_x: f64,
    pub to_y: f64,
    pub duration: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaDoubleTapRequest {
    pub x: f64,
    pub y: f64,
    pub duration: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaTypeRequest {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaButtonRequest {
    pub name: WdaButton,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WdaButton {
    Home,
    VolumeUp,
    VolumeDown,
    Lock,
    Side,
}

// ---------------------------------------------------------------------------
// Orientation / status bar
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WdaOrientation {
    Portrait,
    LandscapeLeft,
    LandscapeRight,
    PortraitUpsideDown,
}

/// Swipe direction for the gesture builder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwipeDirection {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaOrientationRequest {
    pub orientation: WdaOrientation,
}

// ---------------------------------------------------------------------------
// App lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaLaunchAppRequest {
    pub bundle_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaTerminateAppRequest {
    pub bundle_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WdaActivateAppRequest {
    pub bundle_id: String,
}

// ---------------------------------------------------------------------------
// General action envelope used by the client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", content = "value")]
pub enum WdaAction {
    #[serde(rename = "tap")]
    Tap { x: f64, y: f64 },
    #[serde(rename = "swipe")]
    Swipe {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        duration: f64,
    },
    #[serde(rename = "doubleTap")]
    DoubleTap { x: f64, y: f64, duration: f64 },
    #[serde(rename = "type")]
    Type { text: String },
    #[serde(rename = "pressButton")]
    PressButton { name: WdaButton },
    #[serde(rename = "orientation")]
    Orientation { orientation: WdaOrientation },
    #[serde(rename = "launchApp")]
    LaunchApp { bundle_id: String },
    #[serde(rename = "terminateApp")]
    TerminateApp { bundle_id: String },
    #[serde(rename = "activateApp")]
    ActivateApp { bundle_id: String },
}

impl WdaAction {
    pub fn tap(x: f64, y: f64) -> Self {
        Self::Tap { x, y }
    }
    pub fn swipe(from_x: f64, from_y: f64, to_x: f64, to_y: f64, dur: f64) -> Self {
        Self::Swipe { from_x, from_y, to_x, to_y, duration: dur }
    }
    pub fn double_tap(x: f64, y: f64, dur: f64) -> Self {
        Self::DoubleTap { x, y, duration: dur }
    }
    pub fn type_text(text: impl Into<String>) -> Self {
        Self::Type { text: text.into() }
    }
    pub fn home() -> Self {
        Self::PressButton { name: WdaButton::Home }
    }
    pub fn vol_up() -> Self {
        Self::PressButton { name: WdaButton::VolumeUp }
    }
    pub fn vol_down() -> Self {
        Self::PressButton { name: WdaButton::VolumeDown }
    }
    pub fn orientation(orient: WdaOrientation) -> Self {
        Self::Orientation { orientation: orient }
    }
    pub fn launch(bundle_id: impl Into<String>) -> Self {
        Self::LaunchApp { bundle_id: bundle_id.into() }
    }
    pub fn terminate(bundle_id: impl Into<String>) -> Self {
        Self::TerminateApp { bundle_id: bundle_id.into() }
    }
    pub fn activate(bundle_id: impl Into<String>) -> Self {
        Self::ActivateApp { bundle_id: bundle_id.into() }
    }
}
