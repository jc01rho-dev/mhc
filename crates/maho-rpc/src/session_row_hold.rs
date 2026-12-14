//! Port of senpi packages/coding-agent/src/modes/rpc/session-row-hold.ts.
//!
//! The hold a `list_sessions` / `session_status` row reports: the one a peer cannot release first. A run fence alone
//! does not pause the session, so it is never reported. A history the model refuses (`blocked_by_history`,
//! senpi#8003) holds automatic turns only, so a person's or parent's hold outranks it, as does `interrupted-run`.

use maho_core::engine_turn_hold::{HoldKind, INTERRUPTED_RUN_HOLD_KEY, SessionHold};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The public keys a row names for each kind (senpi `SESSION_ROW_HOLD_KEYS`).
pub fn public_keys(kind: HoldKind) -> &'static [&'static str] {
    match kind {
        HoldKind::SessionHold => &["interrupted-run", "session_hold"],
        HoldKind::InheritedHold => &["inherited_hold"],
        HoldKind::Unattended => &["unattended", "closing", "host-drain"],
        HoldKind::RunFence => &[],
        HoldKind::BlockedByHistory => &["blocked-by-history"],
    }
}

fn iso_or_undefined(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    if value.chars().count() > 27 {
        return None;
    }
    let parsed = chrono::DateTime::parse_from_rfc3339(value).ok()?;
    (parsed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) == value).then(|| value.to_owned())
}

/// Copy only the bounded public fields; restored ledger data is otherwise private (senpi#8003).
fn blocked_by_history_data(data: Option<&Value>) -> Option<Value> {
    let data = data?;
    let model = data.get("model").and_then(Value::as_str)?;
    if model.chars().count() > 256 {
        return None;
    }
    let refusals = data.get("refusals")?.as_i64()?;
    if refusals < 0 {
        return None;
    }
    let since = iso_or_undefined(data.get("since")?)?;
    Some(json!({"model": model, "refusals": refusals, "since": since}))
}

/// The row hold of `holds` (senpi `sessionRowHold`), with `queue_depth` counting the session's pending deliveries.
pub fn session_row_hold(holds: &[SessionHold], queue_depth: usize) -> Option<Value> {
    let hold = holds
        .iter()
        .find(|hold| {
            hold.kind == HoldKind::InheritedHold
                || (hold.kind == HoldKind::SessionHold && hold.key != INTERRUPTED_RUN_HOLD_KEY)
        })
        .or_else(|| holds.iter().find(|hold| hold.kind == HoldKind::SessionHold))
        .or_else(|| {
            holds
                .iter()
                .find(|hold| hold.kind == HoldKind::BlockedByHistory)
        })
        .or_else(|| holds.iter().find(|hold| hold.kind == HoldKind::Unattended))?;
    if hold.kind == HoldKind::RunFence {
        return None;
    }
    let family = if hold.kind == HoldKind::SessionHold
        && hold
            .key
            .strip_prefix("session_hold:")
            .is_some_and(|digits| {
                !digits.is_empty()
                    && digits.len() <= 16
                    && digits.chars().all(|digit| digit.is_ascii_digit())
            }) {
        "session_hold"
    } else {
        hold.key.as_str()
    };
    let public = public_keys(hold.kind)
        .iter()
        .find(|literal| **literal == family)
        .copied()
        .unwrap_or("other");
    let mut row = json!({"kind": hold.kind.as_str(), "key": public, "queueDepth": queue_depth});
    if let Some(since) = iso_or_undefined(&Value::String(hold.since.clone())) {
        row["since"] = since.into();
    }
    if hold.kind == HoldKind::BlockedByHistory
        && let Some(data) = blocked_by_history_data(hold.data.as_ref())
    {
        row["data"] = data;
    }
    Some(row)
}

/// What a listing or status row says about why a session is paused, in the shape the status
/// stream carries (senpi#7583). The wire row itself is [`session_row_hold`]'s JSON value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRowHold {
    pub kind: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub queue_depth: usize,
    /// A blocked-by-history hold's bounded public data (senpi#8003); absent for every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// `sessionRowHold` over a session's live holds, its pending external deliveries being the queue depth.
pub fn live_row_hold(session: &maho_core::agent_session::AgentSession) -> Option<Value> {
    session_row_hold(
        &session.holds(),
        session.external_admission().pending_count(),
    )
}

