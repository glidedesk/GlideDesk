// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Files going the other way: this computer's files landing on the phone through the paired
// session, so Phone files' Upload and the mounted drive's writes do not need ADB either.
//
// Port of `mac/filesend.js`'s non-fast-file path:
//   * every file is offered first, in order, with its `rel`, `index`, `count` and the batch total;
//   * nothing is read before that file's `file.accept`;
//   * one file is in flight at a time, 64 KiB reads, and the pump waits while the session has more
//     than a megabyte queued, so input events never sit behind a big file;
//   * `file.end` carries the whole file's sha256, and the phone's `file.done` is the verdict;
//   * a refused file does not stop the batch, and the batch always states its own result.
//
// There are no fast files (`file.pull`, the HTTPS stream) here: this desktop never advertises
// `fx`, so the reference's fallback path is the only path. A `file.pull` from the phone is
// answered `failed` by the dispatcher.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use super::wire::{Changed, PhoneWire, TransferRow};
use crate::network::WireMessage;
use crate::protocol::FILE_CHUNK_BYTES;

/// Pause reading while the session has more than this queued (`mac/filesend.js:25`).
const HIGH_WATER: u64 = 1024 * 1024;
/// How many files one upload may plan, and how deep a folder may be (`mac/filesend.js:26-27`).
const MAX_FILES: usize = 10_000;
const MAX_DEPTH: usize = 32;
/// How often the pump redraws progress (`mac/filesend.js:352`).
const REDRAW_EVERY: u64 = 64;

/// One file to send, as planned before anything is offered.
#[derive(Debug, Clone)]
pub struct PlanItem {
    pub path: PathBuf,
    pub rel: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub items: Vec<PlanItem>,
    pub bytes: u64,
    pub tops: usize,
    /// Names of the top-level entries, for the row the page shows.
    pub names: Vec<String>,
    /// Folders that hold no file: the phone cannot be given them by an offer (recorded in
    /// `../docs/mount.md`; `MKCOL` on the volume creates folders directly).
    pub empty_dirs: usize,
}

