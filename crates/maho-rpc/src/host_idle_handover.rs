//! The conditional idle handover, as the RUNNING host performs it (senpi `host-idle-handover.ts`).
//!
//! `host handoff --when idle` names the generation it means (`if_instance_id`, `if_generation`), the runtime it
//! wants serving (`target_runtime_build_id`) and one `operation_id`. The host owns the operation from then on,
//! because only it outlives the CLI call:
//!
//! 1. it checks, before anything else, that it IS the named generation (`stale_generation` otherwise);
//! 2. it starts the successor at once (`handover_switching`) through the ordinary generation handoff, whatever its
//!    sessions are doing (senpi#8345, oh-my-openagent#10091): the successor is proven on the public socket first, so
//!    every new connection, and with it all new work, lands on the successor from then on. Nothing is refused for
//!    the handover: a session this generation still runs keeps its prompts, steering and queued input here until it
//!    settles. A successor that does not come up leaves this generation serving (`handover_blocked { reason }`);
//! 3. once the successor serves (`handover_completed`) this generation drains exactly like any generation handoff:
//!    each session parks as its turn settles, for its client (or, retained, for the successor) to reopen by path, so a
//!    session runs on one generation at a time. The drain's bound is the handoff grace: it is recorded and ends no
//!    turn.
//!
//! A repeated `operation_id` with the same terms answers with the operation that already exists, whatever its state;
//! the same id with other terms is refused (`operation_conflict`). Another id for the same target joins the
//! operation and is answered with ITS id; another target is refused (`handover_in_progress`) unless the operation is
//! blocked.
use crate::host_launch_spec::HostLifecyclePolicyInput;
use futures::future::BoxFuture;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};

/// Set on a successor launched by an idle handover: the runtime it must report. A successor that computes
/// another id exits before it listens, so the socket never moves to the wrong runtime.
pub const EXPECTED_RUNTIME_BUILD_ID_ENV: &str =
    maho_tools::env_scrub::HOST_EXPECTED_RUNTIME_BUILD_ID_ENV;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverState {
    Switching,
    Completed,
    Blocked,
}
impl HandoverState {
    pub fn as_str(self) -> &'static str {
        match self {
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
    pub perform: PerformIdleHandover,
    pub log: Option<HandoverLog>,
}

pub type HandoverLog = Box<dyn Fn(&str) + Send + Sync>;
/// Whether the runtime this host runs is still on disk, read anew for each request (senpi#7086).
pub type InstallPresence = Box<dyn Fn() -> Option<bool> + Send + Sync>;

struct Operation {
    request: IdleHandoverRequest,
    view: HandoverView,
}
struct Inner {
    options: HostIdleHandoverOptions,
    operation: Mutex<Option<Operation>>,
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
                state: HandoverState::Switching,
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
            "handover {} switching: starting the successor while this host serves",
            request.operation_id
        ));
        let operation_id = request.operation_id.clone();
        let outcome = (self.inner.options.perform)(request).await;
        let (view, line) = {
            let mut guard = lock(&self.inner.operation);
            let Some(operation) = guard.as_mut() else {
                return HandoverAnswer::Refused {
                    reason: "handover_in_progress",
                    detail: Some(operation_id),
                };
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
            let line = format!(
                "handover {} {}",
                operation.view.operation_id,
                operation.view.state.as_str()
            );
            (operation.view.clone(), line)
        };
        self.log(&line);
        HandoverAnswer::Operation(view)
    }
    fn log(&self, line: &str) {
        if let Some(log) = &self.inner.options.log {
            log(line);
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
    use std::time::Duration;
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
    fn identity() -> HostIdentityView {
        HostIdentityView {
            instance_id: "i".into(),
            generation: 1.,
            runtime_build_id: Some("old".into()),
        }
    }
    fn handover(outcome: HandoverOutcome) -> HostIdleHandover {
        HostIdleHandover::new(HostIdleHandoverOptions {
            identity: Box::new(identity),
            perform: Box::new(move |_| {
                let outcome = outcome.clone();
                Box::pin(async move { outcome })
            }),
            log: None,
        })
    }
    #[tokio::test]
    async fn the_successor_starts_at_once_and_a_repeated_id_answers_the_same_operation() {
        let host = handover(Ok(successor()));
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
    // senpi#8345: the switch does not wait for an idle point; while the successor is being proven the operation is
    // `handover_switching`, another id for the same target joins it and another target is refused.
    #[tokio::test]
    async fn the_successor_is_started_before_any_idle_point_and_joiners_wait_on_the_same_operation()
    {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let host = HostIdleHandover::new(HostIdleHandoverOptions {
            identity: Box::new(identity),
            perform: Box::new({
                let started = Arc::clone(&started);
                let release = Arc::clone(&release);
                move |_| {
                    let started = Arc::clone(&started);
                    let release = Arc::clone(&release);
                    Box::pin(async move {
                        started.notify_one();
                        release.notified().await;
                        Ok(successor())
                    })
                }
            }),
            log: None,
        });
        let running = tokio::spawn({
            let host = host.clone();
            async move { host.begin(request("op", "new")).await }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the successor was never started");
        assert_eq!(
            host.view().map(|view| view.state),
            Some(HandoverState::Switching)
        );
        assert!(matches!(
            host.begin(request("joiner", "new")).await,
            HandoverAnswer::Operation(view) if view.operation_id == "op"
        ));
        assert!(matches!(
            host.begin(request("other", "elsewhere")).await,
            HandoverAnswer::Refused {
                reason: "handover_in_progress",
                ..
            }
        ));
        release.notify_one();
        let HandoverAnswer::Operation(view) = tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("the handover never completed")
            .expect("begin panicked")
        else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Completed);
        assert_eq!(view.successor, Some(successor()));
    }
    #[tokio::test]
    async fn a_failed_successor_blocks_and_leaves_room_for_another_operation_and_stale_or_current_is_refused()
     {
        let host = handover(Err("successor_unavailable: x".into()));
        let HandoverAnswer::Operation(view) = host.begin(request("op", "new")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Blocked);
        assert_eq!(view.reason.as_deref(), Some("successor_unavailable: x"));
        let HandoverAnswer::Operation(retry) = host.begin(request("op-retry", "elsewhere")).await
        else {
            panic!("a blocked operation kept the host from starting another")
        };
        assert_eq!(retry.operation_id, "op-retry");
        let fresh = handover(Ok(successor()));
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

    // senpi#7086: a request for this host's own build is refused already_current while the serving install is present,
    // and hands over once that install is gone.
    #[tokio::test]
    async fn the_same_build_replaces_this_host_only_once_its_install_is_gone() {
        let present = handover(Ok(successor()));
        present.set_install_presence(Box::new(|| Some(true)));
        assert!(matches!(
            present.begin(request("op", "old")).await,
            HandoverAnswer::Refused {
                reason: "already_current",
                ..
            }
        ));

        let gone = handover(Ok(successor()));
        gone.set_install_presence(Box::new(|| Some(false)));
        let HandoverAnswer::Operation(view) = gone.begin(request("op", "old")).await else {
            panic!("a gone install was not replaced")
        };
        assert_eq!(view.state, HandoverState::Completed);

        let failed = handover(Err("successor_unavailable: exited".into()));
        failed.set_install_presence(Box::new(|| Some(false)));
        let HandoverAnswer::Operation(view) = failed.begin(request("op", "old")).await else {
            panic!("refused")
        };
        assert_eq!(view.state, HandoverState::Blocked);
    }
}
