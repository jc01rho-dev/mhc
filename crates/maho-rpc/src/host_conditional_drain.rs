//! A conditional drain of the idle handover's sibling (senpi `rpc/host-conditional-drain.ts`, senpi#6819):
//! `host stop --drain --instance <id> --if-idle` asks this host to drain only if it has nothing to do. The host owns
//! the transaction: the whole verdict is settled here, before any await, announcement, file write or hold, so a
//! busy or attached generation is refused with its admission untouched, and only an idle one starts draining.
//!
//! ADAPTATION: senpi's router carries several in-flight guards this host has no second store for (open admission,
//! finalizations, prompt queues, question bridges, automatic turns awaiting a park). This host's equivalents live in
//! the core's request guards, its `opens` map and its answering hold, all counted by
//! `MultiSessionHostCore::conditional_drain` before it judges the sessions.
use serde_json::{Map, Value, json};

/// The wire command a conditional drain asks the host (senpi `ConditionalDrainCommand`).
pub const DRAIN_IF_IDLE_COMMAND: &str = "drain_if_idle";

/// Why a conditional drain refused: the generation is not this host's (`unknown_owner`), a worker isolate could
/// not prove it stayed idle (`drain_unsupported`), work is in flight or unsettled (`host_busy`), or a client is
/// still attached (`host_attached`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionalDrainRefusal {
    UnknownOwner,
    DrainUnsupported,
    HostBusy,
    HostAttached,
}
impl ConditionalDrainRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownOwner => "unknown_owner",
            Self::DrainUnsupported => "drain_unsupported",
            Self::HostBusy => "host_busy",
            Self::HostAttached => "host_attached",
        }
    }
    /// The refusal a wire `reason` names, if it names one of the four this command answers with.
    pub fn from_reason(reason: &str) -> Option<Self> {
        match reason {
            "unknown_owner" => Some(Self::UnknownOwner),
            "drain_unsupported" => Some(Self::DrainUnsupported),
            "host_busy" => Some(Self::HostBusy),
            "host_attached" => Some(Self::HostAttached),
            _ => None,
        }
    }
}

/// The verdict of one conditional drain: drained (this host began draining, synchronously), or refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConditionalDrainDecision {
    Drained,
    Refused(ConditionalDrainRefusal),
}

/// Everything the verdict needs, snapshotted before any await: whether the host is already draining, whether any
/// request is in flight, whether the session activity could be read, how many sessions were judged and settled,
/// whether any is attached, and whether any runs in a worker isolate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConditionalDrainEvidence {
    pub draining: bool,
    pub busy: bool,
    pub activity_readable: bool,
    pub settled: usize,
    pub sessions: usize,
    pub attached: bool,
    pub worker: bool,
}

/// The verdict itself: one generation, named by `instance_id`, busy or attached refuses without disturbing
/// admission (senpi `closeIdleDrainAdmission`).
pub fn close_idle_drain_admission(
    instance_id: &str,
    own_instance_id: &str,
    evidence: ConditionalDrainEvidence,
) -> ConditionalDrainDecision {
    use ConditionalDrainDecision::{Drained, Refused};
    if instance_id != own_instance_id {
        return Refused(ConditionalDrainRefusal::UnknownOwner);
    }
    if evidence.draining
        || evidence.busy
        || !evidence.activity_readable
        || evidence.settled != evidence.sessions
    {
        return Refused(ConditionalDrainRefusal::HostBusy);
    }
    if evidence.attached {
        return Refused(ConditionalDrainRefusal::HostAttached);
    }
    // An isolate's last snapshot cannot prove it stayed idle until this host's admission closed: fail closed rather
    // than park an automatic turn that started in that unseen interval.
    if evidence.worker {
        return Refused(ConditionalDrainRefusal::DrainUnsupported);
    }
    Drained
}

