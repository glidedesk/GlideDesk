// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// WebDriverAgent (WDA) client: tap, swipe, scroll, type, Home, volume
// control over usbmuxd (USB) or Wi-Fi HTTP.

pub mod client;
pub mod protocol;
pub mod input;

pub use client::WdaClient;
pub use protocol::{
    WdaEndpoint, WdaElement, WdaDeviceInfo, WdaOrientation,
    WdaTouchType, WdaButton, WdaStatus,
};
pub use input::{GestureBuilder, SwipeDirection};
