//! Resolving a session reference against a host (senpi `rpc/host-session-ref.ts`). Routing handles last one
//! host epoch; a durable id or path is kept across parking and handoff, and is resolved anew every time.
use crate::host_session_find::{FIND_SESSION_FILE_LIMIT, session_files_carrying_within};
use crate::session_path_key::canonical_session_path;
use maho_core::session_manager::SessionManager;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

pub type SessionRef = String;

/// Where a reference points. `Parked` is a session the host no longer lists (idle park, handoff) whose
/// transcript still exists; `open_session { sessionPath }` resumes it.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvedSessionRef {
    /// A `list_sessions` row.
    Live(Value),
    Parked {
        /// The listed handle of a `dormant` row; absent for a transcript the host does not list.
        session_id: Option<String>,
        session_path: String,
        cwd: String,
        durable_session_id: String,
    },
    Ambiguous(Vec<String>),
    Unknown,
    /// This host keeps more session files than one durable-id lookup walks (`find_session_too_many`); the detail says so.
    TooMany(String),
}

struct Transcript {
    path: String,
    cwd: String,
    id: String,
}

fn field<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

/// senpi `fromRow`: a `dormant` listing row is a park the host lists without loading, and keeps the handle
/// it is listed under (senpi#7609, senpi#8554). A session the host lists without `dormant` is live.
fn from_row(row: &Value) -> ResolvedSessionRef {
    if row.get("dormant").and_then(Value::as_bool) == Some(true)
        && let (Some(path), Some(durable)) =
            (field(row, "sessionPath"), field(row, "durableSessionId"))
    {
        return ResolvedSessionRef::Parked {
            session_id: field(row, "sessionId").map(str::to_owned),
            session_path: path.to_owned(),
            cwd: field(row, "cwd").unwrap_or_default().to_owned(),
            durable_session_id: durable.to_owned(),
        };
    }
    ResolvedSessionRef::Live(row.clone())
}

/// `rows` is the host's `list_sessions` listing, fetched by the caller for this resolution.
pub async fn resolve_session_ref(
    rows: &[Value],
    reference: &str,
    agent_dir: &Path,
) -> ResolvedSessionRef {
    resolve_session_ref_within(rows, reference, agent_dir, FIND_SESSION_FILE_LIMIT).await
}

/// [`resolve_session_ref`] with the durable-id lookup bound given (tests pass a small one instead of the file limit).
///
/// A lookup that walked too many files answers nothing about the reference by itself: a live row carrying the id still
/// resolves, and a name or path reference still resolves from the listing. `TooMany` is the answer only when nothing else
/// names the reference.
pub(crate) async fn resolve_session_ref_within(
    rows: &[Value],
    reference: &str,
    agent_dir: &Path,
    limit: usize,
) -> ResolvedSessionRef {
    let mut too_many = None;
    if let Some(handle) = rows
        .iter()
        .find(|row| field(row, "sessionId") == Some(reference))
    {
        return from_row(handle);
    }
    if is_session_id(reference)
        && let Some(by_id) = resolve_durable_id_within(reference, rows, agent_dir, limit).await
    {
        match by_id {
            ResolvedSessionRef::TooMany(detail) => too_many = Some(detail),
            resolved => return resolved,
        }
    }
    let named: Vec<&Value> = rows
        .iter()
        .filter(|row| field(row, "name") == Some(reference))
        .collect();
    if named.len() > 1 {
        return ResolvedSessionRef::Ambiguous(
            named
                .iter()
                .map(|row| field(row, "sessionId").unwrap_or_default().to_owned())
                .collect(),
        );
    }
    let live = named.first().copied().or_else(|| {
        rows.iter()
            .find(|row| field(row, "sessionPath").is_some_and(|path| same_path(path, reference)))
    });
    if let Some(live) = live {
        return from_row(live);
    }
    let resolved = if looks_like_path(reference) {
        parked_by_path(reference)
    } else {
        ResolvedSessionRef::Unknown
    };
    match (resolved, too_many) {
        (ResolvedSessionRef::Unknown, Some(detail)) => ResolvedSessionRef::TooMany(detail),
        (resolved, _) => resolved,
    }
}

