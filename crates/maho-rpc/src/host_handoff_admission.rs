//! The running host's own say over a generation handoff (senpi `host-handoff-admission.ts`, senpi#7044), and the
//! GRANT that say produces.
//!
//! The older-engine refusal of senpi#7018 ran only in the requester of a handoff, so a client released before it could
//! hand a newer host down to its older engine. The host now judges the successor itself, and a verdict alone is not
//! enough: a requester that ignores a refusal must not be able to drain the host anyway. Two records give the host
//! that say, and only the second one drains:
//!
//! - `admit_handoff { successor_engine, allow_downgrade?, downgrade_consent? }` asks before a requester spawns
//!   anything. The host answers with the same ordering rule its idle handover applies (`olderEngineDetail`, senpi CalVer
//!   only). An admission is a GRANT: `{ admitted: true, admission_id, expires_in_ms }`, held for the connection it was
//!   asked on and BOUND to the engine it admitted. `allow_downgrade` counts only with the operator's consent record in
//!   this generation's directory (`host_downgrade_consent`); without it the flag is ignored, logged, and the successor
//!   is judged like any other.
//! - `drain_for_handoff { admission_id }` is the drain request itself. It is honoured only for the live grant of the
//!   connection it arrives on, and uses that grant up; anything else is refused `unknown_admission` and drains nothing.
//!   The stated engine is then checked against the real one: the generation that now answers on the public socket must
//!   report the engine the grant admitted (`host_public_owner`), or the drain is refused `successor_mismatch`. A host
//!   still answering its public socket itself (no successor took it: an ensure retiring a flat-record host) drains only
//!   while it holds no session.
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
use crate::host_public_owner::PublicSocketOwner;
use maho_core::engine_build_identity::{
    EngineBuildIdentity, engine_identity_of, older_engine_detail,
};
use serde_json::{Map, Value, json};
use std::pin::Pin;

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

/// Why a stated successor engine was rejected: the request's `successor_engine` is not `{ text, ordinal }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireEngineError;

/// A requester's stated engine `{ text, ordinal }`: `Ok(None)` when it sent none, `Err(WireEngineError)` when what it
/// sent is malformed.
pub fn parse_wire_engine(
    value: Option<&Value>,
) -> Result<Option<EngineBuildIdentity>, WireEngineError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let object = value.as_object().ok_or(WireEngineError)?;
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .ok_or(WireEngineError)?;
    let ordinal = object
        .get("ordinal")
        .and_then(crate::host_protocol_info::parse_engine_ordinal)
        .ok_or(WireEngineError)?;
    Ok(Some(engine_identity_of(text, ordinal)))
}

