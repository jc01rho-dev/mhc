use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRuntimeKind {
    #[serde(rename = "in-process")]
    InProcess,
    #[serde(rename = "worker")]
    Worker,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcLaunchProfileCore {
    pub extensions: Vec<String>,
    pub multi_session: bool,
    /// Serialized only when set, so a discovering host's canonical core and profile digest stay unchanged.
    #[serde(default, skip_serializing_if = "no_extensions_unset")]
    pub no_extensions: bool,
    pub session_runtime: SessionRuntimeKind,
}

fn no_extensions_unset(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcLaunchProfile {
    pub profile_id: String,
    pub core: RpcLaunchProfileCore,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostProtocolInfo {
    pub lifecycle: Option<HostLifecycle>,
    pub protocol_version: f64,
    pub server_version: String,
    pub capabilities: Vec<String>,
    pub instance_id: Option<String>,
    /// The asking connection's own id on a multi-session host; absent on classic and older hosts (senpi#7307).
    pub connection_id: Option<String>,
    pub generation: Option<f64>,
    pub engine_version: Option<String>,
    pub engine_ordinal: Option<[f64; 5]>,
    pub launch_profile: Option<RpcLaunchProfile>,
    /// A successor still taking over inherited sessions; absent outside takeover (senpi 45b39cb9e5, ef5aed6b07).
    pub restoring: Option<bool>,
    pub memory_pressure: Option<bool>,
    /// Takeover progress on the cheap probe: present (and `true`) only while a successor is still restoring
    /// inherited sessions; absent otherwise (senpi#8653). Never `false` on the wire.
    pub restoring: Option<bool>,
    /// The agent directory the host reads and writes; absent on older hosts. Only a client of the same dir may
    /// replace it (#3560).
    pub agent_dir: Option<String>,
    pub handover: Option<Value>,
    /// The runtime root the host runs (senpi#7086); absent on older hosts.
    pub install_path: Option<String>,
    /// Whether that runtime root is still on disk when the host answered; absent on older hosts.
    pub install_present: Option<bool>,
    /// The runtime build id this host loaded (`runtimeBuildId` on the wire), when it reports one.
    pub runtime_build_id: Option<String>,
    /// Supervisor observation only, never permission for another process to stop this host (#8645): present exactly
    /// when `lifecycle` is `ready` and the supervisor lost its owner and sees no remaining lease or work.
    pub reclaim_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostLifecycle {
    Ready,
    Stopping,
    /// A supervisor whose child stopped answering new connections (oh-my-openagent#14659): it refuses new work and
    /// is replaced, and it cannot be asked to admit a handoff.
    Unresponsive,
}

/// An engine ordinal on the wire: exactly five numbers, else `None` (never a guessed ordinal).
pub fn parse_engine_ordinal(value: &Value) -> Option<[f64; 5]> {
    let parts = value.as_array().filter(|parts| parts.len() == 5)?;
    let parsed = parts
        .iter()
        .map(Value::as_f64)
        .collect::<Option<Vec<_>>>()?;
    parsed.try_into().ok()
}

pub fn parse_host_protocol_info(data: &Value) -> Option<HostProtocolInfo> {
    let object = data.as_object()?;
    let server_version = object.get("serverVersion")?.as_str()?.to_owned();
    let capabilities = object
        .get("capabilities")?
        .as_array()?
        .iter()
        .map(|value| value.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let engine_ordinal = object.get("engineOrdinal").and_then(parse_engine_ordinal);
    let launch_profile = object.get("launch_profile").and_then(|value| {
        let profile_id = value.get("profile_id")?.as_str()?.to_owned();
        let core = value.get("core")?.as_object()?;
        let extensions = core
            .get("extensions")?
            .as_array()?
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?;
        let multi_session = core.get("multi_session")?.as_bool()?;
        let no_extensions = core
            .get("no_extensions")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let session_runtime = match core.get("session_runtime")?.as_str()? {
            "in-process" => SessionRuntimeKind::InProcess,
            "worker" => SessionRuntimeKind::Worker,
            _ => return None,
        };
        Some(RpcLaunchProfile {
            profile_id,
            core: RpcLaunchProfileCore {
                extensions,
                multi_session,
                no_extensions,
                session_runtime,
            },
        })
    });
    let lifecycle = match object.get("lifecycle").and_then(Value::as_str) {
        Some("ready") => Some(HostLifecycle::Ready),
        Some("stopping") => Some(HostLifecycle::Stopping),
        Some("unresponsive") => Some(HostLifecycle::Unresponsive),
        _ => None,
    };
    Some(HostProtocolInfo {
        lifecycle,
        reclaim_reason: match (
            lifecycle,
            object.get("reclaim_reason").and_then(Value::as_str),
        ) {
            (Some(HostLifecycle::Ready), Some("owner_gone")) => Some("owner_gone".to_owned()),
            _ => None,
        },
        protocol_version: object
            .get("protocolVersion")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        server_version,
        capabilities,
        instance_id: object
            .get("instanceId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        connection_id: object
            .get("connectionId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        generation: object
            .get("generation")
            .and_then(Value::as_f64)
            .filter(|value| value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0),
        engine_version: object
            .get("engineVersion")
            .and_then(Value::as_str)
            .map(str::to_owned),
        engine_ordinal,
        launch_profile,
        // Only `restoring: true` is carried: the settled protocol reply never spells out `false` (senpi ef5aed6b07).
        restoring: (object.get("restoring") == Some(&Value::Bool(true))).then_some(true),
        memory_pressure: object.get("memory_pressure").and_then(Value::as_bool),
        restoring: match object.get("restoring") {
            Some(Value::Bool(true)) => Some(true),
            _ => None,
        },
        agent_dir: object
            .get("agentDir")
            .and_then(Value::as_str)
            .filter(|dir| !dir.is_empty())
            .map(str::to_owned),
        install_path: object
            .get("installPath")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(str::to_owned),
        install_present: object.get("installPresent").and_then(Value::as_bool),
        handover: object
            .get("handover")
            .filter(|value| value.is_object())
            .cloned(),
        runtime_build_id: crate::runtime_build_id::parse_runtime_build_id(
            object.get("runtimeBuildId").unwrap_or(&Value::Null),
        )
        .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_host_keeps_identity_absent_and_protocol_zero() {
        let data = json!({"serverVersion":"old","capabilities":[]});
        let host = parse_host_protocol_info(&data).unwrap();
        assert!(host.protocol_version.abs() < f64::EPSILON);
        assert_eq!(host.generation, None);
        assert_eq!(host.engine_ordinal, None);
        assert_eq!(host.launch_profile, None);
        assert_eq!(host.agent_dir, None);
    }

    #[test]
    fn a_non_empty_agent_dir_is_kept() {
        let host = parse_host_protocol_info(
            &json!({"serverVersion":"v","capabilities":[],"agentDir":"/a"}),
        )
        .unwrap();
        assert_eq!(host.agent_dir.as_deref(), Some("/a"));
        let empty =
            parse_host_protocol_info(&json!({"serverVersion":"v","capabilities":[],"agentDir":""}))
                .unwrap();
        assert_eq!(empty.agent_dir, None);
    }

    #[test]
    fn malformed_required_fields_reject_the_reply() {
        for data in [
            Value::Null,
            json!([]),
            json!({"capabilities":[]}),
            json!({"serverVersion":1,"capabilities":[]}),
            json!({"serverVersion":"old","capabilities":[1]}),
        ] {
            assert!(parse_host_protocol_info(&data).is_none());
        }
    }

    #[test]
    fn malformed_identity_fields_are_dropped_not_defaulted() {
        let data = json!({"serverVersion":"old","capabilities":[],"instanceId":1,"generation":0.5,"engineVersion":false,"engineOrdinal":[1,2,3,4],"launch_profile":{"profile_id":"bad","core":{"extensions":[],"multi_session":true,"session_runtime":"invalid"}}});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.instance_id, None);
        assert_eq!(host.generation, None);
        assert_eq!(host.engine_version, None);
        assert_eq!(host.engine_ordinal, None);
        assert_eq!(host.launch_profile, None);
    }

    #[test]
    fn valid_identity_and_launch_profile_are_preserved() {
        let data = json!({"serverVersion":"info","protocolVersion":1,"capabilities":["multi_session"],"instanceId":"host","generation":-1,"engineVersion":"build","engineOrdinal":[2026,9,16,3,0],"launch_profile":{"profile_id":"profile","core":{"extensions":["/plugin"],"multi_session":true,"session_runtime":"worker"}}});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.instance_id.as_deref(), Some("host"));
        assert_eq!(host.connection_id, None);
        assert_eq!(host.engine_ordinal, Some([2026.0, 9.0, 16.0, 3.0, 0.0]));
        assert_eq!(
            host.launch_profile.unwrap().core.session_runtime,
            SessionRuntimeKind::Worker
        );
    }

    #[test]
    fn unsafe_generation_is_omitted() {
        let data = json!({"serverVersion":"info","capabilities":[],"generation":9_007_199_254_740_992_u64});
        assert_eq!(parse_host_protocol_info(&data).unwrap().generation, None);
    }

    #[test]
    fn ordinal_accepts_numeric_parts_without_integer_coercion() {
        let data =
            json!({"serverVersion":"info","capabilities":[],"engineOrdinal":[2026,9,16,3,0.5]});
        assert_eq!(
            parse_host_protocol_info(&data).unwrap().engine_ordinal,
            Some([2026.0, 9.0, 16.0, 3.0, 0.5])
        );
    }

    #[test]
    fn parses_additive_lifecycle_memory_and_handover_fields() {
        let data = json!({"serverVersion":"info","capabilities":[],"lifecycle":"stopping","memory_pressure":true,"handover":{"deadline":42}});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.lifecycle, Some(HostLifecycle::Stopping));
        assert_eq!(host.memory_pressure, Some(true));
        assert_eq!(host.handover, Some(json!({"deadline":42})));
    }

    #[test]
    fn ignores_malformed_additive_fields() {
        let data = json!({"serverVersion":"info","capabilities":[],"lifecycle":"dead","memory_pressure":"true","handover":[]});
        let host = parse_host_protocol_info(&data).unwrap();
        assert_eq!(host.lifecycle, None);
        assert_eq!(host.memory_pressure, None);
        assert_eq!(host.handover, None);
    }

    /// senpi#8586: a host that reported `core.no_extensions: true` runs without extension discovery; the field is
    /// carried only when set, so a discovering host's core keeps its canonical JSON and profile digest.
    #[test]
    fn launch_profile_no_extensions_is_kept_only_when_true() {
        let isolated = parse_host_protocol_info(&json!({"serverVersion":"v","capabilities":[],"launch_profile":{"profile_id":"p","core":{"extensions":[],"multi_session":true,"session_runtime":"in-process","no_extensions":true}}})).unwrap();
        let core = isolated.launch_profile.expect("profile").core;
        assert!(core.no_extensions);
        assert_eq!(
            serde_json::to_value(&core).unwrap(),
            json!({"extensions":[],"multi_session":true,"no_extensions":true,"session_runtime":"in-process"})
        );
        let discovering = parse_host_protocol_info(&json!({"serverVersion":"v","capabilities":[],"launch_profile":{"profile_id":"p","core":{"extensions":[],"multi_session":true,"session_runtime":"in-process"}}})).unwrap();
        let core = discovering.launch_profile.expect("profile").core;
        assert!(!core.no_extensions);
        assert!(
            serde_json::to_value(&core)
                .unwrap()
                .get("no_extensions")
                .is_none()
        );
        let malformed = parse_host_protocol_info(&json!({"serverVersion":"v","capabilities":[],"launch_profile":{"profile_id":"p","core":{"extensions":[],"multi_session":true,"session_runtime":"in-process","no_extensions":"true"}}})).unwrap();
        assert!(
            !malformed
                .launch_profile
                .expect("profile")
                .core
                .no_extensions
        );
    }

    /// senpi#7307 `parseHostProtocolInfo`: a string `connectionId` is kept, anything else dropped.
    #[test]
    fn keeps_a_string_connection_id_only() {
        let host = parse_host_protocol_info(
            &json!({"serverVersion":"v","capabilities":[],"connectionId":"rpc-client"}),
        )
        .unwrap();
        assert_eq!(host.connection_id.as_deref(), Some("rpc-client"));
        let malformed = parse_host_protocol_info(
            &json!({"serverVersion":"v","capabilities":[],"connectionId":7}),
        )
        .unwrap();
        assert_eq!(malformed.connection_id, None);
    }

    /// senpi#8645: `reclaim_reason: "owner_gone"` is read only on a ready lifecycle; anything else is dropped.
    #[test]
    fn keeps_reclaim_reason_only_on_a_ready_lifecycle() {
        let ready = parse_host_protocol_info(
            &json!({"serverVersion":"v","capabilities":[],"lifecycle":"ready","reclaim_reason":"owner_gone"}),
        )
        .unwrap();
        assert_eq!(ready.reclaim_reason.as_deref(), Some("owner_gone"));
        for lifecycle in ["stopping", "unknown", "unresponsive"] {
            let other = parse_host_protocol_info(&json!({
                "serverVersion": "v",
                "capabilities": [],
                "lifecycle": lifecycle,
                "reclaim_reason": "owner_gone"
            }))
            .unwrap();
            assert_eq!(other.reclaim_reason, None, "{lifecycle}");
        }
        let other_reason = parse_host_protocol_info(&json!({
            "serverVersion": "v",
            "capabilities": [],
            "lifecycle": "ready",
            "reclaim_reason": "somebody_else"
        }))
        .unwrap();
        assert_eq!(other_reason.reclaim_reason, None);
    }
    /// senpi ef5aed6b07: only `restoring: true` is carried; `false`, a non-boolean and an absent key all read as
    /// `None`.
    #[test]
    fn restoring_is_carried_only_when_the_reply_says_true() {
        for (value, expected) in [
            (json!(true), Some(true)),
            (json!(false), None),
            (json!("true"), None),
        ] {
            let host = parse_host_protocol_info(
                &json!({"serverVersion":"v","capabilities":[],"restoring":value}),
            )
            .unwrap();
            assert_eq!(host.restoring, expected, "restoring {value}");
        }
        let absent =
            parse_host_protocol_info(&json!({"serverVersion":"v","capabilities":[]})).unwrap();
        assert_eq!(absent.restoring, None);
    }
}
