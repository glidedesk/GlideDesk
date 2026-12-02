// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// The phone's storage as a drive, without ADB: a WebDAV server on loopback in front of the
// paired session, which Finder mounts as a network volume and Explorer maps to a drive letter.
//
// Port of `TwinDesk/shared/phonedrive.js`'s surface (`OPTIONS`, `PROPFIND`, the XML, the hidden
// and sidecar rules, the quota at the root) with a different backend: every call becomes an
// `fs.*`/`file.*` exchange with the phone (`../specs/003-mount-without-adb/contracts/webdav.md`).
// Nothing is read from this computer's filesystem except a spool file for one request.
//
// Three rules the reference makes and this keeps:
//   * the secret is the URL's first segment, so another local app cannot guess its way in; a wrong
//     one is `404` and never a hint;
//   * `.DS_Store` and `._*` (and Explorer's `desktop.ini`/`Thumbs.db`) live in memory for the life
//     of the mount: the file manager's own bookkeeping must not land on the phone;
//   * a folder the phone will not list is an error, never an empty folder — an empty drive is
//     indistinguishable from a phone that lost All-files access, and that was the whole problem.
//
// The backend is a trait (`Volume`) for one reason: the surface has to be testable without a
// phone, a session or a Tauri app. Production is `PhoneVolume`, which asks the hub broker
// (`phone/broker.rs`) and waits for the answer the dispatcher hands it.
use std::collections::HashMap;
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, TimeZone, Utc};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::network::WireMessage;

use super::broker::{HubBroker, Key};
use super::filein::{FileIn, DID_NOT_VERIFY};
use super::fileout::{self, FileOut};
use super::wire::PhoneWire;

/// The verbs this surface answers, in the order the reference advertises them.
const ALLOW: &str = "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK";

/// A request's head. Over this the connection is answered `431` rather than buffered: a file
/// manager sends a few hundred bytes of headers, and anything else is not one.
const MAX_HEAD: usize = 32 * 1024;

/// A request body that is not a file's. The only one this server reads entirely is a sidecar.
const MAX_SIDECAR: usize = 1024 * 1024;

/// How long the head or a body read may stall before the connection is dropped. A big upload is
/// not a stall: it keeps sending, and the timeout is per read, not for the whole request.
const IO_TIMEOUT: Duration = Duration::from_secs(120);

/// The address the listener binds: the IPv4 loopback, the one address every macOS has.
///
/// A second address in the same /8 (say `127.0.0.99`) would keep macOS's keychain out of the way
/// for the reason below, but it cannot be bound: a stock macOS has only `127.0.0.1` on `lo0`, and
/// adding another needs `sudo ifconfig lo0 alias`. `bind` then fails `EADDRNOTAVAIL` (49).
const BIND: &str = "127.0.0.1";

/// The host the drive's URL names, and the one the mount table is read with.
///
/// On macOS it is not the address it binds. macOS's WebDAV client looks an internet-password item
/// up for the URL's *host* before it connects — once, eagerly, not after a 401 — and asks the
/// keychain for that item's contents. `127.0.0.1` is where a locally run proxy keeps one (observed
/// on this desk: `acct=OmniRoute`, port 20128, path `/v1`), and a walled-off item turns a mount into
/// "webdavfs_agent wants to use your confidential information stored in '127.0.0.1'", waiting on a
/// password no mount can type. That lookup matches the host alone: the same dialog appeared for a
/// throwaway server on `127.0.0.1:18080`.
///
/// `localhost` resolves to the same loopback and is a name no proxy stores a password under; the
/// mount is then silent (observed: `mount volume "http://localhost:18080/abc123/Phone"` mounted at
/// `/Volumes/Phone` with no dialog). The client tries `::1` first, is refused, and reconnects to
/// `127.0.0.1` without a visible pause (observed against an IPv4-only listener). Nothing on the
/// network can reach either, and the secret in the path is still what keeps other local apps out
/// (`../specs/003-mount-without-adb/contracts/webdav.md`).
///
/// Windows' redirector and GVFS have no such lookup, and both connect to the address without
/// guessing between two families, so there they keep `127.0.0.1`.
#[cfg(target_os = "macos")]
pub const HOST: &str = "localhost";
#[cfg(not(target_os = "macos"))]
pub const HOST: &str = "127.0.0.1";

/// How long a DAV request waits for the phone. Longer than the page's `fs.list` wait because a
/// file manager's own request cannot show a "try again" the way a page can.
pub const DAV_ASK: Duration = Duration::from_secs(10);

/// How long one `GET` waits for the phone to send the file. A photo arrives in a moment, a video
/// taking minutes is a normal read, and the contract gives a read its own window
/// (`contracts/webdav.md` §Failures).
pub const READ_WAIT: Duration = Duration::from_secs(120);

/// How long a write (`PUT`, `COPY`) waits for the phone's batch to end.
pub const WRITE_WAIT: Duration = Duration::from_secs(120);

/// How deep a `COPY` of a folder walks. A drive that is deeper than this is a mistake on the
/// phone, and copying it would take longer than the file manager is willing to wait.
const MAX_COPY_DEPTH: usize = 16;

/// Said when there is no session to ask. The page's `mount.message` says the same in its words.
pub const NO_PHONE: &str =
    "The phone is not connected. Connect it in GlideDesk, then mount the drive again.";

// -------------------------------------------------------------------------------------------------
// The backend: what the DAV layer needs from the phone
// -------------------------------------------------------------------------------------------------

/// A future the trait can hand out without naming `async fn` in a trait (no new dependency).
pub type Answer<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// One entry as the phone lists it (`FsBrowse.kt list`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Entry {
    pub name: String,
    #[serde(default)]
    pub dir: bool,
    #[serde(default)]
    pub size: u64,
    /// Millis since the epoch, as the phone's `File.lastModified()`.
    #[serde(default)]
    pub at: u64,
}

/// A folder's listing, with the phone's free and total bytes when it sent them.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub items: Vec<Entry>,
    pub free: Option<u64>,
    pub total: Option<u64>,
}

impl Listing {
    /// Free and used bytes, in the order the XML wants them. `None` when the phone did not say.
    fn quota(&self) -> Option<(u64, u64)> {
        match (self.free, self.total) {
            (Some(free), Some(total)) => Some((free, total.saturating_sub(free))),
            _ => None,
        }
    }

    /// The phone's answer as a `fs.list` packet. Its `error` is the phone's own sentence.
    fn from_answer(value: serde_json::Value) -> Result<Self, Fail> {
        if let Some(err) = value
            .get("error")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            // `fs.list` has exactly two failures (`FsBrowse.kt:54`): All-files access is off, or
            // the folder is not there any more. An empty listing for either is the bug this
            // feature removes, so they are two different answers.
            return Err(if err.contains("All files access") {
                Fail::Refused(err.to_string())
            } else {
                Fail::Missing
            });
        }
        #[derive(Deserialize)]
        struct Body {
            #[serde(default)]
            items: Vec<Entry>,
            #[serde(default)]
            free: Option<u64>,
            #[serde(default)]
            total: Option<u64>,
        }
        let body: Body = serde_json::from_value(value).map_err(|e| {
            Fail::Failed(format!("The phone's folder listing did not parse: {}", e))
        })?;
        Ok(Self {
            items: body.items,
            free: body.free,
            total: body.total,
        })
    }
}

/// Why the phone could not answer, in the terms HTTP has for it.
#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// No session to ask: `503`.
    NoPhone,
    /// The phone said no, with its own sentence: `403`.
    Refused(String),
    /// It did not answer in time: `504`.
    Timeout(String),
    /// It is not there: `404`.
    Missing,
    /// The bytes arrived but did not verify: `502`, and no body — nothing of it is trustworthy.
    Corrupt,
    /// The phone refused the write, with its sentence: `409`.
    Conflict(String),
    /// Anything else, stated: `502`.
    Failed(String),
}

/// One `fs.do` (`FsBrowse.kt` `act`), named as the phone names it.
///
/// The phone can do three things to a folder, and two of them are not a general file operation:
/// `rename` stays inside the item's own folder (`File(f.parentFile, name)`), so a move across
/// folders is a copy and a delete here, and `mkdir` takes the parent plus the new name rather than
/// a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `fs.do {a: mkdir, path: parent, name}`.
    Mkdir { parent: String, name: String },
    /// `fs.do {a: rename, path: item, name}` — the same folder, a new name.
    Rename { path: String, name: String },
    /// `fs.do {a: delete, path: parent, paths}`.
    Delete { parent: String, paths: Vec<String> },
}

impl Action {
    /// The packet that asks the phone for this (`FsBrowse.act` reads `a`, `path`, `name`, `paths`).
    fn packet(&self, r#ref: &str) -> WireMessage {
        let mut pkt = WireMessage {
            t: "fs.do".to_string(),
            ref_: Some(r#ref.to_string()),
            ..Default::default()
        };
        match self {
            Action::Mkdir { parent, name } => {
                pkt.path = Some(parent.clone());
                pkt.name = Some(name.clone());
                pkt.extra.insert("a".to_string(), json!("mkdir"));
            }
            Action::Rename { path, name } => {
                pkt.path = Some(path.clone());
                pkt.name = Some(name.clone());
                pkt.extra.insert("a".to_string(), json!("rename"));
            }
            Action::Delete { parent, paths } => {
                pkt.path = Some(parent.clone());
                pkt.extra.insert("a".to_string(), json!("delete"));
                pkt.extra.insert("paths".to_string(), json!(paths));
            }
        }
        pkt
    }
}

/// The phone's storage, as the DAV surface sees it. Production: `PhoneVolume`; tests: a map.
pub trait Volume: Send + Sync + 'static {
    /// Whether a phone is on the session. Every verb answers `503` when it is not.
    fn connected(&self) -> bool;
    /// `fs.list {path, hidden: true}`. `""` is the storage root.
    fn list(&self, folder: &str) -> Answer<Result<Listing, Fail>>;
    /// `fs.save {paths: [path]}` and the offered file that answers it: a local spool, complete
    /// and verified before this resolves (`filein.rs` verifies the length and the sha256).
    ///
    /// The caller owns the spool and removes it. A spool whose checksum failed never gets here:
    /// that is `Fail::Corrupt`.
    fn save(&self, path: &str) -> Answer<Result<PathBuf, Fail>>;
    /// Write one complete local file into `folder` on the phone, named `name`.
    ///
    /// Resolves when the phone's batch ends (`files.done`), so a `201` means the bytes are on the
    /// phone, not merely offered. The caller owns `spool` and removes it.
    fn upload(&self, folder: &str, name: &str, spool: PathBuf) -> Answer<Result<(), Fail>>;
    /// One `fs.do`, resolving when the phone says it is done. A refusal is `Fail::Refused` with
    /// the phone's own sentence, which the surface turns into `409`.
    fn act(&self, action: Action) -> Answer<Result<(), Fail>>;
}

/// The paired session behind the drive.
pub struct PhoneVolume {
    broker: Arc<HubBroker>,
    wire: Arc<dyn PhoneWire>,
    filein: Arc<FileIn>,
    fileout: Arc<FileOut>,
    /// Where a `GET`'s spool is written: one directory per read, removed after it is served.
    spool_root: PathBuf,
}

impl PhoneVolume {
    pub fn new(
        broker: Arc<HubBroker>,
        wire: Arc<dyn PhoneWire>,
        filein: Arc<FileIn>,
        fileout: Arc<FileOut>,
        spool_root: PathBuf,
    ) -> Self {
        Self {
            broker,
            wire,
            filein,
            fileout,
            spool_root,
        }
    }
}

impl Volume for PhoneVolume {
    fn connected(&self) -> bool {
        self.wire.has_phone()
    }

    fn list(&self, folder: &str) -> Answer<Result<Listing, Fail>> {
        let folder = folder.to_string();
        let broker = self.broker.clone();
        let wire = self.wire.clone();
        Box::pin(async move {
            if !wire.has_phone() {
                return Err(Fail::NoPhone);
            }
            // `hidden: true` because the DAV layer does its own hiding: the phone's `hidden:false`
            // also drops user dotfiles, and a drive that cannot show `.nomedia` is not the phone's
            // storage. The broker keys a listing by folder only, so every listing asks this way.
            let ask = {
                let folder = folder.clone();
                let wire = wire.clone();
                move || {
                    let mut pkt = WireMessage {
                        t: "fs.list".to_string(),
                        path: Some(folder),
                        ..Default::default()
                    };
                    pkt.extra.insert("hidden".to_string(), json!(true));
                    wire.send(pkt);
                }
            };
            let answer = broker
                .ask_with(Key::List(folder), "the folders", ask, DAV_ASK)
                .await
                // Every failure `ask` returns is the phone not answering: a timeout, or a waiter
                // whose answer channel went with the task.
                .map_err(Fail::Timeout)?;
            Listing::from_answer(answer)
        })
    }

