// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// The phone's files landing here: the `file.*` family this desktop never implemented (T089).
//
// Port of `mac/drop.js`'s batch path and `linux/filerecv.js`'s `_offer`/`_chunk`/`_end`, with the
// pointer-drop receivers (`point`, `release`, `drag`) deliberately absent: this feature is about
// Phone files and Mount, and an offer it cannot place is refused with a reason instead of being
// half-received.
//
// The rules a reader should be able to check against the reference:
//   * `file.accept` only after the temporary file is open — never before a byte may be written.
//   * chunks strictly in `seq` order, never past the declared `size`.
//   * `file.end` verifies the length and the sha256 before renaming; a failed file leaves nothing.
//   * a name that is already there gets " 2" — nothing is overwritten, in this batch or another.
//   * `files.done` once per batch, when `count` files have ended, ok or not.
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::network::{FilesField, WireMessage};

use super::wire::{Changed, PhoneWire, TransferRow};
use crate::protocol::FILE_MAX_BYTES;

/// What `file.end` says when the bytes did not match. The mounted drive turns this into `502`
/// with no body: there is nothing trustworthy to send (`phone/dav.rs`).
pub const DID_NOT_VERIFY: &str = "the phone's copy did not verify";

/// A batch the phone offered because this desktop asked for it (`fs.save`) is taken even when
/// "take files from the other computer" is off: the person's own request is not a stranger's.
/// The reference uses the same 2-minute window (`windows/filerecv.js:230`).
pub const ASKED_WINDOW: Duration = Duration::from_secs(120);

/// A path deeper than this is refused, as the reference does (`safeRel`, 32 segments).
const MAX_SEGMENTS: usize = 32;
const MAX_REL_CHARS: usize = 4000;

struct Incoming {
    id: String,
    name: String,
    size: u64,
    got: u64,
    seq: u64,
    hash: Sha256,
    tmp: PathBuf,
    final_path: PathBuf,
    file: Option<File>,
    batch: Option<String>,
    /// Index in `expected` when this file answers a WebDAV read; `None` for a person's save.
    expect: Option<usize>,
}

struct BatchState {
    kind: String,
    dir: PathBuf,
    tops: HashMap<String, String>,
    placed: Vec<PathBuf>,
    count: u32,
    done: u32,
    ok: u32,
    bytes: u64,
    got: u64,
    state: String,
    error: String,
    name: String,
    /// When the batch was first offered (millis): the pages show the newest transfer.
    at: u64,
}

struct Expected {
    /// The base name the offer will carry (one file was asked for by path).
    name: String,
    /// Where the completed file is left for the caller (a cache spool).
    dir: PathBuf,
    tx: Option<oneshot::Sender<Result<PathBuf, String>>>,
    at: Instant,
}

struct Inner {
    dir: PathBuf,
    accept_from_peer: bool,
    asked_until: Option<Instant>,
    files: HashMap<String, Incoming>,
    batches: HashMap<String, BatchState>,
    expected: Vec<Expected>,
    last: Option<TransferRow>,
}

pub struct FileIn {
    inner: Mutex<Inner>,
    wire: Arc<dyn PhoneWire>,
    changed: Changed,
}

impl FileIn {
    pub fn new(wire: Arc<dyn PhoneWire>, changed: Changed) -> Self {
        Self {
            inner: Mutex::new(Inner {
                dir: PathBuf::new(),
                accept_from_peer: true,
                asked_until: None,
                files: HashMap::new(),
                batches: HashMap::new(),
                expected: Vec::new(),
                last: None,
            }),
            wire,
            changed,
        }
    }

    /// The folder a `send` batch lands in (General › Received files). Old `.gd-part` files left by
    /// a crash are removed here: nothing of a previous run is a transfer in progress.
    ///
    /// Cheap and idempotent at the same path: the settings paths call this on every change, and a
    /// directory sweep belongs to a folder that actually changed.
    pub fn set_received_dir(&self, dir: PathBuf) {
        if self.inner.lock().dir == dir {
            return;
        }
        let _ = fs::create_dir_all(&dir);
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with(".gd-") && name.ends_with(".part") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        self.inner.lock().dir = dir;
    }

    pub fn set_accept_from_peer(&self, on: bool) {
        self.inner.lock().accept_from_peer = on;
    }

    /// The person asked the phone for these files (`fs.save`): take the answer even if the
    /// "take files from" switch is off, for as long as a save can reasonably take to start.
    pub fn open_asked_window(&self) {
        self.inner.lock().asked_until = Some(Instant::now() + ASKED_WINDOW);
    }

