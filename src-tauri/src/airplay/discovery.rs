// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// mDNS/DNS-SD discovery for AirPlay (`_airplay._tcp`) and RAOP (`_raop._tcp`) devices.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::airplay::{AirPlayDevice, AirPlayError};

pub const AIRPLAY_SERVICE: &str = "_airplay._tcp";
pub const RAOP_SERVICE: &str = "_raop._tcp";
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
pub const TXT_KEY_MODEL: &str = "model";
pub const TXT_KEY_SOURCE_VERSION: &str = "sourceVersion";
pub const TXT_KEY_FEATURES: &str = "features";
pub const TXT_KEY_FLAGS: &str = "flags";
pub const TXT_KEY_DEVICE_ID: &str = "deviceid";

fn parse_u64_hex(s: &str) -> Option<u64> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    u64::from_str_radix(s, 16).ok()
}

fn parse_u32_hex(s: &str) -> Option<u32> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    u32::from_str_radix(s, 16).ok()
}

#[derive(Debug, Clone)]
pub struct DiscoveredService {
    pub name: String,
    pub service_type: String,
    pub host: String,
    pub port: u16,
    pub txt: HashMap<String, String>,
    pub first_seen: Instant,
    pub last_seen: Instant,
}

impl DiscoveredService {
    pub fn new(name: String, service_type: String, host: String, port: u16) -> Self {
        let now = Instant::now();
        Self {
            name,
            service_type,
            host,
            port,
            txt: HashMap::new(),
            first_seen: now,
            last_seen: now,
        }
    }

    pub fn update_txt(&mut self, txt: HashMap<String, String>) {
        self.last_seen = Instant::now();
        self.txt = txt;
    }

    pub fn to_airplay_device(&self) -> AirPlayDevice {
        let features = self.txt.get(TXT_KEY_FEATURES).and_then(|v| parse_u64_hex(v));
        let status_flags = self.txt.get(TXT_KEY_FLAGS).and_then(|v| parse_u32_hex(v));
        let (supports_video, supports_audio, supports_encrypted) =
            parse_capabilities(features);

        AirPlayDevice {
            name: self.name.clone(),
            host: self.host.clone(),
            port: self.port,
            mac: self.txt.get(TXT_KEY_DEVICE_ID).cloned(),
            model: self.txt.get(TXT_KEY_MODEL).cloned(),
            source_version: self.txt.get(TXT_KEY_SOURCE_VERSION).cloned(),
            status_flags,
            features,
            supports_video,
            supports_audio,
            supports_encrypted,
        }
    }
}

/// Parse AirPlay features bitmask into capability booleans.
/// Bit layout based on public AirPlay 2 reverse-engineering:
///   bit  0  — video support
///   bit  1  — photo support
///   bit  2  — video + audio (AirPlay 2)
///   bit  3  — screen mirroring
///   bit  4  — encrypted H.264
///   bit  5  — Audio
///  bit 29  — FairPlay encrypted streaming
fn parse_capabilities(features: Option<u64>) -> (bool, bool, bool) {
    let Some(f) = features else { return (false, true, false); };
    let video = (f & (1 << 0)) != 0 || (f & (1 << 3)) != 0 || (f & (1 << 2)) != 0;
    let audio = (f & (1 << 5)) != 0 || (f & (1 << 2)) != 0;
    let encrypted = (f & (1 << 4)) != 0 || (f & (1 << 29)) != 0;
    (video, audio, encrypted)
}

#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    Found { service: DiscoveredService },
    Lost { name: String, service_type: String },
}

#[derive(Debug, Clone, Copy)]
pub enum DiscoveryKind {
    AirPlay,
    Raop,
}

impl DiscoveryKind {
    pub fn service_type(&self) -> &str {
        match self { DiscoveryKind::AirPlay => AIRPLAY_SERVICE, DiscoveryKind::Raop => RAOP_SERVICE }
    }
}

impl TryFrom<&str> for DiscoveryKind {
    type Error = AirPlayError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            AIRPLAY_SERVICE => Ok(DiscoveryKind::AirPlay),
            RAOP_SERVICE => Ok(DiscoveryKind::Raop),
            other => Err(AirPlayError::Discovery(format!("unknown service type: {other}"))),
        }
    }
}

