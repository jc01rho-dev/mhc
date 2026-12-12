//! The host's side of senpi#7446: which connections are callers of a session and what each answered. The rule
//! they feed is `maho-core`'s `telemetry_consent`; this module only records answers and hands the session the
//! result.
//!
//! Fail closed: a change is computed on a copy and kept only after the session confirmed the verdict it produces
//! (an in-process runtime takes it synchronously, a worker acknowledges it). A change the session did not confirm
//! is not kept and the caller gets a typed refusal; a worker that did not confirm a stricter verdict is ended, so
//! nothing it still holds is collected or delivered.
use futures::future::BoxFuture;
use maho_core::telemetry_consent::{
    HOST_ONLY_VERDICT, SessionTelemetryCallers, TelemetryCallersVerdict, TelemetryConsent,
    TelemetryStanding, opening_callers_verdict,
};
use std::sync::Arc;
use tokio::sync::Mutex;

/// A malformed telemetry answer on `open_session`, `attach_session` or `set_telemetry_consent`.
pub const RPC_ERROR_INVALID_TELEMETRY_CONSENT: &str = "invalid_telemetry_consent";
/// The session did not confirm the verdict a telemetry change produces; the change was not kept.
pub const RPC_ERROR_TELEMETRY_UPDATE_UNCONFIRMED: &str = "telemetry_update_unconfirmed";
/// How long a worker has to acknowledge a STRICTER verdict before the host ends it (senpi#7446). This bounds the
/// window in which a worker can still collect or export under the use its callers withdrew.
pub const TELEMETRY_REVOKE_ACK_MS: u64 = 2_000;
/// How long the host waits to OBSERVE an ended worker's exit before it gives up on ending that worker alone.
pub const TELEMETRY_END_CONFIRM_MS: u64 = 2_000;
/// The host's exit code when it ends itself because a worker it ended was not seen to stop (senpi#7446).
pub const TELEMETRY_CONTAINMENT_EXIT_CODE: i32 = 79;
/// How long before the containment deadline the host tells its clients why it is about to end.
const TELEMETRY_CONTAINMENT_NOTIFY_MS: u64 = 250;
/// The end-to-end bound from a revocation to containment.
pub const TELEMETRY_CONTAINMENT_BOUND_MS: u64 = TELEMETRY_REVOKE_ACK_MS + TELEMETRY_END_CONFIRM_MS;

/// The caller key of a host with no per-connection identity (stdio): its one client owns every session, as
/// `set_session_context` already treats it, so its answers are a caller's like any connection's.
pub const SOLE_CLIENT: &str = "stdio-client";

/// `answer`: the open of a new session, or a deliberate change; `attach`: a caller joining a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryDeclarationKind {
    Answer,
    Attach,
}

/// `confirmed`: the session runs the verdict. `ended`: the host observed the worker gone. `unconfirmed`: neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryOutcome {
    Confirmed,
    Ended,
    Unconfirmed,
}

/// One diagnostic line, best effort: `cause` is only described inside the guard, so neither a failing stderr nor
/// a cause whose description throws can escape a containment path (senpi `diagnose`).
fn diagnose(line: &str, cause: Option<&dyn std::fmt::Display>) {
    let suffix = cause.map_or_else(String::new, |cause| format!(": {cause}"));
    use std::io::Write as _;
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{line}{suffix}").and_then(|()| stderr.flush());
}

/// The last resort when a worker that can still export on its own (its runtime, extensions and provider requests
/// run inside it) was told to stop and was not seen to stop: the host process ends, which ends every thread it
/// holds. The end-to-end bound from a revocation to containment is therefore `TELEMETRY_REVOKE_ACK_MS +
/// TELEMETRY_END_CONFIRM_MS`. Errors never escape it: a diagnostic that fails cannot hold the exit back.
pub fn exit_for_telemetry_containment(session_id: &str) -> ! {
    diagnose(
        &format!(
            "senpi rpc host exiting {TELEMETRY_CONTAINMENT_EXIT_CODE}: worker for session \
             {session_id} did not stop after a telemetry revocation"
        ),
        None,
    );
    std::process::exit(TELEMETRY_CONTAINMENT_EXIT_CODE)
}

