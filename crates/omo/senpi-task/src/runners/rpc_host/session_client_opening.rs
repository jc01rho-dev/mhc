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

/// Refuses an ancestry-demanding open unless the host proves it records ancestry and enforces
/// provider refusals, either by engine version or by its native capability (omo#10378, #16617).
pub fn require_spawned_by_refusal(
    spec: &RpcRunnerSpec,
    host_engine_version: Option<&str>,
    spawned_by_sent: bool,
    native_provider_refusal: bool,
) -> Option<String> {
    if !spec.require_ancestry {
        return None;
    }
    if rpc_child_ancestry(spec).is_none() {
        return Some(
            "task.allowedProviders is set and the child has no parent session whose ancestry the host could record".to_string(),
        );
    }
    if !spawned_by_sent {
        return Some(format!(
            "task.allowedProviders is set and this host's engine ({}) does not accept spawnedBy, so the child's provider gate could not tell it is a delegated task",
            host_engine_version.unwrap_or("unknown")
        ));
    }
    if !native_provider_refusal && !engine_refuses_provider_requests_at(host_engine_version) {
        return Some(format!(
            "task.allowedProviders is set and this host's engine ({}) cannot prove support for senpi {PROVIDER_REFUSAL_MIN_ENGINE_VERSION}, so the child could not refuse a provider request outside the list",
            host_engine_version.unwrap_or("unknown")
        ));
    }
    None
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

    // open-session.ts requireSpawnedBy (omo#10378, #16617).
    #[test]
    fn an_open_demanding_ancestry_refuses_a_host_that_cannot_record_or_enforce_it() {
        let spec = RpcRunnerSpec {
            task_id: "worker-task".into(),
            parent_session_id: Some("parent".into()),
            root_session_id: Some("root".into()),
            require_ancestry: true,
            ..RpcRunnerSpec::default()
        };
        assert_eq!(
            require_spawned_by_refusal(&spec, Some("2026.12.16-9"), true, false),
            None
        );
        assert!(require_spawned_by_refusal(&spec, Some("2026.12.16-8"), true, false).is_some());
        assert!(require_spawned_by_refusal(&spec, Some("2026.10.24-3"), false, false).is_some());
        assert!(require_spawned_by_refusal(&spec, Some("2026.12.16-9"), false, false).is_some());
        for version in [None, Some("dev-build"), Some("2026.12.17-omomeow2")] {
            assert!(require_spawned_by_refusal(&spec, version, false, false).is_some());
            assert!(require_spawned_by_refusal(&spec, version, true, false).is_some());
            let mut request = json!({});
            assert!(with_spawned_by(&mut request, &spec, version, true, "sock"));
            assert_eq!(
                request["spawnedBy"],
                json!({"parentSessionId":"parent","rootSessionId":"root","taskId":"worker-task"})
            );
            assert_eq!(require_spawned_by_refusal(&spec, version, true, true), None);
        }
        let orphanned = RpcRunnerSpec {
            parent_session_id: None,
            root_session_id: None,
            ..spec
        };
        assert!(
            require_spawned_by_refusal(&orphanned, Some("2026.12.16-9"), true, false).is_some()
        );
        let mut relaxed = orphanned;
        relaxed.require_ancestry = false;
        assert_eq!(
            require_spawned_by_refusal(&relaxed, None, false, false),
            None
        );
    }
}
