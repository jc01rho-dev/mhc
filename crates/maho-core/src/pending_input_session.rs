//! Port of senpi `packages/coding-agent/src/core/pending-input-session.ts`.
//!
//! The pending inputs of one AgentSession (senpi#3549): the store, opened on the first identified input,
//! and the agent queue port over it. Input without a client id never touches the store.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::{BoxFuture, FutureExt, Shared};
use maho_agent::agent::{QueuedDrain, QueuedGiveBack, QueuedInputPort};
use maho_agent::types::{AgentMessage, PendingQueue};
use maho_ai::types::{ContentBlock, ImageContent};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::pending_input_journal::{JournalSession, SessionPendingInputJournal};
use crate::pending_input_projection::{PendingInputProjection, PendingInputState};
use crate::pending_input_session_port::{
    ClientMessageIdOf, SessionQueuedInputPort, SessionQueuedInputPortOptions,
    create_session_queued_input_port,
};
use crate::pending_input_store::{
    PENDING_INPUT_TRANSITION, PendingInputChange, PendingInputError, PendingInputJournal,
    PendingInputRead, PendingInputStore, PendingInputStoreOptions, SubmitRequest,
};
use crate::pending_input_types::{
    CancelCause, MutationTarget, OperationOutcome, PendingInput, PendingInputEvent,
    PendingInputMode, PendingInputOperationResult, PendingInputPhase,
};

/// The client message id namespace of input a session move put back (`requeue_input`, senpi#6481). No client's
/// admission ledger holds these ids, so the session itself restores them to its queue when its journal opens.
pub const MOVE_REQUEUE_ID_PREFIX: &str = "move:";

/// The client message id namespace of input typed into the TUI (senpi#3549). Like a moved input it is in no
/// client's admission ledger, so the session restores it itself; and no sender waits on it, the person sees its
/// state instead.
pub const TUI_INPUT_ID_PREFIX: &str = "tui:";

/// Names the session the input was typed into: a fork copies the journal, and the input stays with the original.
pub fn tui_input_id(session_id: &str) -> String {
    format!("{TUI_INPUT_ID_PREFIX}{session_id}:{}", uuid::Uuid::new_v4())
}

/// A still-queued input no client's ledger holds, as the session's queue takes it when its journal opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequeuedInput {
    pub client_message_id: String,
    pub text: String,
    pub mode: PendingInputMode,
    pub queued_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IdentifiedInput {
    pub client_message_id: String,
    pub text: String,
    pub images: Vec<ImageContent>,
    /// Attachments other than images (upstream `content`).
    pub content: Vec<ContentBlock>,
    pub mode: PendingInputMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInputUpdate {
    pub lifetime_id: String,
    pub cursor: u64,
    pub changes: Vec<PendingInputProjection>,
}

#[derive(Clone)]
pub struct SessionPendingInputsOptions {
    pub session_manager: Arc<dyn JournalSession>,
    /// The session's own queue-id counter, so a store handle and the session's queued record share one id.
    pub next_queued_id: Arc<dyn Fn() -> String + Send + Sync>,
    /// Receives every committed change, in cursor order.
    pub on_change: Option<Arc<dyn Fn(PendingInputUpdate) + Send + Sync>>,
    /// Defaults to the session JSONL; injectable so tests can fail an append.
    pub journal: Option<Arc<dyn PendingInputJournal>>,
    /// Puts the still-queued inputs no client's ledger holds into the session's native queue. Called once, as the
    /// journal opens and before anything awaiting the store runs, so no drain, edit or listing can see the journal
    /// without them.
    pub restore_requeued: Option<Arc<dyn Fn(Vec<RequeuedInput>) + Send + Sync>>,
    /// Reads the client id a queued agent message carries (upstream reads `message.clientMessageId`).
    pub client_message_id_of: ClientMessageIdOf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingInputOutcome {
    Admitted {
        client_message_id: String,
        projection: Box<PendingInputProjection>,
    },
    NotAdmitted {
        client_message_id: String,
    },
}

/// Every input that still needs an outcome, plus an explicit answer for each id the caller already knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInputSnapshot {
    pub lifetime_id: String,
    pub through_cursor: u64,
    pub inputs: Vec<PendingInputProjection>,
    pub outcomes: Vec<PendingInputOutcome>,
}

/// The legacy answers of `dequeue_message` / `edit_queued_message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuedInputChangeOutcome {
    Removed,
    Edited,
    AlreadyDelivered,
    NotFound,
    Conflict,
}

impl QueuedInputChangeOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::Edited => "edited",
            Self::AlreadyDelivered => "already_delivered",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedInputChangeRequest {
    pub client_message_id: String,
    /// `None` removes the input; a string replaces its text.
    pub text: Option<String>,
    pub expected_revision: Option<u64>,
    pub effect_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreHandle {
    Queued { queued_id: String },
    Retired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPendingInputError {
    /// A reused client id with another payload.
    ClientMessageIdConflict {
        client_message_id: String,
    },
    /// The store changed an input that the native queue no longer held.
    Divergence {
        client_message_id: String,
        recorded: String,
        native: String,
    },
    Store(PendingInputError),
}

impl SessionPendingInputError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ClientMessageIdConflict { .. } => "client_message_id_conflict",
            Self::Divergence { .. } => "pending_input_divergence",
            Self::Store(error) => error.code(),
        }
    }
}