    fn save(&self, path: &str) -> Answer<Result<PathBuf, Fail>> {
        let path = path.to_string();
        let filein = self.filein.clone();
        let wire = self.wire.clone();
        let root = self.spool_root.clone();
        Box::pin(async move {
            if !wire.has_phone() {
                return Err(Fail::NoPhone);
            }
            let name = base_of(&path, "");
            // One directory per read: two concurrent reads of `IMG_0001.JPG` from two folders must
            // not land on each other's spool, and the name is all the phone's offer carries.
            let dir = root.join(new_secret());
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| Fail::Failed(format!("No place to put the file: {}", e)))?;
            // The person's own read is taken even with "Take files from …" off: it is the mount
            // asking, not a stranger sending (`filein.rs open_asked_window`).
            filein.open_asked_window();
            let rx = filein.expect_file(&name, dir.clone());
            let mut pkt = WireMessage {
                t: "fs.save".to_string(),
                ..Default::default()
            };
            pkt.extra.insert("paths".to_string(), json!([path]));
            wire.send(pkt);
            match tokio::time::timeout(READ_WAIT, rx).await {
                Ok(Ok(Ok(file))) => Ok(file),
                Ok(Ok(Err(why))) if why == DID_NOT_VERIFY => Err(Fail::Corrupt),
                Ok(Ok(Err(why))) => Err(Fail::Failed(why)),
                Ok(Err(_)) => Err(Fail::Failed(
                    "The phone stopped before the file arrived.".to_string(),
                )),
                Err(_) => Err(Fail::Timeout(format!(
                    "The phone did not send the file within {} s",
                    READ_WAIT.as_secs()
                ))),
            }
        })
    }

    fn upload(&self, folder: &str, name: &str, spool: PathBuf) -> Answer<Result<(), Fail>> {
        let folder = folder.to_string();
        let name = name.to_string();
        let broker = self.broker.clone();
        let fileout = self.fileout.clone();
        let wire = self.wire.clone();
        Box::pin(async move {
            if !wire.has_phone() {
                return Err(Fail::NoPhone);
            }
            // The batch is named here, not by the pipeline, so the waiter exists before the first
            // offer goes out: the phone can answer `files.done` before the send returns, and a
            // waiter registered afterwards would miss its own answer.
            let batch = fileout::new_batch();
            let key = Key::Batch(batch.clone());
            let (rx, first) = broker.join(&key);
            debug_assert!(first, "a batch id nobody has used is nobody else's");
            if let Err(why) = fileout.upload_into_with(&folder, std::slice::from_ref(&spool), &batch) {
                // Nothing was offered (an unreadable spool, a folder the phone could not be given):
                // the request fails now, rather than waiting out a batch that does not exist.
                broker.forget_unwatched(&key);
                return Err(Fail::Refused(why));
            }
            match tokio::time::timeout(WRITE_WAIT, rx).await {
                Ok(Ok(answer)) => {
                    if answer.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                        Ok(())
                    } else {
                        Err(Fail::Refused(format!(
                            "The phone did not finish writing {}",
                            name
                        )))
                    }
                }
                Ok(Err(_)) => Err(Fail::Failed(
                    "The phone stopped while the file was being written.".to_string(),
                )),
                Err(_) => Err(Fail::Timeout(format!(
                    "The phone did not finish writing {} within {} s",
                    name,
                    WRITE_WAIT.as_secs()
                ))),
            }
        })
    }

    fn act(&self, action: Action) -> Answer<Result<(), Fail>> {
        let broker = self.broker.clone();
        let wire = self.wire.clone();
        Box::pin(async move {
            if !wire.has_phone() {
                return Err(Fail::NoPhone);
            }
            // `fs.done` echoes the `ref`: two deletes in one folder cannot be told apart by path.
            let r#ref = fileout::new_batch();
            let pkt = action.packet(&r#ref);
            let answer = broker
                .ask_with(Key::Ref(r#ref), "the change", || wire.send(pkt), DAV_ASK)
                .await
                .map_err(Fail::Timeout)?;
            if answer.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                return Ok(());
            }
            let why = answer
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Err(if why.is_empty() {
                Fail::Refused("The phone did not make the change".to_string())
            } else {
                Fail::Refused(why)
            })
        })
    }
}

// -------------------------------------------------------------------------------------------------
// The server
// -------------------------------------------------------------------------------------------------

/// A mounted drive's endpoint: one listener, one secret, one volume name.
pub struct DavServer {
    inner: Arc<Inner>,
    port: u16,
    shutdown: Arc<tokio::sync::Notify>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl DavServer {
    /// Bind loopback on a port the OS picks and start answering.
    ///
    /// Binding `:0` is the contract's answer to "the port is taken": there is no retry loop and no
    /// failure to report, because a taken port was never asked for (`contracts/webdav.md` §Endpoint).
    pub async fn start(volume: Arc<dyn Volume>, name: &str) -> io::Result<Arc<Self>> {
        let listener = TcpListener::bind((BIND, 0)).await?;
        let port = listener.local_addr()?.port();
        let inner = Arc::new(Inner::new(volume, &new_secret(), &sanitise_volume(name)));
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn(accept_loop(
            listener,
            inner.clone(),
            shutdown.clone(),
        ));
        Ok(Arc::new(Self {
            inner,
            port,
            shutdown,
            task: Mutex::new(Some(task)),
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The URL the mounter hands the system. The loopback address and the bound port, never a name.
    pub fn url(&self) -> String {
        format!("http://{}:{}{}", HOST, self.port, self.root_path())
    }

    /// `/​<secret>/<volume>`, the part every request must start with.
    pub fn root_path(&self) -> String {
        self.inner.root_path()
    }

    /// Answer `503` to everything from here on, and keep the listener up.
    ///
    /// This is what lets a volume be taken down quickly. macOS's `webdavfs` keeps the volume busy
    /// for as long as it has requests it is waiting on, and a listener that has simply gone makes
    /// those requests wait out their timeout: measured on this desk, `umount` answered `Resource
    /// busy` for over ten seconds after the endpoint was closed. A `503` is an answer — the client
    /// gives up on that I/O at once, lets go of the volume, and the unmount lands.
    pub fn quiesce(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
    }

    /// Stop answering. A mount that loses its server hangs the file manager, so the caller
    /// unmounts first and then stops the listener (`contracts/webdav.md` §Failures).
    pub async fn stop(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.shutdown.notify_one();
        let task = self.task.lock().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        let _ = tokio::fs::remove_dir_all(&self.inner.spool_root).await;
    }
}

async fn accept_loop(
    listener: TcpListener,
    inner: Arc<Inner>,
    shutdown: Arc<tokio::sync::Notify>,
) {
    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let inner = inner.clone();
                    tokio::spawn(async move {
                        if let Err(e) = serve(stream, inner).await {
                            log::debug!("[DAV] Connection ended: {}", e);
                        }
                    });
                }
                Err(e) => {
                    // One refused connection is not a reason to stop the drive.
                    log::warn!("[DAV] Could not accept: {}", e);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    }
}

async fn serve(stream: TcpStream, inner: Arc<Inner>) -> io::Result<()> {
    let started = std::time::Instant::now();
    let (rd, wr) = stream.into_split();
    let req = match read_request(Conn::new(rd)).await {
        Ok(req) => req,
        Err(code) => {
            log::info!(
                "[DAV] request that could not be read -> {} ({} ms)",
                code,
                started.elapsed().as_millis()
            );
            return write_response(wr, Response::empty(code)).await;
        }
    };
    // Every request and how long it took. macOS's `webdavfs` can take the best part of a minute to
    // let go of a volume, and the only way to tell "it is asking us something slow" from "it is
    // slow on its own" is to have this line for the minute it happens in (`../docs/mount.md`).
    // The secret is redacted: it is the volume's only authentication, and this line is written
    // for every request it protects.
    let said = format!("{} {}", req.method, redact_target(&req.target));
    let res = inner.answer(req).await;
    let status = res.status;
    let out = write_response(wr, res).await;
    log::info!(
        "[DAV] {} -> {} in {} ms",
        said,
        status,
        started.elapsed().as_millis()
    );
    out
}

/// Everything a request touches: the phone, this run's secret, and the sidecars in memory.
struct Inner {
    volume: Arc<dyn Volume>,
    secret: String,
    volume_name: String,
    /// The computer's own bookkeeping, served back but never written to the phone. Phone path →
    /// its bytes, for the life of the mount (`contracts/webdav.md` §Names).
    sidecars: Mutex<HashMap<String, Sidecar>>,
    /// Where a `PUT`'s body goes until the phone has it: one directory per request, removed after
    /// the upload. Nothing else on this computer is read or written by the surface.
    spool_root: PathBuf,
    /// One write at a time per phone path (FR-017). A second `PUT` of the same file waits for the
    /// first, so two saves cannot delete and write each other's half of one name. The map keeps one
    /// empty lock per path written in this mount: a few dozen bytes each, and the mount is short.
    writing: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    closed: AtomicBool,
}

#[derive(Clone)]
struct Sidecar {
    data: Vec<u8>,
    at: u64,
}

/// What a lookup found: the entry itself, its children when they were asked for, and the quota
/// the root carries.
struct Lookup {
    stat: Stat,
    children: Vec<Entry>,
    quota: Option<(u64, u64)>,
}

#[derive(Clone)]
struct Stat {
    dir: bool,
    size: u64,
    at: u64,
    name: String,
}

impl Stat {
    fn from_entry(e: &Entry) -> Self {
        Self {
            dir: e.dir,
            size: e.size,
            at: e.at,
            name: e.name.clone(),
        }
    }
}

impl Inner {
    fn new(volume: Arc<dyn Volume>, secret: &str, volume_name: &str) -> Self {
        // Per mount, at random, and not named after the secret: this directory holds a person's
        // files while a request is answered, so its name must not leak the one thing that
        // authenticates the volume, and its mode must keep other local users out. It used to be
        // `temp_dir()/glidedesk-dav-<secret>` with whatever the umask gave it; it is created on
        // the first upload, so a mount that never writes leaves nothing behind.
        let spool_root = std::env::temp_dir().join(format!("glidedesk-dav-{}", new_secret()));
        Self {
            volume,
            secret: secret.to_string(),
            volume_name: volume_name.to_string(),
            // Spotlight's marker is there from the first request, at the root only, empty, and
            // in memory: the phone never has a file it did not put there (`NEVER_INDEX`).
            sidecars: Mutex::new(HashMap::from([(
                NEVER_INDEX.to_string(),
                Sidecar {
                    data: Vec::new(),
                    at: crate::mesh::session::now_ms(),
                },
            )])),
            spool_root,
            writing: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    fn root_path(&self) -> String {
        format!("/{}/{}", self.secret, encode(&self.volume_name))
    }

    async fn answer(&self, mut req: Req) -> Response {
        let method = req.method.to_ascii_uppercase();
        if method == "OPTIONS" {
            return Response::empty(200)
                .header("DAV", "1, 2")
                .header("MS-Author-Via", "DAV")
                .header("Allow", ALLOW);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Response::text(503, NO_PHONE);
        }
        let Some(decoded) = decode_target(&req.target) else {
            return Response::empty(400);
        };
        // Windows looks above the volume while mapping (`windows/phonedrive.js` `above`): an
        // empty collection, never a 404 for the path the client is standing on.
        if self.above(&decoded) {
            return self.above_response(&method, &decoded);
        }
        let path = match self.path_of(&decoded) {
            Ok(p) => p,
            Err(code) => return Response::empty(code),
        };
        if !self.volume.connected() {
            return Response::text(503, NO_PHONE);
        }
        let name = base_of(&path, &self.volume_name);
        match method.as_str() {
            "PROPFIND" => {
                let depth = req.header("depth").map(|d| d.trim() != "0").unwrap_or(true);
                let _ = req.body.drain().await;
                self.propfind(&path, depth).await
            }
            "GET" | "HEAD" => {
                let head_only = method == "HEAD";
                let range = req.header("range").map(|v| v.to_string());
                let _ = req.body.drain().await;
                self.get(&path, head_only, range).await
            }
            // The file manager's own bookkeeping: accepted, kept in memory, never sent to the
            // phone (`contracts/webdav.md` §Names).
            "PUT" if is_sidecar(&name) => match req.body.read_all(MAX_SIDECAR).await {
                Ok(data) => {
                    self.sidecars.lock().insert(
                        path,
                        Sidecar {
                            data,
                            at: crate::mesh::session::now_ms(),
                        },
                    );
                    Response::empty(201)
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => Response::empty(413),
                Err(_) => Response::empty(400),
            },
            "PUT" => self.put(&path, &mut req.body).await,
            "MKCOL" => {
                let _ = req.body.drain().await;
                self.mkcol(&path).await
            }
            "DELETE" => {
                let _ = req.body.drain().await;
                self.delete(&path).await
            }
            "MOVE" | "COPY" => {
                // Read before the body is drained: `drain` needs `req.body` mutably and the header
                // borrows `req`.
                let destination = req.header("destination").map(|v| v.to_string());
                let overwrite = req
                    .header("overwrite")
                    .map(|v| !v.trim().eq_ignore_ascii_case("F"))
                    .unwrap_or(true);
                let _ = req.body.drain().await;
                self.move_or_copy(
                    method == "MOVE",
                    &path,
                    destination.as_deref(),
                    overwrite,
                )
                .await
            }
            "LOCK" => {
                let _ = req.body.drain().await;
                lock_response()
            }
            "UNLOCK" => {
                let _ = req.body.drain().await;
                Response::empty(204)
            }
            // A file manager's own metadata (tags, comments) has nowhere to go on the phone:
            // answering `207` with an empty `propstat` is what Office and Explorer expect, and it
            // says nothing was changed.
            "PROPPATCH" => {
                let _ = req.body.drain().await;
                self.proppatch(&path)
            }
            _ => {
                let _ = req.body.drain().await;
                Response::empty(405).header("Allow", ALLOW)
            }
        }
    }

    /// `PUT`: the body to a spool, the folder checked first, then one file offered to the phone.
    ///
    /// The parent is listed before anything is offered because the phone's `fs.expect` for a
    /// folder that is not there says nothing at all (`FsBrowse.kt:107` returns silently), and a
    /// silent expectation would leave this request waiting for a batch that never starts.
    async fn put(&self, path: &str, body: &mut Body) -> Response {
        if path.is_empty() {
            let _ = body.drain().await;
            return Response::empty(405).header("Allow", ALLOW);
        }
        let name = base_of(path, &self.volume_name);
        if is_hidden(&name) {
            let _ = body.drain().await;
            return Response::empty(403);
        }
        // The body is read into the spool before the turn is taken, so a big upload does not hold
        // the path while it is still arriving; from the folder check to the phone's answer, one
        // writer per path.
        let _turn = self.writing(path).await;
        let parent = parent_of(path).to_string();
        let looked = self.lookup(&parent, true).await;
        let found = match looked {
            Ok(Some(found)) if found.stat.dir => found,
            Ok(Some(_)) => {
                let _ = body.drain().await;
                return Response::text(409, "That is a file on the phone, not a folder.");
            }
            Ok(None) => {
                let _ = body.drain().await;
                return Response::text(409, "That folder is not on the phone any more.");
            }
            Err(fail) => {
                let _ = body.drain().await;
                return write_failed(fail);
            }
        };
        let existing = found.children.iter().find(|e| e.name == name).cloned();
        if existing.as_ref().map(|e| e.dir).unwrap_or(false) {
            let _ = body.drain().await;
            return Response::text(409, "A folder with that name is already there.");
        }

        let spool = match self.spool_file(&name).await {
            Ok(spool) => spool,
            Err(e) => {
                let _ = body.drain().await;
                return Response::text(500, format!("No place to put the upload: {}", e));
            }
        };
        if let Err(fail) = spool_body(body, &spool).await {
            drop_spool(spool).await;
            return match fail {
                Some(sentence) => Response::text(400, sentence),
                None => Response::empty(400),
            };
        }

        // The phone keeps both copies when a name is already there (`Files.kt:403`), so the old
        // name must be free before the upload. It is moved aside rather than deleted: the
        // upload can fail (the phone drops, the write times out), and deleting first made the
        // only copy disappear with it. A failed upload puts the original back.
        let backup = existing.as_ref().map(|_| backup_name(&name));
        if let Some(ref backup) = backup {
            let action = Action::Rename {
                path: path.to_string(),
                name: backup.clone(),
            };
            if let Err(fail) = self.volume.act(action).await {
                drop_spool(spool).await;
                return write_failed(fail);
            }
        }
        let written = self.volume.upload(&parent, &name, spool.clone()).await;
        drop_spool(spool).await;
        match written {
            Ok(()) => {
                if let Some(backup) = backup {
                    // The replacement is on the phone; the old copy is no longer needed.
                    let action = Action::Delete {
                        parent: parent.clone(),
                        paths: vec![join(&parent, &backup)],
                    };
                    let _ = self.volume.act(action).await;
                }
                Response::empty(201)
            }
            Err(fail) => {
                if let Some(backup) = backup {
                    let action = Action::Rename {
                        path: join(&parent, &backup),
                        name: name.clone(),
                    };
                    if self.volume.act(action).await.is_err() {
                        log::warn!(
                            "[DAV] Could not restore {} after a failed upload; it is still at {}",
                            path,
                            join(&parent, &backup)
                        );
                    }
                }
                write_failed(fail)
            }
        }
    }

    /// `MKCOL`: one folder, refused when it is already there (`405`, as `MKCOL` means it).
    async fn mkcol(&self, path: &str) -> Response {
        if path.is_empty() {
            return Response::empty(405).header("Allow", ALLOW);
        }
        let name = base_of(path, &self.volume_name);
        if is_hidden(&name) {
            return Response::empty(403);
        }
        let parent = parent_of(path).to_string();
        match self.lookup(&parent, true).await {
            Ok(Some(found)) if found.stat.dir => {
                if found.children.iter().any(|e| e.name == name) {
                    return Response::text(405, "That folder is already there.").header("Allow", ALLOW);
                }
            }
            Ok(Some(_)) => return Response::text(409, "That is a file on the phone, not a folder."),
            Ok(None) => return Response::text(409, "That folder is not on the phone any more."),
            Err(fail) => return write_failed(fail),
        }
        match self.volume.act(Action::Mkdir { parent, name }).await {
            Ok(()) => Response::empty(201),
            Err(fail) => write_failed(fail),
        }
    }

    /// `DELETE`: the root is never deletable, a sidecar is only in memory, everything else is the
    /// phone's own `fs.do {a: delete}`.
    async fn delete(&self, path: &str) -> Response {
        if path.is_empty() {
            return Response::empty(403);
        }
        let name = base_of(path, &self.volume_name);
        if is_hidden(&name) {
            return Response::empty(403);
        }
        if self.sidecars.lock().remove(path).is_some() {
            return Response::empty(204);
        }
        match self.lookup(path, false).await {
            Ok(Some(_)) => {}
            Ok(None) => return Response::empty(404),
            Err(fail) => return write_failed(fail),
        }
        let action = Action::Delete {
            parent: parent_of(path).to_string(),
            paths: vec![path.to_string()],
        };
        match self.volume.act(action).await {
            Ok(()) => {
                // A folder's own sidecars go with it: the phone never had them, so nothing else
                // will ever remove them.
                let prefix = format!("{}/", path);
                self.sidecars
                    .lock()
                    .retain(|p, _| !p.starts_with(&prefix));
                Response::empty(204)
            }
            Err(fail) => write_failed(fail),
        }
    }

    /// `MOVE` and `COPY`, the two verbs that name a second path.
    ///
    /// The phone can only rename within one folder (`File(f.parentFile, name)`), so a move across
    /// folders is a copy followed by a delete, and a copy is a read (`fs.save`) and a write
    /// (`fs.expect` + offers) — the same two calls a file manager would make.
    async fn move_or_copy(
        &self,
        is_move: bool,
        path: &str,
        destination: Option<&str>,
        overwrite: bool,
    ) -> Response {
        if path.is_empty() {
            return Response::empty(400);
        }
        let Some(destination) = destination.and_then(destination_of) else {
            return Response::empty(400);
        };
        let dest = match self.path_of(&destination) {
            Ok(dest) => dest,
            // A destination outside this volume is the client's mistake, never a write somewhere
            // else: nothing below the volume's root is reachable by any verb.
            Err(_) => return Response::empty(400),
        };
        if dest.is_empty() {
            return Response::empty(400);
        }
        // A folder must not be copied into itself. `A -> A/B` would walk the copy it is making
        // until the depth limit, and a move onto an ancestor (`A/B -> A`) deletes the source
        // before the copy exists. Both are refused here, before anything is deleted or written.
        if dest == path
            || dest.starts_with(&format!("{}/", path))
            || path.starts_with(&format!("{}/", dest))
        {
            return Response::empty(403);
        }
        let dest_name = base_of(&dest, &self.volume_name);
        if is_hidden(&dest_name) {
            return Response::empty(403);
        }
        // One writer per path, and it is the destination that is written.
        let _turn = self.writing(&dest).await;
        let found = match self.lookup(path, false).await {
            Ok(Some(found)) => found,
            Ok(None) => return Response::empty(404),
            Err(fail) => return write_failed(fail),
        };

        // A sidecar is only in memory: moving or copying one is a map operation, and the phone is
        // never asked. A real file with a sidecar's name is refused — that name belongs to the
        // file manager, and writing it to the phone is the bug this whole feature removes.
        // Bound before the branch: a `parking_lot` guard held across an `await` makes this future
        // not `Send`, and every connection is its own task.
        let sidecar = self.sidecars.lock().get(path).cloned();
        if let Some(sc) = sidecar {
            if is_sidecar(&dest_name) {
                self.sidecars.lock().insert(dest, sc);
                if is_move {
                    self.sidecars.lock().remove(path);
                }
                return Response::empty(201);
            }
            // A sidecar becoming a real file on the phone is a write of its bytes.
            let spool = match self.spool_bytes(&dest_name, &sc.data).await {
                Ok(spool) => spool,
                Err(e) => return Response::text(500, format!("No place to put the copy: {}", e)),
            };
            let written = self
                .volume
                .upload(parent_of(&dest), &dest_name, spool.clone())
                .await;
            drop_spool(spool).await;
            return match written {
                Ok(()) => Response::empty(if is_move { 204 } else { 201 }),
                Err(fail) => write_failed(fail),
            };
        }
        if is_sidecar(&dest_name) {
            return Response::empty(403);
        }

        // The destination's folder, and whether the destination is already there.
        let dest_parent = parent_of(&dest).to_string();
        let dest_found = match self.lookup(&dest_parent, true).await {
            Ok(Some(looked)) if looked.stat.dir => looked,
            Ok(Some(_)) => return Response::text(409, "That is a file on the phone, not a folder."),
            Ok(None) => return Response::text(409, "That folder is not on the phone any more."),
            Err(fail) => return write_failed(fail),
        };
        let existing = dest_found
            .children
            .iter()
            .any(|e| e.name == dest_name);
        if existing && !overwrite {
            return Response::empty(412);
        }

        if found.stat.dir {
            // A folder copied or moved onto something else: the phone's `rm -rf` is a delete.
            if existing {
                let action = Action::Delete {
                    parent: dest_parent.clone(),
                    paths: vec![dest.clone()],
                };
                if let Err(fail) = self.volume.act(action).await {
                    return write_failed(fail);
                }
            }
            if let Err(fail) = self.copy_tree(path, &dest, 0).await {
                return write_failed(fail);
            }
            if is_move {
                let action = Action::Delete {
                    parent: parent_of(path).to_string(),
                    paths: vec![path.to_string()],
                };
                if let Err(fail) = self.volume.act(action).await {
                    return write_failed(fail);
                }
            }
            return Response::empty(if existing { 204 } else { 201 });
        }

        if is_move && parent_of(path) == parent_of(&dest) {
            // The phone's own rename, one round trip, no bytes moved.
            if existing {
                let action = Action::Delete {
                    parent: dest_parent,
                    paths: vec![dest.clone()],
                };
                if let Err(fail) = self.volume.act(action).await {
                    return write_failed(fail);
                }
            }
            let action = Action::Rename {
                path: path.to_string(),
                name: dest_name,
            };
            return match self.volume.act(action).await {
                Ok(()) => Response::empty(if existing { 204 } else { 201 }),
                Err(fail) => write_failed(fail),
            };
        }

        // Read, then write: a copy, and the copy a move across folders makes.
        let spool = match self.volume.save(path).await {
            Ok(spool) => spool,
            Err(fail) => return write_failed(fail),
        };
        let written = if existing {
            let action = Action::Delete {
                parent: dest_parent.clone(),
                paths: vec![dest.clone()],
            };
            match self.volume.act(action).await {
                Ok(()) => self.volume.upload(&dest_parent, &dest_name, spool.clone()).await,
                Err(fail) => Err(fail),
            }
        } else {
            self.volume.upload(&dest_parent, &dest_name, spool.clone()).await
        };
        drop_spool(spool).await;
        if let Err(fail) = written {
            return write_failed(fail);
        }
        if is_move {
            let action = Action::Delete {
                parent: parent_of(path).to_string(),
                paths: vec![path.to_string()],
            };
            if let Err(fail) = self.volume.act(action).await {
                return write_failed(fail);
            }
        }
        Response::empty(if existing { 204 } else { 201 })
    }

    /// One folder's contents, into a folder on the phone. The mirrors are made with `fs.do
    /// {a: mkdir}` and the files with a read and a write each — the reference hands the whole tree
    /// to `cp -r`, which this backend does not have.
    async fn copy_tree(&self, from: &str, to: &str, depth: usize) -> Result<(), Fail> {
        {
            if depth > MAX_COPY_DEPTH {
                return Err(Fail::Failed(
                    "That folder is nested too deeply to copy.".to_string(),
                ));
            }
            if !to.is_empty() {
                let mkdir = Action::Mkdir {
                    parent: parent_of(to).to_string(),
                    name: base_of(to, ""),
                };
                match self.volume.act(mkdir).await {
                    // A folder that is already there is the destination of a merge, not a failure.
                    Ok(()) | Err(Fail::Refused(_)) => {}
                    Err(fail) => return Err(fail),
                }
            }
            let listing = self.volume.list(from).await?;
            let children = self.visible(listing.items, from);
            let in_place: Vec<String> = self
                .volume
                .list(to)
                .await
                .map(|listing| listing.items.into_iter().map(|e| e.name).collect())
                .unwrap_or_default();
            for entry in children {
                let child_from = join(from, &entry.name);
                let child_to = join(to, &entry.name);
                if entry.dir {
                    Box::pin(self.copy_tree(&child_from, &child_to, depth + 1)).await?;
                    continue;
                }
                // The phone keeps both copies when a name is already there; this is a copy, so
                // the one it replaces must go first.
                if in_place.contains(&entry.name) {
                    let action = Action::Delete {
                        parent: to.to_string(),
                        paths: vec![child_to.clone()],
                    };
                    match self.volume.act(action).await {
                        Ok(()) | Err(Fail::Missing) => {}
                        Err(fail) => return Err(fail),
                    }
                }
                let spool = self.volume.save(&child_from).await?;
                let written = self.volume.upload(to, &entry.name, spool.clone()).await;
                drop_spool(spool).await;
                written?;
            }
            Ok(())
        }
    }

    /// The turn to write one phone path. Held across the whole delete-and-write, so a second save
    /// of the same file waits instead of removing the file the first is offering.
    async fn writing(&self, path: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let slot = {
            let mut writing = self.writing.lock();
            writing
                .entry(path.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        slot.lock_owned().await
    }

    /// A `PUT`'s spool: a directory of its own, and one fixed file name inside it.
    ///
    /// The name is not the phone's: `upload` is given the real name separately, so this one can
    /// be a constant. That also keeps a peer-chosen `\` or `:` from meaning anything to this
    /// computer's filesystem.
    async fn spool_file(&self, _name: &str) -> io::Result<PathBuf> {
        let dir = self.spool_root.join(new_secret());
        tokio::fs::create_dir_all(&dir).await?;
        // A person's files wait here while a request is answered. The root is created by the
        // first upload rather than at mount, so it is made private now — `create_dir_all` used
        // the umask — as is the directory that holds this one upload.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let private = std::fs::Permissions::from_mode(0o700);
            let _ = std::fs::set_permissions(&self.spool_root, private.clone());
            let _ = std::fs::set_permissions(&dir, private);
        }
        Ok(dir.join("body"))
    }

    /// A spool holding bytes already in memory (a sidecar being moved onto the phone).
    async fn spool_bytes(&self, name: &str, data: &[u8]) -> io::Result<PathBuf> {
        let spool = self.spool_file(name).await?;
        tokio::fs::write(&spool, data).await?;
        Ok(spool)
    }

    /// `PROPPATCH`: a file manager's metadata has nowhere to go, and `207` with an empty
    /// `propstat` is the answer that says so without failing the save it is part of.
    fn proppatch(&self, path: &str) -> Response {
        let href = self.href(path, false);
        Response::multistatus(format!(
            "<D:response><D:href>{}</D:href><D:propstat><D:prop/>\
             <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
            xml(&href)
        ))
    }

    /// `/` and `/<secret>`: the folders above the volume.
    fn above(&self, decoded: &str) -> bool {
        decoded == "/" || decoded == format!("/{}", self.secret)
    }

    fn above_response(&self, method: &str, decoded: &str) -> Response {
        match method {
            "PROPFIND" => {
                let at = crate::mesh::session::now_ms();
                let name = decoded.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                let href = format!("{}/", decoded.trim_end_matches('/'));
                let stat = Stat {
                    dir: true,
                    size: 0,
                    at,
                    name: if name.is_empty() { "/".to_string() } else { name.to_string() },
                };
                Response::multistatus(self.entry_xml(&stat, &href, None))
            }
            "GET" | "HEAD" => Response::text(200, ""),
            _ => Response::empty(405).header("Allow", ALLOW),
        }
    }

    /// The URL path, decoded, to the phone path this server serves. `""` is the storage root.
    ///
    /// `404` is "not this endpoint" (a wrong secret, a path outside the volume) and never a hint
    /// that a secret exists; `403` is "inside the volume but refused", which is only `..` and a
    /// NUL. The phone's own `at()` repeats the check (`FsBrowse.kt:23`): two writers, on purpose.
    fn path_of(&self, decoded: &str) -> Result<String, u16> {
        let mut segments = decoded.split('/').filter(|s| !s.is_empty());
        match segments.next() {
            Some(s) if s == self.secret => {}
            _ => return Err(404),
        }
        match segments.next() {
            Some(s) if s == self.volume_name => {}
            _ => return Err(404),
        }
        let mut parts: Vec<&str> = Vec::new();
        for segment in segments {
            if segment == "." {
                continue;
            }
            if segment == ".." || segment.contains('\0') {
                return Err(403);
            }
            parts.push(segment);
        }
        Ok(parts.join("/"))
    }

    /// The entry at `path`, and its children when they were asked for.
    ///
    /// A folder needs two questions — its parent listing says it is a folder and when it changed,
    /// its own listing says what is in it — and the reference does the same (`_stat` then `_list`).
    /// The root is special-cased: one listing is its stat, its children and its quota.
    async fn lookup(&self, path: &str, want_children: bool) -> Result<Option<Lookup>, Fail> {
        let name = base_of(path, &self.volume_name);
        // Kept names first: `.metadata_never_index` is hidden from every listing *and* has to be
        // found when it is asked for by name, which is what makes Spotlight leave the volume alone
        // (`NEVER_INDEX`).
        if let Some(sc) = self.sidecars.lock().get(path).cloned() {
            return Ok(Some(Lookup {
                stat: Stat {
                    dir: false,
                    size: sc.data.len() as u64,
                    at: sc.at,
                    name,
                },
                children: Vec::new(),
                quota: None,
            }));
        }
        if is_hidden(&name) {
            return Ok(None);
        }
        if path.is_empty() {
            let listing = self.volume.list("").await?;
            let quota = listing.quota();
            let children = if want_children {
                self.visible(listing.items, "")
            } else {
                Vec::new()
            };
            return Ok(Some(Lookup {
                stat: Stat {
                    dir: true,
                    size: 0,
                    at: crate::mesh::session::now_ms(),
                    name: self.volume_name.clone(),
                },
                children,
                quota,
            }));
        }
        let parent = parent_of(path);
        let listing = self.volume.list(parent).await?;
        let Some(entry) = listing.items.iter().find(|e| e.name == name) else {
            return Ok(None);
        };
        let mut children = Vec::new();
        if entry.dir && want_children {
            // A folder that vanished between the two questions is an error, not an empty folder.
            let inside = self.volume.list(path).await?;
            children = self.visible(inside.items, path);
        }
        Ok(Some(Lookup {
            stat: Stat::from_entry(entry),
            children,
            quota: None,
        }))
    }

    /// What a file manager may see of one listing: the phone's entries minus the names that never
    /// exist and the ones this server keeps, plus the sidecars it is holding for this folder.
    fn visible(&self, items: Vec<Entry>, parent: &str) -> Vec<Entry> {
        let mut out: Vec<Entry> = items
            .into_iter()
            .filter(|e| !is_hidden(&e.name) && !is_sidecar(&e.name))
            .collect();
        {
            let sidecars = self.sidecars.lock();
            for (p, sc) in sidecars.iter() {
                if parent_of(p) != parent {
                    continue;
                }
                let name = base_of(p, "");
                if is_hidden(&name) || out.iter().any(|e| e.name == name) {
                    continue;
                }
                out.push(Entry {
                    name,
                    dir: false,
                    size: sc.data.len() as u64,
                    at: sc.at,
                });
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        out
    }

    async fn propfind(&self, path: &str, depth: bool) -> Response {
        let found = match self.lookup(path, depth).await {
            Ok(Some(found)) => found,
            Ok(None) => return Response::empty(404),
            Err(fail) => return failed(fail),
        };
        let mut body = self.entry_xml(&found.stat, &self.href(path, found.stat.dir), found.quota);
        for child in &found.children {
            let child_path = if path.is_empty() {
                child.name.clone()
            } else {
                format!("{}/{}", path, child.name)
            };
            let stat = Stat::from_entry(child);
            body.push_str(&self.entry_xml(&stat, &self.href(&child_path, stat.dir), None));
        }
        Response::multistatus(body)
    }

    /// `GET` and `HEAD`: the stat first, then the file itself.
    ///
    /// The stat is the parent listing, exactly as `PROPFIND` does it; a `HEAD` stops there, so a
    /// file manager checking a size never makes the phone send the file. A `GET` asks for the one
    /// file (`fs.save`), waits for the complete spool, and only then writes a byte — so a checksum
    /// failure is a failed request, not half a file that looks whole.
    async fn get(&self, path: &str, head_only: bool, range: Option<String>) -> Response {
        let found = match self.lookup(path, false).await {
            Ok(Some(found)) => found,
            Ok(None) => return Response::empty(404),
            Err(fail) => return failed(fail),
        };
        // The reference answers a folder with an empty text/plain 200 (`:380`): Finder asks for
        // every item it lists, folders included.
        if found.stat.dir {
            return Response::text(200, "");
        }
        let content_type = type_of(&found.stat.name);
        let last_modified = http_date(found.stat.at);

        // Taken and dropped before the first `await`: a lock held across one makes this future
        // not `Send`, and every connection is its own task.
        let sidecar = if head_only {
            None
        } else {
            self.sidecars.lock().get(path).cloned()
        };
        let (size, data) = if head_only {
            (found.stat.size, FileData::Head)
        } else if let Some(sc) = sidecar {
            let len = sc.data.len() as u64;
            (len, FileData::Bytes(sc.data))
        } else {
            match self.volume.save(path).await {
                Ok(spool) => match tokio::fs::metadata(&spool).await {
                    Ok(meta) => (meta.len(), FileData::File(spool)),
                    Err(e) => {
                        drop_spool(spool).await;
                        return failed(Fail::Failed(format!(
                            "The file arrived but could not be read: {}",
                            e
                        )));
                    }
                },
                Err(fail) => return failed(fail),
            }
        };

        let slice = match range_of(range.as_deref(), size) {
            Ok(slice) => slice,
            Err(()) => {
                return Response::empty(416)
                    .header("Content-Range", &format!("bytes */{}", size))
            }
        };
        let (status, offset, len, content_range) = match slice {
            None => (200, 0, size, None),
            Some((start, end)) => (
                206,
                start,
                end - start + 1,
                Some(format!("bytes {}-{}/{}", start, end, size)),
            ),
        };
        let mut res = Response::empty(status)
            .header("Content-Type", content_type)
            .header("Last-Modified", &last_modified)
            .header("Accept-Ranges", "bytes");
        if let Some(content_range) = content_range {
            res = res.header("Content-Range", &content_range);
        }
        res.declared_len = Some(len);
        res.payload = match data {
            FileData::Head => Payload::Empty,
            FileData::Bytes(bytes) => {
                if len == 0 {
                    Payload::Empty
                } else {
                    Payload::Bytes(
                        bytes[offset as usize..(offset + len) as usize].to_vec(),
                    )
                }
            }
            FileData::File(spool) => {
                if len == 0 {
                    drop_spool(spool).await;
                    Payload::Empty
                } else {
                    Payload::File {
                        path: spool,
                        offset,
                        len,
                    }
                }
            }
        };
        res
    }

    fn href(&self, path: &str, dir: bool) -> String {
        let mut href = self.root_path();
        if !path.is_empty() {
            for segment in path.split('/') {
                href.push('/');
                href.push_str(&encode(segment));
            }
        }
        if dir {
            href.push('/');
        }
        href
    }

    /// One `<D:response>`, the same fields `_entryXml` emits, minus the ones a client does not use.
    fn entry_xml(&self, stat: &Stat, href: &str, quota: Option<(u64, u64)>) -> String {
        let at = if stat.at == 0 {
            crate::mesh::session::now_ms()
        } else {
            stat.at
        };
        let mut out = String::new();
        out.push_str("<D:response><D:href>");
        out.push_str(&xml(href));
        out.push_str("</D:href><D:propstat><D:prop><D:displayname>");
        out.push_str(&xml(&stat.name));
        out.push_str("</D:displayname><D:resourcetype>");
        if stat.dir {
            out.push_str("<D:collection/>");
        }
        out.push_str("</D:resourcetype>");
        if !stat.dir {
            out.push_str("<D:getcontentlength>");
            out.push_str(&stat.size.to_string());
            out.push_str("</D:getcontentlength><D:getcontenttype>");
            out.push_str(type_of(&stat.name));
            out.push_str("</D:getcontenttype>");
        }
        out.push_str("<D:getlastmodified>");
        out.push_str(&http_date(at));
        out.push_str("</D:getlastmodified><D:creationdate>");
        out.push_str(&iso_date(at));
        out.push_str("</D:creationdate><D:getetag>\"");
        out.push_str(&format!("{:x}-{:x}", stat.size, at / 1000));
        out.push_str("\"</D:getetag>");
        if let Some((free, used)) = quota {
            out.push_str(&format!(
                "<D:quota-available-bytes>{}</D:quota-available-bytes>\
                 <D:quota-used-bytes>{}</D:quota-used-bytes>",
                free, used
            ));
        }
        out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
        out
    }
}

/// Where a `GET`'s bytes come from.
enum FileData {
    /// Only the size is known: a `HEAD` never asks the phone for the file.
    Head,
    /// A sidecar, held in memory.
    Bytes(Vec<u8>),
    /// A completed, verified spool; removed after it is written to the socket.
    File(PathBuf),
}

/// A single `bytes=` range, read the way the reference reads it (`shared/phonedrive.js:384`).
///
/// `Ok(None)` means "no range: the whole file" and covers a header this surface does not parse
/// (several ranges, another unit). `Err(())` is the one case HTTP has an answer for: a range that
/// starts past the end, which is `416` with the file's length.
fn range_of(header: Option<&str>, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(text) = header else {
        return Ok(None);
    };
    let Some(text) = text.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    let Some((from, to)) = text.split_once('-') else {
        return Ok(None);
    };
    if size == 0 {
        return Ok(None);
    }
    let (mut start, mut end) = (0u64, size - 1);
    if !from.is_empty() {
        match from.trim().parse::<u64>() {
            Ok(v) => start = v,
            Err(_) => return Ok(None),
        }
    }
    if !to.is_empty() {
        match to.trim().parse::<u64>() {
            Ok(v) => {
                if from.is_empty() {
                    // `bytes=-500`: the last 500 bytes.
                    start = size.saturating_sub(v);
                } else {
                    end = end.min(v);
                }
            }
            Err(_) => return Ok(None),
        }
    } else if from.is_empty() {
        return Ok(None);
    }
    if start >= size || start > end {
        return Err(());
    }
    Ok(Some((start, end)))
}

/// Remove a spool file and the one directory a read was given. Best effort: a failed cleanup is
/// not a failed request.
async fn drop_spool(path: PathBuf) {
    let _ = tokio::fs::remove_file(&path).await;
    if let Some(dir) = path.parent() {
        let _ = tokio::fs::remove_dir(dir).await;
    }
}

/// Where a write failed, said in the status a write has for it.
///
/// The same `Fail` as a read, mapped differently: the contract gives `PUT` `409` with the phone's
/// reason and `DELETE`/`MKCOL`/`MOVE` the same, so a refusal is a conflict here rather than the
/// `403` a listing reports. Permission is the exception — a file manager draws that one
/// differently, so the phone's own sentence about All-files stays `403`.
fn write_failed(fail: Fail) -> Response {
    match fail {
        Fail::NoPhone => Response::text(503, NO_PHONE),
        Fail::Refused(sentence) if sentence.contains("All files access") => {
            Response::text(403, sentence)
        }
        Fail::Refused(sentence) => Response::text(409, sentence),
        Fail::Conflict(sentence) => Response::text(409, sentence),
        Fail::Timeout(sentence) => Response::text(504, sentence),
        Fail::Missing => Response::empty(404),
        Fail::Corrupt => Response::empty(502),
        Fail::Failed(sentence) => Response::text(502, sentence),
    }
}

/// A `Destination` header to a request path. The header is an absolute URL or a path, and both
/// name the same thing (`windows/phonedrive.js` resolves it against `http://127.0.0.1`).
fn destination_of(value: &str) -> Option<String> {
    let value = value.trim();
    let path = match value.find("://") {
        Some(i) => {
            let rest = &value[i + 3..];
            match rest.find('/') {
                Some(j) => &rest[j..],
                None => return None,
            }
        }
        None if value.starts_with('/') => value,
        None => return None,
    };
    decode_target(path)
}

/// A folder and a name as one phone path: `""` is the storage root.
fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", parent, name)
    }
}

/// A `PUT`'s body to a spool file. `Err` carries the sentence for a `400`: an upload that stopped
/// half way leaves nothing for the phone, and nothing to serve.
async fn spool_body(body: &mut Body, spool: &Path) -> Result<(), Option<String>> {
    let mut file = tokio::fs::File::create(spool)
        .await
        .map_err(|e| Some(format!("No place to put the upload: {}", e)))?;
    let mut wrote = 0u64;
    loop {
        match body.next().await {
            Ok(Some(piece)) => {
                file.write_all(&piece)
                    .await
                    .map_err(|e| Some(format!("The upload could not be written: {}", e)))?;
                wrote += piece.len() as u64;
            }
            Ok(None) => break,
            Err(e) => {
                return Err(Some(format!(
                    "The upload stopped after {} bytes: {}",
                    wrote, e
                )))
            }
        }
    }
    file.sync_all()
        .await
        .map_err(|e| Some(format!("The upload could not be saved: {}", e)))?;
    Ok(())
}

/// `LOCK`: Windows and Office take a lock before writing. Nothing is locked — this backend has
/// one writer, the file manager — but a token has to come back or the write never starts.
fn lock_response() -> Response {
    let token = format!("opaquelocktoken:{}", new_secret());
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <D:prop xmlns:D=\"DAV:\"><D:lockdiscovery><D:activelock>\
         <D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope>\
         <D:depth>0</D:depth><D:timeout>Second-600</D:timeout>\
         <D:locktoken><D:href>{}</D:href></D:locktoken>\
         </D:activelock></D:lockdiscovery></D:prop>",
        token
    );
    Response {
        status: 200,
        headers: vec![
            (
                "Content-Type".to_string(),
                "application/xml; charset=utf-8".to_string(),
            ),
            ("Lock-Token".to_string(), format!("<{}>", token)),
        ],
        payload: Payload::Bytes(body.into_bytes()),
        declared_len: None,
    }
}

fn failed(fail: Fail) -> Response {
    match fail {
        Fail::NoPhone => Response::text(503, NO_PHONE),
        // The phone's own sentence: "All files access is off for GlideDesk on this phone" is what
        // the pages show too, so the drive says the same thing the person can act on (FR-015).
        Fail::Refused(sentence) => Response::text(403, sentence),
        Fail::Timeout(sentence) => Response::text(504, sentence),
        Fail::Missing => Response::empty(404),
        // The bytes did not match what the phone said they were. There is no body to send: the
        // file manager gets a failed read, never a corrupt file that looks whole.
        Fail::Corrupt => Response::empty(502),
        Fail::Conflict(sentence) => Response::text(409, sentence),
        Fail::Failed(sentence) => Response::text(502, sentence),
    }
}

// -------------------------------------------------------------------------------------------------
// Names the file manager manages, not the phone
// -------------------------------------------------------------------------------------------------

/// A name the file manager looks for and that must never answer: `404` on read, `403` on write.
///
/// The union of the three mounters' rules (`mac/`, `windows/`, `linux/phonedrive.js`): this one
/// server serves every platform, and each platform must see its own names gone.
fn is_hidden(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n.starts_with(".com.apple.")
        || n.starts_with(".metadata_never_index")
        || n.starts_with(".ql_disable")
    {
        return true;
    }
    // GVFS deletes on WebDAV for good and never makes a trash there (`linux/phonedrive.js:49`).
    if n == ".trash" {
        return true;
    }
    if n.starts_with(".trash-") {
        return n[".trash-".len()..].chars().all(|c| c.is_ascii_digit());
    }
    matches!(
        n.as_str(),
        ".spotlight-v100"
            | ".trashes"
            | ".fseventsd"
            | ".hidden"
            | ".localized"
            | ".temporaryitems"
            | ".volumeicon.icns"
            | "mach_kernel"
            | "backups.backupdb"
            | "$recycle.bin"
            | "system volume information"
            | "autorun.inf"
    )
}

/// A name the computer writes into every folder it looks at. Accepted, kept in memory, served
/// back, never sent to the phone.
/// The one name Spotlight must find at the root of a volume it should not index.
///
/// `mds` asks a freshly mounted volume for these markers before it walks it. Our `404` is the
/// answer that starts the walk — over WebDAV the walk is the phone's whole storage read at network
/// speed, and the volume cannot be unmounted while it runs. Measured on this desk: a mount with no
/// marker took **82 s** to unmount, every one of those seconds in macOS, with the server answering
/// in under 70 ms throughout. So the marker is kept in memory at the root, never on the phone.
const NEVER_INDEX: &str = ".metadata_never_index";

fn is_sidecar(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    name.starts_with("._")
        || matches!(
            n.as_str(),
            ".ds_store"
                | "desktop.ini"
                | "thumbs.db"
                | "ehthumbs.db"
                | "ehthumbs_vista.db"
                | ".directory"
        )
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

fn base_of<'a>(path: &'a str, at_root: &'a str) -> String {
    if path.is_empty() {
        return at_root.to_string();
    }
    match path.rfind('/') {
        Some(i) => path[i + 1..].to_string(),
        None => path.to_string(),
    }
}

/// The name a phone file is parked under while its replacement is uploaded.
///
/// Same folder, because the phone's rename is its only move. The suffix says what it is, so a
/// leftover from a crash is recognisable rather than mysterious, and the base is shortened so a
/// long name plus the suffix still fits the phone's limit.
fn backup_name(name: &str) -> String {
    let base: String = name.chars().take(180).collect();
    format!("{}.glidedesk-tmp", base)
}

/// The volume's name as the file manager shows it: printable, URL-safe characters only, one space
/// between words, at most 60. The reference's rule, with an explicit fallback for an empty name.
fn sanitise_volume(name: &str) -> String {
    let mut out = String::new();
    let mut spaced = false;
    for ch in name.chars() {
        let c = if ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '_' | '.' | '-') {
            ch
        } else {
            ' '
        };
        if c == ' ' {
            if spaced {
                continue;
            }
            spaced = true;
        } else {
            spaced = false;
        }
        out.push(c);
    }
    let trimmed: String = out.trim().chars().take(60).collect();
    let trimmed = trimmed.trim_end();
    if trimmed.is_empty() {
        "Phone".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 32 hex characters, one per mount. Generated after binding, so nothing can be guessed before.
fn new_secret() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// A request target with the mount secret replaced.
///
/// The first path segment of every request is the secret; the rest names a phone path. The log
/// keeps the rest — that is what diagnoses a request — and never the part that authenticates it.
fn redact_target(target: &str) -> String {
    match target.trim_start_matches('/').split_once('/') {
        Some((_, rest)) => format!("/<secret>/{}", rest),
        None => "/<secret>".to_string(),
    }
}

// -------------------------------------------------------------------------------------------------
// Names, dates, XML
// -------------------------------------------------------------------------------------------------

fn type_of(name: &str) -> &'static str {
    // The reference's `TYPES`, which is what a file manager uses to pick a preview (`:44`).
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        "apk" => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

fn http_date(ms: u64) -> String {
    let dt = Utc
        .timestamp_millis_opt(ms as i64)
        .single()
        .unwrap_or_else(Utc::now);
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn iso_date(ms: u64) -> String {
    let dt = Utc
        .timestamp_millis_opt(ms as i64)
        .single()
        .unwrap_or_else(Utc::now);
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Percent-encode one path segment: everything that is not unreserved becomes `%XX`.
fn encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            b => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// The request target, decoded one segment at a time.
///
/// Per segment on purpose: `%2F` must not be able to become a separator after the `..` check has
/// run. `None` is a malformed escape; the caller answers `400` rather than guessing a path.
fn decode_target(target: &str) -> Option<String> {
    let raw = target.split('?').next().unwrap_or("/");
    if raw.len() > 8192 {
        return None;
    }
    let mut decoded = Vec::new();
    for segment in raw.split('/') {
        decoded.push(percent_decode(segment)?);
    }
    Some(decoded.join("/"))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex(bytes[i + 1])?;
            let lo = hex(bytes[i + 2])?;
            out.push(hi * 16 + lo);
            i += 3;
            continue;
        }
        // `+` is a plus in a path, never a space: only a query string decodes it that way.
        out.push(bytes[i]);
        i += 1;
    }
    Some(String::from_utf8_lossy(&out).to_string())
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// HTTP: one request per connection
// -------------------------------------------------------------------------------------------------

struct Req {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Body,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A buffered reader over the accepted socket, so the head and the body share one buffer.
struct Conn {
    rd: OwnedReadHalf,
    buf: Vec<u8>,
    pos: usize,
}

impl Conn {
    fn new(rd: OwnedReadHalf) -> Self {
        Self {
            rd,
            buf: Vec::new(),
            pos: 0,
        }
    }

    /// Read more from the socket. `0` is the peer closing.
    async fn fill(&mut self) -> io::Result<usize> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut chunk = [0u8; 16 * 1024];
        let n = match tokio::time::timeout(IO_TIMEOUT, self.rd.read(&mut chunk)).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the connection stopped sending",
                ))
            }
        };
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n)
    }

    /// Read up to `buf.len()` bytes. `0` is the end of the body.
    async fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.buf.len() {
            let n = (self.buf.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        let mut chunk = [0u8; 16 * 1024];
        let got = match tokio::time::timeout(IO_TIMEOUT, self.rd.read(&mut chunk)).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the connection stopped sending",
                ))
            }
        };
        // `buf.len()` is how much the caller wants, not how much the socket gave us. This used
        // to clamp the read count and then keep `chunk[n..]` — the rest of the 16 KiB array, not
        // the rest of the read — so every short read injected zeros into the stream: chunked
        // uploads failed at the next size line, and fixed-length ones saved the padding.
        let n = got.min(buf.len());
        buf[..n].copy_from_slice(&chunk[..n]);
        // Anything the read brought beyond `buf` stays buffered for the next call.
        if n < got {
            self.buf.extend_from_slice(&chunk[n..got]);
        }
        Ok(n)
    }

    /// One line, without its `\r\n`. A line longer than `cap` is a request this server does not
    /// understand, not a reason to allocate without bound.
    async fn read_line(&mut self, cap: usize) -> io::Result<String> {
        loop {
            if let Some(i) = self.buf[self.pos..].iter().position(|b| *b == b'\n') {
                let mut end = self.pos + i;
                if end > self.pos && self.buf[end - 1] == b'\r' {
                    end -= 1;
                }
                let line = String::from_utf8_lossy(&self.buf[self.pos..end]).to_string();
                self.pos = self.pos + i + 1;
                return Ok(line);
            }
            if self.buf.len() - self.pos > cap {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "line too long",
                ));
            }
            if self.fill().await? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the connection ended mid-line",
                ));
            }
        }
    }

    /// The request head (request line + headers), without the blank line.
    async fn read_head(&mut self, cap: usize) -> io::Result<Vec<u8>> {
        loop {
            if let Some(i) = find(&self.buf[self.pos..], b"\r\n\r\n") {
                let head = self.buf[self.pos..self.pos + i].to_vec();
                self.pos += i + 4;
                return Ok(head);
            }
            if self.buf.len() - self.pos > cap {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the request head is too large",
                ));
            }
            if self.fill().await? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the connection ended in the head",
                ));
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// Where a request body comes from: the socket, or a test's byte string.
enum Input {
    Conn(Conn),
    Memory { data: Vec<u8>, pos: usize },
}

