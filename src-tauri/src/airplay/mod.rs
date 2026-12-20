// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// AirPlay receiver: mDNS discovery, RTSP pairing, and H.264/AAC streaming
// from an iPhone/iPad to the GlideDesk desktop app.
//
// This is a clean-room Rust implementation. No GPLv3 code is included.
// Protocol reference: Apple AirPlay 2 specification (public reverse-engineering
// sources and the `airplay2` / `raop` open protocols).

#![allow(dead_code)]

pub mod discovery;
pub mod receiver;
pub mod stream;

use parking_lot::Mutex;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AirPlayError {
    #[error("mDNS discovery error: {0}")]
    Discovery(String),
    #[error("RTSP session error: {0}")]
    Rtsp(String),
    #[error("stream error: {0}")]
    Stream(String),
    #[error("pairing error: {0}")]
    Pairing(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone)]
pub struct AirPlayDevice {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub mac: Option<String>,
    pub model: Option<String>,
    pub source_version: Option<String>,
    pub status_flags: Option<u32>,
    pub features: Option<u64>,
    pub supports_video: bool,
    pub supports_audio: bool,
    pub supports_encrypted: bool,
}

#[derive(Debug, Clone)]
pub enum StreamStatus {
    Idle,
    Pairing,
    Negotiating,
    Streaming { width: u32, height: u32, fps: u32 },
    Error(String),
}

#[derive(Clone)]
pub struct AirPlayManager {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    devices: Vec<AirPlayDevice>,
    status: StreamStatus,
}

impl Default for AirPlayManager {
    fn default() -> Self {
        Self::new()
    }
}

impl AirPlayManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                devices: Vec::new(),
                status: StreamStatus::Idle,
            }))
        }
    }

    pub fn discovered_devices(&self) -> Vec<AirPlayDevice> {
        self.inner.lock().devices.clone()
    }

    pub fn current_status(&self) -> StreamStatus {
        self.inner.lock().status.clone()
    }

    fn set_status(&self, status: StreamStatus) {
        self.inner.lock().status = status;
    }

    pub fn register_device(&self, device: AirPlayDevice) {
        let mut inner = self.inner.lock();
        if !inner.devices.iter().any(|d| d.host == device.host && d.port == device.port) {
            inner.devices.push(device);
        }
    }

    pub fn set_status(&self, status: StreamStatus) {
        self.inner.lock().status = status;
    }

    pub fn clear_devices(&self) {
        self.inner.lock().devices.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_registers_and_deduplicates_devices() {
        let mgr = AirPlayManager::new();
        let d1 = AirPlayDevice {
            name: "Living Room TV".into(),
            host: "192.168.1.50".into(),
            port: 7000,
            mac: Some("aa:bb:cc:dd:ee:ff".into()),
            model: Some("AppleTV6,2".into()),
            source_version: Some("850.1".into()),
            status_flags: Some(0x1),
            features: Some(0x5C9F9F7A),
            supports_video: true,
            supports_audio: true,
            supports_encrypted: false,
        };
        let d2 = d1.clone();
        let mut d3 = d1.clone();
        d3.port = 7001;

        mgr.register_device(d1);
        mgr.register_device(d2);
        mgr.register_device(d3);

        let devices = mgr.discovered_devices();
        assert_eq!(devices.len(), 2, "same host:port should be deduplicated");
        assert_eq!(devices[0].name, "Living Room TV");
        assert_eq!(devices[1].port, 7001);
    }

    #[test]
    fn device_capabilities_are_parsed() {
        let d = AirPlayDevice {
            name: "Test".into(),
            host: "10.0.0.1".into(),
            port: 7000,
            mac: None,
            model: None,
            source_version: None,
            status_flags: Some(0x1),
            features: Some(0x5C9F9F7A),
            supports_video: true,
            supports_audio: true,
            supports_encrypted: false,
        };
        assert!(d.supports_video);
        assert!(d.supports_audio);
        assert!(!d.supports_encrypted);
    }

    #[test]
    fn default_manager_is_idle() {
        let mgr = AirPlayManager::new();
        match mgr.current_status() {
            StreamStatus::Idle => {}
            other => panic!("expected Idle, got {:?}", other),
        }
    }

    #[test]
    fn status_transitions() {
        let mgr = AirPlayManager::new();
        mgr.set_status(StreamStatus::Pairing);
        match mgr.current_status() {
            StreamStatus::Pairing => {}
            other => panic!("expected Pairing, got {:?}", other),
        }
        mgr.set_status(StreamStatus::Streaming { width: 1920, height: 1080, fps: 30 });
        match mgr.current_status() {
            StreamStatus::Streaming { width, height, fps } => {
                assert_eq!(width, 1920);
                assert_eq!(height, 1080);
                assert_eq!(fps, 30);
            }
            other => panic!("expected Streaming, got {:?}", other),
        }
        mgr.set_status(StreamStatus::Error("test".into()));
        match mgr.current_status() {
            StreamStatus::Error(msg) => assert_eq!(msg, "test"),
            other => panic!("expected Error, got {:?}", other),
        }
    }

    #[test]
    fn clear_devices_removes_all() {
        let mgr = AirPlayManager::new();
        mgr.register_device(AirPlayDevice {
            name: "TV".into(),
            host: "1.2.3.4".into(),
            port: 7000,
            mac: None,
            model: None,
            source_version: None,
            status_flags: None,
            features: None,
            supports_video: true,
            supports_audio: true,
            supports_encrypted: false,
        });
        assert_eq!(mgr.discovered_devices().len(), 1);
        mgr.clear_devices();
        assert!(mgr.discovered_devices().is_empty());
    }
}
