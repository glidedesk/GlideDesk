// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Console-lock guard: refuses desktop capture while this Mac's console session is
// locked. Ported from TwinDesk mac/console-lock.js — read-only ioreg + plutil,
// no credentials, no Screen Sharing. Unknown (failed or ambiguous read) is
// treated as locked: a preview must not capture a screen it cannot verify.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `false`: unlocked. `true`: locked. `None`: unknown — must not capture.
#[cfg(target_os = "macos")]
pub fn read_locked() -> Option<bool> {
    let ioreg = run_timed("/usr/sbin/ioreg", &["-a", "-n", "Root", "-d1"], None)?;
    let json = plutil_extract(&ioreg, "IOConsoleUsers")
        .or_else(|| plutil_extract(&ioreg, "0.IOConsoleUsers"))?;
    let users: serde_json::Value = serde_json::from_str(&json).ok()?;
    let users = users.as_array()?;
    locked_console(users)
}

/// Non-macOS has no console-lock concept: capture is always allowed.
#[cfg(not(target_os = "macos"))]
pub fn read_locked() -> Option<bool> {
    Some(false)
}

/// Only a single, fully logged-in console session proves a usable read.
/// A missing or ambiguous session is unknown.
fn locked_console(users: &[serde_json::Value]) -> Option<bool> {
    let console_users: Vec<&serde_json::Value> = users
        .iter()
        .filter(|u| u.get("kCGSSessionOnConsoleKey").and_then(|v| v.as_bool()) == Some(true))
        .collect();
    if console_users.len() != 1 {
        return None;
    }
    let user = console_users[0];
    if user.get("kCGSessionLoginDoneKey").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    match user.get("CGSSessionScreenIsLocked").and_then(|v| v.as_bool()) {
        // macOS 27 omits the key when unlocked.
        Some(true) => Some(true),
        Some(false) | None => Some(false),
    }
}

/// The capture path's entry: true when a frame may be taken. Re-reads at most
/// once a second; between reads the last answer holds.
static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

pub fn capture_allowed() -> bool {
    {
        let guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, allowed)) = *guard {
            if at.elapsed() < Duration::from_secs(1) {
                return allowed;
            }
        }
    }
    let allowed = read_locked() == Some(false);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), allowed));
    allowed
}

/// Run a binary, feed optional stdin, read stdout, kill after 2 s.
/// None on spawn failure, timeout, non-zero exit, or undecodable output.
#[cfg(target_os = "macos")]
fn run_timed(bin: &str, args: &[&str], stdin: Option<&str>) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(s) = stdin {
        child.stdin.as_mut()?.write_all(s.as_bytes()).ok()?;
    }
    child.stdin.take();

    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        match child.try_wait() {
            Ok(s) => match s {
                Some(s) => break s,
                None => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            },
            Err(_) => return None,
        }
    };
    if !status.success() {
        return None;
    }
    // The child has exited and flushed its output; drain the pipe.
    let mut s = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut s).ok()?;
    }
    Some(s)
}

/// plutil -extract KEY json, reading from stdin; None on any failure.
#[cfg(target_os = "macos")]
fn plutil_extract(input: &str, key: &str) -> Option<String> {
    run_timed("/usr/bin/plutil", &["-extract", key, "json", "-o", "-", "-"], Some(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_console_user_unlocked_on_modern_macos() {
        let users = serde_json::json!([{
            "kCGSSessionOnConsoleKey": true,
            "kCGSSessionUserIDKey": 501,
            "kCGSessionLoginDoneKey": true
        }]);
        assert_eq!(locked_console(users.as_array().unwrap()), Some(false));
    }

    #[test]
    fn single_console_user_locked() {
        let users = serde_json::json!([{
            "kCGSSessionOnConsoleKey": true,
            "kCGSSessionUserIDKey": 501,
            "kCGSessionLoginDoneKey": true,
            "CGSSessionScreenIsLocked": true
        }]);
        assert_eq!(locked_console(users.as_array().unwrap()), Some(true));
    }

    #[test]
    fn multiple_console_users_is_unknown() {
        let users = serde_json::json!([
            { "kCGSSessionOnConsoleKey": true, "kCGSSessionUserIDKey": 501, "kCGSessionLoginDoneKey": true },
            { "kCGSSessionOnConsoleKey": true, "kCGSSessionUserIDKey": 502, "kCGSessionLoginDoneKey": true },
        ]);
        assert_eq!(locked_console(users.as_array().unwrap()), None);
    }

    #[test]
    fn not_fully_logged_in_is_unknown() {
        let users = serde_json::json!([{
            "kCGSSessionOnConsoleKey": true,
            "kCGSSessionUserIDKey": 501,
            "kCGSessionLoginDoneKey": false
        }]);
        assert_eq!(locked_console(users.as_array().unwrap()), None);
    }

    #[test]
    fn empty_or_malformed_is_unknown() {
        assert_eq!(locked_console(&[]), None);
        let junk = serde_json::json!([null, "x", { "kCGSSessionOnConsoleKey": "true" }]);
        assert_eq!(locked_console(junk.as_array().unwrap()), None);
    }

    #[test]
    fn locked_user_on_other_os_never_blocks() {
        // read_locked() is cfg-gated; on non-macOS capture is allowed.
        #[cfg(not(target_os = "macos"))]
        assert_eq!(read_locked(), Some(false));
    }
}