impl Input {
    async fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Input::Conn(conn) => conn.read_some(buf).await,
            Input::Memory { data, pos } => {
                let n = (data.len() - *pos).min(buf.len());
                buf[..n].copy_from_slice(&data[*pos..*pos + n]);
                *pos += n;
                Ok(n)
            }
        }
    }
}

/// The body, as it is read from the socket: `Content-Length` or chunked, never a memory copy of
/// a whole upload (`contracts/webdav.md` §Endpoint).
struct Body {
    input: Input,
    mode: Mode,
}

enum Mode {
    Empty,
    Fixed(u64),
    Chunked { left: u64, after: bool },
    Done,
}

impl Body {
    fn new(input: Input, mode: Mode) -> Self {
        Self { input, mode }
    }

    #[cfg(test)]
    fn memory(data: Vec<u8>) -> Self {
        let len = data.len() as u64;
        Self {
            input: Input::Memory { data, pos: 0 },
            mode: Mode::Fixed(len),
        }
    }

    /// The next piece of the body, or `None` at its end.
    async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let mode = std::mem::replace(&mut self.mode, Mode::Done);
            match mode {
                Mode::Empty | Mode::Done => return Ok(None),
                Mode::Fixed(left) => {
                    if left == 0 {
                        return Ok(None);
                    }
                    let want = left.min(64 * 1024) as usize;
                    let mut buf = vec![0u8; want];
                    let n = self.input.read_some(&mut buf).await?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "the body ended before its Content-Length",
                        ));
                    }
                    buf.truncate(n);
                    self.mode = Mode::Fixed(left - n as u64);
                    return Ok(Some(buf));
                }
                Mode::Chunked { mut left, after } => {
                    if left == 0 {
                        if after {
                            // The CRLF that closes the previous chunk's data.
                            let mut crlf = [0u8; 2];
                            let mut got = 0;
                            while got < 2 {
                                let n = self.input.read_some(&mut crlf[got..]).await?;
                                if n == 0 {
                                    return Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "a chunk ended without its CRLF",
                                    ));
                                }
                                got += n;
                            }
                        }
                        let line = match &mut self.input {
                            Input::Conn(conn) => conn.read_line(1024).await?,
                            // Memory input carries the decoded pieces, not the framing.
                            Input::Memory { .. } => {
                                self.mode = Mode::Done;
                                return Ok(None);
                            }
                        };
                        let size_text = line.split(';').next().unwrap_or("").trim();
                        let size = u64::from_str_radix(size_text, 16).map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "a chunk's size is not hexadecimal",
                            )
                        })?;
                        if size == 0 {
                            // Trailers, then the empty line that ends them.
                            if let Input::Conn(conn) = &mut self.input {
                                loop {
                                    let trailer = conn.read_line(MAX_HEAD).await?;
                                    if trailer.is_empty() {
                                        break;
                                    }
                                }
                            }
                            return Ok(None);
                        }
                        left = size;
                    }
                    let want = left.min(64 * 1024) as usize;
                    let mut buf = vec![0u8; want];
                    let n = self.input.read_some(&mut buf).await?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "a chunk ended early",
                        ));
                    }
                    buf.truncate(n);
                    self.mode = Mode::Chunked {
                        left: left - n as u64,
                        after: true,
                    };
                    return Ok(Some(buf));
                }
            }
        }
    }

    /// Read the whole body, refusing anything over `cap`.
    async fn read_all(&mut self, cap: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(piece) = self.next().await? {
            if out.len() + piece.len() > cap {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the body is larger than this reader accepts",
                ));
            }
            out.extend_from_slice(&piece);
        }
        Ok(out)
    }

    /// Read and discard the body. Closing a socket with a body still in flight resets the
    /// connection, and a reset can reach the client before the answer does.
    async fn drain(&mut self) -> io::Result<()> {
        while self.next().await?.is_some() {}
        Ok(())
    }
}