/// A worker's row hold from its last published state (`holds` with `pausedHeldInputCount` as the queue depth). An
/// absent or `null` `holds` is no hold; an unreadable one is no hold too, logged once per worker session so a
/// repeated state publication does not flood stderr.
pub fn worker_state_row_hold(state: &Value) -> Option<SessionRowHold> {
    let holds = state.get("holds").filter(|holds| !holds.is_null())?;
    let holds = match serde_json::from_value::<Vec<SessionHold>>(holds.clone()) {
        Ok(holds) => holds,
        Err(error) => {
            static LOGGED: std::sync::LazyLock<
                std::sync::Mutex<std::collections::HashSet<String>>,
            > = std::sync::LazyLock::new(Default::default);
            let session = state["sessionId"].as_str().unwrap_or_default().to_owned();
            if LOGGED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session.clone())
            {
                eprintln!("senpi rpc worker session {session} published unreadable holds: {error}");
            }
            return None;
        }
    };
    let row = session_row_hold(
        &holds,
        state["pausedHeldInputCount"].as_u64().unwrap_or(0) as usize,
    )?;
    serde_json::from_value(row).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::policy_refusal_streak::BLOCKED_BY_HISTORY_HOLD_KEY;
    use std::collections::BTreeMap;

    fn hold(kind: HoldKind, key: &str, data: Option<Value>) -> SessionHold {
        SessionHold {
            kind,
            key: key.to_owned(),
            since: "2026-12-02T00:00:00.000Z".to_owned(),
            data,
            source_counts: BTreeMap::new(),
        }
    }

    #[test]
    fn reports_the_hold_a_peer_cannot_release_with_its_queue_depth() {
        let holds = [
            hold(HoldKind::RunFence, "run", None),
            hold(HoldKind::SessionHold, "session_hold:12", None),
        ];
        assert_eq!(
            session_row_hold(&holds, 3),
            Some(
                json!({"kind": "session_hold", "key": "session_hold", "since": "2026-12-02T00:00:00.000Z", "queueDepth": 3})
            )
        );
        assert_eq!(
            session_row_hold(&[hold(HoldKind::RunFence, "r", None)], 0),
            None
        );
        assert_eq!(
            session_row_hold(&[hold(HoldKind::SessionHold, "mystery", None)], 1)
                .map(|row| row["key"].clone()),
            Some(json!("other"))
        );
        // The wire key is camelCase: clients read `queueDepth`, never `queue_depth`.
        let row = session_row_hold(&[hold(HoldKind::SessionHold, "session_hold:12", None)], 3)
            .expect("a hold row");
        assert_eq!(row["queueDepth"], 3, "{row}");
        assert!(row.get("queue_depth").is_none(), "{row}");
    }

    // senpi held-session-row.test.ts, assertion for assertion.
    #[test]
    fn reports_the_blocked_history_with_its_public_data_below_a_persons_hold() {
        let since = "2026-12-02T00:00:00.000Z";
        let data = json!({"model": "faux/m", "refusals": 2, "since": since, "private": "x"});
        let blocked = hold(
            HoldKind::BlockedByHistory,
            BLOCKED_BY_HISTORY_HOLD_KEY,
            Some(data),
        );
        assert_eq!(
            session_row_hold(
                &[
                    blocked.clone(),
                    hold(HoldKind::Unattended, "unattended", None),
                ],
                1,
            ),
            Some(json!({
                "kind": "blocked_by_history",
                "key": "blocked-by-history",
                "since": since,
                "queueDepth": 1,
                "data": {"model": "faux/m", "refusals": 2, "since": since},
            }))
        );
        assert_eq!(
            session_row_hold(
                &[hold(
                    HoldKind::BlockedByHistory,
                    BLOCKED_BY_HISTORY_HOLD_KEY,
                    Some(json!("private")),
                )],
                0,
            ),
            Some(json!({
                "kind": "blocked_by_history",
                "key": "blocked-by-history",
                "since": since,
                "queueDepth": 0,
            }))
        );
        assert_eq!(
            session_row_hold(
                &[
                    blocked,
                    hold(
                        HoldKind::SessionHold,
                        "session_hold:1",
                        Some(json!({"localSeq": 1})),
                    ),
                ],
                0,
            )
            .map(|row| row["kind"].clone()),
            Some(json!("session_hold"))
        );
    }
}