impl fmt::Display for SessionPendingInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientMessageIdConflict { client_message_id } => {
                write!(
                    f,
                    "Client message id {client_message_id} was already used for a different message."
                )
            }
            Self::Divergence {
                client_message_id,
                recorded,
                native,
            } => {
                write!(
                    f,
                    "Queued input {client_message_id} was {recorded} in its record but {native} in the queue."
                )
            }
            Self::Store(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for SessionPendingInputError {}

impl From<PendingInputError> for SessionPendingInputError {
    fn from(error: PendingInputError) -> Self {
        Self::Store(error)
    }
}

type StoreOpening = Shared<BoxFuture<'static, Result<Arc<PendingInputStore>, PendingInputError>>>;

/// Whether a clear has nothing to retire: neither a native id nor a moved input withheld at the open.
fn ids_is_empty(ids: &[String], unrestored_requeued: &Mutex<Vec<String>>) -> bool {
    ids.is_empty()
        && unrestored_requeued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
}

/// The pending inputs of one AgentSession (senpi#3549).
pub struct SessionPendingInputs {
    pub lifetime_id: String,
    options: SessionPendingInputsOptions,
    store_opening: Mutex<Option<StoreOpening>>,
    /// The store once its open finished; the synchronous guard in `AgentSession` reads it.
    opened_store: Arc<Mutex<Option<Arc<PendingInputStore>>>>,
    port: Mutex<Option<Arc<SessionQueuedInputPort>>>,
    attempts: Arc<AtomicU64>,
    /// Bumped synchronously by every clear, so a change can tell a clear it raced from a real divergence.
    clears: Arc<AtomicU64>,
    /// Moved inputs the store did not restore because a clear ran while it was opening: they never reached the
    /// native queue, so that clear retires them in the journal instead (senpi#6481). A retired id leaves this
    /// list in the same `record_cleared` that cancelled it, so later clears never hand it to the journal again;
    /// an id whose retire failed stays listed for the next clear to retry.
    unrestored_requeued: Arc<Mutex<Vec<String>>>,
    /// The opening's restore decision is atomic with a clear: `note_cleared` and the check-and-restore
    /// inside the opening future both take this lock before moving, so a clear acknowledged while the store
    /// opens can never be followed by that restore queuing its input after all (senpi#6481). Held only for
    /// the atomic bump, the restore call and the enqueue of an admitted input, never across an await.
    clears_gate: Arc<Mutex<()>>,
    /// Set by [`Self::retire`] under `clears_gate`.
    retired: AtomicBool,
}

type EnqueueSlot = Arc<Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>>;
type NativeSlot = Arc<Mutex<Option<Arc<dyn Fn() -> QueuedInputChangeOutcome + Send + Sync>>>>;

impl SessionPendingInputs {
    /// A session file that already holds pending inputs is recovered now: the agent's first drain must see
    /// them. The eager open is spawned when a tokio runtime is present; every later use awaits this same
    /// opening and surfaces its failure.
    pub fn new(options: SessionPendingInputsOptions) -> Arc<Self> {
        let inputs = Arc::new(Self {
            lifetime_id: uuid::Uuid::new_v4().to_string(),
            options,
            store_opening: Mutex::new(None),
            opened_store: Arc::new(Mutex::new(None)),
            port: Mutex::new(None),
            attempts: Arc::new(AtomicU64::new(0)),
            clears: Arc::new(AtomicU64::new(0)),
            unrestored_requeued: Arc::new(Mutex::new(Vec::new())),
            clears_gate: Arc::new(Mutex::new(())),
            retired: AtomicBool::new(false),
        });
        // PERF-DIVERGENCE(senpi pending-input-session.ts): upstream scans `getEntries()`; the session answers
        // from its unmaterialized entries instead of copying the history.
        let journaled = inputs
            .options
            .session_manager
            .has_custom_entry(PENDING_INPUT_TRANSITION);
        if journaled {
            let opening = inputs.store();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = opening.await;
                });
            }
        }
        inputs
    }

    /// Whether the store already opened and holds this input: only then does its record own the copy (senpi#4087).
    pub fn has_admitted(&self, client_message_id: &str) -> bool {
        self.opened_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|store| store.current(client_message_id).is_some())
    }

    /// How a restored input re-enters the native queue: under the store's rebound queue id while it is still
    /// queued; not at all once the store retired it; `None` when the store never held it.
    pub async fn restore_handle(
        &self,
        client_message_id: &str,
    ) -> Result<Option<RestoreHandle>, PendingInputError> {
        let Some(opening) = self.opening() else {
            return Ok(None);
        };
        let Some(input) = opening.await?.current(client_message_id) else {
            return Ok(None);
        };
        Ok(Some(if input.phase == PendingInputPhase::Queued {
            RestoreHandle::Queued {
                queued_id: input.handle.queued_id,
            }
        } else {
            RestoreHandle::Retired
        }))
    }

    /// Admits an identified input and, only when it is newly admitted, puts its native copy in the agent queue
    /// inside the same gated step. A repeated submit is answered from the record and enqueues nothing.
    pub async fn admit(
        self: &Arc<Self>,
        input: IdentifiedInput,
        enqueue: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Option<PendingInputOperationResult>, SessionPendingInputError> {
        let store = self.store().await?;
        let clears_at_start = self.clears.load(Ordering::SeqCst);
        let enqueue_slot: EnqueueSlot = Arc::new(Mutex::new(Some(
            Arc::new(enqueue) as Arc<dyn Fn(&str) + Send + Sync>
        )));
        let result: Result<
            Result<Option<PendingInputOperationResult>, PendingInputError>,
            PendingInputError,
        > = store
            .transaction({
                let enqueue_slot = enqueue_slot.clone();
                let self_for_recovery = self.clone();
                move |tx| async move {
                    let request = SubmitRequest {
                        client_message_id: input.client_message_id.clone(),
                        fingerprint: admission_fingerprint(&input),
                        text: input.text.clone(),
                        attachments: attachment_fingerprints(&input),
                        requested_mode: input.mode,
                    };
                    // Arm the native finish under the gate, before the submit append: only an uncertain
                    // append keeps it armed (the transaction drops settled finishes), so a replayed submit
                    // or an ordinary journal error never leaves a stale finish for a later recovery.
                    {
                        let inputs = self_for_recovery.clone();
                        let finish_id = input.client_message_id.clone();
                        let enqueue_slot = enqueue_slot.clone();
                        tx.arm_recovery_finish(Arc::new(move |recovered| {
                            let admitted = recovered
                                .iter()
                                .find(|entry| entry.client_message_id == finish_id);
                            if admitted
                                .is_some_and(|entry| entry.phase == PendingInputPhase::Queued)
                                && inputs.clears.load(Ordering::SeqCst) == clears_at_start
                                && let Some(admitted) = admitted
                            {
                                inputs.enqueue_admitted(&enqueue_slot, &admitted.handle.queued_id);
                            }
                        }));
                    }
                    let result = match tx.submit(request).await {
                        Ok(result) => result,
                        Err(error) => return Err(error),
                    };
                    let outcome = result.as_ref().map(|result| result.outcome);
                    if outcome == Some(OperationOutcome::ClientMessageIdConflict) {
                        return Err(PendingInputError::ClientMessageIdConflict {
                            client_message_id: input.client_message_id.clone(),
                        });
                    }
                    if outcome == Some(OperationOutcome::Admitted)
                        && let Some(admitted) = tx.current(&input.client_message_id)
                    {
                        self_for_recovery
                            .enqueue_admitted(&enqueue_slot, &admitted.handle.queued_id);
                    }
                    Ok::<_, PendingInputError>(result)
                }
            })
            .await;
        let result = result.and_then(|inner| inner);
        match result {
            Ok(result) => Ok(result),
            Err(error) => {
                if let PendingInputError::ClientMessageIdConflict { client_message_id } = &error {
                    return Err(SessionPendingInputError::ClientMessageIdConflict {
                        client_message_id: client_message_id.clone(),
                    });
                }
                Err(SessionPendingInputError::Store(error))
            }
        }
    }

    /// Edits or removes an identified input: the store transition is journaled first, and only when it answers
    /// `edited`/`removed` does `apply_native` change the native queue, inside the same gated step. Returns
    /// `None` when the store never admitted this input.
    pub async fn change(
        self: &Arc<Self>,
        request: QueuedInputChangeRequest,
        apply_native: impl Fn() -> QueuedInputChangeOutcome + Send + Sync + 'static,
    ) -> Result<Option<QueuedInputChangeOutcome>, SessionPendingInputError> {
        let Some(opening) = self.opening() else {
            return Ok(None);
        };
        let clears_at_start = self.clears.load(Ordering::SeqCst);
        let store = opening.await?;
        let native_slot: NativeSlot = Arc::new(Mutex::new(Some(
            Arc::new(apply_native) as Arc<dyn Fn() -> QueuedInputChangeOutcome + Send + Sync>
        )));
        let client_message_id = request.client_message_id.clone();
        let divergence: Arc<Mutex<Option<(String, String)>>> = Arc::default();
        let effect_id = request
            .effect_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let result = store
            .transaction({
                let native_slot = native_slot.clone();
                let effect_id = effect_id.clone();
                let inputs = self.clone();
                let divergence = divergence.clone();
                let recovery_inputs = self.clone();
                let recovery_id = request.client_message_id.clone();
                let recovery_effect = effect_id.clone();
                let recovery_native_slot = native_slot.clone();
                move |tx| async move {
                    // Arm the native check under the gate before the journal append: only an uncertain
                    // append keeps it armed, so a settled change (whose native slot was already taken)
                    // cannot leave a stale finish that later reports a false divergence.
                    {
                        let inputs = recovery_inputs.clone();
                        let client_message_id = recovery_id.clone();
                        let effect_id = recovery_effect.clone();
                        let native_slot = recovery_native_slot.clone();
                        tx.arm_recovery_finish(Arc::new(move |recovered| {
                            let input = recovered
                                .iter()
                                .find(|entry| entry.client_message_id == client_message_id);
                            let outcome = input.and_then(|input| {
                                input
                                    .operations
                                    .get(&effect_id)
                                    .map(|recorded| legacy_outcome(Some(recorded.result.outcome)))
                            });
                            if inputs.clears.load(Ordering::SeqCst) != clears_at_start
                                || !matches!(
                                    outcome,
                                    Some(QueuedInputChangeOutcome::Edited)
                                        | Some(QueuedInputChangeOutcome::Removed)
                                )
                            {
                                return;
                            }
                            let outcome = outcome.expect("edited or removed");
                            let native = native_slot
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .take()
                                .map_or(QueuedInputChangeOutcome::NotFound, |apply| apply());
                            if native != outcome {
                                crate::output_guard::maho_write_stderr(&format!(
                                    "pending_input_recovery_failed {} pending_input_divergence",
                                    client_message_id
                                ));
                            }
                        }));
                    }
                    let Some(current) = tx.current(&request.client_message_id) else {
                        return Ok::<_, PendingInputError>(None);
                    };
                    let target = MutationTarget {
                        effect_id: effect_id.clone(),
                        handle: current.handle.clone(),
                        expected_revision: request.expected_revision.unwrap_or(current.revision),
                    };
                    let event = match request.text {
                        None => PendingInputEvent::Remove { target },
                        Some(text) => PendingInputEvent::Edit {
                            target,
                            text,
                            attachments: current.attachments.clone(),
                        },
                    };
                    let result = tx.apply(&request.client_message_id, event).await?;
                    let outcome = legacy_outcome(result.map(|result| result.outcome));
                    if !matches!(
                        outcome,
                        QueuedInputChangeOutcome::Edited | QueuedInputChangeOutcome::Removed
                    ) {
                        return Ok(Some(outcome));
                    }
                    let native = native_slot
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take()
                        .map_or(QueuedInputChangeOutcome::NotFound, |apply| apply());
                    // A synchronous clear can empty the queue while the change is being journaled; its own record of
                    // the clear is queued behind this step and retires the input, so the change simply found nothing.
                    if native == QueuedInputChangeOutcome::NotFound
                        && inputs.clears.load(Ordering::SeqCst) != clears_at_start
                    {
                        return Ok(Some(QueuedInputChangeOutcome::NotFound));
                    }
                    if native != outcome {
                        *divergence
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some((outcome.as_str().to_owned(), native.as_str().to_owned()));
                        return Err(PendingInputError::Journal(
                            "pending_input_divergence".to_owned(),
                        ));
                    }
                    Ok(Some(outcome))
                }
            })
            .await;
        let result = result.and_then(|inner| inner);
        match result {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                if matches!(error, PendingInputError::AppendUncertain { .. }) {
                    return Err(SessionPendingInputError::Store(error));
                }
                let observed = divergence
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some((recorded, native)) = observed {
                    return Err(SessionPendingInputError::Divergence {
                        client_message_id,
                        recorded,
                        native,
                    });
                }
                Err(SessionPendingInputError::Store(error))
            }
        }
    }

    /// Bumps the clear counter synchronously; call it when the native queue is emptied, before awaiting
    /// [`Self::record_cleared`].
    pub fn note_cleared(&self) {
        let _gate = self
            .clears_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.clears.fetch_add(1, Ordering::SeqCst);
    }

    /// Call it when another session takes the place of this one under the same session object, before the native queue
    /// is emptied: what this record still holds, or is recording right now, never reaches that queue afterwards. It
    /// waits in its own journal, and is queued when that session reopens.
    pub fn retire(&self) {
        let _gate = self
            .clears_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.retired.store(true, Ordering::SeqCst);
        self.clears.fetch_add(1, Ordering::SeqCst);
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Puts an admitted input in the native queue once, unless this record was retired while the input was being saved.
    fn enqueue_admitted(&self, enqueue: &EnqueueSlot, queued_id: &str) {
        let _gate = self
            .clears_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_retired() {
            return;
        }
        let enqueue = enqueue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(enqueue) = enqueue {
            enqueue(queued_id);
        }
    }

    /// senpi `rejectBeforeDispatch` (senpi#6868): record the refusal of `client_message_ids` in the journal first,
    /// then remove the native copies (via `remove_native`), so a reopen never queues an input the session already
    /// refused. The native removal happens after the commit, not inside the same transaction; if the write fails
    /// the inputs stay queued and the caller hears about it.
    pub async fn reject_before_dispatch(
        &self,
        client_message_ids: &[String],
        reason: &str,
        code: Option<&str>,
        remove_native: impl FnOnce(),
    ) -> Result<(), String> {
        let Some(opening) = self.opening() else {
            remove_native();
            return Ok(());
        };
        if client_message_ids.is_empty() {
            remove_native();
            return Ok(());
        }
        let store = opening.await.map_err(|error| error.to_string())?;
        let ids = client_message_ids.to_vec();
        let reason = reason.to_owned();
        let code = code.map(str::to_owned);
        // The journal record lands before the native copies come out: if the write fails the inputs stay queued
        // and the caller hears about it, rather than a refusal that never recorded.
        match store
            .transaction(move |tx| async move {
                let changes: Vec<PendingInputChange> = ids
                    .into_iter()
                    .map(|client_message_id| PendingInputChange {
                        client_message_id,
                        event: PendingInputEvent::RejectBeforeDispatch {
                            reason: reason.clone(),
                            code: code.clone(),
                        },
                    })
                    .collect();
                tx.apply_all(changes).await?;
                Ok::<(), PendingInputError>(())
            })
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error.to_string()),
            Err(error) => return Err(error.to_string()),
        }
        remove_native();
        Ok(())
    }

    /// Records an explicit clear (Stop, `clear_queue`, unload with clearQueue) of identified inputs that just
    /// left the native queue: each still-queued one is removed, so a reopen never queues it again.
    pub async fn record_cleared(
        &self,
        client_message_ids: Vec<String>,
    ) -> Result<(), PendingInputError> {
        let Some(opening) = self.opening() else {
            self.note_cleared();
            return Ok(());
        };
        // Even with nothing native to clear, a clear that raced the opening store waits for it: the moved inputs
        // that opening withheld are retired before the clear is acknowledged (senpi#6481). An opening that failed
        // leaves `unrestored_requeued` empty (nothing was opened, so nothing was withheld), so an empty clear
        // still succeeds over a broken journal and only fails when it has inputs to retire.
        let store = match opening.await {
            Ok(store) => Some(store),
            Err(_error) if ids_is_empty(&client_message_ids, &self.unrestored_requeued) => {
                self.note_cleared();
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        self.note_cleared();
        let Some(store) = store else {
            return Ok(());
        };
        // The moved inputs this clear takes over stay listed until their retire has landed in the journal: a
        // failed retire must leave them for the next clear to try again, or a reopen would queue them after all.
        let withheld: Vec<String> = self
            .unrestored_requeued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut ids = client_message_ids;
        ids.extend(withheld.iter().cloned());
        if ids.is_empty() {
            return Ok(());
        }
        // One record for the whole clear: it lands or not as a unit, never split around a later entry.
        let retired: Result<(), PendingInputError> = store
            .transaction(move |tx| async move {
                let queued: Vec<PendingInputChange> = ids
                    .into_iter()
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .filter(|client_message_id| {
                        tx.current(client_message_id).map(|input| input.phase)
                            == Some(PendingInputPhase::Queued)
                    })
                    .map(|client_message_id| PendingInputChange {
                        client_message_id,
                        event: PendingInputEvent::Cancel {
                            cause: CancelCause::Stop,
                            consumer_fenced: true,
                        },
                    })
                    .collect();
                if !queued.is_empty() {
                    tx.apply_all(queued).await?;
                }
                Ok::<(), PendingInputError>(())
            })
            .await
            .and_then(|retired| retired);
        retired?;
        // Only now, with the retire durable, do the moved ids leave the list; a later clear then has nothing of
        // theirs left to hand the journal.
        self.unrestored_requeued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|id| !withheld.contains(id));
        Ok(())
    }

    /// The same pending inputs as `snapshot`, read without waiting for a change still being recorded.
    pub fn current(&self) -> Vec<PendingInputProjection> {
        let store = self
            .opened_store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        unresolved_inputs(store.as_deref())
    }

    /// Pending inputs (queued, sending, failed) and the outcome of each known id, consistent through
    /// `through_cursor`. Absence from `inputs` is never an outcome.
    pub async fn snapshot(
        &self,
        known_client_message_ids: &[String],
    ) -> Result<PendingInputSnapshot, PendingInputError> {
        let store = match self.opening() {
            Some(opening) => Some(opening.await?),
            None => None,
        };
        let inputs = unresolved_inputs(store.as_deref());
        let outcomes = known_client_message_ids
            .iter()
            .map(|client_message_id| {
                match store.as_ref().map(|store| store.read(client_message_id)) {
                    Some(PendingInputRead::Admitted { projection }) => {
                        PendingInputOutcome::Admitted {
                            client_message_id: client_message_id.clone(),
                            projection,
                        }
                    }
                    _ => PendingInputOutcome::NotAdmitted {
                        client_message_id: client_message_id.clone(),
                    },
                }
            })
            .collect();
        Ok(PendingInputSnapshot {
            lifetime_id: self.lifetime_id.clone(),
            through_cursor: store.map(|store| store.through_cursor()).unwrap_or(0),
            inputs,
            outcomes,
        })
    }

    /// Whether a failed claim or release holds this exact message until the next claim: the native queue no
    /// longer has it, so an edit or removal of a still-queued input applies to that copy instead (senpi#4045).
    pub fn holds_retained(&self, message: &AgentMessage) -> bool {
        self.port
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|port| port.holds_retained(message))
    }

    /// Edits the copy a failed claim or release holds, keeping its reservation (senpi#4045).
    pub fn replace_retained(&self, message: &AgentMessage, next: &AgentMessage) -> bool {
        self.port
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|port| port.replace_retained(message, next))
    }

    /// Removes the copy a failed claim or release holds, so the next claim sends nothing for it (senpi#4045).
    pub fn remove_retained(&self, message: &AgentMessage) -> bool {
        self.port
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|port| port.remove_retained(message))
    }

    /// The agent's queue port. Before the store opens nothing identified is queued, so it drains natively.
    pub fn queued_input_port(self: &Arc<Self>) -> Arc<dyn QueuedInputPort> {
        Arc::new(SessionPort {
            inputs: self.clone(),
        })
    }

    fn opening(&self) -> Option<StoreOpening> {
        self.opening_slot().clone()
    }

    fn opening_slot(&self) -> MutexGuard<'_, Option<StoreOpening>> {
        self.store_opening
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn store(self: &Arc<Self>) -> StoreOpening {
        let mut slot = self.opening_slot();
        if let Some(opening) = slot.as_ref() {
            return opening.clone();
        }
        let journal: Arc<dyn PendingInputJournal> = match &self.options.journal {
            Some(journal) => journal.clone(),
            None => Arc::new(SessionPendingInputJournal::new(
                self.options.session_manager.clone(),
            )),
        };
        let options = PendingInputStoreOptions {
            journal,
            lifetime_id: self.lifetime_id.clone(),
            next_queued_id: self.options.next_queued_id.clone(),
            dispatch: None,
            restore_to_draft: None,
            on_recovered: None,
            // The agent port commits consumption before any provider sees an input, so an attempt left `sending`
            // by a crash was never sent and returns to the queue under its id (T28).
            uncommitted_attempts_are_unsent: true,
            on_listener_error: None,
        };
        let on_change = self.options.on_change.clone();
        let restore_requeued = self.options.restore_requeued.clone();
        let unrestored_requeued = self.unrestored_requeued.clone();
        let clears = self.clears.clone();
        let clears_gate = self.clears_gate.clone();
        let lifetime_id = self.lifetime_id.clone();
        let session_id = self.options.session_manager.session_id().to_owned();
        let opened_store = self.opened_store.clone();
        let clears_at_open = self.clears.load(Ordering::SeqCst);
        let opening = async move {
            let store = PendingInputStore::open(options).await?;
            remove_inputs_of_original(&store, &session_id).await?;
            fail_unrestorable_inputs(&store).await?;
            let requeued = requeued_inputs(&store);
            // A clear acknowledged while the journal was opening covers these too: they are retired, never queued.
            // The decision and the restore are one step under the same gate `note_cleared` takes, so a clear
            // cannot land between the check and the restore and still lose its input (senpi#6481).
            {
                let _gate = clears_gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if clears.load(Ordering::SeqCst) == clears_at_open {
                    if let Some(restore) = restore_requeued {
                        restore(requeued);
                    }
                } else {
                    *unrestored_requeued
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = requeued
                        .into_iter()
                        .map(|input| input.client_message_id)
                        .collect();
                }
            }
            // The restore must beat every caller awaiting this opening, so it runs before `opened_store` is set:
            // a caller that saw the store open could otherwise drain, edit or clear before the moved input queued.
            *opened_store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(store.clone());
            if let Some(on_change) = on_change {
                store.subscribe(Arc::new(
                    move |projections: &[PendingInputProjection], cursor: u64| {
                        on_change(PendingInputUpdate {
                            lifetime_id: lifetime_id.clone(),
                            cursor,
                            changes: projections.to_vec(),
                        });
                        Ok::<(), String>(())
                    },
                ));
            }
            Ok::<_, PendingInputError>(store)
        }
        .boxed()
        .shared();
        *slot = Some(opening.clone());
        opening
    }

    async fn open_port(&self) -> Result<Option<Arc<SessionQueuedInputPort>>, PendingInputError> {
        let Some(opening) = self.opening() else {
            return Ok(None);
        };
        let store = opening.await?;
        let mut port = self
            .port
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if port.is_none() {
            let attempts = self.attempts.clone();
            let lifetime_id = self.lifetime_id.clone();
            let clears = self.clears.clone();
            *port = Some(create_session_queued_input_port(
                SessionQueuedInputPortOptions {
                    store,
                    owner_id: format!("{}:{}", std::process::id(), self.lifetime_id),
                    writer_generation: 1,
                    next_attempt_id: Arc::new(move || {
                        format!(
                            "{lifetime_id}:{}",
                            attempts.fetch_add(1, Ordering::SeqCst) + 1
                        )
                    }),
                    client_message_id_of: self.options.client_message_id_of.clone(),
                    clear_generation: Some(Arc::new(move || clears.load(Ordering::SeqCst))),
                },
            ));
        }
        Ok(port.clone())
    }
}

