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
    engine_refuses_provider_requests_at, is_senpi_engine_version,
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

/// Adds the child's ancestry to an `open_session` request. No capability names `spawnedBy`, so the
/// host's engine version decides; an unproven host opens the child without ancestry (logged).
/// Returns whether the field was sent.
pub fn with_spawned_by(
    request: &mut Value,
    spec: &RpcRunnerSpec,
    host_engine_version: Option<&str>,
    socket: &str,
) -> bool {
    let Some(spawned_by) = rpc_child_ancestry(spec) else {
        return false;
    };
    if !engine_accepts_spawned_by(host_engine_version) {
        utils::logger::log(
            "senpi-task host engine does not accept spawnedBy; opening the child without ancestry",
            Some(&serde_json::json!({"socket": socket, "engineVersion": host_engine_version})),
        );
        return false;
    }
    request["spawnedBy"] = serde_json::json!(spawned_by);
    true
}

/// Refusal for an open that demands ancestry (task.allowedProviders) the host cannot record or
/// whose engine predates the provider refusal release (omo#10378, #16617). `None` when the open
/// may proceed. mhc's own release version is not a senpi CalVer string, so version gates apply
/// only to a readable senpi host engine.
pub fn require_spawned_by_refusal(
    spec: &RpcRunnerSpec,
    host_engine_version: Option<&str>,
    spawned_by_sent: bool,
) -> Option<String> {
    if !spec.require_ancestry {
        return None;
    }
    if rpc_child_ancestry(spec).is_none() {
        return Some(
            "task.allowedProviders is set and the child has no parent session whose ancestry the host could record".to_string(),
        );
    }
    if !spawned_by_sent && is_senpi_engine_version(host_engine_version) {
        return Some(format!(
            "task.allowedProviders is set and this host's engine ({}) does not accept spawnedBy, so the child's provider gate could not tell it is a delegated task",
            host_engine_version.unwrap_or("unknown")
        ));
    }
    if spawned_by_sent
        && let Some(version) = host_engine_version
        && is_senpi_engine_version(Some(version))
        && !engine_refuses_provider_requests_at(Some(version))
    {
        return Some(format!(
            "task.allowedProviders is set and this host's engine ({version}) predates senpi {PROVIDER_REFUSAL_MIN_ENGINE_VERSION}, so the child could not refuse a provider request outside the list"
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
            "sock"
        ));
        assert_eq!(
            accepted["spawnedBy"],
            json!({"parentSessionId": "nested-parent", "rootSessionId": "tree-root", "taskId": "worker-task"})
        );
        for version in [Some("2026.10.24-3"), Some("dev-build"), None] {
            let mut dropped = json!({"sessionPath": "p", "cwd": "/w"});
            assert!(!with_spawned_by(&mut dropped, &spec, version, "sock"));
            assert!(dropped.get("spawnedBy").is_none());
        }
        let orphan = RpcRunnerSpec::default();
        let mut none = json!({});
        assert!(!with_spawned_by(
            &mut none,
            &orphan,
            Some("2026.10.25-2"),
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
            require_spawned_by_refusal(&spec, Some("2026.12.16-9"), true),
            None
        );
        assert!(
            require_spawned_by_refusal(&spec, Some("2026.12.16-8"), true)
                .expect("old host")
                .contains("predates senpi")
        );
        assert!(
            require_spawned_by_refusal(&spec, Some("2026.10.24-3"), false)
                .expect("no spawnedBy")
                .contains("does not accept spawnedBy")
        );
        assert_eq!(
            require_spawned_by_refusal(&spec, Some("2026.11.12.1"), true),
            None,
            "mhc release strings are not senpi CalVer and skip the version gate"
        );
        assert_eq!(
            require_spawned_by_refusal(&spec, Some("2026.12.17-omomeow2"), true),
            None,
            "mhc tagged release strings are not senpi CalVer and skip the version gate"
        );
        let orphanned = RpcRunnerSpec {
            parent_session_id: None,
            root_session_id: None,
            ..spec
        };
        assert!(
            require_spawned_by_refusal(&orphanned, Some("2026.12.16-9"), true)
                .expect("no ancestry")
                .contains("no parent session")
        );
        let mut relaxed = orphanned;
        relaxed.require_ancestry = false;
        assert_eq!(require_spawned_by_refusal(&relaxed, None, false), None);
    }
}
