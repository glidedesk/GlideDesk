// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// One answer to one question, for the Rust side of the phone's hub.
//
// The webview correlates `fs.list`/`fs.done` itself, in JavaScript, by remembering which folder or
// `ref` it last asked about (`ui/shared/ui-pfiles.js`). A WebDAV server cannot: a file manager's
// PROPFIND arrives as a socket request and needs an answer to *that* request, not a packet the page
// happens to see. This is the small in-process broker between them
// (`../specs/003-mount-without-adb/plan.md` § broker, `data-model.md` § Hub request).
//
// Three properties, each with a test:
//   * an answer reaches its waiter, exactly once (`an_answer_reaches_its_waiter`);
//   * two callers asking the same thing cost one round trip, and one answer feeds both
//     (`two_lists_of_one_folder_share_one_packet`);
//   * an answer nobody is waiting for is not kept, so it cannot satisfy a later ask, and the
//     packet still reaches the page (`an_answer_nobody_waits_for_is_not_consumed`);
//   * a phone that went away fails the request instead of hanging the file manager
//     (`a_timeout_says_the_phone_did_not_answer`).
use std::collections::HashMap;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::network::WireMessage;

/// How long one hub question waits for the phone's answer.
///
/// A file manager redraws slowly and badly: Finder shows a spinner and a stalled mount hangs every
/// window that points at it. Eight seconds is long enough for a folder listing over Wi-Fi and short
/// enough that a vanished phone fails the one request instead of the volume.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(8);

/// What will answer a question — the key the answer is matched on.
///
/// Each variant is the one field the phone echoes back for that call (`../docs/protocol.md`):
/// `fs.do` echoes `ref`, `fs.list` echoes `path`, and a batch's end names its `batch`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    /// `fs.do`'s answer (`fs.done`), which echoes the `ref` the request carried.
    Ref(String),
    /// `fs.list`'s answer, which echoes the folder it listed.
    ///
    /// The answer does not say whether hidden files were honoured, so the folder *is* the whole
    /// key: every listing this broker sends asks with `hidden: true` and filters nothing out.
    List(String),
    /// A batch's own end (`files.done`), which names the `batch` it is about.
    Batch(String),
}

/// The key a packet answers, or `None` when it answers nothing this broker asked.
///
/// Pure on purpose: the dispatcher decides what to forward with the same function the waiter used,
/// so a type can never be waited for here and matched there.
pub fn key_of(pkt: &WireMessage) -> Option<Key> {
    match pkt.t.as_str() {
        "fs.list" => Some(Key::List(pkt.path.clone().unwrap_or_default())),
        // An expectation's `fs.done` carries only `ok`/`error`/`path` (`FsBrowse.kt:109`): the
        // batch's real end is its `files.done`, which is why that is keyed by batch above.
        "fs.done" => pkt.ref_.clone().map(Key::Ref),
        "files.done" => pkt.batch.clone().map(Key::Batch),
        _ => None,
    }
}

/// The waiters for one key. Removed on the first answer: one question, one answer.
type Waiters = Vec<oneshot::Sender<Value>>;

#[derive(Default)]
pub struct HubBroker {
    pending: Mutex<HashMap<Key, Waiters>>,
}

impl HubBroker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask, send the request, and wait for its answer — or for the phone to not answer.
    ///
    /// `send` is called only by the first caller for a key: a second PROPFIND of a folder that is
    /// already being listed joins that round trip instead of starting another
    /// (`two_lists_of_one_folder_share_one_packet`). `what` names the question in the failure, so a
    /// timeout says which listing the phone never answered.
    pub async fn ask<F>(&self, key: Key, what: &str, send: F) -> Result<Value, String>
    where
        F: FnOnce(),
    {
        self.ask_with(key, what, send, ASK_TIMEOUT).await
    }

    /// `ask` with the wait stated, so a test does not take eight seconds to prove a timeout.
    pub async fn ask_with<F>(
        &self,
        key: Key,
        what: &str,
        send: F,
        wait: Duration,
    ) -> Result<Value, String>
    where
        F: FnOnce(),
    {
        let (rx, first) = self.join(&key);
        if first {
            // Outside the lock: sending a packet goes through the session, and it must not be able
            // to wait on this map.
            send();
        }
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(format!("The phone did not answer {}", what)),
            Err(_) => {
                // The waiter is gone; without this the entry would hold a dead sender until the
                // next answer for a key that may never come again.
                self.forget_unwatched(&key);
                Err(format!(
                    "The phone did not answer {} within {}",
                    what,
                    seconds_label(wait)
                ))
            }
        }
    }

    /// Complete every waiter for the key this packet answers. Returns the key when somebody was
    /// waiting, `None` otherwise — a packet that answers nobody is the page's to see, not ours to
    /// consume (`an_answer_nobody_waits_for_is_not_consumed`).
    pub fn deliver(&self, pkt: &WireMessage) -> Option<Key> {
        let key = key_of(pkt)?;
        let waiters = self.pending.lock().remove(&key);
        let value = serde_json::to_value(pkt).ok()?;
        let Some(waiters) = waiters else {
            return None;
        };
        let mut someone = false;
        for tx in waiters {
            // A closed receiver is one that timed out: not a failure of the answer.
            someone |= tx.send(value.clone()).is_ok();
        }
        someone.then_some(key)
    }

    /// Register a waiter, saying whether this caller is the one that must send the request.
    ///
    /// Public to the crate for the one caller that must know its request never went out: a `PUT`
    /// whose plan is not a file has to fail at once, not wait out the phone's silence
    /// (`phone/dav.rs` `PhoneVolume::upload`).
    pub(crate) fn join(&self, key: &Key) -> (oneshot::Receiver<Value>, bool) {
        let mut pending = self.pending.lock();
        let (tx, rx) = oneshot::channel();
        match pending.get_mut(key) {
            Some(waiters) => {
                waiters.push(tx);
                (rx, false)
            }
            None => {
                pending.insert(key.clone(), vec![tx]);
                (rx, true)
            }
        }
    }

    /// Drop the waiters nobody is watching for `key`, after this caller stopped waiting.
    pub(crate) fn forget_unwatched(&self, key: &Key) {
        let mut pending = self.pending.lock();
        if let Some(waiters) = pending.get_mut(key) {
            waiters.retain(|tx| !tx.is_closed());
            if waiters.is_empty() {
                pending.remove(key);
            }
        }
    }

    /// How many callers are waiting for `key` (`#[cfg(test)]`: the single-flight test has to know
    /// that both tasks really joined before the answer arrives).
    #[cfg(test)]
    fn waiting(&self, key: &Key) -> usize {
        self.pending.lock().get(key).map(|w| w.len()).unwrap_or(0)
    }
}