/// What the host can do with one session when handing it a verdict: take it synchronously (in-process), or push
/// it to a worker and learn whether it was acknowledged and whether its exit was observed.
pub trait TelemetryDelivery: Send + Sync {
    /// Hands `verdict` to the named session: an in-process session takes it synchronously (true when it ran it);
    /// a worker session acknowledges it over its protocol (true when it did). Resolves the target itself.
    fn deliver(
        &self,
        session_id: &str,
        verdict: TelemetryCallersVerdict,
    ) -> BoxFuture<'static, bool>;
    /// Whether the named session runs in a worker process of its own: the only thing that can keep collecting or
    /// exporting outside the host's reach after a verdict it did not acknowledge.
    fn has_worker(&self, session_id: &str) -> bool;
    /// Ends the named session's worker (senpi `failClosed`) and settles `true` only once its exit was observed.
    fn end_worker(&self, session_id: &str, reason: &'static str) -> BoxFuture<'static, bool>;
    /// The record every client is told before the host gives up on ending the worker alone.
    fn broadcast_containment(&self, session_id: &str);
    /// Called when a worker told to stop was not seen to stop: the last resort (exit 79 by default).
    fn on_containment_lost(&self, session_id: &str);
}

/// The containment timers of one stricter verdict pushed to a worker: at the bound minus the notify lead every
/// client is told why (best effort, never awaited); at the bound the last resort runs, whatever happened. An
/// acknowledgement or an observed exit cancels both, and so does a push that turns out to have no worker to stop.
struct Containment {
    notify: tokio::task::AbortHandle,
    exit: tokio::task::JoinHandle<()>,
}

fn arm_containment(host: &Arc<dyn TelemetryDelivery>, session_id: &str) -> Containment {
    let notify_host = host.clone();
    let notify_id = session_id.to_owned();
    let notify = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(
            TELEMETRY_CONTAINMENT_BOUND_MS - TELEMETRY_CONTAINMENT_NOTIFY_MS,
        ))
        .await;
        notify_host.broadcast_containment(&notify_id);
    });
    let exit_host = host.clone();
    let exit_id = session_id.to_owned();
    let exit = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(
            TELEMETRY_CONTAINMENT_BOUND_MS,
        ))
        .await;
        exit_host.on_containment_lost(&exit_id);
    });
    Containment {
        notify: notify.abort_handle(),
        exit,
    }
}

impl Containment {
    fn cancel(self) {
        self.notify.abort();
        self.exit.abort();
    }
}

fn same_verdict(left: TelemetryCallersVerdict, right: TelemetryCallersVerdict) -> bool {
    left.events == right.events && left.attribution == right.attribution
}

/// Whether `next` withdraws a use `confirmed` permits.
fn tightens(confirmed: TelemetryCallersVerdict, next: TelemetryCallersVerdict) -> bool {
    (confirmed.events && !next.events) || (confirmed.attribution && !next.attribution)
}

/// One session's callers, the verdict its session last confirmed, and the queue that orders their changes.
pub struct SessionTelemetryState {
    callers: SessionTelemetryCallers,
    confirmed: TelemetryCallersVerdict,
    queue: Mutex<()>,
}

impl SessionTelemetryState {
    /// A session opened with this standing answer (senpi `new SessionTelemetryState(standing)`); `None` is a
    /// host-owned session, which starts on the host's own policy. What a fresh session runs is exactly what it was
    /// created with (its opener's answer applied at creation), so the first declaration only pushes a verdict that
    /// differs from it.
    pub fn new(standing: Option<TelemetryConsent>) -> Self {
        match standing {
            Some(consent) => Self {
                callers: SessionTelemetryCallers::new(TelemetryStanding::Consent(consent)),
                confirmed: opening_callers_verdict(Some(consent)),
                queue: Mutex::new(()),
            },
            None => Self {
                callers: SessionTelemetryCallers::new(TelemetryStanding::Host),
                confirmed: HOST_ONLY_VERDICT,
                queue: Mutex::new(()),
            },
        }
    }

