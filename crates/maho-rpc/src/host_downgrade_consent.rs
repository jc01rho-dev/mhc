//! The operator's consent to a downgrade (senpi `host-downgrade-consent.ts`, senpi#7044): what makes
//! `allow_downgrade` count.
//!
//! Any client of the socket can SEND `allow_downgrade: true`, so the flag alone authorizes nothing. An operator command
//! (`host handoff --allow-downgrade`) writes one consent record into the TARGET generation's directory before it asks,
//! and presents the record's nonce with the request; the host honours `allow_downgrade` only when that record is in
//! its own generation directory, is fresh, and names the nonce presented, and it uses the record up. This is the same
//! channel `host stop --drain` already asks through (`host_stop_intent`): a record written beside the generation by a
//! process of the same user on the same machine. A client that only reaches the socket (a proxied or relayed
//! connection, an automatic requester of this engine) cannot write it, and no automatic requester does.
//!
//! THE BOUNDARY IS THE USER, NOT THE OPERATOR COMMAND. Any process running as this user can write the record, exactly as
//! `host handoff --allow-downgrade` does, and then present its nonce: the record proves "a local process of this user
//! asked", never "the operator typed the command". Nothing here tells those apart, and nothing can while the generation
//! directory is writable by the user (the same holds for `host stop --drain`'s request). What the host does enforce:
//! the record must be a regular file owned by this user with no group or other access (a symlink, another user's file or
//! a widened mode is refused), it must be fresh (`CONSENT_MAX_AGE_MS`), it must name the presented nonce, and it is used
//! up. So a socket-only client, another local user, or a replay of an earlier consent cannot authorize a downgrade.
use serde_json::Value;
use std::path::Path;

const CONSENT_FILE: &str = "downgrade-consent.json";
/// A consent older than this belongs to an earlier command, not to the request presenting it.
const CONSENT_MAX_AGE_MS: i64 = 120_000;

