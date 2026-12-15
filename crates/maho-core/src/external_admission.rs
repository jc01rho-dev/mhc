//! Atomic external admissions and input-preparation holds.
use crate::extensions::session_control_types::{
    SESSION_CONTROL_DELIVERY_TYPE, is_session_control_delivery_details,
};
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
#[derive(Default)]
struct InputState {
    next: u64,
    holds: IndexMap<u64, bool>,
    listeners: Vec<Arc<dyn Fn() + Send + Sync>>,
}
/// senpi `onEmitted` listener: told the delivery id whose transcript entry was just written.
pub type EmittedListener = Arc<dyn Fn(&str) + Send + Sync>;
#[derive(Clone, Default)]
pub struct ExternalAdmission {
    input: Arc<Mutex<InputState>>,
    ledger: Arc<Mutex<AdmissionLedger>>,
    emitted_listeners: Arc<Mutex<Vec<(u64, EmittedListener)>>>,
    next_emitted_listener: Arc<std::sync::atomic::AtomicU64>,
}
/// Removes an `on_emitted` listener when dropped.
pub struct EmittedSubscription {
    listeners: std::sync::Weak<Mutex<Vec<(u64, EmittedListener)>>>,
    id: u64,
}
impl Drop for EmittedSubscription {
    fn drop(&mut self) {
        if let Some(listeners) = self.listeners.upgrade() {
            listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(id, _)| *id != self.id);
        }
    }
}
/// A durable-custody reservation (senpi `PendingLane` function): held while the restored delivery is still owned.
pub type RestoredOwnership = Arc<dyn Fn() -> bool + Send + Sync>;
/// Outcome of `reserve_admission` (senpi#6074).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveOutcome {
    /// Reserved under this caller's ownership predicate; the caller owns the placeholder.
    Reserved,
    /// The id is already pending/restored/emitted, or the ledger is closed: the existing
    /// admission path decides (already-admitted / closed), not an ownership refusal.
    DuplicateOrClosed,
    /// The ownership predicate refused: the session no longer owns its file.
    OwnershipRefused,
}

#[derive(Default)]
struct AdmissionLedger {
    epochs: crate::turn_epochs::TurnEpochs,
    pending: IndexMap<String, String>,
    /// Restored queued deliveries custody will replay, reserved before recovery or gateway admission (senpi#11209).
    restored: IndexMap<String, RestoredOwnership>,
    emitted: IndexSet<String>,
    failed: IndexMap<String, String>,
    file_takes_writes: Option<bool>,
    closed: Option<String>,
    /// What each admitted delivery's sender was told, by ledger id; an entry answers only while the engine holds
    /// the delivery (senpi `noteDeliveryAdmitted`, senpi#7490).
    notes: IndexMap<String, DeliveryNote>,
}
/// The first answer an admitted delivery got (senpi `DeliveryAdmission`, senpi#7490): what a prompt that reuses its
/// id is told, and the digest it is compared by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryNote {
    /// [`message_digest`] of the delivery's text.
    pub digest: String,
    /// The delivery started or joined a turn; otherwise it waits.
    pub started: bool,
}
pub struct InputHold {
    state: Arc<Mutex<InputState>>,
    id: u64,
    parents: Vec<u64>,
}
impl InputHold {
    pub fn accepted(&self) {
        self.finish(true);
    }
    pub fn end(&self) {
        self.finish(false);
    }
    fn finish(&self, accepted: bool) {
        let listeners = {
            let mut s = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut changed = s.holds.shift_remove(&self.id).is_some();
            if accepted {
                for p in &self.parents {
                    changed |= s.holds.shift_remove(p).is_some();
                }
            }
            if changed && s.holds.is_empty() {
                s.listeners.clone()
            } else {
                vec![]
            }
        };
        for l in listeners {
            l();
        }
    }
}
impl Drop for InputHold {
    fn drop(&mut self) {
        self.end();
    }
}
impl AdmissionLedger {
    /// The engine's live set (senpi `holdsDelivery`): admitted and not settled, or written.
    fn holds_live(&self, id: &str) -> bool {
        self.pending.contains_key(id) || self.emitted.contains(id)
    }
    fn holds(&self, id: &str) -> bool {
        self.pending.contains_key(id)
            || self.restored.contains_key(id)
            || self.emitted.contains(id)
            || self.failed.contains_key(id)
    }
    /// Takes `id` for `lane`: a delivery admitted or reserved under it is the engine's to hold from here. A note its
    /// predecessor left goes in the same step, so no reader sees the predecessor's digest and start state while the id
    /// is held (senpi#7490).
    fn claim(&mut self, id: &str, lane: &str) {
        self.pending.insert(id.into(), lane.into());
        self.notes.shift_remove(id);
    }
}
impl ExternalAdmission {
    /// Releases restored reservations no longer owned. The ownership closures read custody (session manager,
    /// work obligations), so they run after the ledger lock is released, never under it.
    fn release_restored(&self) {
        let restored: Vec<(String, RestoredOwnership)> = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .restored
            .iter()
            .map(|(id, owned)| (id.clone(), owned.clone()))
            .collect();
        let released: Vec<String> = restored
            .into_iter()
            .filter(|(_, owned)| !owned())
            .map(|(id, _)| id)
            .collect();
        if released.is_empty() {
            return;
        }
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in &released {
            l.restored.shift_remove(id);
        }
    }
    /// senpi `restoreQueued`: durable custody will replay this delivery; reserve its id before asynchronous recovery
    /// or gateway admission. Recovery chooses the payload's queue lane; this only tracks durable ownership.
    pub fn restore_queued(&self, delivery_id: &str, is_owned: RestoredOwnership) {
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if l.holds(delivery_id) {
            return;
        }
        l.restored.insert(delivery_id.to_owned(), is_owned);
    }
    pub fn has_input_work(&self) -> bool {
        !self
            .input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holds
            .is_empty()
    }
    pub fn begin_input(&self, command: bool, submitted_by_command: bool) -> InputHold {
        let mut s = self
            .input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let parents = if submitted_by_command {
            s.holds
                .iter()
                .filter_map(|(id, c)| c.then_some(*id))
                .collect()
        } else {
            vec![]
        };
        s.next += 1;
        let id = s.next;
        s.holds.insert(id, command);
        InputHold {
            state: self.input.clone(),
            id,
            parents,
        }
    }
    pub fn on_inputs_settled(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .listeners
            .push(listener);
    }
    pub fn begin_turn(&self) {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epochs
            .begin();
    }
    pub fn turn_epoch(&self) -> u64 {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epochs
            .current()
    }
    /// senpi `reserveTurnsThrough`: a gateway promised turn numbers up to `epoch` to queued
    /// follow-ups, so every other run skips them (omo#15871).
    pub fn reserve_turns_through(&self, epoch: u64) {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epochs
            .reserve_through(epoch);
    }
    /// senpi `restoreTurnEpoch`: the session issued turn numbers up to `epoch` before this engine
    /// started, so none of them is issued again.
    pub fn restore_turn_epoch(&self, epoch: u64) {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epochs
            .restore(epoch);
    }
    pub fn close(&self, reason: String) {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed
            .get_or_insert(reason);
    }
    pub fn reopen(&self) {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = None;
    }
    pub fn gate(&self, editor: &Value) -> Value {
        let held = self.has_input_work();
        let mut g = json!({"can_admit":!held&&editor.get("hold_reason").is_none(),"editor_revision":editor.get("revision").cloned().unwrap_or(json!(0)),"turn_epoch":self.turn_epoch()});
        if held {
            g["hold_reason"] = json!("draft");
        } else if let Some(reason) = editor.get("hold_reason") {
            g["hold_reason"] = reason.clone();
        }
        g
    }
    pub fn admit(
        &self,
        input: &Value,
        editor: &Value,
        busy: bool,
        deliver: impl FnOnce(Value, &str) -> Result<(), String>,
    ) -> Result<Value, String> {
        self.admit_with_holds(input, editor, busy, &[], None, deliver)
    }