    /// A WebDAV read: wait for the phone to offer this file, then complete to `dir`.
    pub fn expect_file(
        &self,
        name: &str,
        dir: PathBuf,
    ) -> oneshot::Receiver<Result<PathBuf, String>> {
        let (tx, rx) = oneshot::channel();
        let mut inner = self.inner.lock();
        inner.expected.retain(|e| e.at.elapsed() < ASKED_WINDOW);
        inner.expected.push(Expected {
            name: safe_name(name),
            dir,
            tx: Some(tx),
            at: Instant::now(),
        });
        rx
    }

    pub fn cancel(&self, id: &str) {
        self.drop_one(id, true);
    }

    /// Drop one in-flight file. `tell` is false for a `file.cancel` the phone sent us: answering a
    /// cancel with a cancel is an echo, and the sender already knows (reference `_batchFail`).
    fn drop_one(&self, id: &str, tell: bool) {
        let (pkt, step) = {
            let mut inner = self.inner.lock();
            let Some(f) = inner.files.remove(id) else {
                return;
            };
            let batch = f.batch.clone();
            drop_file(f);
            let step = batch
                .as_deref()
                .and_then(|b| batch_step(&mut inner, Some((b, false))));
            let pkt = tell.then(|| WireMessage {
                t: "file.cancel".to_string(),
                id: Some(id.to_string()),
                ..Default::default()
            });
            (pkt, step)
        };
        self.publish(pkt);
        self.publish(step);
    }

    /// The phone paused a batch (`file.cancel {pause}`): its files are dropped here and its
    /// folders are kept, and nothing is echoed back — the sender knows (reference `_paused`).
    fn drop_batch(&self, batch: &str) {
        let mut inner = self.inner.lock();
        let ids: Vec<String> = inner
            .files
            .values()
            .filter(|f| f.batch.as_deref() == Some(batch))
            .map(|f| f.id.clone())
            .collect();
        for id in ids {
            if let Some(f) = inner.files.remove(&id) {
                drop_file(f);
            }
        }
        if let Some(b) = inner.batches.remove(batch) {
            inner.last = Some(TransferRow {
                at: b.at,
                batch: batch.to_string(),
                kind: b.kind.clone(),
                name: b.name.clone(),
                files: b.count,
                done: b.done,
                bytes: b.bytes,
                got: b.got,
                state: "cancelled".to_string(),
                error: String::new(),
                peer: "phone".to_string(),
                where_to: b.dir.to_string_lossy().to_string(),
            });
        }
        drop(inner);
        (self.changed)();
    }

    /// Cancel a batch from this side: the phone is told for every file still in flight.
    pub fn cancel_batch(&self, batch: &str) {
        let pkts = {
            let mut inner = self.inner.lock();
            let ids: Vec<String> = inner
                .files
                .values()
                .filter(|f| f.batch.as_deref() == Some(batch))
                .map(|f| f.id.clone())
                .collect();
            let mut out = Vec::new();
            for id in ids {
                if let Some(f) = inner.files.remove(&id) {
                    drop_file(f);
                    out.push(WireMessage {
                        t: "file.cancel".to_string(),
                        id: Some(id),
                        ..Default::default()
                    });
                }
            }
            if let Some(b) = inner.batches.get_mut(batch) {
                let row = TransferRow {
                    at: b.at,
                    batch: batch.to_string(),
                    kind: b.kind.clone(),
                    name: b.name.clone(),
                    files: b.count,
                    done: b.done,
                    bytes: b.bytes,
                    got: b.got,
                    state: "cancelled".to_string(),
                    error: String::new(),
                    peer: "phone".to_string(),
                    where_to: b.dir.to_string_lossy().to_string(),
                };
                inner.last = Some(row);
                inner.batches.remove(batch);
            }
            out
        };
        for pkt in pkts {
            self.publish(Some(pkt));
        }
    }

    pub fn rows(&self) -> Vec<TransferRow> {
        let inner = self.inner.lock();
        inner
            .batches
            .iter()
            .map(|(batch, b)| TransferRow {
                at: b.at,
                batch: batch.clone(),
                kind: b.kind.clone(),
                name: b.name.clone(),
                files: b.count,
                done: b.done,
                bytes: b.bytes,
                got: b.got,
                state: b.state.clone(),
                error: b.error.clone(),
                peer: "phone".to_string(),
                where_to: b.dir.to_string_lossy().to_string(),
            })
            .collect()
    }

    pub fn last(&self) -> Option<TransferRow> {
        self.inner.lock().last.clone()
    }

    /// A batch or a file is in flight: the pages present this pipeline while it is.
    pub fn has_work(&self) -> bool {
        let inner = self.inner.lock();
        !inner.batches.is_empty() || !inner.files.is_empty()
    }

