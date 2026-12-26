//! Port of senpi `packages/coding-agent/src/core/pending-input-session-port.ts`.
//!
//! The session's side of the agent queues (senpi#3549). Every drain reserves the identified inputs it hands
//! to a turn, every consumption commits them, and every give-back releases them, each under the store's gate
//! together with the native buffer change. Input the store never admitted passes through.
//!
//! Upstream reads `clientMessageId` off the user message object; the Rust `UserMessage` carries no such
//! field, so the owner passes the identity reader (`client_message_id_of`). Upstream keys attempts by message
//! object identity; Rust messages are values, so attempts are matched by equality.

use std::sync::{Arc, Mutex, MutexGuard};

use maho_agent::agent::{QueuedDrain, QueuedGiveBack, QueuedInputPort};
use maho_agent::types::{AgentMessage, PendingQueue};
use maho_ai::types::BoxFuture;

use crate::pending_input_store::{
    PendingInputChange, PendingInputError, PendingInputStore, PendingInputTransaction,
};
use crate::pending_input_types::{
    CancelCause, DeliveryToken, PendingInputEvent, PendingInputPhase,
};

pub type ClientMessageIdOf = Arc<dyn Fn(&AgentMessage) -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct SessionQueuedInputPortOptions {
    pub store: Arc<PendingInputStore>,
    pub owner_id: String,
    pub writer_generation: u64,
    pub next_attempt_id: Arc<dyn Fn() -> String + Send + Sync>,
    pub client_message_id_of: ClientMessageIdOf,
    /// Bumped by every clear; a retained batch is restorable only while its generation still matches
    /// (upstream `clearGeneration`), so a clear between a failed claim and the next one fences the copy.
    pub clear_generation: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
}

fn current_generation(options: &SessionQueuedInputPortOptions) -> Option<u64> {
    options.clear_generation.as_ref().map(|read| read())
}

/// One queue's drained copies held after a failed claim or release, until the next claim or an explicit
/// clear (senpi#4045). `restorable` fences the batch: it goes stale when the clear generation moves on.
struct RetainedBatch {
    messages: Vec<AgentMessage>,
    restorable: Arc<dyn Fn() -> bool + Send + Sync>,
}

type Retained = Arc<Mutex<Vec<(PendingQueue, RetainedBatch)>>>;

fn lock_retained(retained: &Retained) -> MutexGuard<'_, Vec<(PendingQueue, RetainedBatch)>> {
    retained
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The first restorable retained slot holding `message`'s input, with its position in that batch.
/// Upstream keys a retained batch by message object; Rust messages are values whose text an edit changes,
/// so identity here is the client message id (falling back to equality for unidentified copies): an edit
/// replaces the value in place and the batch slot keeps holding that input.
fn retained_at(
    retained: &Retained,
    options: &SessionQueuedInputPortOptions,
    message: &AgentMessage,
) -> Option<(PendingQueue, usize)> {
    let message_id = (options.client_message_id_of)(message);
    let held = lock_retained(retained);
    for (queue, entry) in held.iter() {
        if !(entry.restorable)() {
            continue;
        }
        if let Some(index) = entry.messages.iter().position(|candidate| {
            candidate == message
                || (message_id.is_some() && (options.client_message_id_of)(candidate) == message_id)
        }) {
            return Some((*queue, index));
        }
    }
    None
}

/// Drops every retained batch of `queue` (a claim takes over the slot before it reserves).
fn forget_retained(retained: &Retained, queue: PendingQueue) {
    lock_retained(retained).retain(|(held, _)| *held != queue);
}

pub fn create_session_queued_input_port(
    options: SessionQueuedInputPortOptions,
) -> Arc<SessionQueuedInputPort> {
    Arc::new(SessionQueuedInputPort {
        options,
        attempts: Arc::new(Mutex::new(Vec::new())),
        retained: Arc::new(Mutex::new(Vec::new())),
    })
}

type Attempts = Arc<Mutex<Vec<(AgentMessage, DeliveryToken)>>>;

pub struct SessionQueuedInputPort {
    options: SessionQueuedInputPortOptions,
    attempts: Attempts,
    retained: Retained,
}

impl SessionQueuedInputPort {
    /// Whether a failed claim or release holds this exact message until the next claim (senpi#4045).
    pub fn holds_retained(&self, message: &AgentMessage) -> bool {
        retained_at(&self.retained, &self.options, message).is_some()
    }