async fn read_request(mut conn: Conn) -> Result<Req, u16> {
    let head = match conn.read_head(MAX_HEAD).await {
        Ok(head) => head,
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(431),
        Err(_) => return Err(400),
    };
    let text = String::from_utf8_lossy(&head).to_string();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut words = first.split_whitespace();
    let method = words.next().unwrap_or("").to_string();
    let target = words.next().unwrap_or("/").to_string();
    if method.is_empty() || !target.starts_with('/') {
        return Err(400);
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(400);
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    let header = |want: &str| {
        headers
            .iter()
            .find(|(k, _)| k == want)
            .map(|(_, v)| v.as_str())
    };
    let chunked = header("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    let mode = if chunked {
        Mode::Chunked {
            left: 0,
            after: false,
        }
    } else {
        match header("content-length") {
            Some(v) => match v.parse::<u64>() {
                Ok(0) => Mode::Empty,
                Ok(n) => Mode::Fixed(n),
                Err(_) => return Err(400),
            },
            None => Mode::Empty,
        }
    };
    Ok(Req {
        method,
        target,
        headers,
        body: Body::new(Input::Conn(conn), mode),
    })
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    payload: Payload,
    /// The `Content-Length` to state when the payload is not the body (a `HEAD` of a file).
    declared_len: Option<u64>,
}

enum Payload {
    Empty,
    Bytes(Vec<u8>),
    /// A spool file already on disk: written from `offset`, `len` bytes, then removed.
    File {
        path: PathBuf,
        offset: u64,
        len: u64,
    },
}

impl Response {
    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            payload: Payload::Empty,
            declared_len: None,
        }
    }

    fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![(
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            )],
            payload: Payload::Bytes(body.into().into_bytes()),
            declared_len: None,
        }
    }

    fn multistatus(body: String) -> Self {
        Self {
            status: 207,
            headers: vec![(
                "Content-Type".to_string(),
                "application/xml; charset=utf-8".to_string(),
            )],
            payload: Payload::Bytes(
                format!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
                     <D:multistatus xmlns:D=\"DAV:\">{}</D:multistatus>",
                    body
                )
                .into_bytes(),
            ),
            declared_len: None,
        }
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    #[cfg(test)]
    fn body_text(&self) -> String {
        match &self.payload {
            Payload::Empty => String::new(),
            Payload::Bytes(b) => String::from_utf8_lossy(b).to_string(),
            Payload::File { .. } => String::new(),
        }
    }

    #[cfg(test)]
    fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `Content-Length` this response states, computed the way the writer computes it.
    #[cfg(test)]
    fn length(&self) -> u64 {
        match (&self.payload, self.declared_len) {
            (Payload::Empty, Some(n)) => n,
            (Payload::Empty, None) => 0,
            (Payload::Bytes(b), _) => b.len() as u64,
            (Payload::File { len, .. }, _) => *len,
        }
    }

    /// The response's body, spool included, for tests that want the bytes rather than the plan.
    #[cfg(test)]
    async fn body_bytes(&self) -> Vec<u8> {
        match &self.payload {
            Payload::Empty => Vec::new(),
            Payload::Bytes(b) => b.clone(),
            Payload::File { path, offset, len } => {
                let mut file = tokio::fs::File::open(path)
                    .await
                    .expect("the spool is there for the test");
                if *offset > 0 {
                    file.seek(SeekFrom::Start(*offset))
                        .await
                        .expect("seek in the spool");
                }
                let mut out = vec![0u8; *len as usize];
                file.read_exact(&mut out).await.expect("the spool has the bytes");
                out
            }
        }
    }
}

