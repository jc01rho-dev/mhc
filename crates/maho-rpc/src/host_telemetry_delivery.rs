//! How a [`HostCore`](crate::multi_session_host::HostCore) hands a telemetry verdict to its sessions
//! (senpi#7446): in-process sessions take it synchronously through their runtime, worker sessions acknowledge it
//! over their worker protocol, and a worker that cannot be proven to run a stricter policy is ended.
use crate::session_router_telemetry::{
    RPC_ERROR_TELEMETRY_UPDATE_UNCONFIRMED, TELEMETRY_CONTAINMENT_EXIT_CODE,
    TELEMETRY_END_CONFIRM_MS, TelemetryDelivery, TelemetryOutcome, exit_for_telemetry_containment,
};
use futures::future::BoxFuture;
use maho_core::telemetry_consent::TelemetryCallersVerdict;
use std::sync::Arc;

/// The host's exit behaviour when a worker told to stop was not seen to stop: by default the process ends
/// (`exitForTelemetryContainment`); a test injects an observer instead (senpi `onTelemetryContainmentLost`).
/// What a host does when it cannot see a revoked worker stop: by default the process ends.
pub type ContainmentObserver = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
pub struct TelemetryContainment {
    pub observer: Option<ContainmentObserver>,
}

/// How the host pushes a verdict to one session and observes the end of a worker it ends.
pub struct HostTelemetryDelivery {
    core: std::sync::Weak<crate::multi_session_host::HostCore>,
    containment: Arc<TelemetryContainment>,
}

impl HostTelemetryDelivery {
    pub fn new(
        core: std::sync::Weak<crate::multi_session_host::HostCore>,
        containment: Arc<TelemetryContainment>,
    ) -> Self {
        Self { core, containment }
    }

    /// The named session's worker client, when it runs in one.
    fn worker(
        &self,
        session_id: &str,
    ) -> Option<Arc<crate::session_worker_client::SessionWorkerClient>> {
        let core = self.core.upgrade()?;
        core.workers
            .as_ref()
            .and_then(|workers| workers.worker(session_id))
    }
}

impl TelemetryDelivery for HostTelemetryDelivery {
    fn deliver(
        &self,
        session_id: &str,
        verdict: TelemetryCallersVerdict,
    ) -> BoxFuture<'static, bool> {
        let core = self.core.clone();
        let session_id = session_id.to_owned();
        let worker = self.worker(&session_id);
        Box::pin(async move {
            if let Some(worker) = worker {
                return worker.set_telemetry_callers(verdict).await.is_ok();
            }
            let Some(core) = core.upgrade() else {
                return false;
            };
            let runtime = {
                let registry = core.registry.lock().await;
                registry
                    .get(&session_id)
                    .and_then(|entry| entry.runtime.clone())
            };
            match runtime {
                Some(runtime) => {
                    runtime.session().set_telemetry_callers(verdict);
                    true
                }
                None => false,
            }
        })
    }

    fn has_worker(&self, session_id: &str) -> bool {
        self.worker(session_id).is_some()
    }

    fn end_worker(&self, session_id: &str, reason: &'static str) -> BoxFuture<'static, bool> {
        let worker = self.worker(session_id);
        Box::pin(async move {
            match worker {
                Some(worker) => {
                    worker.fail_closed(reason);
                    tokio::time::timeout(
                        std::time::Duration::from_millis(TELEMETRY_END_CONFIRM_MS),
                        worker.wait_exited(),
                    )
                    .await
                    .is_ok()
                }
                None => false,
            }
        })
    }

    fn broadcast_containment(&self, session_id: &str) {
        if let Some(core) = self.core.upgrade() {
            core.broadcast_record(&serde_json::json!({
                "type": "host_telemetry_containment",
                "sessionId": session_id,
                "exitCode": TELEMETRY_CONTAINMENT_EXIT_CODE,
            }));
        }
    }

    fn on_containment_lost(&self, session_id: &str) {
        match &self.containment.observer {
            Some(observer) => observer(session_id),
            None => exit_for_telemetry_containment(session_id),
        }
    }
}

/// The refusal an unconfirmed telemetry answer gets (senpi `telemetryUnconfirmed`): a typed
/// `telemetry_update_unconfirmed` with whether the worker's end was observed.
pub fn telemetry_unconfirmed_refusal(
    session_id: &str,
    outcome: TelemetryOutcome,
) -> (&'static str, serde_json::Value) {
    (
        RPC_ERROR_TELEMETRY_UPDATE_UNCONFIRMED,
        crate::session_router_telemetry::telemetry_unconfirmed_detail(session_id, outcome),
    )
}
