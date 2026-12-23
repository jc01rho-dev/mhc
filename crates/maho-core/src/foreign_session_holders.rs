//! Port of senpi packages/coding-agent/src/core/foreign-session-holders.ts.

use std::path::Path;

use crate::schedule::Result;
use crate::session_holder_records::{SessionHolder, SessionHolderProbes, live_session_holders};

/// Read only the header: checking admission must not load or mutate a transcript. A path that does not exist names
/// no id; any other failure (a directory where the path's parent should be, a permission denial) is an error the
/// caller answers for itself, never a silent "no id" (senpi `sessionIdFromFile`, senpi#8102).
pub fn session_id_from_file(session_file: &str) -> std::io::Result<Option<String>> {
    Ok(session_header_from_file(session_file)?.and_then(|header| {
        header
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }))
}

/// [`session_id_from_file`]'s header line itself (senpi `sessionHeaderFromFile`): a `session` entry naming a string id,
/// so one read also yields its `timestamp`.
pub fn session_header_from_file(session_file: &str) -> std::io::Result<Option<serde_json::Value>> {
    use std::io::BufRead;
    // Admission must not consume a pipe: its reader belongs to the session runtime.
    let metadata = match std::fs::metadata(session_file) {
        Ok(metadata) => metadata,
        // A path that does not yet exist is a new session, not a held resume.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    for line in std::io::BufReader::new(std::fs::File::open(session_file)?).lines() {
        let Some(entry) = crate::session_record::parse_entry_line(&line?) else {
            continue;
        };
        let is_header = entry.get("type").and_then(serde_json::Value::as_str) == Some("session")
            && entry.get("id").is_some_and(serde_json::Value::is_string);
        return Ok(is_header.then_some(entry));
    }
    Ok(None)
}

/// Fresh lease evidence for each admission; a clean exit or stale identity clears the next retry.
pub async fn foreign_session_holders(
    session_file: Option<&str>,
    session_id: Option<&str>,
    probes: &dyn SessionHolderProbes,
) -> Result<Vec<SessionHolder>> {
    let Some(session_file) = session_file else {
        return Ok(Vec::new());
    };
    let path = crate::session_manager::resolve_moved_session_path(session_file);
    let id = match session_id {
        Some(id) => id.to_owned(),
        None => match session_id_from_file(&path)? {
            Some(id) => id,
            None => return Ok(Vec::new()),
        },
    };
    let own_pid = std::process::id();
    Ok(live_session_holders(Path::new(&path), &id, probes)
        .await?
        .into_iter()
        .filter(|holder| holder.pid != own_pid)
        .collect())
}

/// One terminal-safe line; cwd can contain newlines or escape sequences.
pub async fn session_holder_warning(
    session_file: Option<&str>,
    session_id: Option<&str>,
    probes: &dyn SessionHolderProbes,
) -> Option<String> {
    let Ok(holders) = foreign_session_holders(session_file, session_id, probes).await else {
        return Some(
            "Unable to inspect session holders; continuing without holder information.".to_owned(),
        );
    };
    if holders.is_empty() {
        return None;
    }
    let who: Vec<String> = holders
        .iter()
        .map(|holder| match &holder.cwd {
            Some(cwd) => format!(
                "pid {} in {}",
                holder.pid,
                serde_json::Value::from(cwd.as_str())
            ),
            None => format!("pid {}", holder.pid),
        })
        .collect();
    Some(format!(
        "This session is also open in another process ({}). Concurrent writes may corrupt its history; quit the other process before continuing.",
        who.join("; ")
    ))
}

/// The refusal a caller sees when the session it wants to open, switch to or write through is held by
/// another live process (senpi `heldSessionRefusal`): the holder pids and the command that ends it.
pub fn held_session_refusal(session_ref: &str, holders: &[SessionHolder]) -> String {
    let pids: Vec<String> = holders
        .iter()
        .map(|holder| holder.pid.to_string())
        .collect();
    format!(
        "This session is open in another process (pid {}); quit it there, or run `mhc host session close {session_ref}`.",
        if pids.is_empty() {
            "unknown".to_owned()
        } else {
            pids.join(", ")
        }
    )
}

pub fn host_attach_socket(holders: &[SessionHolder]) -> Option<String> {
    if holders.is_empty() || holders.iter().any(|holder| holder.unproven) {
        return None;
    }
    let mut sockets = std::collections::BTreeSet::new();
    for holder in holders {
        let socket = holder
            .host_instance
            .as_ref()
            .and(holder.host_socket.as_deref())
            .filter(|socket| !socket.is_empty())?;
        sockets.insert(socket.to_owned());
    }
    (sockets.len() == 1).then(|| sockets.into_iter().next().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_session_refusal_names_every_holder_and_the_way_out() {
        let holders = [
            SessionHolder {
                pid: 11,
                ..SessionHolder::default()
            },
            SessionHolder {
                pid: 22,
                ..SessionHolder::default()
            },
        ];
        let refusal = held_session_refusal("/s.jsonl", &holders);
        assert!(refusal.contains("(pid 11, 22)"));
        assert!(refusal.contains("mhc host session close /s.jsonl"));
    }

    #[test]
    fn host_attach_socket_returns_single_proven_host_socket_and_refuses_unproven() {
        let proven = SessionHolder {
            pid: 4242,
            cwd: Some("/work".into()),
            host_instance: Some("h-1".into()),
            host_socket: Some("/run/rpc.sock".into()),
            unproven: false,
        };
        assert_eq!(
            host_attach_socket(std::slice::from_ref(&proven)).as_deref(),
            Some("/run/rpc.sock")
        );
        let mut unproven = proven;
        unproven.unproven = true;
        assert_eq!(host_attach_socket(&[unproven]), None);
    }
}