    /// Edits a held copy in place, keeping its reservation, so the next claim delivers the edited text.
    pub fn replace_retained(&self, message: &AgentMessage, next: &AgentMessage) -> bool {
        let Some((queue, index)) = retained_at(&self.retained, &self.options, message) else {
            return false;
        };
        // The attempt is keyed by the held message value; capture it before the edit re-keys it.
        let held_message = {
            let held = lock_retained(&self.retained);
            held.iter()
                .find(|(held_queue, _)| *held_queue == queue)
                .map(|(_, entry)| entry.messages[index].clone())
                .unwrap_or_else(|| message.clone())
        };
        {
            let mut held = lock_retained(&self.retained);
            let Some(entry) = held.iter_mut().find(|(held_queue, _)| *held_queue == queue) else {
                return false;
            };
            entry.1.messages[index] = next.clone();
        }
        let token = attempt_of(&self.options, &self.attempts, &held_message);
        forget(&self.options, &self.attempts, &held_message);
        if let Some(token) = token {
            lock(&self.attempts).push((next.clone(), token));
        }
        true
    }

    /// Removes a held copy, so the next claim sends nothing for it.
    pub fn remove_retained(&self, message: &AgentMessage) -> bool {
        let Some((queue, index)) = retained_at(&self.retained, &self.options, message) else {
            return false;
        };
        let held_message = {
            let mut held = lock_retained(&self.retained);
            let Some(entry) = held.iter_mut().find(|(held_queue, _)| *held_queue == queue) else {
                return false;
            };
            entry.1.messages.remove(index)
        };
        forget(&self.options, &self.attempts, &held_message);
        forget(&self.options, &self.attempts, message);
        true
    }
}

fn lock(attempts: &Attempts) -> MutexGuard<'_, Vec<(AgentMessage, DeliveryToken)>> {
    attempts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn attempt_of(
    options: &SessionQueuedInputPortOptions,
    attempts: &Attempts,
    message: &AgentMessage,
) -> Option<DeliveryToken> {
    let message_id = (options.client_message_id_of)(message);
    lock(attempts)
        .iter()
        .find(|(held, token)| {
            held == message || message_id.as_deref() == Some(token.client_message_id.as_str())
        })
        .map(|(_, token)| token.clone())
}

fn forget(options: &SessionQueuedInputPortOptions, attempts: &Attempts, message: &AgentMessage) {
    let message_id = (options.client_message_id_of)(message);
    let mut held = lock(attempts);
    if let Some(index) = held.iter().position(|(candidate, token)| {
        candidate == message || message_id.as_deref() == Some(token.client_message_id.as_str())
    }) {
        held.remove(index);
    }
}

async fn reserve(
    options: &SessionQueuedInputPortOptions,
    attempts: &Attempts,
    tx: &PendingInputTransaction,
    message: &AgentMessage,
) -> Result<bool, PendingInputError> {
    let Some(client_message_id) = (options.client_message_id_of)(message) else {
        return Ok(true);
    };
    let Some(input) = tx.current(&client_message_id) else {
        return Ok(true);
    };
    // A retained retry of a batch whose reservation already landed keeps that attempt: re-reserving would
    // mint a token the reducer refuses (the input is already `sending` under the live attempt).
    if input.phase == PendingInputPhase::Sending
        && let Some(previous) = attempt_of(options, attempts, message)
        && input
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.attempt_id == previous.attempt_id)
    {
        return Ok(true);
    }
    let token = DeliveryToken {
        owner_id: options.owner_id.clone(),
        writer_generation: options.writer_generation,
        lifetime_id: input.handle.lifetime_id,
        attempt_id: (options.next_attempt_id)(),
        client_message_id: client_message_id.clone(),
    };
    // Upstream registers the attempt before the journal write, so a write that fails uncertain still
    // leaves the token mapped to the drained copy: the retained batch keeps its reservation, and an
    // edit between the failed claim and the next one only re-keys the retained message. A stale mapping
    // from an earlier attempt whose reservation never landed must not shadow this one in first-match
    // lookups, so the re-registration replaces it, as upstream's attempt map keyed by message does.
    forget(options, attempts, message);
    lock(attempts).push((message.clone(), token.clone()));
    tx.apply(
        &client_message_id,
        PendingInputEvent::Reserve {
            token: token.clone(),
        },
    )
    .await?;
    let reserved = tx
        .current(&client_message_id)
        .and_then(|input| input.attempt)
        .map(|attempt| attempt.attempt_id);
    if reserved.as_deref() != Some(token.attempt_id.as_str()) {
        forget(options, attempts, message);
        return Ok(false);
    }
    Ok(true)
}

/// One journal record for the whole batch: a failed write leaves every input as it was, never half delivered.
async fn settle(
    options: &SessionQueuedInputPortOptions,
    attempts: &Attempts,
    tx: &PendingInputTransaction,
    messages: &[AgentMessage],
    consumed: bool,
) -> Result<(), PendingInputError> {
    let tokens: Vec<DeliveryToken> = messages
        .iter()
        .filter_map(|message| attempt_of(options, attempts, message))
        .collect();
    if tokens.is_empty() {
        return Ok(());
    }
    let changes = tokens
        .into_iter()
        .map(|token| PendingInputChange {
            client_message_id: token.client_message_id.clone(),
            event: if consumed {
                PendingInputEvent::Consumed { token }
            } else {
                PendingInputEvent::Release { token }
            },
        })
        .collect();
    tx.apply_all(changes).await?;
    for message in messages {
        forget(options, attempts, message);
    }
    Ok(())
}

