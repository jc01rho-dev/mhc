//! The running host's own say over a generation handoff (senpi `host-handoff-admission.ts`, senpi#7044).
//!
//! The older-engine refusal of senpi#7018 ran only in the requester of a handoff, so a client released before it could
//! hand a newer host down to its older engine. The host now judges the successor itself: before a requester spawns
//! anything it sends `admit_handoff { successor_engine, allow_downgrade? }` on the public socket, and the host answers
//! with the same ordering rule its idle handover applies (`olderEngineDetail`, senpi CalVer only). A host that answers
//! it advertises `handoff_admission` INSTEAD of `generation_handoff`, the capability a client from before the fix reads
//! before it spawns or signals anything, so that client refuses `handoff_unsupported` on its own.
//!
//! `admit_handoff` is answered with `success: true` whatever the verdict, like `begin_handover`:
//! `{ admitted: true }` or `{ refused, detail }`.
use maho_core::engine_build_identity::{
    EngineBuildIdentity, engine_identity_of, older_engine_detail,
};
use serde_json::{Map, Value, json};

pub const ADMIT_HANDOFF_COMMAND: &str = "admit_handoff";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffAdmission {
    Admitted,
    Refused {
        reason: &'static str,
        detail: String,
    },
}

/// The host's verdict on a successor engine a requester stated, judged against this host's own `engine`.
/// A requester's stated engine `{ text, ordinal }`: `Ok(None)` when it sent none, `Err(())` when what it sent is
/// malformed.
pub fn parse_wire_engine(value: Option<&Value>) -> Result<Option<EngineBuildIdentity>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    let object = value.as_object().ok_or(())?;
    let text = object.get("text").and_then(Value::as_str).ok_or(())?;
    let ordinal = object
        .get("ordinal")
        .and_then(crate::host_protocol_info::parse_engine_ordinal)
        .ok_or(())?;
    Ok(Some(engine_identity_of(text, ordinal)))
}

pub fn judge_handoff_admission(
    record: &Map<String, Value>,
    engine: &EngineBuildIdentity,
) -> HandoffAdmission {
    let allow_downgrade = record.get("allow_downgrade");
    if let Some(value) = allow_downgrade
        && value.as_bool().is_none()
    {
        return HandoffAdmission::Refused {
            reason: "invalid_request",
            detail: "allow_downgrade must be a boolean".into(),
        };
    }
    let successor = match parse_wire_engine(record.get("successor_engine")) {
        Ok(successor) => successor,
        Err(()) => {
            return HandoffAdmission::Refused {
                reason: "invalid_request",
                detail: "successor_engine must be { text, ordinal: [y, m, d, n, epoch] }".into(),
            };
        }
    };
    if allow_downgrade.and_then(Value::as_bool) == Some(true) {
        return HandoffAdmission::Admitted;
    }
    let detail = match &successor {
        None => Some(format!(
            "the requester did not state its successor's engine, so it cannot be proven not older than this host's {}",
            engine.text
        )),
        Some(successor) => older_engine_detail(successor, engine),
    };
    match detail {
        None => HandoffAdmission::Admitted,
        Some(detail) => HandoffAdmission::Refused {
            reason: "older_engine",
            detail,
        },
    }
}

pub fn handoff_admission_response(id: Option<&Value>, admission: &HandoffAdmission) -> Value {
    let data = match admission {
        HandoffAdmission::Admitted => json!({"admitted": true}),
        HandoffAdmission::Refused { reason, detail } => {
            json!({"refused": reason, "detail": detail})
        }
    };
    let mut response =
        json!({"type":"response","command":ADMIT_HANDOFF_COMMAND,"success":true,"data":data});
    if let Some(id) = id.filter(|id| id.is_string()) {
        response["id"] = id.clone();
    }
    response
}

/// The host log line for a verdict; an admission by `allow_downgrade` names the override.
pub fn handoff_admission_log_line(
    record: &Map<String, Value>,
    admission: &HandoffAdmission,
    engine: &EngineBuildIdentity,
) -> String {
    match admission {
        HandoffAdmission::Refused { reason, detail } => {
            format!("handoff admission refused ({reason}): {detail}")
        }
        HandoffAdmission::Admitted => {
            let successor = parse_wire_engine(record.get("successor_engine"))
                .ok()
                .flatten();
            let stated = successor
                .as_ref()
                .map_or("unstated", |successor| successor.text.as_str());
            if record.get("allow_downgrade").and_then(Value::as_bool) == Some(true) {
                format!(
                    "handoff admitted by allow_downgrade: successor engine {stated} replaces this host's {}",
                    engine.text
                )
            } else {
                format!("handoff admitted: successor engine {stated}")
            }
        }
    }
}

/// Asks the running host to admit `successor`; `None` when it gives no usable answer.
pub async fn request_handoff_admission(
    socket: &str,
    successor: &EngineBuildIdentity,
    allow_downgrade: bool,
    timeout_ms: u64,
) -> Option<HandoffAdmission> {
    let mut command = json!({
        "type": ADMIT_HANDOFF_COMMAND,
        "successor_engine": {"text": successor.text.as_str(), "ordinal": successor.ordinal},
    });
    if allow_downgrade {
        command["allow_downgrade"] = Value::Bool(true);
    }
    let answer = crate::host_probe::request_on_socket(socket, &command, timeout_ms).await?;
    let object = answer.as_object()?;
    if object.get("admitted").and_then(Value::as_bool) == Some(true) {
        return Some(HandoffAdmission::Admitted);
    }
    let refused = object.get("refused").and_then(Value::as_str)?;
    let detail = object.get("detail").and_then(Value::as_str)?;
    match refused {
        "older_engine" => Some(HandoffAdmission::Refused {
            reason: "older_engine",
            detail: detail.into(),
        }),
        "invalid_request" => Some(HandoffAdmission::Refused {
            reason: "invalid_request",
            detail: detail.into(),
        }),
        _ => None,
    }
}

/// This host's handoff admission hook (senpi `HostCoreHooks.admission`): its own engine and its log.
pub struct HandoffAdmissionHook {
    pub engine: EngineBuildIdentity,
    pub log: Box<dyn Fn(String) + Send + Sync>,
}
