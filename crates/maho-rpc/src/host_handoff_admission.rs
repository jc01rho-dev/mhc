//! The running host's own say over a generation handoff (senpi `host-handoff-admission.ts`, senpi#7044), and the
//! GRANT that say produces.
//!
//! The older-engine refusal of senpi#7018 ran only in the requester of a handoff, so a client released before it could
//! hand a newer host down to its older engine. The host now judges the successor itself, and a verdict alone is not
//! enough: a requester that ignores a refusal must not be able to drain the host anyway. Two records give the host
//! that say, and only the second one drains:
//!
//! - `admit_handoff { successor_engine, allow_downgrade? }` asks before a requester spawns anything. The host answers
//!   with the same ordering rule its idle handover applies (`olderEngineDetail`, senpi CalVer only). An admission is a
//!   GRANT: `{ admitted: true, admission_id, expires_in_ms }`, held for the connection it was asked on.
//! - `drain_for_handoff { admission_id }` is the drain request itself. It is honoured only for the live grant of the
//!   connection it arrives on, and uses that grant up; anything else is refused `unknown_admission` and drains nothing.
//!
//! The grant is bound to the CONNECTION, because a signal carries nothing: SIGUSR1 cannot say which admission it acts
//! on and any process of the same user can send one, so a host that answers these records ignores a bare SIGUSR1
//! (`host_drain_channels`). The admitting connection reaches the very process that admitted even after the public name
//! moved to the successor; it ends when the requester gives up or dies, and the grant ends with it. A grant also
//! expires: it outlives the successor start it admitted and nothing longer.
//!
//! A host that answers them advertises `handoff_admission` INSTEAD of `generation_handoff`, the capability a client
//! from before the fix reads before it spawns or signals anything, so that client refuses `handoff_unsupported` on its
//! own. Both records are answered with `success: true` whatever the verdict, like `begin_handover`.
use maho_core::engine_build_identity::{
    EngineBuildIdentity, engine_identity_of, older_engine_detail,
};
use serde_json::{Map, Value, json};

pub const ADMIT_HANDOFF_COMMAND: &str = "admit_handoff";
pub const DRAIN_FOR_HANDOFF_COMMAND: &str = "drain_for_handoff";

/// How long an unused grant stays live on its connection: the successor start it admitted plus a margin.
pub const HANDOFF_ADMISSION_TTL_MS: u64 = 240_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffAdmission {
    Admitted,
    Refused {
        reason: &'static str,
        detail: String,
    },
}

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

/// The host's verdict on a successor engine a requester stated, judged against this host's own `engine`.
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

/// The host hooks a handoff admission needs: the host's own engine, the drain a used-up grant starts, its log, and the
/// clock grants expire on (tests move it).
pub struct HandoffAdmissionHooks {
    pub engine: EngineBuildIdentity,
    pub drain: Box<dyn Fn(AdmittedDrain) + Send + Sync>,
    pub log: Box<dyn Fn(String) + Send + Sync>,
    pub now: Option<Box<dyn Fn() -> i64 + Send + Sync>>,
}

/// The grant a drain was admitted by: the host's own record of what may start from that drain (senpi#7044).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedDrain {
    pub id: String,
    /// Epoch ms after which the admission no longer licenses anything.
    pub expires_at: i64,
    /// The successor engine the grant admitted; `"unstated"` when the requester stated none.
    pub successor: String,
}

/// The answer to a `drain_for_handoff`, and the grant whose drain starts once the answer is delivered.
pub struct HandoffDrainAnswer {
    pub answer: Value,
    pub admitted: Option<AdmittedDrain>,
}

/// The grants this host issued, one per connection: asking again on a connection replaces what it held.
pub struct HostHandoffAdmissions {
    hooks: HandoffAdmissionHooks,
    grants: std::sync::Mutex<std::collections::HashMap<String, AdmittedDrain>>,
}

