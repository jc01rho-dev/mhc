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
/// senpi `onAdmitted` listener (senpi#7610): told the delivery a turn may now take, at admission and before any turn
/// does. Once per delivery id; never for a refused one.
pub type AdmittedListener = Arc<dyn Fn(&str, &str) + Send + Sync>;
#[derive(Clone, Default)]
pub struct ExternalAdmission {
    input: Arc<Mutex<InputState>>,
    ledger: Arc<Mutex<AdmissionLedger>>,
    emitted_listeners: Arc<Mutex<Vec<(u64, EmittedListener)>>>,
    next_emitted_listener: Arc<std::sync::atomic::AtomicU64>,
    admitted_listeners: Arc<Mutex<Vec<(u64, AdmittedListener)>>>,
    next_admitted_listener: Arc<std::sync::atomic::AtomicU64>,
}
/// Removes an `on_emitted` listener when dropped.
/// Removes a listener registered with `on_emitted` or `on_admitted` when dropped.
pub struct EmittedSubscription<L = EmittedListener> {
    listeners: std::sync::Weak<Mutex<Vec<(u64, L)>>>,
    id: u64,
}
impl<L> Drop for EmittedSubscription<L> {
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
    epoch: u64,
    pending: IndexMap<String, String>,
    /// Restored queued deliveries custody will replay, reserved before recovery or gateway admission (senpi#11209).
    restored: IndexMap<String, RestoredOwnership>,
    emitted: IndexSet<String>,
    failed: IndexMap<String, String>,
    file_takes_writes: Option<bool>,
    closed: Option<String>,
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
    fn holds(&self, id: &str) -> bool {
        self.pending.contains_key(id)
            || self.restored.contains_key(id)
            || self.emitted.contains(id)
            || self.failed.contains_key(id)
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
            .epoch += 1;
    }
    pub fn turn_epoch(&self) -> u64 {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epoch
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
        self.admit_with_position(
            input,
            editor,
            busy,
            &[],
            None,
            &|| Vec::new(),
            None,
            deliver,
        )
    }

