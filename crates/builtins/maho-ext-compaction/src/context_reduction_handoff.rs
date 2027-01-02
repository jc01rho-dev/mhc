//! Port of senpi's compaction `context-reduction-handoff.ts`.
use maho_ext_api::{
    AbortSource, COMPACTION_USER_ABORT_CODE, CompactOptions, CustomMessage, DeliverAs,
    ExtensionApi, ExtensionContext, ExtensionFailure, NotificationType, SendMessageOptions,
    ToolContent,
};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub const CONTEXT_REDUCTION_RESUME_TYPE: &str = "senpi.context-reduction.resume";

/// The waits before a failed handoff lets the paused task go on, which compacts again.
/// DIVERGENCE(context-reduction-handoff.ts): upstream leaves the task stopped after one failure.
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveHandoff {
    /// The request generation; a late callback from an earlier one is ignored.
    id: usize,
    session_id: String,
    leaf: Option<String>,
}

/// Every piece of handoff state under one lock, so a retry cannot race a reset, a new request or
/// another turn's activity.
struct HandoffState {
    active: Option<ActiveHandoff>,
    /// Handoffs that failed in a row.
    failures: usize,
    /// Counts requests, so a retry knows a later one took over.
    requests: usize,
    /// Counts turns and compactions, so a retry waits for none that started while it waited.
    activity: usize,
    /// A retry timer is waiting to resume the paused task.
    retry_scheduled: bool,
}

/// Owns only the current branch's in-flight handoff, never a persisted request.
#[derive(Clone)]
pub struct ReductionHandoff {
    api: Arc<ExtensionApi>,
    custom_instructions: String,
    state: Arc<Mutex<HandoffState>>,
}

pub fn create_reduction_handoff(
    api: Arc<ExtensionApi>,
    custom_instructions: &str,
) -> ReductionHandoff {
    ReductionHandoff {
        api,
        custom_instructions: custom_instructions.to_owned(),
        state: Arc::new(Mutex::new(HandoffState {
            active: None,
            failures: 0,
            requests: 0,
            activity: 0,
            retry_scheduled: false,
        })),
    }
}

impl ReductionHandoff {
    pub fn is_pending(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .is_some()
    }

    pub fn reset(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.requests += 1;
        state.failures = 0;
        state.retry_scheduled = false;
        state.active = None;
    }

    /// A turn or compaction ran while a failed handoff waited to retry: the task is no longer
    /// stopped where the handoff left it, so the pending retry is cancelled.
    pub fn note_turn_activity(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.activity += 1;
        if state.retry_scheduled {
            state.retry_scheduled = false;
            state.failures = 0;
        }
    }