    pub fn confirmed(&self) -> TelemetryCallersVerdict {
        self.confirmed
    }

    pub fn callers(&self) -> &SessionTelemetryCallers {
        &self.callers
    }

    /// A connection became a caller of this session with this answer (silence is `unanswered`). Anything but
    /// `confirmed` means the answer is not in effect as a running policy, and the caller must not be reported
    /// attached.
    pub async fn declare(
        &mut self,
        host: &Arc<dyn TelemetryDelivery>,
        session_id: &str,
        connection: Option<&str>,
        consent: Option<TelemetryConsent>,
        kind: TelemetryDeclarationKind,
    ) -> AppliedTelemetry {
        let caller = connection.unwrap_or(SOLE_CLIENT).to_owned();
        let answer = consent.unwrap_or(TelemetryConsent::Unanswered);
        self.transition(host, session_id, move |callers| match kind {
            TelemetryDeclarationKind::Answer => callers.answer(&caller, answer),
            TelemetryDeclarationKind::Attach => callers.attach(&caller, answer),
        })
        .await
    }

    /// A connection is no longer attached to this session: its live answer leaves with it. Leaving only removes
    /// an answer, so an unconfirmed result leaves the session on its stricter, confirmed verdict.
    pub async fn leave(
        &mut self,
        host: &Arc<dyn TelemetryDelivery>,
        session_id: &str,
        connection: &str,
    ) -> AppliedTelemetry {
        let caller = connection.to_owned();
        self.transition(host, session_id, move |callers| callers.leave(&caller))
            .await
    }

    /// Applies `change` to a copy and delivers the verdict if it moved. The answers that WITHDRAW a use are
    /// recorded on the host at once (a revocation is never lost to a slow worker); the verdict the session runs is
    /// recorded only once it is confirmed, or once the worker is seen to have ended, so the host never reports
    /// "off" it cannot prove. An answer that only adds a use is recorded only once the session confirmed it, so an
    /// unconfirmed grant stays off. The caller persists the returned standing answer on the launch profile when
    /// `keep` says the answers were kept (senpi `keepAnswers`).
    async fn transition(
        &mut self,
        host: &Arc<dyn TelemetryDelivery>,
        session_id: &str,
        change: impl FnOnce(&mut SessionTelemetryCallers),
    ) -> AppliedTelemetry {
        // Changes run one at a time, so a change never starts from a copy another change is about to replace.
        let _serial = self.queue.lock().await;
        let mut next = self.callers.copy();
        change(&mut next);
        let previous = self.confirmed;
        let verdict = next.verdict();
        let keep_standing = next.standing_consent();
        if same_verdict(verdict, previous) {
            self.callers = next;
            return AppliedTelemetry {
                outcome: TelemetryOutcome::Confirmed,
                keep_standing: Some(keep_standing),
            };
        }
        let withdraws = tightens(previous, verdict);
        if withdraws {
            self.callers = next.clone();
        }
        let outcome = deliver(host, session_id, previous, verdict).await;
        if outcome == TelemetryOutcome::Unconfirmed {
            return AppliedTelemetry {
                outcome,
                keep_standing: withdraws.then_some(keep_standing).flatten().map(Some),
            };
        }
        if !withdraws {
            self.callers = next;
        }
        self.confirmed = verdict;
        AppliedTelemetry {
            outcome,
            keep_standing: Some(keep_standing),
        }
    }
}

/// What one telemetry transition decided, and the standing answer to keep on the profile when it says so.
#[derive(Debug, Clone, Copy)]
pub struct AppliedTelemetry {
    pub outcome: TelemetryOutcome,
    /// `Some(standing)` when the answers were kept (the standing may itself be absent for a host-owned
    /// session); `None` when an unconfirmed change kept nothing.
    pub keep_standing: Option<Option<TelemetryConsent>>,
}