/// Records a fresh consent in `generation_dir` and returns its nonce; `None`, said on stderr, when it cannot.
pub fn grant_downgrade_consent(generation_dir: &Path) -> Option<String> {
    let nonce = uuid::Uuid::new_v4().to_string();
    let record = serde_json::json!({
        "nonce": nonce,
        "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    match crate::host_daemon_state::write_state_file(&generation_dir.join(CONSENT_FILE), &record) {
        Ok(()) => Some(nonce),
        Err(cause) => {
            eprintln!(
                "senpi host: could not record the downgrade consent in {} ({cause}); allow_downgrade will not be honoured",
                generation_dir.display()
            );
            None
        }
    }
}

/// Whether `nonce` names the fresh consent in `generation_dir`; a matching consent is used up.
///
/// The record is CLAIMED before it is read: one atomic rename moves it to a name only this call knows, so of any number
/// of concurrent admits exactly one holds it and the rest find nothing (senpi#8571 review). Only a holder whose nonce
/// matches a fresh record uses it up. Any other holder puts it back with a hard link, which fails rather than replace a
/// consent written meanwhile, so a wrong nonce or a late request never spends the operator's consent.
pub fn take_downgrade_consent(
    generation_dir: Option<&Path>,
    nonce: Option<&Value>,
    now_ms: i64,
) -> bool {
    let Some(generation_dir) = generation_dir else {
        return false;
    };
    let Some(nonce) = nonce
        .and_then(Value::as_str)
        .filter(|nonce| !nonce.is_empty())
    else {
        return false;
    };
    let file = generation_dir.join(CONSENT_FILE);
    if !own_record(&file) {
        return false;
    }
    let claimed = generation_dir.join(format!("{CONSENT_FILE}.claimed-{}", uuid::Uuid::new_v4()));
    if std::fs::rename(&file, &claimed).is_err() {
        return false;
    }
    let record = if own_record(&claimed) {
        crate::host_daemon_state::parse_json(std::fs::read_to_string(&claimed).ok().as_deref())
    } else {
        None
    };
    let age = match &record {
        Some(record) if record.get("nonce").and_then(Value::as_str) == Some(nonce) => {
            age_of(record.get("at"), now_ms)
        }
        _ => None,
    };
    // A consent stamped in the future (negative age) is never a fresh one: it would otherwise never expire.
    let used = age.is_some_and(|age| (0..=CONSENT_MAX_AGE_MS).contains(&age));
    if !used && record.is_some() {
        let _ = std::fs::hard_link(&claimed, &file);
    }
    let _ = std::fs::remove_file(&claimed);
    used
}

fn age_of(at: Option<&Value>, now_ms: i64) -> Option<i64> {
    let at = chrono::DateTime::parse_from_rfc3339(at?.as_str()?).ok()?;
    Some(now_ms - at.timestamp_millis())
}

/// A regular file of this user that only this user can read or write; off POSIX, any regular file.
fn own_record(file: &Path) -> bool {
    let Ok(stats) = std::fs::symlink_metadata(file) else {
        return false;
    };
    if !stats.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = rustix::process::getuid().as_raw();
        stats.uid() == uid && (stats.mode() & 0o077) == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn future_consent_is_not_consumed_and_fresh_consent_is_single_use() {
        let dir = tempfile::tempdir().unwrap();
        let nonce = grant_downgrade_consent(dir.path()).unwrap();
        let record: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(CONSENT_FILE)).unwrap()).unwrap();
        let timestamp = chrono::DateTime::parse_from_rfc3339(record["at"].as_str().unwrap())
            .unwrap()
            .timestamp_millis();
        let nonce = Value::String(nonce);
        assert!(!take_downgrade_consent(
            Some(dir.path()),
            Some(&nonce),
            timestamp - 1
        ));
        assert!(take_downgrade_consent(
            Some(dir.path()),
            Some(&nonce),
            timestamp
        ));
        assert!(!take_downgrade_consent(
            Some(dir.path()),
            Some(&nonce),
            timestamp
        ));
    }

    /// A fresh consent, its nonce, and the epoch ms it was recorded at.
    fn granted() -> (tempfile::TempDir, Value, i64) {
        let dir = tempfile::tempdir().unwrap();
        let nonce = Value::String(grant_downgrade_consent(dir.path()).unwrap());
        let record: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(CONSENT_FILE)).unwrap()).unwrap();
        let at = chrono::DateTime::parse_from_rfc3339(record["at"].as_str().unwrap())
            .unwrap()
            .timestamp_millis();
        (dir, nonce, at)
    }

    #[test]
    fn a_consent_expires_after_its_maximum_age() {
        let (dir, nonce, at) = granted();
        let taken = |now_ms| take_downgrade_consent(Some(dir.path()), Some(&nonce), now_ms);
        assert!(!taken(at + CONSENT_MAX_AGE_MS + 1));
        assert!(
            taken(at + CONSENT_MAX_AGE_MS),
            "the refused take kept the record"
        );
    }

    // senpi#8571 review: a wrong nonce never spends the operator's consent, and leaves no claimed copy behind.
    #[test]
    fn a_request_without_the_recorded_nonce_leaves_the_consent_for_the_operator() {
        let (dir, nonce, at) = granted();
        for presented in [
            None,
            Some(Value::from("")),
            Some(Value::from(7)),
            Some(Value::from("another-nonce")),
        ] {
            assert!(
                !take_downgrade_consent(Some(dir.path()), presented.as_ref(), at),
                "{presented:?}"
            );
        }
        assert!(!take_downgrade_consent(None, Some(&nonce), at));
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [CONSENT_FILE]);
        assert!(take_downgrade_consent(Some(dir.path()), Some(&nonce), at));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_consent_is_refused() {
        let (dir, nonce, at) = granted();
        let file = dir.path().join(CONSENT_FILE);
        let elsewhere = dir.path().join("elsewhere.json");
        std::fs::rename(&file, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
        assert!(!take_downgrade_consent(Some(dir.path()), Some(&nonce), at));

        // The same record as a regular file is honoured: the link alone was refused.
        std::fs::remove_file(&file).unwrap();
        std::fs::rename(&elsewhere, &file).unwrap();
        assert!(take_downgrade_consent(Some(dir.path()), Some(&nonce), at));
    }

    #[cfg(unix)]
    #[test]
    fn a_consent_others_can_reach_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, nonce, at) = granted();
        let file = dir.path().join(CONSENT_FILE);
        let with_mode = |mode| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            take_downgrade_consent(Some(dir.path()), Some(&nonce), at)
        };
        for widened in [0o644, 0o640, 0o602] {
            assert!(!with_mode(widened), "mode {widened:o}");
        }
        assert!(with_mode(0o600));
    }
}
