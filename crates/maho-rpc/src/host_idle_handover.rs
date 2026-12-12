//! The conditional idle handover, as the RUNNING host performs it (senpi `host-idle-handover.ts`).
//!
//! `host handoff --when idle` names the generation it means (`if_instance_id`, `if_generation`), the runtime it
//! wants serving (`target_runtime_build_id`) and one `operation_id`. The host owns the operation from then on:
//! it checks it IS the named generation (`stale_generation` otherwise), stops admitting new input (`admits`),
//! waits for its next safe idle point (a long turn delays the handover, it is never aborted for it; but the wait is
//! bounded by [`IDLE_HANDOVER_WAIT_LIMIT_MS`], senpi#7427: a host that is not idle by then abandons the operation as
//! `handover_blocked` with reason `idle_wait_expired` and admits input again, so work that never stops cannot keep the
//! host refusing everything), then starts the successor through the ordinary generation handoff. A successor that does
//! not come up leaves this generation serving and admits input again (`handover_blocked`).
//!
//! A repeated `operation_id` with the same terms answers with the operation that already exists; the same id
//! with other terms is refused (`operation_conflict`). Another id for the same target joins the pending
//! operation; another target is refused (`handover_in_progress`) until the pending operation ends.
use crate::host_launch_spec::HostLifecyclePolicyInput;
use crate::method_effects::{MethodEffect, method_effect};
use futures::future::BoxFuture;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

