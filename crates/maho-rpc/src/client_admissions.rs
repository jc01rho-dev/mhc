//! The durable client-input admission ledger (senpi `rpc/client-admissions.ts`). One ledger per loaded
//! session; the transcript, not an attachment or request id, owns its history: every receipt is a
//! `rpc_client_message_admission` custom entry, and the newest entry per `clientMessageId` wins on read.
//!
//! The session is reached through [`EffectSession`]; the host adapter forwards the session events the
//! ledger observes to [`ClientAdmissions::observe`].
use crate::client_admission_record::{
    AdmissionDisposition, AdmissionState, CLIENT_ADMISSION_ENTRY, ClientAdmissionRecord,
    ClientMessageIdConflict, HOST_MINTED_ID_PREFIX, PreparedAdmissionInput, admission_snapshot,
    client_input_fingerprint, parse_client_admission_record,
};
use crate::effect_outcome_copy::{effect_outcomes, turn_error_outcome};
use crate::effect_record::{EffectActor, EffectOutcome, EffectOutcomeKind};
use crate::effect_session::{EffectSession, EffectSessionEvent};
use crate::effect_status::project_admission;
use crate::session_effect_status::note_session_effect;
use futures::future::BoxFuture;
use maho_ai::utils::abort::AbortSignal;
use maho_core::external_admission::{message_digest, raw_delivery_id};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// One admission book entry for a delivery (senpi `DeliveryAdmission`, senpi#7490): the digest its message is
/// compared by, and whether it started a turn or still waits. The engine's turn id is not here: this ledger's
/// admission records carry none to answer it with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryAdmission {
    pub digest: String,
    pub started: bool,
}

/// The deliveries a transcript holds, by raw id (senpi `writtenDeliveriesOf`, senpi#7490). A held notice is
/// queued; a written delivery is started and replaces a queued entry, and otherwise the first entry under an id
/// stays. A key that is only an origin prefix names no id and is skipped.
pub fn written_deliveries_of(entries: &[Value]) -> HashMap<String, DeliveryAdmission> {
    let mut book: HashMap<String, DeliveryAdmission> = HashMap::new();
    for entry in entries {
        if entry["type"] == "custom" && entry["customType"] == "session-notice" {
            for (ledger_id, message) in
                maho_core::engine_turn_hold_notices::held_notice_peer_deliveries(&entry["data"])
            {
                let id = raw_delivery_id(&ledger_id);
                if id.is_empty() || book.contains_key(id) {
                    continue;
                }
                if let Some(content) = message["content"].as_str() {
                    book.insert(id.to_owned(), written_admission(content, false));
                }
            }
        } else if entry["type"] == "custom_message"
            && entry["customType"]
                == maho_core::extensions::session_control_types::SESSION_CONTROL_DELIVERY_TYPE
            && maho_core::extensions::session_control_types::is_session_control_delivery_details(
                &entry["details"],
            )
        {
            let id = raw_delivery_id(entry["details"]["delivery_id"].as_str().unwrap_or_default());
            let already_started = book.get(id).is_some_and(|prior| prior.started);
            if !id.is_empty()
                && !already_started
                && let Some(content) = entry["content"].as_str()
            {
                book.insert(id.to_owned(), written_admission(content, true));
            }
        }
    }
    book
}

/// senpi `writtenAdmission` (admission-id-book.ts): the admission a written delivery's message answers with.
fn written_admission(content: &str, started: bool) -> DeliveryAdmission {
    DeliveryAdmission {
        digest: message_digest(content, None),
        started,
    }
}

/// senpi `deliveryUnder` (senpi#7490): the delivery admitted under raw `id`. The engine's note answers while it
/// still holds the delivery, else the transcript does; a delivery noted as waiting that the transcript now records
/// as started answers as started, since the note is the older word.
pub fn delivery_under(
    session: &dyn EffectSession,
    id: &str,
    written: &HashMap<String, DeliveryAdmission>,
) -> Option<DeliveryAdmission> {
    let written = written.get(id);
    match (session.admitted_delivery(id), written) {
        (Some(noted), Some(written)) if written.started && !noted.started => Some(written.clone()),
        (Some(noted), _) => Some(noted),
        (None, written) => written.cloned(),
    }
}

/// The client (and abort effect) an `abortedBy` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientAbort {
    pub connection_id: String,
    pub effect_id: Option<String>,
    /// Identity token: `forget_abort` forgets only the abort it was handed.
    token: u64,
}

/// The identity to stamp on the input, and the two moments the caller reports.
#[derive(Clone)]
pub struct AdmissionHooks {
    pub client_message_id: Option<String>,
    pub client_turn_id: Option<String>,
    admissions: Option<Arc<ClientAdmissions>>,
    base: Option<ClientAdmissionRecord>,
}

impl AdmissionHooks {
    /// The input went to a queue: persist it as `queued` with the prepared content.
    pub fn queued(&self, prepared: PreparedAdmissionInput) {
        if let (Some(admissions), Some(base)) = (&self.admissions, &self.base) {
            if admissions.record(&base.client_message_id).is_some() {
                return;
            }
            admissions.save(ClientAdmissionRecord {
                disposition: AdmissionDisposition::Queued,
                state: AdmissionState::Queued { prepared },
                ..base.clone()
            });
        }
    }