    /// A delivery admitted here is noted (senpi#7490), so a prompt that reuses its id while the engine still holds it
    /// is answered as that delivery by the RPC client-admission ledger (`delivery_note`). The reverse direction - a
    /// delivery admitted under a prompt's id - is not decided here: the RPC `admit_external_message` command that
    /// upstream does it in has no counterpart in this port.
    pub fn admit_with_holds(
        &self,
        input: &Value,
        editor: &Value,
        busy: bool,
        held_by: &[String],
        accept: Option<&(dyn Fn() -> bool + Send + Sync)>,
        deliver: impl FnOnce(Value, &str) -> Result<(), String>,
    ) -> Result<Value, String> {
        let gate = self.gate(editor);
        self.release_restored();
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reason) = &l.closed {
            return Err(reason.clone());
        }
        let id = input["delivery_id"].as_str().ok_or("missing delivery id")?;
        let current = l.epochs.current();
        let result = |kind: &str, epoch: u64| json!({"kind":kind,"turn_epoch":epoch});
        // A placeholder lane is this caller's own atomic reservation (see
        // `reserve_admission`). Re-evaluate the ownership predicate NOW, under this same
        // ledger lock and immediately before inserting the real lane: a seal that landed
        // between reservation and insertion refuses here, and the placeholder is dropped
        // so nothing is appended (senpi#6074).
        if l.pending.get(id).is_some_and(|lane| lane.is_empty()) {
            // Only the reservation owner (`accept` present) may replace its placeholder.
            // A duplicate caller that fell back with `accept=None` must not deliver the
            // first caller's payload unchecked (senpi#6074 hijack window): it is an
            // in-progress duplicate.
            let Some(accept) = accept else {
                return Ok(result("already_admitted", current));
            };
            if !accept() {
                l.pending.shift_remove(id);
                return Err(crate::agent_session::AgentSession::CODE_OWNERSHIP_REFUSED.to_owned());
            }
        } else if l.holds(id) {
            return Ok(result("already_admitted", current));
        }
        if gate["can_admit"] != true {
            return Ok(result("held_draft", current));
        }
        // A notice names no turn: refused before any epoch comparison, or a stale `expected_turn_id` would answer
        // `turn_conflict` instead of the refusal.
        if input["deliverAs"] == "notice"
            && (input.get("expected_turn_id").is_some() || input.get("whenIdle").is_some())
        {
            return Err(
                "a \"notice\" never starts or joins a turn: omit expected_turn_id and whenIdle"
                    .to_owned(),
            );
        }
        if input
            .get("expected_turn_id")
            .is_some_and(|e| e.as_u64() != Some(current))
        {
            return Ok(result("turn_conflict", current));
        }
        // A follow-up a gateway reserved a turn number for opens its own run at that number, or nothing
        // happens and it waits with its sender: it never joins, queues into or is held by another run
        // (omo#15871). A number a run already took cannot be promised again, so the gateway reserves a
        // fresh one and retries.
        let reserved = match input.get("start_turn_epoch") {
            None => None,
            Some(value) => {
                let epoch = crate::turn_epochs::turn_epoch_argument("start_turn_epoch", value)?;
                if l.epochs.taken(epoch) {
                    return Ok(result("turn_conflict", current));
                }
                Some(epoch)
            }
        };
        let busy = busy || l.pending.values().any(|p| p == "start");
        // A notice takes no turn (senpi#7964): there is no turn to name, start, join or reserve, so no hold or cap keeps
        // it. It is written into the transcript without a run - at once on an idle session, at the running run's next
        // tool boundary otherwise - and the next turn, whatever starts it, reads it.
        if input["deliverAs"] == "notice" {
            let message = delivery_message(input);
            l.claim(id, "notice");
            let epoch = l.epochs.current();
            drop(l);
            // senpi's `retain` removes the pending lane when custody refuses: a delivery left pending would be
            // answered `already_admitted` forever with nothing to write it (senpi#7964).
            if let Err(error) = deliver(message, "notice") {
                self.ledger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pending
                    .shift_remove(id);
                return Err(error);
            }
            self.note_admitted(id, input, false);
            return Ok(result("queued", epoch));
        }
        if reserved.is_some() && busy {
            // senpi's `busy` answer: nothing was delivered, and the sender sends again once idle. A reserved
            // start on an idle session runs even when the caller said `whenIdle: "queue"`: the reservation
            // is the caller's own promise that a run starts at that number.
            return Ok(result("busy", current));
        }
        if reserved.is_some() && !held_by.is_empty() {
            // A held session answers `busy` for a reserved start rather than joining a held run.
            return Ok(result("busy", current));
        }
        let reserved_start = reserved;
        // Row 75 review: a reserved start runs even when the caller said whenIdle:"queue" - the
        // reservation is the caller's own promise that a run starts at that number, so queueing it
        // would silently drop the number. `start_at` actually ran iff this branch took the reserved
        // start; the rollback below is gated on the same condition.
        let start_reserved = !busy && (reserved.is_some() || input["whenIdle"] != "queue");
        let (kind, lane, pending_lane, held) = if start_reserved {
            if let Some(reserved) = reserved {
                l.epochs.start_at(reserved);
            }
            if held_by.is_empty() {
                ("started", "start", "start", false)
            } else {
                ("held", "start", "followUp", true)
            }
        } else if busy && input["deliverAs"] == "steer" {
            if input.get("expected_turn_id").is_none() {
                return Ok(result("turn_conflict", current));
            }
            ("steered", "steer", "steer", false)
        } else {
            let queued_lane = if busy {
                "followUp"
            } else {
                input["deliverAs"].as_str().unwrap_or("followUp")
            };
            ("queued", queued_lane, queued_lane, false)
        };
        let message = delivery_message(input);
        l.claim(id, pending_lane);
        let epoch = l.epochs.current();
        drop(l);
        // senpi#7890 review: a failed delivery must not leave the reserved number claimed, or the next run
        // would begin at it and every later reservation would conflict. The lane is dropped first, then the
        // start refused on failure.
        if let Err(error) = deliver(message, lane) {
            let mut l = self
                .ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            l.pending.shift_remove(id);
            if start_reserved && reserved_start.is_some() {
                l.epochs.clear_start_at();
            }
            return Err(error);
        }
        self.note_admitted(id, input, matches!(kind, "started" | "steered"));
        if held {
            Ok(json!({"kind": "held", "holds": held_by, "turn_epoch": epoch}))
        } else {
            Ok(result(kind, epoch))
        }
    }
    /// senpi `holdsDelivery` (admission-id-book.ts): the engine still holds the delivery - pending or emitted.
    pub fn holds_delivery(&self, delivery_id: &str) -> bool {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holds_live(delivery_id)
    }
    /// senpi `noteDeliveryAdmitted` (senpi#7490): remember what the sender of `input` was told. The first answer under
    /// a ledger id wins, and a note whose delivery the engine let go unwritten is dropped here, so notes stay bounded
    /// by the delivery ledger itself. A redelivery re-admitted after its predecessor was let go unwritten must not
    /// inherit the stale note: taking the id spent it (`AdmissionLedger::claim`), so the fresh note appends at the
    /// tail. A delivery the engine let go between its hand-over and this call keeps no note at all.
    fn note_admitted(&self, id: &str, input: &Value, started: bool) {
        let mut guard = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ledger = &mut *guard;
        let (pending, emitted) = (&ledger.pending, &ledger.emitted);
        ledger
            .notes
            .retain(|key, _| pending.contains_key(key) || emitted.contains(key));
        // An id that is only an origin prefix has no raw id a prompt could reuse (`delivery_note`).
        if !ledger.holds_live(id) || raw_delivery_id(id).is_empty() {
            return;
        }
        ledger
            .notes
            .entry(id.to_owned())
            .or_insert_with(|| DeliveryNote {
                digest: message_digest(input["text"].as_str().unwrap_or_default(), None),
                started,
            });
    }
    /// senpi `deliveryUnder`, the in-process half (senpi#7490): the note of the delivery admitted under raw id
    /// `raw_id` (any origin prefix stripped), while the engine still holds it. A delivery the engine let go of
    /// unwritten answers nothing, and its redelivery is admitted fresh.
    pub fn delivery_note(&self, raw_id: &str) -> Option<DeliveryNote> {
        if raw_id.is_empty() {
            return None;
        }
        let l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.notes
            .iter()
            .find(|(key, _)| raw_delivery_id(key) == raw_id && l.holds_live(key))
            .map(|(_, note)| note.clone())
    }
    /// Whether a queued (not started) delivery is still held: neither written, handled, nor cleared.
    pub fn holds_queued(&self, delivery_id: &str) -> bool {
        let l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        matches!(
            l.pending.get(delivery_id).map(String::as_str),
            Some("steer" | "followUp")
        )
    }
    /// An `input` handler took a queued delivery (it answered a waiting question, senpi#3786): it never gets its own
    /// transcript entry, so it is settled as emitted now and its sender learns it was delivered.
    pub fn observe_handled(&self, delivery_id: &str) {
        let taken = {
            let mut l = self
                .ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if l.pending.shift_remove(delivery_id).is_some() {
                l.emitted.insert(delivery_id.to_owned());
                true
            } else {
                false
            }
        };
        if taken {
            for (_, listener) in self
                .emitted_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
            {
                listener(delivery_id);
            }
        }
    }
    /// Restores a queued delivery's pending lane after an unhandled offer took it out of the queue (senpi#3786).
    pub fn restore_queued_lane(&self, delivery_id: &str, lane: &str) {
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.pending.insert(delivery_id.to_owned(), lane.to_owned());
    }
    /// Atomically reserve `delivery_id` in the ledger when `accept` approves it (senpi#6074):
    /// the moved-away check and the reservation happen under one ledger lock, so a seal that
    /// lands between the caller's ownership read and this reservation refuses the input
    /// instead of admitting it. `DuplicateOrClosed` delegates to the existing
    /// admission path; `OwnershipRefused` is the moved-away refusal (senpi#6074).
    pub fn reserve_admission(
        &self,
        delivery_id: &str,
        accept: impl FnOnce() -> bool,
    ) -> ReserveOutcome {
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if l.closed.is_some()
            || l.pending.contains_key(delivery_id)
            || l.restored.contains_key(delivery_id)
            || l.emitted.contains(delivery_id)
        {
            return ReserveOutcome::DuplicateOrClosed;
        }
        if !accept() {
            return ReserveOutcome::OwnershipRefused;
        }
        // Lane placeholder: `admit_with_holds` replaces it below with the real lane,
        // re-checking `accept` under the ledger lock first (senpi#6074).
        l.claim(delivery_id, "");
        ReserveOutcome::Reserved
    }

    /// Undo `reserve_admission` when admission did not proceed to delivery.
    pub fn release_reservation(&self, delivery_id: &str) {
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if l.pending
            .get(delivery_id)
            .is_some_and(|lane| lane.is_empty())
        {
            l.pending.shift_remove(delivery_id);
        }
    }

    /// How many deliveries wait to be admitted: the length of `list()`'s `pending` (pending plus restored, after the
    /// same release of restored reservations no longer owned), without building the listing JSON.
    pub fn pending_count(&self) -> usize {
        self.release_restored();
        let l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.pending.len() + l.restored.len()
    }

    pub fn list(&self) -> Value {
        self.release_restored();
        let l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending: Vec<&String> = l.pending.keys().chain(l.restored.keys()).collect();
        let mut r = json!({"pending":pending,"emitted":l.emitted.iter().collect::<Vec<_>>()});
        if !l.failed.is_empty() {
            r["failed"] = json!(
                l.failed
                    .iter()
                    .map(|(id, e)| json!({"delivery_id":id,"error":e}))
                    .collect::<Vec<_>>()
            );
        }
        r
    }
    /// senpi `onEmitted`: an admitted delivery's own transcript entry was written (once per delivery).
    pub fn on_emitted(&self, listener: EmittedListener) -> EmittedSubscription {
        let id = self
            .next_emitted_listener
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.emitted_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, listener));
        EmittedSubscription {
            listeners: Arc::downgrade(&self.emitted_listeners),
            id,
        }
    }
    pub fn observe_persisted(&self, message: &Value) {
        let emitted = {
            let mut l = self
                .ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            l.file_takes_writes = Some(true);
            match delivery_id_of(message) {
                Some(id) if !l.emitted.contains(id) => {
                    l.pending.shift_remove(id);
                    l.restored.shift_remove(id);
                    l.emitted.insert(id.into());
                    Some(id.to_owned())
                }
                _ => None,
            }
        };
        // Listeners run with no ledger lock held, so one may read the ledger (senpi emits after the add).
        if let Some(id) = emitted {
            let listeners: Vec<EmittedListener> = self
                .emitted_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(_, listener)| Arc::clone(listener))
                .collect();
            for listener in listeners {
                listener(&id);
            }
        }
    }
    pub fn observe_refused(&self, message: &Value, error: String) {
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.file_takes_writes = Some(false);
        if let Some(id) = delivery_id_of(message)
            && !l.emitted.contains(id)
        {
            l.pending.shift_remove(id);
            l.restored.shift_remove(id);
            l.notes.shift_remove(id);
            l.failed.insert(id.into(), error);
        }
    }

    pub fn observe_run_settled(&self) {
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if l.file_takes_writes != Some(false) {
            l.failed.clear();
        }
        for lane in l.pending.values_mut() {
            if lane == "start" {
                *lane = "followUp".into();
            }
        }
    }
    /// Cleared carriers are no longer held; custody not yet enqueued for recovery still owns its delivery, and a
    /// notice is in no queue a clear empties: it is still written, so it stays held until then (senpi#7964).
    pub fn drop_queued(&self) {
        self.release_restored();
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.pending
            .retain(|_, lane| lane == "start" || lane == "notice");
    }
}
pub fn delivery_message(input: &Value) -> Value {
    let mut details = json!({"delivery_id":input["delivery_id"],"source":"session_control","deliverAs":input["deliverAs"]});
    for k in ["sender", "display_text"] {
        if let Some(v) = input.get(k) {
            details[k] = v.clone();
        }
    }
    json!({"role":"custom","customType":SESSION_CONTROL_DELIVERY_TYPE,"content":input["text"],"display":true,"details":details,"timestamp":chrono::Utc::now().timestamp_millis()})
}
/// One image of a digested message; fields serialize in declaration order, as upstream destructures
/// `{ type, data, mimeType }`, whatever key order the wire value carried.
#[derive(serde::Serialize)]
struct DigestImage<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a Value>,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    mime_type: Option<&'a Value>,
}
#[derive(serde::Serialize)]
struct DigestPayload<'a> {
    text: &'a str,
    images: Vec<DigestImage<'a>>,
}
/// senpi `messageDigest` (admission-id-book.ts, senpi#7490): sha256 hex of `{"text":..,"images":[..]}`, the digest
/// two admissions under one id are compared by. The field order is the struct's, not the JSON map's.
pub fn message_digest(text: &str, images: Option<&[Value]>) -> String {
    use sha2::{Digest, Sha256};
    let payload = DigestPayload {
        text,
        images: images
            .unwrap_or_default()
            .iter()
            .map(|image| DigestImage {
                kind: image.get("type"),
                data: image.get("data"),
                mime_type: image.get("mimeType"),
            })
            .collect(),
    };
    let json = serde_json::to_string(&payload).unwrap_or_default();
    hex::encode(Sha256::digest(json.as_bytes()))
}

