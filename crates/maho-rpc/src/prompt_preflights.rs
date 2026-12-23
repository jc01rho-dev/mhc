//! The unanswered prompt preflights of one session (senpi `prompt-preflights.ts`, senpi#8061).
//!
//! A draining generation waits on a `prompt` whose turn has not started yet; when that wait outlives the handoff
//! grace the preflight is abandoned instead of pinning this generation forever. Abandoning cancels the prompt
//! (its future is dropped before the turn starts, so nothing of it is recorded) and answers the client with
//! [`crate::rpc_types::RPC_ERROR_HANDOFF_PREFLIGHT_EXPIRED`]. A prompt whose turn already started is not a
//! preflight: its run is never cut short.
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The refusal a draining generation answers a preflight it abandoned (senpi `PreflightAbandonedError`).
pub const PREFLIGHT_ABANDONED_MESSAGE: &str = "The host handed this session off before the prompt's preflight finished. Nothing was recorded; send it again.";

/// The `prompt` answer of a preflight abandoned at the handoff grace (senpi `handoff_preflight_expired`).
pub fn preflight_abandoned_response(
    id: Option<&str>,
    session_id: Option<&str>,
) -> serde_json::Value {
    preflight_abandoned_input_response("prompt", id, session_id)
}

pub fn preflight_abandoned_input_response(
    command: &str,
    id: Option<&str>,
    session_id: Option<&str>,
) -> serde_json::Value {
    let mut record = json!({
        "type": "response",
        "command": command,
        "success": false,
        "error": PREFLIGHT_ABANDONED_MESSAGE,
        "errorCode": crate::rpc_types::RPC_ERROR_HANDOFF_PREFLIGHT_EXPIRED,
    });
    if let Some(id) = id {
        record["id"] = id.into();
    }
    if let Some(session_id) = session_id {
        record["sessionId"] = session_id.into();
    }
    record
}

type Abandon = Box<dyn FnOnce() + Send + Sync>;

/// The input preflights of one session that have not answered yet: what a draining generation still owes its
/// clients before it can park the session (senpi#8061, senpi `PromptPreflights`).
#[derive(Default)]
pub struct PromptPreflights {
    open: Mutex<BTreeMap<u64, (Option<f64>, Abandon)>>,
    next: AtomicU64,
}

impl std::fmt::Debug for PromptPreflights {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PromptPreflights")
            .field("open", &self.open_count())
            .finish()
    }
}

impl PromptPreflights {
    /// Registers an unanswered preflight. The returned [`PreflightTicket`] ends the registration once the prompt
    /// answered: from then on an abandonment leaves it alone, so a started turn is never cut short.
    pub fn track(
        self: &Arc<Self>,
        abandon: impl FnOnce() + Send + Sync + 'static,
    ) -> PreflightTicket {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // One winner between settling and abandoning: whoever flips the flag runs, the other is a no-op.
        let settled = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let claim = Arc::clone(&settled);
        let was_abandoned = Arc::clone(&abandoned);
        let entry: Abandon = Box::new(move || {
            if claim.swap(true, Ordering::SeqCst) {
                return;
            }
            was_abandoned.store(true, Ordering::SeqCst);
            abandon();
        });
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, (None, entry));
        PreflightTicket {
            preflights: Arc::clone(self),
            id,
            settled,
            abandoned,
        }
    }

    /// How many preflights are still unanswered: a session with one is still owed an outcome, so a drain keeps it.
    pub fn open_count(&self) -> usize {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Abandons every unanswered preflight, once each. A preflight that answered in the same step settles first and
    /// is never abandoned after its answer.
    pub fn abandon_all(&self) {
        let open = std::mem::take(
            &mut *self
                .open
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // The closures run with no registry lock held: one answers its client, which may read this registry again.
        for (_, (_, abandon)) in open {
            abandon();
        }
    }

    /// senpi#8514: stamps each unanswered preflight with the first pass that saw it, and abandons
    /// those `overdue` judges overdue from that stamp. Closures run with no registry lock held.
    pub fn abandon_overdue(&self, now: f64, overdue: impl Fn(f64) -> bool) {
        let due = {
            let mut open = self
                .open
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<u64> = open
                .iter_mut()
                .filter_map(|(id, (seen, _))| overdue(*seen.get_or_insert(now)).then_some(*id))
                .collect();
            ids.into_iter()
                .filter_map(|id| open.remove(&id))
                .collect::<Vec<_>>()
        };
        for (_, abandon) in due {
            abandon();
        }
    }

    fn untrack(&self, id: u64) {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }
}

/// Ends one preflight registration once the prompt answered (senpi `preflights.track`'s `untrack`).
pub struct PreflightTicket {
    preflights: Arc<PromptPreflights>,
    id: u64,
    settled: Arc<AtomicBool>,
    abandoned: Arc<AtomicBool>,
}

impl std::fmt::Debug for PreflightTicket {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreflightTicket")
            .field("id", &self.id)
            .finish()
    }
}

