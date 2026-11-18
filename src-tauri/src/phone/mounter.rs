// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Where the volume appears on this computer, and how it goes away again.
//
// The drive is a WebDAV endpoint on loopback (`phone/dav.rs`). Each platform has its own way of
// making that endpoint a place in its file manager, and each reports it differently afterwards:
//
//   macOS    Finder's `mount volume`, under /Volumes, found again in /sbin/mount's table
//   Windows  a drive letter through `net use` and the WebClient service, found again in `net use`
//   Linux    GVFS, which puts it in ~/.local/share/gvfs-metadata's runtime folder
//
// Port of `mac/phonedrive.js`, `windows/phonedrive.js` and `linux/phonedrive.js`'s `mounter` object
// with one deliberate difference: `mountedAt` is a pure function of the table's text, so the one
// thing that can silently be wrong — reading a path or a drive out of somebody else's output — is
// tested here on any platform instead of only on the platform that runs it.
//
// Nothing here decides whether a mount should exist. That is `phone/mod.rs`: this module only
// carries out what it is told, and says what happened.
use std::process::Stdio;
use std::time::{Duration, Instant};

/// The endpoint's host as the mount names it. A drive on loopback is the whole point: nothing on
/// the network can reach it, and the secret in the path is what keeps other local apps out
/// (`contracts/webdav.md`).
///
/// One constant, read by the server that writes the URL (`phone/dav.rs`) and by the table readers
/// here: two spellings would be a mount that is up and a poll that never finds it. It is a name,
/// not `127.0.0.1`, so macOS's WebDAV client never asks the keychain about another app's password
/// (`phone/dav.rs` `HOST` has the observation).
pub const HOST: &str = crate::phone::dav::HOST;

/// How long a mount may take to appear before it is called a failure. Finder's AppleScript often
/// never returns after a mount that worked, which is why the table is polled rather than awaited.
pub const MOUNT_WAIT: Duration = Duration::from_secs(30);

/// How often the mount table is asked while waiting for it.
const POLL: Duration = Duration::from_millis(500);

/// What Windows needs to hear when a drive letter cannot be mapped (FR-013).
///
/// Error 67 is "the network name cannot be found", which is what a stopped or disabled WebClient
/// gives; without it the message is Windows' own sentence. Says what to run, not what to think.
pub const WEBCLIENT_HELP: &str = "Windows’ WebDAV client is not running, and a drive letter needs \
    it. Start it in Services (WebClient: Manual or Automatic, then Start), or from an administrator \
    prompt run: sc start WebClient. If a file larger than 50 MB fails, raise \
    HKLM\\SYSTEM\\CurrentControlSet\\Services\\WebClient\\Parameters\\FileSizeLimitInBytes to \
    4294967295, and set BasicAuthLevel to 2 in the same key.";

// -------------------------------------------------------------------------------------------------
// Where the volume already is
// -------------------------------------------------------------------------------------------------

/// The mount point a `/sbin/mount` line gives this port, or `""`.
///
/// A real line on macOS 27 is
/// `http://localhost:18080/<secret>/Phone/ on /Volumes/Phone (webdav, nodev, noexec, nosuid, mounted by developer)`
/// — the URL as mounted (scheme, host, port, path, trailing slash), then ` on `, the node, then the
/// options. The node is read from the **last** ` on ` (a volume may be named "Phone on Desk", and
/// that name is in the URL too) and the options are cut before it (a node may be named "Phone
/// (old)"). Kept as one function so a table that changes its wording fails a test.
pub fn mac_mount_point(table: &str, host: &str, port: u16) -> String {
    let needle = format!("{}:{}/", host, port);
    let Some(line) = table.lines().find(|line| line.contains(&needle)) else {
        return String::new();
    };
    let line = match line.rfind(" (") {
        Some(i) => &line[..i],
        None => line,
    };
    match line.rfind(" on /") {
        Some(i) => line[i + 4..].trim().to_string(),
        None => String::new(),
    }
}