    /// True when this packet belonged to the phone transfer family and was handled here.
    pub fn handle(&self, pkt: &WireMessage) -> bool {
        match pkt.t.as_str() {
            "file.offer" => {
                self.offer(pkt);
                true
            }
            "file.chunk" => {
                self.chunk(pkt);
                true
            }
            "file.end" => {
                self.end(pkt);
                true
            }
            "file.cancel" => {
                if pkt.pause.unwrap_or(false) {
                    if let Some(b) = pkt.batch.as_deref() {
                        self.drop_batch(b);
                    } else if let Some(id) = pkt.id.as_deref() {
                        // A single paused item: drop it without telling the pauser.
                        let f = self.inner.lock().files.remove(id);
                        if let Some(f) = f {
                            drop_file(f);
                        }
                    }
                } else if let Some(id) = pkt.id.as_deref() {
                    self.drop_one(id, false);
                }
                true
            }
            _ => false,
        }
    }

    fn publish(&self, pkt: Option<WireMessage>) {
        if let Some(pkt) = pkt {
            self.wire.send(pkt);
        }
        (self.changed)();
    }

    fn refuse(&self, id: &str, why: &str) {
        log::debug!("[FileIn] Refusing {}: {}", id, why);
        self.publish(Some(WireMessage {
            t: "file.refuse".to_string(),
            id: Some(id.to_string()),
            why: Some(why.to_string()),
            ..Default::default()
        }));
    }

    fn offer(&self, pkt: &WireMessage) {
        let Some(id) = pkt.id.clone() else {
            return;
        };
        let kind = pkt.drop.as_deref().unwrap_or("");
        let name = safe_name(pkt.name.as_deref().unwrap_or("file"));
        let size = pkt.size.unwrap_or(u64::MAX);

        // A target this build has no receiver for is refused by name, never dropped: a packet
        // that arrives and is not answered is the failure that hid T089 for a whole build.
        if !matches!(kind, "send" | "paste" | "rezume") {
            log::debug!("[FileIn] Offer {} has no receiver for kind {:?}", id, kind);
            return self.refuse(&id, "not_allowed");
        }
        if size > FILE_MAX_BYTES {
            return self.refuse(&id, "too_big");
        }
        let raw_rel = pkt.rel.clone().unwrap_or_else(|| name.clone());
        let Some(rel) = safe_rel(&raw_rel) else {
            return self.refuse(&id, "bad_message");
        };

        let mut inner = self.inner.lock();
        if inner.files.contains_key(&id) {
            return;
        }
        inner.expected.retain(|e| e.at.elapsed() < ASKED_WINDOW);

        // A save the person made from this computer (`fs.save`) answers one of these.
        let expected_at = if kind == "send" {
            inner
                .expected
                .iter()
                .position(|e| e.tx.is_some() && e.name == name)
        } else {
            None
        };
        // `paste`/`rezume` need a batch this build asked for; it never asks, so they are refused.
        if matches!(kind, "paste" | "rezume") {
            drop(inner);
            return self.refuse(&id, "not_allowed");
        }
        let asked = inner
            .asked_until
            .map(|t| Instant::now() < t)
            .unwrap_or(false);
        if kind == "send" && expected_at.is_none() && !inner.accept_from_peer && !asked {
            drop(inner);
            return self.refuse(&id, "not_allowed");
        }

        let segs: Vec<String> = rel.split('/').map(|s| s.to_string()).collect();
        let (final_path, batch_id) = if let Some(idx) = expected_at {
            // A WebDAV read: one file, into a cache spool, no batch row.
            let dir = inner.expected[idx].dir.clone();
            let path = unique_path(&dir, &name, &[]);
            (path, None)
        } else {
            let dir = inner.dir.clone();
            if dir.as_os_str().is_empty() {
                return self.refuse(&id, "not_allowed");
            }
            let batch_id = pkt
                .batch
                .clone()
                .unwrap_or_else(|| format!("one-{}", id));
            let count = pkt.count.unwrap_or(1).max(1);
            let bytes = pkt.bytes.map(|b| b as u64).unwrap_or(size);
            let reserved: Vec<PathBuf> = inner
                .batches
                .iter()
                .filter(|(k, _)| **k != batch_id)
                .flat_map(|(_, b)| b.placed.clone())
                .collect();
            let top = segs[0].clone();
            let batch = inner.batches.entry(batch_id.clone()).or_insert_with(|| {
                let mut b = BatchState {
                    kind: kind.to_string(),
                    dir: dir.clone(),
                    tops: HashMap::new(),
                    placed: Vec::new(),
                    count,
                    done: 0,
                    ok: 0,
                    bytes,
                    got: 0,
                    state: "transferring".to_string(),
                    error: String::new(),
                    name: if segs.len() == 1 {
                        name.clone()
                    } else {
                        top.clone()
                    },
                    at: crate::mesh::session::now_ms(),
                };
                b.state = "offered".to_string();
                b
            });
            let path = if segs.len() == 1 {
                // A file at the batch's top. Two files of one name can arrive together (picked
                // from two folders, uploaded at once), and both are kept: the reference assumes a
                // folder never holds that, but a person's Upload is exactly where it happens.
                let taken: Vec<PathBuf> =
                    reserved.iter().cloned().chain(batch.placed.iter().cloned()).collect();
                let unique = unique_path(&dir, &top, &taken);
                batch.placed.push(unique.clone());
                unique
            } else {
                // A folder keeps one name for the whole batch, so its files land inside it.
                let top_name = match batch.tops.get(&top) {
                    Some(t) => t.clone(),
                    None => {
                        let unique = unique_path(&dir, &top, &reserved);
                        let n = unique
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| top.clone());
                        batch.tops.insert(top.clone(), n.clone());
                        batch.placed.push(unique);
                        n
                    }
                };
                let mut path = dir.join(&top_name);
                for s in &segs[1..] {
                    path.push(s);
                }
                path
            };
            (path, Some(batch_id))
        };

