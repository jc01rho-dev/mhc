//! Atomic external admissions and input-preparation holds.
use crate::extensions::session_control_types::{
    SESSION_CONTROL_DELIVERY_TYPE, is_session_control_delivery_details,
};
use indexmap::{IndexMap, IndexSet};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
type InputsSettledListener = Arc<dyn Fn() + Send + Sync>;
#[derive(Default)]
struct InputState {
    next: u64,
    holds: IndexMap<u64, bool>,
    listeners: Vec<(u64, InputsSettledListener)>,
}
/// senpi `onEmitted` listener: told the delivery id whose transcript entry was just written.
pub type EmittedListener = Arc<dyn Fn(&str) + Send + Sync>;
/// senpi `onAdmitted` listener (senpi#7610): told the delivery a turn may now take, at admission and before any turn does. Once per delivery id; never for a refused one.
pub type AdmittedListener = Arc<dyn Fn(&str, &str) + Send + Sync>;
#[derive(Clone, Default)]
pub struct ExternalAdmission {
    input: Arc<Mutex<InputState>>,
    ledger: Arc<Mutex<AdmissionLedger>>,
    emitted_listeners: Arc<Mutex<Vec<(u64, EmittedListener)>>>,
    next_emitted_listener: Arc<std::sync::atomic::AtomicU64>,
    admitted_listeners: Arc<Mutex<Vec<(u64, AdmittedListener)>>>,
    next_admitted_listener: Arc<std::sync::atomic::AtomicU64>,
    /// The provider scope this session was made in; none where sessions have none, as in the terminal
    /// (senpi#10150).
    scope: Option<maho_ai::node::provider_scope::ProviderScope>,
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
    /// Removes this hold without firing `on_inputs_settled` yet; returns whether the removal
    /// emptied the hold table so the caller can notify once paired guards release.
    pub fn end_quietly(&self) -> bool {
        let mut s = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = s.holds.shift_remove(&self.id).is_some();
        changed && s.holds.is_empty()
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
                s.listeners
                    .iter()
                    .map(|(_, l)| l.clone())
                    .collect::<Vec<_>>()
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
    /// senpi#10150: the scope is captured where the session is made, so a delivery that arrives through
    /// another session's connection still starts its turn in this one's scope.
    pub fn in_active_scope() -> Self {
        Self {
            scope: maho_ai::node::provider_scope::active_provider_scope(),
            ..Self::default()
        }
    }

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

    /// senpi `hasPendingDeliveries`: a queued or restored delivery is still waiting.
    pub fn has_pending_deliveries(&self) -> bool {
        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ledger.pending.values().any(|lane| !lane.is_empty()) {
            return true;
        }
        ledger.restored.values().any(|owned| owned())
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
    /// Returns the id `remove_inputs_settled` takes.
    pub fn on_inputs_settled(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let mut s = self
            .input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        s.next += 1;
        let id = s.next;
        s.listeners.push((id, listener));
        id
    }
    pub fn remove_inputs_settled(&self, id: u64) {
        self.input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .listeners
            .retain(|(listener, _)| *listener != id);
    }
    pub fn notify_inputs_settled(&self) {
        let listeners = {
            let s = self
                .input
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !s.holds.is_empty() {
                return;
            }
            s.listeners
                .iter()
                .map(|(_, l)| l.clone())
                .collect::<Vec<_>>()
        };
        for l in listeners {
            l();
        }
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
    /// Test fixture with no hold, no cap and no held line; production calls [`ExternalAdmission::admit_with_position`], so this bypasses the cap, duplicate check and position (senpi#7628/#7588/#7138).
    #[cfg(test)]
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

    /// Test shorthand for [`ExternalAdmission::admit_with_position`] without the ownership gate.
    #[cfg(test)]
    pub fn admit_holding(
        &self,
        input: &Value,
        busy: bool,
        held_by: &[String],
        held_peer_deliveries: &dyn Fn() -> Vec<String>,
        engine_turn_cap: Option<Value>,
        deliver: impl FnOnce(Value, &str) -> Result<(), String>,
    ) -> Result<Value, String> {
        self.admit_with_position(
            input,
            &json!({}),
            busy,
            held_by,
            None,
            held_peer_deliveries,
            engine_turn_cap,
            deliver,
        )
    }

    /// Admission with the full receipt context (senpi#7588/#7628/#7138/#7610/#7490): `held_by` names the holds
    /// keeping a start from running, `held_peer_deliveries` is the line read under the ledger lock,
    /// `engine_turn_cap` the cap. A delivery admitted here is also noted (`delivery_note`), so a prompt reusing its
    /// id while the engine still holds it is answered as that delivery by the RPC client-admission ledger.
    /// What a delivery starts belongs to this session, wherever it arrived: in another one's, perhaps
    /// closed, scope (senpi#10150).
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
        // SAFETY-DIVERGENCE(senpi packages/coding-agent/src/core/external-admission.ts): upstream `admit`
        // runs in the caller's provider scope when its own scope is not active (`scope?.state !== "active"`
        // → `admitHere`); mhc never falls back to the caller's scope, so a closed own scope refuses the
        // delivery instead of starting a turn in another session's provider scope (docs/divergences.md
        // SCOPE-CLOSED-DELIVERY).
        let Some(scope) = self.scope.as_ref() else {
            return self.admit_with_position_here(
                input,
                editor,
                busy,
                held_by,
                accept,
                held_peer_deliveries,
                engine_turn_cap,
                deliver,
            );
        };
        maho_ai::node::provider_scope::run_with_provider_scope(scope, || {
            self.admit_with_position_here(
                input,
                editor,
                busy,
                held_by,
                accept,
                held_peer_deliveries,
                engine_turn_cap,
                deliver,
            )
        })
        .unwrap_or_else(|error| Err(error.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_with_position_here(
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
        // A reservation placeholder is this caller's lane, not an admission. Counting it would suppress the `on_admitted` announcement of the delivery reserving it (senpi#7610).
        let already_pending = l.pending.get(id).is_some_and(|lane| !lane.is_empty());
        let current = l.epochs.current();
        let result = |kind: &str, epoch: u64| json!({"kind":kind,"turn_epoch":epoch});
        // Read the line under the ledger lock so two admissions cannot both see the same pre-deliver snapshot and pass the cap (senpi#7628/#7588).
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
                    current,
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
            // Held notices survive a restart while this ledger starts empty, so a resend is already admitted rather than held and shown twice (senpi#7588).
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt(
                "already_admitted",
                current,
                position,
                held_by,
                None,
            ));
        }
        // Nothing is written past the cap every entry point shares, so the sender keeps the delivery (senpi#7628): a paused session holds at most `MAX_HELD_PEER_DELIVERIES`.
        let held_line = held_line_len(&held_peer_deliveries, &l);
        if held_line >= crate::engine_turn_hold_notices::MAX_HELD_PEER_DELIVERIES {
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt(
                "held_deliveries_full",
                current,
                position,
                &[],
                None,
            ));
        }
        if gate["can_admit"] != true {
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt("held_draft", current, position, held_by, None));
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
        // A `start` whose run has not begun opens `epochs.next()` and is what a later delivery or
        // steer naming that turn joins (senpi#7461, senpi#7478, senpi#7481). A capped or held
        // delivery opened no run, so only a `"start"` lane produces a pending start turn.
        let pending_start_turn = l
            .pending
            .values()
            .any(|lane| lane == "start")
            .then(|| l.epochs.next());
        if let Some(expected) = input.get("expected_turn_id") {
            let matches_current = expected.as_u64() == Some(current);
            let matches_pending_start =
                pending_start_turn.is_some() && expected.as_u64() == pending_start_turn;
            if !matches_current && !matches_pending_start {
                let position = position_of(id, &held_peer_deliveries, &l);
                return Ok(receipt("turn_conflict", current, position, &[], None));
            }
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
                    let position = position_of(id, &held_peer_deliveries, &l);
                    return Ok(receipt("turn_conflict", current, position, &[], None));
                }
                Some(epoch)
            }
        };
        // A notice takes no turn (senpi#7964): there is no turn to name, start, join or reserve, so no hold or cap keeps
        // it. It is written into the transcript without a run - at once on an idle session, at the running run's next
        // tool boundary otherwise - and the next turn, whatever starts it, reads it.
        if input["deliverAs"] == "notice" {
            let message = delivery_message(input);
            l.claim(id, "notice");
            let epoch = l.epochs.current();
            let position = position_of(id, &held_peer_deliveries, &l);
            // Drop the ledger lock before announcing: a listener may read or re-enter the ledger.
            drop(l);
            if !already_pending {
                self.announce_admitted(id, input["text"].as_str().unwrap_or_default());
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
            self.note_admitted(id, input, false);
            return Ok(
                json!({"kind":"queued","turn_epoch":epoch,"queue_position":position,"holds":[]}),
            );
        }
        // The caller's streaming state alone: a start whose run has not begun is not a running turn (senpi#7461).
        let run_active = busy;
        if reserved.is_some() && (run_active || pending_start_turn.is_some()) {
            // senpi's `busy` answer: nothing was delivered, and the sender sends again once idle. A reserved
            // start never joins or queues into an active or already-opening run (omo#15871).
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt("busy", current, position, &[], None));
        }
        if reserved.is_some() && (!held_by.is_empty() || engine_turn_cap.is_some()) {
            // A held or capped session answers `busy` for a reserved start rather than joining a held run.
            let position = position_of(id, &held_peer_deliveries, &l);
            return Ok(receipt("busy", current, position, held_by, engine_turn_cap));
        }
        let reserved_start = reserved;
        // A start a cap keeps from opening a run records none and names the cap that stopped it (senpi#7138).
        let capped = !run_active
            && pending_start_turn.is_none()
            && reserved_start.is_none()
            && input["whenIdle"] != "queue"
            && held_by.is_empty()
            && engine_turn_cap.is_some();
        // Row 75 review: a reserved start runs even when the caller said whenIdle:"queue" - the
        // reservation is the caller's own promise that a run starts at that number.
        let start_reserved =
            !run_active && (reserved_start.is_some() || input["whenIdle"] != "queue");
        let mut answer_epoch = current;
        let (kind, lane, pending_lane, held) = if capped {
            ("held", "start", "capped", true)
        } else if start_reserved {
            if !held_by.is_empty() {
                // Held: a live hold takes precedence over joining a pending start so a Stop/interrupt
                // landing before the run starts is never bypassed as `steered`.
                ("held", "start", "held", true)
            } else if let Some(start_turn) = pending_start_turn {
                // This delivery joins the admitted start's first request, so messages sent together arrive
                // in one turn (senpi#7461, senpi#7478). Upstream answers `steered` with the turn it opens.
                answer_epoch = start_turn;
                ("steered", "steer", "steer", false)
            } else {
                if let Some(reserved) = reserved_start {
                    l.epochs.start_at(reserved);
                }
                // senpi#7481: an admitted start answers with the turn it opens, not the one before it.
                answer_epoch = l.epochs.next();
                ("started", "start", "start", false)
            }
        } else if run_active && input["deliverAs"] == "steer" {
            if input.get("expected_turn_id").is_none() {
                let position = position_of(id, &held_peer_deliveries, &l);
                return Ok(receipt("turn_conflict", current, position, &[], None));
            }
            ("steered", "steer", "steer", false)
        } else {
            let queued_lane = if run_active || pending_start_turn.is_some() {
                "followUp"
            } else {
                input["deliverAs"].as_str().unwrap_or("followUp")
            };
            ("queued", queued_lane, queued_lane, false)
        };
        let message = delivery_message(input);
        // Recorded before delivery so a concurrent admission sees this id and cannot pass the cap on the same snapshot (senpi#7628); the announcement comes before any turn work it starts.
        l.claim(id, pending_lane);
        let position = position_of(id, &held_peer_deliveries, &l);
        // Drop the ledger lock before announcing: a listener reaches the session and may re-enter admission.
        drop(l);
        // senpi `admit`: a delivery in the pending set is announced once, before any turn takes it (senpi#7610), so the announcement precedes `deliver` even when delivery starts a turn.
        if !already_pending {
            self.announce_admitted(id, input["text"].as_str().unwrap_or_default());
        }
        // senpi#7890 review: a failed delivery must not leave the reserved number claimed, or the next run
        // would begin at it and every later reservation would conflict. The lane is dropped first, then the
        // start refused on failure.
        if let Err(error) = deliver(message, lane) {
            let mut l = self
                .ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            l.pending.shift_remove(id);
            if kind == "started" && reserved_start.is_some() {
                l.epochs.clear_start_at();
            }
            return Err(error);
        }
        self.note_admitted(id, input, matches!(kind, "started" | "steered"));
        if held {
            let mut answer = json!({"kind": "held", "holds": held_by, "turn_epoch": answer_epoch});
            if capped {
                answer["holds"] = json!([]);
                answer["engine_turn_cap"] = engine_turn_cap.clone().unwrap_or(Value::Null);
            }
            answer["queue_position"] = position;
            Ok(answer)
        } else {
            let mut answer = result(kind, answer_epoch);
            answer["queue_position"] = position;
            answer["holds"] = json!([]);
            Ok(answer)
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
        // Lane placeholder: `admit_with_position` replaces it below with the real lane,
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

    /// senpi `position(id)`: the 1-based place of `delivery_id` in the line a resume takes, with that line's length, or
    /// `None` when it does not wait. Only the place and the count are reported, never another sender's identity.
    pub fn position(
        &self,
        delivery_id: &str,
        held_peer_deliveries: &dyn Fn() -> Vec<String>,
    ) -> Option<(usize, usize)> {
        self.release_restored();
        let l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let line = held_line(&held_peer_deliveries(), &l);
        let index = line.iter().position(|id| id == delivery_id)?;
        Some((index + 1, line.len()))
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

    /// senpi `onAdmitted` (senpi#7610): a delivery entered the runtime (started, queued, steered or held), reported once per id, never for a refusal, with no ledger lock held.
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
            // A start capped or held never opened a run, so once it settles it queues behind the next turn like any other start (senpi#7138).
            if matches!(lane.as_str(), "start" | "capped" | "held") {
                *lane = "followUp".into();
            }
        }
    }
    /// Cleared carriers are no longer held; custody not yet enqueued for recovery still owns its delivery, and a
    /// notice is in no queue a clear empties: it is still written, so it stays held until then (senpi#7964).
    pub fn drop_queued(&self) {
        self.drop_queued_except(&[]);
    }

    /// Drop queued lanes except `keep` (senpi#7513): a delivery whose custody was retained before its
    /// positive receipt survives an unload, so its lane stays pending and replays on the reopen.
    pub fn drop_queued_except(&self, keep: &[String]) {
        self.release_restored();
        let mut l = self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        l.pending.retain(|id, lane| {
            lane == "start" || lane == "notice" || keep.iter().any(|held| held == id)
        });
    }
}
// The line a resume takes: the held deliveries, oldest first, then this process's pending ones the snapshot did not name (senpi#7588). The cap counts it, so each id appears at most once.
fn held_line(held_peer_deliveries: &[String], ledger: &AdmissionLedger) -> Vec<String> {
    let mut ordered: Vec<String> =
        Vec::with_capacity(held_peer_deliveries.len() + ledger.pending.len());
    for id in held_peer_deliveries {
        if !ordered.contains(id) {
            ordered.push(id.clone());
        }
    }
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

/// senpi `position(id)`: the 1-based place of `id` in the line, or `null`. The line is the held deliveries a resume takes, oldest first, then the pending ones, a held one keeping its place where `pending` lost it (senpi#7588). Only that place is reported, never another sender's identity.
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

    /// senpi#9235: a disposed endpoint takes its listener off the session, which outlives it.
    #[test]
    fn a_removed_inputs_settled_listener_is_dropped_and_not_called() {
        let a = ExternalAdmission::default();
        let held = Arc::new(());
        let observed = Arc::clone(&held);
        let id = a.on_inputs_settled(Arc::new(move || {
            let _keep = &observed;
            panic!("a removed listener is not called");
        }));

        a.remove_inputs_settled(id);
        a.begin_input(true, false).end();
        a.notify_inputs_settled();

        assert_eq!(Arc::strong_count(&held), 1);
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

    const CAP: usize = crate::engine_turn_hold_notices::MAX_HELD_PEER_DELIVERIES;

    fn delivery(id: &str) -> Value {
        json!({"delivery_id":id,"text":"hi","deliverAs":"followUp"})
    }

    /// senpi#7610: `external_message_admitted` fires once per admitted delivery, before any turn takes it.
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
        // A delivery refused for being past the held cap enters nothing, so it is never announced either.
        let held: Vec<String> = (0..CAP).map(|n| format!("held-{n}")).collect();
        assert_eq!(
            admission
                .admit_holding(
                    &delivery("past-cap"),
                    false,
                    &[],
                    &|| held.clone(),
                    None,
                    |_, _| { panic!("refused") }
                )
                .expect("admit")["kind"],
            "held_deliveries_full"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("d".to_owned(), "hi".to_owned())],
            "a refusal is never announced"
        );
    }