/// The host's verdict on a successor engine a requester stated, judged against this host's own `engine`.
/// `downgrade_authorized`: the request said `allow_downgrade` AND presented the operator's consent.
pub fn judge_handoff_admission(
    record: &Map<String, Value>,
    engine: &EngineBuildIdentity,
    downgrade_authorized: bool,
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
        Err(_) => {
            return HandoffAdmission::Refused {
                reason: "invalid_request",
                detail: "successor_engine must be { text, ordinal: [y, m, d, n, epoch] }".into(),
            };
        }
    };
    if downgrade_authorized {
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

/// The socket owner that answers, and whether it is this host itself.
pub type PublicOwnerFuture =
    Pin<Box<dyn std::future::Future<Output = Option<(PublicSocketOwner, bool)>> + Send>>;
pub type PublicOwnerCallback = Box<dyn Fn() -> PublicOwnerFuture + Send + Sync>;
/// The sessions this host holds; it drains with no successor in place only when there are none.
pub type SessionCountFuture = Pin<Box<dyn std::future::Future<Output = usize> + Send>>;
pub type SessionCountCallback = Box<dyn Fn() -> SessionCountFuture + Send + Sync>;
/// Checks the presented nonce against the operator's fresh downgrade consent; uses it up.
pub type DowngradeConsentCallback = Box<dyn Fn(Option<&Value>) -> bool + Send + Sync>;

/// The host hooks a handoff admission needs: the host's own engine, the drain a used-up grant starts, its log, the
/// operator's consent, who answers on the public socket now, the sessions this host holds, and the clock grants expire
/// on (tests move it).
pub struct HandoffAdmissionHooks {
    pub engine: EngineBuildIdentity,
    pub drain: Box<dyn Fn(AdmittedDrain) + Send + Sync>,
    pub log: Box<dyn Fn(String) + Send + Sync>,
    /// Whether the presented nonce names the operator's fresh downgrade consent in this generation's directory; uses
    /// it up.
    pub consent: DowngradeConsentCallback,
    /// Who answers on this host's public socket now: the second value is `true` while it is still this host.
    pub public_owner: PublicOwnerCallback,
    /// The sessions this host holds.
    pub session_count: SessionCountCallback,
    pub now: Option<Box<dyn Fn() -> i64 + Send + Sync>>,
}

/// The grant a drain was admitted by: the host's own record of what may start from that drain (senpi#7044).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedDrain {
    pub id: String,
    /// Epoch ms after which the admission no longer licenses anything.
    pub expires_at: i64,
    /// The engine admitted; `None` only for an operator's downgrade whose binary stated none.
    pub engine: Option<EngineBuildIdentity>,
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
        let hooks = &self.hooks;
        let asked_downgrade = record.get("allow_downgrade").and_then(Value::as_bool) == Some(true);
        let authorized = asked_downgrade && (hooks.consent)(record.get("downgrade_consent"));
        if asked_downgrade && !authorized {
            (hooks.log)(
                "allow_downgrade ignored: no operator consent in this generation's directory backs it (only an operator's host handoff --allow-downgrade records one); judging the successor engine as stated"
                    .to_owned(),
            );
        }
        if let HandoffAdmission::Refused { reason, detail } =
            judge_handoff_admission(record, &hooks.engine, authorized)
        {
            self.grants().remove(connection);
            (hooks.log)(format!("handoff admission refused ({reason}): {detail}"));
            return answer(record, json!({"refused": reason, "detail": detail}));
        }
        let successor = parse_wire_engine(record.get("successor_engine"))
            .ok()
            .flatten();
        let stated = successor
            .as_ref()
            .map_or("unstated", |engine| engine.text.as_str())
            .to_owned();
        let grant = AdmittedDrain {
            id: uuid::Uuid::new_v4().to_string(),
            expires_at: self.now() + HANDOFF_ADMISSION_TTL_MS as i64,
            engine: successor,
        };
        let id = grant.id.clone();
        self.grants().insert(connection.to_owned(), grant);
        if authorized {
            (hooks.log)(format!(
                "handoff admitted by the operator's allow_downgrade: successor engine {stated} replaces this host's {} (admission {id})",
                hooks.engine.text
            ));
        } else {
            (hooks.log)(format!(
                "handoff admitted: successor engine {stated} (admission {id})"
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
    pub async fn drain(&self, record: &Map<String, Value>, connection: &str) -> HandoffDrainAnswer {
        let presented = record.get("admission_id").and_then(Value::as_str);
        // Check and consume the single-use grant under one lock: two concurrent `drain_for_handoff` records of
        // the same connection can never both pass it (senpi#7044).
        let live = {
            let mut grants = self.grants();
            let grant = grants.get(connection).cloned();
            let expired = grant
                .as_ref()
                .is_some_and(|grant| self.now() >= grant.expires_at);
            let live = grant
                .as_ref()
                .filter(|grant| presented == Some(grant.id.as_str()) && !expired)
                .cloned();
            if live.is_some() || expired {
                grants.remove(connection);
            }
            live
        };
        let Some(live) = live else {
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
        if let Some(mismatch) = self.successor_mismatch(&live).await {
            (self.hooks.log)(format!(
                "drain_for_handoff refused for admission {}: {mismatch}; still serving",
                live.id
            ));
            return HandoffDrainAnswer {
                answer: answer(
                    record,
                    json!({"refused": "successor_mismatch", "detail": mismatch}),
                ),
                admitted: None,
            };
        }
        (self.hooks.log)(format!(
            "draining for the admitted handoff {} (successor engine {})",
            live.id,
            live.engine
                .as_ref()
                .map_or("unstated", |engine| engine.text.as_str())
        ));
        HandoffDrainAnswer {
            answer: answer(record, json!({"draining": true})),
            admitted: Some(live),
        }
    }

    /// Why the generation now on the public socket is not the one `grant` admitted, or `None` when it is.
    async fn successor_mismatch(&self, grant: &AdmittedDrain) -> Option<String> {
        let owner = (self.hooks.public_owner)().await;
        let Some((owner, self_owner)) = owner else {
            return Some(
                "nothing answers on the public socket, so no successor can be shown to run the admitted engine"
                    .to_owned(),
            );
        };
        if self_owner {
            let sessions = (self.hooks.session_count)().await;
            return if sessions == 0 {
                None
            } else {
                Some(format!(
                    "no successor owns the public socket yet and this host holds {sessions} session{}",
                    if sessions == 1 { "" } else { "s" }
                ))
            };
        }
        let Some(engine) = &grant.engine else {
            return None;
        };
        if let Some(owner_engine) = &owner.engine
            && same_engine(owner_engine, engine)
        {
            return None;
        }
        Some(format!(
            "the generation that took the public socket reports engine {}, not the {} this host admitted",
            owner
                .engine
                .as_ref()
                .map_or("none", |engine| engine.text.as_str()),
            engine.text
        ))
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

fn same_engine(a: &EngineBuildIdentity, b: &EngineBuildIdentity) -> bool {
    a.text == b.text && a.ordinal == b.ordinal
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_grant_cannot_be_reused_while_the_first_drain_checks_its_successor() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let admissions = Arc::new(HostHandoffAdmissions::new(HandoffAdmissionHooks {
            engine: engine_identity_of("test", [0.0; 5]),
            drain: Box::new(|_| {}),
            log: Box::new(|_| {}),
            consent: Box::new(|_| false),
            public_owner: Box::new({
                let entered = entered.clone();
                let release = release.clone();
                move || {
                    let entered = entered.clone();
                    let release = release.clone();
                    Box::pin(async move {
                        entered.notify_one();
                        release.notified().await;
                        Some((
                            PublicSocketOwner {
                                instance_id: None,
                                engine: None,
                            },
                            true,
                        ))
                    })
                }
            }),
            session_count: Box::new(|| Box::pin(async { 0 })),
            now: Some(Box::new(|| 0)),
        }));
        admissions.grants().insert(
            "peer".into(),
            AdmittedDrain {
                id: "grant".into(),
                expires_at: 1,
                engine: None,
            },
        );
        let record = json!({"type": DRAIN_FOR_HANDOFF_COMMAND, "admission_id": "grant"})
            .as_object()
            .unwrap()
            .clone();
        let first = tokio::spawn({
            let admissions = admissions.clone();
            let record = record.clone();
            async move { admissions.drain(&record, "peer").await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .expect("first drain did not reach successor check");
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            admissions.drain(&record, "peer"),
        )
        .await
        .expect("second drain must be refused without waiting for the successor");
        assert!(second.admitted.is_none());
        assert_eq!(second.answer["data"]["refused"], "unknown_admission");
        release.notify_one();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), first)
            .await
            .expect("first drain did not finish")
            .unwrap();
        assert!(first.admitted.is_some());
    }

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    fn engine(day: i64) -> EngineBuildIdentity {
        engine_identity_of(
            &format!("2026.12.{day}"),
            [2026.0, 12.0, day as f64, 0.0, 0.0],
        )
    }

    fn record(value: Value) -> Map<String, Value> {
        value.as_object().expect("a record").clone()
    }

    fn admit_request(day: i64) -> Map<String, Value> {
        record(json!({
            "id": "a",
            "type": ADMIT_HANDOFF_COMMAND,
            "successor_engine": {"text": format!("2026.12.{day}"), "ordinal": [2026, 12, day, 0, 0]},
        }))
    }

    fn drain_request(admission_id: &Value) -> Map<String, Value> {
        record(json!({"id": "d", "type": DRAIN_FOR_HANDOFF_COMMAND, "admission_id": admission_id}))
    }

    /// A host running engine day 20 that no successor replaced yet, whose operator consented to the nonce "operator".
    struct Host {
        admissions: HostHandoffAdmissions,
        owner: Arc<Mutex<Option<(PublicSocketOwner, bool)>>>,
        sessions: Arc<AtomicUsize>,
        now: Arc<AtomicI64>,
    }

    fn host() -> Host {
        let owner = Arc::new(Mutex::new(Some((
            PublicSocketOwner {
                instance_id: None,
                engine: Some(engine(20)),
            },
            true,
        ))));
        let sessions = Arc::new(AtomicUsize::new(0));
        let now = Arc::new(AtomicI64::new(0));
        let admissions = HostHandoffAdmissions::new(HandoffAdmissionHooks {
            engine: engine(20),
            drain: Box::new(|_| {}),
            log: Box::new(|_| {}),
            consent: Box::new(|nonce: Option<&Value>| {
                nonce.and_then(Value::as_str) == Some("operator")
            }),
            public_owner: Box::new({
                let owner = owner.clone();
                move || {
                    let owner = owner.lock().unwrap().clone();
                    Box::pin(async move { owner })
                }
            }),
            session_count: Box::new({
                let sessions = sessions.clone();
                move || {
                    let sessions = sessions.load(Ordering::SeqCst);
                    Box::pin(async move { sessions })
                }
            }),
            now: Some(Box::new({
                let now = now.clone();
                move || now.load(Ordering::SeqCst)
            })),
        });
        Host {
            admissions,
            owner,
            sessions,
            now,
        }
    }

    impl Host {
        /// The id of a grant issued to `connection` for engine day 21.
        fn grant(&self, connection: &str) -> Value {
            let answer = self.admissions.admit(&admit_request(21), connection);
            assert_eq!(answer["data"]["admitted"], true, "{answer}");
            answer["data"]["admission_id"].clone()
        }

        async fn drain(&self, id: &Value, connection: &str) -> HandoffDrainAnswer {
            self.admissions.drain(&drain_request(id), connection).await
        }
    }

    // senpi#7044: the host judges the stated successor itself, and a refusal clears what the connection held.
    #[tokio::test]
    async fn an_older_successor_is_refused_and_takes_the_connections_grant_with_it() {
        let host = host();
        let id = host.grant("peer");
        let refused = host.admissions.admit(&admit_request(19), "peer");
        assert_eq!(refused["id"], "a");
        assert_eq!(refused["success"], true);
        assert_eq!(refused["data"]["refused"], "older_engine");
        let drained = host.drain(&id, "peer").await;
        assert_eq!(drained.answer["data"]["refused"], "unknown_admission");
        assert!(drained.admitted.is_none());
    }

    // senpi#7044: `allow_downgrade` authorizes nothing by itself; only the operator's recorded consent does.
    #[test]
    fn a_downgrade_is_admitted_only_with_the_operators_consent() {
        let host = host();
        for (consent, admitted) in [
            (Value::Null, false),
            (json!("forged"), false),
            (json!("operator"), true),
        ] {
            let mut request = admit_request(19);
            request.insert("allow_downgrade".into(), true.into());
            request.insert("downgrade_consent".into(), consent.clone());
            let answer = host.admissions.admit(&request, "peer");
            assert_eq!(
                answer["data"]["admitted"] == true,
                admitted,
                "{consent}: {answer}"
            );
        }
        // A consent presented without asking for the downgrade does not authorize one either.
        let mut request = admit_request(19);
        request.insert("downgrade_consent".into(), "operator".into());
        assert_eq!(
            host.admissions.admit(&request, "peer")["data"]["refused"],
            "older_engine"
        );
    }

    #[test]
    fn a_malformed_or_unstated_successor_is_never_admitted() {
        let host = host();
        for (key, value, reason) in [
            ("allow_downgrade", json!("yes"), "invalid_request"),
            (
                "successor_engine",
                json!({"text": "2026.12.21"}),
                "invalid_request",
            ),
            (
                "successor_engine",
                json!({"text": "2026.12.21", "ordinal": [2026, 12, 21]}),
                "invalid_request",
            ),
        ] {
            let mut request = admit_request(21);
            request.insert(key.into(), value.clone());
            assert_eq!(
                host.admissions.admit(&request, "peer")["data"]["refused"],
                reason,
                "{key}: {value}"
            );
        }
        let mut unstated = admit_request(21);
        unstated.remove("successor_engine");
        assert_eq!(
            host.admissions.admit(&unstated, "peer")["data"]["refused"],
            "older_engine"
        );
    }

    // senpi#7044: a grant belongs to the connection it was issued on, and a foreign or wrong claim does not spend it.
    #[tokio::test]
    async fn only_the_admitting_connection_drains_and_only_once() {
        let host = host();
        let id = host.grant("peer");
        for (presented, connection) in [(&id, "intruder"), (&json!("guess"), "peer")] {
            let refused = host.drain(presented, connection).await;
            assert_eq!(refused.answer["data"]["refused"], "unknown_admission");
            assert!(refused.admitted.is_none());
        }
        let drained = host.drain(&id, "peer").await;
        assert_eq!(drained.answer["data"]["draining"], true);
        let admitted = drained.admitted.expect("the grant drains");
        assert_eq!(admitted.id, id.as_str().expect("an id"));
        assert_eq!(admitted.engine, Some(engine(21)));
        let replayed = host.drain(&id, "peer").await;
        assert_eq!(replayed.answer["data"]["refused"], "unknown_admission");
    }

    #[tokio::test]
    async fn a_grant_ends_with_its_connection_and_at_its_deadline() {
        let host = host();
        let released = host.grant("peer");
        host.admissions.release("peer");
        assert!(host.drain(&released, "peer").await.admitted.is_none());

        let ttl = i64::try_from(HANDOFF_ADMISSION_TTL_MS).expect("a small ttl");
        let live = host.grant("peer");
        host.now.store(ttl - 1, Ordering::SeqCst);
        assert!(host.drain(&live, "peer").await.admitted.is_some());
        let expired = host.grant("peer");
        host.now.store(ttl - 1 + ttl, Ordering::SeqCst);
        assert!(host.drain(&expired, "peer").await.admitted.is_none());
    }

    // senpi#7044: the generation on the public socket must run the admitted engine, or, while no successor took it,
    // this host must hold no session.
    #[tokio::test]
    async fn a_drain_needs_the_admitted_engine_on_the_public_socket() {
        let successor = |day| {
            Some((
                PublicSocketOwner {
                    instance_id: Some("next".into()),
                    engine: Some(engine(day)),
                },
                false,
            ))
        };
        let itself = host().owner.lock().unwrap().clone();
        for (owner, sessions, drains) in [
            (successor(21), 3, true),
            (successor(22), 0, false),
            (None, 0, false),
            (itself.clone(), 0, true),
            (itself, 1, false),
        ] {
            let host = host();
            let id = host.grant("peer");
            *host.owner.lock().unwrap() = owner.clone();
            host.sessions.store(sessions, Ordering::SeqCst);
            let answered = host.drain(&id, "peer").await;
            assert_eq!(answered.admitted.is_some(), drains, "{owner:?} {sessions}");
            if !drains {
                assert_eq!(answered.answer["data"]["refused"], "successor_mismatch");
            }
        }
    }
}