/// Consumption was never committed, so no consumer can hold these: removing them is fenced (senpi#3549).
fn cancel_of(client_message_id: String) -> PendingInputChange {
    PendingInputChange {
        client_message_id,
        event: PendingInputEvent::Cancel {
            cause: CancelCause::Stop,
            consumer_fenced: true,
        },
    }
}

async fn cancel_claims(
    options: &SessionQueuedInputPortOptions,
    attempts: &Attempts,
    tx: &PendingInputTransaction,
    messages: &[AgentMessage],
) -> Result<(), PendingInputError> {
    let ids: Vec<String> = messages
        .iter()
        .filter_map(|message| {
            let token = attempt_of(options, attempts, message);
            forget(options, attempts, message);
            token.map(|token| token.client_message_id)
        })
        .collect();
    if !ids.is_empty() {
        tx.apply_all(ids.into_iter().map(cancel_of).collect())
            .await?;
    }
    Ok(())
}

async fn cancel_released(
    options: &SessionQueuedInputPortOptions,
    tx: &PendingInputTransaction,
    messages: &[AgentMessage],
) -> Result<(), PendingInputError> {
    let ids: Vec<String> = messages
        .iter()
        .filter_map(|message| (options.client_message_id_of)(message))
        .filter(|client_message_id| tx.current(client_message_id).is_some())
        .collect();
    if !ids.is_empty() {
        tx.apply_all(ids.into_iter().map(cancel_of).collect())
            .await?;
    }
    Ok(())
}

fn report(stage: &str, error: &PendingInputError) {
    eprintln!("pending input {stage} failed: {error}");
}