/// The drive letter a `net use` listing gives this port, or `""`.
///
/// Windows' own words are localised; the drive (`Z:`) and the remote (`\\127.0.0.1@<port>\…`) are
/// not, so only those are read.
pub fn windows_drive(table: &str, host: &str, port: u16) -> String {
    let needle = format!("{}@{}", host, port).to_ascii_lowercase();
    for line in table.lines() {
        if !line.to_ascii_lowercase().contains(&needle) {
            continue;
        }
        for word in line.split_whitespace() {
            let bytes = word.as_bytes();
            if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return word.to_ascii_uppercase();
            }
        }
    }
    String::new()
}

/// The GVFS folder name for this port, from the names in `$XDG_RUNTIME_DIR/gvfs`, or `""`.
///
/// GVFS names the folder after the mounts's own options: `dav:host=127.0.0.1,port=50914,ssl=false,…`.
pub fn gvfs_name(names: &[String], host: &str, port: u16) -> String {
    names
        .iter()
        .find(|name| {
            name.starts_with("dav:")
                && name.contains(&format!("host={},", host))
                && name.contains(&format!("port={},", port))
        })
        .cloned()
        .unwrap_or_default()
}

/// What the mount table says about one endpoint.
///
/// Three answers, not two, because "the table could not be read" is not "the volume is gone". A
/// watcher that treats a blind reading as an ejection stops the endpoint of a mount that is still
/// there, and leaves a volume pointing at a closed port — observed on this desk: `/Volumes/Phone`
/// stayed in the table while nothing answered on its port any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The table was read, and names this mount point for the port.
    Mounted(String),
    /// The table was read, and this port is not in it.
    Absent,
    /// The table could not be read; nothing may be concluded from this attempt.
    Unknown,
}

/// Where the volume served on `port` is mounted on this computer, or `None` if it is not.
pub async fn mounted_at(port: u16) -> Option<String> {
    match probe(port).await {
        Probe::Mounted(at) => Some(at),
        Probe::Absent | Probe::Unknown => None,
    }
}

/// Ask the system's table about `port`, keeping "could not ask" apart from "not there".
pub async fn probe(port: u16) -> Probe {
    if port == 0 {
        return Probe::Unknown;
    }
    match read_table(port).await {
        Ok(Some(at)) => Probe::Mounted(at),
        Ok(None) => Probe::Absent,
        Err(why) => {
            log::warn!("[PhoneMount] Could not read the mount table: {}", why);
            Probe::Unknown
        }
    }
}

/// Whether the mount table names `at`, or `None` when it could not be read.
///
/// The exit status of `umount` is not the answer to "is it gone": measured on this desk,
/// `/sbin/umount /Volumes/X -f` unmounted the volume *and* exited 1 (it read `-f` as a second mount
/// point). A release is therefore confirmed from the table, which is the same truth the watcher
/// reads.
#[cfg(target_os = "macos")]
pub async fn in_table(at: &str) -> Option<bool> {
    if at.is_empty() {
        return Some(false);
    }
    let table = run("/sbin/mount", &[], Duration::from_secs(5)).await.ok()?.out;
    Some(table.lines().any(|line| {
        line.split_once(" on ")
            .map(|(_, rest)| rest.starts_with(&format!("{} (", at)))
            .unwrap_or(false)
    }))
}

/// The per-system read: `Ok(Some(at))` mounted, `Ok(None)` not mounted, `Err` could not ask.
async fn read_table(port: u16) -> Result<Option<String>, String> {
    #[cfg(target_os = "macos")]
    {
        let table = run("/sbin/mount", &[], Duration::from_secs(5)).await?.out;
        let at = mac_mount_point(&table, HOST, port);
        if at.is_empty() {
            log::debug!(
                "[PhoneMount] {}:{} is not in the mount table ({} line(s))",
                HOST,
                port,
                table.lines().count()
            );
            return Ok(None);
        }
        return Ok(Some(at));
    }
    #[cfg(target_os = "windows")]
    {
        let out = run(&system32("net.exe"), &["use"], Duration::from_secs(10)).await?;
        let table = format!("{}\n{}", out.out, out.err);
        let drive = windows_drive(&table, HOST, port);
        return Ok((!drive.is_empty()).then_some(drive));
    }
    #[cfg(target_os = "linux")]
    {
        // A GVFS directory that is not there is a computer with no network mounts, not a table
        // that could not be read: that stays `Absent`, as it was before this distinction existed.
        let dir = gvfs_dir();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .map(|dir| {
                dir.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        let name = gvfs_name(&names, HOST, port);
        return Ok((!name.is_empty()).then(|| dir.join(name).to_string_lossy().to_string()));
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = port;
        Ok(None)
    }
}

// -------------------------------------------------------------------------------------------------
// Making it appear
// -------------------------------------------------------------------------------------------------

/// Mount `url` (the endpoint's own URL) and resolve to where it landed.
///
/// `port` is what the mount table is searched for; `volume` is what Windows calls the drive.
pub async fn mount(url: &str, port: u16, volume: &str) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = volume;
        mac_mount(url, port).await
    }
    #[cfg(target_os = "windows")]
    {
        windows_mount(url, port, volume).await
    }
    #[cfg(target_os = "linux")]
    {
        let _ = volume;
        linux_mount(url, port).await
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (url, port, volume);
        Err("Mounting the phone’s storage is not supported on this system.".to_string())
    }
}

