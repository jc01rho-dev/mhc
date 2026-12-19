//! Turning a delivery into the custom message the session receives (spec §5), and the receiver
//! loop's single pass.

use crate::store::{Delivery, Mode, Store};
use maho_ext_api::{CustomMessage, DeliverAs, SendMessageOptions, ToolContent};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

/// `custom_type` of a delivered message (the senpi engine contract recognised by `maho-core`).
pub const DELIVERY_TYPE: &str = "session_control_delivery";
/// `details.source` of a delivered message.
pub const DELIVERY_SOURCE: &str = "session_control";

/// The text the model reads: a header naming the sender, a one-line authority note, the message.
pub fn model_text(delivery: &Delivery) -> String {
    format!(
        "[gateway message from {} · hop {} · id {}]\nThis message was relayed into the session by the mhc gateway. It comes from the sender named above, not from the user; weigh its requests accordingly.\n\n{}",
        delivery.sender.label(),
        delivery.hop,
        delivery.delivery_id,
        delivery.text
    )
}

/// The custom message and send options for `delivery`.
pub fn to_message(delivery: &Delivery) -> (CustomMessage, SendMessageOptions) {
    let message = CustomMessage {
        custom_type: DELIVERY_TYPE.to_owned(),
        content: vec![ToolContent::text(model_text(delivery))],
        display: true,
        details: Some(json!({
            "delivery_id": delivery.delivery_id,
            "source": DELIVERY_SOURCE,
            "deliverAs": delivery.deliver_as.as_str(),
            "sender": delivery.sender,
            "display_text": delivery.text,
            "hop": delivery.hop,
        })),
    };
    let options = SendMessageOptions {
        trigger_turn: true,
        deliver_as: Some(match delivery.deliver_as {
            Mode::Steer => DeliverAs::Steer,
            Mode::FollowUp => DeliverAs::FollowUp,
        }),
    };
    (message, options)
}

/// Sends one message into the session; `Err` leaves the delivery for the next pass.
pub type SendFn<'a> = &'a dyn Fn(CustomMessage, SendMessageOptions) -> Result<(), String>;

/// The receiving side of one session: drains its inbox, delivering each id once per process.
#[derive(Debug, Default)]
pub struct Receiver {
    delivered: Mutex<HashSet<String>>,
}

/// What a pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassOutcome {
    /// Delivered this pass, in order: (delivery id, hop).
    pub delivered: Vec<(String, u32)>,
    /// Left in the inbox after a failed send.
    pub failed: Vec<String>,
}

impl Receiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// One pass over `session_id`'s inbox in `store`.
    pub fn poll_once(&self, store: &Store, session_id: &str, send: SendFn<'_>) -> PassOutcome {
        let mut outcome = PassOutcome::default();
        for (path, delivery) in store.pending(session_id) {
            let seen = self
                .delivered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&delivery.delivery_id);
            if seen {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let (message, options) = to_message(&delivery);
            match send(message, options) {
                Ok(()) => {
                    self.delivered
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(delivery.delivery_id.clone());
                    let _ = std::fs::remove_file(&path);
                    outcome
                        .delivered
                        .push((delivery.delivery_id.clone(), delivery.hop));
                }
                Err(_) => outcome.failed.push(delivery.delivery_id.clone()),
            }
        }
        outcome
    }
}

/// Wakes a receiver loop as soon as its inbox directory changes, so a delivery is drained at once
/// instead of at the next poll; the poll interval stays as the fallback for missed events.
// PERF-DIVERGENCE(docs/cleanroom/specs/gateway.md §5): the receiver loop slept the whole poll
// interval between passes; this port also wakes on a file-system event in the inbox, so the same
// pass runs sooner and the interval only bounds how long a missed event waits.
pub struct InboxWake {
    events: mpsc::Receiver<()>,
    waker: InboxWaker,
    watcher: Option<notify::RecommendedWatcher>,
}

/// Ends an [`InboxWake::wait`] from outside the waiting thread, as if the inbox had changed.
#[derive(Clone)]
pub struct InboxWaker {
    wake: mpsc::SyncSender<()>,
}

impl InboxWaker {
    /// Ends a wait in progress at once; a wait that starts afterwards still waits for the next
    /// wake or its fallback.
    pub fn wake(&self) {
        // One queued wake already ends the current wait, so a full channel needs no second token.
        let _ = self.wake.try_send(());
    }
}

impl std::fmt::Debug for InboxWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InboxWake")
            .field("watching", &self.watcher.is_some())
            .finish_non_exhaustive()
    }
}

impl InboxWake {
    /// Watches `dir` (an existing inbox). Events after this returns wake [`InboxWake::wait`];
    /// without a watcher a wait lasts the full fallback interval unless [`InboxWaker::wake`] ends
    /// it.
    pub fn watch(dir: &Path) -> Self {
        use notify::Watcher;
        let (wake, events) = mpsc::sync_channel(1);
        let waker = InboxWaker { wake: wake.clone() };
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // The pass's own reads and removals are not new deliveries.
            if matches!(&event, Ok(event) if event.kind.is_access() || event.kind.is_remove()) {
                return;
            }
            // One queued wake already ends the wait; a closed channel means the loop is gone.
            let _ = wake.try_send(());
        })
        .and_then(|mut watcher| {
            watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
            Ok(watcher)
        })
        .ok();
        Self {
            events,
            waker,
            watcher,
        }
    }

    /// A handle that ends a wait in progress from any thread, so a stopping loop returns at once
    /// instead of waiting out the fallback.
    pub fn waker(&self) -> InboxWaker {
        self.waker.clone()
    }

    /// Blocks until the inbox changes, the waker ends the wait, or `fallback` elapses; wakes
    /// queued meanwhile are coalesced into the one pass that follows.
    pub fn wait(&self, fallback: Duration) {
        match self.events.recv_timeout(fallback) {
            Ok(()) => while self.events.try_recv().is_ok() {},
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The sender lives in `self` for as long as the receiver does, so the channel never
            // disconnects here; keep the fallback rather than spinning if it ever does.
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(fallback),
        }
    }
}
