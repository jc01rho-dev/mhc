//! A paused session's hold as a listing/status row reports it (senpi `session-row-hold.ts`): why it is paused,
//! since when, and how many peer deliveries wait behind the hold (senpi#7583).
use serde::Serialize;

use maho_core::engine_turn_hold::{HoldKind, SessionHold};

/// The public run fences, which never pause the session on their own.
const SESSION_HOLD_KEYS: [&str; 2] = ["interrupted-run", "session_hold"];
const INHERITED_HOLD_KEYS: [&str; 1] = ["inherited_hold"];
const UNATTENDED_KEYS: [&str; 3] = ["unattended", "closing", "host-drain"];

/// What a listing or status row says about why a session is paused.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRowHold {
    pub kind: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    pub queue_depth: usize,
}

/// The hold a peer cannot release first: an inherited hold, then a session hold other than the interrupted run's,
/// then any session hold, then an unattended hold. A run fence alone does not pause the session.
pub fn session_row_hold(holds: &[SessionHold], pending: usize) -> Option<SessionRowHold> {
    let hold = holds
        .iter()
        .find(|hold| hold.kind == HoldKind::InheritedHold)
        .or_else(|| {
            holds
                .iter()
                .find(|hold| hold.kind == HoldKind::SessionHold && hold.key != "interrupted-run")
        })
        .or_else(|| holds.iter().find(|hold| hold.kind == HoldKind::SessionHold))
        .or_else(|| holds.iter().find(|hold| hold.kind == HoldKind::Unattended))?;
    let family = if hold.kind == HoldKind::SessionHold
        && hold.key.starts_with("session_hold:")
        && hold.key["session_hold:".len()..]
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        && (1..=16).contains(&(hold.key.len() - "session_hold:".len()))
    {
        "session_hold"
    } else {
        hold.key.as_str()
    };
    let keys: &[&str] = match hold.kind {
        HoldKind::SessionHold => &SESSION_HOLD_KEYS,
        HoldKind::InheritedHold => &INHERITED_HOLD_KEYS,
        HoldKind::Unattended => &UNATTENDED_KEYS,
        HoldKind::RunFence => &[],
    };
    Some(SessionRowHold {
        kind: hold.kind.as_str().to_owned(),
        key: keys
            .iter()
            .find(|literal| **literal == family)
            .map_or_else(|| "other".to_owned(), |literal| (*literal).to_owned()),
        since: valid_since(&hold.since),
        queue_depth: pending,
    })
}

/// A worker's row hold from its last published state (`holds` with `pausedHeldInputCount` as the queue depth). An
/// absent or `null` `holds` is no hold; an unreadable one is no hold too, logged once per worker session so a
/// repeated state publication does not flood stderr.
pub fn worker_state_row_hold(state: &serde_json::Value) -> Option<SessionRowHold> {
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
    session_row_hold(
        &holds,
        state["pausedHeldInputCount"].as_u64().unwrap_or(0) as usize,
    )
}

/// `since` a row reports only when it parses back to itself, as senpi does.
fn valid_since(since: &str) -> Option<String> {
    if since.len() > 27 {
        return None;
    }
    let parsed = chrono::DateTime::parse_from_rfc3339(since).ok()?;
    (parsed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) == since).then(|| since.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::engine_turn_hold::HoldKind;

    fn hold(kind: HoldKind, key: &str, since: &str) -> SessionHold {
        SessionHold {
            kind,
            key: key.to_owned(),
            since: since.to_owned(),
            data: None,
            source_counts: Default::default(),
        }
    }

    #[test]
    fn reports_the_hold_a_peer_cannot_release_with_its_queue_depth() {
        let holds = [
            hold(HoldKind::RunFence, "run", "2026-11-27T00:00:00.000Z"),
            hold(
                HoldKind::SessionHold,
                "session_hold:12",
                "2026-11-27T00:00:00.000Z",
            ),
        ];
        assert_eq!(
            session_row_hold(&holds, 3),
            Some(SessionRowHold {
                kind: "session_hold".into(),
                key: "session_hold".into(),
                since: Some("2026-11-27T00:00:00.000Z".into()),
                queue_depth: 3,
            })
        );
        let inherited = [hold(HoldKind::InheritedHold, "inherited_hold", "junk")];
        assert_eq!(
            session_row_hold(&inherited, 0).map(|hold| (hold.kind, hold.key, hold.since)),
            Some(("inherited_hold".into(), "inherited_hold".into(), None))
        );
        // An inherited hold outranks a session hold however the holds are ordered.
        for holds in [
            [
                hold(
                    HoldKind::SessionHold,
                    "session_hold:12",
                    "2026-11-27T00:00:00.000Z",
                ),
                hold(
                    HoldKind::InheritedHold,
                    "inherited_hold",
                    "2026-11-27T00:00:00.000Z",
                ),
            ],
            [
                hold(
                    HoldKind::InheritedHold,
                    "inherited_hold",
                    "2026-11-27T00:00:00.000Z",
                ),
                hold(
                    HoldKind::SessionHold,
                    "session_hold:12",
                    "2026-11-27T00:00:00.000Z",
                ),
            ],
        ] {
            assert_eq!(
                session_row_hold(&holds, 2).map(|hold| hold.kind),
                Some("inherited_hold".into())
            );
        }
        // The wire key is camelCase: clients read `queueDepth`, never `queue_depth`.
        let row = session_row_hold(
            &[hold(
                HoldKind::SessionHold,
                "session_hold:12",
                "2026-11-27T00:00:00.000Z",
            )],
            3,
        )
        .expect("a hold row");
        let wire = serde_json::to_value(&row).expect("the row serializes");
        assert_eq!(wire["queueDepth"], 3, "{wire}");
        assert!(wire.get("queue_depth").is_none(), "{wire}");
        assert_eq!(
            session_row_hold(
                &[hold(HoldKind::RunFence, "r", "2026-11-27T00:00:00.000Z")],
                0
            ),
            None
        );
        assert_eq!(
            session_row_hold(
                &[hold(
                    HoldKind::SessionHold,
                    "mystery",
                    "2026-11-27T00:00:00.000Z"
                )],
                1
            )
            .map(|hold| hold.key),
            Some("other".into())
        );
    }
}