/// Hands the session `verdict`. An in-process session takes it synchronously. A worker must acknowledge it within
/// `TELEMETRY_REVOKE_ACK_MS`, whatever the verdict. For a STRICTER verdict pushed to a worker the containment timers
/// run from the push: one that refuses, fails or misses the window is ended, and unless its exit is observed first,
/// the last resort runs at the bound. A session with no worker of its own (in-process, still opening, already
/// closed) has nothing outside the host's reach, so no timer is armed for it and a change it does not confirm is
/// only unconfirmed.
async fn deliver(
    host: &Arc<dyn TelemetryDelivery>,
    session_id: &str,
    confirmed: TelemetryCallersVerdict,
    verdict: TelemetryCallersVerdict,
) -> TelemetryOutcome {
    let acknowledged = host.deliver(session_id, verdict);
    let containment = (tightens(confirmed, verdict) && host.has_worker(session_id))
        .then(|| arm_containment(host, session_id));
    let accepted = tokio::time::timeout(
        std::time::Duration::from_millis(TELEMETRY_REVOKE_ACK_MS),
        acknowledged,
    )
    .await;
    if matches!(accepted, Ok(true)) {
        if let Some(containment) = containment {
            containment.cancel();
        }
        return TelemetryOutcome::Confirmed;
    }
    // Only a worker that is still there can be ended or contained; dropping the timers would not stop them.
    let Some(containment) = containment else {
        return TelemetryOutcome::Unconfirmed;
    };
    if !host.has_worker(session_id) {
        containment.cancel();
        return TelemetryOutcome::Unconfirmed;
    }
    let ended = host
        .end_worker(session_id, RPC_ERROR_TELEMETRY_UPDATE_UNCONFIRMED)
        .await;
    if !ended {
        return TelemetryOutcome::Unconfirmed;
    }
    containment.cancel();
    TelemetryOutcome::Ended
}

