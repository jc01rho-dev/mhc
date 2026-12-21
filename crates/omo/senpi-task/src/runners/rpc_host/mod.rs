//! Host RPC adapters (`runners/rpc-host.ts` and `rpc-host/`).
pub type AdmitCallback =
    Arc<dyn Fn(&crate::runners::types::RpcRunnerSpec) -> Result<(), HostError> + Send + Sync>;
pub mod durable_json;
pub mod handle;
pub mod handle_heartbeat;
pub mod handle_listeners;
pub mod handle_port;
pub mod handle_recovery;
pub mod handle_session_identity;
pub mod handle_teardown;
pub mod host_command_dispatch;
pub mod host_unavailable;
pub mod host_warmup;
pub mod open_session;
pub mod own_endpoint;
pub mod reattach_port;
pub mod session_client_connection;
pub mod session_client_opening;
pub mod session_close_proof;
pub mod session_context;
pub mod session_open;
pub mod session_role;
pub mod session_wire;
pub mod store_index;
pub mod task_parent_wire;
pub mod unresponsive_close;
use crate::host::HostError;
pub use host_unavailable::{HostUnavailableError, HostUnavailableReason};
pub use session_open::HostSessionOpenError;
use std::sync::Arc;

/// senpi `RpcHostRunner.delegate` (omo#8975): whether a start failure is a host refusal that allows the child to run
/// as its own isolated process instead.
pub fn allows_isolation_fallback(error: &crate::manager::types::ManagedRunnerError) -> bool {
    matches!(
        error,
        crate::manager::types::ManagedRunnerError::HostSessionOpen(
            HostSessionOpenError::HostUnavailable(unavailable)
        ) if unavailable.fallback_allowed
    )
}

/// senpi `RpcHostRunner.delegate`'s warning for a host refusal that sends a child to its own isolated process: one
/// warning per reason across the process, so every later fallback of the same kind stays quiet.
pub fn warn_isolation_fallback(error: &crate::manager::types::ManagedRunnerError) {
    let crate::manager::types::ManagedRunnerError::HostSessionOpen(
        HostSessionOpenError::HostUnavailable(unavailable),
    ) = error
    else {
        return;
    };
    static WARNED: std::sync::Mutex<Vec<HostUnavailableReason>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if warned.contains(&unavailable.reason) {
        return;
    }
    warned.push(unavailable.reason);
    eprintln!(
        "task host refused the child ({}); running it in its own isolated process: {}",
        unavailable.reason.as_str(),
        unavailable.detail
    );
}
pub type OpenHostSession = Arc<
    dyn Fn(
            &crate::runners::types::RpcRunnerSpec,
            session_context::ChildSessionContext,
        ) -> Result<
            (
                Arc<dyn handle_port::HostSessionPort>,
                open_session::OpenedHostSession,
                Arc<dyn Fn() -> crate::runners::RunnerOutcome + Send + Sync>,
            ),
            HostSessionOpenError,
        > + Send
        + Sync,
>;

/// Manager-facing adapter; the assembly supplies the live authenticated session opener.
pub struct ConfiguredRpcHostRunner {
    pub runner: RpcHostRunner,
    /// Store-index admission is a precondition of opening any hosted child.
    pub admit: AdmitCallback,
    pub open: OpenHostSession,
}
impl crate::manager::runner::RpcRunnerLike for ConfiguredRpcHostRunner {
    fn start(
        &self,
        spec: &crate::runners::types::RpcRunnerSpec,
    ) -> Result<
        Arc<dyn crate::manager::child_handle::ManagedChildHandle>,
        crate::runners::RunnerFailure,
    > {
        (self.admit)(spec).map_err(|error| {
            crate::runners::RunnerFailure::new(
                crate::runners::RunnerFailureKind::SessionCreateFailed,
                error.to_string(),
            )
        })?;
        self.runner
            .start(spec, |spec, context| (self.open)(spec, context))
            .map(|handle| handle as Arc<dyn crate::manager::child_handle::ManagedChildHandle>)
            .map_err(|error| {
                crate::runners::RunnerFailure::new(
                    crate::runners::RunnerFailureKind::SessionCreateFailed,
                    error.to_string(),
                )
            })
    }
    fn wait_for_teardown_settlement(&self) -> Result<(), crate::runners::RunnerFailure> {
        self.runner.settle_teardowns().map_err(|error| {
            crate::runners::RunnerFailure::new(
                crate::runners::RunnerFailureKind::ChildTurnFailed,
                error.to_string(),
            )
        })
    }
}

