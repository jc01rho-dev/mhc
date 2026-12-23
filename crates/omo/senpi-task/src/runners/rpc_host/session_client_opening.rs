//! `rpc-host/session-client-opening.ts` + the `spawnedBy` half of `session-transport.ts`
//! (`HostSessionOpenInput.spawnedBy` / `toWireOpen`) and `open-session.ts` (`rpcChildAncestry`).
//!
//! The mhc assembly builds the `open_session` JSON itself (maho-cli `task_host.rs`); it calls
//! [`with_spawned_by`] on that request with the host's `get_protocol_info` engine version, and binds
//! the connection it dialed through the [`BindClient`] its owner handed it.

use std::sync::Arc;

use serde_json::Value;

use super::host_command_dispatch::HostRpcClient;
use super::session_wire::host_session_detached_error;
use crate::host::HostError;
use crate::runners::child_ancestry::rpc_child_ancestry;
use crate::runners::engine_spawned_by::{
    PROVIDER_REFUSAL_MIN_ENGINE_VERSION, engine_accepts_spawned_by,
    engine_refuses_provider_requests_at,
};
use crate::runners::types::RpcRunnerSpec;

/// `SessionOpeningPorts.bindClient`: an open hands the connection it has just dialed to its owner.
/// `false` means the owner was released while that connection was still dialing: the open must stop
/// the connection and end with [`released_while_dialing`]. `None` unbinds after a failed open.
pub type BindClient = Arc<dyn Fn(Option<Arc<dyn HostRpcClient>>) -> bool + Send + Sync>;

/// `HostSessionDetachedError("open_session")`: how an open ends once its owner was released.
pub fn released_while_dialing() -> HostError {
    host_session_detached_error("open_session")
}

/// Adds ancestry when the host proves support by version or its native capability.
/// Returns whether the field was sent.
pub fn with_spawned_by(
    request: &mut Value,
    spec: &RpcRunnerSpec,
    host_engine_version: Option<&str>,
    native_provider_refusal: bool,
    socket: &str,
) -> bool {
    let Some(spawned_by) = rpc_child_ancestry(spec) else {
        return false;
    };
    if !native_provider_refusal && !engine_accepts_spawned_by(host_engine_version) {
        utils::logger::log(
            "senpi-task host engine does not accept spawnedBy; opening the child without ancestry",
            Some(&serde_json::json!({"socket": socket, "engineVersion": host_engine_version})),
        );
        return false;
    }
    request["spawnedBy"] = serde_json::json!(spawned_by);
    true
}

/// Like [`with_spawned_by`], failing closed when `spec.require_ancestry` is set and the host cannot record
/// ancestry (omo#16403), or cannot prove by engine version or native capability that it enforces provider
/// refusals (omo#10378, #16617).
pub fn require_spawned_by(
    request: &mut Value,
    spec: &RpcRunnerSpec,
    host_engine_version: Option<&str>,
    native_provider_refusal: bool,
    socket: &str,
) -> Result<bool, crate::runners::in_process::runner_error::RunnerError> {
    let sent = with_spawned_by(
        request,
        spec,
        host_engine_version,
        native_provider_refusal,
        socket,
    );
    if !spec.require_ancestry {
        return Ok(sent);
    }
    if !sent {
        let detail = if rpc_child_ancestry(spec).is_none() {
            "this launch has no parent or root session ID to record as spawnedBy".to_string()
        } else {
            format!(
                "the task host engine ({}) does not accept spawnedBy",
                host_engine_version.unwrap_or("unknown")
            )
        };
        return Err(crate::provider_request_gate::ancestry_unrecorded_refusal(
            &detail,
        ));
    }
    if !native_provider_refusal && !engine_refuses_provider_requests_at(host_engine_version) {
        return Err(crate::provider_request_gate::engine_cannot_enforce_refusal(
            &format!(
                "the task host engine ({}) cannot prove support for senpi {PROVIDER_REFUSAL_MIN_ENGINE_VERSION}",
                host_engine_version.unwrap_or("unknown")
            ),
        ));
    }
    Ok(sent)
}