struct SessionPort {
    inputs: Arc<SessionPendingInputs>,
}

fn unresolved_inputs(store: Option<&PendingInputStore>) -> Vec<PendingInputProjection> {
    store
        .map(PendingInputStore::snapshot)
        .unwrap_or_default()
        .into_iter()
        .filter(|input| {
            !matches!(
                input.state,
                PendingInputState::Delivered | PendingInputState::Removed
            )
        })
        .collect()
}

/// The still-queued inputs only this journal knows: no client replays them.
fn session_owned_inputs(store: &PendingInputStore) -> Vec<PendingInput> {
    store
        .snapshot()
        .iter()
        .filter(|projection| {
            projection
                .client_message_id
                .starts_with(MOVE_REQUEUE_ID_PREFIX)
                || projection
                    .client_message_id
                    .starts_with(TUI_INPUT_ID_PREFIX)
        })
        .filter_map(|projection| {
            let input = store.current(&projection.client_message_id)?;
            (input.phase == PendingInputPhase::Queued).then_some(input)
        })
        .collect()
}

/// A fork's journal starts as a copy: what was typed into the original waits, or failed, there and not here too.
async fn remove_inputs_of_original(
    store: &PendingInputStore,
    session_id: &str,
) -> Result<(), PendingInputError> {
    let own_prefix = format!("{TUI_INPUT_ID_PREFIX}{session_id}:");
    for projection in unresolved_inputs(Some(store)) {
        let client_message_id = projection.client_message_id;
        if !client_message_id.starts_with(TUI_INPUT_ID_PREFIX)
            || client_message_id.starts_with(&own_prefix)
        {
            continue;
        }
        let Some(input) = store.current(&client_message_id) else {
            continue;
        };
        store
            .apply(
                &client_message_id,
                PendingInputEvent::Remove {
                    target: MutationTarget {
                        effect_id: uuid::Uuid::new_v4().to_string(),
                        handle: input.handle,
                        expected_revision: input.revision,
                    },
                },
            )
            .await?;
    }
    Ok(())
}

