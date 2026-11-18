// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// What the phone transfer pipelines need from the session, and what they tell the pages.
//
// Kept apart from `filein`/`fileout` so a test can drive either pipeline through a recorder and so
// the two pipelines cannot grow a second copy of the same row or the same trait.
use std::sync::Arc;

use serde::Serialize;

use crate::network::WireMessage;

/// What a pipeline needs from the session. Production is `NetworkManager`; tests record packets.
pub trait PhoneWire: Send + Sync {
    fn send(&self, pkt: WireMessage);
    /// Bytes the session has queued but not written: the send pipeline waits above the high-water
    /// mark instead of building a queue the input events sit behind (`mac/filesend.js:25`).
    fn queued_bytes(&self) -> u64 {
        0
    }
    /// Whether a phone is on the session.
    ///
    /// The pipelines do not need it — a send with no phone is dropped with a warning — but the
    /// mounted drive does: it answers `503` rather than waiting ten seconds on nobody
    /// (`phone/dav.rs`).
    fn has_phone(&self) -> bool {
        true
    }
}

/// Called after a pipeline changed something a page shows. The pipelines never touch the app's
/// state themselves: one writer, and it is the state builder.
pub type Changed = Arc<dyn Fn() + Send + Sync>;

/// One batch as a page shows it. `peer` names the side it is with, so the Files page and the Phone
/// files page render one row without guessing which transfer it belongs to.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TransferRow {
    pub batch: String,
    /// When the batch began (millis), so the pages can tell the newest transfer from an old one.
    pub at: u64,
    pub kind: String,
    pub name: String,
    pub files: u32,
    pub done: u32,
    pub bytes: u64,
    pub got: u64,
    pub state: String,
    pub error: String,
    pub peer: String,
    /// Where it landed, as the receiving side stated it (`file.done`'s `path`), or the folder it
    /// was received into. Empty until the batch is over.
    pub where_to: String,
}

impl TransferRow {
    pub fn phone(batch: &str, kind: &str, name: &str, files: u32) -> Self {
        Self {
            at: crate::mesh::session::now_ms(),
            batch: batch.to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            files,
            done: 0,
            bytes: 0,
            got: 0,
            state: "transferring".to_string(),
            error: String::new(),
            peer: "phone".to_string(),
            where_to: String::new(),
        }
    }
}