/// `assertHostUsable(info, retryFallback)` (omo #12759): under the designated-chain-only policy a host
/// that does not advertise `retry_fallback_profile` would run the child on its own fallback settings, so
/// it is refused as incompatible, naming the child's designated models.
pub fn designated_chain_host_refusal(
    capabilities: &Value,
    model: &str,
    fallback_models: &[String],
) -> Option<String> {
    let advertised = capabilities
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item == "retry_fallback_profile"));
    (!advertised).then(|| {
        format!(
            "missing retry_fallback_profile; the child's designated models ({}) cannot be held to on this host",
            crate::runners::designated_fallback_profile::designated_chain_text(model, fallback_models)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // rpc-host-retry-fallback.test.ts (#12759): an older host is refused naming every designated model.
    #[test]
    fn a_host_without_retry_fallback_profile_is_refused_naming_the_designated_models() {
        let chain = vec!["openai/gpt-5.6-sol".to_string()];
        let refusal = designated_chain_host_refusal(
            &json!(["multi_session", "session_context"]),
            "anthropic/claude-opus-5-5",
            &chain,
        )
        .expect("refused");
        assert!(refusal.contains("missing retry_fallback_profile"));
        assert!(refusal.contains("(anthropic/claude-opus-5-5 -> openai/gpt-5.6-sol)"));
        assert_eq!(
            designated_chain_host_refusal(
                &json!(["multi_session", "retry_fallback_profile"]),
                "anthropic/claude-opus-5-5",
                &chain,
            ),
            None
        );
    }

    // rpc-host-spawned-by.test.ts
    #[test]
    fn open_carries_spawned_by_only_for_an_engine_that_accepts_it() {
        let spec = RpcRunnerSpec {
            task_id: "worker-task".into(),
            parent_session_id: Some("nested-parent".into()),
            root_session_id: Some("tree-root".into()),
            ..RpcRunnerSpec::default()
        };
        let mut accepted = json!({"sessionPath": "p", "cwd": "/w"});
        assert!(with_spawned_by(
            &mut accepted,
            &spec,
            Some("2026.10.25-2"),
            false,
            "sock"
        ));
        assert_eq!(
            accepted["spawnedBy"],
            json!({"parentSessionId": "nested-parent", "rootSessionId": "tree-root", "taskId": "worker-task"})
        );
        for version in [Some("2026.10.24-3"), Some("dev-build"), None] {
            let mut dropped = json!({"sessionPath": "p", "cwd": "/w"});
            assert!(!with_spawned_by(
                &mut dropped,
                &spec,
                version,
                false,
                "sock"
            ));
            assert!(dropped.get("spawnedBy").is_none());
        }
        let orphan = RpcRunnerSpec::default();
        let mut none = json!({});
        assert!(!with_spawned_by(
            &mut none,
            &orphan,
            Some("2026.10.25-2"),
            false,
            "sock"
        ));
    }

    // open-session.ts requireSpawnedBy (omo#10378, #16403, #16617).
    #[test]
    fn require_spawned_by_refuses_a_host_that_cannot_record_or_enforce_ancestry() {
        let mut spec = RpcRunnerSpec {
            task_id: "worker-task".into(),
            parent_session_id: Some("nested-parent".into()),
            root_session_id: Some("tree-root".into()),
            require_ancestry: true,
            ..RpcRunnerSpec::default()
        };
        let open = |spec: &RpcRunnerSpec, version: Option<&str>, native: bool| {
            let mut request = json!({"sessionPath": "p", "cwd": "/w"});
            require_spawned_by(&mut request, spec, version, native, "sock")
                .map(|sent| (sent, request))
                .map_err(|error| error.failure.message)
        };
        let ancestry = json!({"parentSessionId": "nested-parent", "rootSessionId": "tree-root", "taskId": "worker-task"});

        let (sent, request) = open(&spec, Some("2026.12.16-9"), false).expect("accepted");
        assert!(sent);
        assert_eq!(request["spawnedBy"], ancestry);
        for version in [Some("2026.10.24-3"), Some("dev-build"), None] {
            let message = open(&spec, version, false).expect_err("cannot record ancestry");
            assert!(message.contains("does not accept spawnedBy"), "{message}");
        }
        let message = open(&spec, Some("2026.12.16-8"), false).expect_err("cannot enforce");
        assert!(message.contains("cannot prove support"), "{message}");
        // The native capability proves both, whatever version string the host reports.
        for version in [None, Some("dev-build"), Some("2026.12.17-omomeow2")] {
            let (sent, request) = open(&spec, version, true).expect("native host");
            assert!(sent);
            assert_eq!(request["spawnedBy"], ancestry);
        }

        spec.parent_session_id = None;
        spec.root_session_id = None;
        let message = open(&spec, Some("2026.12.16-9"), true).expect_err("no ancestry");
        assert!(
            message.contains("no parent or root session ID"),
            "{message}"
        );
        spec.require_ancestry = false;
        assert!(!open(&spec, None, false).expect("not demanded").0);
    }
}