/// What `send_batch` planned and offered, for the caller to report.
#[derive(Debug, Clone)]
pub struct BatchSummary {
    pub batch: String,
    pub files: u32,
    pub bytes: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
enum ItemState {
    Offered,
    Accepted,
    Sending,
    Ending,
    Done,
    Refused,
    Cancelled,
    Failed,
}

impl ItemState {
    fn terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Refused | Self::Cancelled | Self::Failed)
    }
    fn word(&self) -> &'static str {
        match self {
            Self::Offered => "offered",
            Self::Accepted => "accepted",
            Self::Sending => "sending",
            Self::Ending => "ending",
            Self::Done => "done",
            Self::Refused => "refused",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

struct Outgoing {
    id: String,
    name: String,
    rel: String,
    path: PathBuf,
    size: u64,
    sent: u64,
    state: ItemState,
    batch: String,
    error: String,
}

struct OutBatch {
    kind: String,
    name: String,
    files: u32,
    count: u32,
    done: u32,
    ok: u32,
    bytes: u64,
    sent: u64,
    /// Set by the receiver's `files.done`: the batch is over, and this is where it landed.
    reported: bool,
    where_to: String,
    /// Any file was accepted, so `files.done` will come; without one the batch closes itself.
    accepted: bool,
    /// When the batch was offered (millis): the pages show the newest transfer.
    at: u64,
}

struct Out {
    files: HashMap<String, Outgoing>,
    /// Offer order; the pump takes the first accepted one (the reference's `ready` queue).
    order: Vec<String>,
    batches: HashMap<String, OutBatch>,
    /// Batches this side has just finished, newest last. The phone answers one batch with a
    /// `file.done` per file *and* one `files.done` at the end; the last `file.done` closes the
    /// batch here, and the batch's own end still has a waiter to answer.
    closed: Vec<String>,
    last: Option<TransferRow>,
    pumping: AtomicBool,
}

pub struct FileOut {
    inner: Mutex<Out>,
    wire: Arc<dyn PhoneWire>,
    changed: Changed,
}

impl FileOut {
    pub fn new(wire: Arc<dyn PhoneWire>, changed: Changed) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Out {
                files: HashMap::new(),
                order: Vec::new(),
                batches: HashMap::new(),
                closed: Vec::new(),
                last: None,
                pumping: AtomicBool::new(false),
            }),
            wire,
            changed,
        })
    }

    /// Send `paths` into `folder` on the phone: `fs.expect {batch, path}` first, then the offers.
    ///
    /// The phone decides where a Send lands, and `fs.expect` is how a batch's landing place is
    /// told (`FsBrowse.kt expect`; the reference's `phonehub.js upload`). Asking first is the
    /// contract and not a nicety: an offer that arrives before its expectation is an ordinary
    /// Send, and lands in the phone's received folder instead of the one the person chose.
    ///
    /// Upload and the drive's writes both come through here, so there is exactly one place that
    /// knows the order (`../specs/003-mount-without-adb/tasks.md` T013, T020).
    pub fn upload_into(
        self: &Arc<Self>,
        folder: &str,
        paths: &[PathBuf],
    ) -> Result<BatchSummary, String> {
        self.upload_into_with(folder, paths, &new_batch())
    }

    /// `upload_into` with the batch named by the caller.
    ///
    /// The mounted drive has to register its waiter for `files.done` *before* the first offer goes
    /// out (`phone/dav.rs`), and it can only do that if it chose the batch id itself.
    pub fn upload_into_with(
        self: &Arc<Self>,
        folder: &str,
        paths: &[PathBuf],
        batch: &str,
    ) -> Result<BatchSummary, String> {
        let folder = phone_folder(folder)
            .ok_or_else(|| "That is not a folder the phone can be given.".to_string())?;
        let batch = batch.to_string();
        {
            // Nothing is offered if the batch cannot be planned, so the expectation would be left
            // waiting on the phone for offers that never come: plan first, ask second.
            let plan = plan(paths);
            if plan.items.is_empty() {
                return Err(if plan.empty_dirs > 0 {
                    "Nothing to send: those folders hold no files.".to_string()
                } else {
                    "Nothing to send: nothing there could be read.".to_string()
                });
            }
        }
        self.wire.send(WireMessage {
            t: "fs.expect".to_string(),
            batch: Some(batch.clone()),
            path: Some(folder),
            ..Default::default()
        });
        self.send_batch(paths, &batch, "send")
    }

    /// Offer every file of `paths`, each carrying `batch`. The bytes follow accept by accept.
    /// `kind` is the `drop` the phone should treat them as: `send` for an upload.
    pub fn send_batch(
        self: &Arc<Self>,
        paths: &[PathBuf],
        batch: &str,
        kind: &str,
    ) -> Result<BatchSummary, String> {
        let plan = plan(paths);
        if plan.items.is_empty() {
            return Err(if plan.empty_dirs > 0 {
                "Nothing to send: those folders hold no files.".to_string()
            } else {
                "Nothing to send: nothing there could be read.".to_string()
            });
        }
        let total = plan.items.len() as u32;
        let name = if plan.names.len() == 1 {
            plan.names[0].clone()
        } else {
            format!("{} items", plan.names.len())
        };

        let offers: Vec<WireMessage> = {
            let mut inner = self.inner.lock();
            inner.batches.insert(
                batch.to_string(),
                OutBatch {
                    kind: kind.to_string(),
                    name: name.clone(),
                    files: total,
                    count: total,
                    done: 0,
                    ok: 0,
                    bytes: plan.bytes,
                    sent: 0,
                    reported: false,
                    where_to: String::new(),
                    accepted: false,
                    at: crate::mesh::session::now_ms(),
                },
            );
            plan.items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let id = new_id();
                    let base = item
                        .rel
                        .rsplit('/')
                        .next()
                        .unwrap_or(&item.rel)
                        .to_string();
                    inner.order.push(id.clone());
                    inner.files.insert(
                        id.clone(),
                        Outgoing {
                            id: id.clone(),
                            name: base.clone(),
                            rel: item.rel.clone(),
                            path: item.path.clone(),
                            size: item.size,
                            sent: 0,
                            state: ItemState::Offered,
                            batch: batch.to_string(),
                            error: String::new(),
                        },
                    );
                    WireMessage {
                        t: "file.offer".to_string(),
                        id: Some(id),
                        name: Some(base),
                        size: Some(item.size),
                        drop: Some(kind.to_string()),
                        batch: Some(batch.to_string()),
                        rel: Some(item.rel.clone()),
                        index: Some(index as u32),
                        count: Some(total),
                        bytes: Some(plan.bytes as usize),
                        ..Default::default()
                    }
                })
                .collect()
        };
        for pkt in offers {
            self.wire.send(pkt);
        }
        (self.changed)();
        Ok(BatchSummary {
            batch: batch.to_string(),
            files: total,
            bytes: plan.bytes,
            name,
        })
    }

    /// Every `file.*` packet the send side owns. Returns false for types it does not answer here
    /// (`file.pull` and `file.offer` belong to the receive side; `file.pull` is answered by the
    /// dispatcher with `failed`).
    pub fn handle(self: &Arc<Self>, pkt: &WireMessage) -> bool {
        match pkt.t.as_str() {
            "file.accept" => {
                if let Some(id) = pkt.id.as_deref() {
                    let started = {
                        let mut inner = self.inner.lock();
                        let batch = match inner.files.get_mut(id) {
                            Some(f) if f.state == ItemState::Offered => {
                                f.state = ItemState::Accepted;
                                Some(f.batch.clone())
                            }
                            _ => None,
                        };
                        if let Some(batch) = batch {
                            if let Some(b) = inner.batches.get_mut(&batch) {
                                b.accepted = true;
                            }
                            true
                        } else {
                            false
                        }
                    };
                    if started {
                        self.kick();
                    }
                }
                true
            }
            "file.refuse" => {
                if let Some(id) = pkt.id.as_deref() {
                    let why = pkt.why.clone().unwrap_or_else(|| "no reason".to_string());
                    self.finish(id, ItemState::Refused, &format!("refused ({})", why));
                }
                true
            }
            "file.done" => {
                if let Some(id) = pkt.id.as_deref() {
                    if pkt.ok.unwrap_or(false) {
                        let where_to = pkt.path.clone().unwrap_or_default();
                        self.finish(id, ItemState::Done, &where_to);
                    } else {
                        let why = pkt
                            .error
                            .clone()
                            .unwrap_or_else(|| "the phone did not save it".to_string());
                        self.finish(id, ItemState::Failed, &why);
                    }
                }
                true
            }
            "file.cancel" => {
                if pkt.pause.unwrap_or(false) {
                    // The phone paused its side of something we sent: nothing more goes.
                    if let Some(batch) = pkt.batch.as_deref() {
                        self.cancel_batch(batch, false);
                    } else if let Some(id) = pkt.id.as_deref() {
                        self.finish(id, ItemState::Cancelled, "paused on the phone");
                    }
                } else if let Some(id) = pkt.id.as_deref() {
                    self.finish(id, ItemState::Cancelled, "cancelled on the phone");
                }
                true
            }
            "files.done" => {
                // `files.done` is also the computer↔computer batch's: answer it only for a batch
                // this side offered to the phone, and let the other arm have the rest.
                let Some(batch) = pkt.batch.as_deref() else {
                    return false;
                };
                // Open, or closed a moment ago by our own last `file.done`: the phone sends both,
                // and the batch's own end is exactly what a `PUT` on the mounted drive waits for
                // (`a_batch_that_just_ended_still_answers_its_waiter`).
                let known = {
                    let inner = self.inner.lock();
                    inner.batches.contains_key(batch)
                        || inner.closed.iter().any(|b| b.as_str() == batch)
                };
                if !known {
                    return false;
                }
                let where_to = pkt.where_to.clone().unwrap_or_default();
                self.close_batch(batch, &where_to);
                true
            }
            _ => false,
        }
    }

    /// Cancel from this side: every file of the batch still in flight is dropped and the phone is
    /// told. `tell` is false when the phone asked for it (an answer to a cancel is an echo).
    pub fn cancel_batch(&self, batch: &str, tell: bool) {
        let sends: Vec<WireMessage> = {
            let mut inner = self.inner.lock();
            let ids: Vec<String> = inner
                .order
                .iter()
                .filter(|id| {
                    inner
                        .files
                        .get(*id)
                        .map(|f| f.batch == batch && !f.state.terminal())
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            for id in &ids {
                if let Some(f) = inner.files.get_mut(id) {
                    f.state = ItemState::Cancelled;
                    f.error = "cancelled".to_string();
                }
            }
            if let Some(b) = inner.batches.get_mut(batch) {
                b.done = b.count;
            }
            if tell {
                ids.iter()
                    .map(|id| WireMessage {
                        t: "file.cancel".to_string(),
                        id: Some(id.clone()),
                        ..Default::default()
                    })
                    .collect()
            } else {
                Vec::new()
            }
        };
        for pkt in sends {
            self.wire.send(pkt);
        }
        self.close_batch(batch, "");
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
                files: b.files,
                done: b.done,
                bytes: b.bytes,
                got: b.sent,
                state: if b.done >= b.count {
                    "verifying".to_string()
                } else {
                    "transferring".to_string()
                },
                error: String::new(),
                peer: "phone".to_string(),
                where_to: b.where_to.clone(),
            })
            .collect()
    }

    pub fn last(&self) -> Option<TransferRow> {
        self.inner.lock().last.clone()
    }

    pub fn has_work(&self) -> bool {
        let inner = self.inner.lock();
        !inner.files.is_empty() || !inner.batches.is_empty()
    }

    /// One file ended: record it, and close its batch when it was the last. Both a file the phone
    /// saved and one it refused come through here, so a batch always states its own result.
    fn finish(&self, id: &str, state: ItemState, info: &str) {
        let mut close: Option<String> = None;
        {
            let mut inner = self.inner.lock();
            let Some(f) = inner.files.get_mut(id) else {
                return;
            };
            if f.state.terminal() {
                return;
            }
            let ok = state == ItemState::Done;
            f.state = state;
            f.error = if ok {
                String::new()
            } else {
                info.to_string()
            };
            let batch = f.batch.clone();
            if let Some(b) = inner.batches.get_mut(&batch) {
                b.done = (b.done + 1).min(b.count);
                if ok {
                    b.ok += 1;
                }
                if b.done >= b.count {
                    close = Some(batch);
                }
            }
        }
        self.order_remove(id);
        if let Some(batch) = close {
            self.close_batch(&batch, "");
        }
    }

    fn order_remove(&self, id: &str) {
        {
            let mut inner = self.inner.lock();
            inner.order.retain(|x| x != id);
            inner.files.remove(id);
        }
        // Outside the lock: `changed` re-reads these rows (`push_state` → `publish_transfers`), and
        // the mutex is not reentrant.
        (self.changed)();
    }

    /// The batch is over. The receiver's `files.done` and our own last `file.done` both land here;
    /// the second one only refines where it landed, so the row is written once.
    fn close_batch(&self, batch: &str, where_to: &str) {
        let mut inner = self.inner.lock();
        let Some(b) = inner.batches.remove(batch) else {
            // A `files.done` after our own last `file.done`: the only news is where it landed.
            if let Some(row) = inner.last.as_mut() {
                if row.batch == batch && !where_to.is_empty() {
                    row.state = "done".to_string();
                    row.where_to = where_to.to_string();
                    row.error.clear();
                }
            }
            return;
        };
        let all_ok = b.ok == b.count && b.count > 0;
        inner.last = Some(TransferRow {
            at: b.at,
            batch: batch.to_string(),
            kind: b.kind.clone(),
            name: b.name.clone(),
            files: b.count,
            done: b.done,
            bytes: b.bytes,
            got: b.sent,
            state: if all_ok { "done" } else { "failed" }.to_string(),
            error: if all_ok {
                String::new()
            } else {
                format!("{} of {} files arrived", b.ok, b.count)
            },
            peer: "phone".to_string(),
            where_to: if where_to.is_empty() {
                b.where_to.clone()
            } else {
                where_to.to_string()
            },
        });
        let ids: Vec<String> = inner
            .files
            .iter()
            .filter(|(_, f)| f.batch == batch)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            inner.files.remove(&id);
        }
        let live: Vec<String> = inner.files.keys().cloned().collect();
        inner.order.retain(|id| live.iter().any(|k| k == id));
        // The phone's `files.done` for this batch has not arrived yet (it follows the last
        // `file.done`), so the id is kept long enough to be answered rather than falling through
        // to the computer↔computer family, which would leave a `PUT` waiting its whole window.
        inner.closed.push(batch.to_string());
        let extra = inner.closed.len().saturating_sub(8);
        if extra > 0 {
            inner.closed.drain(..extra);
        }
        drop(inner);
        (self.changed)();
    }

    /// Start the pump if nothing is pumping. One file at a time, in offer order, exactly as the
    /// reference does without fast files.
    fn kick(self: &Arc<Self>) {
        if self.inner.lock().pumping.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move { this.drain().await });
    }

    async fn drain(self: Arc<Self>) {
        loop {
            let me = self.clone();
            let next = {
                let mut inner = me.inner.lock();
                let mut picked = None;
                while let Some(id) = inner.order.first().cloned() {
                    match inner.files.get_mut(&id) {
                        Some(f) if f.state == ItemState::Accepted => {
                            f.state = ItemState::Sending;
                            picked = Some((id, f.path.clone(), f.size));
                            break;
                        }
                        Some(_) => {
                            inner.order.remove(0);
                        }
                        None => {
                            inner.order.remove(0);
                        }
                    }
                }
                if picked.is_none() {
                    inner.pumping.store(false, Ordering::SeqCst);
                    // A file accepted between the queue emptying and the flag clearing would be
                    // left unattended: look once more while holding the lock.
                    let waiting = inner
                        .order
                        .iter()
                        .any(|id| inner.files.get(id).map(|f| f.state == ItemState::Accepted).unwrap_or(false));
                    if !waiting {
                        break;
                    }
                    inner.pumping.store(true, Ordering::SeqCst);
                    continue;
                }
                picked
            };
            let Some((id, path, size)) = next else {
                break;
            };
            me.pump_one(id, path, size).await;
        }
    }

    async fn pump_one(self: Arc<Self>, id: String, path: PathBuf, size: u64) {
        use tokio::io::AsyncReadExt;

        let mut file = match tokio::fs::File::open(&path).await {
            Ok(f) => f,
            Err(e) => return self.pump_failed(&id, &format!("could not be read: {}", e)),
        };
        let mut buf = vec![0u8; FILE_CHUNK_BYTES];
        let mut hash = Sha256::new();
        let mut seq = 0u64;
        let mut sent: u64 = 0;
        loop {
            let n = match file.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => return self.pump_failed(&id, &format!("could not be read: {}", e)),
            };
            if n == 0 {
                break;
            }
            if !self.still_sending(&id) {
                return;
            }
            // Never past what the offer declared: the receiver refuses the whole file otherwise,
            // and it is right to — the person asked for that many bytes.
            let room = size.saturating_sub(sent) as usize;
            if room == 0 {
                break;
            }
            let take = n.min(room);
            while self.wire.queued_bytes() > HIGH_WATER {
                tokio::time::sleep(Duration::from_millis(10)).await;
                if !self.still_sending(&id) {
                    return;
                }
            }
            hash.update(&buf[..take]);
            use base64::Engine;
            self.wire.send(WireMessage {
                t: "file.chunk".to_string(),
                id: Some(id.clone()),
                seq: Some(seq),
                data: Some(base64::engine::general_purpose::STANDARD.encode(&buf[..take])),
                ..Default::default()
            });
            seq += 1;
            sent += take as u64;
            {
                let mut inner = self.inner.lock();
                let batch = inner.files.get_mut(&id).map(|f| {
                    f.sent = sent;
                    f.batch.clone()
                });
                if let Some(batch) = batch {
                    if let Some(b) = inner.batches.get_mut(&batch) {
                        b.sent = b.sent.saturating_add(take as u64);
                    }
                }
            }
            if seq % REDRAW_EVERY == 0 {
                (self.changed)();
            }
        }
        if !self.still_sending(&id) {
            return;
        }
        if sent != size {
            return self.pump_failed(
                &id,
                &format!("changed while it was sent ({} of {} bytes)", sent, size),
            );
        }
        {
            let mut inner = self.inner.lock();
            if let Some(f) = inner.files.get_mut(&id) {
                f.state = ItemState::Ending;
            }
        }
        self.wire.send(WireMessage {
            t: "file.end".to_string(),
            id: Some(id.clone()),
            sha256: Some(format!("{:x}", hash.finalize())),
            ..Default::default()
        });
        (self.changed)();
    }

    fn still_sending(&self, id: &str) -> bool {
        self.inner
            .lock()
            .files
            .get(id)
            .map(|f| matches!(f.state, ItemState::Sending | ItemState::Ending))
            .unwrap_or(false)
    }

    fn pump_failed(&self, id: &str, why: &str) {
        log::warn!("[FileOut] {}: {}", id, why);
        self.finish(id, ItemState::Failed, why);
        self.wire.send(WireMessage {
            t: "file.cancel".to_string(),
            id: Some(id.to_string()),
            ..Default::default()
        });
    }
}