    /// The input was accepted with `disposition`; returns the admission snapshot answered to the client.
    pub fn accepted(&self, disposition: AdmissionDisposition) -> Option<Value> {
        let (admissions, base) = (self.admissions.as_ref()?, self.base.as_ref()?);
        let existing = admissions.record(&base.client_message_id);
        let record = existing.clone().unwrap_or_else(|| ClientAdmissionRecord {
            disposition,
            state: if disposition == AdmissionDisposition::Handled {
                AdmissionState::Completed { outcome: None }
            } else {
                AdmissionState::Running
            },
            ..base.clone()
        });
        if existing.is_none() {
            admissions.save(record.clone());
        }
        Some(admission_snapshot(&record))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdmitError {
    #[error(transparent)]
    Conflict(#[from] ClientMessageIdConflict),
    #[error("{0}")]
    Failed(String),
}

type PendingResult = Option<Result<Value, AdmitError>>;

type PendingMap = HashMap<String, (String, tokio::sync::watch::Receiver<PendingResult>)>;

#[derive(Default)]
struct LedgerState {
    records: HashMap<String, ClientAdmissionRecord>,
    pending: PendingMap,
    restoring: bool,
    turn_outcome: Option<EffectOutcome>,
    turn_aborted_by: Option<EffectActor>,
    last_abort: Option<ClientAbort>,
    next_abort_token: u64,
}

/// The owner's reservation of one `clientMessageId`. Dropping it (the owner finished, or its future was
/// cancelled) frees the id; a cancelled owner publishes a failure so its joiners do not wait forever.
struct PendingAdmission {
    admissions: Arc<ClientAdmissions>,
    client_message_id: String,
    publish: tokio::sync::watch::Sender<PendingResult>,
}

impl Drop for PendingAdmission {
    fn drop(&mut self) {
        self.publish.send_if_modified(|result| {
            if result.is_some() {
                return false;
            }
            *result = Some(Err(AdmitError::Failed(
                "RPC input admission was cancelled".into(),
            )));
            true
        });
        self.admissions
            .lock()
            .pending
            .remove(&self.client_message_id);
    }
}

pub struct ClientAdmissions {
    session: Arc<dyn EffectSession>,
    durable_session_id: String,
    state: Mutex<LedgerState>,
    /// Serializes state claims with their receipt append and status publication so transcript
    /// order always matches the ledger order.
    transitions: Mutex<()>,
    /// The restore of persisted queued input; a failure is answered by every later `admit`.
    ready: OnceLock<tokio::sync::watch::Receiver<Option<Result<(), String>>>>,
    has_identities: std::sync::atomic::AtomicBool,
}

fn registry() -> MutexGuard<'static, HashMap<String, Arc<ClientAdmissions>>> {
    static LEDGERS: OnceLock<Mutex<HashMap<String, Arc<ClientAdmissions>>>> = OnceLock::new();
    LEDGERS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ClientAdmissions {
    fn new(session: Arc<dyn EffectSession>) -> Self {
        let durable_session_id = session.durable_session_id();
        let mut records = HashMap::new();
        // senpi#7967: only the receipts are read back, never the rest of the transcript.
        for entry in session.entries_of_types(&["custom"]) {
            if entry["type"] != "custom" || entry["customType"] != CLIENT_ADMISSION_ENTRY {
                continue;
            }
            // A custom entry is opaque transcript data: one that does not parse as an admission is not one
            // and must not keep the session from opening.
            if let Some(record) = parse_client_admission_record(&entry["data"])
                && record.durable_session_id == durable_session_id
            {
                records.insert(record.client_message_id.clone(), record);
            }
        }
        // Only ids a client sent switch on event correlation; ids the host minted stay internal.
        let has_identities = records
            .values()
            .any(|record| record.host_minted != Some(true));
        let ledger = Self {
            session,
            durable_session_id,
            state: Mutex::new(LedgerState {
                records,
                restoring: true,
                ..Default::default()
            }),
            transitions: Mutex::new(()),
            ready: OnceLock::new(),
            has_identities: has_identities.into(),
        };
        // A ledger is built once per loaded session, so no turn can be live for a `running` record it reads:
        // that turn belonged to a process or load that is gone. Seal it before queued input is restored.
        let running: Vec<ClientAdmissionRecord> = ledger
            .lock()
            .records
            .values()
            .filter(|record| matches!(record.state, AdmissionState::Running))
            .cloned()
            .collect();
        for record in running {
            ledger.save(ClientAdmissionRecord {
                state: AdmissionState::Completed {
                    outcome: Some(effect_outcomes::INPUT_INTERRUPTED_BY_REOPEN.outcome()),
                },
                ..record
            });
        }
        ledger
    }

    fn lock(&self) -> MutexGuard<'_, LedgerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn current(&self) -> bool {
        self.durable_session_id == self.session.durable_session_id()
    }

    /// The ledger of `session`, built (and its queued input restored) on first use. A ledger of an earlier
    /// durable session under the same route is replaced.
    pub async fn for_session(session: &Arc<dyn EffectSession>) -> Arc<Self> {
        let ledger = Self::existing_or_new(session);
        // A failed restore is not lost: `admit` answers it to the client that sends the next input.
        let _answered_by_admit = ledger.ensure_ready().await;
        ledger
    }

    pub fn existing_or_new(session: &Arc<dyn EffectSession>) -> Arc<Self> {
        let route = session.effect_route();
        let durable = session.durable_session_id();
        let mut ledgers = registry();
        if let Some(existing) = ledgers.get(&route)
            && existing.durable_session_id == durable
        {
            return existing.clone();
        }
        // Publish the ledger before restoration emits queue events.
        let ledger = Arc::new(Self::new(session.clone()));
        ledgers.insert(route, ledger.clone());
        ledger
    }

    /// The ledger already built for `route`, if any; never builds one (that would restore queued input).
    pub fn existing(route: &str) -> Option<Arc<Self>> {
        registry().get(route).cloned()
    }

    /// The host unloaded the session behind `route`.
    pub fn forget(route: &str) {
        registry().remove(route);
    }

    /// Restored input keeps its place ahead of anything delivered after the ledger opened.
    pub async fn ensure_ready(self: &Arc<Self>) -> Result<(), String> {
        let mut ready = self
            .ready
            .get_or_init(|| {
                let (send, receive) = tokio::sync::watch::channel(None);
                let ledger = self.clone();
                tokio::spawn(async move {
                    let result = ledger.restore().await;
                    send.send_replace(Some(result));
                });
                receive
            })
            .clone();
        ready
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "RPC admission restoration was dropped".to_owned())?
            .clone()
            .expect("restoration result")
    }

    pub fn has_identities(&self) -> bool {
        self.has_identities
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Mark queued input cleared on a session whose ledger exists; never builds one.
    pub fn clear_queued_for(route: &str) {
        if let Some(ledger) = Self::existing(route) {
            ledger.clear_queued();
        }
    }

    /// senpi `sealQueuedOnReplace`: the host calls this from its before-replace hook. Only a ledger that
    /// already exists is touched.
    pub fn seal_queued_on_replace(route: &str) {
        if let Some(ledger) = Self::existing(route) {
            ledger.drop_queued_by_replace();
        }
    }

    /// The newest record for `client_message_id` in this session, for effect status queries.
    pub fn record(&self, client_message_id: &str) -> Option<ClientAdmissionRecord> {
        self.lock().records.get(client_message_id).cloned()
    }

    /// An edit of a still-queued input: its stored prepared content takes the new text, so a reopen restores
    /// what the client edited. The fingerprint stays the original send's, so a retry of that send replays.
    pub fn edit_queued_text(&self, client_message_id: &str, text: &str) {
        self.transition_if(client_message_id, |record| match &record.state {
            AdmissionState::Queued { prepared } => Some(AdmissionState::Queued {
                prepared: PreparedAdmissionInput {
                    text: text.to_owned(),
                    ..prepared.clone()
                },
            }),
            _ => None,
        });
    }

    /// Record who aborted; the returned record is the token `forget_abort` takes.
    pub fn note_abort(&self, by: EffectActor, effect_id: Option<String>) -> ClientAbort {
        let streaming = self.session.is_streaming();
        let mut state = self.lock();
        if streaming {
            state.turn_aborted_by = Some(by.clone());
        }
        state.next_abort_token += 1;
        let abort = ClientAbort {
            connection_id: by.connection_id,
            effect_id,
            token: state.next_abort_token,
        };
        state.last_abort = Some(abort.clone());
        abort
    }

    /// The client (and abort effect) that aborted the current turn, for `agent_end`/`session_abort.abortedBy`.
    pub fn aborted_by(&self) -> Option<ClientAbort> {
        self.lock().last_abort.clone()
    }

    /// A client abort that reached no turn has settled: only that abort is forgotten.
    pub fn forget_abort(&self, abort: &ClientAbort) {
        let mut state = self.lock();
        if state
            .last_abort
            .as_ref()
            .is_some_and(|last| last.token == abort.token)
        {
            state.last_abort = None;
        }
    }

    fn complete_queued(&self, outcome: &EffectOutcome) {
        if !self.current() {
            return;
        }
        let queued: Vec<String> = self
            .lock()
            .records
            .values()
            .filter(|record| matches!(record.state, AdmissionState::Queued { .. }))
            .map(|record| record.client_message_id.clone())
            .collect();
        for id in queued {
            self.transition_if(&id, |record| match &record.state {
                AdmissionState::Queued { .. } => Some(AdmissionState::Completed {
                    outcome: Some(outcome.clone()),
                }),
                _ => None,
            });
        }
    }

    /// The queues are about to be drained (`clear_queue`, `abort` or `unload_session` with `clearQueue`): give
    /// every still-queued input an honest `cleared` receipt first (senpi#3412).
    pub fn clear_queued(&self) {
        self.complete_queued(&effect_outcomes::INPUT_CLEARED.outcome());
    }

    /// The session is being replaced and its queue discarded with it.
    pub fn drop_queued_by_replace(&self) {
        self.complete_queued(&effect_outcomes::INPUT_DROPPED_BY_REPLACE.outcome());
    }

    fn end_outcome(&self, assistant_error: Option<Option<String>>) -> EffectOutcome {
        if let Some(abort_source) = self.session.current_abort_source() {
            return EffectOutcome {
                kind: EffectOutcomeKind::Aborted,
                reason: Some("aborted".into()),
                detail: Some("the turn was aborted before it finished".into()),
                action: None,
                abort_source: Some(abort_source),
                aborted_by: self.lock().turn_aborted_by.clone(),
            };
        }
        match assistant_error {
            Some(message) => turn_error_outcome(message.as_deref()),
            None => completed(),
        }
    }

    /// One forwarded session event (senpi's agent and session subscriptions).
    pub fn observe(&self, event: &EffectSessionEvent) {
        if !self.current() {
            return;
        }
        if let EffectSessionEvent::UserMessageStart { client_message_id } = event {
            // Agent listeners run before the next provider call: a consumed queue record cannot turn back
            // into a replayable queued admission.
            if let Some(id) = client_message_id {
                self.transition_if(id, |record| match &record.state {
                    AdmissionState::Queued { .. } => Some(AdmissionState::Running),
                    _ => None,
                });
            }
            return;
        }
        if self.lock().restoring {
            return;
        }
        match event {
            // A new turn: an abort noted before it belongs to nothing this turn will report.
            EffectSessionEvent::AgentStart => self.lock().last_abort = None,
            EffectSessionEvent::AgentEnd {
                will_retry: false,
                assistant_error,
            } => {
                let outcome = self.end_outcome(assistant_error.clone());
                self.lock().turn_outcome = Some(outcome);
            }
            EffectSessionEvent::AgentIdle => {
                let (outcome, running) = {
                    let mut state = self.lock();
                    let outcome = state.turn_outcome.take().unwrap_or_else(completed);
                    state.turn_aborted_by = None;
                    state.last_abort = None;
                    let running: Vec<String> = state
                        .records
                        .values()
                        .filter(|record| matches!(record.state, AdmissionState::Running))
                        .map(|record| record.client_message_id.clone())
                        .collect();
                    (outcome, running)
                };
                for id in running {
                    self.transition_if(&id, |record| match &record.state {
                        AdmissionState::Running => Some(AdmissionState::Completed {
                            outcome: Some(outcome.clone()),
                        }),
                        _ => None,
                    });
                }
            }
            EffectSessionEvent::QueueUpdate { queued_ids } => {
                let consuming = self.session.streaming_client_message_id();
                let gone: Vec<String> = self
                    .lock()
                    .records
                    .values()
                    .filter(|record| {
                        matches!(record.state, AdmissionState::Queued { .. })
                            && !queued_ids
                                .iter()
                                .any(|id| id.as_deref() == Some(record.client_message_id.as_str()))
                    })
                    .map(|record| record.client_message_id.clone())
                    .collect();
                for id in gone {
                    let consuming = consuming.as_deref() == Some(id.as_str());
                    self.transition_if(&id, |record| match &record.state {
                        AdmissionState::Queued { .. } => Some(if consuming {
                            AdmissionState::Running
                        } else {
                            AdmissionState::Completed { outcome: None }
                        }),
                        _ => None,
                    });
                }
            }
            _ => {}
        }
    }

    async fn restore(&self) -> Result<(), String> {
        let mut queued: Vec<PreparedAdmissionInput> = self
            .lock()
            .records
            .values()
            .filter_map(|record| match &record.state {
                AdmissionState::Queued { prepared } => Some(prepared.clone()),
                _ => None,
            })
            .collect();
        queued.sort_by(|left, right| left.enqueue_order.total_cmp(&right.enqueue_order));
        let mut restored = Ok(());
        for prepared in queued {
            // senpi stops at the first failure; `restoring` always ends (`finally`).
            restored = self.session.restore_queued_input(prepared).await;
            if restored.is_err() {
                break;
            }
        }
        self.lock().restoring = false;
        if restored.is_ok() {
            self.session.queued_input_restored();
        }
        restored
    }

    /// Applies `transition` only while the record still matches what the caller saw. The state is
    /// claimed under the ledger lock before the receipt is appended, so a clear or a consumption
    /// event cannot overwrite the other's newer receipt with a stale copy.
    fn transition_if(
        &self,
        client_message_id: &str,
        transition: impl FnOnce(&ClientAdmissionRecord) -> Option<AdmissionState>,
    ) -> bool {
        let _transition = self
            .transitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = {
            let mut state = self.lock();
            let Some(record) = state.records.get(client_message_id) else {
                return false;
            };
            let Some(next) = transition(record) else {
                return false;
            };
            let updated = ClientAdmissionRecord {
                state: next,
                ..record.clone()
            };
            state
                .records
                .insert(client_message_id.to_owned(), updated.clone());
            updated
        };
        self.persist(&record);
        true
    }

    fn save(&self, record: ClientAdmissionRecord) {
        let _transition = self
            .transitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.persist(&record);
        self.lock()
            .records
            .insert(record.client_message_id.clone(), record);
    }

    fn persist(&self, record: &ClientAdmissionRecord) {
        let data = serde_json::to_value(record).unwrap_or(Value::Null);
        self.session
            .append_custom_entry(CLIENT_ADMISSION_ENTRY, data);
        let status = project_admission(record, None);
        note_session_effect(&self.session.effect_route(), status);
    }

    /// Admit one `prompt`/`steer`/`follow_up` command. `invoke` delivers it and reports through the hooks.
    /// `Ok(None)` for an id-less prompt and for a host-minted id (never answered back as the client's own).
    /// `signal` is the input's lifetime: an abandoned admission never starts a header write.
    pub async fn admit(
        self: &Arc<Self>,
        command: &Value,
        invoke: impl FnOnce(AdmissionHooks) -> BoxFuture<'static, Result<AdmissionDisposition, String>>,
        signal: Option<AbortSignal>,
    ) -> Result<Option<Value>, AdmitError> {
        self.ensure_ready().await.map_err(AdmitError::Failed)?;
        throw_if_aborted(signal.as_ref())?;
        let client_message_id = command["clientMessageId"].as_str().map(str::to_owned);
        let client_turn_id = command["clientTurnId"].as_str().map(str::to_owned);
        if client_message_id.is_some() || client_turn_id.is_some() {
            self.has_identities
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // An id-less steer/follow_up is still made durable under a host-minted id, so a reopen restores it;
        // on a draining generation a prompt is also host-minted so the successor can restore it (senpi#8533).
        let host_minted = client_message_id.is_none()
            && (command["type"] != "prompt" || self.session.drain_held());
        if client_message_id.is_none() && !host_minted {
            invoke(AdmissionHooks {
                client_message_id: None,
                client_turn_id,
                admissions: None,
                base: None,
            })
            .await
            .map_err(AdmitError::Failed)?;
            return Ok(None);
        }
        let client_message_id = client_message_id.unwrap_or_else(|| {
            format!(
                "{HOST_MINTED_ID_PREFIX}{}:{}",
                self.session.durable_session_id(),
                uuid::Uuid::new_v4()
            )
        });
        let fingerprint = client_input_fingerprint(command);
        // A prompt already admitted under this id answers from the ledger first (senpi#7490): the ledger snapshot
        // is this prompt's own admission, so an idempotent retry replays it and a changed payload conflicts, even
        // when a delivery later reused the same raw id. Checking the ledger before the delivery book keeps the
        // delivery answer for the case it exists for: a delivery admitted first, then the prompt naming it.
        if !host_minted {
            let known_fingerprint = {
                let state = self.lock();
                state
                    .pending
                    .get(&client_message_id)
                    .map(|(stored, _)| stored.clone())
                    .or_else(|| {
                        state
                            .records
                            .get(&client_message_id)
                            .map(|record| record.fingerprint.clone())
                    })
            };
            if known_fingerprint.as_deref() == Some(fingerprint.as_str()) {
                if let Some(existing) = self.lock().records.get(&client_message_id).cloned() {
                    return Ok(Some(admission_snapshot(&existing)));
                }
                // In flight: join the owner's published result instead of answering from a delivery.
                let joining = {
                    let state = self.lock();
                    state
                        .pending
                        .get(&client_message_id)
                        .map(|(_, pending)| pending.clone())
                };
                if let Some(mut pending) = joining {
                    let result = pending
                        .wait_for(Option::is_some)
                        .await
                        .map_err(|_| AdmitError::Failed("RPC input admission was dropped".into()))?
                        .clone();
                    return result
                        .expect("wait_for returned a published result")
                        .map(Some);
                }
            } else if known_fingerprint.is_some() {
                return Err(AdmitError::Conflict(ClientMessageIdConflict {
                    client_message_id: client_message_id.clone(),
                }));
            }
        }
        // senpi#7490: one admission id space per session. A delivery admitted under this raw id answers
        // here - the same message is that admission in the prompt's words, a different one the conflict -
        // and nothing runs. Read before the reservation below, so the two stay one synchronous step.
        if !host_minted {
            let entries = self.session.entries_of_types(&["custom", "custom_message"]);
            let written = written_deliveries_of(&entries);
            if let Some(delivery) =
                delivery_under(self.session.as_ref(), &client_message_id, &written)
            {
                // Compare by message digest: the delivery's text (and attachments) against this command's.
                let message = command["message"].as_str().unwrap_or_default();
                let combined: Vec<Value> = match (
                    command["type"].as_str(),
                    command.get("content").and_then(Value::as_array),
                ) {
                    (Some("prompt"), Some(content)) => content
                        .iter()
                        .cloned()
                        .chain(command["images"].as_array().into_iter().flatten().cloned())
                        .collect(),
                    _ => command["images"].as_array().cloned().unwrap_or_default(),
                };
                if delivery.digest != message_digest(message, Some(combined.as_slice())) {
                    return Err(AdmitError::Conflict(ClientMessageIdConflict {
                        client_message_id: client_message_id.clone(),
                    }));
                }
                let disposition = if delivery.started {
                    AdmissionDisposition::Started
                } else {
                    AdmissionDisposition::Queued
                };
                // As upstream's intake answers it: a started delivery reads `completed`; the ledger keeps no
                // per-turn progress to tell a delivery still running from one that ended.
                let state = if delivery.started {
                    AdmissionState::Completed { outcome: None }
                } else {
                    AdmissionState::Queued {
                        prepared: PreparedAdmissionInput {
                            client_message_id: Some(client_message_id.clone()),
                            client_turn_id: client_turn_id.clone(),
                            text: message.to_owned(),
                            content: None,
                            images: None,
                            mode: crate::client_admission_record::PreparedInputMode::FollowUp,
                            enqueue_order: 0.0,
                        },
                    }
                };
                return Ok(Some(admission_snapshot(&ClientAdmissionRecord {
                    client_message_id: client_message_id.clone(),
                    client_turn_id: client_turn_id.clone(),
                    durable_session_id: self.durable_session_id.clone(),
                    fingerprint: fingerprint.clone(),
                    disposition,
                    host_minted: None,
                    state,
                })));
            }
        }
        let conflict = || {
            AdmitError::Conflict(ClientMessageIdConflict {
                client_message_id: client_message_id.clone(),
            })
        };
        // The check and the pending reservation share one guard, so two same-id admits cannot both
        // reach `admit_new`.
        let reserved = {
            let mut state = self.lock();
            let known = state
                .pending
                .get(&client_message_id)
                .map(|(stored, _)| stored.clone())
                .or_else(|| {
                    state
                        .records
                        .get(&client_message_id)
                        .map(|record| record.fingerprint.clone())
                });
            if known.is_some_and(|stored| stored != fingerprint) {
                return Err(conflict());
            }
            if let Some((_, pending)) = state.pending.get(&client_message_id) {
                Err(pending.clone())
            } else if let Some(existing) = state.records.get(&client_message_id) {
                return Ok(Some(admission_snapshot(existing)));
            } else {
                let (publish, pending) = tokio::sync::watch::channel::<PendingResult>(None);
                state
                    .pending
                    .insert(client_message_id.clone(), (fingerprint.clone(), pending));
                Ok(PendingAdmission {
                    admissions: self.clone(),
                    client_message_id: client_message_id.clone(),
                    publish,
                })
            }
        };
        let pending = match reserved {
            Ok(pending) => pending,
            Err(mut pending) => {
                // The guard above is gone; joiners wait on the owner's published result.
                let result = pending
                    .wait_for(Option::is_some)
                    .await
                    .map_err(|_| AdmitError::Failed("RPC input admission was dropped".into()))?
                    .clone();
                return result
                    .expect("wait_for returned a published result")
                    .map(Some);
            }
        };
        let result = self
            .admit_new(
                &client_message_id,
                client_turn_id,
                fingerprint,
                host_minted,
                signal.as_ref(),
                invoke,
            )
            .await;
        pending.publish.send_replace(Some(result.clone()));
        drop(pending);
        let snapshot = result?;
        Ok((!host_minted).then_some(snapshot))
    }

    async fn admit_new(
        self: &Arc<Self>,
        client_message_id: &str,
        client_turn_id: Option<String>,
        fingerprint: String,
        host_minted: bool,
        signal: Option<&AbortSignal>,
        invoke: impl FnOnce(AdmissionHooks) -> BoxFuture<'static, Result<AdmissionDisposition, String>>,
    ) -> Result<Value, AdmitError> {
        // A handoff can abandon the admission while history loads. Do not start a
        // header write after answering that nothing was recorded (senpi#8061, #8483).
        throw_if_aborted(signal)?;
        self.session
            .persist_header_now()
            .await
            .map_err(AdmitError::Failed)?;
        throw_if_aborted(signal)?;
        let base = ClientAdmissionRecord {
            client_message_id: client_message_id.to_owned(),
            client_turn_id: client_turn_id.clone(),
            durable_session_id: self.session.durable_session_id(),
            fingerprint,
            disposition: AdmissionDisposition::Queued,
            host_minted: host_minted.then_some(true),
            state: AdmissionState::Running,
        };
        let disposition = invoke(AdmissionHooks {
            client_message_id: Some(client_message_id.to_owned()),
            client_turn_id,
            admissions: Some(self.clone()),
            base: Some(base),
        })
        .await
        .map_err(AdmitError::Failed)?;
        let record = self.record(client_message_id).ok_or_else(|| {
            AdmitError::Failed(format!(
                "RPC input was {} without a durable admission",
                serde_json::to_value(disposition)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            ))
        })?;
        Ok(admission_snapshot(&record))
    }
}

/// senpi `signal?.throwIfAborted()`: an abandoned input stops before it can record anything.
fn throw_if_aborted(signal: Option<&AbortSignal>) -> Result<(), AdmitError> {
    match signal {
        Some(signal) => signal
            .throw_if_aborted()
            .map_err(|reason| AdmitError::Failed(reason.to_string())),
        None => Ok(()),
    }
}

fn completed() -> EffectOutcome {
    EffectOutcome {
        kind: EffectOutcomeKind::Completed,
        reason: None,
        detail: None,
        action: None,
        abort_source: None,
        aborted_by: None,
    }
}

#[cfg(test)]
pub(crate) mod test_session {
    use super::*;
    use crate::effect_session::{QueuedChangeStatus, QueuedInputView, SetModelError};
    use futures::FutureExt;

    /// An in-memory [`EffectSession`]: a transcript vector plus scripted queue and model behaviour.
    pub struct FakeSession {
        pub route: String,
        pub durable: Mutex<String>,
        pub entries: Mutex<Vec<Value>>,
        pub streaming: std::sync::atomic::AtomicBool,
        /// When true, `has_pending_model_switch` reports a switch held for compaction (scripted).
        pub pending_switch: std::sync::atomic::AtomicBool,
        /// Scripted `has_availability_snapshot`; false models a cold catalog (senpi#8718).
        pub availability_snapshot: std::sync::atomic::AtomicBool,
        /// Counts `refresh_availability` awaits; a cold refresh does not publish a snapshot.
        pub refresh_calls: std::sync::atomic::AtomicUsize,
        /// Counts `EffectSession::set_model` applies (replays must not apply again).
        pub set_model_calls: std::sync::atomic::AtomicUsize,
        pub abort_source: Mutex<Option<String>>,
        pub streaming_id: Mutex<Option<String>>,
        pub restored: Mutex<Vec<PreparedAdmissionInput>>,
        pub queued: Mutex<Vec<QueuedInputView>>,
        pub change: Mutex<Option<QueuedChangeStatus>>,
        pub models: Vec<(String, String)>,
        pub set_model_error: Mutex<Option<SetModelError>>,
        pub thinking_levels: Vec<String>,
        pub thinking: Mutex<Vec<(String, bool, Option<String>)>>,
        pub cleared: std::sync::atomic::AtomicUsize,
        /// When set, the next `append_custom_entry` reports on the first channel and parks until the second fires.
        pub append_gate: Mutex<Option<AppendGate>>,
        /// The deliveries the engine admitted under a raw id and still holds (senpi's in-process admission book).
        pub admitted: Mutex<HashMap<String, DeliveryAdmission>>,
        /// How many times `persist_header_now` was called (senpi `spyOn(manager, "persistHeaderNow")`).
        pub header_writes: std::sync::atomic::AtomicUsize,
        /// When set, the next `restore_queued_input` parks until the channel fires (`reduceHistory` stall).
        pub restore_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        pub restore_entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        /// Counts `queued_input_restored` reports (a successful reopen reports its queue once).
        pub restored_notices: std::sync::atomic::AtomicUsize,
        /// When true, `restore_queued_input` refuses the restore (a reopened queue that fails).
        pub restore_fails: std::sync::atomic::AtomicBool,
        /// When true, `drain_held` reports a draining generation (senpi#8533).
        pub draining: std::sync::atomic::AtomicBool,
        /// Scripted `is_compacting` (senpi#3931).
        pub compacting: std::sync::atomic::AtomicBool,
        /// Released by a test when its scripted compaction settles.
        pub compaction_settled: tokio::sync::Notify,
        /// When set, the next `is_compacting` answers true and compaction has ended by the read after it.
        pub compaction_ends_after_next_read: std::sync::atomic::AtomicBool,
    }

    pub type AppendGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

    impl FakeSession {
        pub fn new(route: &str) -> Self {
            Self {
                route: route.into(),
                durable: Mutex::new(format!("durable-{route}")),
                entries: Mutex::default(),
                streaming: false.into(),
                pending_switch: false.into(),
                availability_snapshot: true.into(),
                refresh_calls: 0.into(),
                set_model_calls: 0.into(),
                abort_source: Mutex::default(),
                streaming_id: Mutex::default(),
                restored: Mutex::default(),
                queued: Mutex::default(),
                change: Mutex::default(),
                models: vec![("anthropic".into(), "claude".into())],
                set_model_error: Mutex::default(),
                thinking_levels: vec!["low".into(), "high".into()],
                thinking: Mutex::default(),
                cleared: 0.into(),
                append_gate: Mutex::default(),
                admitted: Mutex::default(),
                header_writes: 0.into(),
                restore_gate: Mutex::default(),
                restore_entered: Mutex::default(),
                restored_notices: 0.into(),
                restore_fails: false.into(),
                draining: false.into(),
                compacting: false.into(),
                compaction_settled: tokio::sync::Notify::new(),
                compaction_ends_after_next_read: false.into(),
            }
        }
        pub fn custom(&self, custom_type: &str) -> Vec<Value> {
            self.entries
                .lock()
                .unwrap()
                .iter()
                .filter(|entry| entry["customType"] == custom_type)
                .map(|entry| entry["data"].clone())
                .collect()
        }
    }

    impl EffectSession for FakeSession {
        fn durable_session_id(&self) -> String {
            self.durable.lock().unwrap().clone()
        }
        fn effect_route(&self) -> String {
            self.route.clone()
        }
        fn entries(&self) -> Vec<Value> {
            self.entries.lock().unwrap().clone()
        }
        fn admitted_delivery(&self, raw_id: &str) -> Option<DeliveryAdmission> {
            self.admitted.lock().unwrap().get(raw_id).cloned()
        }
        fn append_custom_entry(&self, custom_type: &str, data: Value) {
            let gate = self.append_gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.send(()).unwrap();
                release.recv().unwrap();
            }
            self.entries
                .lock()
                .unwrap()
                .push(serde_json::json!({"type":"custom","customType":custom_type,"data":data}));
        }
        fn persist_header_now(&self) -> BoxFuture<'_, Result<(), String>> {
            self.header_writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Ok(()) }.boxed()
        }
        fn session_file(&self) -> Option<String> {
            Some(format!("/sessions/{}.jsonl", self.route))
        }
        fn is_streaming(&self) -> bool {
            self.streaming.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn is_compacting(&self) -> bool {
            self.compaction_ends_after_next_read
                .swap(false, std::sync::atomic::Ordering::SeqCst)
                || self.compacting.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn wait_for_session_work(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                while self.compacting.load(std::sync::atomic::Ordering::SeqCst) {
                    self.compaction_settled.notified().await;
                }
            })
        }
        fn has_pending_model_switch(&self) -> bool {
            self.pending_switch
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        fn has_availability_snapshot(&self) -> bool {
            self.availability_snapshot
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        fn refresh_availability(&self) -> BoxFuture<'_, ()> {
            self.refresh_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // A busy refresh can finish without publishing a snapshot (senpi#8718 cold pick).
            async {}.boxed()
        }
        fn current_abort_source(&self) -> Option<String> {
            self.abort_source.lock().unwrap().clone()
        }
        fn streaming_client_message_id(&self) -> Option<String> {
            self.streaming_id.lock().unwrap().clone()
        }
        fn restore_queued_input(
            &self,
            prepared: PreparedAdmissionInput,
        ) -> BoxFuture<'_, Result<(), String>> {
            self.restored.lock().unwrap().push(prepared);
            if let Some(entered) = self.restore_entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            let gate = self.restore_gate.lock().unwrap().take();
            let fails = self.restore_fails.load(std::sync::atomic::Ordering::SeqCst);
            async move {
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
                if fails {
                    Err("restore refused".into())
                } else {
                    Ok(())
                }
            }
            .boxed()
        }
        fn queued_input_restored(&self) {
            self.restored_notices
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn drain_held(&self) -> bool {
            self.draining.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn clear_queue(&self, _abort_will_follow: bool) -> usize {
            self.cleared
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::mem::take(&mut *self.queued.lock().unwrap()).len()
        }
        fn queued_inputs(&self) -> Vec<QueuedInputView> {
            self.queued.lock().unwrap().clone()
        }
        fn change_queued_input(
            &self,
            queued_id: &str,
            text: Option<String>,
            _expected_revision: Option<u64>,
            _effect_id: Option<String>,
        ) -> BoxFuture<'_, Result<QueuedChangeStatus, String>> {
            let scripted = *self.change.lock().unwrap();
            let status = scripted.unwrap_or_else(|| {
                let mut queued = self.queued.lock().unwrap();
                match queued.iter().position(|input| input.queued_id == queued_id) {
                    None => QueuedChangeStatus::NotFound,
                    Some(index) => match text {
                        None => {
                            queued.remove(index);
                            QueuedChangeStatus::Removed
                        }
                        Some(text) => {
                            queued[index].text = text;
                            queued[index].revision += 1;
                            QueuedChangeStatus::Edited
                        }
                    },
                }
            });
            async move { Ok(status) }.boxed()
        }
        fn find_available_model(
            &self,
            provider: &str,
            model_id: &str,
        ) -> BoxFuture<'_, Result<Option<Value>, String>> {
            let found = self
                .models
                .iter()
                .any(|(p, m)| p == provider && m == model_id)
                .then(|| serde_json::json!({"provider":provider,"id":model_id}));
            async move { Ok(found) }.boxed()
        }
        fn set_model(
            &self,
            _provider: &str,
            _model_id: &str,
            _effect_id: Option<String>,
        ) -> BoxFuture<'_, Result<Option<String>, SetModelError>> {
            self.set_model_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let error = self.set_model_error.lock().unwrap().clone();
            async move {
                match error {
                    Some(error) => Err(error),
                    None => Ok(None),
                }
            }
            .boxed()
        }
        fn available_thinking_levels(&self) -> Vec<String> {
            self.thinking_levels.clone()
        }
        fn set_thinking_level(&self, level: &str, turn_scope: bool, effect_id: Option<String>) {
            self.thinking
                .lock()
                .unwrap()
                .push((level.to_owned(), turn_scope, effect_id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_session::FakeSession;
    use super::*;
    use futures::FutureExt;
    use serde_json::json;

    fn session(route: &str) -> (Arc<FakeSession>, Arc<dyn EffectSession>) {
        let fake = Arc::new(FakeSession::new(route));
        let dynamic: Arc<dyn EffectSession> = fake.clone();
        (fake, dynamic)
    }

    fn start(hooks: AdmissionHooks) -> BoxFuture<'static, Result<AdmissionDisposition, String>> {
        assert!(hooks.accepted(AdmissionDisposition::Started).is_some());
        async { Ok(AdmissionDisposition::Started) }.boxed()
    }

    fn delivery_entry(ledger_id: &str, content: &str) -> Value {
        json!({
            "type":"custom_message",
            "customType":"session_control_delivery",
            "content":content,
            "details":{"delivery_id":ledger_id,"source":"session_control","deliverAs":"followUp"}
        })
    }

    fn held_notice(ledger_id: &str, content: &str) -> Value {
        json!({
            "type":"custom",
            "customType":"session-notice",
            "data":{"notices":[{
                "producer":"session_control_delivery",
                "message":{
                    "customType":"session_control_delivery",
                    "content":content,
                    "details":{"delivery_id":ledger_id,"source":"session_control","deliverAs":"followUp"}
                }
            }]}
        })
    }

    fn never_delivers(
        _hooks: AdmissionHooks,
    ) -> BoxFuture<'static, Result<AdmissionDisposition, String>> {
        panic!("a duplicate of an admitted delivery never delivers")
    }

    fn noted(text: &str, started: bool) -> DeliveryAdmission {
        DeliveryAdmission {
            digest: message_digest(text, None),
            started,
        }
    }

    #[tokio::test]
    async fn a_prompt_reusing_a_written_deliverys_id_answers_as_that_delivery() {
        let (fake, effect_session) = session("ca-book-written");
        fake.entries
            .lock()
            .unwrap()
            .push(delivery_entry("rpc:local/X", "hello delivery"));
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let same = ledger
            .admit(
                &json!({"type":"prompt","message":"hello delivery","clientMessageId":"X"}),
                never_delivers,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(same["clientMessageId"], "X");
        assert_eq!(same["disposition"], "started");
        assert_eq!(same["state"], "completed");
        let different = ledger
            .admit(
                &json!({"type":"prompt","message":"other text","clientMessageId":"X"}),
                never_delivers,
                None,
            )
            .await;
        assert!(matches!(different, Err(AdmitError::Conflict(_))));
        ClientAdmissions::forget("ca-book-written");
    }

    #[tokio::test]
    async fn a_prompt_retry_after_a_same_id_delivery_replays_the_prompt() {
        let (fake, effect_session) = session("ca-book-prompt-first");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let first = ledger
            .admit(
                &json!({"type":"prompt","message":"prompt text","clientMessageId":"PX"}),
                start,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first["disposition"], "started");
        // A delivery later reuses the raw id: the prompt's own admission still answers its retry first.
        fake.admitted
            .lock()
            .unwrap()
            .insert("PX".into(), noted("delivery text", true));
        let retry = ledger
            .admit(
                &json!({"type":"prompt","message":"prompt text","clientMessageId":"PX"}),
                never_delivers,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry["clientMessageId"], "PX");
        assert_eq!(retry["disposition"], first["disposition"]);
        // A changed payload under the id conflicts, even when it matches the delivery that reused the id.
        let changed = ledger
            .admit(
                &json!({"type":"prompt","message":"delivery text","clientMessageId":"PX"}),
                never_delivers,
                None,
            )
            .await;
        assert!(matches!(changed, Err(AdmitError::Conflict(_))));
        ClientAdmissions::forget("ca-book-prompt-first");
    }

    #[tokio::test]
    async fn a_prompt_reusing_a_held_notice_deliverys_id_answers_queued() {
        let (fake, effect_session) = session("ca-book-held");
        fake.entries
            .lock()
            .unwrap()
            .push(held_notice("device:phone/D1", "held text"));
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let same = ledger
            .admit(
                &json!({"type":"prompt","message":"held text","clientMessageId":"D1"}),
                never_delivers,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(same["disposition"], "queued");
        assert_eq!(same["state"], "queued");
        ClientAdmissions::forget("ca-book-held");
    }

    #[tokio::test]
    async fn a_prompt_reusing_the_id_of_a_delivery_the_engine_holds_unwritten_answers_as_it() {
        let (fake, effect_session) = session("ca-book-noted");
        fake.admitted
            .lock()
            .unwrap()
            .insert("N1".into(), noted("in flight", false));
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let same = ledger
            .admit(
                &json!({"type":"prompt","message":"in flight","clientMessageId":"N1"}),
                never_delivers,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(same["disposition"], "queued");
        assert_eq!(same["state"], "queued");
        let other_text = ledger
            .admit(
                &json!({"type":"prompt","message":"something else","clientMessageId":"N1"}),
                never_delivers,
                None,
            )
            .await;
        assert!(matches!(other_text, Err(AdmitError::Conflict(_))));
        // The same text with an image is a different message from a text-only delivery.
        let with_image = ledger
            .admit(
                &json!({
                    "type":"prompt","message":"in flight","clientMessageId":"N1",
                    "images":[{"type":"image","data":"AA==","mimeType":"image/png"}]
                }),
                never_delivers,
                None,
            )
            .await;
        assert!(matches!(with_image, Err(AdmitError::Conflict(_))));
        let with_audio = ledger
            .admit(
                &json!({
                    "type":"prompt","message":"in flight","clientMessageId":"N1",
                    "content":[{"type":"audio","data":"AQID","mimeType":"audio/wav"}]
                }),
                never_delivers,
                None,
            )
            .await;
        assert!(matches!(with_audio, Err(AdmitError::Conflict(_))));
        // A delivery noted with attachments answers the same attachments, media before images.
        let audio = json!({"type":"audio","data":"AQID","mimeType":"audio/wav"});
        let image = json!({"type":"image","data":"AA==","mimeType":"image/png"});
        fake.admitted.lock().unwrap().insert(
            "N2".into(),
            DeliveryAdmission {
                digest: message_digest("in flight", Some(&[audio.clone(), image.clone()])),
                started: false,
            },
        );
        let same_media = ledger
            .admit(
                &json!({
                    "type":"prompt","message":"in flight","clientMessageId":"N2",
                    "content":[audio],"images":[image]
                }),
                never_delivers,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(same_media["disposition"], "queued");
        ClientAdmissions::forget("ca-book-noted");
    }

    #[tokio::test]
    async fn a_prompt_under_an_id_no_delivery_holds_is_admitted_normally() {
        let (fake, effect_session) = session("ca-book-free");
        fake.admitted
            .lock()
            .unwrap()
            .insert("N1".into(), noted("in flight", true));
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let admitted = ledger
            .admit(
                &json!({"type":"prompt","message":"fresh","clientMessageId":"N2"}),
                start,
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admitted["clientMessageId"], "N2");
        ClientAdmissions::forget("ca-book-free");
    }

    #[test]
    fn the_transcript_start_of_a_noted_queued_delivery_outranks_the_note() {
        let (fake, effect_session) = session("ca-book-merge");
        let queued_then_written = HashMap::from([("X".to_owned(), noted("t", true))]);
        let queued_note = noted("t", false);
        fake.admitted
            .lock()
            .unwrap()
            .insert("X".into(), queued_note.clone());
        assert_eq!(
            delivery_under(effect_session.as_ref(), "X", &queued_then_written),
            Some(noted("t", true)),
            "written started beats a stale queued note"
        );
        assert_eq!(
            delivery_under(effect_session.as_ref(), "X", &HashMap::new()),
            Some(queued_note),
            "a note alone answers"
        );
        let waiting = HashMap::from([("X".to_owned(), noted("t", false))]);
        fake.admitted
            .lock()
            .unwrap()
            .insert("X".into(), noted("t", true));
        assert_eq!(
            delivery_under(effect_session.as_ref(), "X", &waiting),
            Some(noted("t", true)),
            "a started note is not downgraded by a queued transcript entry"
        );
        assert_eq!(
            delivery_under(effect_session.as_ref(), "Y", &waiting),
            None,
            "an id nobody admitted has no delivery"
        );
    }

    #[test]
    fn the_transcript_book_reads_a_held_notice_then_its_written_delivery_as_started() {
        let queued = written_deliveries_of(&[held_notice("rpc:local/X", "t")]);
        assert_eq!(queued["X"], noted("t", false));
        let started = written_deliveries_of(&[
            held_notice("rpc:local/X", "t"),
            delivery_entry("rpc:local/X", "t"),
        ]);
        assert_eq!(started["X"], noted("t", true));
        let reopened_held = written_deliveries_of(&[
            delivery_entry("rpc:local/X", "t"),
            held_notice("rpc:local/X", "t"),
        ]);
        assert_eq!(
            reopened_held["X"],
            noted("t", true),
            "a started entry stays started"
        );
        let first_held_wins = written_deliveries_of(&[
            held_notice("rpc:local/X", "first"),
            held_notice("device:phone/X", "second"),
        ]);
        assert_eq!(first_held_wins["X"], noted("first", false));
    }

    #[test]
    fn the_transcript_book_skips_a_key_that_is_only_an_origin_prefix() {
        let book = written_deliveries_of(&[
            held_notice("rpc:local/", "t"),
            delivery_entry("device:phone/", "t"),
            delivery_entry("", "t"),
        ]);
        assert!(book.is_empty());
    }

    #[tokio::test]
    async fn a_same_id_retry_replays_and_a_changed_payload_conflicts() {
        let (fake, effect_session) = session("ca-replay");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let command = json!({"type":"prompt","message":"hi","clientMessageId":"m1"});
        let first = ledger.admit(&command, start, None).await.unwrap().unwrap();
        assert_eq!(first["state"], "running");
        let replay = ledger
            .admit(
                &command,
                |_| -> BoxFuture<'static, Result<AdmissionDisposition, String>> {
                    panic!("a replay never delivers")
                },
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay, first);
        let changed = json!({"type":"prompt","message":"other","clientMessageId":"m1"});
        assert!(matches!(
            ledger.admit(&changed, start, None).await,
            Err(AdmitError::Conflict(_))
        ));
        assert_eq!(fake.custom(CLIENT_ADMISSION_ENTRY).len(), 1);
        ClientAdmissions::forget("ca-replay");
    }

    #[tokio::test]
    async fn an_idle_seals_running_inputs_with_the_turn_outcome() {
        let (fake, effect_session) = session("ca-idle");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        ledger
            .admit(
                &json!({"type":"prompt","message":"hi","clientMessageId":"m1"}),
                start,
                None,
            )
            .await
            .unwrap();
        ledger.observe(&EffectSessionEvent::AgentEnd {
            will_retry: false,
            assistant_error: Some(Some("rate limited".into())),
        });
        ledger.observe(&EffectSessionEvent::AgentIdle);
        let last = fake.custom(CLIENT_ADMISSION_ENTRY).pop().unwrap();
        assert_eq!(last["state"], "completed");
        assert_eq!(last["outcome"]["kind"], "error");
        assert_eq!(last["outcome"]["detail"], "rate limited");
        ClientAdmissions::forget("ca-idle");
    }

    #[tokio::test]
    async fn a_reopen_seals_running_records_and_restores_queued_input_in_order() {
        let (fake, effect_session) = session("ca-reopen");
        let durable = effect_session.durable_session_id();
        let prepared =
            |text: &str, order: f64| json!({"text":text,"mode":"followUp","enqueueOrder":order});
        for data in [
            json!({"clientMessageId":"r","durableSessionId":durable,"fingerprint":"f","disposition":"started","state":"running"}),
            json!({"clientMessageId":"q2","durableSessionId":durable,"fingerprint":"f","disposition":"queued","state":"queued","prepared":prepared("second",2.0)}),
            json!({"clientMessageId":"q1","durableSessionId":durable,"fingerprint":"f","disposition":"queued","state":"queued","prepared":{
                "text":"first","mode":"followUp","enqueueOrder":1.0,
                "content":[{"type":"audio","data":"AQID","mimeType":"audio/wav"}]
            }}),
            json!({"note":"not an admission"}),
        ] {
            effect_session.append_custom_entry(CLIENT_ADMISSION_ENTRY, data);
        }
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let sealed = ledger.record("r").unwrap();
        assert!(matches!(
            sealed.state,
            AdmissionState::Completed { outcome: Some(ref outcome) }
                if outcome.kind == EffectOutcomeKind::InterruptedByReopen
        ));
        let restored: Vec<String> = fake
            .restored
            .lock()
            .unwrap()
            .iter()
            .map(|prepared| prepared.text.clone())
            .collect();
        assert_eq!(restored, ["first", "second"]);
        assert_eq!(
            fake.restored.lock().unwrap()[0].content,
            Some(vec![crate::client_admission_record::PreparedMedia {
                r#type: "audio".into(),
                data: "AQID".into(),
                mime_type: "audio/wav".into(),
            }]),
            "the media reopens with its input"
        );
        assert!(ledger.has_identities());
        ClientAdmissions::forget("ca-reopen");
    }

    #[tokio::test]
    async fn queued_inputs_get_cleared_or_running_receipts_as_they_leave_the_queue() {
        let (fake, effect_session) = session("ca-queue");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        for id in ["a", "b", "c"] {
            ledger
                .admit(
                    &json!({"type":"steer","message":id,"clientMessageId":id}),
                    |hooks| {
                        hooks.queued(PreparedAdmissionInput {
                            client_message_id: hooks.client_message_id.clone(),
                            client_turn_id: None,
                            text: "t".into(),
                            content: None,
                            images: None,
                            mode: crate::client_admission_record::PreparedInputMode::Steer,
                            enqueue_order: 1.0,
                        });
                        async { Ok(AdmissionDisposition::Queued) }.boxed()
                    },
                    None,
                )
                .await
                .unwrap();
        }
        *fake.streaming_id.lock().unwrap() = Some("a".into());
        ledger.observe(&EffectSessionEvent::QueueUpdate {
            queued_ids: vec![Some("c".into())],
        });
        assert!(matches!(
            ledger.record("a").unwrap().state,
            AdmissionState::Running
        ));
        assert!(matches!(
            ledger.record("b").unwrap().state,
            AdmissionState::Completed { outcome: None }
        ));
        ledger.clear_queued();
        assert!(matches!(
            ledger.record("c").unwrap().state,
            AdmissionState::Completed { outcome: Some(ref outcome) } if outcome.kind == EffectOutcomeKind::Cleared
        ));
        ClientAdmissions::forget("ca-queue");
    }

    #[tokio::test]
    async fn a_clear_receipt_never_races_a_consumption_into_a_stale_transcript_entry() {
        let (fake, effect_session) = session("ca-queue-clear-race");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        ledger
            .admit(
                &json!({"type":"steer","message":"a","clientMessageId":"a"}),
                |hooks| {
                    hooks.queued(PreparedAdmissionInput {
                        client_message_id: hooks.client_message_id.clone(),
                        client_turn_id: None,
                        text: "a".into(),
                        content: None,
                        images: None,
                        mode: crate::client_admission_record::PreparedInputMode::Steer,
                        enqueue_order: 1.0,
                    });
                    async { Ok(AdmissionDisposition::Queued) }.boxed()
                },
                None,
            )
            .await
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *fake.append_gate.lock().unwrap() = Some((entered_tx, release_rx));
        let clearing = {
            let ledger = Arc::clone(&ledger);
            std::thread::spawn(move || ledger.clear_queued())
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(6))
            .expect("clear_queued reaches its receipt append");
        assert!(
            matches!(
                ledger.record("a").unwrap().state,
                AdmissionState::Completed { outcome: Some(ref outcome) }
                    if outcome.kind == EffectOutcomeKind::Cleared
            ),
            "the clear claims the record before its receipt append"
        );
        assert!(
            matches!(
                ledger.transitions.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "the transition lock stays held across the receipt append"
        );
        // The message starts while clear_queued is still persisting its receipt.
        let observing = {
            let ledger = Arc::clone(&ledger);
            std::thread::spawn(move || {
                ledger.observe(&EffectSessionEvent::UserMessageStart {
                    client_message_id: Some("a".into()),
                })
            })
        };
        release_tx.send(()).unwrap();
        clearing.join().unwrap();
        observing.join().unwrap();
        assert!(
            matches!(
                ledger.record("a").unwrap().state,
                AdmissionState::Completed { outcome: Some(ref outcome) }
                    if outcome.kind == EffectOutcomeKind::Cleared
            ),
            "the claim made before the append owns the final receipt"
        );
        assert_eq!(
            fake.custom(CLIENT_ADMISSION_ENTRY).len(),
            2,
            "one queued receipt and one cleared receipt; a stale running receipt must not be written"
        );
        ClientAdmissions::forget("ca-queue-clear-race");
    }

    #[tokio::test]
    async fn a_gated_edit_and_clear_append_receipts_in_claim_order() {
        let (fake, effect_session) = session("ca-queue-edit-clear");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        ledger
            .admit(
                &json!({"type":"steer","message":"a","clientMessageId":"a"}),
                |hooks| {
                    hooks.queued(PreparedAdmissionInput {
                        client_message_id: hooks.client_message_id.clone(),
                        client_turn_id: None,
                        text: "a".into(),
                        content: None,
                        images: None,
                        mode: crate::client_admission_record::PreparedInputMode::Steer,
                        enqueue_order: 1.0,
                    });
                    async { Ok(AdmissionDisposition::Queued) }.boxed()
                },
                None,
            )
            .await
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *fake.append_gate.lock().unwrap() = Some((entered_tx, release_rx));
        let editing = {
            let ledger = Arc::clone(&ledger);
            std::thread::spawn(move || ledger.edit_queued_text("a", "edited"))
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(6))
            .expect("edit_queued_text reaches its receipt append");
        let edited = ledger.record("a").unwrap();
        match &edited.state {
            AdmissionState::Queued { prepared } => {
                assert_eq!(
                    prepared.text, "edited",
                    "the edit claims before its receipt append"
                )
            }
            other => panic!("expected the edited queued state, got {other:?}"),
        }
        assert!(
            matches!(
                ledger.transitions.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "the transition lock stays held across the receipt append"
        );
        let clearing = {
            let ledger = Arc::clone(&ledger);
            std::thread::spawn(move || ledger.clear_queued())
        };
        release_tx.send(()).unwrap();
        editing.join().unwrap();
        clearing.join().unwrap();
        let record = ledger.record("a").unwrap();
        assert!(
            matches!(
                record.state,
                AdmissionState::Completed { outcome: Some(ref outcome) }
                    if outcome.kind == EffectOutcomeKind::Cleared
            ),
            "the later clear owns the ledger state"
        );
        let receipts = fake.custom(CLIENT_ADMISSION_ENTRY);
        let last = receipts
            .last()
            .and_then(parse_client_admission_record)
            .expect("the final receipt parses");
        assert_eq!(
            last.state, record.state,
            "the last transcript receipt must match the settled ledger state"
        );
        ClientAdmissions::forget("ca-queue-edit-clear");
    }

    #[tokio::test]
    async fn a_reopen_reports_its_restored_queue_only_when_the_restore_succeeded() {
        let queued = |session: &Arc<dyn EffectSession>| {
            session.append_custom_entry(
                CLIENT_ADMISSION_ENTRY,
                json!({
                    "clientMessageId":"q1",
                    "durableSessionId":session.durable_session_id(),
                    "fingerprint":"f",
                    "disposition":"queued",
                    "state":"queued",
                    "prepared":{"text":"first","mode":"followUp","enqueueOrder":1.0}
                }),
            );
        };
        let (fake, effect_session) = session("ca-restore-report");
        queued(&effect_session);
        let _ledger = ClientAdmissions::for_session(&effect_session).await;
        assert_eq!(
            fake.restored_notices
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a restored queue is reported once"
        );
        assert_eq!(fake.restored.lock().unwrap().len(), 1);
        ClientAdmissions::forget("ca-restore-report");

        let (refusing, refusing_session) = session("ca-restore-fails");
        queued(&refusing_session);
        refusing
            .restore_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ledger = ClientAdmissions::for_session(&refusing_session).await;
        assert_eq!(
            refusing
                .restored_notices
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a restore that failed reports no restored queue"
        );
        assert_eq!(refusing.restored.lock().unwrap().len(), 1);
        ClientAdmissions::forget("ca-restore-fails");
    }

    #[tokio::test]
    async fn an_id_less_prompt_is_host_minted_only_while_the_session_drains() {
        let (fake, effect_session) = session("ca-drain-prompt");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let direct = |hooks: AdmissionHooks| {
            assert_eq!(hooks.client_message_id, None);
            assert!(
                hooks.admissions.is_none(),
                "an un-minted prompt keeps no record"
            );
            async { Ok(AdmissionDisposition::Started) }.boxed()
        };
        let answer = ledger
            .admit(&json!({"type":"prompt","message":"x"}), direct, None)
            .await
            .unwrap();
        assert_eq!(answer, None);
        assert!(
            fake.custom(CLIENT_ADMISSION_ENTRY).is_empty(),
            "an id-less prompt on a steady session writes no host-minted record"
        );
        ClientAdmissions::forget("ca-drain-prompt");

        let (draining, draining_session) = session("ca-drain-prompt-held");
        draining
            .draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let draining_ledger = ClientAdmissions::for_session(&draining_session).await;
        let answer = draining_ledger
            .admit(&json!({"type":"prompt","message":"x"}), start, None)
            .await
            .unwrap();
        assert_eq!(answer, None);
        let stored = draining.custom(CLIENT_ADMISSION_ENTRY).pop().unwrap();
        assert!(
            stored["clientMessageId"]
                .as_str()
                .unwrap()
                .starts_with("host:durable-ca-drain-prompt-held:"),
            "a draining generation host-mints an id-less prompt: {stored}"
        );
        assert_eq!(stored["hostMinted"], true);
        ClientAdmissions::forget("ca-drain-prompt-held");
    }

    #[tokio::test]
    async fn an_id_less_steer_is_durable_under_a_host_minted_id_that_is_never_answered() {
        let (fake, effect_session) = session("ca-minted");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let answer = ledger
            .admit(&json!({"type":"steer","message":"x"}), start, None)
            .await
            .unwrap();
        assert_eq!(answer, None);
        let stored = fake.custom(CLIENT_ADMISSION_ENTRY).pop().unwrap();
        assert!(
            stored["clientMessageId"]
                .as_str()
                .unwrap()
                .starts_with("host:durable-ca-minted:")
        );
        assert_eq!(stored["hostMinted"], true);
        assert!(!ledger.has_identities());
        ClientAdmissions::forget("ca-minted");
    }

    #[tokio::test]
    async fn an_abort_is_forgotten_only_by_its_own_token() {
        let (_fake, effect_session) = session("ca-abort");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let by = EffectActor {
            connection_id: "c1".into(),
        };
        let first = ledger.note_abort(by.clone(), None);
        let second = ledger.note_abort(by, Some("e2".into()));
        ledger.forget_abort(&first);
        assert_eq!(ledger.aborted_by(), Some(second.clone()));
        ledger.forget_abort(&second);
        assert_eq!(ledger.aborted_by(), None);
        ClientAdmissions::forget("ca-abort");
    }

    /// senpi#8061 `8061-admission-stall-abandon.test.ts`: an admission abandoned while its history
    /// restoration stalls answers a failure and never starts a header write.
    #[tokio::test]
    async fn an_abandoned_admission_never_starts_a_header_write() {
        let (fake, effect_session) = session("ca-abandon-stall");
        let durable = effect_session.durable_session_id();
        effect_session.append_custom_entry(
            CLIENT_ADMISSION_ENTRY,
            json!({
                "clientMessageId":"q1",
                "durableSessionId":durable,
                "fingerprint":"f",
                "disposition":"queued",
                "state":"queued",
                "prepared":{"text":"first","mode":"followUp","enqueueOrder":1.0}
            }),
        );
        let (release, restore_gate) = tokio::sync::oneshot::channel();
        *fake.restore_gate.lock().unwrap() = Some(restore_gate);
        let (entered, restoring) = tokio::sync::oneshot::channel();
        *fake.restore_entered.lock().unwrap() = Some(entered);
        let ledger = Arc::new(ClientAdmissions::new(effect_session));
        let controller = maho_ai::utils::abort::AbortController::new();
        let signal = controller.signal();
        let command = json!({"type":"prompt","message":"stalled","clientMessageId":"stalled-8061"});
        let mut owner = Box::pin(ledger.admit(&command, start, Some(signal)));
        // The admission is parked in history restoration when the handoff abandons it.
        assert!(futures::poll!(&mut owner).is_pending());
        restoring.await.unwrap();
        controller.abort(None);
        release.send(()).unwrap();
        assert!(matches!(owner.await, Err(AdmitError::Failed(_))));
        assert_eq!(
            fake.header_writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an abandoned admission never starts a header write"
        );
        assert!(ledger.record("stalled-8061").is_none());
    }

    #[tokio::test]
    async fn abandoned_preflight_during_restoration_never_invokes_input() {
        let (fake, effect_session) = session("ca-preflight-integration");
        effect_session.append_custom_entry(
            CLIENT_ADMISSION_ENTRY,
            json!({
                "clientMessageId":"old", "durableSessionId":effect_session.durable_session_id(),
                "fingerprint":"old", "disposition":"queued", "state":"queued",
                "prepared":{"clientMessageId":"old","text":"old","mode":"followUp","enqueueOrder":1}
            }),
        );
        let (release, gate) = tokio::sync::oneshot::channel();
        *fake.restore_gate.lock().unwrap() = Some(gate);
        let (entered, restoring) = tokio::sync::oneshot::channel();
        *fake.restore_entered.lock().unwrap() = Some(entered);
        let preflights = Arc::new(crate::prompt_preflights::PromptPreflights::default());
        let cancel = Arc::new(crate::prompt_preflights::PreflightCancel::default());
        let cancelled = cancel.clone();
        let ticket = preflights.track(move || cancelled.abort());
        let ledger = ClientAdmissions::existing_or_new(&effect_session);
        let command = json!({"type":"prompt","message":"new","clientMessageId":"new"});
        let mut admission = Box::pin(ledger.admit(&command, never_delivers, Some(cancel.signal())));
        assert!(futures::poll!(&mut admission).is_pending());
        restoring.await.unwrap();
        assert_eq!(preflights.open_count(), 1);
        preflights.abandon_all();
        assert!(ticket.abandoned());
        release.send(()).unwrap();
        assert!(matches!(admission.await, Err(AdmitError::Failed(_))));
        assert_eq!(
            fake.header_writes.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(ledger.record("new").is_none());
        ClientAdmissions::forget("ca-preflight-integration");
    }

    /// Hooks that count deliveries and hold the owner inside `invoke` until `release` fires.
    fn held(
        delivered: Arc<std::sync::atomic::AtomicUsize>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) -> impl FnOnce(AdmissionHooks) -> BoxFuture<'static, Result<AdmissionDisposition, String>>
    {
        move |hooks| {
            delivered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                let _ = release.await;
                hooks.accepted(AdmissionDisposition::Started);
                Ok(AdmissionDisposition::Started)
            }
            .boxed()
        }
    }

    #[tokio::test]
    async fn a_same_id_admit_during_delivery_joins_the_owner() {
        let (fake, effect_session) = session("ca-join");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let command = json!({"type":"prompt","message":"hi","clientMessageId":"m1"});
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, held_owner) = tokio::sync::oneshot::channel();
        let (_unused, held_second) = tokio::sync::oneshot::channel();
        // Explicit polls fix the order: the owner parks inside `invoke`, then the second admit finds the id
        // taken and waits on the owner, and only then is the owner released.
        let mut owner = Box::pin(ledger.admit(&command, held(delivered.clone(), held_owner), None));
        assert!(futures::poll!(&mut owner).is_pending());
        let mut joiner =
            Box::pin(ledger.admit(&command, held(delivered.clone(), held_second), None));
        assert!(futures::poll!(&mut joiner).is_pending());
        release.send(()).unwrap();
        let (first, second) = (owner.await, joiner.await);
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(first.unwrap(), second.unwrap());
        assert_eq!(fake.custom(CLIENT_ADMISSION_ENTRY).len(), 1);
        ClientAdmissions::forget("ca-join");
    }

    #[tokio::test]
    async fn same_id_admits_from_two_threads_deliver_once() {
        let (fake, effect_session) = session("ca-threads");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let answers: Vec<Value> = std::thread::scope(|scope| {
            let admits: Vec<_> = (0..2)
                .map(|_| {
                    let (ledger, delivered, barrier) =
                        (ledger.clone(), delivered.clone(), barrier.clone());
                    scope.spawn(move || {
                        let command =
                            json!({"type":"prompt","message":"hi","clientMessageId":"m1"});
                        barrier.wait();
                        futures::executor::block_on(ledger.admit(
                            &command,
                            |hooks| {
                                delivered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                start(hooks)
                            },
                            None,
                        ))
                        .unwrap()
                        .unwrap()
                    })
                })
                .collect();
            admits
                .into_iter()
                .map(|admit| admit.join().unwrap())
                .collect()
        });
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(answers[0], answers[1]);
        assert_eq!(fake.custom(CLIENT_ADMISSION_ENTRY).len(), 1);
        ClientAdmissions::forget("ca-threads");
    }

    #[tokio::test]
    async fn a_cancelled_owner_frees_its_id_and_fails_its_joiners() {
        let (_fake, effect_session) = session("ca-cancel");
        let ledger = ClientAdmissions::for_session(&effect_session).await;
        let command = json!({"type":"prompt","message":"hi","clientMessageId":"m1"});
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (_never, held_owner) = tokio::sync::oneshot::channel();
        let mut owner = Box::pin(ledger.admit(&command, held(delivered.clone(), held_owner), None));
        assert!(futures::poll!(&mut owner).is_pending());
        let mut joiner = Box::pin(ledger.admit(&command, start, None));
        assert!(futures::poll!(&mut joiner).is_pending());
        drop(owner);
        assert!(matches!(joiner.await, Err(AdmitError::Failed(_))));
        let retried = ledger.admit(&command, start, None).await.unwrap().unwrap();
        assert_eq!(retried["state"], "running");
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        ClientAdmissions::forget("ca-cancel");
    }
}