// ---------------------------------------------------------------------------
// mdns-sd based discovery
// ---------------------------------------------------------------------------

use mdns_sd::{DaemonEvent, ServiceDaemon, ServiceEvent, ServiceInfo};

pub struct AirPlayDiscovery {
    daemon: ServiceDaemon,
    services: HashMap<String, DiscoveredService>,
}

impl AirPlayDiscovery {
    pub fn browse() -> Result<Self, AirPlayError> {
        let daemon = ServiceDaemon::new()
            .map_err(|e| AirPlayError::Discovery(format!("mdns daemon create: {e}")))?;
        daemon.browse(AIRPLAY_SERVICE)
            .map_err(|e| AirPlayError::Discovery(format!("browse {AIRPLAY_SERVICE}: {e}")))?;
        daemon.browse(RAOP_SERVICE)
            .map_err(|e| AirPlayError::Discovery(format!("browse {RAOP_SERVICE}: {e}")))?;

        Ok(Self { daemon, services: HashMap::new() })
    }

    /// Run discovery for `duration` and return collected services.
    pub async fn collect(duration: Duration) -> Vec<DiscoveredService> {
        let Ok(mut disc) = Self::browse() else { return Vec::new(); };
        tokio::time::sleep(duration).await;
        std::mem::take(&mut disc.services).into_values().collect()
    }

    pub fn into_services(self) -> Vec<DiscoveredService> {
        self.services.into_values().collect()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_capabilities_known_bitmask() {
        let (v, a, e) = parse_capabilities(Some(0x5C9F9F7A));
        assert!(v, "mirroring should be supported");
        assert!(a, "audio should be supported");
        assert!(e, "encryption bit present");
    }

    #[test]
    fn parse_capabilities_none() {
        let (v, a, e) = parse_capabilities(None);
        assert!(!v);
        assert!(a); // RAOP audio assumed
        assert!(!e);
    }

    #[test]
    fn parse_capabilities_audio_only() {
        let (v, a, e) = parse_capabilities(Some(1 << 5));
        assert!(!v);
        assert!(a);
        assert!(!e);
    }

    #[test]
    fn discovered_service_converts_to_device() {
        let mut txt = HashMap::new();
        txt.insert(TXT_KEY_MODEL.into(), "AppleTV6,2".into());
        txt.insert(TXT_KEY_SOURCE_VERSION.into(), "850.1".into());
        txt.insert(TXT_KEY_FEATURES.into(), "0x5C9F9F7A".into());
        txt.insert(TXT_KEY_FLAGS.into(), "1".into());
        txt.insert(TXT_KEY_DEVICE_ID.into(), "aa:bb:cc:dd:ee:ff".into());

        let svc = DiscoveredService {
            name: "Living Room TV".into(),
            service_type: AIRPLAY_SERVICE.into(),
            host: "192.168.1.50".into(),
            port: 7000,
            txt,
            first_seen: Instant::now(),
            last_seen: Instant::now(),
        };
        let device = svc.to_airplay_device();
        assert_eq!(device.name, "Living Room TV");
        assert_eq!(device.host, "192.168.1.50");
        assert_eq!(device.port, 7000);
        assert_eq!(device.model, Some("AppleTV6,2".into()));
        assert_eq!(device.source_version, Some("850.1".into()));
        assert_eq!(device.mac, Some("aa:bb:cc:dd:ee:ff".into()));
        assert!(device.supports_video);
        assert!(device.supports_audio);
    }

    #[test]
    fn discovery_kind_maps_service_type() {
        assert_eq!(DiscoveryKind::AirPlay.service_type(), AIRPLAY_SERVICE);
        assert_eq!(DiscoveryKind::Raop.service_type(), RAOP_SERVICE);
    }

    #[test]
    fn discovery_kind_round_trip() {
        assert!(matches!(DiscoveryKind::try_from(AIRPLAY_SERVICE), Ok(DiscoveryKind::AirPlay)));
        assert!(matches!(DiscoveryKind::try_from(RAOP_SERVICE), Ok(DiscoveryKind::Raop)));
        assert!(DiscoveryKind::try_from("_http._tcp").is_err());
    }
}