        if let Some(parent) = final_path.parent() {
            if fs::create_dir_all(parent).is_err() {
                self.refuse(&id, "not_allowed");
                return;
            }
        }
        let tmp = part_path(&final_path);
        let file = match OpenOptions::new().create_new(true).write(true).open(&tmp) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("[FileIn] {}: cannot open {}: {}", name, tmp.display(), e);
                drop(inner);
                return self.refuse(&id, "not_allowed");
            }
        };

        inner.files.insert(
            id.clone(),
            Incoming {
                id: id.clone(),
                name,
                size,
                got: 0,
                seq: 0,
                hash: Sha256::new(),
                tmp,
                final_path,
                file: Some(file),
                batch: batch_id,
                expect: expected_at,
            },
        );
        // The accept is the first thing the sender waits for; it is sent with the sink open.
        drop(inner);
        self.publish(Some(WireMessage {
            t: "file.accept".to_string(),
            id: Some(id),
            ..Default::default()
        }));
    }

    fn chunk(&self, pkt: &WireMessage) {
        use base64::Engine;
        let Some(id) = pkt.id.as_deref() else {
            return;
        };
        let Some(data) = pkt.data.as_deref() else {
            return;
        };
        let seq = pkt.seq.unwrap_or(u64::MAX);
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            log::warn!("[FileIn] {}: chunk with invalid base64", id);
            return self.abort(id, "bad_message");
        };

        let mut outcome: Option<&'static str> = None;
        let mut added: u64 = 0;
        let mut batch_of: Option<String> = None;
        {
            let mut inner = self.inner.lock();
            let Some(f) = inner.files.get_mut(id) else {
                return;
            };
            if seq != f.seq {
                outcome = Some("out of order");
            } else if f.got + bytes.len() as u64 > f.size {
                // More than it declared: writing it could fill the disk with what was not offered.
                outcome = Some("size mismatch");
            } else if let Some(file) = f.file.as_mut() {
                let written = file
                    .seek(SeekFrom::Start(f.got))
                    .and_then(|_| file.write_all(&bytes));
                if let Err(e) = written {
                    log::warn!("[FileIn] {}: write failed: {}", id, e);
                    outcome = Some("write failed");
                } else {
                    f.hash.update(&bytes);
                    f.got += bytes.len() as u64;
                    f.seq += 1;
                    added = bytes.len() as u64;
                    batch_of = f.batch.clone();
                }
            } else {
                outcome = Some("write failed");
            }
            // The batch's progress is its own fact, so it is updated after the file's borrow ends.
            if let (Some(batch), true) = (batch_of.as_deref(), added > 0) {
                if let Some(b) = inner.batches.get_mut(batch) {
                    b.got += added;
                }
            }
        }
        if let Some(why) = outcome {
            self.abort(id, why);
        }
    }

    /// A chunk or end that cannot be completed: drop the partial file, tell the sender, and count
    /// the file as failed in its batch (when it had one).
    fn abort(&self, id: &str, why: &str) {
        let (pkt, batch_pkt) = {
            let mut inner = self.inner.lock();
            let Some(f) = inner.files.remove(id) else {
                return;
            };
            let batch = f.batch.clone();
            drop_file(f);
            let done = WireMessage {
                t: "file.done".to_string(),
                id: Some(id.to_string()),
                ok: Some(false),
                error: Some(why.to_string()),
                ..Default::default()
            };
            let step = batch
                .as_deref()
                .and_then(|b| batch_step(&mut inner, Some((b, false))));
            (done, step)
        };
        self.publish(Some(pkt));
        self.publish(batch_pkt);
    }

    fn end(&self, pkt: &WireMessage) {
        let Some(id) = pkt.id.as_deref() else {
            return;
        };
        let want = pkt.sha256.clone().unwrap_or_default().to_lowercase();

        let (verdict, step, waiter) = {
            let mut inner = self.inner.lock();
            let Some(mut f) = inner.files.remove(id) else {
                return;
            };
            if let Some(file) = f.file.take() {
                let _ = file.sync_all();
            }
            let digest = format!("{:x}", f.hash.clone().finalize());
            let ok = f.got == f.size && !want.is_empty() && digest == want;
            let reason = if f.got != f.size {
                format!("size mismatch ({} of {} bytes)", f.got, f.size)
            } else {
                "checksum mismatch".to_string()
            };
            let placed = if ok {
                match rename_into_place(&f.tmp, &f.final_path) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        log::warn!(
                            "[FileIn] {}: cannot place {}: {}",
                            f.name,
                            f.final_path.display(),
                            e
                        );
                        Err(format!("could not be saved: {}", e))
                    }
                }
            } else {
                let _ = fs::remove_file(&f.tmp);
                Err(reason)
            };
            // The expectation index the offer recorded, so two reads of one name cannot cross.
            let waiter = f.expect.map(|idx| (idx, f.final_path.clone(), placed.is_ok()));
            let step = f
                .batch
                .as_deref()
                .and_then(|b| batch_step(&mut inner, Some((b, placed.is_ok()))));
            let verdict = match placed {
                Ok(()) => WireMessage {
                    t: "file.done".to_string(),
                    id: Some(id.to_string()),
                    ok: Some(true),
                    path: Some(f.final_path.to_string_lossy().to_string()),
                    ..Default::default()
                },
                Err(why) => WireMessage {
                    t: "file.done".to_string(),
                    id: Some(id.to_string()),
                    ok: Some(false),
                    error: Some(why),
                    ..Default::default()
                },
            };
            (verdict, step, waiter)
        };

        // A read (a WebDAV `GET`) is answered through its own channel; it is not a page row, so
        // no `files.done` follows it (the offer gave it no batch in the first place).
        if let Some((idx, path, ok)) = waiter {
            let mut inner = self.inner.lock();
            if let Some(e) = inner.expected.get_mut(idx).map(|e| e.tx.take()).flatten() {
                let _ = e.send(if ok {
                    Ok(path)
                } else {
                    Err(DID_NOT_VERIFY.to_string())
                });
            }
            inner.expected.retain(|e| e.tx.is_some());
        }
        self.publish(Some(verdict));
        self.publish(step);
    }
}