/// A durable id names ONE session only when every live row and every transcript carrying it is the same
/// file: two transcripts with one id are refused rather than resolved to whichever is listed first.
///
/// The transcripts are `find_session`'s own lookup (senpi#6973, senpi#7136 there): files NAMED for the id first, and
/// every other header only when none of them carries it. So a transcript under a caller-chosen name that duplicates a
/// named file's id is not a second candidate - the named file is the one the host itself created for that id, and a
/// stray copy under another name does not make the reference ambiguous. Two NAMED files with one id still do.
/// The durable-id lookup of [`resolve_session_ref`] with the bound given (tests pass a small one instead of the file
/// limit). Past the bound the live rows alone decide; with none, the answer is `TooMany`.
pub(crate) async fn resolve_durable_id_within(
    id: &str,
    rows: &[Value],
    agent_dir: &Path,
    limit: usize,
) -> Option<ResolvedSessionRef> {
    let live_rows: Vec<&Value> = rows
        .iter()
        .filter(|row| field(row, "durableSessionId") == Some(id))
        .collect();
    // find_session's own lookup (senpi#6973): the same folders, the session root included, and this bound.
    let transcripts: Vec<Transcript> =
        match session_files_carrying_within(agent_dir, id, limit).await {
            Ok(found) => found
                .into_iter()
                .map(|(file, cwd)| Transcript {
                    path: file.to_string_lossy().into_owned(),
                    cwd,
                    id: id.to_owned(),
                })
                .collect(),
            Err(detail) if live_rows.is_empty() => {
                return Some(ResolvedSessionRef::TooMany(detail));
            }
            Err(_) => Vec::new(),
        };
    let mut files = BTreeSet::new();
    for row in &live_rows {
        files.insert(match field(row, "sessionPath") {
            Some(path) => canonical(path),
            None => field(row, "sessionId").unwrap_or_default().to_owned(),
        });
    }
    for transcript in &transcripts {
        files.insert(canonical(&transcript.path));
    }
    if files.len() > 1 {
        return Some(ResolvedSessionRef::Ambiguous(files.into_iter().collect()));
    }
    if let Some(row) = live_rows.first() {
        return Some(from_row(row));
    }
    transcripts.into_iter().next().map(parked)
}