async fn write_response(mut wr: OwnedWriteHalf, res: Response) -> io::Result<()> {
    let len = match (&res.payload, res.declared_len) {
        (Payload::Empty, Some(n)) => n,
        (Payload::Empty, None) => 0,
        (Payload::Bytes(b), _) => b.len() as u64,
        (Payload::File { len, .. }, _) => *len,
    };
    let mut head = format!("HTTP/1.1 {} {}\r\n", res.status, reason(res.status));
    for (name, value) in &res.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        len
    ));
    // The spool belongs to this answer whether or not the client stays to read it. Each `?`
    // below returns early, and a cancelled download used to leave the whole file in temp because
    // the cleanup was after the last one.
    let spool = match &res.payload {
        Payload::File { path, .. } => Some(path.clone()),
        _ => None,
    };
    let sent = async {
        wr.write_all(head.as_bytes()).await?;
        match &res.payload {
            Payload::Empty => {}
            Payload::Bytes(body) => wr.write_all(body).await?,
            Payload::File { path, offset, len } => {
                // The headers are already out, so a spool that vanished mid-answer can only cut
                // the body short — it cannot be turned into another status. The spool was
                // complete and verified a moment ago, and nothing else deletes it.
                let mut file = tokio::fs::File::open(path).await?;
                if *offset > 0 {
                    file.seek(SeekFrom::Start(*offset)).await?;
                }
                let mut body = file.take(*len);
                tokio::io::copy(&mut body, &mut wr).await?;
            }
        }
        wr.flush().await
    }
    .await;
    if let Some(path) = spool {
        drop_spool(path).await;
    }
    sent
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// One file the surface asked the phone to write, as the phone would have received it.
    #[derive(Debug, Clone, PartialEq)]
    struct Uploaded {
        folder: String,
        name: String,
        data: Vec<u8>,
    }

    /// The phone's storage as a test states it: folder → entries, plus one failure for every ask.
    struct Fake {
        entries: Arc<Mutex<HashMap<String, Vec<Entry>>>>,
        free: u64,
        total: u64,
        fail: Option<Fail>,
        lists: Mutex<Vec<String>>,
        connected: bool,
        /// Questions that would have written to the phone, which this half must never ask.
        writes: AtomicUsize,
        /// What the phone would send for a read, by phone path.
        contents: HashMap<String, Vec<u8>>,
        /// A read the phone refuses, instead of sending.
        read_fail: Option<Fail>,
        /// How many times the phone was asked to send a file: `HEAD` must leave this at zero.
        reads: AtomicUsize,
        /// Every file the surface wrote, in order.
        uploads: Arc<Mutex<Vec<Uploaded>>>,
        /// How long a write takes on this phone, so two overlapping ones are visible in the log.
        upload_delay: Duration,
        /// `start:<name>` / `end:<name>` per write, to prove they do not interleave.
        upload_log: Arc<Mutex<Vec<String>>>,
        /// A write the phone refuses, instead of taking the file.
        upload_fail: Option<Fail>,
        /// Every folder action the surface asked for, in order.
        acts: Mutex<Vec<Action>>,
        /// An action the phone refuses.
        act_fail: Option<Fail>,
        /// Spool files written for this test, removed at the end.
        spools: Mutex<Vec<PathBuf>>,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entries: Arc::new(Mutex::new(HashMap::new())),
                free: 4_000,
                total: 10_000,
                fail: None,
                lists: Mutex::new(Vec::new()),
                connected: true,
                writes: AtomicUsize::new(0),
                contents: HashMap::new(),
                read_fail: None,
                reads: AtomicUsize::new(0),
                uploads: Arc::new(Mutex::new(Vec::new())),
                upload_delay: Duration::ZERO,
                upload_log: Arc::new(Mutex::new(Vec::new())),
                upload_fail: None,
                acts: Mutex::new(Vec::new()),
                act_fail: None,
                spools: Mutex::new(Vec::new()),
            })
        }

        fn holding(mut self: Arc<Self>, path: &str, data: &[u8]) -> Arc<Self> {
            let this = Arc::get_mut(&mut self).expect("no other owner yet");
            this.contents.insert(path.to_string(), data.to_vec());
            self
        }

        fn clean(&self) {
            for spool in self.spools.lock().drain(..) {
                let _ = std::fs::remove_file(spool);
            }
        }

        fn with(mut self: Arc<Self>, folder: &str, entries: Vec<Entry>) -> Arc<Self> {
            let this = Arc::get_mut(&mut self).expect("no other owner yet");
            this.entries.lock().insert(folder.to_string(), entries);
            self
        }

        /// A phone whose writes take a moment, so a test can see two of them overlap.
        fn slow(mut self: Arc<Self>, delay: Duration) -> Arc<Self> {
            let this = Arc::get_mut(&mut self).expect("no other owner yet");
            this.upload_delay = delay;
            self
        }

        /// What the phone does to its own storage when it is told to.
        fn apply(&self, action: &Action) -> Result<(), Fail> {
            let mut entries = self.entries.lock();
            match action {
                Action::Mkdir { parent, name } => {
                    {
                        let list = entries.entry(parent.clone()).or_default();
                        if list.iter().any(|e| e.name == *name) {
                            return Err(Fail::Refused(format!("{} is already there", name)));
                        }
                        list.push(Entry {
                            name: name.clone(),
                            dir: true,
                            size: 0,
                            at: 1_700_000_000_000,
                        });
                    }
                    entries.entry(join(parent, name)).or_default();
                    Ok(())
                }
                Action::Rename { path, name } => {
                    let parent = parent_of(path).to_string();
                    let mut list = entries.get(&parent).cloned().unwrap_or_default();
                    let Some(pos) = list.iter().position(|e| e.name == base_of(path, "")) else {
                        return Err(Fail::Missing);
                    };
                    if list.iter().any(|e| e.name == *name) {
                        return Err(Fail::Refused(format!("{} is already there", name)));
                    }
                    list[pos].name = name.clone();
                    entries.insert(parent, list);
                    Ok(())
                }
                Action::Delete { parent, paths } => {
                    let mut list = entries.get(parent).cloned().unwrap_or_default();
                    for path in paths {
                        list.retain(|e| e.name != base_of(path, ""));
                        entries.remove(path);
                    }
                    entries.insert(parent.clone(), list);
                    Ok(())
                }
            }
        }
    }

    impl Volume for Fake {
        fn connected(&self) -> bool {
            self.connected
        }

        fn list(&self, folder: &str) -> Answer<Result<Listing, Fail>> {
            self.lists.lock().push(folder.to_string());
            let out = match &self.fail {
                Some(fail) => Err(fail.clone()),
                None => Ok(Listing {
                    items: self.entries.lock().get(folder).cloned().unwrap_or_default(),
                    free: Some(self.free),
                    total: Some(self.total),
                }),
            };
            Box::pin(async move { out })
        }

        fn save(&self, path: &str) -> Answer<Result<PathBuf, Fail>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let out = match (&self.read_fail, self.contents.get(path)) {
                (Some(fail), _) => Err(fail.clone()),
                (None, Some(data)) => {
                    static NEXT: AtomicUsize = AtomicUsize::new(0);
                    let spool = std::env::temp_dir().join(format!(
                        "gd-dav-test-{}-{}.bin",
                        std::process::id(),
                        NEXT.fetch_add(1, Ordering::SeqCst)
                    ));
                    match std::fs::write(&spool, data) {
                        Ok(()) => {
                            self.spools.lock().push(spool.clone());
                            Ok(spool)
                        }
                        Err(e) => Err(Fail::Failed(format!("spool: {}", e))),
                    }
                }
                (None, None) => Err(Fail::Missing),
            };
            Box::pin(async move { out })
        }

        fn upload(&self, folder: &str, name: &str, spool: PathBuf) -> Answer<Result<(), Fail>> {
            let data = match std::fs::read(&spool) {
                Ok(data) => data,
                Err(e) => {
                    let why = Fail::Failed(format!("spool: {}", e));
                    return Box::pin(async move { Err(why) });
                }
            };
            let fail = self.upload_fail.clone();
            let folder = folder.to_string();
            let name = name.to_string();
            let uploads = self.uploads.clone();
            let entries = self.entries.clone();
            let log = self.upload_log.clone();
            let delay = self.upload_delay;
            Box::pin(async move {
                log.lock().push(format!("start:{}", name));
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let out = match fail {
                    Some(fail) => Err(fail),
                    None => {
                        uploads.lock().push(Uploaded {
                            folder: folder.clone(),
                            name: name.clone(),
                            data: data.clone(),
                        });
                        let mut entries = entries.lock();
                        let list = entries.entry(folder).or_default();
                        match list.iter_mut().find(|e| e.name == name) {
                            Some(entry) => entry.size = data.len() as u64,
                            None => list.push(Entry {
                                name: name.clone(),
                                dir: false,
                                size: data.len() as u64,
                                at: 1_700_000_000_000,
                            }),
                        }
                        Ok(())
                    }
                };
                log.lock().push(format!("end:{}", name));
                out
            })
        }

        fn act(&self, action: Action) -> Answer<Result<(), Fail>> {
            self.acts.lock().push(action.clone());
            let out = match &self.act_fail {
                Some(fail) => Err(fail.clone()),
                None => self.apply(&action),
            };
            Box::pin(async move { out })
        }
    }

    fn entry(name: &str, dir: bool, size: u64) -> Entry {
        Entry {
            name: name.to_string(),
            dir,
            size,
            at: 1_700_000_000_000,
        }
    }

    fn server(fake: Arc<Fake>) -> Arc<Inner> {
        Arc::new(Inner::new(fake, "s3cret", "Phone"))
    }

    async fn ask(
        inner: &Inner,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Response {
        let req = Req {
            method: method.to_string(),
            target: target.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                .collect(),
            body: Body::memory(body),
        };
        inner.answer(req).await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_path_with_a_parent_segment_is_refused() {
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let inner = server(fake.clone());
        for target in [
            "/s3cret/Phone/../etc",
            "/s3cret/Phone/%2e%2e/etc",
            "/s3cret/Phone/DCIM/..%2F..%2Fsecret",
            "/s3cret/Phone/a%00b",
        ] {
            let res = ask(&inner, "PROPFIND", target, &[("Depth", "0")], Vec::new()).await;
            assert_eq!(
                res.status, 403,
                "{} is inside the volume only as far as it stays in it",
                target
            );
        }
        assert_eq!(
            fake.lists.lock().len(),
            0,
            "a refused path never reaches the phone"
        );
        // The same path without the escape is answered, so the refusal is about `..` and not the
        // secret or the volume name.
        let ok = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "0")], Vec::new()).await;
        assert_eq!(ok.status, 207);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn propfind_root_carries_quota() {
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let inner = server(fake);
        let res = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "0")], Vec::new()).await;
        assert_eq!(res.status, 207);
        let body = res.body_text();
        assert!(
            body.contains("<D:quota-available-bytes>4000</D:quota-available-bytes>"),
            "the status bar's free space comes from the phone: {}",
            body
        );
        assert!(
            body.contains("<D:quota-used-bytes>6000</D:quota-used-bytes>"),
            "and its used space, from total minus free: {}",
            body
        );
        // A folder below the root does not carry it: the reference asks only at the root.
        let sub = ask(&inner, "PROPFIND", "/s3cret/Phone/DCIM/", &[("Depth", "0")], Vec::new()).await;
        assert!(
            !sub.body_text().contains("quota-available"),
            "quota belongs to the volume, not every folder"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn all_files_off_is_403_not_an_empty_folder() {
        let mut fake = Fake::new();
        let fail = Fail::Refused("All files access is off for GlideDesk on this phone".to_string());
        Arc::get_mut(&mut fake).unwrap().fail = Some(fail.clone());
        let inner = server(fake);
        let res = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "1")], Vec::new()).await;
        assert_eq!(
            res.status, 403,
            "a phone that cannot be listed is not an empty drive"
        );
        assert!(
            res.body_text().contains("All files access is off"),
            "and it says so in the phone's own words: {}",
            res.body_text()
        );
        assert!(
            !res.body_text().contains("<D:multistatus"),
            "never a 207 with no children"
        );
        let _ = fail;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ds_store_is_kept_in_memory() {
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let inner = server(fake.clone());
        for (path, name) in [
            ("/s3cret/Phone/.DS_Store", ".DS_Store"),
            ("/s3cret/Phone/DCIM/._IMG_0001.JPG", "._IMG_0001.JPG"),
            // Explorer and KDE write these too: every platform sees its own bookkeeping gone.
            ("/s3cret/Phone/desktop.ini", "desktop.ini"),
            ("/s3cret/Phone/Thumbs.db", "Thumbs.db"),
        ] {
            let res = ask(&inner, "PUT", path, &[], b"not for the phone".to_vec()).await;
            assert_eq!(res.status, 201, "{} is accepted", name);
        }
        assert_eq!(
            fake.writes.load(Ordering::SeqCst),
            0,
            "nothing of the computer's was written to the phone"
        );
        let lists = fake.lists.lock().len();
        assert_eq!(lists, 0, "and not even asked about");
        let root = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "1")], Vec::new()).await;
        let body = root.body_text();
        for name in [".DS_Store", "desktop.ini", "Thumbs.db"] {
            assert!(
                body.contains(&format!("<D:displayname>{}</D:displayname>", name)),
                "the root lists {} while the mount lives: {}",
                name,
                body
            );
        }
        let in_dcim = ask(
            &inner,
            "PROPFIND",
            "/s3cret/Phone/DCIM/",
            &[("Depth", "1")],
            Vec::new(),
        )
        .await;
        assert!(
            in_dcim
                .body_text()
                .contains("<D:displayname>._IMG_0001.JPG</D:displayname>"),
            "and a folder lists its own sidecar"
        );
        // Deleting one is the file manager tidying up, and it removes only the memory copy.
        let gone = ask(
            &inner,
            "DELETE",
            "/s3cret/Phone/.DS_Store",
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(gone.status, 204);
        let after = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "1")], Vec::new()).await;
        assert!(
            !after.body_text().contains("<D:displayname>.DS_Store</D:displayname>"),
            "a removed sidecar is gone from the listing"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn depth_zero_lists_only_the_entry() {
        let fake = Fake::new().with(
            "",
            vec![entry("DCIM", true, 0), entry("Download", true, 0)],
        );
        let inner = server(fake);
        let res = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "0")], Vec::new()).await;
        assert_eq!(res.status, 207);
        let body = res.body_text();
        assert_eq!(
            body.matches("<D:response>").count(),
            1,
            "Depth 0 is the entry itself: {}",
            body
        );
        assert!(
            body.contains("<D:displayname>Phone</D:displayname>"),
            "named as the volume: {}",
            body
        );
        assert!(
            !body.contains("<D:displayname>DCIM</D:displayname>"),
            "no children: {}",
            body
        );
        // Depth 1 is the entry and its children, which is how a file manager opens a folder.
        let one = ask(&inner, "PROPFIND", "/s3cret/Phone/", &[("Depth", "1")], Vec::new()).await;
        let body = one.body_text();
        assert_eq!(body.matches("<D:response>").count(), 3);
        assert!(body.contains("<D:displayname>DCIM</D:displayname>"));
        assert!(body.contains("<D:displayname>Download</D:displayname>"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_wrong_secret_is_404() {
        // The whole stack for this one: listener, HTTP parsing, path resolution, response.
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let server = DavServer::start(fake, "Phone").await.expect("bound");
        assert_ne!(server.port(), 0, "the OS picked a port");
        assert!(
            server.url().starts_with(&format!("http://{}:", HOST)),
            "loopback only: {}",
            server.url()
        );

        let wrong = format!(
            "PROPFIND /deadbeefdeadbeefdeadbeefdeadbeef/Phone/ HTTP/1.1\r\nHost: 127.0.0.1\r\nDepth: 0\r\n\r\n"
        );
        let answer = http(server.port(), &wrong).await;
        assert!(
            answer.starts_with("HTTP/1.1 404"),
            "a wrong secret is not a hint: {}",
            answer
        );
        assert!(
            !answer.contains("multistatus"),
            "and carries no listing: {}",
            answer
        );

        let right = format!(
            "PROPFIND {} HTTP/1.1\r\nHost: 127.0.0.1\r\nDepth: 0\r\n\r\n",
            server.root_path()
        );
        let answer = http(server.port(), &right).await;
        assert!(
            answer.starts_with("HTTP/1.1 207"),
            "the right secret lists the volume: {}",
            answer
        );
        assert!(answer.contains("<D:displayname>Phone</D:displayname>"));
        assert!(
            answer.contains("Connection: close"),
            "one request per connection: {}",
            answer
        );

        // OPTIONS needs no path at all, which is what a file manager does first.
        let options = http(
            server.port(),
            "OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .await;
        assert!(options.starts_with("HTTP/1.1 200"));
        assert!(options.contains("DAV: 1, 2"));
        server.stop().await;
    }


    #[tokio::test(flavor = "current_thread")]
    async fn get_streams_the_spooled_file_with_its_length() {
        let data = b"0123456789abcdef";
        let fake = Fake::new()
            .with("DCIM", vec![entry("note.txt", false, data.len() as u64)])
            .holding("DCIM/note.txt", data);
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "GET",
            "/s3cret/Phone/DCIM/note.txt",
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(res.status, 200);
        assert_eq!(
            res.length(),
            data.len() as u64,
            "the length is the spool's, after the phone said what it sent"
        );
        assert_eq!(res.header_value("content-type"), Some("text/plain"));
        assert_eq!(res.header_value("accept-ranges"), Some("bytes"));
        assert!(
            res.header_value("last-modified")
                .map(|v| v.ends_with("GMT"))
                .unwrap_or(false),
            "the phone's time, in the form a file manager reads: {:?}",
            res.header_value("last-modified")
        );
        assert_eq!(
            fake.reads.load(Ordering::SeqCst),
            1,
            "one GET asks the phone for the file once"
        );
        assert_eq!(
            res.body_bytes().await,
            data,
            "and the bytes are the spooled file's, complete"
        );
        fake.clean();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_never_index_marker_is_answered_without_the_phone() {
        // Spotlight asks for this before it walks a volume, and a `404` makes it walk — over
        // WebDAV that is the phone's whole storage read at network speed, and macOS then spends a
        // minute letting go of the volume (82 s measured, with this server answering in <70 ms).
        // So the marker is a 0-byte file at the root, answered from memory, and a folder page never
        // lists it.
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let inner = server(fake.clone());

        let propfind = ask(
            &inner,
            "PROPFIND",
            "/s3cret/Phone/.metadata_never_index",
            &[("Depth", "0")],
            Vec::new(),
        )
        .await;
        assert_eq!(propfind.status, 207, "the marker exists, as far as macOS can tell");

        let get = ask(
            &inner,
            "GET",
            "/s3cret/Phone/.metadata_never_index",
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(get.status, 200);
        assert_eq!(get.body_bytes().await.len(), 0, "empty, and never the phone's bytes");

        let listing = ask(
            &inner,
            "PROPFIND",
            "/s3cret/Phone/",
            &[("Depth", "1")],
            Vec::new(),
        )
        .await;
        let page = String::from_utf8_lossy(&listing.body_bytes().await).to_string();
        assert!(
            !page.contains("metadata_never_index"),
            "a bookkeeping name is not a file the person sees: {}",
            page
        );
        fake.clean();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn range_returns_206_and_the_slice() {
        let data = b"0123456789abcdef";
        let fake = Fake::new()
            .with("DCIM", vec![entry("note.txt", false, data.len() as u64)])
            .holding("DCIM/note.txt", data);
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "GET",
            "/s3cret/Phone/DCIM/note.txt",
            &[("Range", "bytes=4-9")],
            Vec::new(),
        )
        .await;
        assert_eq!(res.status, 206, "a range is an answer, not the whole file");
        assert_eq!(res.length(), 6);
        assert_eq!(
            res.header_value("content-range"),
            Some("bytes 4-9/16"),
            "the file manager needs to know where this slice sits"
        );
        assert_eq!(res.body_bytes().await, &data[4..10]);

        // A suffix range is the last N bytes, which is how a file manager reads a file's tail.
        let tail = ask(
            &inner,
            "GET",
            "/s3cret/Phone/DCIM/note.txt",
            &[("Range", "bytes=-4")],
            Vec::new(),
        )
        .await;
        assert_eq!(tail.status, 206);
        assert_eq!(tail.header_value("content-range"), Some("bytes 12-15/16"));
        assert_eq!(tail.body_bytes().await, &data[12..]);

        // Past the end: 416 with the real length, never a silent empty file.
        let past = ask(
            &inner,
            "GET",
            "/s3cret/Phone/DCIM/note.txt",
            &[("Range", "bytes=99-")],
            Vec::new(),
        )
        .await;
        assert_eq!(past.status, 416);
        assert_eq!(past.header_value("content-range"), Some("bytes */16"));
        fake.clean();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_checksum_failure_is_502_and_no_body() {
        let mut fake = Fake::new()
            .with("DCIM", vec![entry("note.txt", false, 16)])
            .holding("DCIM/note.txt", b"0123456789abcdef");
        Arc::get_mut(&mut fake).unwrap().read_fail = Some(Fail::Corrupt);
        let inner = server(fake);
        let res = ask(
            &inner,
            "GET",
            "/s3cret/Phone/DCIM/note.txt",
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(
            res.status, 502,
            "the phone's copy did not verify: the read fails"
        );
        assert_eq!(
            res.length(),
            0,
            "and not one byte of it reaches the file manager"
        );
        assert!(res.body_bytes().await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn head_answers_without_spooling() {
        let data = b"0123456789abcdef";
        let fake = Fake::new()
            .with("DCIM", vec![entry("note.txt", false, data.len() as u64)])
            .holding("DCIM/note.txt", data);
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "HEAD",
            "/s3cret/Phone/DCIM/note.txt",
            &[],
            Vec::new(),
        )
        .await;
        assert_eq!(res.status, 200);
        assert_eq!(res.length(), data.len() as u64, "the size, from the stat");
        assert_eq!(res.header_value("content-type"), Some("text/plain"));
        assert_eq!(
            fake.reads.load(Ordering::SeqCst),
            0,
            "a HEAD never makes the phone send the file"
        );
        assert_eq!(res.body_bytes().await, Vec::<u8>::new());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn put_asks_for_the_folder_then_offers_one_file() {
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", Vec::new());
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "PUT",
            "/s3cret/Phone/DCIM/holiday.txt",
            &[],
            b"the sea".to_vec(),
        )
        .await;
        assert_eq!(res.status, 201, "the phone took the file");
        let uploads = fake.uploads.lock();
        assert_eq!(uploads.len(), 1, "one file, one offer");
        assert_eq!(
            uploads[0].folder, "DCIM",
            "into the folder the URL named, not the root"
        );
        assert_eq!(
            uploads[0].name, "holiday.txt",
            "with the name the file manager asked for"
        );
        assert_eq!(uploads[0].data, b"the sea", "and the whole body");
        drop(uploads);
        // The phone's `fs.expect` for a folder that is not there returns silently, so the folder
        // is listed before anything is offered: a PUT into a gone folder is an error, not a hang.
        let lists = fake.lists.lock();
        assert!(
            lists.iter().any(|l| l == "DCIM"),
            "the folder was checked first: {:?}",
            *lists
        );
        assert_eq!(
            fake.writes.load(Ordering::SeqCst),
            0,
            "nothing wrote to the phone behind the pipeline's back"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn put_replaces_rather_than_keeping_both() {
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", vec![entry("holiday.txt", false, 3)]);
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "PUT",
            "/s3cret/Phone/DCIM/holiday.txt",
            &[],
            b"a longer body".to_vec(),
        )
        .await;
        assert_eq!(res.status, 201);
        // The phone keeps both copies of a name it is offered (`Files.kt:403`), so the old file
        // is moved aside before the new one arrives: without this the drive fills with
        // "holiday 2.txt". It is renamed rather than deleted, so a write that fails cannot take
        // the only copy with it; once the new one lands the parked copy goes.
        assert_eq!(
            *fake.acts.lock(),
            vec![
                Action::Rename {
                    path: "DCIM/holiday.txt".to_string(),
                    name: "holiday.txt.glidedesk-tmp".to_string(),
                },
                Action::Delete {
                    parent: "DCIM".to_string(),
                    paths: vec!["DCIM/holiday.txt.glidedesk-tmp".to_string()],
                },
            ],
            "the old file was parked, then removed once the new one landed"
        );
        // The name the phone sees is the one that was asked for, never the temporary.
        let uploads = fake.uploads.lock().clone();
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].name, "holiday.txt");
        assert_eq!(uploads[0].data, b"a longer body");
        // And the phone's storage holds one entry under the real name afterwards.
        assert!(
            fake.entries
                .lock()
                .get("DCIM")
                .map(|list| list.iter().filter(|e| e.name.starts_with("holiday"))
                    .all(|e| e.name == "holiday.txt"))
                .unwrap_or(false),
            "no temporary is left on the phone"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_put_over_a_file_keeps_the_original() {
        // Deleting first made a dropped connection destroy the only copy: the old file now waits
        // under a temporary name and is renamed back when the upload fails.
        let mut fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", vec![entry("holiday.txt", false, 3)]);
        Arc::get_mut(&mut fake).unwrap().upload_fail = Some(Fail::Timeout("no answer".to_string()));
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "PUT",
            "/s3cret/Phone/DCIM/holiday.txt",
            &[],
            b"a longer body".to_vec(),
        )
        .await;
        assert_eq!(res.status, 504, "the failure is reported to the client");
        assert!(
            fake.uploads.lock().is_empty(),
            "nothing was written under the real name"
        );
        assert_eq!(
            *fake.acts.lock(),
            vec![
                Action::Rename {
                    path: "DCIM/holiday.txt".to_string(),
                    name: "holiday.txt.glidedesk-tmp".to_string(),
                },
                Action::Rename {
                    path: "DCIM/holiday.txt.glidedesk-tmp".to_string(),
                    name: "holiday.txt".to_string(),
                },
            ],
            "the parked file was renamed back"
        );
        // The person's file is there again, under its own name.
        let names: Vec<String> = fake
            .entries
            .lock()
            .get("DCIM")
            .map(|list| list.iter().map(|e| e.name.clone()).collect())
            .unwrap_or_default();
        assert_eq!(names, vec!["holiday.txt".to_string()]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn move_uses_the_phone_rename() {
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", vec![entry("IMG_0001.JPG", false, 12)]);
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "MOVE",
            "/s3cret/Phone/DCIM/IMG_0001.JPG",
            &[(
                "Destination",
                "http://127.0.0.1:5050/s3cret/Phone/DCIM/IMG_0002.JPG",
            )],
            Vec::new(),
        )
        .await;
        assert_eq!(res.status, 201, "a rename within one folder");
        assert_eq!(
            *fake.acts.lock(),
            vec![Action::Rename {
                path: "DCIM/IMG_0001.JPG".to_string(),
                name: "IMG_0002.JPG".to_string(),
            }],
            "the phone's own rename, not a copy of the bytes: {:?}",
            *fake.acts.lock()
        );
        assert!(
            fake.uploads.lock().is_empty(),
            "a rename moves no bytes at all"
        );
        // And the volume shows the new name from then on.
        let list = ask(
            &inner,
            "PROPFIND",
            "/s3cret/Phone/DCIM/",
            &[("Depth", "1")],
            Vec::new(),
        )
        .await;
        let body = list.body_text();
        assert!(
            body.contains("<D:displayname>IMG_0002.JPG</D:displayname>"),
            "the renamed file is listed: {}",
            body
        );
        assert!(
            !body.contains("<D:displayname>IMG_0001.JPG</D:displayname>"),
            "and the old name is gone: {}",
            body
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delete_refuses_the_root() {
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let inner = server(fake.clone());
        for target in ["/s3cret/Phone/", "/s3cret/Phone"] {
            let res = ask(&inner, "DELETE", target, &[], Vec::new()).await;
            assert_eq!(
                res.status, 403,
                "{} is the whole phone: the root is never deletable",
                target
            );
        }
        assert!(
            fake.acts.lock().is_empty(),
            "the phone was never asked to delete anything"
        );
        assert!(
            fake.lists.lock().is_empty(),
            "and not even listed to find out"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn overwrite_f_refuses_with_412() {
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with(
                "DCIM",
                vec![entry("a.txt", false, 3), entry("b.txt", false, 3)],
            );
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "MOVE",
            "/s3cret/Phone/DCIM/a.txt",
            &[
                ("Destination", "/s3cret/Phone/DCIM/b.txt"),
                ("Overwrite", "F"),
            ],
            Vec::new(),
        )
        .await;
        assert_eq!(
            res.status, 412,
            "`Overwrite: F` means the destination must not exist, and it does"
        );
        assert!(
            fake.acts.lock().is_empty(),
            "nothing was renamed over the file: {:?}",
            *fake.acts.lock()
        );
        // The default is to overwrite, and that is a delete and then the rename.
        let went = ask(
            &inner,
            "MOVE",
            "/s3cret/Phone/DCIM/a.txt",
            &[("Destination", "/s3cret/Phone/DCIM/b.txt")],
            Vec::new(),
        )
        .await;
        assert_eq!(went.status, 204, "it replaced the file that was there");
        assert_eq!(
            *fake.acts.lock(),
            vec![
                Action::Delete {
                    parent: "DCIM".to_string(),
                    paths: vec!["DCIM/b.txt".to_string()],
                },
                Action::Rename {
                    path: "DCIM/a.txt".to_string(),
                    name: "b.txt".to_string(),
                },
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_folder_above_is_one_empty_collection() {
        let fake = Fake::new().with("", vec![entry("DCIM", true, 0)]);
        let inner = server(fake.clone());
        // Windows walks up from the volume while mapping (`windows/phonedrive.js` `above`): each
        // folder above is an empty collection, never a 404 for the path it is standing on.
        for target in ["/", "/s3cret"] {
            let res = ask(&inner, "PROPFIND", target, &[("Depth", "1")], Vec::new()).await;
            assert_eq!(res.status, 207, "{} is a collection", target);
            let body = res.body_text();
            assert_eq!(
                body.matches("<D:response>").count(),
                1,
                "{} holds nothing: {}",
                target,
                body
            );
            assert!(
                body.contains("<D:collection/>"),
                "{} is a folder: {}",
                target,
                body
            );
            assert!(
                !body.contains("<D:displayname>DCIM</D:displayname>"),
                "and its child is not above the volume: {}",
                body
            );
        }
        let get = ask(&inner, "GET", "/", &[], Vec::new()).await;
        assert_eq!(get.status, 200, "a read of the folder above answers");
        let put = ask(&inner, "PUT", "/s3cret", &[], b"x".to_vec()).await;
        assert_eq!(put.status, 405, "a write above the volume does not");
        assert!(
            fake.lists.lock().is_empty() && fake.acts.lock().is_empty(),
            "the phone is never asked about a folder above the volume"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn copy_reads_and_writes_rather_than_renaming() {
        let fake = Fake::new()
            .with(
                "",
                vec![entry("DCIM", true, 0), entry("Download", true, 0)],
            )
            .with("DCIM", vec![entry("note.txt", false, 5)])
            .with("Download", Vec::new())
            .holding("DCIM/note.txt", b"hello");
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "COPY",
            "/s3cret/Phone/DCIM/note.txt",
            &[("Destination", "/s3cret/Phone/Download/note.txt")],
            Vec::new(),
        )
        .await;
        assert_eq!(res.status, 201);
        assert_eq!(
            fake.reads.load(Ordering::SeqCst),
            1,
            "a copy reads the source once"
        );
        let uploads = fake.uploads.lock();
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].folder, "Download");
        assert_eq!(uploads[0].data, b"hello", "and writes the same bytes");
        drop(uploads);
        assert!(
            !fake.acts.lock().iter().any(|a| matches!(a, Action::Rename { .. })),
            "a copy never renames the source: {:?}",
            *fake.acts.lock()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_move_across_folders_is_a_copy_and_a_delete() {
        // The phone's `rename` only renames within one folder (`File(f.parentFile, name)`), so a
        // move to another folder cannot be it: it is the bytes, then the old name removed.
        let fake = Fake::new()
            .with(
                "",
                vec![entry("DCIM", true, 0), entry("Download", true, 0)],
            )
            .with("DCIM", vec![entry("note.txt", false, 5)])
            .with("Download", Vec::new())
            .holding("DCIM/note.txt", b"hello");
        let inner = server(fake.clone());
        let res = ask(
            &inner,
            "MOVE",
            "/s3cret/Phone/DCIM/note.txt",
            &[("Destination", "/s3cret/Phone/Download/note.txt")],
            Vec::new(),
        )
        .await;
        assert_eq!(res.status, 201);
        assert_eq!(
            fake.uploads.lock().len(),
            1,
            "the bytes went to the new folder"
        );
        assert_eq!(
            *fake.acts.lock(),
            vec![Action::Delete {
                parent: "DCIM".to_string(),
                paths: vec!["DCIM/note.txt".to_string()],
            }],
            "and the old copy was deleted, not renamed"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_put_of_one_path_waits_for_the_first() {
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", Vec::new())
            .slow(Duration::from_millis(60));
        let inner = server(fake.clone());
        let spawn = |body: &'static [u8]| {
            let inner = inner.clone();
            tokio::spawn(async move {
                ask(&inner, "PUT", "/s3cret/Phone/DCIM/x.txt", &[], body.to_vec())
                    .await
                    .status
            })
        };
        let (a, b) = tokio::join!(spawn(b"one"), spawn(b"two"));
        assert_eq!((a.expect("a ran"), b.expect("b ran")), (201, 201));
        let log = fake.upload_log.lock().clone();
        assert_eq!(
            log,
            vec!["start:x.txt", "end:x.txt", "start:x.txt", "end:x.txt"],
            "two saves of one path are one after the other, never interleaved (FR-017)"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_folder_cannot_be_moved_or_copied_into_itself() {
        // `A -> A/B` copies the copy it is making until the depth limit, and `A/B -> A` is a move
        // that removes the source before the destination exists. Both are refused before anything
        // is read, written or deleted, and the same for a destination that is the source itself.
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", vec![entry("sub", true, 0)])
            .with("DCIM/sub", Vec::new());
        let inner = server(fake.clone());
        for (method, from, to) in [
            ("MOVE", "/s3cret/Phone/DCIM", "/s3cret/Phone/DCIM"),
            ("MOVE", "/s3cret/Phone/DCIM", "/s3cret/Phone/DCIM/sub"),
            ("COPY", "/s3cret/Phone/DCIM", "/s3cret/Phone/DCIM/sub/deeper"),
            ("MOVE", "/s3cret/Phone/DCIM/sub", "/s3cret/Phone/DCIM"),
            ("COPY", "/s3cret/Phone/DCIM/sub", "/s3cret/Phone/DCIM"),
        ] {
            let res = ask(&inner, method, from, &[("Destination", to)], Vec::new()).await;
            assert_eq!(
                res.status, 403,
                "{} {} → {} must be refused, got {}",
                method, from, to, res.status
            );
        }
        assert!(
            fake.acts.lock().is_empty(),
            "nothing was deleted or renamed: {:?}",
            *fake.acts.lock()
        );
        assert!(
            fake.uploads.lock().is_empty(),
            "and nothing was written: {:?}",
            *fake.uploads.lock()
        );
        assert_eq!(
            fake.reads.load(Ordering::SeqCst),
            0,
            "the source was never even read"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_sent_in_short_reads_arrives_whole() {
        // The bug this covers: `Conn::read_some` kept `chunk[n..]` — the rest of its 16 KiB array
        // rather than the rest of the read — so every short read pushed zeros into the buffered
        // stream. A chunked upload then failed at the next size line, and a fixed-length one
        // saved the padding. Nothing reached this path before: `Body::memory` does not read a
        // socket, so the whole suite ran on the input that never had the bug.
        let fake = Fake::new()
            .with("", vec![entry("DCIM", true, 0)])
            .with("DCIM", Vec::new());
        let server = DavServer::start(fake.clone(), "Phone").await.expect("bound");
        let payload: String = (0..300)
            .map(|i| format!("line {:03}\n", i))
            .collect::<String>();

        // Two chunks, and every piece written on its own so the reads are short.
        let (first, second) = payload.split_at(payload.len() / 2);
        let pieces = [
            format!(
                "PUT {}/DCIM/short-reads.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                server.root_path()
            ),
            format!("{:x}\r\n", first.len()),
            first.to_string(),
            "\r\n".to_string(),
            format!("{:x}\r\n", second.len()),
            second.to_string(),
            "\r\n0\r\n\r\n".to_string(),
        ];
        let mut stream = TcpStream::connect(("127.0.0.1", server.port()))
            .await
            .expect("connect to the listener");
        for piece in pieces {
            stream
                .write_all(piece.as_bytes())
                .await
                .expect("send a piece of the request");
            stream.flush().await.expect("flush");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut answer = Vec::new();
        stream
            .read_to_end(&mut answer)
            .await
            .expect("read the answer");
        let answer = String::from_utf8_lossy(&answer).to_string();
        assert!(
            answer.starts_with("HTTP/1.1 201"),
            "the upload is accepted: {}",
            answer
        );

        let uploads = fake.uploads.lock().clone();
        assert_eq!(uploads.len(), 1, "one file was written: {:?}", uploads);
        assert_eq!(uploads[0].name, "short-reads.txt");
        assert_eq!(
            uploads[0].data,
            payload.as_bytes(),
            "byte-exact: {} bytes sent, {} saved",
            payload.len(),
            uploads[0].data.len()
        );
        server.stop().await;
    }

    async fn http(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect to the listener");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("send the request");
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.expect("read the answer");
        String::from_utf8_lossy(&out).to_string()
    }
}