/// One file's end (or a failed chunk) moves its batch forward; the last one sends `files.done`.
/// Returns the packet to send, so the caller can drop the lock first.
fn batch_step(inner: &mut Inner, step: Option<(&str, bool)>) -> Option<WireMessage> {
    let (batch, ok) = step?;
    let b = inner.batches.get_mut(batch)?;
    b.done += 1;
    if ok {
        b.ok += 1;
    }
    if b.done < b.count {
        b.state = "transferring".to_string();
        return None;
    }
    let all_ok = b.ok == b.count;
    let row = TransferRow {
        at: b.at,
        batch: batch.to_string(),
        kind: b.kind.clone(),
        name: b.name.clone(),
        files: b.count,
        done: b.done,
        bytes: b.bytes,
        got: b.got,
        state: if all_ok { "done" } else { "failed" }.to_string(),
        where_to: b.dir.to_string_lossy().to_string(),
        error: if all_ok {
            String::new()
        } else {
            format!("{} of {} files arrived", b.count - b.ok, b.count)
        },
        peer: "phone".to_string(),
    };
    let where_to = b.dir.to_string_lossy().to_string();
    let files = b.count;
    inner.last = Some(row);
    inner.batches.remove(batch);
    Some(WireMessage {
        t: "files.done".to_string(),
        batch: Some(batch.to_string()),
        ok: Some(all_ok),
        where_to: Some(where_to),
        files: Some(FilesField::Hub(serde_json::json!(files))),
        ..Default::default()
    })
}

fn drop_file(f: Incoming) {
    drop(f.file);
    let _ = fs::remove_file(&f.tmp);
}

fn part_path(final_path: &Path) -> PathBuf {
    use rand::RngCore;
    let mut raw = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut raw);
    let tag: String = raw.iter().map(|b| format!("{:02x}", b)).collect();
    let name = final_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    final_path.with_file_name(format!(".gd-{}-{}.part", tag, name.chars().take(40).collect::<String>()))
}

fn rename_into_place(tmp: &Path, final_path: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, final_path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // A different volume (or Windows refusing the rename): copy, then remove the part.
            fs::copy(tmp, final_path)?;
            let _ = fs::remove_file(tmp);
            Ok(())
        }
    }
}