    /// Admission with the full receipt context (senpi#7588/#7628/#7138/#7610): `held_by` names the holds that keep a
    /// start from running now, `held_peer_deliveries` reads the current peer-delivery line under this admission's
    /// ledger lock so two admissions cannot both pass the cap, and `engine_turn_cap` is the cap that would keep a
    /// start from opening a run. Every `Ok` receipt carries `queue_position` and `holds`.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_with_position(
        &self,
        input: &Value,
        editor: &Value,
        busy: bool,
        held_by: &[String],
        accept: Option<&(dyn Fn() -> bool + Send + Sync)>,
        held_peer_deliveries: &dyn Fn() -> Vec<String>,
        engine_turn_cap: Option<Value>,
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
        // A reservation placeholder is this caller's own in-flight lane, not an admission: counting it would suppress
        // the `on_admitted` announcement of the very delivery that is reserving (senpi#7610).
        let already_pending = l.pending.get(id).is_some_and(|lane| !lane.is_empty());
        let result = |kind: &str, epoch: u64| json!({"kind":kind,"turn_epoch":epoch});
        // Read the held peer-delivery line under the ledger lock so two admissions cannot both observe the same
        // pre-deliver snapshot and both pass the cap (senpi#7628/#7588).
        let held_peer_deliveries = held_peer_deliveries();
        let receipt = |kind: &str,
                       epoch: u64,
                       position: Value,
                       holds: &[String],
                       engine_turn_cap: Option<Value>| {
            let mut answer = result(kind, epoch);
            answer["queue_position"] = position;
            answer["holds"] = json!(holds);
            if let Some(cap) = engine_turn_cap {
                answer["engine_turn_cap"] = cap;
            }
            answer
        };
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
                let position = position_of(id, &held_peer_deliveries, &l);
                return Ok(receipt(
                    "already_admitted",
                    l.epoch,
                    position,
                    held_by,
                    None,
                ));
            };
            if !accept() {
                l.pending.shift_remove(id);
                return Err(crate::agent_session::AgentSession::CODE_OWNERSHIP_REFUSED.to_owned());
            }
        } else if l.holds(id) || held_peer_deliveries.iter().any(|held| held == id) {
            // A delivery held as a notice is still live: after a restart the held notices name it while this
            // process's ledger starts empty, so a resend is answered as already admitted, not held and shown twice
            // (senpi#7588).
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt(
                "already_admitted",
                l.epoch,
                position,
                held_by,
                None,
            ));
        }
        // Every entry point shares the cap, and nothing is written past it, so the sender keeps the delivery
        // (senpi#7628): a paused session holds at most `MAX_HELD_PEER_DELIVERIES` peer deliveries.
        let held_line = held_peer_line_len(&held_peer_deliveries, &l);
        if held_line >= crate::engine_turn_hold_notices::MAX_HELD_PEER_DELIVERIES {
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt(
                "held_deliveries_full",
                l.epoch,
                position,
                &[],
                None,
            ));
        }
        if gate["can_admit"] != true {
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt("held_draft", l.epoch, position, held_by, None));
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
            .is_some_and(|e| e.as_u64() != Some(l.epoch))
        {
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt("turn_conflict", l.epoch, position, &[], None));
        }
        // A run is streaming: the caller's own state, before a pending start is folded in below. That fold is what the
        // rest of this function means by busy, but a start that has not begun its run is not a running turn (senpi#7461).
        let run_streaming = busy;
        // A notice takes no turn (senpi#7964): there is no turn to name, start, join or reserve, so no hold or cap keeps
        // it. It is written into the transcript without a run - at once on an idle session, at the running run's next
        // tool boundary otherwise - and the next turn, whatever starts it, reads it.
        if input["deliverAs"] == "notice" {
            let message = delivery_message(input);
            let epoch = l.epoch;
            let position = position_of(id, &held_peer_deliveries, &l);
            l.pending.insert(id.into(), "notice".into());
            let listeners: Vec<(u64, AdmittedListener)> = self
                .admitted_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned()
                .collect();
            let text = input["text"].as_str().unwrap_or_default().to_owned();
            drop(l);
            for (_, listener) in &listeners {
                listener(id, &text);
            }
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
            return Ok(
                json!({"kind":"queued","turn_epoch":epoch,"queue_position":position,"holds":[]}),
            );
        }
        // Whether a run is actually open, as opposed to a start that was admitted but has not begun its run yet.
        let run_active = run_streaming;
        // A delivery start sits in the ledger under the lane it was admitted as, and `epoch` is the run it belongs to:
        // its run begins at `epoch + 1`. A later delivery riding it must name that turn, so all three lanes count.
        let pending_start_turn = (l.epoch > 0
            && l.pending
                .values()
                .any(|lane| lane == "start" || lane == "capped" || lane == "held"))
        .then(|| l.epoch + 1);
        // A start a cap would keep from opening a run is recorded without one, and the sender is told which cap
        // stopped it (senpi#7138). It is a start, not a join: nothing was pending for it to ride.
        let capped = !run_active
            && pending_start_turn.is_none()
            && input["whenIdle"] != "queue"
            && held_by.is_empty()
            && engine_turn_cap.is_some();
        let (kind, lane, pending_lane, held) = if capped {
            ("held", "start", "capped", true)
        } else if !run_active && input["whenIdle"] != "queue" {
            // An admitted start's run has not begun: this delivery joins that run's first request instead of opening a
            // turn of its own, so messages sent together arrive in one turn (senpi#7461, senpi#7478).
            if pending_start_turn.is_some() {
                ("joined", "steer", "steer", false)
            } else if held_by.is_empty() {
                ("started", "start", "start", false)
            } else {
                // Held: the lane names the hold so a later delivery joins the turn its release opens.
                ("held", "start", "held", true)
            }
        } else if run_active && input["deliverAs"] == "steer" {
            if input.get("expected_turn_id").is_none() {
                return Ok(result("turn_conflict", l.epoch));
            }
            ("steered", "steer", "steer", false)
        } else {
            let queued_lane = if run_active {
                "followUp"
            } else {
                input["deliverAs"].as_str().unwrap_or("followUp")
            };
            ("queued", queued_lane, queued_lane, false)
        };
        let message = delivery_message(input);
        let epoch = l.epoch;
        let position = position_of(id, &held_peer_deliveries, &l);
        // The ledger lane is recorded before delivery so a concurrent admission sees this id in the line and cannot
        // pass the cap on the same snapshot (senpi#7628). The announcement also happens before delivery so it
        // precedes any turn work the delivery may start (senpi#7610).
        l.pending.insert(id.into(), pending_lane.into());
        if !already_pending {
            let listeners: Vec<(u64, AdmittedListener)> = self
                .admitted_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned()
                .collect();
            let text = input["text"].as_str().unwrap_or_default().to_owned();
            drop(l);
            for (_, listener) in &listeners {
                listener(id, &text);
            }
        } else {
            drop(l);
        }
        deliver(message, lane)?;
        if held {
            let mut answer = json!({"kind": "held", "holds": held_by, "turn_epoch": epoch});
            if capped {
                answer["holds"] = json!([]);
                answer["engine_turn_cap"] = engine_turn_cap.clone().unwrap_or(Value::Null);
            }
            answer["queue_position"] = position;
            Ok(answer)
        } else {
            let mut answer = result(kind, epoch);
            answer["queue_position"] = position;
            answer["holds"] = json!([]);
            // A joined input is answered with the turn it joined, not the epoch read before it (senpi#7461/#7478).
            if kind == "joined"
                && let Some(turn) = pending_start_turn
            {
                answer["turn_epoch"] = json!(turn);
            }
            Ok(answer)
        }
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
        // Lane placeholder: `admit_with_position` replaces it below with the real lane,
        // re-checking `accept` under the ledger lock first (senpi#6074).
        l.pending.insert(delivery_id.to_owned(), String::new());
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

    /// senpi `onAdmitted` (senpi#7610): a delivery entered the runtime (started, queued, steered or held), reported
    /// once per id and never for a refusal. Listeners run with no ledger lock held, so one may read the ledger.
    pub fn on_admitted(&self, listener: AdmittedListener) -> EmittedSubscription<AdmittedListener> {
        let id = self
            .next_admitted_listener
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.admitted_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((id, listener));
        EmittedSubscription {
            listeners: Arc::downgrade(&self.admitted_listeners),
            id,
        }
    }

    /// Tells every `on_admitted` listener that `delivery_id` entered the runtime with `text`.
    fn announce_admitted(&self, delivery_id: &str, text: &str) {
        let listeners: Vec<AdmittedListener> = self
            .admitted_listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            listener(delivery_id, text);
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
            // A start that was capped or held never opened a run, so once one settles it queues behind the next turn
            // like any other start (senpi#7138).
            if matches!(lane.as_str(), "start" | "capped" | "held") {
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
fn held_line(held_peer_deliveries: &[String], ledger: &AdmissionLedger) -> Vec<String> {
    let mut ordered: Vec<String> = held_peer_deliveries.to_vec();
    for pending in ledger.pending.keys() {
        if !ordered.iter().any(|id| id == pending) {
            ordered.push(pending.clone());
        }
    }
    ordered
}

fn held_line_len(held_peer_deliveries: &[String], ledger: &AdmissionLedger) -> usize {
    held_line(held_peer_deliveries, ledger).len()
}

/// senpi `position(id)`: the 1-based place of `id` in the delivery line, or `null` when it is not there. The line is
/// the held deliveries a resume takes, oldest first, then the pending ones, with a held delivery keeping its place
/// where `pending` no longer has it (senpi#7588). Only the selected place is reported, never another sender's identity.
fn position_of(id: &str, held_peer_deliveries: &[String], ledger: &AdmissionLedger) -> Value {
    let ordered = held_line(held_peer_deliveries, ledger);
    match ordered.iter().position(|candidate| candidate == id) {
        Some(index) => json!(index + 1),
        None => Value::Null,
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
        let held_draft = admission
            .admit(&input, &json!({}), true, |_, _| panic!("held"))
            .expect("gate");
        assert_eq!(held_draft["kind"], "held_draft");
        assert_eq!(held_draft["queue_position"], Value::Null);
        assert_eq!(held_draft["holds"], json!([]));
        hold.accepted();
        admission.begin_turn();
        let conflict = admission
            .admit(&input, &json!({}), true, |_, _| panic!("epoch"))
            .expect("gate");
        assert_eq!(conflict["kind"], "turn_conflict");
        assert_eq!(conflict["queue_position"], Value::Null);
        assert_eq!(conflict["holds"], json!([]));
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
mod admitted_tests {
    use super::*;

    /// senpi#7610: `external_message_admitted` fires once per delivery that enters the runtime, at admission and
    /// before any turn takes it, and never for a refused delivery. It carries the id and the text only.
    #[test]
    fn an_admitted_delivery_is_announced_once_and_a_refusal_is_not() {
        let admission = ExternalAdmission::default();
        let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let recorded = Arc::clone(&seen);
        let _subscription = admission.on_admitted(Arc::new(move |id: &str, text: &str| {
            recorded
                .lock()
                .unwrap()
                .push((id.to_owned(), text.to_owned()));
        }));
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"followUp"});
        assert_eq!(
            admission
                .admit(&input, &json!({}), false, |_, _| Ok(()))
                .expect("admit")["kind"],
            "started"
        );
        // A retry of an id the runtime already holds is not a new admission.
        assert_eq!(
            admission
                .admit(&input, &json!({}), false, |_, _| panic!("duplicate"))
                .expect("retry")["kind"],
            "already_admitted"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("d".to_owned(), "hi".to_owned())]
        );
    }

    /// A delivery refused for being past the held cap enters nothing, so it is never announced (senpi#7628/#7610).
    #[test]
    fn a_full_held_set_announces_nothing() {
        let admission = ExternalAdmission::default();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let _subscription = admission.on_admitted(Arc::new(move |id: &str, _: &str| {
            recorded.lock().unwrap().push(id.to_owned());
        }));
        let held: Vec<String> = (0..crate::engine_turn_hold_notices::MAX_HELD_PEER_DELIVERIES)
            .map(|n| format!("held-{n}"))
            .collect();
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"followUp"});
        assert_eq!(
            admission
                .admit_with_position(
                    &input,
                    &json!({}),
                    false,
                    &[],
                    None,
                    &|| held.clone(),
                    None,
                    |_, _| panic!("refused")
                )
                .expect("admit")["kind"],
            "held_deliveries_full"
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    /// A reservation placeholder is the caller's own in-flight lane, not an admission: admitting under it still
    /// announces the delivery exactly once (senpi#7610).
    #[test]
    fn a_reserved_placeholder_is_not_an_existing_admission() {
        let admission = ExternalAdmission::default();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let _subscription = admission.on_admitted(Arc::new(move |id: &str, _: &str| {
            recorded.lock().unwrap().push(id.to_owned());
        }));
        let id = admission.reserve_admission("d", || true);
        assert_eq!(id, ReserveOutcome::Reserved);
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"followUp"});
        let admitted = admission
            .admit_with_position(
                &input,
                &json!({}),
                false,
                &[],
                Some(&move || true),
                &|| Vec::new(),
                None,
                |_, _| Ok(()),
            )
            .expect("admit");
        assert_eq!(admitted["kind"], "started");
        assert_eq!(admitted["holds"], json!([]));
        assert_eq!(*seen.lock().unwrap(), vec!["d".to_owned()]);
    }

    /// A delivery that arrives while an admitted start's run has not begun joins that run instead of opening a second
    /// turn, and it is told the turn it joined (senpi#7461, senpi#7478).
    #[test]
    fn a_delivery_joins_a_start_whose_run_has_not_begun() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        let first = json!({"delivery_id":"d1","text":"one","deliverAs":"followUp"});
        assert_eq!(
            admission
                .admit(&first, &json!({}), false, |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                })
                .expect("first")["kind"],
            "started"
        );
        // The run has not begun, so a second delivery rides the turn the start opens.
        let second = json!({"delivery_id":"d2","text":"two","deliverAs":"followUp"});
        let joined = admission
            .admit(&second, &json!({}), false, |_, lane| {
                assert_eq!(lane, "steer", "a joined delivery steers the pending start");
                Ok(())
            })
            .expect("second");
        assert_eq!(joined["kind"], "joined");
        assert_eq!(joined["turn_epoch"], 2, "the run the start opens");
    }

    /// A start a cap keeps from opening a run is recorded under the `capped` lane and names its cap, so the sender
    /// knows why nothing started and where the delivery waits (senpi#7138). The cap keeps the RUN from opening, not the
    /// message from being written: it is still delivered, as a start, and answered `held`.
    #[test]
    fn a_capped_start_names_its_cap_and_opens_no_run() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        let cap = json!({"reason":"engine_turn_cap","limit":1});
        let first = json!({"delivery_id":"d1","text":"one","deliverAs":"followUp"});
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&written);
        let capped = admission
            .admit_with_position(
                &first,
                &json!({}),
                false,
                &[],
                None,
                &|| Vec::new(),
                Some(cap.clone()),
                move |_, lane| {
                    recorded.lock().unwrap().push(lane.to_owned());
                    Ok(())
                },
            )
            .expect("capped");
        assert_eq!(capped["kind"], "held");
        assert_eq!(capped["holds"], json!([]));
        assert_eq!(capped["engine_turn_cap"], cap);
        assert_eq!(capped["queue_position"], 1);
        assert_eq!(
            *written.lock().unwrap(),
            vec!["start".to_owned()],
            "written as a start: the cap withholds the run, not the message"
        );

        // It stays held under its own lane until the turn settles, then queues behind the next turn instead of
        // vanishing.
        admission.observe_run_settled();
        assert_eq!(admission.list()["pending"], json!(["d1"]));
        assert_eq!(
            admission
                .admit(&first, &json!({}), false, |_, _| panic!("still held"))
                .expect("retry")["kind"],
            "already_admitted"
        );
    }

    /// (review #4) Every refusal/duplicate receipt carries queue_position and holds.
    #[test]
    fn refusal_receipts_carry_queue_position_and_holds() {
        let admission = ExternalAdmission::default();
        let hold = admission.begin_input(false, false);
        let input = json!({"delivery_id":"d","text":"hi","deliverAs":"followUp"});
        let held_draft = admission
            .admit(&input, &json!({}), false, |_, _| panic!("held"))
            .expect("held");
        assert_eq!(held_draft["kind"], "held_draft");
        assert_eq!(held_draft["queue_position"], Value::Null);
        assert_eq!(held_draft["holds"], json!([]));
        drop(hold);

        admission.begin_turn();
        let conflict = admission
            .admit(&input, &json!({}), true, |_, _| panic!("conflict"))
            .expect("conflict");
        assert_eq!(conflict["kind"], "turn_conflict");
        assert_eq!(conflict["queue_position"], Value::Null);
        assert_eq!(conflict["holds"], json!([]));

        // Full line: held_deliveries_full reports position/holds too.
        let held: Vec<String> = (0..crate::engine_turn_hold_notices::MAX_HELD_PEER_DELIVERIES)
            .map(|n| format!("h-{n}"))
            .collect();
        let full = admission
            .admit_with_position(
                &json!({"delivery_id":"z","text":"x","deliverAs":"followUp"}),
                &json!({}),
                false,
                &[],
                None,
                &|| held.clone(),
                None,
                |_, _| panic!("full"),
            )
            .expect("full");
        assert_eq!(full["kind"], "held_deliveries_full");
        assert_eq!(full["queue_position"], Value::Null);
        assert_eq!(full["holds"], json!([]));
    }

    /// (review #4/#10) A held-notice resend after restart answers already_admitted with queue_position and holds.
    #[test]
    fn held_notice_resend_reports_position_and_holds() {
        let admission = ExternalAdmission::default();
        let holds = vec!["session_hold".to_owned()];
        let held_line = vec!["n-old".to_owned()];
        let answer = admission
            .admit_with_position(
                &json!({"delivery_id":"n-old","text":"again","deliverAs":"notice"}),
                &json!({}),
                false,
                &holds,
                None,
                &|| held_line.clone(),
                None,
                |_, _| panic!("no redelivery"),
            )
            .expect("resend");
        assert_eq!(answer["kind"], "already_admitted");
        assert_eq!(answer["queue_position"], 1);
        assert_eq!(answer["holds"], json!(["session_hold"]));
    }

    /// (review #6) Two admissions racing on the same snapshot cannot both pass the cap: the ledger lock serializes
    /// the decision and the pending lane makes the second see a full line.
    #[test]
    fn concurrent_admissions_cannot_both_pass_the_cap() {
        use std::sync::{Arc, Barrier};
        let admission = Arc::new(ExternalAdmission::default());
        let held: Vec<String> = (0..(crate::engine_turn_hold_notices::MAX_HELD_PEER_DELIVERIES
            - 1))
            .map(|n| format!("h-{n}"))
            .collect();
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for n in 0..2 {
            let admission = Arc::clone(&admission);
            let held = held.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let input =
                    json!({"delivery_id": format!("d-{n}"), "text":"hi", "deliverAs":"followUp"});
                barrier.wait();
                admission
                    .admit_with_position(
                        &input,
                        &json!({}),
                        false,
                        &[],
                        None,
                        &|| held.clone(),
                        None,
                        |_, _| Ok(()),
                    )
                    .expect("admit")
            }));
        }
        let results: Vec<Value> = threads
            .into_iter()
            .map(|t| t.join().expect("join"))
            .collect();
        let kinds: Vec<&str> = results
            .iter()
            .map(|r| r["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds
                .iter()
                .filter(|k| **k == "held_deliveries_full")
                .count(),
            1,
            "{kinds:?}"
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|k| **k != "held_deliveries_full")
                .count(),
            1,
            "{kinds:?}"
        );
        // The winner occupies the one free slot: total line is exactly the cap.
        assert_eq!(admission.list()["pending"].as_array().unwrap().len(), 1);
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
                .admit_with_position(
                    &first,
                    &json!({}),
                    false,
                    &holds,
                    None,
                    &|| Vec::new(),
                    None,
                    |_, lane| {
                        assert_eq!(lane, "start");
                        Ok(())
                    }
                )
                .expect("first held"),
            json!({"kind": "held", "holds": ["session_hold"], "turn_epoch": 0, "queue_position": 1})
        );
        let dup = admission
            .admit_with_position(
                &first,
                &json!({}),
                false,
                &holds,
                None,
                &|| Vec::new(),
                None,
                |_, _| panic!("dup"),
            )
            .expect("dup");
        assert_eq!(dup["kind"], "already_admitted");
        assert_eq!(dup["holds"], json!(["session_hold"]));
        assert_eq!(dup["queue_position"], 1);
        assert_eq!(
            admission
                .admit_with_position(
                    &second,
                    &json!({}),
                    false,
                    &holds,
                    None,
                    &|| Vec::new(),
                    None,
                    |_, lane| {
                        assert_eq!(lane, "start");
                        Ok(())
                    }
                )
                .expect("second held"),
            json!({"kind": "held", "holds": ["session_hold"], "turn_epoch": 0, "queue_position": 2})
        );
    }

    #[test]
    fn a_seal_between_reservation_and_insertion_refuses_and_appends_nothing() {
        // senpi#6074 (HIGH): `accept` is re-evaluated under the ledger lock in
        // `admit_with_position` immediately before the real lane replaces the placeholder,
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
        let result = admission.admit_with_position(
            &input,
            &json!({}),
            false,
            &[],
            Some(&accept),
            &|| Vec::new(),
            None,
            |_, _| {
                delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        );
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
        // `admit_with_position` with `accept=None` before A's insertion. B must get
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
        let dup = admission.admit_with_position(
            &input,
            &json!({}),
            false,
            &[],
            None,
            &|| Vec::new(),
            None,
            |_, _| {
                delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        );
        let dup = dup.expect("duplicate");
        assert_eq!(dup["kind"], "already_admitted");
        assert_eq!(dup["queue_position"], Value::Null);
        assert_eq!(dup["holds"], json!([]));
        assert!(!delivered.load(std::sync::atomic::Ordering::SeqCst));

        sealed.store(true, std::sync::atomic::Ordering::SeqCst);
        let accept = {
            let sealed = Arc::clone(&sealed);
            move || !sealed.load(std::sync::atomic::Ordering::SeqCst)
        };
        let owner = admission.admit_with_position(
            &input,
            &json!({}),
            false,
            &[],
            Some(&accept),
            &|| Vec::new(),
            None,
            |_, _| {
                delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        );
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