/// senpi `rawDeliveryId` (admission-id-book.ts, senpi#7490): strip an origin prefix from a ledger key.
pub fn raw_delivery_id(ledger_id: &str) -> &str {
    if let Some(rest) = ledger_id.strip_prefix("rpc:local/") {
        return rest;
    }
    if let Some(rest) = ledger_id.strip_prefix("device:")
        && let Some(slash) = rest.find('/')
    {
        return &rest[slash + 1..];
    }
    ledger_id
}

pub fn delivery_id_of(message: &Value) -> Option<&str> {
    (message["role"] == "custom"
        && message["customType"] == SESSION_CONTROL_DELIVERY_TYPE
        && is_session_control_delivery_details(&message["details"]))
    .then(|| message["details"]["delivery_id"].as_str())
    .flatten()
}
/// The ledger lane an admission result's `kind` left a delivery in: a steered one waits in the steer lane, any
/// other queued one in the follow-up lane. `kind` is not a lane name, so it must not reach the ledger as one.
pub fn ledger_lane_for_kind(kind: &str) -> &'static str {
    if kind == "steered" {
        "steer"
    } else {
        "followUp"
    }
}

/// A notice delivery (senpi#7964): written into the transcript without a turn, never run as a turn's input. The
/// message may come back from durable custody on disk, so only its own details decide.
pub fn is_notice_delivery(message: &serde_json::Value) -> bool {
    message["customType"] == SESSION_CONTROL_DELIVERY_TYPE
        && is_session_control_delivery_details(&message["details"])
        && message["details"]["deliverAs"] == "notice"
}