/// A base name nothing else can be: no folders, no characters Windows forbids, no reserved device
/// names, and short enough for every filesystem the received folder may sit on.
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or("file");
    let mut n: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    while n.ends_with('.') || n.ends_with(' ') {
        n.pop();
    }
    if n.is_empty() || n == "." || n == ".." {
        n = "file".to_string();
    }
    let lower = n.to_lowercase();
    let stem = lower.split('.').next().unwrap_or("");
    let reserved = matches!(stem, "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4 && (stem.starts_with("com") || stem.starts_with("lpt")) && stem[3..].chars().all(|c| c.is_ascii_digit()));
    if reserved {
        n = format!("_{}", n);
    }
    n.chars().take(200).collect()
}

/// `Photos/2024/a.jpg` → the same path with each segment safe, or `None` when it is not a path
/// this build will place (empty, `.`, `..`, too deep, too long).
pub fn safe_rel(rel: &str) -> Option<String> {
    if rel.is_empty() || rel.chars().count() > MAX_REL_CHARS {
        return None;
    }
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.len() > MAX_SEGMENTS {
        return None;
    }
    let mut out = Vec::with_capacity(segs.len());
    for s in segs {
        if s.is_empty() || s == "." || s == ".." {
            return None;
        }
        out.push(safe_name(s));
    }
    Some(out.join("/"))
}

