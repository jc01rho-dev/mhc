//! Tell a sender when a thread runs an older engine than the installed one (#15901).
//!
//! Upstream counterpart: `thread/tools/engine-outdated.ts` and `thread/wake/engine-minimum.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::contracts_results::ThreadResultSummary;
use super::wake::engine_minimum::senpi_calver_fields;

/// #15901: the thread's holder runs `engine_version`, older (senpi CalVer, #14314) than `installed_version`, the
/// newest engine installed on the device that holds it. Claimed only by that device, never from another device's
/// listing, a mixed version scheme or an unknown version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineOutdated {
    pub engine_version: String,
    pub installed_version: String,
    /// On a send's answer only: both versions and the restart that closes the gap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_action: Option<String>,
}

fn older(running: &[i64], newest: &[i64]) -> bool {
    for (index, &bound) in newest.iter().enumerate() {
        let field = running.get(index).copied().unwrap_or(0);
        if field != bound {
            return field < bound;
        }
    }
    false
}

/// Whether a thread's engine is known to be the installed one or newer (#15901): both versions senpi CalVer and the
/// engine not older. A mixed or unknown scheme is neither current nor outdated, so it answers false here and no claim
/// elsewhere.
pub fn engine_current(engine: Option<&str>, installed: Option<&str>) -> bool {
    let (Some(engine), Some(installed)) = (engine, installed) else {
        return false;
    };
    let (Some(running), Some(newest)) =
        (senpi_calver_fields(engine), senpi_calver_fields(installed))
    else {
        return false;
    };
    !older(&running, &newest)
}

/// The gap between the engine a thread runs and the newest engine installed on the device that holds it. Only two
/// senpi CalVer versions are compared, on `[year, month, day, post]`; a mixed or unknown scheme, or a gap in the
/// build epoch alone, makes no claim.
pub fn engine_outdated(
    thread: &str,
    engine: Option<&str>,
    installed: Option<&str>,
) -> Option<EngineOutdated> {
    let (engine, installed) = (engine?, installed?);
    let running = senpi_calver_fields(engine)?;
    let newest = senpi_calver_fields(installed)?;
    if !older(&running, &newest) {
        return None;
    }
    Some(EngineOutdated {
        engine_version: engine.to_owned(),
        installed_version: installed.to_owned(),
        next_action: Some(format!(
            "Thread {thread} runs engine {engine}, older than the {installed} installed on its device; it moves to {installed} only when it restarts: tool.thread_restart({{ thread: \"{thread}\" }}) in an eval cell restarts it there keeping its id, transcript and held messages (a thread in an interactive terminal is restarted by quitting and reopening omo there)."
        )),
    })
}

/// This device's `thread_list` rows with `engine_outdated` on each thread whose holder runs an older engine than
/// the one installed here. Called on this device's listing only, before other devices' rows join it: their listing
/// names no installed version, so no claim is made for them.
pub fn with_engine_outdated(
    rows: Vec<ThreadResultSummary>,
    installed: Option<&str>,
) -> Vec<ThreadResultSummary> {
    if installed.is_none() || !rows.iter().any(|row| row.engine_version.is_some()) {
        return rows;
    }
    rows.into_iter()
        .map(|mut row| {
            let gap = engine_outdated(&row.thread, row.engine_version.as_deref(), installed);
            if let Some(gap) = gap {
                row.engine_outdated = Some(EngineOutdated {
                    engine_version: gap.engine_version,
                    installed_version: gap.installed_version,
                    next_action: None,
                });
            }
            row
        })
        .collect()
}

/// A send's answer with `engine_outdated` when its target is a thread on this device whose holder runs an older
/// engine than the one installed here. A delivery to another device claims nothing.
pub fn with_target_engine_outdated(
    sent: Value,
    engine: Option<&str>,
    thread: &str,
    installed: Option<&str>,
) -> Value {
    if sent.get("kind").and_then(Value::as_str) != Some("ok") {
        return sent;
    }
    let Some(engine) = engine else {
        return sent;
    };
    let Some(gap) = engine_outdated(thread, Some(engine), installed) else {
        return sent;
    };
    let mut sent = sent;
    if let Some(object) = sent.as_object_mut() {
        object.insert(
            "engine_outdated".into(),
            serde_json::to_value(gap).unwrap_or(Value::Null),
        );
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_two_senpi_calver_versions_compare() {
        let gap = engine_outdated("t-1", Some("2026.11.1"), Some("2026.12.1")).expect("gap");
        assert_eq!(gap.engine_version, "2026.11.1");
        assert!(
            gap.next_action
                .expect("next")
                .contains("tool.thread_restart")
        );
        assert!(engine_outdated("t-1", Some("2026.12.1"), Some("2026.12.1")).is_none());
        assert!(engine_outdated("t-1", Some("2026.12.2"), Some("2026.12.1")).is_none());
        assert!(engine_outdated("t-1", Some("5.1.100"), Some("2026.12.1")).is_none());
        assert!(engine_outdated("t-1", Some("2026.11.1"), Some("5.1.106")).is_none());
        assert!(engine_outdated("t-1", None, Some("2026.12.1")).is_none());
        assert!(engine_outdated("t-1", Some("2026.11.1"), None).is_none());
        assert!(engine_outdated("t-1", Some("not-a-version"), Some("2026.12.1")).is_none());
    }

    #[test]
    fn an_engine_is_current_or_newer_only_between_two_senpi_calver_versions() {
        assert!(engine_current(Some("2026.12.1"), Some("2026.12.1")));
        assert!(engine_current(Some("2026.12.2"), Some("2026.12.1")));
        assert!(!engine_current(Some("2026.11.1"), Some("2026.12.1")));
        // A mixed or unknown scheme is neither current nor outdated.
        assert!(!engine_current(Some("5.1.100"), Some("2026.12.1")));
        assert!(!engine_current(Some("2026.12.1"), Some("not-a-version")));
        assert!(!engine_current(None, Some("2026.12.1")));
        assert!(!engine_current(Some("2026.12.1"), None));
    }

    #[test]
    fn a_failed_send_never_claims_engine_outdated_even_with_a_stale_snapshot() {
        // The pre-delivery snapshot may name an older engine, but a failed answer gains no claim:
        // `with_target_engine_outdated` returns non-ok answers untouched.
        let sent = json!({ "kind": "error", "error": { "code": "internal_error" } });
        let answered =
            with_target_engine_outdated(sent.clone(), Some("2026.11.1"), "t-1", Some("2026.12.1"));
        assert_eq!(answered, sent);
        assert!(answered.get("engine_outdated").is_none());
    }

    #[test]
    fn a_send_answer_carries_the_gap_when_the_target_is_local_and_older() {
        let sent = json!({ "kind": "ok", "thread": "t-1", "delivery": { "kind": "new_turn" } });
        let answered =
            with_target_engine_outdated(sent, Some("2026.11.1"), "t-1", Some("2026.12.1"));
        assert_eq!(answered["engine_outdated"]["engine_version"], "2026.11.1");
        assert_eq!(
            answered["engine_outdated"]["installed_version"],
            "2026.12.1"
        );
        assert!(
            answered["engine_outdated"]["next_action"]
                .as_str()
                .expect("next")
                .contains("tool.thread_restart")
        );

        let remote = with_target_engine_outdated(
            json!({ "kind": "ok", "thread": "t-1" }),
            Some("2026.11.1"),
            "t-1",
            None,
        );
        assert!(remote.get("engine_outdated").is_none());
    }
}