/// As [`is_notice_delivery`] over a carrier's typed parts.
pub fn is_notice_delivery_typed(custom_type: &str, details: Option<&serde_json::Value>) -> bool {
    custom_type == SESSION_CONTROL_DELIVERY_TYPE
        && details.is_some_and(|details| {
            is_session_control_delivery_details(details) && details["deliverAs"] == "notice"
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepted_command_child_releases_parents_once() {
        let a = ExternalAdmission::default();
        let parent = a.begin_input(true, false);
        let child = a.begin_input(false, true);
        assert!(a.has_input_work());
        child.accepted();
        assert!(!a.has_input_work());
        parent.end();
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;

    /// senpi#7890 (omo#15871): a follow-up a gateway reserved a turn number for opens its own run at that
    /// number, a number a run already took is refused as a conflict, and an ordinary run skips the
    /// numbers a gateway reserved.
    #[test]
    fn a_reserved_turn_starts_its_own_run_and_a_taken_number_conflicts() {
        let admission = ExternalAdmission::default();
        let reserved = json!({"delivery_id":"d","text":"hi","start_turn_epoch":4});
        assert_eq!(
            admission
                .admit(&reserved, &json!({}), false, |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                })
                .expect("admit")["kind"],
            "started"
        );
        // The run the reserved start opened takes exactly number 4.
        admission.begin_turn();
        assert_eq!(admission.turn_epoch(), 4);
        // The same promise cannot be kept twice.
        assert_eq!(
            admission
                .admit(
                    &json!({"delivery_id":"d2","text":"x","start_turn_epoch":4}),
                    &json!({}),
                    false,
                    |_, _| panic!("a taken number must not deliver")
                )
                .expect("gate")["kind"],
            "turn_conflict"
        );
        // A reserved start that finds the session busy answers `busy` and delivers nothing.
        assert_eq!(
            admission
                .admit(
                    &json!({"delivery_id":"d3","text":"x","start_turn_epoch":9}),
                    &json!({}),
                    true,
                    |_, _| panic!("busy must not deliver")
                )
                .expect("gate")["kind"],
            "busy"
        );
    }

    /// Review A: idle + whenIdle:"queue" + a reservation still starts the run at the reserved
    /// number (the reservation is the caller's promise; queueing would drop the number).
    #[test]
    fn idle_queue_with_a_reservation_starts_at_the_reserved_number() {
        let admission = ExternalAdmission::default();
        let reserved =
            json!({"delivery_id":"dq","text":"hi","start_turn_epoch":7,"whenIdle":"queue"});
        assert_eq!(
            admission
                .admit(&reserved, &json!({}), false, |_, lane| {
                    assert_eq!(lane, "start", "reserved start must start, not queue");
                    Ok(())
                })
                .expect("admit")["kind"],
            "started"
        );
        admission.begin_turn();
        assert_eq!(admission.turn_epoch(), 7);
        // And without a reservation, idle+queue still queues (no start).
        let plain = ExternalAdmission::default();
        assert_eq!(
            plain
                .admit(
                    &json!({"delivery_id":"dp","text":"hi","whenIdle":"queue"}),
                    &json!({}),
                    false,
                    |_, lane| {
                        assert_eq!(lane, "followUp");
                        Ok(())
                    }
                )
                .expect("admit")["kind"],
            "queued"
        );
    }

    /// senpi#7890: ordinary runs skip the numbers a gateway promised, so a reserved id is never issued
    /// to anyone else.
    #[test]
    fn an_ordinary_run_skips_reserved_numbers() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        admission.reserve_turns_through(5);
        admission.begin_turn();
        assert_eq!(admission.turn_epoch(), 6);
    }

    /// senpi#7890: a restarted engine is told the highest number its session already issued, so none of
    /// them is issued again.
    #[test]
    fn a_restored_epoch_is_never_issued_again() {
        let admission = ExternalAdmission::default();
        admission.restore_turn_epoch(7);
        assert_eq!(admission.turn_epoch(), 7);
        admission.begin_turn();
        assert_eq!(admission.turn_epoch(), 8);
    }

    /// senpi#7964: a notice whose custody refused is not left pending, so the sender's retry is admitted again
    /// instead of being answered `already_admitted` with nothing left to write it.
    #[test]
    fn a_refused_notice_retention_leaves_no_pending_lane() {
        let admission = ExternalAdmission::default();
        let input = json!({"delivery_id":"n-1","text":"hi","deliverAs":"notice"});
        assert_eq!(
            admission
                .admit(&input, &json!({}), false, |_, _| Err(
                    "Could not retain delivery: write refused".into()
                ))
                .expect_err("refused"),
            "Could not retain delivery: write refused"
        );
        assert_eq!(
            admission.list(),
            json!({"pending": [], "emitted": []}),
            "no pending lane survives the refusal"
        );
        assert_eq!(
            admission
                .admit(&input, &json!({}), false, |_, lane| {
                    assert_eq!(lane, "notice");
                    Ok(())
                })
                .expect("retry")["kind"],
            "queued"
        );
    }
    #[test]
    fn input_holds_fence_delivery_and_epoch_conflicts_do_not_enqueue() {
        let admission = ExternalAdmission::default();
        let hold = admission.begin_input(false, false);
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"steer"});
        assert_eq!(
            admission
                .admit(&input, &json!({}), true, |_, _| panic!("held"))
                .expect("gate")["kind"],
            "held_draft"
        );
        hold.accepted();
        admission.begin_turn();
        assert_eq!(
            admission
                .admit(&input, &json!({}), true, |_, _| panic!("epoch"))
                .expect("gate")["kind"],
            "turn_conflict"
        );
        let mut input = input;
        input["expected_turn_id"] = json!(1);
        assert_eq!(
            admission
                .admit(&input, &json!({}), true, |_, lane| {
                    assert_eq!(lane, "steer");
                    Ok(())
                })
                .expect("admit")["kind"],
            "steered"
        );
        assert_eq!(
            admission
                .admit(&input, &json!({}), true, |_, _| panic!("duplicate"))
                .expect("dedupe")["kind"],
            "already_admitted"
        );
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let subscription = admission.on_emitted(Arc::new(move |id| {
            recorded.lock().unwrap().push(id.to_owned())
        }));
        admission.observe_persisted(&delivery_message(&input));
        assert_eq!(admission.list()["emitted"], json!(["d"]));
        // senpi `observePersisted`: a delivery is emitted once; its listeners hear it once.
        admission.observe_persisted(&delivery_message(&input));
        drop(subscription);
        let other = json!({"delivery_id":"e","deliverAs":"steer"});
        admission.observe_persisted(&delivery_message(&other));
        assert_eq!(admission.list()["emitted"], json!(["d", "e"]));
        assert_eq!(*seen.lock().unwrap(), vec!["d".to_owned()]);
    }
}

