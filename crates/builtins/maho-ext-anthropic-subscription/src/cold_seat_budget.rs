//! The one cold seat a turn may use (oh-my-openagent#10304).
//!
//! Prompt caches are per organization and every subscription seat is its own organization, so a turn sent
//! to any seat other than the one holding the session's cache (the warm seat) re-sends the whole
//! conversation uncached. A turn may pay that once: this remembers the one cold seat each session's current
//! turn used, so the session's own retries of that turn do not seed it, or another seat, again.
use std::collections::HashMap;
use std::sync::Mutex;

/// Sessions whose current turn a long-lived host remembers; the oldest-touched is dropped past it.
pub const MAX_TRACKED_SESSIONS: usize = 256;
/// A seat's copy of the prefix lasts no longer than the subscription lane's 1h prompt cache, so the record does not either.
pub const COLD_SEAT_RECORD_TTL_MS: f64 = 60. * 60. * 1_000.;

#[derive(Clone, Debug)]
struct ColdSeatRecord {
    turn_key: String,
    seat: String,
    recorded_at: f64,
}

fn records() -> &'static Mutex<HashMap<String, ColdSeatRecord>> {
    static RECORDS: std::sync::OnceLock<Mutex<HashMap<String, ColdSeatRecord>>> =
        std::sync::OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The cold seat this session's turn already spent, if it is still within the record's TTL.
pub fn spent_cold_seat(
    session_key: Option<&str>,
    turn_key: Option<&str>,
    now: f64,
) -> Option<String> {
    let (session_key, turn_key) = (session_key?, turn_key?);
    let records = records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let spent = records.get(session_key)?;
    (spent.turn_key == turn_key && now - spent.recorded_at < COLD_SEAT_RECORD_TTL_MS)
        .then(|| spent.seat.clone())
}

pub fn record_cold_seat(session_key: Option<&str>, turn_key: Option<&str>, seat: &str, now: f64) {
    let Some((session_key, turn_key)) = session_key.zip(turn_key) else {
        return;
    };
    let mut records = records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    records.remove(session_key);
    records.insert(
        session_key.to_owned(),
        ColdSeatRecord {
            turn_key: turn_key.to_owned(),
            seat: seat.to_owned(),
            recorded_at: now,
        },
    );
    if records.len() > MAX_TRACKED_SESSIONS
        && let Some(oldest_session) = records
            .iter()
            .min_by(|(_, a), (_, b)| a.recorded_at.total_cmp(&b.recorded_at))
            .map(|(session, _)| session.clone())
    {
        records.remove(&oldest_session);
    }
}

/// A served turn ends the turn's budget. Without a session key, clears every session (tests).
pub fn forget_cold_seat(session_key: Option<&str>) {
    let mut records = records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match session_key {
        None => records.clear(),
        Some(session_key) => {
            records.remove(session_key);
        }
    }
}

/// The turn stops instead of seeding another seat: the warm seat cannot serve it now and the one cold seat
/// this turn may use has failed. The next turn may try one cold seat again (oh-my-openagent#10304).
#[derive(Debug)]
pub struct ColdSeedLimitError {
    pub warm_account: String,
    pub cold_account: String,
    /// When the warm or tried cold seat is due back, only if no account can serve the next turn now.
    pub soonest_unblock_at: Option<f64>,
}

impl ColdSeedLimitError {
    pub const NAME: &'static str = "ColdSeedLimitError";
    pub fn new(
        warm_account: String,
        cold_account: String,
        soonest_unblock_at: Option<f64>,
    ) -> Self {
        Self {
            warm_account,
            cold_account,
            soonest_unblock_at,
        }
    }
}

impl std::fmt::Display for ColdSeedLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let until = self.soonest_unblock_at.map(|ms| {
            chrono::DateTime::from_timestamp_millis(ms as i64)
                .map(|time| time.to_rfc3339())
                .unwrap_or_else(|| ms.to_string())
        });
        write!(
            f,
            "Anthropic Subscription stopped this turn instead of moving it to a third account: the account that holds this session's prompt cache ({}) cannot serve it{}, and the one other account a turn may try ({}) failed too. Each further account would re-send the whole conversation without a cache. The next turn may try one other account again.",
            self.warm_account,
            until.map_or_else(String::new, |until| format!(" (due back by {until})")),
            self.cold_account
        )
    }
}
impl std::error::Error for ColdSeedLimitError {}

/// The seat and turn identity a stream's failover runs under (senpi `residentAuthLaneMessages`): only the resident
/// lane has a session transcript (hence a warm seat) to follow, and the turn is identified by the hashes of the
/// messages it sends, so its own retries share one record. Any other request runs with neither, which leaves the
/// cold-seat limit off.
pub fn cold_seat_identity<'a>(
    resident_lane: bool,
    preferred_account: Option<&'a str>,
    context: &serde_json::Value,
) -> (Option<&'a str>, Option<String>) {
    if !resident_lane {
        return (None, None);
    }
    let hashes =
        crate::session_sync::sent_message_hashes(&crate::session_sync::sent_messages(context));
    (
        preferred_account,
        Some(crate::session_sync::sent_hash_prefix_digest(
            &hashes,
            hashes.len(),
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stream hands failover the session's warm seat and a turn key taken from what the turn sends; a turn that
    /// sends something else is another turn, and a non-resident request has no warm seat to protect.
    #[test]
    fn the_stream_identifies_the_warm_seat_and_the_turn() {
        let first = serde_json::json!({"messages": [{"role": "user", "content": "one"}]});
        let second = serde_json::json!({"messages": [{"role": "user", "content": "two"}]});
        let (warm, key) = cold_seat_identity(true, Some("alpha"), &first);
        assert_eq!(warm, Some("alpha"));
        assert!(key.is_some());
        assert_eq!(key, cold_seat_identity(true, Some("alpha"), &first).1);
        assert_ne!(key, cold_seat_identity(true, Some("alpha"), &second).1);
        assert_eq!(
            cold_seat_identity(false, Some("alpha"), &first),
            (None, None)
        );
    }

    /// oh-my-openagent#10304: a turn may pay one cold seat; its own retries share the record.
    #[test]
    fn a_turn_remembers_its_one_cold_seat_within_the_ttl() {
        forget_cold_seat(Some("s"));
        assert_eq!(spent_cold_seat(Some("s"), Some("t1"), 1_000.), None);
        record_cold_seat(Some("s"), Some("t1"), "cold", 1_000.);
        assert_eq!(
            spent_cold_seat(Some("s"), Some("t1"), 2_000.),
            Some("cold".into())
        );
        assert_eq!(spent_cold_seat(Some("s"), Some("t2"), 2_000.), None);
        assert_eq!(
            spent_cold_seat(Some("s"), Some("t1"), 1_000. + COLD_SEAT_RECORD_TTL_MS + 1.),
            None
        );
        forget_cold_seat(Some("s"));
        assert_eq!(spent_cold_seat(Some("s"), Some("t1"), 2_000.), None);
    }
}