/// The journal keeps only fingerprints of attachments: such an input fails visibly instead of being sent without them.
async fn fail_unrestorable_inputs(store: &PendingInputStore) -> Result<(), PendingInputError> {
    for input in session_owned_inputs(store) {
        if input.attachments.is_empty() {
            continue;
        }
        store
            .apply(
                &input.client_message_id,
                PendingInputEvent::RejectBeforeDispatch {
                    reason: "its attachments were not kept when the session closed".to_owned(),
                    code: None,
                },
            )
            .await?;
    }
    Ok(())
}

fn requeued_inputs(store: &PendingInputStore) -> Vec<RequeuedInput> {
    session_owned_inputs(store)
        .into_iter()
        .map(|input| RequeuedInput {
            client_message_id: input.client_message_id,
            text: input.text,
            mode: input.requested_mode,
            queued_id: input.handle.queued_id,
        })
        .collect()
}

impl QueuedInputPort for SessionPort {
    fn claim(
        &self,
        queue: PendingQueue,
        drain: QueuedDrain,
    ) -> BoxFuture<'static, Vec<AgentMessage>> {
        let inputs = self.inputs.clone();
        Box::pin(async move {
            match inputs.open_port().await {
                Ok(Some(port)) => port.claim(queue, drain).await,
                Ok(None) => drain(),
                Err(error) => {
                    // The store is unavailable: nothing identified can be reserved, so nothing is delivered.
                    eprintln!("pending input claim failed: {error}");
                    Vec::new()
                }
            }
        })
    }

    fn commit_consumption(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
    ) -> BoxFuture<'static, Result<(), String>> {
        let inputs = self.inputs.clone();
        Box::pin(async move {
            match inputs
                .open_port()
                .await
                .map_err(|error| error.to_string())?
            {
                Some(port) => port.commit_consumption(queue, messages).await,
                None => Ok(()),
            }
        })
    }

    fn release(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        give_back: QueuedGiveBack,
    ) -> BoxFuture<'static, ()> {
        let inputs = self.inputs.clone();
        Box::pin(async move {
            match inputs.open_port().await {
                Ok(Some(port)) => port.release(queue, messages, give_back).await,
                Ok(None) => {
                    (give_back.restore)();
                }
                Err(error) => eprintln!("pending input release failed: {error}"),
            }
        })
    }
}

fn admission_fingerprint(input: &IdentifiedInput) -> String {
    let images = attachment_fingerprints(input);
    let mode = serde_json::to_value(input.mode).unwrap_or(Value::Null);
    sha256(&serde_json::json!([mode, input.text, images]).to_string())
}