/// Set on a successor launched by an idle handover: the runtime it must report. A successor that computes
/// another id exits before it listens, so the socket never moves to the wrong runtime.
pub const EXPECTED_RUNTIME_BUILD_ID_ENV: &str = "SENPI_RPC_HOST_EXPECTED_RUNTIME_BUILD_ID";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverState {
    Pending,
    Switching,
    Completed,
    Blocked,
}
impl HandoverState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "handover_pending",
            Self::Switching => "handover_switching",
            Self::Completed => "handover_completed",
            Self::Blocked => "handover_blocked",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoverLaunch {
    pub command: String,
    pub args: Vec<String>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct IdleHandoverRequest {
    pub operation_id: String,
    pub if_instance_id: String,
    pub if_generation: f64,
    pub target_runtime_build_id: String,
    /// How the CLI that asked re-enters its own runtime as a supervisor: the successor runs THAT runtime.
    pub launch: HandoverLaunch,
    pub host_args: Vec<String>,
    /// The complete, already allowlisted daemon environment of the CLI that asked.
    pub env: BTreeMap<String, String>,
    pub policy: Option<HostLifecyclePolicyInput>,
    /// Successor deployment policy only; never enrollment authority.
    pub mcp_presenter_enforcement: Option<bool>,
    /// The agent dir of the CLI that asked; absent from CLIs before #3560. Another dir than the host's is refused.
    pub agent_dir: Option<String>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct HandoverSuccessor {
    pub pid: u32,
    pub instance_id: String,
    pub generation: f64,
    pub runtime_build_id: Option<String>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct HandoverView {
    pub operation_id: String,
    pub state: HandoverState,
    pub target_runtime_build_id: String,
    pub reason: Option<String>,
    pub successor: Option<HandoverSuccessor>,
}
#[derive(Debug, Clone, PartialEq)]
pub enum HandoverAnswer {
    Operation(HandoverView),
    Refused {
        reason: &'static str,
        detail: Option<String>,
    },
}
#[derive(Debug, Clone, PartialEq)]
pub struct HostIdentityView {
    pub instance_id: String,
    pub generation: f64,
    pub runtime_build_id: Option<String>,
}
/// A successor that came up, or the reason it did not.
pub type HandoverOutcome = Result<HandoverSuccessor, String>;

pub type PerformIdleHandover =
    Box<dyn Fn(IdleHandoverRequest) -> BoxFuture<'static, HandoverOutcome> + Send + Sync>;

pub struct HostIdleHandoverOptions {
    pub identity: Box<dyn Fn() -> HostIdentityView + Send + Sync>,
    pub is_idle: Box<dyn Fn() -> bool + Send + Sync>,
    pub perform: PerformIdleHandover,
    /// How often a pending operation re-checks for idle between request settlements.
    pub poll_ms: Option<u64>,
    /// How long a pending operation waits for idle before it is abandoned; [`IDLE_HANDOVER_WAIT_LIMIT_MS`] when absent.
    pub wait_limit_ms: Option<u64>,
    pub log: Option<HandoverLog>,
}

pub type HandoverLog = Box<dyn Fn(&str) + Send + Sync>;
/// Whether the runtime this host runs is still on disk, read anew for each request (senpi#7086).
pub type InstallPresence = Box<dyn Fn() -> Option<bool> + Send + Sync>;

const DEFAULT_POLL_MS: u64 = 200;
/// senpi#7427: a pending handover that has not found an idle point by then is abandoned and admits work again.
pub const IDLE_HANDOVER_WAIT_LIMIT_MS: u64 = 10 * 60_000;

struct Operation {
    request: IdleHandoverRequest,
    view: HandoverView,
}
struct Inner {
    options: HostIdleHandoverOptions,
    operation: Mutex<Option<Operation>>,
    timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    install_present: Mutex<Option<InstallPresence>>,
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone)]
pub struct HostIdleHandover {
    inner: Arc<Inner>,
}
impl HostIdleHandover {
    pub fn new(options: HostIdleHandoverOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                options,
                operation: Mutex::new(None),
                timer: Mutex::new(None),
                install_present: Mutex::new(None),
            }),
        }
    }
    /// How this host reads whether its own install is still on disk: a request for its own build replaces it only when
    /// not (senpi#7086). Without one the install counts as present.
    pub fn set_install_presence(&self, presence: InstallPresence) {
        *lock(&self.inner.install_present) = Some(presence);
    }
    fn install_present(&self) -> Option<bool> {
        lock(&self.inner.install_present)
            .as_ref()
            .and_then(|presence| presence())
    }
    /// The operation this host holds, for `get_protocol_info` and therefore `host status`.
    pub fn view(&self) -> Option<HandoverView> {
        lock(&self.inner.operation)
            .as_ref()
            .map(|operation| operation.view.clone())
    }
    /// False while a handover holds new work back; a blocked one admits again.
    pub fn admits(&self, command_type: &str) -> bool {
        let state = lock(&self.inner.operation)
            .as_ref()
            .map(|operation| operation.view.state);
        state.is_none_or(|state| {
            state == HandoverState::Blocked
                || method_effect(command_type) != Some(MethodEffect::NewWork)
        })
    }
    pub async fn begin(&self, request: IdleHandoverRequest) -> HandoverAnswer {
        {
            let mut guard = lock(&self.inner.operation);
            if let Some(current) = guard.as_ref() {
                if current.view.operation_id == request.operation_id {
                    return if same_terms(&current.request, &request) {
                        HandoverAnswer::Operation(current.view.clone())
                    } else {
                        HandoverAnswer::Refused {
                            reason: "operation_conflict",
                            detail: Some("this operation id names other terms".into()),
                        }
                    };
                }
                if current.view.state != HandoverState::Blocked {
                    return if current.request.target_runtime_build_id
                        == request.target_runtime_build_id
                        && current.request.mcp_presenter_enforcement.unwrap_or(false)
                            == request.mcp_presenter_enforcement.unwrap_or(false)
                    {
                        HandoverAnswer::Operation(current.view.clone())
                    } else {
                        HandoverAnswer::Refused {
                            reason: "handover_in_progress",
                            detail: Some(current.view.operation_id.clone()),
                        }
                    };
                }
            }
            let this = (self.inner.options.identity)();
            if this.instance_id != request.if_instance_id
                || this.generation != request.if_generation
            {
                return HandoverAnswer::Refused {
                    reason: "stale_generation",
                    detail: Some(format!(
                        "this host is {} generation {}",
                        this.instance_id, this.generation
                    )),
                };
            }
            if this.runtime_build_id.as_deref() == Some(request.target_runtime_build_id.as_str())
                && !crate::host_install::install_gone_replaces(self.install_present())
            {
                return HandoverAnswer::Refused {
                    reason: "already_current",
                    detail: this.runtime_build_id,
                };
            }
            let view = HandoverView {
                operation_id: request.operation_id.clone(),
                state: HandoverState::Pending,
                target_runtime_build_id: request.target_runtime_build_id.clone(),
                reason: None,
                successor: None,
            };
            *guard = Some(Operation {
                request: request.clone(),
                view,
            });
        }
        self.log(&format!(
            "handover {} pending: no new work is admitted",
            request.operation_id
        ));
        if self.idle_now() {
            self.switch_over().await;
        } else {
            let this = self.clone();
            let period =
                Duration::from_millis(self.inner.options.poll_ms.unwrap_or(DEFAULT_POLL_MS).max(1));
            let limit_ms = self
                .inner
                .options
                .wait_limit_ms
                .unwrap_or(IDLE_HANDOVER_WAIT_LIMIT_MS);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(limit_ms);
            let task = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(period);
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {}
                        () = tokio::time::sleep_until(deadline) => {
                            this.abandon(limit_ms);
                            return;
                        }
                    }
                    if this.is_pending() && this.idle_now() {
                        this.switch_over().await;
                        return;
                    }
                    if !this.is_pending() {
                        return;
                    }
                }
            });
            if let Some(previous) = lock(&self.inner.timer).replace(task) {
                previous.abort();
            }
        }
        match self.view() {
            Some(view) => HandoverAnswer::Operation(view),
            None => HandoverAnswer::Refused {
                reason: "handover_in_progress",
                detail: None,
            },
        }
    }
    /// Re-checks a pending operation; the host calls it whenever a request settles.
    pub fn observe(&self) {
        if self.is_pending() && self.idle_now() {
            let this = self.clone();
            tokio::spawn(async move {
                this.switch_over().await;
            });
        }
    }
    pub fn dispose(&self) {
        self.stop_timer();
    }
    fn is_pending(&self) -> bool {
        lock(&self.inner.operation)
            .as_ref()
            .is_some_and(|operation| operation.view.state == HandoverState::Pending)
    }
    fn idle_now(&self) -> bool {
        (self.inner.options.is_idle)()
    }
    fn log(&self, line: &str) {
        if let Some(log) = &self.inner.options.log {
            log(line);
        }
    }
    async fn switch_over(&self) {
        let request = {
            let mut guard = lock(&self.inner.operation);
            let Some(operation) = guard
                .as_mut()
                .filter(|operation| operation.view.state == HandoverState::Pending)
            else {
                return;
            };
            operation.view.state = HandoverState::Switching;
            operation.request.clone()
        };
        self.stop_timer();
        let outcome = (self.inner.options.perform)(request).await;
        let line = {
            let mut guard = lock(&self.inner.operation);
            let Some(operation) = guard.as_mut() else {
                return;
            };
            match outcome {
                Ok(successor) => {
                    operation.view.state = HandoverState::Completed;
                    operation.view.successor = Some(successor);
                }
                Err(reason) => {
                    operation.view.state = HandoverState::Blocked;
                    operation.view.reason = Some(reason);
                }
            }
            format!(
                "handover {} {}",
                operation.view.operation_id,
                operation.view.state.as_str()
            )
        };
        self.log(&line);
    }
    /// Nothing was handed over and nothing was held by the switch, so the host only admits work again (senpi#7427).
    /// The wait task that called this is ending: its slot is cleared so the next `begin` starts from an empty slot
    /// rather than replacing (and aborting) a finished handle - either way no stale task outlives a new operation.
    /// The slot is cleared while the operation lock is held: a `begin` takes the Blocked state only through that lock,
    /// so the handle cleared here is always this task's own, never a new operation's.
    fn abandon(&self, limit_ms: u64) {
        let line = {
            let mut guard = lock(&self.inner.operation);
            let Some(operation) = guard
                .as_mut()
                .filter(|operation| operation.view.state == HandoverState::Pending)
            else {
                return;
            };
            operation.view.state = HandoverState::Blocked;
            operation.view.reason = Some(format!(
                "idle_wait_expired: the host found no idle point within {limit_ms} ms; it keeps serving and admits new work"
            ));
            drop(lock(&self.inner.timer).take());
            format!(
                "handover {} {}: idle_wait_expired",
                operation.view.operation_id,
                operation.view.state.as_str()
            )
        };
        self.log(&line);
    }
    fn stop_timer(&self) {
        if let Some(task) = lock(&self.inner.timer).take() {
            task.abort();
        }
    }
}
fn same_terms(a: &IdleHandoverRequest, b: &IdleHandoverRequest) -> bool {
    a.target_runtime_build_id == b.target_runtime_build_id
        && a.mcp_presenter_enforcement.unwrap_or(false)
            == b.mcp_presenter_enforcement.unwrap_or(false)
        && a.if_instance_id == b.if_instance_id
        && a.if_generation == b.if_generation
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    fn request(operation: &str, target: &str) -> IdleHandoverRequest {
        IdleHandoverRequest {
            operation_id: operation.into(),
            if_instance_id: "i".into(),
            if_generation: 1.,
            target_runtime_build_id: target.into(),
            launch: HandoverLaunch {
                command: "senpi".into(),
                args: vec![],
            },
            host_args: vec![],
            env: BTreeMap::new(),
            policy: None,
            mcp_presenter_enforcement: None,
            agent_dir: None,
        }
    }
    fn successor() -> HandoverSuccessor {
        HandoverSuccessor {
            pid: 9,
            instance_id: "next".into(),
            generation: 2.,
            runtime_build_id: Some("new".into()),
        }
    }
    fn handover(idle: Arc<AtomicBool>, outcome: HandoverOutcome) -> HostIdleHandover {
        HostIdleHandover::new(HostIdleHandoverOptions {
            identity: Box::new(|| HostIdentityView {
                instance_id: "i".into(),
                generation: 1.,
                runtime_build_id: Some("old".into()),
            }),
            is_idle: Box::new(move || idle.load(Ordering::SeqCst)),
            perform: Box::new(move |_| {
                let outcome = outcome.clone();
                Box::pin(async move { outcome })
            }),
            poll_ms: Some(3_600_000),
            wait_limit_ms: None,
            log: None,
        })
    }
    #[test]
    fn resume_session_is_new_work_and_everything_else_stays_admitted() {
        assert_eq!(method_effect("resume_session"), Some(MethodEffect::NewWork));
        let held = handover(Arc::new(AtomicBool::new(false)), Ok(successor()));
        assert!(held.admits("resume_session"));
    }
    #[tokio::test]
    async fn an_idle_host_switches_at_once_and_a_repeated_id_answers_the_same_operation() {
        let host = handover(Arc::new(AtomicBool::new(true)), Ok(successor()));
        let HandoverAnswer::Operation(view) = host.begin(request("op", "new")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Completed);
        assert_eq!(view.successor, Some(successor()));
        assert_eq!(
            host.begin(request("op", "new")).await,
            HandoverAnswer::Operation(view)
        );
        assert!(matches!(
            host.begin(request("op", "other")).await,
            HandoverAnswer::Refused {
                reason: "operation_conflict",
                ..
            }
        ));
    }
    #[tokio::test]
    async fn a_busy_host_holds_new_work_back_until_observe_finds_it_idle() {
        let idle = Arc::new(AtomicBool::new(false));
        let host = handover(idle.clone(), Ok(successor()));
        let HandoverAnswer::Operation(view) = host.begin(request("op", "new")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Pending);
        assert!(
            !host.admits("prompt") && !host.admits("resume_session") && host.admits("get_state")
        );
        assert!(matches!(
            host.begin(request("other", "elsewhere")).await,
            HandoverAnswer::Refused {
                reason: "handover_in_progress",
                ..
            }
        ));
        idle.store(true, Ordering::SeqCst);
        host.observe();
        let wait = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if host
                    .view()
                    .is_some_and(|view| view.state == HandoverState::Completed)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        });
        wait.await
            .unwrap_or_else(|_| panic!("handover never completed"));
        host.dispose();
    }
    #[tokio::test]
    async fn a_failed_successor_blocks_and_admits_input_again_and_stale_or_current_is_refused() {
        let host = handover(
            Arc::new(AtomicBool::new(true)),
            Err("successor_unavailable: x".into()),
        );
        let HandoverAnswer::Operation(view) = host.begin(request("op", "new")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Blocked);
        assert_eq!(view.reason.as_deref(), Some("successor_unavailable: x"));
        assert!(host.admits("prompt"));
        let fresh = handover(Arc::new(AtomicBool::new(true)), Ok(successor()));
        let mut stale = request("op2", "new");
        stale.if_generation = 7.;
        assert!(matches!(
            fresh.begin(stale).await,
            HandoverAnswer::Refused {
                reason: "stale_generation",
                ..
            }
        ));
        assert!(matches!(
            fresh.begin(request("op3", "old")).await,
            HandoverAnswer::Refused {
                reason: "already_current",
                ..
            }
        ));
    }

    /// Lets the spawned wait task run after the paused clock moved; it needs no time, only turns of the scheduler.
    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    // senpi#7427: a host that never goes idle abandons the pending handover at the wait limit, as `handover_blocked`
    // with `idle_wait_expired`, admits new work again, and never performs the switch.
    #[tokio::test(start_paused = true)]
    async fn a_pending_handover_is_blocked_at_the_wait_limit_and_admits_work_again() {
        let performed = Arc::new(AtomicBool::new(false));
        let seen = performed.clone();
        let host = HostIdleHandover::new(HostIdleHandoverOptions {
            identity: Box::new(|| HostIdentityView {
                instance_id: "i".into(),
                generation: 1.,
                runtime_build_id: Some("old".into()),
            }),
            is_idle: Box::new(|| false),
            perform: Box::new(move |_| {
                seen.store(true, Ordering::SeqCst);
                Box::pin(async { Err("unexpected".to_owned()) })
            }),
            poll_ms: Some(3_600_000),
            wait_limit_ms: None,
            log: None,
        });
        let HandoverAnswer::Operation(view) = host.begin(request("op-7427", "new")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Pending);
        assert!(!host.admits("prompt"));

        tokio::time::advance(Duration::from_millis(IDLE_HANDOVER_WAIT_LIMIT_MS - 1)).await;
        settle().await;
        assert_eq!(
            host.view().map(|view| view.state),
            Some(HandoverState::Pending)
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        let view = host.view().expect("operation");
        assert_eq!(view.operation_id, "op-7427");
        assert_eq!(view.state, HandoverState::Blocked);
        assert!(
            view.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("idle_wait_expired"))
        );
        assert!(host.admits("prompt") && host.admits("wake"));
        assert!(!performed.load(Ordering::SeqCst));

        // An abandoned handover leaves room for another operation, taken as a new pending one - and the second
        // operation gets its own deadline: left untimed it would stay pending past the limit forever.
        let HandoverAnswer::Operation(again) = host.begin(request("op-7427-again", "new")).await
        else {
            panic!("refused")
        };
        assert_eq!(
            (again.operation_id.as_str(), again.state),
            ("op-7427-again", HandoverState::Pending)
        );
        assert!(!host.admits("prompt"));
        tokio::time::advance(Duration::from_millis(IDLE_HANDOVER_WAIT_LIMIT_MS)).await;
        settle().await;
        let view = host.view().expect("operation");
        assert_eq!(view.operation_id, "op-7427-again");
        assert_eq!(view.state, HandoverState::Blocked);
        assert!(
            view.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("idle_wait_expired"))
        );
        assert!(host.admits("prompt") && host.admits("wake"));
        assert!(!performed.load(Ordering::SeqCst));
        host.dispose();
    }

    // senpi#7086: a request for this host's own build is refused already_current while the serving install is present,
    // and hands over (at the idle point) once that install is gone.
    #[tokio::test]
    async fn the_same_build_replaces_this_host_only_once_its_install_is_gone() {
        let present = handover(Arc::new(AtomicBool::new(true)), Ok(successor()));
        present.set_install_presence(Box::new(|| Some(true)));
        assert!(matches!(
            present.begin(request("op", "old")).await,
            HandoverAnswer::Refused {
                reason: "already_current",
                ..
            }
        ));
        assert!(present.admits("prompt"));

        let gone = handover(Arc::new(AtomicBool::new(true)), Ok(successor()));
        gone.set_install_presence(Box::new(|| Some(false)));
        let HandoverAnswer::Operation(view) = gone.begin(request("op", "old")).await else {
            panic!("a gone install was not replaced")
        };
        assert_eq!(view.state, HandoverState::Completed);

        let failed = handover(
            Arc::new(AtomicBool::new(true)),
            Err("successor_unavailable: exited".into()),
        );
        failed.set_install_presence(Box::new(|| Some(false)));
        let HandoverAnswer::Operation(view) = failed.begin(request("op", "old")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Blocked);
        assert!(failed.admits("prompt"));
    }
}