/// `name.txt` → `name 2.txt`, `name 3.txt`… when the folder (or another batch) has taken it.
pub fn unique_path(dir: &Path, name: &str, reserved: &[PathBuf]) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() && !reserved.iter().any(|p| p == &first) {
        return first;
    }
    let (base, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for i in 2..10_000u32 {
        let candidate = dir.join(format!("{} {}{}", base, i, ext));
        if !candidate.exists() && !reserved.iter().any(|p| p == &candidate) {
            return candidate;
        }
    }
    dir.join(format!("{}-{}", base, std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::WireMessage;
    use crate::phone::wire::PhoneWire;
    use parking_lot::Mutex as PMutex;
    use sha2::{Digest, Sha256};

    struct Recorder {
        pkts: PMutex<Vec<WireMessage>>,
    }

    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pkts: PMutex::new(Vec::new()),
            })
        }
        fn names(&self) -> Vec<String> {
            self.pkts.lock().iter().map(|p| p.t.clone()).collect()
        }
        fn find(&self, t: &str) -> Option<WireMessage> {
            self.pkts.lock().iter().find(|p| p.t == t).cloned()
        }
        fn take(&self) -> Vec<WireMessage> {
            std::mem::take(&mut *self.pkts.lock())
        }
    }

    impl PhoneWire for Recorder {
        fn send(&self, pkt: WireMessage) {
            self.pkts.lock().push(pkt);
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gd-filein-{}-{}-{}",
            tag,
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn setup(tag: &str) -> (Arc<Recorder>, FileIn, PathBuf) {
        let wire = Recorder::new();
        let dir = scratch(tag);
        let f = FileIn::new(wire.clone(), Arc::new(|| {}));
        f.set_received_dir(dir.clone());
        (wire, f, dir)
    }

    fn offer(id: &str, name: &str, size: u64, batch: &str, count: u32) -> WireMessage {
        WireMessage {
            t: "file.offer".to_string(),
            id: Some(id.to_string()),
            name: Some(name.to_string()),
            size: Some(size),
            drop: Some("send".to_string()),
            batch: Some(batch.to_string()),
            rel: Some(name.to_string()),
            index: Some(0),
            count: Some(count),
            bytes: Some(size as usize),
            ..Default::default()
        }
    }

    fn chunk(id: &str, seq: u64, data: &[u8]) -> WireMessage {
        use base64::Engine;
        WireMessage {
            t: "file.chunk".to_string(),
            id: Some(id.to_string()),
            seq: Some(seq),
            data: Some(base64::engine::general_purpose::STANDARD.encode(data)),
            ..Default::default()
        }
    }

    fn end(id: &str, data: &[u8]) -> WireMessage {
        WireMessage {
            t: "file.end".to_string(),
            id: Some(id.to_string()),
            sha256: Some(format!("{:x}", Sha256::digest(data))),
            ..Default::default()
        }
    }

    fn send_all(f: &FileIn, pkt: WireMessage) {
        assert!(f.handle(&pkt), "{} should belong to the file family", pkt.t);
    }

    #[test]
    fn offer_accepts_before_a_byte_is_written() {
        let (wire, f, _dir) = setup("accept-first");
        send_all(&f, offer("a", "note.txt", 4, "b1", 1));
        let names = wire.names();
        assert_eq!(names.first().map(|s| s.as_str()), Some("file.accept"));
    }

    #[test]
    fn offer_refuses_past_the_limit_with_its_reason() {
        let (wire, f, dir) = setup("too-big");
        let mut pkt = offer("a", "huge.bin", FILE_MAX_BYTES + 1, "b1", 1);
        pkt.size = Some(FILE_MAX_BYTES + 1);
        send_all(&f, pkt);
        let refuse = wire.find("file.refuse").expect("a refusal");
        assert_eq!(refuse.why.as_deref(), Some("too_big"));
        assert!(!dir.join("huge.bin").exists());
    }

    #[test]
    fn chunk_out_of_order_cancels_the_item_and_removes_the_part() {
        let (wire, f, dir) = setup("order");
        send_all(&f, offer("a", "note.txt", 8, "b1", 1));
        send_all(&f, chunk("a", 1, b"abcd"));
        let done = wire.find("file.done").expect("a verdict");
        assert_eq!(done.ok, Some(false));
        assert_eq!(done.error.as_deref(), Some("out of order"));
        assert!(fs::read_dir(&dir).unwrap().next().is_none(), "no part file left");
    }

    #[test]
    fn chunk_past_the_declared_size_is_not_written() {
        let (wire, f, dir) = setup("overflow");
        send_all(&f, offer("a", "note.txt", 3, "b1", 1));
        send_all(&f, chunk("a", 0, b"abcd"));
        let done = wire.find("file.done").expect("a verdict");
        assert_eq!(done.ok, Some(false));
        assert!(!dir.join("note.txt").exists());
    }

    #[test]
    fn end_with_wrong_sha256_leaves_nothing_and_says_why() {
        let (wire, f, dir) = setup("checksum");
        send_all(&f, offer("a", "note.txt", 4, "b1", 1));
        send_all(&f, chunk("a", 0, b"abcd"));
        send_all(
            &f,
            WireMessage {
                t: "file.end".to_string(),
                id: Some("a".to_string()),
                sha256: Some("00".repeat(32)),
                ..Default::default()
            },
        );
        let done = wire.find("file.done").expect("a verdict");
        assert_eq!(done.ok, Some(false));
        assert_eq!(done.error.as_deref(), Some("checksum mismatch"));
        assert!(!dir.join("note.txt").exists());
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
    }

    #[test]
    fn unknown_drop_is_refused_not_dropped() {
        for drop in ["point", "release", "drag", "paste", "rezume", "nonsense"] {
            let (wire, f, _dir) = setup("drop");
            let mut pkt = offer("a", "note.txt", 4, "b1", 1);
            pkt.drop = Some(drop.to_string());
            send_all(&f, pkt);
            let refuse = wire
                .find("file.refuse")
                .unwrap_or_else(|| panic!("{} must be refused", drop));
            assert_eq!(refuse.why.as_deref(), Some("not_allowed"), "drop {}", drop);
        }
    }

    #[test]
    fn two_files_with_one_name_in_a_batch_keep_both() {
        let (wire, f, dir) = setup("twice");
        // Two different files, one name, one batch: the second gets the next free name.
        for (i, body) in [b"first".as_slice(), b"second".as_slice()].iter().enumerate() {
            let id = format!("f{}", i);
            send_all(&f, offer(&id, "report.pdf", body.len() as u64, "b1", 2));
            send_all(&f, chunk(&id, 0, body));
            send_all(&f, end(&id, body));
        }
        assert!(dir.join("report.pdf").exists());
        assert!(dir.join("report 2.pdf").exists());
        assert_eq!(fs::read(dir.join("report.pdf")).unwrap(), b"first");
        assert_eq!(fs::read(dir.join("report 2.pdf")).unwrap(), b"second");
        // The last file of the batch ends it, once.
        assert_eq!(
            wire.names().iter().filter(|n| *n == "files.done").count(),
            1
        );
    }

    #[test]
    fn batch_reports_saved_only_when_every_file_arrived() {
        let (wire, f, dir) = setup("partial");
        send_all(&f, offer("a", "a.txt", 3, "b1", 2));
        send_all(&f, chunk("a", 0, b"abc"));
        send_all(&f, end("a", b"abc"));
        send_all(&f, offer("b", "b.txt", 3, "b1", 2));
        send_all(&f, chunk("b", 0, b"xyz"));
        send_all(
            &f,
            WireMessage {
                t: "file.end".to_string(),
                id: Some("b".to_string()),
                sha256: Some("11".repeat(32)),
                ..Default::default()
            },
        );
        let done = wire.find("files.done").expect("the batch's verdict");
        assert_eq!(done.ok, Some(false));
        let row = f.last().expect("a row for the page");
        assert_eq!(row.state, "failed");
        assert!(row.error.contains("1 of 2"));
        assert!(dir.join("a.txt").exists());
        assert!(!dir.join("b.txt").exists());
    }

    #[test]
    fn cancelled_batch_leaves_no_part_file() {
        let (wire, f, dir) = setup("cancel");
        send_all(&f, offer("a", "big.bin", 100, "b1", 2));
        send_all(&f, chunk("a", 0, b"0123456789"));
        // The phone cancels one file: it is cleaned up here, and answering a cancel with a cancel
        // would be an echo the sender never asked for.
        send_all(
            &f,
            WireMessage {
                t: "file.cancel".to_string(),
                id: Some("a".to_string()),
                ..Default::default()
            },
        );
        assert!(
            wire.names().iter().all(|n| n != "file.cancel"),
            "an incoming cancel is not echoed"
        );
        assert!(fs::read_dir(&dir).unwrap().next().is_none(), "nothing of it is left");
    }

    #[test]
    fn cancelling_here_tells_the_phone_and_states_the_result() {
        let (wire, f, dir) = setup("cancel-here");
        send_all(&f, offer("a", "big.bin", 100, "b1", 2));
        send_all(&f, chunk("a", 0, b"0123456789"));
        wire.take();
        f.cancel_batch("b1");
        assert_eq!(
            wire.names().iter().filter(|n| *n == "file.cancel").count(),
            1,
            "one cancel per file in flight"
        );
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        let row = f.last().expect("a row for the page");
        assert_eq!(row.state, "cancelled");
    }

    #[test]
    fn a_paused_batch_ends_quietly() {
        let (wire, f, dir) = setup("paused");
        send_all(&f, offer("a", "big.bin", 100, "b1", 2));
        send_all(&f, chunk("a", 0, b"0123456789"));
        wire.take();
        send_all(
            &f,
            WireMessage {
                t: "file.cancel".to_string(),
                id: Some("a".to_string()),
                batch: Some("b1".to_string()),
                pause: Some(true),
                ..Default::default()
            },
        );
        assert!(wire.names().is_empty(), "a pause is answered with nothing at all");
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        assert_eq!(f.last().map(|r| r.state).as_deref(), Some("cancelled"));
    }

    #[test]
    fn take_files_off_still_accepts_a_save_the_person_asked_for() {
        let (wire, f, _dir) = setup("asked");
        f.set_accept_from_peer(false);
        send_all(&f, offer("a", "note.txt", 4, "b1", 1));
        assert!(wire.find("file.refuse").is_some(), "a stranger's send is refused");

        wire.take();
        f.open_asked_window();
        send_all(&f, offer("b", "asked.txt", 4, "b1", 1));
        assert!(wire.find("file.accept").is_some(), "the save is taken");
    }

    #[test]
    fn fs_save_opens_the_asked_window() {
        let (wire, f, _dir) = setup("asked-save");
        f.set_accept_from_peer(false);
        // `hub_message` opens the window for the two hub packets that mean "send me those"
        // (`phone/mod.rs` `asks_for_files`); this is what it does next.
        assert!(crate::phone::asks_for_files("fs.save"));
        f.open_asked_window();
        send_all(&f, offer("a", "photo.jpg", 4, "b1", 1));
        assert!(
            wire.find("file.accept").is_some(),
            "a save the person asked for is taken even with Take files off"
        );
    }

    #[test]
    fn an_expected_save_completes_into_its_spool() {
        let (wire, f, _dir) = setup("expect");
        let spool = scratch("expect-spool");
        let mut rx = f.expect_file("photo.jpg", spool.clone());
        send_all(&f, offer("a", "photo.jpg", 4, "b1", 1));
        send_all(&f, chunk("a", 0, b"jpeg"));
        send_all(&f, end("a", b"jpeg"));
        let got = rx.try_recv().expect("the read completes").expect("no error");
        assert_eq!(fs::read(&got).unwrap(), b"jpeg");
        assert!(wire.names().iter().all(|n| n != "files.done"), "an internal read is not a batch row");
    }

    #[test]
    fn safe_rel_and_safe_name_refuse_what_must_not_land() {
        assert!(safe_rel("../etc/passwd").is_none());
        assert!(safe_rel("Photos/../../x").is_none());
        assert!(safe_rel("Photos//x").is_none());
        assert_eq!(safe_rel("Photos/2024/a.jpg").as_deref(), Some("Photos/2024/a.jpg"));
        assert_eq!(safe_name("con.txt"), "_con.txt");
        assert_eq!(safe_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(safe_name("..."), "file");
        let deep: String = (0..40).map(|i| format!("d{}/", i)).collect::<String>() + "x";
        assert!(safe_rel(&deep).is_none());
    }
}