impl HostHandoffAdmissions {
    pub fn new(hooks: HandoffAdmissionHooks) -> Self {
        Self {
            hooks,
            grants: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// The answer to an `admit_handoff` record received on `connection`. A refusal clears what the connection held.
    pub fn admit(&self, record: &Map<String, Value>, connection: &str) -> Value {
        if let HandoffAdmission::Refused { reason, detail } =
            judge_handoff_admission(record, &self.hooks.engine)
        {
            self.grants().remove(connection);
            (self.hooks.log)(format!("handoff admission refused ({reason}): {detail}"));
            return answer(record, json!({"refused": reason, "detail": detail}));
        }
        let successor = parse_wire_engine(record.get("successor_engine"))
            .ok()
            .flatten()
            .map_or_else(|| "unstated".to_owned(), |engine| engine.text);
        let grant = AdmittedDrain {
            id: uuid::Uuid::new_v4().to_string(),
            expires_at: self.now() + HANDOFF_ADMISSION_TTL_MS as i64,
            successor: successor.clone(),
        };
        let id = grant.id.clone();
        self.grants().insert(connection.to_owned(), grant);
        if record.get("allow_downgrade").and_then(Value::as_bool) == Some(true) {
            (self.hooks.log)(format!(
                "handoff admitted by allow_downgrade: successor engine {successor} replaces this host's {} (admission {id})",
                self.hooks.engine.text
            ));
        } else {
            (self.hooks.log)(format!(
                "handoff admitted: successor engine {successor} (admission {id})"
            ));
        }
        answer(
            record,
            json!({
                "admitted": true,
                "admission_id": id,
                "expires_in_ms": HANDOFF_ADMISSION_TTL_MS,
            }),
        )
    }

    /// Answers a `drain_for_handoff` record received on `connection`: it drains only for the live grant of its own
    /// connection, and uses that grant up. The caller delivers the answer before it starts the drain.
    pub fn drain(&self, record: &Map<String, Value>, connection: &str) -> HandoffDrainAnswer {
        let grant = self.grants().get(connection).cloned();
        let presented = record.get("admission_id").and_then(Value::as_str);
        let expired = grant
            .as_ref()
            .is_some_and(|grant| self.now() >= grant.expires_at);
        let live = grant
            .as_ref()
            .filter(|grant| presented == Some(grant.id.as_str()) && !expired)
            .cloned();
        let Some(live) = live else {
            if expired {
                self.grants().remove(connection);
            }
            (self.hooks.log)(
                "drain_for_handoff refused: it presents no live admission of its connection; still serving"
                    .to_owned(),
            );
            return HandoffDrainAnswer {
                answer: answer(
                    record,
                    json!({
                        "refused": "unknown_admission",
                        "detail": "this connection holds no live admission with that id; ask admit_handoff again",
                    }),
                ),
                admitted: None,
            };
        };
        self.grants().remove(connection);
        (self.hooks.log)(format!(
            "draining for the admitted handoff {} (successor engine {})",
            live.id, live.successor
        ));
        HandoffDrainAnswer {
            answer: answer(record, json!({"draining": true})),
            admitted: Some(live),
        }
    }

    /// Starts the drain of a handoff this host admitted, once its answer was delivered.
    pub fn start_drain(&self, admitted: AdmittedDrain) {
        (self.hooks.drain)(admitted);
    }

    /// A connection that ended takes its grant with it.
    pub fn release(&self, connection: &str) {
        self.grants().remove(connection);
    }

    /// The grants this host holds; a poisoned lock is still the map the host wrote.
    fn grants(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, AdmittedDrain>> {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn now(&self) -> i64 {
        self.hooks
            .now
            .as_ref()
            .map_or_else(|| chrono::Utc::now().timestamp_millis(), |now| now())
    }
}

/// What a host that cannot hand off answers to either record: there is no drain to admit.
pub fn handoff_unsupported_answer(record: &Map<String, Value>) -> Value {
    answer(
        record,
        json!({"refused": "handoff_unsupported", "detail": "this host cannot drain into a successor"}),
    )
}

fn answer(record: &Map<String, Value>, data: Value) -> Value {
    let mut response = json!({
        "type": "response",
        "command": record.get("type").cloned().unwrap_or(Value::Null),
        "success": true,
        "data": data,
    });
    if let Some(id) = record.get("id").filter(|id| id.is_string()) {
        response["id"] = id.clone();
    }
    response
}