/// A name as one protocol path segment: no control characters, no `:` or `\`
/// (`mac/filesend.js:30`). Slashes never reach here — they separate the path.
fn segment(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            ':' | '\\' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect()
}

/// A folder on the phone, normalised from what a page or a URL says.
///
/// `""` is the storage root (the reference's `phonePath`, `shared/phonehub.js:44`): split on `/`,
/// drop the empty and `.` segments, and refuse `..`, control characters and absurd lengths instead
/// of resolving them anywhere. `None` is "not a folder the phone may be given", which the callers
/// turn into a sentence rather than a silent no-op.
pub fn phone_folder(v: &str) -> Option<String> {
    if v.len() > 1000 {
        return None;
    }
    let parts: Vec<&str> = v
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts
        .iter()
        .any(|p| *p == ".." || p.chars().any(|c| (c as u32) < 0x20))
    {
        return None;
    }
    Some(parts.join("/"))
}

/// Files and folders as they will be offered: every file with its path inside the top folder, the
/// total bytes, and how many top-level entries. Symlinks are skipped and `.DS_Store` is not sent
/// (`mac/filesend.js:34-67`).
pub fn plan(paths: &[PathBuf]) -> Plan {
    fn walk(abs: &Path, rel: &str, depth: usize, out: &mut Plan, files: &mut usize) -> u64 {
        let Ok(st) = std::fs::symlink_metadata(abs) else {
            return 0;
        };
        if st.file_type().is_symlink() {
            return 0;
        }
        if st.is_file() {
            if *files >= MAX_FILES {
                return 0;
            }
            *files += 1;
            out.items.push(PlanItem {
                path: abs.to_path_buf(),
                rel: rel.to_string(),
                size: st.len(),
            });
            return st.len();
        }
        if !st.is_dir() || depth > MAX_DEPTH {
            return 0;
        }
        let mut names: Vec<String> = match std::fs::read_dir(abs) {
            Ok(rd) => rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect(),
            // Unreadable: offered as an empty folder rather than dropped silently.
            Err(_) => Vec::new(),
        };
        names.sort();
        let before = out.items.len();
        let mut total = 0u64;
        for n in names {
            if n == ".DS_Store" {
                continue;
            }
            let child = abs.join(&n);
            total += walk(&child, &format!("{}/{}", rel, segment(&n)), depth + 1, out, files);
        }
        if out.items.len() == before && depth > 0 {
            out.empty_dirs += 1;
        }
        total
    }

    let mut out = Plan::default();
    let mut files = 0usize;
    for p in paths {
        let Some(base) = p.file_name().map(|n| segment(&n.to_string_lossy())) else {
            continue;
        };
        if base.is_empty() || base == "." || base == ".." || out.names.contains(&base) {
            continue;
        }
        if std::fs::symlink_metadata(p).is_err() {
            continue;
        }
        let before = out.items.len();
        let bytes = walk(p, &base, 1, &mut out, &mut files);
        if out.items.len() == before {
            continue;
        }
        out.bytes += bytes;
        out.names.push(base);
    }
    out.tops = out.names.len();
    out
}