    /// A reservation placeholder is the caller's own lane, not an admission: admitting under it still announces once.
    #[test]
    fn a_reserved_placeholder_is_not_an_existing_admission() {
        let admission = ExternalAdmission::default();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let _subscription = admission.on_admitted(Arc::new(move |id: &str, _: &str| {
            recorded.lock().unwrap().push(id.to_owned());
        }));
        assert_eq!(
            admission.reserve_admission("d", || true),
            ReserveOutcome::Reserved
        );
        let admitted = admission
            .admit_with_position(
                &delivery("d"),
                &json!({}),
                false,
                &[],
                Some(&|| true),
                &|| Vec::new(),
                None,
                |_, _| Ok(()),
            )
            .expect("admit");
        assert_eq!(admitted["kind"], "started");
        assert_eq!(*seen.lock().unwrap(), vec!["d".to_owned()]);
    }

    /// A delivery arriving before an admitted start's run begins joins that turn, and both the start
    /// and the join answer with the turn the start opens (senpi#7461/#7478/#7481), including on a
    /// brand-new epoch-0 session and for a steer explicitly naming that upcoming turn.
    #[test]
    fn a_delivery_joins_a_start_whose_run_has_not_begun() {
        // Epoch 0 (no prior begin_turn): d1 opens turn 1 and d2 joins turn 1 instead of double-starting.
        let fresh = ExternalAdmission::default();
        let first_zero = fresh
            .admit(&delivery("z1"), &json!({}), false, |_, lane| {
                assert_eq!(lane, "start");
                Ok(())
            })
            .expect("first at epoch 0");
        assert_eq!(first_zero["kind"], "started");
        assert_eq!(first_zero["turn_epoch"], 1);
        let joined_zero = fresh
            .admit(&delivery("z2"), &json!({}), false, |_, lane| {
                assert_eq!(lane, "steer", "epoch-0 join steers the pending start");
                Ok(())
            })
            .expect("second at epoch 0");
        assert_eq!(joined_zero["kind"], "steered");
        assert_eq!(joined_zero["turn_epoch"], 1);

        // Epoch 1 -> start opens turn 2; steer naming expected_turn_id=2 is accepted before begin_turn,
        // while a mismatched expected_turn_id still conflicts.
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        let first = admission
            .admit(&delivery("d1"), &json!({}), false, |_, lane| {
                assert_eq!(lane, "start");
                Ok(())
            })
            .expect("first");
        assert_eq!(first["kind"], "started");
        assert_eq!(first["turn_epoch"], 2, "start answers the turn it opens");
        let conflict = admission
            .admit(
                &json!({"delivery_id":"bad","text":"wrong","deliverAs":"steer","expected_turn_id":99}),
                &json!({}),
                false,
                |_, _| panic!("mismatched turn must not deliver"),
            )
            .expect("conflict");
        assert_eq!(conflict["kind"], "turn_conflict");
        let joined = admission
            .admit(
                &json!({"delivery_id":"d2","text":"join","deliverAs":"steer","expected_turn_id":2}),
                &json!({}),
                false,
                |_, lane| {
                    assert_eq!(lane, "steer", "a joined delivery steers the pending start");
                    Ok(())
                },
            )
            .expect("second");
        assert_eq!(
            joined["kind"], "steered",
            "a join is the steer kind upstream answers"
        );
        assert_eq!(joined["turn_epoch"], 2, "the run the start opens");
    }