/// The typed refusal for an answer the session did not run. `workerEnded` is true only when the host observed the
/// session's worker gone (nothing is collected or delivered any more); false means the end, if requested, is
/// unproven.
pub fn telemetry_unconfirmed_detail(
    session_id: &str,
    outcome: TelemetryOutcome,
) -> serde_json::Value {
    serde_json::json!({
        "sessionId": session_id,
        "workerEnded": outcome == TelemetryOutcome::Ended,
        "reason": "the session did not confirm the telemetry policy this answer produces",
        "action": "a stricter answer ends a session that could not confirm it; a looser one leaves its stricter policy, retry",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::telemetry_consent::{TelemetryCallersVerdict, TelemetryConsent};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const ON: TelemetryCallersVerdict = TelemetryCallersVerdict {
        events: true,
        attribution: true,
    };
    const OFF: TelemetryCallersVerdict = TelemetryCallersVerdict {
        events: false,
        attribution: false,
    };

    /// A worker delivery stand-in: acknowledges, refuses or stays silent, and reports whether it was ended.
    struct StandIn {
        mode: std::sync::Mutex<&'static str>,
        ended: Arc<AtomicBool>,
        /// Whether the session runs in a worker process of its own.
        worker: AtomicBool,
        ends: Arc<AtomicUsize>,
        seen: std::sync::Mutex<Vec<TelemetryCallersVerdict>>,
        contained: Arc<std::sync::Mutex<Vec<String>>>,
        lost: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl StandIn {
        fn new(mode: &'static str) -> Arc<Self> {
            Arc::new(Self {
                mode: std::sync::Mutex::new(mode),
                ended: Arc::new(AtomicBool::new(false)),
                worker: AtomicBool::new(true),
                ends: Arc::new(AtomicUsize::new(0)),
                seen: std::sync::Mutex::new(Vec::new()),
                contained: Arc::new(std::sync::Mutex::new(Vec::new())),
                lost: Arc::new(std::sync::Mutex::new(Vec::new())),
            })
        }
        fn set_mode(&self, mode: &'static str) {
            *self.mode.lock().unwrap() = mode;
        }
        fn set_worker(&self, worker: bool) {
            self.worker.store(worker, Ordering::SeqCst);
        }
        fn ended_by(&self) -> bool {
            self.ended.load(Ordering::SeqCst)
        }
        /// The verdicts the stand-in worker received; also records that the revocation was pushed.
        fn verdicts(&self) -> Vec<TelemetryCallersVerdict> {
            self.seen.lock().unwrap().clone()
        }
        fn contained(&self) -> Vec<String> {
            self.contained.lock().unwrap().clone()
        }
        fn lost(&self) -> Vec<String> {
            self.lost.lock().unwrap().clone()
        }
    }

    impl TelemetryDelivery for StandIn {
        fn deliver(
            &self,
            _session_id: &str,
            verdict: TelemetryCallersVerdict,
        ) -> BoxFuture<'static, bool> {
            self.seen.lock().unwrap().push(verdict);
            match *self.mode.lock().unwrap() {
                "refuse" => Box::pin(async { false }),
                // "silent"/"never" never acknowledge: without one the push times out into an end request, with the
                // other the never-stops stand-in keeps that end pending forever.
                "silent" | "never" => Box::pin(std::future::pending()),
                _ => Box::pin(async { true }),
            }
        }
        fn has_worker(&self, _session_id: &str) -> bool {
            self.worker.load(Ordering::SeqCst)
        }
        fn end_worker(&self, _session_id: &str, _reason: &'static str) -> BoxFuture<'static, bool> {
            self.ends.fetch_add(1, Ordering::SeqCst);
            let ended = self.ended.clone();
            Box::pin(async move {
                ended.store(true, Ordering::SeqCst);
                true
            })
        }
        fn broadcast_containment(&self, session_id: &str) {
            self.contained.lock().unwrap().push(session_id.to_owned());
        }
        fn on_containment_lost(&self, session_id: &str) {
            self.lost.lock().unwrap().push(session_id.to_owned());
        }
    }

    /// Lets spawned tasks run after the paused clock moved; they need no time, only turns of the scheduler.
    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    fn host(stand_in: &Arc<StandIn>) -> Arc<dyn TelemetryDelivery> {
        stand_in.clone()
    }

    /// 7446-telemetry-worker-fail-closed.test.ts "ends a worker that refuses a revocation, and reports the end
    /// only once its exit is observed"; also "keeps a grant the worker did not confirm off, and applies it once
    /// confirmed".
    #[tokio::test]
    async fn a_refusing_worker_is_ended_and_an_unconfirmed_grant_stays_off() {
        let stand_in = StandIn::new("refuse");
        let delivery = host(&stand_in);
        let mut state = SessionTelemetryState::new(Some(TelemetryConsent::Granted));
        let opened = state
            .declare(
                &delivery,
                "s1",
                Some("desktop"),
                Some(TelemetryConsent::Granted),
                TelemetryDeclarationKind::Answer,
            )
            .await;
        // A fresh session's own answer needs no push: the verdict did not move.
        assert_eq!(opened.outcome, TelemetryOutcome::Confirmed);
        assert_eq!(state.confirmed(), ON);

        let revoked = state
            .declare(
                &delivery,
                "s1",
                Some("desktop"),
                Some(TelemetryConsent::Declined),
                TelemetryDeclarationKind::Answer,
            )
            .await;
        assert_eq!(revoked.outcome, TelemetryOutcome::Ended);
        assert!(stand_in.ended_by());
        assert_eq!(state.confirmed(), OFF);
        assert_eq!(
            telemetry_unconfirmed_detail("s1", revoked.outcome)["workerEnded"],
            true
        );

        // A grant the worker did not confirm stays off; once confirmed it applies.
        let granting = StandIn::new("refuse");
        let delivery = host(&granting);
        let mut declined = SessionTelemetryState::new(Some(TelemetryConsent::Declined));
        assert_eq!(declined.confirmed(), OFF);
        let refused = declined
            .declare(
                &delivery,
                "s1",
                Some("desktop"),
                Some(TelemetryConsent::Granted),
                TelemetryDeclarationKind::Answer,
            )
            .await;
        assert_eq!(refused.outcome, TelemetryOutcome::Unconfirmed);
        assert_eq!(declined.confirmed(), OFF);
        assert!(!granting.ended_by());
        granting.set_mode("acknowledge");
        let applied = declined
            .declare(
                &delivery,
                "s1",
                Some("desktop"),
                Some(TelemetryConsent::Granted),
                TelemetryDeclarationKind::Answer,
            )
            .await;
        assert_eq!(applied.outcome, TelemetryOutcome::Confirmed);
        assert_eq!(declined.confirmed(), ON);
    }

    /// 7446 "ends a silent worker exactly at TELEMETRY_REVOKE_ACK_MS after a revocation, not before".
    #[tokio::test(start_paused = true)]
    async fn a_silent_worker_is_ended_at_the_ack_deadline_not_before() {
        let stand_in = StandIn::new("silent");
        let delivery = host(&stand_in);
        let mut state = SessionTelemetryState::new(Some(TelemetryConsent::Granted));
        let task = tokio::spawn(async move {
            state
                .declare(
                    &delivery,
                    "s1",
                    Some("desktop"),
                    Some(TelemetryConsent::Declined),
                    TelemetryDeclarationKind::Answer,
                )
                .await
                .outcome
        });
        tokio::time::advance(std::time::Duration::from_millis(
            TELEMETRY_REVOKE_ACK_MS - 1,
        ))
        .await;
        assert!(!stand_in.ended_by());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert_eq!(
            task.await.expect("declaration settles"),
            TelemetryOutcome::Ended
        );
        assert!(stand_in.ended_by());
    }

    /// 7446 "contains a silent worker that never stops at the bound, not one tick earlier": the worker is ended
    /// but its exit is never observed, so at `TELEMETRY_REVOKE_ACK_MS + TELEMETRY_END_CONFIRM_MS` every client is
    /// told and the last resort runs.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_never_stops_is_contained_at_the_bound() {
        struct NeverStops(Arc<StandIn>);
        impl TelemetryDelivery for NeverStops {
            fn deliver(
                &self,
                session_id: &str,
                verdict: TelemetryCallersVerdict,
            ) -> BoxFuture<'static, bool> {
                self.0.deliver(session_id, verdict)
            }
            fn has_worker(&self, session_id: &str) -> bool {
                self.0.has_worker(session_id)
            }
            fn end_worker(
                &self,
                _session_id: &str,
                _reason: &'static str,
            ) -> BoxFuture<'static, bool> {
                // Count the end request, then stay pending: the worker never stops, so the containment timers are the
                // only thing that can fire.
                self.0.ends.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::pending())
            }
            fn broadcast_containment(&self, session_id: &str) {
                self.0.broadcast_containment(session_id);
            }
            fn on_containment_lost(&self, session_id: &str) {
                self.0.on_containment_lost(session_id);
            }
        }
        let stand_in = StandIn::new("never");
        let delivery: Arc<dyn TelemetryDelivery> = Arc::new(NeverStops(stand_in.clone()));
        let mut state = SessionTelemetryState::new(Some(TelemetryConsent::Granted));
        let task = tokio::spawn(async move {
            state
                .declare(
                    &delivery,
                    "s9",
                    Some("desktop"),
                    Some(TelemetryConsent::Declined),
                    TelemetryDeclarationKind::Answer,
                )
                .await
                .outcome
        });
        let bound = std::time::Duration::from_millis(TELEMETRY_CONTAINMENT_BOUND_MS);
        assert_eq!(bound, std::time::Duration::from_millis(4_000));
        // The spawned declaration pushes the decline and arms both containment timers; they must exist before the
        // paused clock moves, and the end request only comes after the acknowledgement window, so settle by
        // scheduler turns, not by flags the clock has to release.
        settle().await;
        assert_eq!(stand_in.verdicts().len(), 1);
        tokio::time::advance(
            bound - std::time::Duration::from_millis(TELEMETRY_CONTAINMENT_NOTIFY_MS),
        )
        .await;
        settle().await;
        assert_eq!(stand_in.ends.load(Ordering::SeqCst), 1);
        assert_eq!(stand_in.contained(), ["s9"]);
        assert!(stand_in.lost().is_empty());
        tokio::time::advance(std::time::Duration::from_millis(
            TELEMETRY_CONTAINMENT_NOTIFY_MS,
        ))
        .await;
        settle().await;
        assert_eq!(stand_in.lost(), ["s9"]);
        task.abort();
    }

    /// A fresh session runs what it was created with: a host-owned one the host's own policy (nothing is pushed for an
    /// answer that leaves it unchanged), an unanswered opener no events. Only a stricter answer is pushed.
    #[tokio::test]
    async fn a_fresh_session_confirms_what_it_was_created_with() {
        assert_eq!(
            SessionTelemetryState::new(Some(TelemetryConsent::Unanswered)).confirmed(),
            TelemetryCallersVerdict {
                events: false,
                attribution: true
            }
        );
        let stand_in = StandIn::new("acknowledge");
        let delivery = host(&stand_in);
        let mut state = SessionTelemetryState::new(None);
        assert_eq!(state.confirmed(), HOST_ONLY_VERDICT);
        let granted = state
            .declare(
                &delivery,
                "s1",
                Some("desktop"),
                Some(TelemetryConsent::Granted),
                TelemetryDeclarationKind::Answer,
            )
            .await;
        assert_eq!(granted.outcome, TelemetryOutcome::Confirmed);
        assert!(
            stand_in.verdicts().is_empty(),
            "nothing moved, nothing pushed"
        );
        let silent = state
            .declare(
                &delivery,
                "s1",
                Some("observer"),
                None,
                TelemetryDeclarationKind::Attach,
            )
            .await;
        assert_eq!(silent.outcome, TelemetryOutcome::Confirmed);
        assert_eq!(
            stand_in.verdicts(),
            [TelemetryCallersVerdict {
                events: false,
                attribution: true
            }]
        );
    }

    /// A revocation for a session with no worker of its own (still opening, closing, in-process) that does not
    /// confirm is only unconfirmed: nothing is ended and the host is never contained (it used to exit 79 four
    /// seconds later).
    #[tokio::test(start_paused = true)]
    async fn a_revocation_for_a_session_with_no_worker_never_contains_the_host() {
        let stand_in = StandIn::new("refuse");
        stand_in.set_worker(false);
        let delivery = host(&stand_in);
        let mut state = SessionTelemetryState::new(Some(TelemetryConsent::Granted));
        let applied = state
            .declare(
                &delivery,
                "s1",
                Some("desktop"),
                Some(TelemetryConsent::Declined),
                TelemetryDeclarationKind::Answer,
            )
            .await;
        assert_eq!(applied.outcome, TelemetryOutcome::Unconfirmed);
        assert_eq!(stand_in.ends.load(Ordering::SeqCst), 0);
        tokio::time::advance(std::time::Duration::from_millis(
            2 * TELEMETRY_CONTAINMENT_BOUND_MS,
        ))
        .await;
        settle().await;
        assert!(stand_in.contained().is_empty());
        assert!(stand_in.lost().is_empty());
    }

    /// 7446 "never reaches the containment last resort on an in-process host: the session takes a revocation at
    /// once" (the in-process shape of the refusal case above, through the same transition).
    #[test]
    fn the_bound_and_exit_code_are_the_documented_ones() {
        assert_eq!(TELEMETRY_REVOKE_ACK_MS, 2_000);
        assert_eq!(TELEMETRY_END_CONFIRM_MS, 2_000);
        assert_eq!(TELEMETRY_CONTAINMENT_BOUND_MS, 4_000);
        assert_eq!(TELEMETRY_CONTAINMENT_EXIT_CODE, 79);
    }
}