impl QueuedInputPort for SessionQueuedInputPort {
    fn claim(
        &self,
        queue: PendingQueue,
        drain: QueuedDrain,
    ) -> BoxFuture<'static, Vec<AgentMessage>> {
        let options = self.options.clone();
        let attempts = self.attempts.clone();
        let retained = self.retained.clone();
        Box::pin(async move {
            let store = options.store.clone();
            let outcome: Result<Vec<AgentMessage>, PendingInputError> = store
                .transaction(move |tx| async move {
                    // A retained batch a clear fenced is stale: cancel its records and forget its attempts,
                    // exactly as upstream does before taking over the slot.
                    let pending: Vec<AgentMessage> = {
                        let held = lock_retained(&retained);
                        held.iter()
                            .find(|(held_queue, entry)| {
                                *held_queue == queue && (entry.restorable)()
                            })
                            .map(|(_, entry)| entry.messages.clone())
                            .unwrap_or_default()
                    };
                    let fenced: Vec<AgentMessage> = {
                        let held = lock_retained(&retained);
                        held.iter()
                            .find(|(held_queue, entry)| {
                                *held_queue == queue && !(entry.restorable)()
                            })
                            .map(|(_, entry)| entry.messages.clone())
                            .unwrap_or_default()
                    };
                    if !fenced.is_empty() {
                        // Upstream cancels a fenced batch by id (`cancelReleased`): the records go even when
                        // no live attempt maps the held value, then its attempts are forgotten.
                        cancel_released(&options, &tx, &fenced).await?;
                        for message in &fenced {
                            forget(&options, &attempts, message);
                        }
                    }
                    let generation = current_generation(&options);
                    let mut messages = pending;
                    // In flight from here: an edit or removal must not reach a batch this claim is still
                    // reserving, so the slot is freed before any reservation runs.
                    forget_retained(&retained, queue);
                    messages.extend(drain());
                    let mut claimed = Vec::new();
                    // Upstream wraps only the reserve loop in try/catch: a failed reservation holds the exact
                    // drained batch (and its tokens) until a later claim; edits and removals apply to it then,
                    // and a clear in between still fences it by generation.
                    let reserve_outcome = async {
                        for message in &messages {
                            if reserve(&options, &attempts, &tx, message).await? {
                                claimed.push(message.clone());
                            }
                        }
                        Ok::<_, PendingInputError>(claimed)
                    }
                    .await;
                    match reserve_outcome {
                        Ok(claimed) => Ok::<_, PendingInputError>(claimed),
                        Err(error) => {
                            let clear_generation = options.clear_generation.clone();
                            let restorable: Arc<dyn Fn() -> bool + Send + Sync> =
                                Arc::new(move || {
                                    clear_generation
                                        .as_ref()
                                        .map(|read| read())
                                        .zip(generation)
                                        .is_none_or(|(now, at_claim)| now == at_claim)
                                });
                            forget_retained(&retained, queue);
                            lock_retained(&retained).push((
                                queue,
                                RetainedBatch {
                                    messages,
                                    restorable,
                                },
                            ));
                            Err(error)
                        }
                    }
                })
                .await
                .and_then(|claimed| claimed);
            match outcome {
                Ok(claimed) => claimed,
                Err(error) => {
                    report("claim", &error);
                    Vec::new()
                }
            }
        })
    }

    fn commit_consumption(
        &self,
        _queue: PendingQueue,
        messages: Vec<AgentMessage>,
    ) -> BoxFuture<'static, Result<(), String>> {
        let store = self.options.store.clone();
        let attempts = self.attempts.clone();
        let options = self.options.clone();
        Box::pin(async move {
            store
                .transaction(move |tx| async move {
                    settle(&options, &attempts, &tx, &messages, true).await
                })
                .await
                .and_then(|settled| settled)
                .map_err(|error| error.to_string())
        })
    }

    /// Journal first: if the release cannot be recorded the input stays `sending` (uncertain on reopen) and is
    /// not put back natively, so it can never be delivered twice. A clear that won keeps the messages out of the
    /// queue and their records removed, in one record. Only a clear landing during the release's own append
    /// needs the second, removing record.
    fn release(
        &self,
        queue: PendingQueue,
        messages: Vec<AgentMessage>,
        give_back: QueuedGiveBack,
    ) -> BoxFuture<'static, ()> {
        let options = self.options.clone();
        let attempts = self.attempts.clone();
        let retained = self.retained.clone();
        Box::pin(async move {
            let store = options.store.clone();
            // Upstream reads `giveBack.restorable()` again in the catch: a clear that won during the failed
            // write fences the held batch, so the next claim cancels it instead of delivering it.
            let restorable_probe = give_back.restorable.clone();
            // The transaction consumes its own copy; the retained fallback needs the batch again.
            let held_messages = messages.clone();
            let released = store
                .transaction(move |tx| async move {
                    if !(give_back.restorable)() {
                        return cancel_claims(&options, &attempts, &tx, &messages).await;
                    }
                    settle(&options, &attempts, &tx, &messages, false).await?;
                    if !(give_back.restore)() {
                        cancel_released(&options, &tx, &messages).await?;
                    }
                    Ok(())
                })
                .await
                .and_then(|released| released);
            match released {
                Ok(()) => {}
                Err(error) => {
                    report("release", &error);
                    forget_retained(&retained, queue);
                    lock_retained(&retained).push((
                        queue,
                        RetainedBatch {
                            messages: held_messages,
                            restorable: restorable_probe,
                        },
                    ));
                }
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use maho_ai::types::{Message, UserContent, UserMessage};

    /// A queued user message whose text doubles as its client id in these tests.
    pub fn queued_user(text: &str) -> AgentMessage {
        AgentMessage::Llm(Message::User(UserMessage {
            content: UserContent::Text(text.to_owned()),
            timestamp: 1,
            client_message_id: None,
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        }))
    }

    /// `queued_user` carrying `client_message_id`, as upstream's spread of the queued message keeps
    /// it when the text is edited (senpi#4045).
    pub fn queued_user_with_client_id(text: &str, client_message_id: &str) -> AgentMessage {
        AgentMessage::Llm(Message::User(UserMessage {
            content: UserContent::Text(text.to_owned()),
            timestamp: 1,
            client_message_id: Some(client_message_id.to_owned()),
            client_turn_id: None,
            details: None,
            prompt_cache_breakpoint: None,
        }))
    }

    /// The text of a queued user message built by `queued_user` (test assertion helper).
    pub fn queued_user_text(message: &AgentMessage) -> String {
        match message {
            AgentMessage::Llm(Message::User(UserMessage {
                content: UserContent::Text(text),
                ..
            })) => text.clone(),
            _ => String::new(),
        }
    }

    pub fn id_by_text(ids: &[(&str, &str)]) -> ClientMessageIdOf {
        let ids: Vec<(String, String)> = ids
            .iter()
            .map(|(t, id)| ((*t).to_owned(), (*id).to_owned()))
            .collect();
        Arc::new(move |message: &AgentMessage| match message {
            AgentMessage::Llm(Message::User(user)) => {
                if let Some(client_id) = user
                    .client_message_id
                    .as_deref()
                    .filter(|id| ids.iter().any(|(_, mapped)| mapped == id))
                {
                    return Some(client_id.to_owned());
                }
                let UserContent::Text(text) = &user.content else {
                    return None;
                };
                ids.iter()
                    .find(|(candidate, _)| candidate == text)
                    .map(|(_, id)| id.clone())
            }
            _ => None,
        })
    }

    /// senpi's `UncertainJournal` (4045 support): the next `failures` appends of `fail_phase` fail their
    /// sync, with the record on file when `landed`; `refuse_consumption` refuses one delivered record first.
    pub struct UncertainJournal {
        pub records: Mutex<Vec<crate::pending_input_store::PendingInputJournalRecord>>,
        pub failures: Mutex<i64>,
        pub landed: Mutex<bool>,
        pub fail_phase: Mutex<Option<crate::pending_input_types::PendingInputPhase>>,
        pub refuse_consumption: Mutex<bool>,
    }

    impl Default for UncertainJournal {
        fn default() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
                failures: Mutex::new(1),
                landed: Mutex::new(true),
                fail_phase: Mutex::new(None),
                refuse_consumption: Mutex::new(false),
            }
        }
    }

    impl UncertainJournal {
        pub fn records(&self) -> Vec<crate::pending_input_store::PendingInputJournalRecord> {
            self.records
                .lock()
                .map(|records| records.clone())
                .unwrap_or_default()
        }

        pub fn set_failures(&self, failures: i64) {
            if let Ok(mut slot) = self.failures.lock() {
                *slot = failures;
            }
        }

        pub fn set_landed(&self, landed: bool) {
            if let Ok(mut slot) = self.landed.lock() {
                *slot = landed;
            }
        }

        pub fn set_fail_phase(&self, phase: Option<crate::pending_input_types::PendingInputPhase>) {
            if let Ok(mut slot) = self.fail_phase.lock() {
                *slot = phase;
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::pending_input_store::PendingInputJournal for UncertainJournal {
        async fn append(
            &self,
            record: &crate::pending_input_store::PendingInputJournalRecord,
        ) -> Result<(), crate::pending_input_store::PendingInputError> {
            use crate::pending_input_types::PendingInputPhase;
            if self.refuse_consumption.lock().map(|r| *r).unwrap_or(false)
                && record.input.phase == PendingInputPhase::Delivered
            {
                if let Ok(mut slot) = self.refuse_consumption.lock() {
                    *slot = false;
                }
                return Err(crate::pending_input_store::PendingInputError::Journal(
                    "EIO before consumption write".into(),
                ));
            }
            let should_fail = self.failures.lock().map(|n| *n > 0).unwrap_or(false)
                && self
                    .fail_phase
                    .lock()
                    .map(|phase| phase.is_none() || *phase == Some(record.input.phase))
                    .unwrap_or(true);
            if should_fail {
                if let Ok(mut slot) = self.failures.lock() {
                    *slot -= 1;
                }
                if self.landed.lock().map(|l| *l).unwrap_or(true)
                    && let Ok(mut records) = self.records.lock()
                {
                    records.push(record.clone());
                }
                return Err(
                    crate::pending_input_store::PendingInputError::AppendUncertain {
                        cursor: record.cursor,
                        message: "EIO".into(),
                    },
                );
            }
            if let Ok(mut records) = self.records.lock() {
                records.push(record.clone());
            }
            Ok(())
        }

        async fn read(
            &self,
        ) -> Result<
            Vec<crate::pending_input_store::PendingInputJournalRecord>,
            crate::pending_input_store::PendingInputError,
        > {
            Ok(self.records())
        }
    }
}

#[cfg(test)]
mod tests {
    //! senpi `test/suite/pending-input-session-port.test.ts`, driven through the port directly.
    use super::test_support::*;
    use super::*;
    use crate::pending_input_projection::PendingInputState;
    use crate::pending_input_store::PendingInputRead;
    use crate::pending_input_store::SubmitRequest;
    use crate::pending_input_store::test_support::{MemoryJournal, options, submit_request};
    use crate::pending_input_types::{MutationTarget, PendingInputHandle, PendingInputPhase};
    use PendingInputPhase::{Delivered, Queued, Removed, Sending};

    struct Setup {
        journal: Arc<MemoryJournal>,
        store: Arc<PendingInputStore>,
        port: Arc<dyn QueuedInputPort>,
        session_port: Arc<SessionQueuedInputPort>,
    }

    /// Opens a store and port over any journal (e.g. `UncertainJournal`), submitted c-1 ("later").
    async fn setup_over(
        journal: Arc<dyn crate::pending_input_store::PendingInputJournal>,
    ) -> Setup {
        let store = PendingInputStore::open(options(journal, "life-1"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let attempts = Arc::new(Mutex::new(0));
        let port = create_session_queued_input_port(SessionQueuedInputPortOptions {
            store: store.clone(),
            owner_id: "owner-1".into(),
            writer_generation: 1,
            next_attempt_id: Arc::new(move || {
                let mut next = attempts.lock().unwrap_or_else(|p| p.into_inner());
                *next += 1;
                format!("a-{next}")
            }),
            client_message_id_of: id_by_text(&[("later", "c-1"), ("also", "c-2")]),
            clear_generation: None,
        });
        let _ = store
            .submit(SubmitRequest {
                text: "later".into(),
                ..submit_request()
            })
            .await;
        let session_port: Arc<SessionQueuedInputPort> = port.clone();
        Setup {
            journal: Arc::new(MemoryJournal::default()),
            store,
            port,
            session_port,
        }
    }

    async fn setup() -> Setup {
        let journal = Arc::new(MemoryJournal::default());
        let store = PendingInputStore::open(options(journal.clone(), "life-1"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let attempts = Arc::new(Mutex::new(0));
        let port = create_session_queued_input_port(SessionQueuedInputPortOptions {
            store: store.clone(),
            owner_id: "owner-1".into(),
            writer_generation: 1,
            next_attempt_id: Arc::new(move || {
                let mut next = attempts.lock().unwrap_or_else(|p| p.into_inner());
                *next += 1;
                format!("a-{next}")
            }),
            client_message_id_of: id_by_text(&[("later", "c-1"), ("also", "c-2")]),
            clear_generation: None,
        });
        let _ = store
            .submit(SubmitRequest {
                text: "later".into(),
                ..submit_request()
            })
            .await;
        let session_port: Arc<SessionQueuedInputPort> = port.clone();
        Setup {
            journal,
            store,
            port,
            session_port,
        }
    }

    fn drain_of(messages: Vec<AgentMessage>) -> QueuedDrain {
        Arc::new(move || messages.clone())
    }

    fn give_back(restorable: bool, restore: bool) -> QueuedGiveBack {
        QueuedGiveBack {
            restorable: Arc::new(move || restorable),
            restore: Arc::new(move || restore),
        }
    }

    fn state(store: &PendingInputStore, id: &str) -> Option<PendingInputState> {
        match store.read(id) {
            PendingInputRead::Admitted { projection } => Some(projection.state),
            PendingInputRead::NotAdmitted { .. } => None,
        }
    }

    async fn submit_second(store: &PendingInputStore) {
        let request = SubmitRequest {
            client_message_id: "c-2".into(),
            fingerprint: "fp2".into(),
            text: "also".into(),
            ..submit_request()
        };
        let _ = store.submit(request).await;
    }

    #[tokio::test]
    async fn journals_the_reservation_and_the_consumption_before_the_input_is_sent() {
        let s = setup().await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert_eq!(claimed, vec![queued_user("later")]);
        assert_eq!(
            s.port
                .commit_consumption(PendingQueue::FollowUp, claimed)
                .await,
            Ok(())
        );
        assert_eq!(s.journal.phases("c-1"), vec![Queued, Sending, Delivered]);
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Delivered));
    }

    #[tokio::test]
    async fn does_not_deliver_a_native_copy_the_store_already_removed() {
        let s = setup().await;
        let remove = PendingInputEvent::Remove {
            target: MutationTarget {
                effect_id: "e-1".into(),
                handle: PendingInputHandle {
                    lifetime_id: "life-1".into(),
                    queued_id: "q_1".into(),
                },
                expected_revision: 1,
            },
        };
        let _ = s.store.apply("c-1", remove).await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert!(claimed.is_empty());
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Removed));
    }

    #[tokio::test]
    async fn returns_a_claimed_input_to_its_queue_when_its_consumption_cannot_be_committed_t28() {
        let s = setup().await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        s.journal
            .fail_when(|record| record.input.phase == Delivered);
        assert!(
            s.port
                .commit_consumption(PendingQueue::FollowUp, claimed.clone())
                .await
                .is_err()
        );
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(true, true))
            .await;
        assert_eq!(s.journal.phases("c-1"), vec![Queued, Sending, Queued]);
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Queued));
    }

    #[tokio::test]
    async fn records_a_claimed_input_removed_in_one_record_when_a_clear_won_before_the_give_back() {
        let s = setup().await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        let before = s.journal.records().len();
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(false, false))
            .await;
        assert_eq!(s.journal.phases("c-1"), vec![Queued, Sending, Removed]);
        assert_eq!(s.journal.records().len() - before, 1);
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Removed));
    }

    #[tokio::test]
    async fn removes_a_released_input_when_a_clear_lands_during_the_releases_own_write() {
        let s = setup().await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(true, false))
            .await;
        assert_eq!(
            s.journal.phases("c-1"),
            vec![Queued, Sending, Queued, Removed]
        );
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Removed));
    }

    #[tokio::test]
    async fn commits_a_batchs_consumption_in_one_record_a_failed_write_leaves_every_input_queued() {
        let s = setup().await;
        submit_second(&s.store).await;
        let claimed = s
            .port
            .claim(
                PendingQueue::FollowUp,
                drain_of(vec![queued_user("later"), queued_user("also")]),
            )
            .await;
        s.journal.fail_when(|record| {
            std::iter::once(&record.input)
                .chain(record.batch.iter().flatten())
                .any(|input| input.client_message_id == "c-2" && input.phase == Delivered)
        });
        assert!(
            s.port
                .commit_consumption(PendingQueue::FollowUp, claimed.clone())
                .await
                .is_err()
        );
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(true, true))
            .await;
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Queued));
        assert_eq!(state(&s.store, "c-2"), Some(PendingInputState::Queued));
    }

    #[tokio::test]
    async fn notifies_and_delivers_a_batch_once_with_one_record_naming_every_input() {
        let s = setup().await;
        submit_second(&s.store).await;
        let notifications = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let sink = notifications.clone();
        s.store.subscribe(Arc::new(
            move |projections: &[crate::pending_input_projection::PendingInputProjection],
                  _: u64| {
                if let Ok(mut sink) = sink.lock() {
                    sink.push(
                        projections
                            .iter()
                            .map(|p| format!("{}:{:?}", p.client_message_id, p.state))
                            .collect(),
                    );
                }
                Ok::<(), String>(())
            },
        ));
        let claimed = s
            .port
            .claim(
                PendingQueue::FollowUp,
                drain_of(vec![queued_user("later"), queued_user("also")]),
            )
            .await;
        assert_eq!(
            s.port
                .commit_consumption(PendingQueue::FollowUp, claimed)
                .await,
            Ok(())
        );
        let delivered: Vec<Vec<String>> = notifications
            .lock()
            .map(|n| n.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|changes| changes.iter().any(|change| change.ends_with(":Delivered")))
            .collect();
        assert_eq!(
            delivered,
            vec![vec!["c-1:Delivered".to_owned(), "c-2:Delivered".to_owned()]]
        );
        let records: Vec<_> = s
            .journal
            .records()
            .into_iter()
            .filter(|r| r.input.phase == Delivered)
            .collect();
        assert_eq!(records.len(), 1);
        let ids: Vec<String> = std::iter::once(records[0].input.clone())
            .chain(records[0].batch.clone().unwrap_or_default())
            .map(|input| input.client_message_id)
            .collect();
        assert_eq!(ids, vec!["c-1".to_owned(), "c-2".to_owned()]);
    }

    #[tokio::test]
    async fn passes_input_the_store_never_admitted_straight_through() {
        let s = setup().await;
        let before = s.journal.records().len();
        let claimed = s
            .port
            .claim(
                PendingQueue::FollowUp,
                drain_of(vec![queued_user("legacy")]),
            )
            .await;
        assert_eq!(claimed, vec![queued_user("legacy")]);
        assert_eq!(
            s.port
                .commit_consumption(PendingQueue::FollowUp, claimed)
                .await,
            Ok(())
        );
        assert_eq!(s.journal.records().len(), before);
    }

    // senpi#4045 review: a failed claim holds its drained copy outside the native queue until the next
    // claim, so an edit or removal between the two claims applies to that copy. The SECOND claim's reserve
    // fails uncertain without landing (upstream UncertainJournal: failures=1, landed=false, failPhase="sending").
    #[tokio::test]
    async fn a_failed_claim_holds_its_batch_and_an_edit_reaches_the_held_copy() {
        let journal = Arc::new(UncertainJournal::default());
        journal.set_failures(0);
        let s = setup_over(journal.clone()).await;
        // First claim succeeds and is released back: the follow-up is queued again, drained by the second claim.
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert_eq!(claimed, vec![queued_user("later")]);
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(true, true))
            .await;
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Queued));
        let sending_before = journal
            .records()
            .iter()
            .filter(|record| record.input.phase == Sending)
            .count();
        // The second claim drains the native copy, then its reserve sync fails uncertain and never lands:
        // the drained batch is held by the port, outside the native queue, until the next claim.
        journal.set_landed(false);
        journal.set_fail_phase(Some(Sending));
        journal.set_failures(1);
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert!(claimed.is_empty(), "a refused reservation delivers nothing");
        assert!(
            s.session_port.holds_retained(&queued_user("later")),
            "the drained copy is held by the port after the failed claim"
        );
        assert_eq!(
            journal
                .records()
                .iter()
                .filter(|record| record.input.phase == Sending)
                .count(),
            sending_before,
            "the uncertain reserve never landed in the journal"
        );
        // An edit between the failed claim and the next applies to the held copy, keeping its reservation:
        // the store edit lands first (as the session journals it), then the held value is re-keyed.
        journal.set_failures(0);
        let current = s
            .store
            .current("c-1")
            .unwrap_or_else(|| panic!("c-1 admitted"));
        let edited = s
            .store
            .apply(
                "c-1",
                PendingInputEvent::Edit {
                    target: MutationTarget {
                        effect_id: "e-edit".into(),
                        handle: current.handle.clone(),
                        expected_revision: current.revision,
                    },
                    text: "edited".into(),
                    attachments: current.attachments.clone(),
                },
            )
            .await;
        assert!(
            edited.is_ok(),
            "the edit is recorded before it reaches the held copy: {edited:?}"
        );
        // The session probes with the still-queued (old) message; the held slot then carries the edited
        // text, matched on the next claim by client id. The edited copy keeps the drained copy's
        // `clientMessageId` (upstream spreads the queued message), so its identity survives the text.
        let edited_message = queued_user_with_client_id("edited", "c-1");
        assert!(
            s.session_port
                .replace_retained(&queued_user("later"), &edited_message),
            "the edit applies to the held copy"
        );
        assert!(
            s.session_port.holds_retained(&edited_message),
            "the held copy now carries the edited text under the same client id"
        );
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(Vec::new()))
            .await;
        assert_eq!(
            claimed.iter().map(queued_user_text).collect::<Vec<_>>(),
            vec!["edited".to_owned()],
            "the next claim delivers the edited text"
        );
        assert_eq!(
            s.port
                .commit_consumption(PendingQueue::FollowUp, claimed)
                .await,
            Ok(())
        );
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Delivered));
        let projection = match s.store.read("c-1") {
            PendingInputRead::Admitted { projection } => *projection,
            PendingInputRead::NotAdmitted { .. } => panic!("c-1 not admitted"),
        };
        assert_eq!(projection.text, "edited");
    }

    #[tokio::test]
    async fn a_removal_of_the_held_copy_sends_nothing_on_the_next_claim() {
        let journal = Arc::new(UncertainJournal::default());
        journal.set_failures(0);
        let s = setup_over(journal.clone()).await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert_eq!(claimed, vec![queued_user("later")]);
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(true, true))
            .await;
        journal.set_landed(false);
        journal.set_fail_phase(Some(Sending));
        journal.set_failures(1);
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert!(claimed.is_empty());
        assert!(s.session_port.holds_retained(&queued_user("later")));
        journal.set_failures(0);
        // The store removal lands first (as the session journals it), then the held copy is dropped, so
        // the next claim has nothing to send for this input.
        let current = s
            .store
            .current("c-1")
            .unwrap_or_else(|| panic!("c-1 admitted"));
        let removed = s
            .store
            .apply(
                "c-1",
                PendingInputEvent::Remove {
                    target: MutationTarget {
                        effect_id: "e-remove".into(),
                        handle: current.handle.clone(),
                        expected_revision: current.revision,
                    },
                },
            )
            .await;
        assert!(
            removed.is_ok(),
            "the removal is recorded before it reaches the held copy: {removed:?}"
        );
        assert!(s.session_port.remove_retained(&queued_user("later")));
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(Vec::new()))
            .await;
        assert!(claimed.is_empty(), "the removed copy is never delivered");
        assert_eq!(state(&s.store, "c-1"), Some(PendingInputState::Removed));
    }

    #[tokio::test]
    async fn a_clear_between_a_failed_claim_and_the_next_one_fences_the_held_copy() {
        let journal = Arc::new(UncertainJournal::default());
        journal.set_failures(0);
        let store = PendingInputStore::open(options(journal.clone(), "life-1"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let clears = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let generation = {
            let clears = clears.clone();
            Arc::new(move || clears.load(std::sync::atomic::Ordering::SeqCst))
                as Arc<dyn Fn() -> u64 + Send + Sync>
        };
        let attempts = Arc::new(Mutex::new(0));
        let port = create_session_queued_input_port(SessionQueuedInputPortOptions {
            store: store.clone(),
            owner_id: "owner-1".into(),
            writer_generation: 1,
            next_attempt_id: Arc::new(move || {
                let mut next = attempts.lock().unwrap_or_else(|p| p.into_inner());
                *next += 1;
                format!("a-{next}")
            }),
            client_message_id_of: id_by_text(&[("later", "c-1")]),
            clear_generation: Some(generation),
        });
        let _ = store
            .submit(SubmitRequest {
                text: "later".into(),
                ..submit_request()
            })
            .await;
        let claimed = port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert_eq!(claimed, vec![queued_user("later")]);
        port.release(PendingQueue::FollowUp, claimed, give_back(true, true))
            .await;
        journal.set_landed(false);
        journal.set_fail_phase(Some(Sending));
        journal.set_failures(1);
        let claimed = port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert!(claimed.is_empty());
        assert!(port.holds_retained(&queued_user("later")));
        // A clear lands before the next claim: the held batch is fenced and cancelled, never delivered.
        clears.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(!port.holds_retained(&queued_user("later")));
        journal.set_failures(0);
        let claimed = port
            .claim(PendingQueue::FollowUp, drain_of(Vec::new()))
            .await;
        assert!(claimed.is_empty(), "a fenced held copy is not delivered");
        assert_eq!(state(&store, "c-1"), Some(PendingInputState::Removed));
    }

    #[tokio::test]
    async fn a_failed_release_holds_its_batch_until_the_next_claim() {
        let s = setup().await;
        let claimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(vec![queued_user("later")]))
            .await;
        assert_eq!(claimed, vec![queued_user("later")]);
        s.journal.fail_when(|record| record.input.phase == Queued);
        s.port
            .release(PendingQueue::FollowUp, claimed, give_back(true, true))
            .await;
        assert!(
            s.session_port.holds_retained(&queued_user("later")),
            "the released batch is held after its write failed"
        );
        s.journal.fail_when(|_| false);
        let reclaimed = s
            .port
            .claim(PendingQueue::FollowUp, drain_of(Vec::new()))
            .await;
        assert_eq!(reclaimed, vec![queued_user("later")]);
    }
}