/// The wire answer: success with `{ action: "drained" }`, or a refusal with `{ action: "refuse", reason }`.
pub fn conditional_drain_response(id: Option<&Value>, decision: ConditionalDrainDecision) -> Value {
    let mut response = Map::new();
    if let Some(id) = id.filter(|id| !id.is_null()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), DRAIN_IF_IDLE_COMMAND.into());
    response.insert("success".into(), true.into());
    let mut data = Map::new();
    match decision {
        ConditionalDrainDecision::Drained => {
            data.insert("action".into(), "drained".into());
        }
        ConditionalDrainDecision::Refused(reason) => {
            data.insert("action".into(), "refuse".into());
            data.insert("reason".into(), reason.as_str().into());
        }
    }
    response.insert("data".into(), Value::Object(data));
    Value::Object(response)
}

/// The settle, made from a `drain_if_idle` answer (`data.action`, `data.reason`): `None` when the answer is not one.
pub fn conditional_drain_decision(data: &Value) -> Option<ConditionalDrainRefusal> {
    match data.get("action").and_then(Value::as_str) {
        Some("drained") => None,
        _ => data
            .get("reason")
            .and_then(Value::as_str)
            .and_then(ConditionalDrainRefusal::from_reason),
    }
}

pub fn conditional_drain_command(id: &str, instance_id: &str) -> Value {
    json!({"id": id, "type": DRAIN_IF_IDLE_COMMAND, "instanceId": instance_id})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> ConditionalDrainEvidence {
        ConditionalDrainEvidence {
            draining: false,
            busy: false,
            activity_readable: true,
            settled: 2,
            sessions: 2,
            attached: false,
            worker: false,
        }
    }

    #[test]
    fn an_idle_unattached_host_drains_and_each_refusal_names_its_cause() {
        assert_eq!(
            close_idle_drain_admission("h", "h", evidence()),
            ConditionalDrainDecision::Drained
        );
        assert_eq!(
            close_idle_drain_admission("other", "h", evidence()),
            ConditionalDrainDecision::Refused(ConditionalDrainRefusal::UnknownOwner)
        );
        for (changed, reason) in [
            (
                ConditionalDrainEvidence {
                    draining: true,
                    ..evidence()
                },
                "host_busy",
            ),
            (
                ConditionalDrainEvidence {
                    busy: true,
                    ..evidence()
                },
                "host_busy",
            ),
            (
                ConditionalDrainEvidence {
                    activity_readable: false,
                    ..evidence()
                },
                "host_busy",
            ),
            (
                ConditionalDrainEvidence {
                    settled: 1,
                    ..evidence()
                },
                "host_busy",
            ),
            (
                ConditionalDrainEvidence {
                    attached: true,
                    ..evidence()
                },
                "host_attached",
            ),
            (
                ConditionalDrainEvidence {
                    worker: true,
                    ..evidence()
                },
                "drain_unsupported",
            ),
        ] {
            assert_eq!(
                close_idle_drain_admission("h", "h", changed),
                ConditionalDrainDecision::Refused(
                    ConditionalDrainRefusal::from_reason(reason).expect("reason")
                )
            );
        }
    }

    #[test]
    fn the_wire_answer_and_the_read_back_agree() {
        let refused = conditional_drain_response(
            None,
            ConditionalDrainDecision::Refused(ConditionalDrainRefusal::HostAttached),
        );
        assert_eq!(
            refused["data"],
            json!({"action":"refuse","reason":"host_attached"})
        );
        assert_eq!(
            conditional_drain_decision(&refused["data"]),
            Some(ConditionalDrainRefusal::HostAttached)
        );
        let drained =
            conditional_drain_response(Some(&json!("d")), ConditionalDrainDecision::Drained);
        assert_eq!(drained["command"], "drain_if_idle");
        assert_eq!(conditional_drain_decision(&drained["data"]), None);
        assert_eq!(conditional_drain_decision(&json!({"action":"other"})), None);
    }
}