/// senpi `assertValidSessionId`: alphanumerics, `-`, `_` and `.`, starting and ending alphanumeric.
fn is_session_id(reference: &str) -> bool {
    let bytes = reference.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn looks_like_path(reference: &str) -> bool {
    reference.contains('/') || reference.contains('\\') || reference.ends_with(".jsonl")
}

fn canonical(path: &str) -> String {
    canonical_session_path(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

fn same_path(left: &str, right: &str) -> bool {
    canonical(left) == canonical(right)
}

fn parked_by_path(reference: &str) -> ResolvedSessionRef {
    let path = canonical_session_path(Path::new(reference));
    if !path.exists() {
        return ResolvedSessionRef::Unknown;
    }
    let Some(dir) = path.parent() else {
        return ResolvedSessionRef::Unknown;
    };
    let path = path.to_string_lossy().into_owned();
    SessionManager::list_all(Some(&dir.to_string_lossy()), None)
        .into_iter()
        .find(|session| same_path(&session.path, &path))
        .map_or(ResolvedSessionRef::Unknown, |info| {
            parked(Transcript {
                path: info.path,
                cwd: info.cwd,
                id: info.id,
            })
        })
}

fn parked(info: Transcript) -> ResolvedSessionRef {
    ResolvedSessionRef::Parked {
        session_id: None,
        session_path: info.path,
        cwd: info.cwd,
        durable_session_id: info.id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn handles_names_and_paths_resolve_to_live_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rows = vec![
            json!({"sessionId":"h1","name":"alpha","sessionPath":"/w/a.jsonl","durableSessionId":"d1"}),
            json!({"sessionId":"h2","name":"twin"}),
            json!({"sessionId":"h3","name":"twin"}),
        ];
        assert_eq!(
            resolve_session_ref(&rows, "h1", dir.path()).await,
            ResolvedSessionRef::Live(rows[0].clone())
        );
        assert_eq!(
            resolve_session_ref(&rows, "alpha", dir.path()).await,
            ResolvedSessionRef::Live(rows[0].clone())
        );
        assert_eq!(
            resolve_session_ref(&rows, "d1", dir.path()).await,
            ResolvedSessionRef::Live(rows[0].clone())
        );
        assert_eq!(
            resolve_session_ref(&rows, "twin", dir.path()).await,
            ResolvedSessionRef::Ambiguous(vec!["h2".into(), "h3".into()])
        );
        assert_eq!(
            resolve_session_ref(&rows, "/w/a.jsonl", dir.path()).await,
            ResolvedSessionRef::Live(rows[0].clone())
        );
        assert_eq!(
            resolve_session_ref(&rows, "nobody", dir.path()).await,
            ResolvedSessionRef::Unknown
        );
        assert_eq!(
            resolve_session_ref(&rows, "/missing/x.jsonl", dir.path()).await,
            ResolvedSessionRef::Unknown
        );
    }

    #[tokio::test]
    async fn one_durable_id_on_two_files_is_ambiguous() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rows = vec![
            json!({"sessionId":"h1","sessionPath":"/w/a.jsonl","durableSessionId":"d1"}),
            json!({"sessionId":"h2","sessionPath":"/w/b.jsonl","durableSessionId":"d1"}),
        ];
        assert!(
            matches!(resolve_session_ref(&rows, "d1", dir.path()).await, ResolvedSessionRef::Ambiguous(files) if files.len() == 2)
        );
        assert!(!is_session_id("-x") && is_session_id("a.b-c_d"));
    }

    const ID: &str = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9e5";

    fn write_session(dir: &Path, id: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).expect("session folder");
        let file = dir.join(format!("2026-11-11T00-00-00-000Z_{id}.jsonl"));
        let header = json!({"type":"session","version":3,"id":id,"timestamp":"2026-11-11T00:00:00.000Z","cwd":dir});
        std::fs::write(&file, format!("{header}\n")).expect("session file");
        file
    }

    // senpi#6973 L1: the CLI's durable-id lookup is find_session's, so a parked file directly in `sessions/` resolves.
    #[tokio::test]
    async fn a_parked_file_directly_in_the_session_root_resolves_by_its_durable_id() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let sessions = agent_dir.path().join("sessions");
        let path = write_session(&sessions, ID);

        assert_eq!(
            resolve_session_ref(&[], ID, agent_dir.path()).await,
            ResolvedSessionRef::Parked {
                session_id: None,
                session_path: path.to_string_lossy().into_owned(),
                cwd: sessions.to_string_lossy().into_owned(),
                durable_session_id: ID.to_owned(),
            }
        );
    }

    // senpi#6973: two session files that carry one durable id are ambiguous, naming both.
    #[tokio::test]
    async fn two_session_files_with_one_durable_id_are_ambiguous_naming_both() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let mut files: Vec<String> = ["--a--", "--b--"]
            .iter()
            .map(|folder| {
                canonical(
                    &write_session(&agent_dir.path().join("sessions").join(folder), ID)
                        .to_string_lossy(),
                )
            })
            .collect();
        files.sort();

        let ResolvedSessionRef::Ambiguous(mut candidates) =
            resolve_session_ref(&[], ID, agent_dir.path()).await
        else {
            panic!("expected an ambiguous reference");
        };
        candidates.sort();
        assert_eq!(candidates, files);
    }

    // senpi#7136 (through senpi#6973): a file the host named for the id answers first, so a copy under a
    // caller-chosen name carrying the same id is not a second candidate and does not make the reference ambiguous.
    #[tokio::test]
    async fn a_named_file_answers_over_a_renamed_copy_with_the_same_id() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let named = write_session(&agent_dir.path().join("sessions"), ID);
        let stray_dir = agent_dir.path().join("sessions").join("--b--");
        std::fs::create_dir_all(&stray_dir).expect("session folder");
        let stray = stray_dir.join("chosen-name.jsonl");
        let header = json!({"type":"session","version":3,"id":ID,"cwd":stray_dir});
        std::fs::write(&stray, format!("{header}\n")).expect("session file");

        assert_eq!(
            resolve_session_ref(&[], ID, agent_dir.path()).await,
            ResolvedSessionRef::Parked {
                session_id: None,
                session_path: named.to_string_lossy().into_owned(),
                cwd: agent_dir
                    .path()
                    .join("sessions")
                    .to_string_lossy()
                    .into_owned(),
                durable_session_id: ID.to_owned(),
            }
        );
    }

    // More session files than one durable-id lookup walks (`find_session_too_many`, senpi#6973's bound) refuses
    // instead of resolving from a partial walk, and the bound is what decides it (the lookup is run with a small
    // bound instead of `FIND_SESSION_FILE_LIMIT` files).
    #[tokio::test]
    async fn more_files_than_the_bound_refuse_find_session_too_many() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let dir = agent_dir.path().join("sessions").join("--crowd--");
        write_session(&dir, ID);
        for index in 0..3 {
            std::fs::write(dir.join(format!("filler-{index}.jsonl")), "").expect("filler");
        }

        assert!(matches!(
            resolve_durable_id_within(ID, &[], agent_dir.path(), 3).await,
            Some(ResolvedSessionRef::TooMany(detail)) if detail.contains("more than 3 session files")
        ));
        assert!(matches!(
            resolve_durable_id_within(ID, &[], agent_dir.path(), 4).await,
            Some(ResolvedSessionRef::Parked {
                session_id: _,
                durable_session_id: _,
                ..
            })
        ));
    }

    // A lookup past the bound answers nothing about a reference the listing already names: a live row carrying the
    // durable id, and a name, still resolve; only a reference nothing else names is `TooMany`.
    #[tokio::test]
    async fn a_listed_reference_still_resolves_when_the_lookup_walks_too_many_files() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let dir = agent_dir.path().join("sessions").join("--crowd--");
        std::fs::create_dir_all(&dir).expect("session folder");
        for index in 0..4 {
            std::fs::write(dir.join(format!("filler-{index}.jsonl")), "").expect("filler");
        }
        let rows = vec![json!({"sessionId":"h1","name":"alpha","durableSessionId":ID})];

        assert_eq!(
            resolve_session_ref_within(&rows, ID, agent_dir.path(), 3).await,
            ResolvedSessionRef::Live(rows[0].clone())
        );
        assert_eq!(
            resolve_session_ref_within(&rows, "alpha", agent_dir.path(), 3).await,
            ResolvedSessionRef::Live(rows[0].clone())
        );
        assert!(matches!(
            resolve_session_ref_within(&[], ID, agent_dir.path(), 3).await,
            ResolvedSessionRef::TooMany(detail) if detail.contains("more than 3 session files")
        ));
    }

    // senpi#8554: a dormant row is a park that keeps its listed handle; without a durable id it cannot be reopened as
    // one, and a row without `dormant: true` is live.
    #[test]
    fn a_dormant_row_resolves_to_its_park_under_the_listed_handle() {
        let row = json!({"sessionId":"h1","sessionPath":"/w/a.jsonl","durableSessionId":"d1","cwd":"/w","dormant":true});
        assert_eq!(
            from_row(&row),
            ResolvedSessionRef::Parked {
                session_id: Some("h1".into()),
                session_path: "/w/a.jsonl".into(),
                cwd: "/w".into(),
                durable_session_id: "d1".into(),
            }
        );
        for (key, value) in [("dormant", json!(false)), ("durableSessionId", Value::Null)] {
            let mut live = row.clone();
            live[key] = value;
            assert_eq!(from_row(&live), ResolvedSessionRef::Live(live.clone()));
        }
    }
}