impl PreflightTicket {
    /// Settles the preflight: it answered, so a draining generation owes it nothing any more.
    pub fn settle(&self) {
        self.settled.store(true, Ordering::SeqCst);
        self.preflights.untrack(self.id);
    }

    /// Claims the turn start of this preflight: `true` when the start won (a drain's abandonment finds it settled and
    /// does nothing), `false` when the abandonment already won. Exactly one of the start and the abandonment acts.
    pub fn try_settle(&self) -> bool {
        if self.settled.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.preflights.untrack(self.id);
        true
    }

    /// Whether a drain abandoned this preflight: its client was already answered with
    /// [`crate::rpc_types::RPC_ERROR_HANDOFF_PREFLIGHT_EXPIRED`], so nothing of it may answer again.
    pub fn abandoned(&self) -> bool {
        self.abandoned.load(Ordering::SeqCst)
    }
}

impl Drop for PreflightTicket {
    fn drop(&mut self) {
        self.settle();
    }
}

tokio::task_local! {
    /// The sending connection's preflight registry, in scope for the whole command dispatch (senpi's
    /// `io.preflights` on `handleClientInput`): a `prompt` tracks itself here, so no dispatch signature carries it.
    static SESSION_PREFLIGHTS: Arc<PromptPreflights>;
}

/// The preflight-only cancellation of one `prompt` (senpi's per-input `AbortController` behind
/// `preflights.track`): its signal reaches the session's preflight, and its `abort` is what a drain calls. It never
/// aborts the session or a turn that already started.
#[derive(Clone)]
pub struct PreflightCancel(maho_ai::utils::abort::AbortController);

impl Default for PreflightCancel {
    fn default() -> Self {
        Self(maho_ai::utils::abort::AbortController::new())
    }
}

impl PreflightCancel {
    /// The signal a prompt's preflight watches (`PromptOptions.preflight_abort`).
    pub fn signal(&self) -> maho_ai::utils::abort::AbortSignal {
        self.0.signal()
    }

    /// Abandons the preflight: its preparation stops at its next check and the turn never starts.
    pub fn abort(&self) {
        self.0.abort(Some(maho_ai::utils::abort::AbortReason::new(
            "AbortError",
            PREFLIGHT_ABANDONED_MESSAGE,
        )));
    }
}

/// Runs `work` with `preflights` available to every `prompt` it dispatches.
pub async fn with_session_preflights<F: std::future::Future>(
    preflights: Arc<PromptPreflights>,
    work: F,
) -> F::Output {
    SESSION_PREFLIGHTS.scope(preflights, work).await
}