/// `8 s`, `750 ms`: the same wait the caller asked for, in the unit a person reads.
fn seconds_label(wait: Duration) -> String {
    if wait.subsec_millis() == 0 {
        format!("{} s", wait.as_secs())
    } else {
        format!("{} ms", wait.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn list(path: &str) -> WireMessage {
        WireMessage {
            t: "fs.list".to_string(),
            path: Some(path.to_string()),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_answer_reaches_its_waiter() {
        let broker = Arc::new(HubBroker::new());
        let asker = {
            let broker = broker.clone();
            tokio::spawn(async move {
                broker
                    .ask_with(Key::List("DCIM".to_string()), "the folders", || {}, Duration::from_secs(5))
                    .await
            })
        };
        while broker.waiting(&Key::List("DCIM".to_string())) == 0 {
            tokio::task::yield_now().await;
        }
        // The answer as it arrives from the phone: a listing carrying the folder it is about.
        let mut answer = list("DCIM");
        answer.items = Some(serde_json::json!([{ "name": "Camera", "dir": true }]));
        let matched = broker.deliver(&answer);
        assert_eq!(
            matched,
            Some(Key::List("DCIM".to_string())),
            "the answer is matched on the folder it names"
        );
        let value = asker.await.expect("the asker ran").expect("an answer");
        assert_eq!(value["path"], "DCIM");
        assert_eq!(value["items"][0]["name"], "Camera");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn two_lists_of_one_folder_share_one_packet() {
        let broker = Arc::new(HubBroker::new());
        let sends = Arc::new(AtomicUsize::new(0));
        let (w, s) = (broker.clone(), sends.clone());
        let a = tokio::spawn(async move {
            w.ask_with(Key::List("DCIM".to_string()), "the folders", move || {
                s.fetch_add(1, Ordering::SeqCst);
            }, Duration::from_secs(5))
            .await
        });
        let (w, s) = (broker.clone(), sends.clone());
        let b = tokio::spawn(async move {
            w.ask_with(Key::List("DCIM".to_string()), "the folders", move || {
                s.fetch_add(1, Ordering::SeqCst);
            }, Duration::from_secs(5))
            .await
        });
        while broker.waiting(&Key::List("DCIM".to_string())) < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(sends.load(Ordering::SeqCst), 1, "one round trip for two askers");
        broker.deliver(&list("DCIM"));
        let (ra, rb) = tokio::join!(a, b);
        assert_eq!(ra.expect("a ran").expect("a answered")["path"], "DCIM");
        assert_eq!(rb.expect("b ran").expect("b answered")["path"], "DCIM");
        assert_eq!(sends.load(Ordering::SeqCst), 1, "the second ask sent nothing");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_answer_nobody_waits_for_is_not_consumed() {
        let broker = HubBroker::new();
        // Nothing asked: the packet is not ours, so the dispatcher still forwards it to the page.
        assert_eq!(broker.deliver(&list("Download")), None);
        // And nothing was kept: a later ask still has to send and still has to wait for its own
        // answer, rather than being handed the earlier one.
        let mut sent = false;
        let err = broker
            .ask_with(
                Key::List("Download".to_string()),
                "the folders",
                || sent = true,
                Duration::from_millis(20),
            )
            .await
            .expect_err("no answer was kept");
        assert!(sent, "the asker really sent its request");
        assert!(err.contains("did not answer"), "{}", err);
        // `fs.done` without a `ref` answers no key: an expectation's end is its `files.done`.
        let mut done = WireMessage {
            t: "fs.done".to_string(),
            path: Some("DCIM".to_string()),
            ok: Some(true),
            ..Default::default()
        };
        assert_eq!(broker.deliver(&done), None);
        done.ref_ = Some("fs7".to_string());
        assert_eq!(
            key_of(&done),
            Some(Key::Ref("fs7".to_string())),
            "a `fs.do` answer is matched on its ref"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_timeout_says_the_phone_did_not_answer() {
        let broker = HubBroker::new();
        let err = broker
            .ask_with(
                Key::Batch("b1".to_string()),
                "the batch",
                || {},
                Duration::from_millis(20),
            )
            .await
            .expect_err("the phone said nothing");
        assert!(err.contains("did not answer the batch"), "{}", err);
        assert!(err.contains("20 ms"), "the wait is stated in the unit asked for: {}", err);
        assert_eq!(
            broker.waiting(&Key::Batch("b1".to_string())),
            0,
            "a timed-out waiter is not left behind"
        );
        // Designed so a late answer cannot be mistaken for a live one.
        assert_eq!(
            broker.deliver(&WireMessage {
                t: "files.done".to_string(),
                batch: Some("b1".to_string()),
                ..Default::default()
            }),
            None
        );
    }
}