/// Finder's "Connect to Server", with `osascript` not waited on: it regularly never returns after
/// a mount that worked, so the mount table says when it is there.
#[cfg(target_os = "macos")]
async fn mac_mount(url: &str, port: u16) -> Result<String, String> {
    let mut child = tokio::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(format!("mount volume \"{}\"", url))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Finder could not be asked to mount it: {}", e))?;

    let started = Instant::now();
    loop {
        if let Some(at) = mounted_at(port).await {
            let _ = child.kill().await;
            return Ok(at);
        }
        let exited = matches!(child.try_wait(), Ok(Some(_)));
        if exited || started.elapsed() >= MOUNT_WAIT {
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    let said = match tokio::time::timeout(Duration::from_secs(5), child.wait_with_output()).await {
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stderr).trim().to_string(),
        _ => String::new(),
    };
    Err(if said.is_empty() {
        "Finder didn’t mount it. A system window may be waiting for an answer — Finder’s own \
         “Connect to Server”, or a keychain password dialog for the address — so answer or close \
         it, then press Mount again."
            .to_string()
    } else {
        said
    })
}

/// A drive letter through `net use`, labelled with the phone's name rather than the URL's last
/// segment (which is what Explorer would otherwise call it).
#[cfg(target_os = "windows")]
async fn windows_mount(url: &str, port: u16, volume: &str) -> Result<String, String> {
    // Best effort: a drive without its label still works, it just reads as "Phone".
    let _ = run(
        &system32("reg.exe"),
        &[
            "add",
            &windows_label_key(url),
            "/v",
            "_LabelFromReg",
            "/t",
            "REG_SZ",
            "/d",
            volume,
            "/f",
        ],
        Duration::from_secs(5),
    )
    .await;

    let mapped = run(
        &system32("net.exe"),
        &["use", "*", url, "/persistent:no"],
        Duration::from_secs(60),
    )
    .await;
    let started = Instant::now();
    loop {
        if let Some(at) = mounted_at(port).await {
            return Ok(at);
        }
        if started.elapsed() >= Duration::from_secs(10) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let said = match mapped {
        Ok(out) => format!("{}\n{}", out.err, out.out),
        Err(why) => why,
    };
    let said = said
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Err(windows_mount_error(&said))
}

/// What to say when `net use` did not map the drive.
pub fn windows_mount_error(said: &str) -> String {
    let missing_name = said.split(|c: char| !c.is_ascii_digit()).any(|n| n == "67");
    if missing_name {
        return WEBCLIENT_HELP.to_string();
    }
    match said.lines().map(str::trim).filter(|l| !l.is_empty()).last() {
        Some(line) => format!("Windows didn’t map the drive: {}", line),
        None => "Windows didn’t map the drive.".to_string(),
    }
}

/// Explorer's key for a WebDAV location: `\\127.0.0.1@<port>\a\b` is `##127.0.0.1@<port>#a#b`.
#[cfg(target_os = "windows")]
fn windows_label_key(url: &str) -> String {
    let rest = url.strip_prefix("http://").unwrap_or(url);
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rfind(':') {
        Some(i) => (&authority[..i], &authority[i + 1..]),
        None => (authority, ""),
    };
    format!(
        "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\MountPoints2\\##{}@{}{}",
        host,
        port,
        path.replace('/', "#")
    )
}

/// GVFS, so the volume shows in Files and the other GTK file managers without root.
#[cfg(target_os = "linux")]
async fn linux_mount(url: &str, port: u16) -> Result<String, String> {
    let dav = url.replacen("http:", "dav:", 1);
    // `gio` asks for a password on a terminal, which is why the secret is in the path instead;
    // stdin closed so it can never sit waiting on a prompt.
    let asked = run("gio", &["mount", &dav], Duration::from_secs(60)).await;
    let started = Instant::now();
    loop {
        if let Some(at) = mounted_at(port).await {
            return Ok(at);
        }
        if started.elapsed() >= Duration::from_secs(5) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(match asked {
        Ok(out) => {
            let said = format!("{}\n{}", out.err, out.out);
            match said.lines().map(str::trim).filter(|l| !l.is_empty()).last() {
                Some(line) => line.to_string(),
                None => "GVFS didn’t mount it.".to_string(),
            }
        }
        Err(why) if why.contains("could not run") => {
            "GVFS’s gio is missing (install gvfs and gvfs-backends).".to_string()
        }
        Err(why) => why,
    })
}

// -------------------------------------------------------------------------------------------------
// Taking it away
// -------------------------------------------------------------------------------------------------

/// How long the gentle unmount is given before the caller stops the endpoint and asks again.
///
/// Not a timeout to hide a slow system call: `/sbin/umount` releases a live mount in 0.012 s
/// (measured), so three seconds is already a very long time for it to be taking. It exists as the
/// bound on a volume that cannot be released at all, so `phone::take_down` can still end with the
/// endpoint stopped rather than hang a switch forever (`../docs/mount.md`).
pub const UNMOUNT_GRACE: Duration = Duration::from_secs(3);

/// Unmount `at`, bounded and said out loud. One attempt: what to do with a refusal belongs to the
/// caller, and `phone::take_down` is that caller.
pub async fn unmount(at: &str) {
    unmount_within(at, Duration::from_secs(15)).await;
}

/// The quick release: the platform's unmount, then on macOS `/sbin/umount -f`. Did it let go?
///
/// This is what a take-down retries, so it must not contain a step that waits: `diskutil` lives in
/// `unmount_within`, and it can sit in `open()` for a minute (`../docs/mount.md`).
pub async fn release_now(at: &str, wait: Duration) -> bool {
    if at.is_empty() {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        // `umount` first, because `diskutil unmount` is not a slow unmount — it is a stuck one.
        // `diskutil` asks StorageKit for the disk behind the path (`-[SKManager _diskForPath:]`,
        // which `open()`s the volume) and that `open` does not come back on a WebDAV mount: sampled
        // on this desk, the whole process sat in `__open` for 82 s and finished by timing out, with
        // this server answering every request it got in under 70 ms. `umount` goes straight to
        // `unmount(2)` and releases the same live mount in **0.012 s**.
        //
        // `-f` second, not first, and **before the path**: a polite `umount` on a WebDAV volume
        // answers `Resource busy` while `lsof` shows nothing holding it (measured: zero files, zero
        // processes), and `umount -f` releases it in **0.010 s**. BSD `getopt` stops at the first
        // operand, so `umount /Volumes/Phone -f` reads `-f` as a second mount point — it did unmount
        // the volume, then failed on `-f` and exited 1, which made this function call a success a
        // failure. The order matters and the status is not trusted: the table is asked.
        for (args, polite) in [(&[at][..], true), (&["-f", at][..], false)] {
            match run("/sbin/umount", args, wait).await {
                Ok(out) if out.ok => {
                    log::info!(
                        "[PhoneMount] Unmounted {}{}",
                        at,
                        if polite { "" } else { " (forced)" }
                    );
                    return true;
                }
                Ok(out) => log::debug!(
                    "[PhoneMount] umount {} on {}: {} {}",
                    if polite { "" } else { "-f" },
                    at,
                    out.out.trim(),
                    out.err.trim()
                ),
                Err(why) => log::warn!("[PhoneMount] {} (while unmounting {})", why, at),
            }
            if in_table(at).await == Some(false) {
                log::info!("[PhoneMount] Unmounted {}", at);
                return true;
            }
        }
        false
    }
    #[cfg(target_os = "windows")]
    {
        match run(&system32("net.exe"), &["use", at, "/delete", "/y"], wait).await {
            Ok(out) if out.ok => {
                log::info!("[PhoneMount] Unmounted {}", at);
                true
            }
            Ok(out) => {
                log::debug!(
                    "[PhoneMount] net use could not release {}: {} {}",
                    at,
                    out.out.trim(),
                    out.err.trim()
                );
                false
            }
            Err(why) => {
                log::warn!("[PhoneMount] {} (while unmounting {})", why, at);
                false
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        match run("gio", &["mount", "-u", at], wait).await {
            Ok(out) if out.ok => {
                log::info!("[PhoneMount] Unmounted {}", at);
                true
            }
            Ok(out) => {
                log::debug!(
                    "[PhoneMount] gio could not release {}: {} {}",
                    at,
                    out.out.trim(),
                    out.err.trim()
                );
                false
            }
            Err(why) => {
                log::warn!("[PhoneMount] {} (while unmounting {})", why, at);
                false
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = wait;
        false
    }
}

/// `unmount` with the wait chosen by the caller, and the storage-kit fallback behind `release_now`.
///
/// The wait is a parameter because only the caller knows how long the person in front of the window
/// will wait (see `UNMOUNT_GRACE`).
pub async fn unmount_within(at: &str, wait: Duration) {
    if at.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        if release_now(at, wait).await {
            return;
        }
        // The one that asks the system politely, and the one that can block for a minute: last.
        match run("/usr/sbin/diskutil", &["unmount", "force", at], wait).await {
            Ok(out) if out.ok => log::info!("[PhoneMount] Unmounted {} (diskutil)", at),
            Ok(out) => log::warn!(
                "[PhoneMount] diskutil could not unmount {}: {} {}",
                at,
                out.out.trim(),
                out.err.trim()
            ),
            // A silent refusal is what made this a defect in the first place.
            Err(why) => log::warn!("[PhoneMount] {} (while unmounting {})", why, at),
        }
    }
    #[cfg(target_os = "windows")]
    {
        match run(&system32("net.exe"), &["use", at, "/delete", "/y"], wait).await {
            Ok(out) if out.ok => log::info!("[PhoneMount] Unmounted {}", at),
            Ok(out) => log::warn!(
                "[PhoneMount] net use could not release {}: {} {}",
                at,
                out.out.trim(),
                out.err.trim()
            ),
            Err(why) => log::warn!("[PhoneMount] {} (while unmounting {})", why, at),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match run("gio", &["mount", "-u", at], wait).await {
            Ok(out) if out.ok => log::info!("[PhoneMount] Unmounted {}", at),
            Ok(out) => log::warn!(
                "[PhoneMount] gio could not unmount {}: {} {}",
                at,
                out.out.trim(),
                out.err.trim()
            ),
            Err(why) => log::warn!("[PhoneMount] {} (while unmounting {})", why, at),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (at, wait);
    }
}

/// How long a volume that is still busy after its endpoint stopped is given to let go: the retry
/// ladder in `phone::take_down` takes one second per attempt, this many times. Measured on this
/// desk: `umount` answered `Resource busy` while the endpoint answered and for the first seconds
/// after it stopped, and released the same volume in 0.013 s once that pending I/O had failed.
pub const UNMOUNT_RETRIES: u32 = 10;

/// `unmount` for the last moments of the process, where there is no runtime left to await in.
///
/// The child is polled rather than waited on: a file manager that is busy with the volume must not
/// hold the app's exit open.
pub fn unmount_sync(at: &str) {
    if at.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        // `umount`, not `diskutil`, for the same reason as `unmount_within`: on a WebDAV mount the
        // storage-kit route blocks in `open()` for well over a minute, and the exit path is the one
        // that must not carry that.
        run_sync("/sbin/umount", &[at]);
    }
    #[cfg(target_os = "windows")]
    {
        run_sync(&system32("net.exe"), &["use", at, "/delete", "/y"]);
    }
    #[cfg(target_os = "linux")]
    {
        run_sync("gio", &["mount", "-u", at]);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = at;
    }
}

/// Open the file manager at the volume.
pub fn reveal(at: &str) {
    if at.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    let (program, args) = ("/usr/bin/open", vec![at.to_string()]);
    #[cfg(target_os = "windows")]
    let (program, args) = (system32("explorer.exe"), vec![format!("{}\\", at)]);
    #[cfg(target_os = "linux")]
    let (program, args) = ("xdg-open", vec![at.to_string()]);
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let (program, args) = ("", Vec::<String>::new());
    if program.is_empty() {
        return;
    }
    let _ = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

// -------------------------------------------------------------------------------------------------
// Running the system's own tools
// -------------------------------------------------------------------------------------------------

struct Outcome {
    ok: bool,
    out: String,
    err: String,
}

/// Run one of the system's tools and collect what it said. `Err` is the tool not running at all or
/// not finishing in time — never an exit status, which is the caller's to read.
async fn run(program: &str, args: &[&str], wait: Duration) -> Result<Outcome, String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(wait, command.output()).await {
        Ok(Ok(out)) => Ok(Outcome {
            ok: out.status.success(),
            out: String::from_utf8_lossy(&out.stdout).to_string(),
            err: String::from_utf8_lossy(&out.stderr).to_string(),
        }),
        Ok(Err(e)) => Err(format!("{} could not run: {}", program, e)),
        Err(_) => Err(format!("{} did not finish in {} s", program, wait.as_secs())),
    }
}

/// `run`, synchronously, with the same bound and the same silence.
fn run_sync(program: &str, args: &[&str]) {
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if started.elapsed() >= Duration::from_secs(5) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return,
        }
    }
}

#[cfg(target_os = "windows")]
fn system32(exe: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    format!("{}\\System32\\{}", root, exe)
}

#[cfg(target_os = "linux")]
fn gvfs_dir() -> std::path::PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".to_string());
    std::path::PathBuf::from(base).join("gvfs")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_table_line_parses_the_mount_point() {
        // The lines macOS 27 really writes, copied from `/sbin/mount` after a Finder mount of a
        // throwaway WebDAV server: the URL as mounted, ` on `, the node, then the options. The
        // earlier fixture here (`map <host>:<port>/… on …`) was invented and hid two things the
        // real line has — the scheme and a trailing slash on the mounted path.
        let table = "/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)\n\
devfs on /dev (devfs, local, nobrowse)\n\
http://localhost:50914/9f3a1c2b/Phone/ on /Volumes/Phone (webdav, nodev, noexec, nosuid, mounted by developer)\n\
http://localhost:50915/aa00bb/Phone/ on /Volumes/Phone 2 (webdav, nodev, noexec, nosuid, mounted by developer)\n";
        assert_eq!(
            mac_mount_point(table, "localhost", 50914),
            "/Volumes/Phone",
            "the mount point is what follows ` on ` and precedes the options"
        );
        assert_eq!(
            mac_mount_point(table, "localhost", 50915),
            "/Volumes/Phone 2",
            "a space in the volume's name does not split the path"
        );
    }

    #[test]
    fn a_volume_named_after_its_phone_does_not_confuse_the_separator() {
        // The volume is named from the phone's own name, and that name is in the URL: "Vasanth's
        // Phone" is ordinary, "Phone on Desk" is possible, and a node may carry a parenthesis.
        // Reading the node from the last ` on ` and cutting the options before it keeps all three.
        let table = "http://localhost:50916/9f3a1c2b/Phone on Desk/ on /Volumes/Phone on Desk (webdav, nodev, noexec, nosuid, mounted by developer)\n\
http://localhost:50917/9f3a1c2b/Phone (old)/ on /Volumes/Phone (old) (webdav, nodev, mounted by developer)\n";
        assert_eq!(
            mac_mount_point(table, "localhost", 50916),
            "/Volumes/Phone on Desk"
        );
        assert_eq!(
            mac_mount_point(table, "localhost", 50917),
            "/Volumes/Phone (old)"
        );
    }

    #[test]
    fn no_line_means_not_mounted() {
        // The root is mounted and something else is, but not this endpoint: the answer is nothing,
        // never `/` or another volume's path.
        let table = "/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)\n\
http://localhost:50999/zz/Other/ on /Volumes/Other (webdav, nodev)\n";
        assert_eq!(mac_mount_point(table, "localhost", 50914), "");
        assert_eq!(mac_mount_point("", "localhost", 50914), "");
        assert_eq!(
            mac_mount_point("http://localhost:5091/aa/Phone/ on /Volumes/Phone (webdav)\n", "localhost", 50914),
            "",
            "a port that only starts the same is another mount"
        );
    }

    #[test]
    fn the_mounts_url_host_is_loopback() {
        // The server and these readers must agree on the URL's host or a mounted drive is one the
        // poll never finds; and the host must be loopback, so nothing on the network can reach the
        // endpoint at all (`contracts/webdav.md` §Endpoint).
        use std::net::ToSocketAddrs;
        assert_eq!(HOST, crate::phone::dav::HOST, "one spelling, both sides");
        let loopback = (HOST, 0)
            .to_socket_addrs()
            .expect("the mount's host resolves")
            .any(|addr| addr.ip().is_loopback());
        assert!(loopback, "loopback, so nothing on the network reaches it: {}", HOST);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_url_names_a_host_no_keychain_item_lives_at() {
        // macOS's WebDAV client looks a keychain item up for the URL's host *before* it connects,
        // and blocks on that item's password when it belongs to another app — observed on this desk
        // against a throwaway server on `127.0.0.1:18080` (the address a locally run proxy had
        // stored an item at) while the same server on `localhost` mounted with no dialog.
        assert_ne!(
            HOST, "127.0.0.1",
            "the address other local tools keep credentials for"
        );
    }

    #[test]
    fn windows_without_webclient_states_the_command() {
        // FR-013: the person is told what to run, not left with a silent failure.
        assert!(
            WEBCLIENT_HELP.contains("sc start WebClient"),
            "the exact command: {}",
            WEBCLIENT_HELP
        );
        assert!(
            WEBCLIENT_HELP.contains("FileSizeLimitInBytes") && WEBCLIENT_HELP.contains("BasicAuthLevel"),
            "and the two settings a big file and a plain-http mount need: {}",
            WEBCLIENT_HELP
        );
        // Error 67 is the one a stopped WebClient gives: that is the sentence.
        let said = "System error 67 has occurred.\nThe network name cannot be found.";
        assert_eq!(windows_mount_error(said), WEBCLIENT_HELP);
        // Any other failure is Windows' own words, because those are what a person can act on.
        let other = windows_mount_error("System error 5 has occurred.\nAccess is denied.");
        assert!(
            other.contains("Access is denied"),
            "the system's own sentence is kept: {}",
            other
        );
        assert!(
            !other.contains("sc start WebClient"),
            "and the WebClient advice is not given for something else: {}",
            other
        );
    }

    #[test]
    fn a_net_use_line_gives_the_drive_letter() {
        let table = "New connections will be remembered.\n\n\
Status       Local     Remote                    Network\n\
-------------------------------------------------------------------------------\n\
OK           Z:        \\\\127.0.0.1@50914\\9f3a\\Phone     Microsoft Windows Network\n\
The command completed successfully.\n";
        assert_eq!(windows_drive(table, "127.0.0.1", 50914), "Z:");
        assert_eq!(windows_drive(table, "127.0.0.1", 50915), "");
        assert_eq!(windows_drive("", "127.0.0.1", 50914), "");
    }

    #[test]
    fn gvfs_folder_is_matched_by_host_and_port() {
        let names = vec![
            "dav:host=127.0.0.1,port=50999,ssl=false".to_string(),
            "dav:host=127.0.0.1,port=50914,ssl=false,user=x".to_string(),
            "smb-share:server=192.168.4.9".to_string(),
        ];
        assert_eq!(
            gvfs_name(&names, "127.0.0.1", 50914),
            "dav:host=127.0.0.1,port=50914,ssl=false,user=x"
        );
        assert_eq!(gvfs_name(&names, "127.0.0.1", 50915), "");
    }
}