fn new_id() -> String {
    use rand::RngCore;
    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    raw.iter().map(|b| format!("{:02x}", b)).collect()
}

/// A fresh batch id for a caller that must wait on its end (`phone/dav.rs`).
pub fn new_batch() -> String {
    new_id()
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex as PMutex;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    struct Recorder {
        pkts: PMutex<Vec<WireMessage>>,
        queued: AtomicU64,
    }

    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                pkts: PMutex::new(Vec::new()),
                queued: AtomicU64::new(0),
            })
        }
        fn take(&self) -> Vec<WireMessage> {
            std::mem::take(&mut *self.pkts.lock())
        }
        fn names(&self) -> Vec<String> {
            self.pkts.lock().iter().map(|p| p.t.clone()).collect()
        }
        fn find(&self, t: &str) -> Option<WireMessage> {
            self.pkts.lock().iter().find(|p| p.t == t).cloned()
        }
        fn count(&self, t: &str) -> usize {
            self.pkts.lock().iter().filter(|p| p.t == t).count()
        }
    }

    impl PhoneWire for Recorder {
        fn send(&self, pkt: WireMessage) {
            self.pkts.lock().push(pkt);
        }
        fn queued_bytes(&self) -> u64 {
            self.queued.load(Ordering::SeqCst)
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gd-fileout-{}-{}-{}",
            tag,
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn setup(tag: &str) -> (Arc<Recorder>, Arc<FileOut>, PathBuf) {
        let wire = Recorder::new();
        let dir = scratch(tag);
        let out = FileOut::new(wire.clone(), Arc::new(|| {}));
        (wire, out, dir)
    }

    fn write(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
        let p = dir.join(name);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, body).unwrap();
        p
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_bytes_before_accept() {
        let (wire, out, dir) = setup("accept");
        let a = write(&dir, "a.txt", b"hello");
        out.send_batch(&[a], "b1", "send").expect("a batch");
        let names = wire.names();
        assert_eq!(names.iter().filter(|n| *n == "file.offer").count(), 1);
        assert!(
            !names.iter().any(|n| n == "file.chunk"),
            "nothing is read before the phone accepts"
        );
        let offer = wire.find("file.offer").unwrap();
        assert_eq!(offer.size, Some(5));
        assert_eq!(offer.rel.as_deref(), Some("a.txt"));
        assert_eq!(offer.batch.as_deref(), Some("b1"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_accepted_file_is_pumped_in_shared_chunks_then_ended() {
        let (wire, out, dir) = setup("pump");
        let body = vec![7u8; FILE_CHUNK_BYTES + 100];
        let a = write(&dir, "big.bin", &body);
        out.send_batch(&[a], "b1", "send").unwrap();
        let id = wire.find("file.offer").unwrap().id.unwrap();
        out.handle(&WireMessage {
            t: "file.accept".to_string(),
            id: Some(id.clone()),
            ..Default::default()
        });
        // Let the spawned pump run to the end of this single-threaded runtime.
        // The spawned pump hops to the blocking pool on every `tokio::fs` read, so a
        // yield-only loop can starve it on a loaded runner; bound by wall clock instead.
        for _ in 0..500 {
            if wire.find("file.end").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let chunks: Vec<WireMessage> = wire
            .pkts
            .lock()
            .iter()
            .filter(|p| p.t == "file.chunk")
            .cloned()
            .collect();
        assert_eq!(chunks.len(), 2, "one full chunk and the rest");
        use base64::Engine;
        let first = base64::engine::general_purpose::STANDARD
            .decode(chunks[0].data.as_deref().unwrap())
            .unwrap();
        assert_eq!(first.len(), FILE_CHUNK_BYTES as usize, "the shared constant");
        assert_eq!(chunks[0].seq, Some(0));
        assert_eq!(chunks[1].seq, Some(1));
        let end = wire.find("file.end").expect("an end");
        let all: Vec<u8> = body.clone();
        assert_eq!(
            end.sha256.as_deref(),
            Some(format!("{:x}", Sha256::digest(&all)).as_str())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refused_file_does_not_stop_the_batch() {
        let (wire, out, dir) = setup("refuse");
        let a = write(&dir, "a.txt", b"one");
        let b = write(&dir, "b.txt", b"two");
        out.send_batch(&[a, b], "b1", "send").unwrap();
        let offers: Vec<WireMessage> = wire
            .pkts
            .lock()
            .iter()
            .filter(|p| p.t == "file.offer")
            .cloned()
            .collect();
        assert_eq!(offers.len(), 2);
        out.handle(&WireMessage {
            t: "file.refuse".to_string(),
            id: offers[0].id.clone(),
            why: Some("not_allowed".to_string()),
            ..Default::default()
        });
        out.handle(&WireMessage {
            t: "file.accept".to_string(),
            id: offers[1].id.clone(),
            ..Default::default()
        });
        // The spawned pump hops to the blocking pool on every `tokio::fs` read, so a
        // yield-only loop can starve it on a loaded runner; bound by wall clock instead.
        for _ in 0..500 {
            if wire.find("file.end").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(
            wire.find("file.end").is_some(),
            "the second file is still sent"
        );
        out.handle(&WireMessage {
            t: "file.done".to_string(),
            id: offers[1].id.clone(),
            ok: Some(true),
            path: Some("Download/b.txt".to_string()),
            ..Default::default()
        });
        let row = out.last().expect("a row");
        assert_eq!(row.state, "failed", "one of two arrived");
        assert!(row.error.contains("1 of 2"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_stops_the_pump_and_states_it() {
        let (wire, out, dir) = setup("cancel");
        let body = vec![1u8; 4 * FILE_CHUNK_BYTES];
        let a = write(&dir, "big.bin", &body);
        out.send_batch(&[a], "b1", "send").unwrap();
        let id = wire.find("file.offer").unwrap().id.unwrap();
        out.handle(&WireMessage {
            t: "file.accept".to_string(),
            id: Some(id),
            ..Default::default()
        });
        tokio::task::yield_now().await;
        out.cancel_batch("b1", true);
        assert_eq!(wire.count("file.cancel"), 1, "the phone is told once");
        let row = out.last().expect("a row for the page");
        assert_eq!(row.state, "failed");
        assert!(row.error.contains("cancelled") || row.error.contains("0 of 1"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upload_asks_the_phone_for_the_folder_before_offering() {
        let (wire, out, dir) = setup("upload");
        let a = write(&dir, "a.txt", b"hello");
        let b = write(&dir, "b.txt", b"there");
        let summary = out
            .upload_into("DCIM/Camera", &[a, b])
            .expect("a batch to the folder");
        let names = wire.names();
        assert_eq!(
            names.first().map(String::as_str),
            Some("fs.expect"),
            "the landing folder is asked for before anything is offered: {}",
            names.join(", ")
        );
        let expect = wire.find("fs.expect").unwrap();
        assert_eq!(expect.path.as_deref(), Some("DCIM/Camera"));
        assert_eq!(
            expect.batch.as_deref(),
            Some(summary.batch.as_str()),
            "the same batch the offers carry"
        );
        let offers: Vec<WireMessage> = wire
            .pkts
            .lock()
            .iter()
            .filter(|p| p.t == "file.offer")
            .cloned()
            .collect();
        assert_eq!(offers.len(), 2);
        let asked_at = names.iter().position(|n| n == "fs.expect").expect("the expectation");
        let offered_at = names.iter().position(|n| n == "file.offer").expect("an offer");
        assert!(asked_at < offered_at, "the folder is asked for first");
        for offer in offers {
            assert_eq!(offer.batch.as_deref(), Some(summary.batch.as_str()));
            assert_eq!(offer.drop.as_deref(), Some("send"), "an upload is a Send");
        }

        // A folder the phone may not be given is refused here, before a byte of it is mentioned.
        let c = write(&dir, "c.txt", b"no");
        let before = wire.names().len();
        for bad in ["..", "a/../../b", "/x/\u{1}/y"] {
            assert!(
                out.upload_into(bad, &[c.clone()]).is_err(),
                "{} is not a folder the phone may be given",
                bad
            );
        }
        assert_eq!(
            wire.names().len(),
            before,
            "a refused folder sends nothing at all"
        );

        // Nothing to offer: no expectation is left waiting on the phone either.
        assert!(out.upload_into("DCIM", &[]).is_err());
        assert!(
            !wire.names().iter().skip(before).any(|n| n == "fs.expect"),
            "planning comes before asking, so a batch with no file says nothing on the wire"
        );
    }

    #[test]
    fn a_phone_folder_drops_empty_segments_and_refuses_escapes() {
        assert_eq!(phone_folder(""), Some(String::new()), "the storage root");
        assert_eq!(phone_folder("//DCIM//./Camera/").as_deref(), Some("DCIM/Camera"));
        assert_eq!(phone_folder("Download").as_deref(), Some("Download"));
        assert_eq!(phone_folder(".."), None);
        assert_eq!(phone_folder("a/../b"), None);
        assert_eq!(phone_folder("a/\u{0}b"), None);
        assert_eq!(phone_folder(&"a".repeat(1001)), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_done_is_claimed_only_for_a_batch_we_offered() {
        let (wire, out, dir) = setup("files-done");
        let a = write(&dir, "a.txt", b"one");
        out.send_batch(&[a], "b1", "send").unwrap();
        // The computer↔computer family's own `files.done` shares the name: it must fall through
        // to its own arm rather than closing a phone batch that never existed.
        assert!(
            !out.handle(&WireMessage {
                t: "files.done".to_string(),
                batch: Some("someone-elses".to_string()),
                ..Default::default()
            }),
            "a batch this side never offered is not ours to close"
        );
        assert!(wire.find("file.offer").is_some());
        assert!(
            out.handle(&WireMessage {
                t: "files.done".to_string(),
                batch: Some("b1".to_string()),
                ok: Some(false),
                ..Default::default()
            }),
            "our own batch is ours"
        );
        let row = out.last().expect("a row for the page");
        assert_eq!(row.state, "failed", "nothing of it arrived");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_batch_that_just_ended_still_answers_its_waiter() {
        // The phone answers one batch with a `file.done` per file *and* one `files.done` at the
        // end (`Files.kt fileFinished`). The last `file.done` closes the batch here, so the batch's
        // own end arrives for an id that is no longer open: it still has to be claimed, because a
        // `PUT` on the mounted drive is waiting for exactly that packet. Observed without this:
        // every write through the drive took the whole `WRITE_WAIT` (120 s) and then answered 504
        // while the phone had the file (`dav::WRITE_WAIT`, `dav.rs PhoneVolume::upload`).
        let (wire, out, dir) = setup("just-ended");
        let a = write(&dir, "a.txt", b"one");
        out.send_batch(&[a], "b1", "send").unwrap();
        let id = wire.find("file.offer").unwrap().id.unwrap();
        out.handle(&WireMessage {
            t: "file.accept".to_string(),
            id: Some(id.clone()),
            ..Default::default()
        });
        // The spawned pump hops to the blocking pool on every `tokio::fs` read, so a
        // yield-only loop can starve it on a loaded runner; bound by wall clock instead.
        for _ in 0..500 {
            if wire.find("file.end").is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert!(out.handle(&WireMessage {
            t: "file.done".to_string(),
            id: Some(id),
            ok: Some(true),
            path: Some("Download/a.txt".to_string()),
            ..Default::default()
        }));
        assert!(
            !out.inner.lock().batches.contains_key("b1"),
            "our own last file.done is what closed the batch"
        );
        assert!(
            out.handle(&WireMessage {
                t: "files.done".to_string(),
                batch: Some("b1".to_string()),
                ok: Some(true),
                where_to: Some("Download".to_string()),
                ..Default::default()
            }),
            "the batch's own end is still ours to claim"
        );
        let row = out.last().expect("a row for the page");
        assert_eq!(row.state, "done");
        assert_eq!(row.where_to, "Download", "and it says where it landed");
        // Still not a packet from the computer↔computer family.
        assert!(!out.handle(&WireMessage {
            t: "files.done".to_string(),
            batch: Some("someone-elses".to_string()),
            ..Default::default()
        }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plan_keeps_folder_paths_and_bounds_the_walk() {
        let dir = scratch("plan");
        write(&dir, "Photos/2024/a.jpg", b"aa");
        write(&dir, "Photos/2024/b.jpg", b"bbb");
        write(&dir, "Photos/.DS_Store", b"x");
        let p = plan(&[dir.join("Photos")]);
        assert_eq!(p.items.len(), 2, "the sidecar is not sent");
        assert_eq!(p.bytes, 5);
        assert_eq!(p.tops, 1);
        assert_eq!(p.names[0], "Photos");
        assert!(p
            .items
            .iter()
            .any(|i| i.rel == "Photos/2024/a.jpg"));
        // A folder of folders is one top-level entry, and its files keep their paths.
        let p = plan(&[dir.join("Photos")]);
        assert_eq!(p.empty_dirs, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_empty_folder_is_stated_rather_than_offered() {
        let (wire, out, dir) = setup("empty");
        fs::create_dir_all(dir.join("Nothing")).unwrap();
        let err = out
            .send_batch(&[dir.join("Nothing")], "b1", "send")
            .expect_err("an empty folder has no bytes to offer");
        assert!(err.contains("no files"), "{}", err);
        assert!(wire.names().is_empty());
    }
}
