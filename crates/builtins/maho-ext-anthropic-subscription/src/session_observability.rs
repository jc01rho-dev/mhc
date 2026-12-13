use crate::{continuity_turn_cost::ContinuityTurnCost, session_continuity::sanitize_reason};
use std::collections::VecDeque;
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub kind: String,
    pub reason: String,
    pub delta_messages: usize,
    pub payload_bytes: Option<usize>,
    pub collapsed_directives: Option<usize>,
    pub session_id: Option<String>,
    pub settings_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_changed: Option<bool>,
    /// senpi#1975: first diverged field path behind an assistant_rewritten decision. Paths only, never values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diverged_path: Option<String>,
    /// senpi#1977: how a flatten/bootstrap re-sent the history, as native frames or one flat message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_mode: Option<String>,
    /// A flatten the user or session tree asked for (compaction, model switch, navigation), not lost continuity (senpi#1976).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_rebuild: Option<bool>,
    /// The retained attempt's cache bill, when its SDK `result` reported it (senpi#1976).
    #[serde(flatten)]
    pub cost: ContinuityTurnCost,
}
/// Reasons whose flatten is an expected context rebuild; every other flatten reason is lost continuity (senpi#1976).
const EXPECTED_REBUILD_REASONS: [&str; 5] = [
    "tainted_compaction",
    "model_changed",
    "branch_diverged",
    "tainted_fork",
    "cross_root_unsupported",
];
pub fn is_expected_rebuild(reason: &str) -> bool {
    EXPECTED_REBUILD_REASONS.contains(&reason)
}
#[derive(Default)]
pub struct PendingCloseCauses {
    causes: VecDeque<(String, String)>,
}
impl PendingCloseCauses {
    pub fn record(&mut self, session: &str, reason: &str) -> String {
        self.causes.retain(|(id, _)| id != session);
        if self.causes.len() >= 256 {
            self.causes.pop_front();
        }
        let cause = sanitize_reason(reason);
        self.causes.push_back((session.into(), cause.clone()));
        cause
    }
    pub fn peek(&self, session: &str) -> Option<&str> {
        self.causes
            .iter()
            .find(|(id, _)| id == session)
            .map(|(_, cause)| cause.as_str())
    }
    pub fn consume(&mut self, session: &str) -> Option<String> {
        let index = self.causes.iter().position(|(id, _)| id == session)?;
        self.causes.remove(index).map(|(_, reason)| reason)
    }
}
pub struct SyncObservationInput<'a> {
    pub kind: &'a str,
    pub reason: Option<&'a str>,
    pub delta_messages: usize,
    pub first_turn: bool,
    pub session: &'a str,
    pub payload_bytes: Option<usize>,
    pub collapsed_directives: Option<usize>,
    pub settings_source: Option<&'a str>,
    pub seat: Option<&'a str>,
    pub seat_changed: Option<bool>,
    pub diverged_path: Option<&'a str>,
    pub replay_mode: Option<&'a str>,
}
pub fn observe(input: SyncObservationInput<'_>, pending: &mut PendingCloseCauses) -> Observation {
    // Only fork and flatten decisions name a diverged path; a delta never does.
    let diverged_path = if input.kind == "incremental" {
        None
    } else {
        input.diverged_path.map(str::to_owned)
    };
    let (kind, reason) = match input.kind {
        "incremental" => ("delta", "prefix_matched".into()),
        "resume" => {
            let cause = if input.reason == Some("registry_miss") {
                pending.consume(input.session)
            } else {
                None
            };
            (
                "fork",
                cause.unwrap_or_else(|| {
                    input
                        .reason
                        .map(sanitize_reason)
                        .unwrap_or_else(|| "branch_resume".into())
                }),
            )
        }
        _ => {
            let reason = if input.reason == Some("registry_miss") {
                pending.peek(input.session).map(str::to_owned)
            } else {
                None
            }
            .unwrap_or_else(|| sanitize_reason(input.reason.unwrap_or_default()));
            (
                if input.first_turn && reason == "registry_miss" {
                    "bootstrap"
                } else {
                    "flatten"
                },
                reason,
            )
        }
    };
    let cold = input.kind == "cold-seed";
    let expected_rebuild = (kind == "flatten" && is_expected_rebuild(&reason)).then_some(true);
    Observation {
        kind: kind.into(),
        reason,
        delta_messages: input.delta_messages,
        payload_bytes: if cold { input.payload_bytes } else { None },
        collapsed_directives: if cold {
            input.collapsed_directives
        } else {
            None
        },
        session_id: Some(input.session.into()),
        settings_source: input.settings_source.map(str::to_owned),
        seat: input.seat.map(str::to_owned),
        seat_changed: input.seat_changed,
        diverged_path,
        replay_mode: if cold {
            input.replay_mode.map(str::to_owned)
        } else {
            None
        },
        expected_rebuild,
        ..Default::default()
    }
}
pub struct StagedDecision {
    pub observation: Observation,
    emitted: bool,
}
impl StagedDecision {
    pub fn new(observation: Observation) -> Self {
        Self {
            observation,
            emitted: false,
        }
    }
    pub fn emit(
        &mut self,
        cost: ContinuityTurnCost,
        before: impl FnOnce(),
        mut on_decision: impl FnMut(&Observation),
        mut boundary: impl FnMut(&Observation),
    ) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        before();
        let observation = Observation {
            cost,
            ..self.observation.clone()
        };
        on_decision(&observation);
        boundary(&observation);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_causes_are_fifo_bounded_and_rerecord_moves_to_back() {
        let mut pending = PendingCloseCauses::default();
        for n in 0..256 {
            pending.record(&n.to_string(), "compaction");
        }
        pending.record("0", "tainted:abort");
        pending.record("256", "fork");
        assert!(pending.peek("1").is_none());
        assert_eq!(pending.consume("0").as_deref(), Some("tainted_abort"));
        assert!(pending.peek("0").is_none());
    }
    #[test]
    fn diverged_path_rides_fork_and_flatten_decisions_only() {
        let mut pending = PendingCloseCauses::default();
        let input = |kind, reason| SyncObservationInput {
            kind,
            reason,
            delta_messages: 1,
            first_turn: false,
            session: "s",
            payload_bytes: None,
            collapsed_directives: None,
            settings_source: None,
            seat: None,
            seat_changed: None,
            diverged_path: Some("content[0].text"),
            replay_mode: None,
        };
        let fork = observe(input("resume", Some("assistant_rewritten")), &mut pending);
        assert_eq!(fork.diverged_path.as_deref(), Some("content[0].text"));
        assert_eq!(
            serde_json::to_value(&fork).expect("fork")["divergedPath"],
            "content[0].text"
        );
        let flatten = observe(
            input("cold-seed", Some("assistant_rewritten")),
            &mut pending,
        );
        assert_eq!(flatten.diverged_path.as_deref(), Some("content[0].text"));
        let delta = observe(input("incremental", None), &mut pending);
        assert!(delta.diverged_path.is_none());
        assert!(
            serde_json::to_value(&delta)
                .expect("delta")
                .get("divergedPath")
                .is_none()
        );
    }
    #[test]
    fn cold_seed_peeks_until_retained_emit_and_emit_is_one_shot() {
        let mut pending = PendingCloseCauses::default();
        pending.record("s", "interrupt failed");
        let observation = observe(
            SyncObservationInput {
                kind: "cold-seed",
                reason: Some("registry_miss"),
                delta_messages: 2,
                first_turn: true,
                session: "s",
                payload_bytes: Some(42),
                collapsed_directives: None,
                settings_source: None,
                seat: Some("12345678"),
                seat_changed: Some(false),
                diverged_path: None,
                replay_mode: None,
            },
            &mut pending,
        );
        assert_eq!(observation.reason, "abort_timeout");
        assert_eq!(pending.peek("s"), Some("abort_timeout"));
        let encoded = serde_json::to_value(&observation).expect("observation");
        assert_eq!(encoded["seat"], "12345678");
        assert_eq!(encoded["seatChanged"], false);
        let mut staged = StagedDecision::new(observation);
        let mut emitted = 0;
        staged.emit(
            ContinuityTurnCost::default(),
            || {
                pending.consume("s");
            },
            |_| {},
            |_| emitted += 1,
        );
        staged.emit(
            ContinuityTurnCost::default(),
            || panic!("already emitted"),
            |_| {},
            |_| emitted += 1,
        );
        assert_eq!(emitted, 1);
        assert!(pending.peek("s").is_none());
    }
    #[test]
    fn only_a_flatten_the_session_asked_for_is_an_expected_rebuild() {
        for (reason, expected) in [
            ("tainted_compaction", true),
            ("model_changed", true),
            ("branch_diverged", true),
            ("tainted_fork", true),
            ("cross_root_unsupported", true),
            ("assistant_rewritten", false),
            ("registry_miss", false),
            ("sent_stream_diverged", false),
            ("resume_initialization_failed", false),
        ] {
            let session = format!("classify-{reason}");
            let observation = observe(
                SyncObservationInput {
                    kind: "cold-seed",
                    reason: Some(reason),
                    delta_messages: 3,
                    first_turn: false,
                    session: &session,
                    payload_bytes: None,
                    collapsed_directives: None,
                    settings_source: None,
                    seat: None,
                    seat_changed: None,
                    diverged_path: None,
                    replay_mode: None,
                },
                &mut PendingCloseCauses::default(),
            );
            assert_eq!(observation.kind, "flatten", "{reason}");
            assert_eq!(
                observation.expected_rebuild,
                expected.then_some(true),
                "{reason}"
            );
        }
    }
    #[test]
    fn the_turn_cost_rides_on_the_emitted_observation_not_on_the_staged_one() {
        let mut pending = PendingCloseCauses::default();
        let observation = observe(
            SyncObservationInput {
                kind: "cold-seed",
                reason: Some("tainted_compaction"),
                delta_messages: 2,
                first_turn: false,
                session: "s",
                payload_bytes: None,
                collapsed_directives: None,
                settings_source: None,
                seat: None,
                seat_changed: None,
                diverged_path: None,
                replay_mode: None,
            },
            &mut pending,
        );
        let cost = ContinuityTurnCost {
            cache_read: Some(0),
            cache_write: Some(397_299),
            input_tokens: Some(12),
            num_turns: Some(2),
        };
        let mut staged = StagedDecision::new(observation);
        let mut seen = Vec::new();
        staged.emit(cost, || {}, |emitted| seen.push(emitted.clone()), |_| {});
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].cost, cost);
        assert_eq!(staged.observation.cost, ContinuityTurnCost::default());
        let encoded = serde_json::to_value(&seen[0]).expect("observation");
        assert_eq!(encoded["expectedRebuild"], true);
        assert_eq!(encoded["cacheWrite"], 397_299);
        assert_eq!(encoded["numTurns"], 2);
    }
}