fn attachment_fingerprints(input: &IdentifiedInput) -> Vec<String> {
    let content = input.content.iter().map(|block| {
        let encoded = serde_json::to_string(block).unwrap_or_default();
        format!("content:{}", sha256(&encoded))
    });
    content
        .chain(input.images.iter().map(attachment_fingerprint))
        .collect()
}

fn attachment_fingerprint(image: &ImageContent) -> String {
    format!("{}:{}", image.mime_type, sha256(&image.data))
}

fn sha256(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// `sending` keeps the legacy spelling `already_delivered` (the handoff began); the snapshot says `sending`.
fn legacy_outcome(outcome: Option<OperationOutcome>) -> QueuedInputChangeOutcome {
    match outcome {
        Some(OperationOutcome::Edited) => QueuedInputChangeOutcome::Edited,
        Some(OperationOutcome::Removed) => QueuedInputChangeOutcome::Removed,
        Some(OperationOutcome::Conflict) => QueuedInputChangeOutcome::Conflict,
        Some(OperationOutcome::AlreadyDelivered | OperationOutcome::Sending) => {
            QueuedInputChangeOutcome::AlreadyDelivered
        }
        _ => QueuedInputChangeOutcome::NotFound,
    }
}

#[cfg(test)]
mod tests {
    //! senpi `test/suite/pending-input-session.test.ts` (the `SessionPendingInputs` cases; the AgentSession
    //! harness cases need the session wiring, which lives in the drift-owned `agent_session.rs`).
    use super::*;
    use crate::pending_input_journal::JournalSession;
    use crate::pending_input_session_port::test_support::{id_by_text, queued_user};
    use crate::pending_input_store::{PendingInputJournalRecord, test_support::MemoryJournal};

    /// An in-memory session (upstream `SessionManager.inMemory()`).
    #[derive(Default)]
    struct MemorySession {
        entries: Mutex<Vec<Value>>,
    }

    #[async_trait::async_trait]
    impl JournalSession for MemorySession {
        fn append_custom_entry(&self, custom_type: &str, data: Value) -> bool {
            if let Ok(mut entries) = self.entries.lock() {
                entries.push(
                    serde_json::json!({"type": "custom", "customType": custom_type, "data": data}),
                );
            }
            true
        }
        async fn persist_header_now(&self) -> Result<(), String> {
            Ok(())
        }
        fn entries(&self) -> Vec<Value> {
            self.entries
                .lock()
                .map(|entries| entries.clone())
                .unwrap_or_default()
        }
        fn session_id(&self) -> String {
            "s".into()
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn is_persisted(&self) -> bool {
            false
        }
        fn is_transcript_flushed(&self) -> bool {
            false
        }
    }

    fn inputs_over(
        session: Arc<MemorySession>,
        journal: Option<Arc<dyn PendingInputJournal>>,
    ) -> Arc<SessionPendingInputs> {
        let next = Arc::new(AtomicU64::new(0));
        SessionPendingInputs::new(SessionPendingInputsOptions {
            session_manager: session,
            next_queued_id: Arc::new(move || {
                format!("q_{}", next.fetch_add(1, Ordering::SeqCst) + 1)
            }),
            on_change: None,
            journal,
            restore_requeued: None,
            client_message_id_of: id_by_text(&[
                ("queued", "queued"),
                ("cut", "cut"),
                ("done", "done"),
            ]),
        })
    }

    fn identified(id: &str, text: &str) -> IdentifiedInput {
        IdentifiedInput {
            client_message_id: id.into(),
            text: text.into(),
            images: Vec::new(),
            content: Vec::new(),
            mode: PendingInputMode::FollowUp,
        }
    }

    fn edit_request(text: &str) -> QueuedInputChangeRequest {
        QueuedInputChangeRequest {
            client_message_id: "c-1".into(),
            text: Some(text.into()),
            expected_revision: None,
            effect_id: None,
        }
    }

    /// A journal that lands the append and then reports it uncertain once, then records normally: the shape
    /// senpi#4045's recovery is built for.
    struct UncertainOnceJournal {
        inner: Arc<MemoryJournal>,
        fired: AtomicU64,
        fail_from: u64,
    }

    #[async_trait::async_trait]
    impl PendingInputJournal for UncertainOnceJournal {
        async fn append(
            &self,
            record: &PendingInputJournalRecord,
        ) -> Result<(), PendingInputError> {
            let seen = self.fired.fetch_add(1, Ordering::SeqCst) + 1;
            if seen == self.fail_from {
                self.inner.append(record).await?;
                return Err(PendingInputError::AppendUncertain {
                    cursor: record.cursor,
                    message: "EIO".into(),
                });
            }
            self.inner.append(record).await
        }

        async fn read(&self) -> Result<Vec<PendingInputJournalRecord>, PendingInputError> {
            self.inner.read().await
        }
    }

    /// senpi#4045: an uncertain admit arms its native finish under the gate, so the next command's recovery
    /// enqueues the native copy even though the first caller was told the append failed.
    #[tokio::test]
    async fn an_uncertain_admit_finishes_its_native_half_on_the_next_recovery() {
        let journal = Arc::new(UncertainOnceJournal {
            inner: Arc::new(MemoryJournal::default()),
            fired: AtomicU64::new(0),
            fail_from: 1,
        });
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        let enqueued = Arc::new(Mutex::new(Vec::<String>::new()));
        let tracked = enqueued.clone();
        let result = inputs
            .admit(identified("c-1", "draft"), move |queued_id: &str| {
                if let Ok(mut queue) = tracked.lock() {
                    queue.push(queued_id.to_owned());
                }
            })
            .await;
        assert_eq!(
            result.err().map(|error| error.code()),
            Some("pending_input_append_uncertain")
        );
        assert!(
            enqueued
                .lock()
                .map(|queue| queue.is_empty())
                .unwrap_or(false),
            "the failed admit enqueued nothing natively"
        );
        // The next command recovers under the gate: the armed finish runs, so the journalled input gets its
        // native copy instead of being stranded in the journal alone.
        assert!(
            inputs
                .admit(identified("c-2", "second"), |_| {})
                .await
                .is_ok()
        );
        assert_eq!(
            enqueued
                .lock()
                .map(|queue| queue.clone())
                .unwrap_or_default(),
            vec!["q_1".to_owned()]
        );
        assert!(inputs.has_admitted("c-1"));
    }

    /// A settled admit drops the finish it armed: replaying the same client id enqueues nothing, and a later
    /// uncertain append on another input must not resurrect that stale finish into a duplicate enqueue.
    #[tokio::test]
    async fn a_settled_replayed_admit_drops_its_armed_finish_before_a_later_uncertain_append() {
        // Appends: 1 = first admit lands, 2 = the uncertain third admit lands but reports uncertain,
        // 3 = the recovery checkpoint. The replay between them appends nothing.
        let journal = Arc::new(UncertainOnceJournal {
            inner: Arc::new(MemoryJournal::default()),
            fired: AtomicU64::new(0),
            fail_from: 2,
        });
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        let enqueued = Arc::new(Mutex::new(Vec::<String>::new()));
        let first_tracked = enqueued.clone();
        assert!(
            inputs
                .admit(identified("c-1", "draft"), move |queued_id: &str| {
                    if let Ok(mut queue) = first_tracked.lock() {
                        queue.push(queued_id.to_owned());
                    }
                })
                .await
                .is_ok()
        );
        assert_eq!(
            enqueued
                .lock()
                .map(|queue| queue.clone())
                .unwrap_or_default(),
            vec!["q_1".to_owned()]
        );
        // Replay: same id, same payload. It answers from the record and must take no native copy.
        let replay_tracked = enqueued.clone();
        let replay = inputs
            .admit(identified("c-1", "draft"), move |queued_id: &str| {
                if let Ok(mut queue) = replay_tracked.lock() {
                    queue.push(queued_id.to_owned());
                }
            })
            .await;
        assert_eq!(
            replay.expect("replay answers").map(|result| result.outcome),
            Some(OperationOutcome::Replayed)
        );
        assert_eq!(
            enqueued
                .lock()
                .map(|queue| queue.clone())
                .unwrap_or_default(),
            vec!["q_1".to_owned()],
            "the replay took no native copy"
        );
        // A later uncertain append (another input) triggers a recovery: only its own finish may run.
        let second_tracked = enqueued.clone();
        let uncertain = inputs
            .admit(identified("c-2", "second"), move |queued_id: &str| {
                if let Ok(mut queue) = second_tracked.lock() {
                    queue.push(queued_id.to_owned());
                }
            })
            .await;
        assert_eq!(
            uncertain.err().map(|error| error.code()),
            Some("pending_input_append_uncertain")
        );
        let recovery_tracked = enqueued.clone();
        assert!(
            inputs
                .admit(identified("c-3", "third"), move |queued_id: &str| {
                    if let Ok(mut queue) = recovery_tracked.lock() {
                        queue.push(queued_id.to_owned());
                    }
                })
                .await
                .is_ok()
        );
        assert_eq!(
            enqueued
                .lock()
                .map(|queue| queue.clone())
                .unwrap_or_default(),
            vec!["q_1".to_owned(), "q_2".to_owned(), "q_3".to_owned()],
            "recovery enqueued only the uncertain input, never the replayed one again"
        );
    }

    /// A settled change drops the finish it armed: its native slot was already taken, so a later recovery
    /// must not run the stale finish and report a false divergence for the already-applied edit.
    #[tokio::test]
    async fn a_settled_change_drops_its_armed_finish_before_a_later_recovery() {
        // Appends: 1 = admit, 2 = settled edit, 3 = uncertain admit of another input, 4 = recovery checkpoint.
        let journal = Arc::new(UncertainOnceJournal {
            inner: Arc::new(MemoryJournal::default()),
            fired: AtomicU64::new(0),
            fail_from: 3,
        });
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        let applied = Arc::new(AtomicU64::new(0));
        let counted = applied.clone();
        let changed = inputs
            .change(edit_request("final"), move || {
                counted.fetch_add(1, Ordering::SeqCst);
                QueuedInputChangeOutcome::Edited
            })
            .await;
        assert_eq!(changed, Ok(Some(QueuedInputChangeOutcome::Edited)));
        assert_eq!(applied.load(Ordering::SeqCst), 1);
        // The later uncertain admit + next-command recovery runs only that admit's own finish.
        assert_eq!(
            inputs
                .admit(identified("c-9", "later"), |_| {})
                .await
                .err()
                .map(|error| error.code()),
            Some("pending_input_append_uncertain")
        );
        assert!(
            inputs
                .admit(identified("c-10", "trigger"), |_| {})
                .await
                .is_ok()
        );
        assert_eq!(
            applied.load(Ordering::SeqCst),
            1,
            "the settled change's stale finish never ran again"
        );
    }

    /// senpi#4087: only an input the opened store holds is in durable custody.
    #[tokio::test]
    async fn an_input_is_admitted_only_once_the_store_holds_it() {
        let inputs = inputs_over(Arc::default(), Some(Arc::new(MemoryJournal::default())));
        assert!(!inputs.has_admitted("c-1"));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        assert!(inputs.has_admitted("c-1"));
        assert!(!inputs.has_admitted("c-2"));
    }

    #[tokio::test]
    async fn leaves_the_native_queue_alone_when_the_record_of_the_change_cannot_be_saved() {
        let journal = Arc::new(MemoryJournal::default());
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        journal.fail_when(|_| true);
        let native_changed = Arc::new(AtomicU64::new(0));
        let counted = native_changed.clone();
        let result = inputs
            .change(edit_request("final"), move || {
                counted.fetch_add(1, Ordering::SeqCst);
                QueuedInputChangeOutcome::Edited
            })
            .await;
        assert_eq!(
            result.map_err(|error| error.to_string()),
            Err("disk full".to_owned())
        );
        assert_eq!(native_changed.load(Ordering::SeqCst), 0);
    }

    /// senpi#6868 (row 192): a usage-hold refusal lands in the journal with its typed code, and only then
    /// does the native copy leave the queue.
    #[tokio::test]
    async fn a_refusal_before_dispatch_records_its_code_then_removes_the_native_copy() {
        let journal = Arc::new(MemoryJournal::default());
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        let removed = Arc::new(AtomicU64::new(0));
        let counted = removed.clone();
        let code = crate::retry_fallback::usage_limit::AccountUsageLimitRefusal::CODE;
        inputs
            .reject_before_dispatch(
                &["c-1".to_owned()],
                "limit reached",
                Some(code),
                move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await
            .expect("the refusal is recorded");
        assert_eq!(removed.load(Ordering::SeqCst), 1);
        let snapshot = inputs
            .snapshot(&["c-1".to_owned()])
            .await
            .expect("snapshot");
        let failure = snapshot
            .inputs
            .iter()
            .find(|input| input.client_message_id == "c-1")
            .and_then(|input| input.failure.clone())
            .expect("the refused input carries its failure");
        assert_eq!(failure.code.as_deref(), Some(code));
        assert_eq!(failure.reason, "limit reached");
    }

    /// The journal record lands before the native copy leaves: a refusal whose record cannot be saved
    /// leaves the input queued and tells the caller.
    #[tokio::test]
    async fn a_refusal_before_dispatch_that_cannot_be_saved_keeps_the_native_copy() {
        let journal = Arc::new(MemoryJournal::default());
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        journal.fail_when(|_| true);
        let removed = Arc::new(AtomicU64::new(0));
        let counted = removed.clone();
        let result = inputs
            .reject_before_dispatch(
                &["c-1".to_owned()],
                "limit reached",
                Some(crate::retry_fallback::usage_limit::AccountUsageLimitRefusal::CODE),
                move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                },
            )
            .await;
        assert_eq!(result, Err("disk full".to_owned()));
        assert_eq!(
            removed.load(Ordering::SeqCst),
            0,
            "the native copy stays queued"
        );
    }

    #[tokio::test]
    async fn answers_not_found_when_a_clear_emptied_the_queue_while_the_edit_was_being_saved() {
        let journal = Arc::new(MemoryJournal::default());
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        let native_queued = Arc::new(Mutex::new(true));
        // The clear lands while the edit is journaled: the native copy is gone and the clear is counted.
        let (clearing, flag) = (inputs.clone(), native_queued.clone());
        journal.fail_when(move |_| {
            if let Ok(mut queued) = flag.lock() {
                *queued = false;
            }
            clearing.note_cleared();
            false
        });
        let still_queued = native_queued.clone();
        let outcome = inputs
            .change(edit_request("final"), move || {
                if still_queued.lock().map(|queued| *queued).unwrap_or(false) {
                    QueuedInputChangeOutcome::Edited
                } else {
                    QueuedInputChangeOutcome::NotFound
                }
            })
            .await;
        assert_eq!(outcome, Ok(Some(QueuedInputChangeOutcome::NotFound)));
        journal.fail_when(|_| false);
        assert!(inputs.record_cleared(vec!["c-1".into()]).await.is_ok());
        let last = journal
            .records()
            .last()
            .map(|record| (record.input.client_message_id.clone(), record.input.phase));
        assert_eq!(last, Some(("c-1".to_owned(), PendingInputPhase::Removed)));
    }

    /// `/new` and `/resume` keep the session object, so an input saved just as they land must not join the next
    /// session's queue: it stays queued in the record of the session it was typed into.
    #[tokio::test]
    async fn an_input_saved_while_its_session_is_replaced_stays_in_the_record_only() {
        let journal = Arc::new(MemoryJournal::default());
        let inputs = inputs_over(Arc::default(), Some(journal.clone()));
        let replaced = inputs.clone();
        journal.fail_when(move |_| {
            replaced.retire();
            false
        });
        let enqueued = Arc::new(AtomicU64::new(0));
        let count = enqueued.clone();
        let admitted = inputs
            .admit(identified("c-1", "typed"), move |_| {
                count.fetch_add(1, Ordering::SeqCst);
            })
            .await;
        assert!(admitted.is_ok(), "{admitted:?}");
        assert_eq!(enqueued.load(Ordering::SeqCst), 0);
        let last = journal
            .records()
            .last()
            .map(|record| (record.input.client_message_id.clone(), record.input.phase));
        assert_eq!(last, Some(("c-1".to_owned(), PendingInputPhase::Queued)));
    }

    #[tokio::test]
    async fn still_refuses_a_missing_native_copy_that_no_clear_explains() {
        let inputs = inputs_over(Arc::default(), Some(Arc::new(MemoryJournal::default())));
        assert!(
            inputs
                .admit(identified("c-1", "draft"), |_| {})
                .await
                .is_ok()
        );
        let result = inputs
            .change(edit_request("final"), || QueuedInputChangeOutcome::NotFound)
            .await;
        assert_eq!(
            result.err().map(|error| error.code()),
            Some("pending_input_divergence")
        );
    }

    #[tokio::test]
    async fn queues_a_repeated_identical_submit_once_and_refuses_a_reused_id() {
        let inputs = inputs_over(Arc::default(), Some(Arc::new(MemoryJournal::default())));
        let enqueued = Arc::new(Mutex::new(Vec::<String>::new()));
        let enqueue = {
            let enqueued = enqueued.clone();
            move |id: &str| {
                if let Ok(mut enqueued) = enqueued.lock() {
                    enqueued.push(id.to_owned());
                }
            }
        };
        let first = inputs
            .admit(identified("c-1", "draft"), enqueue.clone())
            .await;
        let again = inputs
            .admit(identified("c-1", "draft"), enqueue.clone())
            .await;
        assert_eq!(
            first.ok().flatten().map(|r| r.outcome),
            Some(OperationOutcome::Admitted)
        );
        assert_eq!(
            again.ok().flatten().map(|r| r.outcome),
            Some(OperationOutcome::Replayed)
        );
        assert_eq!(
            enqueued.lock().map(|e| e.clone()).unwrap_or_default(),
            vec!["q_1".to_owned()]
        );
        let conflict = inputs.admit(identified("c-1", "other"), enqueue).await;
        assert_eq!(
            conflict.err().map(|error| error.code()),
            Some("client_message_id_conflict")
        );
    }

    #[tokio::test]
    async fn reports_a_failed_eager_open_to_the_next_caller() {
        let journal = Arc::new(MemoryJournal::default());
        let session = Arc::new(MemorySession::default());
        let before = inputs_over(session.clone(), Some(journal.clone()));
        assert!(before.admit(identified("c-1", "q"), |_| {}).await.is_ok());
        let record = journal
            .records()
            .first()
            .cloned()
            .unwrap_or_else(|| panic!("record"));
        session.append_custom_entry(
            PENDING_INPUT_TRANSITION,
            serde_json::to_value(&record).unwrap_or_default(),
        );
        journal.fail_when(|_| true);
        let after = inputs_over(session, Some(journal.clone()));
        let snapshot = after.snapshot(&[]).await;
        assert_eq!(
            snapshot.err().map(|error| error.to_string()),
            Some("disk full".to_owned())
        );
    }

    #[tokio::test]
    async fn recovers_a_queued_input_and_an_attempt_cut_off_before_delivery_and_retires_a_delivered_one()
     {
        let journal = Arc::new(MemoryJournal::default());
        let before = inputs_over(Arc::default(), Some(journal.clone()));
        for id in ["queued", "cut", "done"] {
            assert!(before.admit(identified(id, id), |_| {}).await.is_ok());
        }
        let port = before.queued_input_port();
        let (cut, done) = (queued_user("cut"), queued_user("done"));
        let drained = vec![cut, done.clone()];
        let claimed = port
            .claim(PendingQueue::FollowUp, Arc::new(move || drained.clone()))
            .await;
        assert_eq!(claimed.len(), 2);
        assert_eq!(
            port.commit_consumption(PendingQueue::FollowUp, vec![done])
                .await,
            Ok(())
        );

        let reopened_session = Arc::new(MemorySession::default());
        for record in journal.records() {
            reopened_session.append_custom_entry(
                PENDING_INPUT_TRANSITION,
                serde_json::to_value(&record).unwrap_or_default(),
            );
        }
        let after = inputs_over(reopened_session, Some(journal.clone()));
        let queued_handle = |handle: Result<Option<RestoreHandle>, PendingInputError>| matches!(handle, Ok(Some(RestoreHandle::Queued { queued_id })) if queued_id.starts_with("q_"));
        assert!(queued_handle(after.restore_handle("queued").await));
        assert!(queued_handle(after.restore_handle("cut").await));
        assert_eq!(
            after.restore_handle("done").await,
            Ok(Some(RestoreHandle::Retired))
        );
        assert_eq!(after.restore_handle("never-admitted").await, Ok(None));
    }

    fn inputs_with_restore(
        session: Arc<MemorySession>,
        journal: Option<Arc<dyn PendingInputJournal>>,
        restored: Arc<Mutex<Vec<RequeuedInput>>>,
    ) -> Arc<SessionPendingInputs> {
        let next = Arc::new(AtomicU64::new(0));
        SessionPendingInputs::new(SessionPendingInputsOptions {
            session_manager: session,
            next_queued_id: Arc::new(move || {
                format!("q_{}", next.fetch_add(1, Ordering::SeqCst) + 1)
            }),
            on_change: None,
            journal,
            restore_requeued: Some(Arc::new(move |inputs| {
                if let Ok(mut slot) = restored.lock() {
                    slot.extend(inputs);
                }
            })),
            client_message_id_of: id_by_text(&[
                ("queued", "queued"),
                ("cut", "cut"),
                ("done", "done"),
            ]),
        })
    }

    struct HeldReadJournal {
        inner: Arc<MemoryJournal>,
        release: tokio::sync::Notify,
        entered: tokio::sync::Notify,
        reads: AtomicU64,
    }
    #[async_trait::async_trait]
    impl PendingInputJournal for HeldReadJournal {
        async fn append(
            &self,
            record: &PendingInputJournalRecord,
        ) -> Result<(), PendingInputError> {
            self.inner.append(record).await
        }
        async fn read(&self) -> Result<Vec<PendingInputJournalRecord>, PendingInputError> {
            self.entered.notify_one();
            if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
                self.release.notified().await;
            }
            self.inner.read().await
        }
    }

    #[tokio::test]
    async fn opens_a_moved_back_input_once_and_retires_it_instead_when_a_clear_raced_the_opening() {
        let journal = Arc::new(MemoryJournal::default());
        let before = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            before
                .admit(identified("move:m1:0", "put back"), |_| {})
                .await
                .is_ok()
        );
        assert!(
            before
                .admit(identified("client-1", "kept aside"), |_| {})
                .await
                .is_ok()
        );
        let reopened_session = Arc::new(MemorySession::default());
        for record in journal.records() {
            reopened_session.append_custom_entry(
                PENDING_INPUT_TRANSITION,
                serde_json::to_value(&record).unwrap_or_default(),
            );
        }
        let restored = Arc::new(Mutex::new(Vec::new()));
        let after = inputs_with_restore(
            reopened_session.clone(),
            Some(journal.clone()),
            restored.clone(),
        );
        assert!(after.snapshot(&[]).await.is_ok());
        let restored_now = restored.lock().map(|slot| slot.clone()).unwrap_or_default();
        assert_eq!(
            restored_now.len(),
            1,
            "only the moved-back input is restored"
        );
        assert_eq!(restored_now[0].client_message_id, "move:m1:0");
        assert_eq!(restored_now[0].text, "put back");
        assert_eq!(restored_now[0].mode, PendingInputMode::FollowUp);
        // A second snapshot on the same instance opens the same store and must not restore again: the
        // opening is shared, and its restore runs exactly once inside it.
        assert!(after.snapshot(&[]).await.is_ok());
        assert_eq!(
            restored.lock().map(|slot| slot.len()).unwrap_or_default(),
            1,
            "the same instance does not restore twice"
        );
        // A clear acknowledged while the store is opening withholds the moved-back input and retires it in the
        // journal instead, so a later open never queues it (senpi#6481).
        let clear_journal = Arc::new(MemoryJournal::default());
        let clear_before = inputs_over(Arc::default(), Some(clear_journal.clone()));
        assert!(
            clear_before
                .admit(identified("move:m2:0", "put back"), |_| {})
                .await
                .is_ok()
        );
        let held = Arc::new(HeldReadJournal {
            inner: clear_journal.clone(),
            release: tokio::sync::Notify::new(),
            entered: tokio::sync::Notify::new(),
            reads: AtomicU64::new(0),
        });
        let clear_session = Arc::new(MemorySession::default());
        for record in clear_journal.records() {
            clear_session.append_custom_entry(
                PENDING_INPUT_TRANSITION,
                serde_json::to_value(&record).unwrap_or_default(),
            );
        }
        let clear_restored = Arc::new(Mutex::new(Vec::new()));
        let clearing = inputs_with_restore(
            clear_session.clone(),
            Some(held.clone()),
            clear_restored.clone(),
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), held.entered.notified())
            .await
            .expect("held read entered");
        let clearing_for_clear = clearing.clone();
        clearing_for_clear.note_cleared();
        let clear_task =
            tokio::spawn(async move { clearing_for_clear.record_cleared(Vec::new()).await });
        held.release.notify_one();
        let cleared = clear_task.await.expect("clear task");
        assert!(cleared.is_ok());
        assert!(
            clear_restored
                .lock()
                .map(|slot| slot.is_empty())
                .unwrap_or(false),
            "cleared moved input is never restored"
        );
        assert_eq!(
            clear_journal.phases("move:m2:0").last(),
            Some(&PendingInputPhase::Removed)
        );
        // A second clear on the same instance has nothing left to retire: the first clear drained the withheld
        // list before its transaction, so the already-removed id never re-enters a new journal record. The
        // baseline is read right before the second clear, so the admit, the open's rebind and the first clear's
        // removal are all already counted and only a record the second clear itself writes can move the count.
        let records_before_second_clear = clear_journal.records().len();
        let phases_before_second_clear = clear_journal.phases("move:m2:0");
        let cleared_again = clearing.record_cleared(Vec::new()).await;
        assert!(cleared_again.is_ok());
        assert_eq!(
            clear_journal.records().len(),
            records_before_second_clear,
            "the second clear journals nothing; phases of move:m2:0 before {phases_before_second_clear:?}, after {:?}",
            clear_journal.phases("move:m2:0")
        );
        assert_eq!(
            clear_journal.phases("move:m2:0"),
            phases_before_second_clear,
            "the second clear writes no phase for move:m2:0"
        );
        let again_restored = Arc::new(Mutex::new(Vec::new()));
        let again = inputs_with_restore(
            clear_session.clone(),
            Some(clear_journal.clone()),
            again_restored.clone(),
        );
        assert!(again.snapshot(&[]).await.is_ok());
        assert!(
            again_restored
                .lock()
                .map(|slot| slot.is_empty())
                .unwrap_or(false),
            "retired moved input is not queued again"
        );
    }

    #[tokio::test]
    async fn a_clear_whose_retire_failed_keeps_the_moved_input_for_the_next_clear_to_retire() {
        let journal = Arc::new(MemoryJournal::default());
        let before = inputs_over(Arc::default(), Some(journal.clone()));
        assert!(
            before
                .admit(identified("move:m3:0", "put back"), |_| {})
                .await
                .is_ok()
        );
        let held = Arc::new(HeldReadJournal {
            inner: journal.clone(),
            release: tokio::sync::Notify::new(),
            entered: tokio::sync::Notify::new(),
            reads: AtomicU64::new(0),
        });
        let session = Arc::new(MemorySession::default());
        for record in journal.records() {
            session.append_custom_entry(
                PENDING_INPUT_TRANSITION,
                serde_json::to_value(&record).unwrap_or_default(),
            );
        }
        let restored = Arc::new(Mutex::new(Vec::new()));
        let clearing = inputs_with_restore(session.clone(), Some(held.clone()), restored.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), held.entered.notified())
            .await
            .expect("held read entered");
        clearing.note_cleared();
        // The journal refuses exactly the record that retires the moved input.
        journal.fail_when(|record| {
            std::iter::once(&record.input)
                .chain(record.batch.iter().flatten())
                .any(|input| {
                    input.client_message_id == "move:m3:0"
                        && input.phase == PendingInputPhase::Removed
                })
        });
        let clearing_for_clear = clearing.clone();
        let clear_task =
            tokio::spawn(async move { clearing_for_clear.record_cleared(Vec::new()).await });
        held.release.notify_one();
        let failed = clear_task.await.expect("clear task");
        assert!(failed.is_err(), "the retire could not be journaled");
        assert_ne!(
            journal.phases("move:m3:0").last(),
            Some(&PendingInputPhase::Removed),
            "a failed retire leaves the input queued in the journal: {:?}",
            journal.phases("move:m3:0")
        );
        // The journal recovers; the next clear retires the same input, which the failed one had to leave listed.
        journal.fail_when(|_| false);
        assert!(clearing.record_cleared(Vec::new()).await.is_ok());
        assert_eq!(
            journal.phases("move:m3:0").last(),
            Some(&PendingInputPhase::Removed),
            "the next clear retired the input the failed one left listed: {:?}",
            journal.phases("move:m3:0")
        );
        assert!(
            restored.lock().map(|slot| slot.is_empty()).unwrap_or(false),
            "the cleared moved input is never restored"
        );
    }

    /// senpi#3549: a TUI submission has an id naming its session, and reopening removes another session's
    /// queued TUI inputs while failing the ones whose attachments the journal only fingerprinted.
    #[tokio::test]
    async fn reopening_keeps_only_this_sessions_tui_inputs_without_attachments() {
        let first = tui_input_id("s");
        assert!(first.starts_with("tui:s:"));
        assert_ne!(first, tui_input_id("s"));

        let journal = Arc::new(MemoryJournal::default());
        let before = inputs_over(Arc::default(), Some(journal.clone()));
        let own = "tui:s:own".to_owned();
        let attached = "tui:s:attached".to_owned();
        let foreign = "tui:other:foreign".to_owned();
        assert!(
            before
                .admit(identified(&own, "own input"), |_| {})
                .await
                .is_ok()
        );
        let mut with_attachment = identified(&attached, "attached input");
        with_attachment.images = vec![maho_ai::types::ImageContent {
            data: "aGVsbG8=".into(),
            mime_type: "image/png".into(),
        }];
        assert!(before.admit(with_attachment, |_| {}).await.is_ok());
        assert!(
            before
                .admit(identified(&foreign, "foreign input"), |_| {})
                .await
                .is_ok()
        );

        // The reopened transcript names the inputs; without that no journal is opened.
        let reopened_session = Arc::new(MemorySession::default());
        for record in journal.records() {
            reopened_session.append_custom_entry(
                PENDING_INPUT_TRANSITION,
                serde_json::to_value(&record).unwrap_or_default(),
            );
        }
        let restored = Arc::new(Mutex::new(Vec::new()));
        let after = inputs_with_restore(reopened_session, Some(journal.clone()), restored.clone());
        let snapshot = after.snapshot(&[]).await.expect("snapshot");
        let ids: Vec<&str> = snapshot
            .inputs
            .iter()
            .map(|input| input.client_message_id.as_str())
            .collect();
        assert_eq!(ids, vec![own.as_str(), attached.as_str()]);
        let queued = snapshot
            .inputs
            .iter()
            .find(|input| input.client_message_id == own)
            .expect("own input");
        assert_eq!(queued.state, PendingInputState::Queued);
        let failed = snapshot
            .inputs
            .iter()
            .find(|input| input.client_message_id == attached)
            .expect("attached input");
        assert_eq!(failed.state, PendingInputState::Failed);
        assert!(
            failed
                .failure
                .as_ref()
                .is_some_and(|failure| failure.reason.contains("attachments")),
            "the attachment input explains why it cannot be sent: {:?}",
            failed.failure
        );
        assert_eq!(
            journal.phases(&foreign).last(),
            Some(&PendingInputPhase::Removed),
            "another session's queued TUI input is removed"
        );
        assert_eq!(
            journal.phases(&attached).last(),
            Some(&PendingInputPhase::Failed)
        );
        let current = after.current();
        assert!(
            current
                .iter()
                .all(|input| input.client_message_id != foreign),
            "the foreign input is not current after reopening"
        );
        let restored_now = restored.lock().map(|slot| slot.clone()).unwrap_or_default();
        assert_eq!(
            restored_now
                .iter()
                .map(|input| input.client_message_id.as_str())
                .collect::<Vec<_>>(),
            vec![own.as_str()],
            "only this session's attachment-free TUI input is requeued"
        );
    }

    /// A fork's journal starts as a copy: another session's typed input is removed on reopen when it failed before it was
    /// sent, as one still queued is.
    #[tokio::test]
    async fn reopening_removes_another_sessions_failed_tui_input() {
        let journal = Arc::new(MemoryJournal::default());
        let before = inputs_over(Arc::default(), Some(journal.clone()));
        let own = "tui:s:own".to_owned();
        let foreign = "tui:other:failed".to_owned();
        assert!(
            before
                .admit(identified(&own, "own input"), |_| {})
                .await
                .is_ok()
        );
        assert!(
            before
                .admit(identified(&foreign, "failed input"), |_| {})
                .await
                .is_ok()
        );
        before
            .reject_before_dispatch(
                std::slice::from_ref(&foreign),
                "refused before dispatch",
                None,
                || {},
            )
            .await
            .expect("the refusal is recorded");
        assert_eq!(
            journal.phases(&foreign).last(),
            Some(&PendingInputPhase::Failed)
        );

        let reopened_session = Arc::new(MemorySession::default());
        for record in journal.records() {
            reopened_session.append_custom_entry(
                PENDING_INPUT_TRANSITION,
                serde_json::to_value(&record).unwrap_or_default(),
            );
        }
        let restored = Arc::new(Mutex::new(Vec::new()));
        let after = inputs_with_restore(reopened_session, Some(journal.clone()), restored);
        let snapshot = after.snapshot(&[]).await.expect("snapshot");
        assert_eq!(
            snapshot
                .inputs
                .iter()
                .map(|input| input.client_message_id.as_str())
                .collect::<Vec<_>>(),
            vec![own.as_str()]
        );
        assert_eq!(
            journal.phases(&foreign).last(),
            Some(&PendingInputPhase::Removed),
            "another session's failed TUI input is removed"
        );
        assert!(
            after
                .current()
                .iter()
                .all(|input| input.client_message_id != foreign),
            "the foreign failed input is not current after reopening"
        );
    }
}