pub struct RpcHostRunner {
    pub opener: session_open::HostSessionOpener,
    pub settle_fallback: Arc<dyn Fn() -> Result<(), HostError> + Send + Sync>,
}
impl RpcHostRunner {
    pub fn start(
        &self,
        spec: &crate::runners::types::RpcRunnerSpec,
        open: impl FnOnce(
            &crate::runners::types::RpcRunnerSpec,
            session_context::ChildSessionContext,
        ) -> Result<
            (
                std::sync::Arc<dyn handle_port::HostSessionPort>,
                open_session::OpenedHostSession,
                std::sync::Arc<dyn Fn() -> crate::runners::RunnerOutcome + Send + Sync>,
            ),
            HostSessionOpenError,
        >,
    ) -> Result<std::sync::Arc<handle::HostSessionHandle>, HostSessionOpenError> {
        let (client, opened, outcome) = open(spec, session_context::build_child_context(spec))?;
        let pin = spec
            .model
            .as_deref()
            .and_then(|reference| reference.split_once('/'))
            .map(|(provider, id)| {
                crate::runners::pinned_model_equivalence::CatalogModelIdentity::new(provider, id)
            });
        let opened =
            open_session::open_task_host_session(client.clone(), opened, pin.as_ref(), spec)?;
        let attached = opened.attached;
        let input_store = spec.task_store_dir.as_ref().map(|dir| {
            crate::store::TaskRecordStore::new(&crate::store::StateDirConfig {
                project_dir: std::path::PathBuf::from(&spec.cwd),
                task_state_dir: Some(std::path::PathBuf::from(dir)),
            })
        });
        let handle = handle::create_host_session_handle_with_inputs(
            spec.task_id.clone(),
            client,
            opened,
            outcome,
            input_store,
        );
        if attached {
            Ok(handle)
        } else {
            self.opener
                .start_initial_prompt(handle, &spec.prompt)
                .map_err(HostSessionOpenError::from)
        }
    }

    pub fn settle_teardowns(&self) -> Result<(), HostError> {
        let opened = self.opener.settle_teardowns();
        let fallback = (self.settle_fallback)();
        opened.and(fallback)
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use crate::manager::types::ManagedRunnerError;

    fn refusal(fallback_allowed: bool) -> ManagedRunnerError {
        ManagedRunnerError::HostSessionOpen(HostSessionOpenError::HostUnavailable(
            HostUnavailableError::new(
                HostUnavailableReason::ProfileIsolationUnmet,
                fallback_allowed,
                "/rpc/shards/p-1.sock discovers extensions",
            ),
        ))
    }

    // omo#8975: only a refusal that allows it sends the child to its own isolated process.
    #[test]
    fn only_a_refusal_that_allows_fallback_sends_the_child_to_its_own_process() {
        assert!(allows_isolation_fallback(&refusal(true)));
        assert!(!allows_isolation_fallback(&refusal(false)));
        assert!(!allows_isolation_fallback(
            &ManagedRunnerError::HostSessionOpen(HostSessionOpenError::Host {
                message: "own_host_unreachable".into(),
            },)
        ));
        assert!(!allows_isolation_fallback(&ManagedRunnerError::Other(
            "host_busy".into()
        )));
    }
}