#[cfg(test)]
mod lane_tests {
    use super::*;

    #[test]
    fn an_unhandled_delivery_goes_back_under_the_lane_the_ledger_knows() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"steer","expected_turn_id":1});
        let admitted = admission
            .admit(&input, &json!({}), true, |_, _| Ok(()))
            .expect("admit");
        let kind = admitted["kind"].as_str().expect("kind");
        assert_eq!(kind, "steered");
        assert_eq!(ledger_lane_for_kind(kind), "steer");
        assert_eq!(ledger_lane_for_kind("queued"), "followUp");
        assert!(admission.holds_queued("d"));

        admission.restore_queued_lane("d", ledger_lane_for_kind(kind));

        assert!(admission.holds_queued("d"));
        admission.observe_handled("d");
        assert!(!admission.holds_queued("d"));
        assert_eq!(admission.list()["emitted"], json!(["d"]));
    }
}

#[cfg(test)]
mod restored_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// senpi test/suite/regressions/11209-restored-external-delivery.test.ts and
    /// 11209-restored-reservation-queue-clear.test.ts: a restored delivery keeps its reservation across a queue
    /// clear while owned, and is released once custody no longer owns it.
    #[test]
    fn a_restored_delivery_is_reserved_until_custody_releases_it() {
        let admission = ExternalAdmission::default();
        let owned = Arc::new(AtomicBool::new(true));
        let reader = owned.clone();
        admission.restore_queued("d", Arc::new(move || reader.load(Ordering::SeqCst)));
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"followUp"});
        assert_eq!(
            admission
                .admit(&input, &json!({}), false, |_, _| panic!("reserved"))
                .expect("dedupe")["kind"],
            "already_admitted"
        );
        admission.drop_queued();
        assert_eq!(admission.list()["pending"], json!(["d"]));
        owned.store(false, Ordering::SeqCst);
        assert_eq!(admission.list()["pending"], json!([]));
        let mut delivered = false;
        admission
            .admit(&input, &json!({}), false, |_, _| {
                delivered = true;
                Ok(())
            })
            .expect("admit");
        assert!(delivered);
    }

    /// The ownership check runs outside the ledger lock, so a closure that reads the admission itself (as
    /// custody reads do through the session) cannot self-deadlock.
    #[test]
    fn an_ownership_check_runs_outside_the_ledger_lock() {
        let admission = ExternalAdmission::default();
        let reader = admission.clone();
        admission.restore_queued("d", Arc::new(move || reader.turn_epoch() == 0));
        assert_eq!(admission.list()["pending"], json!(["d"]));
        admission.begin_turn();
        admission.drop_queued();
        assert_eq!(admission.list()["pending"], json!([]));
    }

    #[test]
    fn held_sessions_answer_held_with_holds_without_marking_the_session_busy() {
        let admission = ExternalAdmission::default();
        let holds = vec!["session_hold".to_owned()];
        let first = json!({"delivery_id":"d1","text":"hi","deliverAs":"followUp"});
        let second = json!({"delivery_id":"d2","text":"hi 2","deliverAs":"followUp"});
        assert_eq!(
            admission
                .admit_with_holds(&first, &json!({}), false, &holds, None, |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                })
                .expect("first held"),
            json!({"kind": "held", "holds": ["session_hold"], "turn_epoch": 0})
        );
        assert_eq!(
            admission
                .admit_with_holds(&first, &json!({}), false, &holds, None, |_, _| panic!(
                    "dup"
                ))
                .expect("dup")["kind"],
            "already_admitted"
        );
        assert_eq!(
            admission
                .admit_with_holds(&second, &json!({}), false, &holds, None, |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                })
                .expect("second held"),
            json!({"kind": "held", "holds": ["session_hold"], "turn_epoch": 0})
        );
    }

    #[test]
    fn a_seal_between_reservation_and_insertion_refuses_and_appends_nothing() {
        // senpi#6074 (HIGH): `accept` is re-evaluated under the ledger lock in
        // `admit_with_holds` immediately before the real lane replaces the placeholder,
        // so a seal landing after `reserve_admission` still refuses the input.
        let admission = ExternalAdmission::default();
        let sealed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let input = json!({"delivery_id":"d1","text":"hi","deliverAs":"followUp"});
        let predicate = {
            let sealed = Arc::clone(&sealed);
            move || !sealed.load(std::sync::atomic::Ordering::SeqCst)
        };
        assert_eq!(
            admission.reserve_admission("d1", predicate),
            ReserveOutcome::Reserved
        );
        // The seal lands after the reservation, before admission inserts the real lane.
        sealed.store(true, std::sync::atomic::Ordering::SeqCst);
        let accept = {
            let sealed = Arc::clone(&sealed);
            move || !sealed.load(std::sync::atomic::Ordering::SeqCst)
        };
        let delivered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let delivered_flag = Arc::clone(&delivered);
        let result =
            admission.admit_with_holds(&input, &json!({}), false, &[], Some(&accept), |_, _| {
                delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            });
        assert_eq!(
            result,
            Err(crate::agent_session::AgentSession::CODE_OWNERSHIP_REFUSED.to_owned())
        );
        assert!(!delivered.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(admission.list()["pending"], json!([]));
    }

    #[test]
    fn a_concurrent_duplicate_cannot_hijack_the_reservation_placeholder() {
        // MEDIUM (confirm round): caller A reserves; caller B (same delivery id) reaches
        // `admit_with_holds` with `accept=None` before A's insertion. B must get
        // already_admitted and deliver nothing; A then faces the seal and is refused.
        let admission = ExternalAdmission::default();
        let sealed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let input = json!({"delivery_id":"d1","text":"hi","deliverAs":"followUp"});
        let predicate = {
            let sealed = Arc::clone(&sealed);
            move || !sealed.load(std::sync::atomic::Ordering::SeqCst)
        };
        assert_eq!(
            admission.reserve_admission("d1", predicate),
            ReserveOutcome::Reserved
        );
        let delivered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let delivered_flag = Arc::clone(&delivered);
        let dup = admission.admit_with_holds(&input, &json!({}), false, &[], None, |_, _| {
            delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(dup.expect("duplicate")["kind"], "already_admitted");
        assert!(!delivered.load(std::sync::atomic::Ordering::SeqCst));

        sealed.store(true, std::sync::atomic::Ordering::SeqCst);
        let accept = {
            let sealed = Arc::clone(&sealed);
            move || !sealed.load(std::sync::atomic::Ordering::SeqCst)
        };
        let owner =
            admission.admit_with_holds(&input, &json!({}), false, &[], Some(&accept), |_, _| {
                delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            });
        assert_eq!(
            owner,
            Err(crate::agent_session::AgentSession::CODE_OWNERSHIP_REFUSED.to_owned())
        );
        assert!(!delivered.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(admission.list()["pending"], json!([]));
    }

    #[test]
    fn reserve_distinguishes_duplicate_from_ownership_refusal() {
        let admission = ExternalAdmission::default();
        assert_eq!(
            admission.reserve_admission("d1", || true),
            ReserveOutcome::Reserved
        );
        // Retry of the same delivery: duplicate, not an ownership refusal (MEDIUM 1).
        assert_eq!(
            admission.reserve_admission("d1", || true),
            ReserveOutcome::DuplicateOrClosed
        );
        assert_eq!(
            admission.reserve_admission("d2", || false),
            ReserveOutcome::OwnershipRefused
        );
    }
}

#[cfg(test)]
mod id_space_tests {
    use super::*;

    fn admit_text(admission: &ExternalAdmission, id: &str, text: &str, busy: bool) -> Value {
        admission
            .admit(
                &json!({"delivery_id": id, "text": text, "deliverAs": "followUp"}),
                &json!({}),
                busy,
                |_, _| Ok(()),
            )
            .expect("admit")
    }

    #[test]
    fn a_started_delivery_is_noted_under_its_raw_id() {
        let admission = ExternalAdmission::default();
        assert_eq!(
            admit_text(&admission, "rpc:local/X", "hello", false)["kind"],
            "started"
        );
        assert_eq!(
            admission.delivery_note("X"),
            Some(DeliveryNote {
                digest: message_digest("hello", None),
                started: true
            })
        );
        assert_eq!(admission.delivery_note("rpc:local/X"), None);
        assert_eq!(admission.delivery_note("Y"), None);
    }

    #[test]
    fn a_queued_delivery_is_noted_as_waiting_under_a_device_prefixed_id() {
        let admission = ExternalAdmission::default();
        assert_eq!(
            admit_text(&admission, "device:phone/D1", "later", true)["kind"],
            "queued"
        );
        let note = admission.delivery_note("D1").expect("noted");
        assert!(!note.started);
        assert_eq!(note.digest, message_digest("later", None));
    }

    #[test]
    fn the_first_answer_under_a_raw_id_wins_across_origins() {
        let admission = ExternalAdmission::default();
        admit_text(&admission, "rpc:local/X", "one", true);
        admit_text(&admission, "device:a/X", "two", false);
        assert_eq!(
            admission.delivery_note("X"),
            Some(DeliveryNote {
                digest: message_digest("one", None),
                started: false
            })
        );
    }

    #[test]
    fn a_delivery_the_engine_let_go_unwritten_answers_nothing() {
        let admission = ExternalAdmission::default();
        let input = json!({"delivery_id":"rpc:local/X","text":"hello","deliverAs":"followUp"});
        assert!(!admission.holds_delivery("rpc:local/X"));
        admit_text(&admission, "rpc:local/X", "hello", true);
        assert!(admission.holds_delivery("rpc:local/X"));
        assert!(admission.delivery_note("X").is_some());
        admission.observe_refused(&delivery_message(&input), "refused".into());
        assert!(!admission.holds_delivery("rpc:local/X"));
        assert_eq!(admission.delivery_note("X"), None);
    }

    #[test]
    fn a_written_delivery_is_still_held_and_noted() {
        let admission = ExternalAdmission::default();
        let input = json!({"delivery_id":"rpc:local/X","text":"hello","deliverAs":"followUp"});
        admit_text(&admission, "rpc:local/X", "hello", true);
        admission.observe_persisted(&delivery_message(&input));
        assert!(admission.holds_delivery("rpc:local/X"));
        assert!(admission.delivery_note("X").is_some());
    }

    #[test]
    fn a_redelivery_after_a_release_gets_a_fresh_note() {
        let admission = ExternalAdmission::default();
        let input = json!({"delivery_id":"rpc:local/R","text":"first","deliverAs":"followUp"});
        assert_eq!(
            admit_text(&admission, "rpc:local/R", "first", false)["kind"],
            "started"
        );
        admission.observe_refused(&delivery_message(&input), "refused".into());
        assert_eq!(admission.delivery_note("R"), None);
        assert!(
            !admission
                .ledger
                .lock()
                .expect("ledger")
                .notes
                .contains_key("rpc:local/R"),
            "a refused delivery takes its note with it"
        );
        {
            // The ledger lets the id go (a settled run clears its failures), and a release path that does not
            // touch notes has left a stale one behind.
            let mut ledger = admission.ledger.lock().expect("ledger");
            ledger.failed.clear();
            ledger.notes.insert(
                "rpc:local/R".into(),
                DeliveryNote {
                    digest: message_digest("stale", None),
                    started: true,
                },
            );
        }

        assert_eq!(
            admit_text(&admission, "rpc:local/R", "second", true)["kind"],
            "queued"
        );
        assert_eq!(
            admission.delivery_note("R"),
            Some(DeliveryNote {
                digest: message_digest("second", None),
                started: false
            })
        );
    }

    #[test]
    fn a_note_is_pruned_once_its_delivery_is_gone() {
        let admission = ExternalAdmission::default();
        let gone = json!({"delivery_id":"a","text":"x","deliverAs":"followUp"});
        admit_text(&admission, "a", "x", true);
        admission.observe_refused(&delivery_message(&gone), "refused".into());
        admit_text(&admission, "b", "y", true);
        let notes = admission.ledger.lock().expect("ledger").notes.len();
        assert_eq!(notes, 1, "only the held delivery keeps a note");
    }

    #[test]
    fn claiming_an_id_spends_the_note_its_predecessor_left() {
        let mut ledger = AdmissionLedger::default();
        ledger.notes.insert(
            "rpc:local/T".into(),
            DeliveryNote {
                digest: message_digest("stale", None),
                started: true,
            },
        );
        ledger.claim("rpc:local/T", "followUp");
        assert!(ledger.holds_live("rpc:local/T"));
        assert!(
            ledger.notes.is_empty(),
            "a held id never carries its predecessor's note"
        );
    }

    #[test]
    fn a_reservation_spends_the_stale_note_of_an_id_nothing_holds() {
        let admission = ExternalAdmission::default();
        admission.ledger.lock().expect("ledger").notes.insert(
            "rpc:local/S".into(),
            DeliveryNote {
                digest: message_digest("stale", None),
                started: true,
            },
        );
        assert_eq!(
            admission.reserve_admission("rpc:local/S", || true),
            ReserveOutcome::Reserved
        );
        assert_eq!(admission.delivery_note("S"), None);
    }

    #[test]
    fn a_delivery_let_go_while_it_is_handed_over_keeps_no_note() {
        let admission = ExternalAdmission::default();
        let input = json!({"delivery_id":"rpc:local/G","text":"late","deliverAs":"followUp"});
        // The engine lets the delivery go before `admit` has written its note.
        admission
            .admit(&input, &json!({}), false, |_, _| {
                admission.observe_refused(&delivery_message(&input), "refused".into());
                Ok(())
            })
            .expect("admit");
        assert!(
            admission.ledger.lock().expect("ledger").notes.is_empty(),
            "a note for a delivery nothing holds would outlive it"
        );
    }

    #[test]
    fn a_delivery_under_an_id_that_is_only_an_origin_prefix_is_never_noted_or_answered() {
        let admission = ExternalAdmission::default();
        admit_text(&admission, "rpc:local/", "x", false);
        assert!(
            admission.ledger.lock().expect("ledger").notes.is_empty(),
            "an empty raw id is not one a prompt can reuse"
        );
        {
            let mut ledger = admission.ledger.lock().expect("ledger");
            ledger
                .pending
                .insert("device:phone/".into(), "followUp".into());
            ledger.notes.insert(
                "device:phone/".into(),
                DeliveryNote {
                    digest: message_digest("x", None),
                    started: false,
                },
            );
        }
        assert_eq!(admission.delivery_note(""), None);
    }

    #[test]
    fn message_digest_hashes_the_fixed_field_order_json() {
        use sha2::{Digest, Sha256};
        let hex_of = |json: &str| hex::encode(Sha256::digest(json.as_bytes()));
        assert_eq!(
            message_digest("hi", None),
            hex_of(r#"{"text":"hi","images":[]}"#)
        );
        // Wire keys in another order, plus a field the digest ignores: the digest does not move.
        let images = [json!({"mimeType":"image/png","extra":1,"data":"AA==","type":"image"})];
        assert_eq!(
            message_digest("hi", Some(&images[..])),
            hex_of(
                r#"{"text":"hi","images":[{"type":"image","data":"AA==","mimeType":"image/png"}]}"#
            )
        );
        assert_ne!(
            message_digest("hi", Some(&images[..])),
            message_digest("hi", None)
        );
    }

    #[test]
    fn raw_delivery_id_strips_an_origin_prefix_and_keeps_any_other_key() {
        assert_eq!(raw_delivery_id("rpc:local/X"), "X");
        assert_eq!(raw_delivery_id("device:phone/X"), "X");
        assert_eq!(raw_delivery_id("device:a/b/c"), "b/c");
        assert_eq!(raw_delivery_id("plain"), "plain");
        assert_eq!(raw_delivery_id("device:no-slash"), "device:no-slash");
    }
}