    /// The compaction that paused the task failed: clears the latch and either schedules a retry,
    /// tells the user the task stopped, or resumes nothing for a user cancel.
    fn fail(
        &self,
        context: &ExtensionContext,
        request: &ActiveHandoff,
        failure: &ExtensionFailure,
    ) {
        enum Next {
            Done,
            Stop,
            Wait { delay: Duration, activity: usize },
        }
        let next = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.active.as_ref() != Some(request) {
                return;
            }
            state.active = None;
            if failure.code.as_deref() == Some(COMPACTION_USER_ABORT_CODE) {
                state.failures = 0;
                state.retry_scheduled = false;
                Next::Done
            } else if let Some(delay) = RETRY_DELAYS.get(state.failures).copied() {
                state.failures += 1;
                state.retry_scheduled = true;
                Next::Wait {
                    delay,
                    activity: state.activity,
                }
            } else {
                state.failures = 0;
                state.retry_scheduled = false;
                Next::Stop
            }
        };
        match next {
            Next::Done => {}
            Next::Stop => context.ui.notify(
                &format!(
                    "The task is stopped: its context could not be compacted ({}). Run /compact, then send a message to go on.",
                    failure.message
                ),
                NotificationType::Error,
            ),
            Next::Wait { delay, activity } => {
                let (handoff, context, request) = (self.clone(), context.clone(), request.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    // A turn or compaction that ran during the wait already went on with the task.
                    let resume_now = {
                        let mut state =
                            handoff.state.lock().unwrap_or_else(PoisonError::into_inner);
                        if state.requests != request.id || !state.retry_scheduled {
                            false
                        } else if state.activity != activity {
                            state.retry_scheduled = false;
                            state.failures = 0;
                            false
                        } else if (context.is_idle_fn)() {
                            state.retry_scheduled = false;
                            true
                        } else {
                            state.retry_scheduled = false;
                            state.failures = 0;
                            false
                        }
                    };
                    if resume_now {
                        resume(&handoff.api, &context, &request);
                    }
                });
            }
        }
    }

    pub fn request(&self, context: &ExtensionContext) -> Result<(), ExtensionFailure> {
        let request = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.active.is_some() {
                drop(state);
                return context.abort(Some(AbortSource::System));
            }
            state.requests += 1;
            if state.retry_scheduled {
                state.retry_scheduled = false;
                state.failures = 0;
            }
            let request = ActiveHandoff {
                id: state.requests,
                session_id: context.session_manager.session_id().to_owned(),
                leaf: context.session_manager.get_leaf_id(),
            };
            state.active = Some(request.clone());
            request
        };
        let on_error = {
            let (handoff, request, context) = (self.clone(), request.clone(), context.clone());
            Arc::new(move |failure: ExtensionFailure| {
                handoff.fail(&context, &request, &failure);
            })
        };
        let on_complete = {
            let (handoff, request, context) = (self.clone(), request.clone(), context.clone());
            Arc::new(move |_: maho_ext_api::CompactionResult| {
                {
                    let mut state = handoff.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if state.active.as_ref() != Some(&request) {
                        return;
                    }
                    state.active = None;
                    state.failures = 0;
                    state.retry_scheduled = false;
                }
                resume(&handoff.api, &context, &request);
            })
        };
        let result = context.compact(CompactOptions {
            custom_instructions: Some(self.custom_instructions.clone()),
            continues_run: true,
            on_complete: Some(on_complete),
            on_error: Some(on_error),
        });
        if result.is_err() {
            // `compact` never reached the session, so no callback will release the latch.
            self.reset();
        }
        result
    }
}

/// Has the paused task go on, unless the session moved on or queued work does it anyway.
fn resume(api: &ExtensionApi, context: &ExtensionContext, request: &ActiveHandoff) {
    let moved = context.session_manager.session_id() != request.session_id
        || request.leaf.as_ref().is_some_and(|leaf| {
            !context
                .session_manager
                .get_branch()
                .iter()
                .any(|entry| &entry.id == leaf)
        });
    if moved {
        return;
    }
    match context.has_pending_messages() {
        Ok(true) => return,
        Ok(false) => {}
        // An unreadable context is the stale-runtime case: the session moved on and this
        // handoff no longer owns it. Say so instead of returning as if work were queued.
        Err(error) => {
            let _ = api.events.try_emit(
                "senpi.context-reduction.resume-skipped",
                &serde_json::json!({"message": error.message}),
            );
            return;
        }
    }
    // A failed follow-up must not surface as a compaction failure; the user can
    // continue manually. It is not silent, though: a runtime replaced between the
    // compaction and this call refuses the send with a stale-ctx failure, and that is
    // exactly the case where the session would otherwise look stuck for minutes.
    if let Err(error) = api.send_message(
        CustomMessage {
            custom_type: CONTEXT_REDUCTION_RESUME_TYPE.into(),
            content: vec![ToolContent::text(
                "Continue the current task using the compacted context.",
            )],
            display: false,
            details: None,
        },
        SendMessageOptions {
            trigger_turn: true,
            deliver_as: Some(DeliverAs::FollowUp),
        },
    ) {
        // The bus may be stale for the same reason the send was refused; the core
        // drains any wake parked this way once a live runtime is installed again.
        let _ = api.events.try_emit(
            "senpi.context-reduction.resume-refused",
            &serde_json::json!({"message": error.message}),
        );
    }
}
