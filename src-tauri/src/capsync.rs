// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Caps Lock and Num Lock follow the pointer (#131, #435): the computer handing its input over
// sends `kvm.caps` {on?, num?}, and the receiver aligns its lock states within the handover window.
// Reference: TwinDesk/shared/capsync.js.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LockState {
    pub on: Option<bool>,
    pub num: Option<bool>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Read any keyboard LED matching `::<name>` under `dir` (e.g. `capslock`, `numlock`).
#[allow(dead_code)] // Linux only; the macOS and Windows readers ask the OS
pub fn linux_led_in(name: &str, dir: &Path) -> Option<bool> {
    let suffix = format!("::{}", name);
    let entries = std::fs::read_dir(dir).ok()?;
    let mut found = false;
    let mut any_on = false;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        if !fname.to_string_lossy().ends_with(&suffix) {
            continue;
        }
        found = true;
        if let Ok(raw) = std::fs::read_to_string(entry.path().join("brightness")) {
            if raw.trim().parse::<i32>().unwrap_or(0) > 0 {
                any_on = true;
            }
        }
    }
    if found {
        Some(any_on)
    } else {
        None
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Windows,
    Linux,
}

impl Platform {
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Mac
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }
}

pub struct CapsSync {
    until_ms: AtomicU64,
}

impl CapsSync {
    pub const fn new() -> Self {
        Self {
            until_ms: AtomicU64::new(0),
        }
    }

    pub fn expect(&self, ms: u64) {
        self.until_ms.store(now_ms().saturating_add(ms), Ordering::SeqCst);
    }

    pub fn get(&self) -> LockState {
        read_platform_locks()
    }

    pub fn set(&self, on: Option<bool>, num: Option<bool>) {
        apply_platform_locks(Platform::current(), on, num);
    }

    /// Apply an incoming `kvm.caps` only while expecting one right after a handover.
    pub fn on_peer(&self, on: Option<bool>, num: Option<bool>) -> bool {
        if on.is_none() && num.is_none() {
            return false;
        }
        let until = self.until_ms.load(Ordering::SeqCst);
        if now_ms() > until {
            return false;
        }
        self.until_ms.store(0, Ordering::SeqCst);
        self.set(on, num);
        true
    }
}

static GLOBAL_CAPSYNC: OnceLock<CapsSync> = OnceLock::new();

pub fn global() -> &'static CapsSync {
    GLOBAL_CAPSYNC.get_or_init(CapsSync::new)
}

pub fn expect_handover() {
    global().expect(2000);
}

pub fn build_handover_packet() -> Option<crate::network::WireMessage> {
    let locks = global().get();
    if locks.on.is_none() && locks.num.is_none() {
        return None;
    }
    Some(crate::network::WireMessage {
        t: "kvm.caps".to_string(),
        v: Some(1),
        on: locks.on,
        num: locks.num,
        ..Default::default()
    })
}

pub fn on_peer_caps(on: Option<bool>, num: Option<bool>) {
    let _ = global().on_peer(on, num);
}

fn read_platform_locks() -> LockState {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn CGEventSourceFlagsState(state_id: u32) -> u64;
        }
        const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: u32 = 1;
        const K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT: u64 = 0x0001_0000;
        // SAFETY: CGEventSourceFlagsState queries the global HID modifier flags without pointers.
        let flags = unsafe { CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE) };
        LockState {
            on: Some((flags & K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT) != 0),
            // macOS has no Num Lock toggle; its numpad always types digits.
            num: Some(true),
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL, VK_NUMLOCK};
        // SAFETY: GetKeyState takes standard virtual key constants and returns toggle state in bit 0.
        unsafe {
            let caps = (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0;
            let num = (GetKeyState(VK_NUMLOCK.0 as i32) & 1) != 0;
            LockState {
                on: Some(caps),
                num: Some(num),
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let dir = Path::new("/sys/class/leds");
        LockState {
            on: linux_led_in("capslock", dir),
            num: linux_led_in("numlock", dir),
        }
    }
}

fn apply_platform_locks(platform: Platform, on: Option<bool>, num: Option<bool>) {
    let cur = read_platform_locks();
    if let Some(target_caps) = on {
        if cur.on != Some(target_caps) {
            tap_lock_key(0x14);
        }
    }
    // macOS leaves incoming `num` alone so its numpad behaviour never changes.
    if platform != Platform::Mac {
        if let Some(target_num) = num {
            if cur.num != Some(target_num) {
                tap_lock_key(0x90);
            }
        }
    }
}

fn tap_lock_key(vk: u16) {
    #[cfg(not(test))]
    {
        crate::kvm::NativeInputInjector::key_event(vk, true, false);
        crate::kvm::NativeInputInjector::key_event(vk, false, false);
    }
    #[cfg(test)]
    {
        let _ = vk;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_led_reads_capslock_and_numlock_brightness() {
        let tmp = std::env::temp_dir().join(format!("glidedesk_capsync_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("input3::capslock")).unwrap();
        std::fs::create_dir_all(tmp.join("input3::numlock")).unwrap();
        std::fs::write(tmp.join("input3::capslock/brightness"), "1\n").unwrap();
        std::fs::write(tmp.join("input3::numlock/brightness"), "0\n").unwrap();

        assert_eq!(linux_led_in("capslock", &tmp), Some(true));
        assert_eq!(linux_led_in("numlock", &tmp), Some(false));
        assert_eq!(linux_led_in("scrolllock", &tmp), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn on_peer_requires_active_expect_window_and_payload() {
        let sync = CapsSync::new();
        assert!(!sync.on_peer(Some(true), Some(false)));

        sync.expect(2000);
        assert!(!sync.on_peer(None, None));
        assert!(sync.on_peer(Some(true), Some(true)));
        // Consumed once used, so a stale second message is ignored.
        assert!(!sync.on_peer(Some(false), Some(false)));
    }
}
