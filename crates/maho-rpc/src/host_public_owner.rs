//! Who serves a generation's public socket now, and whether this generation may drain into it (senpi
//! `host-public-owner.ts`, senpi#7044).
//!
//! The engine a host admits is the one a requester STATED, so the host checks it against the engine the generation
//! that took its public socket reports for itself, its own `get_protocol_info` answer. Two drains read it:
//!
//! - `drain_for_handoff` (`host_handoff_admission`) drains only when that engine is the one the grant admitted;
//! - the supervisor's drain on losing its public entry (`host_lifecycle_drain`) keeps serving when the generation that
//!   took the name reports an engine older than this one or one it cannot order. Only an admitted handoff (an
//!   operator's downgrade among them) or an operator's `host stop --drain` hands this host's sessions to it then.
//!
//! Evidence decides, as everywhere in supersession: a name that nobody answers on (#1893: a client that binds its own
//! entry and sends nothing) is no engine to refuse, so that loss still drains.
use maho_core::engine_build_identity::{
    EngineBuildIdentity, engine_build_identity, engine_identity_of, older_engine_detail,
};
use serde_json::Value;

const OWNER_PROBE_TIMEOUT_MS: u64 = 2_000;

/// What the public socket's owner says about itself; `engine` is absent when its answer names none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicSocketOwner {
    pub instance_id: Option<String>,
    pub engine: Option<EngineBuildIdentity>,
}

/// The answering owner of `socket`, or `None` when nothing usable answers (an unprovable host included).
pub async fn read_public_socket_owner(socket: &str) -> Option<PublicSocketOwner> {
    let request = serde_json::json!({
        "type": "get_protocol_info",
        crate::host_observe_request::OBSERVE_REQUEST_FIELD: true,
    });
    let answer =
        crate::host_probe::request_on_socket(socket, &request, OWNER_PROBE_TIMEOUT_MS).await?;
    let object = answer.as_object()?;
    let ordinal = object
        .get("engineOrdinal")
        .and_then(crate::host_protocol_info::parse_engine_ordinal);
    Some(PublicSocketOwner {
        instance_id: object
            .get("instanceId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        engine: match (object.get("engineVersion").and_then(Value::as_str), ordinal) {
            (Some(version), Some(ordinal)) => Some(engine_identity_of(version, ordinal)),
            _ => None,
        },
    })
}

/// Why this generation must keep serving rather than drain into `replacer`, or `None` when it may drain: the replacer
/// answered and its engine is older than `own` (this process's build), cannot be ordered against it, or is not stated
/// at all.
pub fn replacer_downgrade_detail(
    replacer: Option<&PublicSocketOwner>,
    own: &EngineBuildIdentity,
) -> Option<String> {
    let replacer = replacer?;
    match &replacer.engine {
        None => Some(format!(
            "the generation that took the public socket states no engine, so it cannot be ordered against this host's {}",
            own.text
        )),
        Some(engine) => older_engine_detail(engine, own),
    }
}

/// The same detail against this process's own build.
pub fn replacer_downgrade_detail_for_self(replacer: Option<&PublicSocketOwner>) -> Option<String> {
    replacer_downgrade_detail(replacer, engine_build_identity())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replacer_without_a_newer_engine_must_not_replace_this_host() {
        let own = engine_identity_of("1.2.0", [2026.0, 12.0, 1.0, 0.0, 0.0]);
        assert!(replacer_downgrade_detail(None, &own).is_none());
        let unknown = PublicSocketOwner {
            instance_id: None,
            engine: None,
        };
        assert!(replacer_downgrade_detail(Some(&unknown), &own).is_some());
        let older = PublicSocketOwner {
            instance_id: None,
            engine: Some(engine_identity_of("1.1.0", [2026.0, 1.0, 1.0, 0.0, 0.0])),
        };
        assert!(replacer_downgrade_detail(Some(&older), &own).is_some());
        let newer = PublicSocketOwner {
            instance_id: None,
            engine: Some(engine_identity_of("1.3.0", [2026.0, 12.0, 20.0, 0.0, 0.0])),
        };
        assert!(replacer_downgrade_detail(Some(&newer), &own).is_none());
    }
}