    /// Pending-start interactions with holds, caps, and whenIdle=queue (senpi#7461/#7481 review).
    #[test]
    fn pending_start_respects_holds_allows_capped_join_and_queues_when_asked() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        let started = admission
            .admit(&delivery("d1"), &json!({}), false, |_, lane| {
                assert_eq!(lane, "start");
                Ok(())
            })
            .expect("start");
        assert_eq!(started["kind"], "started");
        assert_eq!(started["turn_epoch"], 2);

        // A live hold takes precedence over joining a pending start.
        let held = admission
            .admit_holding(
                &delivery("d-held"),
                false,
                &["session_hold".into()],
                &|| Vec::new(),
                None,
                |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                },
            )
            .expect("held");
        assert_eq!(held["kind"], "held");
        assert_eq!(held["holds"], json!(["session_hold"]));

        // An engine-turn cap does not block joining an already-admitted start (no new turn is opened).
        let cap = json!({"reason":"engine_turn_cap","limit":1});
        let joined_under_cap = admission
            .admit_holding(
                &delivery("d-cap"),
                false,
                &[],
                &|| Vec::new(),
                Some(cap),
                |_, lane| {
                    assert_eq!(lane, "steer");
                    Ok(())
                },
            )
            .expect("join under cap");
        assert_eq!(joined_under_cap["kind"], "steered");
        assert_eq!(joined_under_cap["turn_epoch"], 2);

        // whenIdle="queue" queues as followUp instead of joining as steer.
        let queued = admission
            .admit(
                &json!({"delivery_id":"d-q","text":"later","deliverAs":"steer","whenIdle":"queue"}),
                &json!({}),
                false,
                |_, lane| {
                    assert_eq!(lane, "followUp");
                    Ok(())
                },
            )
            .expect("queued");
        assert_eq!(queued["kind"], "queued");
        assert_eq!(queued["turn_epoch"], 1);
    }

    /// A cap withholds the RUN, not the write: the delivery is recorded `capped`, names its cap, and is delivered.
    #[test]
    fn a_capped_start_names_its_cap_and_opens_no_run() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        let cap = json!({"reason":"engine_turn_cap","limit":1});
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&written);
        let capped = admission
            .admit_holding(
                &delivery("d1"),
                false,
                &[],
                &|| Vec::new(),
                Some(cap.clone()),
                {
                    move |_, lane| {
                        recorded.lock().unwrap().push(lane.to_owned());
                        Ok(())
                    }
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
        // It stays held under its own lane until the turn settles.
        admission.observe_run_settled();
        assert_eq!(admission.list()["pending"], json!(["d1"]));
        assert_eq!(
            admission
                .admit(&delivery("d1"), &json!({}), false, |_, _| panic!(
                    "still held"
                ))
                .expect("retry")["kind"],
            "already_admitted"
        );
    }

    /// (review #4) The receipt kinds the older tests do not reach still carry `queue_position` and `holds`.
    #[test]
    fn every_receipt_carries_queue_position_and_holds() {
        let admission = ExternalAdmission::default();
        admission.begin_turn();
        // A steer naming no turn is refused before any lane is written.
        let steerless = admission
            .admit(
                &json!({"delivery_id":"s","text":"hi","deliverAs":"steer"}),
                &json!({}),
                true,
                |_, _| panic!("refused"),
            )
            .expect("refused");
        assert_eq!(steerless["kind"], "turn_conflict");
        assert_eq!(steerless["queue_position"], Value::Null);
        assert_eq!(steerless["holds"], json!([]));
        // A full line writes nothing.
        let held: Vec<String> = (0..CAP).map(|n| format!("h-{n}")).collect();
        let full = admission
            .admit_holding(
                &delivery("z"),
                false,
                &[],
                &|| held.clone(),
                None,
                |_, _| panic!("full"),
            )
            .expect("full");
        assert_eq!(full["kind"], "held_deliveries_full");
        assert_eq!(full["queue_position"], Value::Null);
        assert_eq!(full["holds"], json!([]));
        assert_eq!(admission.list()["pending"], json!([]));
        // A held-notice resend names its place and hold (senpi#7588).
        let resend = admission
            .admit_holding(
                &json!({"delivery_id":"n-old","text":"again","deliverAs":"notice"}),
                false,
                &["session_hold".to_owned()],
                &|| vec!["n-old".to_owned()],
                None,
                |_, _| panic!("no redelivery"),
            )
            .expect("resend");
        assert_eq!(resend["kind"], "already_admitted");
        assert_eq!(resend["queue_position"], 1);
        assert_eq!(resend["holds"], json!(["session_hold"]));
    }

    /// (review #6) Two admissions racing on one snapshot cannot both pass the cap: one critical section reads the line, decides and records, so the second sees a full line.
    #[test]
    fn concurrent_admissions_cannot_both_pass_the_cap() {
        use std::sync::Barrier;
        let admission = Arc::new(ExternalAdmission::default());
        let held: Vec<String> = (0..CAP - 1).map(|n| format!("h-{n}")).collect();
        let barrier = Arc::new(Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|n| {
                let (admission, held, barrier) = (admission.clone(), held.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let input =
                        json!({"delivery_id":format!("d-{n}"),"text":"hi","deliverAs":"followUp"});
                    barrier.wait();
                    admission
                        .admit_holding(&input, false, &[], &|| held.clone(), None, |_, _| Ok(()))
                        .expect("admit")
                })
            })
            .collect();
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
            "exactly one admission takes the last slot: {kinds:?}"
        );
        // The line is exactly the cap, never the cap plus one.
        assert_eq!(admission.list()["pending"].as_array().unwrap().len(), 1);
        // The admitted delivery sits at the end of the line the snapshot named: 63 held deliveries, so the 64th place is the last one the cap allows.
        assert_eq!(
            results
                .iter()
                .filter(|r| r["kind"] != "held_deliveries_full")
                .map(|r| r["queue_position"].clone())
                .collect::<Vec<_>>(),
            vec![json!(CAP)]
        );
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

    /// senpi#7590: a pending id answers its own place, not the tail, and an id that does not wait has none.
    #[test]
    fn position_names_the_ids_own_place_and_the_length_of_its_line() {
        let admission = ExternalAdmission::default();
        let none = || Vec::<String>::new();
        for id in ["a", "b"] {
            let input = json!({"delivery_id":id,"text":"queued","deliverAs":"followUp"});
            let queued = admission
                .admit_holding(&input, true, &[], &none, None, |_, _| Ok(()))
                .expect("queued");
            assert_eq!(queued["kind"], "queued");
        }
        assert_eq!(admission.position("a", &none), Some((1, 2)));
        assert_eq!(admission.position("b", &none), Some((2, 2)));
        assert_eq!(admission.position("c", &none), None);
    }

    /// senpi#7590: after a restart the held notices still name the waiting deliveries while this ledger starts empty;
    /// they keep their places, and a new held delivery waits behind them.
    #[test]
    fn held_deliveries_keep_their_places_across_a_restart() {
        let admission = ExternalAdmission::default();
        let held = || vec!["a".to_owned(), "b".to_owned()];
        let holds = vec!["session_hold".to_owned()];
        assert_eq!(admission.position("b", &held), Some((2, 2)));
        let third = json!({"delivery_id":"c","text":"c","deliverAs":"followUp"});
        let answer = admission
            .admit_holding(&third, false, &holds, &held, None, |_, _| Ok(()))
            .expect("held");
        assert_eq!(answer["kind"], "held");
        assert_eq!(answer["queue_position"], 3);
        assert_eq!(admission.position("c", &held), Some((3, 3)));
        assert_eq!(admission.position("a", &held), Some((1, 3)));
    }

    #[test]
    fn held_sessions_answer_held_with_holds_without_marking_the_session_busy() {
        let admission = ExternalAdmission::default();
        let holds = vec!["session_hold".to_owned()];
        let first = json!({"delivery_id":"d1","text":"hi","deliverAs":"followUp"});
        let second = json!({"delivery_id":"d2","text":"hi 2","deliverAs":"followUp"});
        assert_eq!(
            admission
                .admit_holding(&first, false, &holds, &|| Vec::new(), None, |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                })
                .expect("first held"),
            json!({"kind": "held", "holds": ["session_hold"], "turn_epoch": 0, "queue_position": 1})
        );
        let dup = admission
            .admit_holding(&first, false, &holds, &|| Vec::new(), None, |_, _| {
                panic!("dup")
            })
            .expect("dup");
        assert_eq!(dup["kind"], "already_admitted");
        assert_eq!(dup["holds"], json!(["session_hold"]));
        assert_eq!(dup["queue_position"], 1);
        assert_eq!(
            admission
                .admit_holding(&second, false, &holds, &|| Vec::new(), None, |_, lane| {
                    assert_eq!(lane, "start");
                    Ok(())
                })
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
        let dup = admission.admit_holding(&input, false, &[], &|| Vec::new(), None, |_, _| {
            delivered_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let dup = dup.expect("duplicate");
        assert_eq!(dup["kind"], "already_admitted");
        // The reservation is a place in the line, so the duplicate is answered with it (senpi#7588/#7590).
        assert_eq!(dup["queue_position"], 1);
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

    /// senpi#10150: a delivery's turn runs in its own session's provider scope, not in the one it
    /// arrived in, also when it came in through a connection that a closed session had opened.
    #[test]
    fn a_delivery_runs_in_its_own_sessions_provider_scope() {
        use maho_ai::node::provider_scope::{
            ProviderScope, active_provider_scope, run_with_provider_scope,
        };
        let own = ProviderScope::new();
        let admission =
            run_with_provider_scope(&own, ExternalAdmission::in_active_scope).expect("own scope");
        let gateway = ProviderScope::new();
        let answer = run_with_provider_scope(&gateway, || {
            admission.admit(
                &json!({"delivery_id":"peer-1","text":"hello"}),
                &json!({}),
                false,
                |_message, lane| {
                    assert_eq!(lane, "start");
                    assert!(
                        active_provider_scope().is_some_and(|scope| scope.ptr_eq(&own)),
                        "the turn runs in the scope the gateway opened"
                    );
                    Ok(())
                },
            )
        })
        .expect("gateway scope");
        assert_eq!(answer.expect("admit")["kind"], "started");
    }

    /// senpi#10150: a closed own scope refuses the delivery instead of starting its turn in the provider
    /// scope it arrived through (docs/divergences.md SCOPE-CLOSED-DELIVERY).
    #[test]
    fn a_delivery_whose_own_scope_closed_never_runs_in_the_callers_scope() {
        use maho_ai::node::provider_scope::{
            ProviderScope, active_provider_scope, run_with_provider_scope,
        };
        let own = ProviderScope::new();
        let admission =
            run_with_provider_scope(&own, ExternalAdmission::in_active_scope).expect("own scope");
        own.close();
        let gateway = ProviderScope::new();
        let delivered = std::cell::Cell::new(false);
        let answer = run_with_provider_scope(&gateway, || {
            admission.admit(
                &json!({"delivery_id":"peer-1","text":"hello"}),
                &json!({}),
                false,
                |_message, _lane| {
                    delivered.set(true);
                    Ok(())
                },
            )
        })
        .expect("gateway scope");
        assert_eq!(answer, Err("Provider scope is closed".to_owned()));
        assert!(!delivered.get(), "the closed session's delivery never ran");
        assert!(
            active_provider_scope().is_none(),
            "the gateway scope is not left behind"
        );
    }

    /// senpi#10150: a gateway scope that closed as the delivery arrived does not keep an active own
    /// scope from starting its turn, and the turn runs in the own scope (not the closed gateway's).
    #[test]
    fn an_active_own_scope_runs_when_the_gateway_scope_closed() {
        use maho_ai::node::provider_scope::{
            ProviderScope, active_provider_scope, run_with_provider_scope,
        };
        let own = ProviderScope::new();
        let admission =
            run_with_provider_scope(&own, ExternalAdmission::in_active_scope).expect("own scope");
        let gateway = ProviderScope::new();
        let answer = run_with_provider_scope(&gateway, || {
            gateway.close();
            admission.admit(
                &json!({"delivery_id":"peer-2","text":"hello"}),
                &json!({}),
                false,
                |_message, lane| {
                    assert_eq!(lane, "start");
                    assert!(
                        active_provider_scope().is_some_and(|scope| scope.ptr_eq(&own)),
                        "the turn runs in the session's own scope, not the closed gateway's"
                    );
                    Ok(())
                },
            )
        })
        .expect("gateway scope");
        assert_eq!(answer.expect("admit")["kind"], "started");
    }
}