/// The registry in scope, `None` outside a connection that owns one (a classic stdio process, say).
pub fn current_session_preflights() -> Option<Arc<PromptPreflights>> {
    SESSION_PREFLIGHTS.try_with(Arc::clone).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// senpi#8061: every unanswered preflight is abandoned exactly once, and one that answered is never abandoned.
    #[test]
    fn abandoning_answers_each_open_preflight_once_and_leaves_settled_ones_alone() {
        let preflights = Arc::new(PromptPreflights::default());
        let abandoned = Arc::new(AtomicUsize::new(0));
        let answered = Arc::new(AtomicUsize::new(0));
        let mut tickets = Vec::new();
        for _ in 0..2 {
            let counter = Arc::clone(&abandoned);
            tickets.push(preflights.track(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }));
        }
        {
            let counter = Arc::clone(&answered);
            let ticket = preflights.track(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            ticket.settle();
        }
        assert_eq!(preflights.open_count(), 2);
        preflights.abandon_all();
        assert_eq!(abandoned.load(Ordering::SeqCst), 2);
        assert_eq!(answered.load(Ordering::SeqCst), 0);
        assert_eq!(preflights.open_count(), 0);
        // A second abandonment in a later drain pass has nothing left to fail.
        preflights.abandon_all();
        assert_eq!(abandoned.load(Ordering::SeqCst), 2);
        drop(tickets);
    }

    /// A preflight that abandoned and then settles (its prompt unwound) is not abandoned twice, and one that settles
    /// first never runs its abandonment at all.
    #[test]
    fn settling_after_abandonment_does_not_run_the_abandonment_twice() {
        let preflights = Arc::new(PromptPreflights::default());
        let abandoned = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&abandoned);
        let ticket = preflights.track(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        preflights.abandon_all();
        ticket.settle();
        preflights.abandon_all();
        assert_eq!(abandoned.load(Ordering::SeqCst), 1);
    }

    /// The start and the abandonment of one preflight race for a single claim: the winner acts, the loser does not.
    #[test]
    fn a_start_claim_and_an_abandonment_have_exactly_one_winner() {
        let preflights = Arc::new(PromptPreflights::default());
        let abandoned = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&abandoned);
        let started_first = preflights.track(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert!(started_first.try_settle(), "the start claimed first");
        preflights.abandon_all();
        assert_eq!(abandoned.load(Ordering::SeqCst), 0, "nothing left to cut");
        assert!(!started_first.abandoned());

        let counter = Arc::clone(&abandoned);
        let abandoned_first = preflights.track(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        preflights.abandon_all();
        assert_eq!(abandoned.load(Ordering::SeqCst), 1);
        assert!(!abandoned_first.try_settle(), "the abandonment won");
        assert!(abandoned_first.abandoned());
    }

    /// The client's answer names the failure code a superseded generation uses, never a bare prose error.
    #[test]
    fn the_abandoned_answer_carries_its_error_code_and_request_identity() {
        let record = preflight_abandoned_response(Some("p"), Some("rpc-1"));
        assert_eq!(
            (
                record["type"].as_str(),
                record["command"].as_str(),
                record["id"].as_str(),
                record["sessionId"].as_str(),
                record["success"].as_bool(),
                record["errorCode"].as_str(),
            ),
            (
                Some("response"),
                Some("prompt"),
                Some("p"),
                Some("rpc-1"),
                Some(false),
                Some(crate::rpc_types::RPC_ERROR_HANDOFF_PREFLIGHT_EXPIRED),
            )
        );
        assert_eq!(record["error"], PREFLIGHT_ABANDONED_MESSAGE);
        let anonymous = preflight_abandoned_response(None, None);
        assert!(anonymous.get("id").is_none());
        assert!(anonymous.get("sessionId").is_none());
    }

    /// The registry reaches a dispatched `prompt` through the task scope, and nowhere else.
    #[tokio::test]
    async fn the_scope_hands_the_registry_to_a_dispatched_prompt_only() {
        assert!(current_session_preflights().is_none());
        let preflights = Arc::new(PromptPreflights::default());
        let scoped = with_session_preflights(Arc::clone(&preflights), async {
            current_session_preflights().map(|scoped| Arc::ptr_eq(&scoped, &preflights))
        })
        .await;
        assert_eq!(scoped, Some(true));
        assert!(current_session_preflights().is_none());
    }
}
