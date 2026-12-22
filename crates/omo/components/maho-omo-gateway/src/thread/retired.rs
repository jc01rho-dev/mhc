//! The retired session store and its snapshot-backed reader.
//!
//! Upstream counterpart: `thread/retired.ts`. A retired thread (2026-11-27): `thread_close` retires the
//! thread it names, live or not, and a seat takeover closes the old seat's thread naming its `role` and
//! `successor`. Retirement is durable: no wake, no send and no reopen made for a read or a send brings the
//! session back; only an explicit reopen (`thread_create { thread }`) lifts it. The mark is one file per
//! durable id under `<sessions>/retired/`, on the device that closed the thread. The thread's holder also
//! counts its transcript's own record of a close on request (`wake/session_target.rs` `closed_at`, #14273),
//! so a close made from another device retires the session there too.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::retired_failure::{Retirement, engine_retirement_of};

/// The mark the device that retired a thread keeps under `<sessions>/retired/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredMark {
    pub retired_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reopened_at: Option<i64>,
}

const RETIRED_DIRECTORY: &str = "retired";
const ENGINE_RETIRED_DIRECTORY: &str = "retired-sessions";

/// Percent-encodes a durable id as JavaScript's `encodeURIComponent` does: the unreserved ASCII
/// `A-Za-z0-9-_.!~*'()` stay as they are, and every other UTF-8 byte becomes uppercase `%XX`.
pub(crate) fn encode_durable_id(durable_id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(durable_id.len());
    for byte in durable_id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
            continue;
        }
        encoded.push('%');
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

fn retired_file_name(durable_id: &str) -> String {
    format!("{}.json", encode_durable_id(durable_id))
}

/// This device's mark for the thread: `<sessions>/retired/<encoded id>.json`.
fn mark_path(sessions_directory: &Path, durable_id: &str) -> PathBuf {
    sessions_directory
        .join(RETIRED_DIRECTORY)
        .join(retired_file_name(durable_id))
}

/// The engine's own retirement of the session (omo#15268): a retirement another device asked this
/// device's engine for (`retire_session`) lives only in the engine's store,
/// `<agentDir>/retired-sessions/<durable id>.json` (senpi docs/rpc.md, "Session retirement"), beside
/// `<agentDir>/sessions`.
fn engine_mark_path(sessions_directory: &Path, durable_id: &str) -> PathBuf {
    sessions_directory
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(ENGINE_RETIRED_DIRECTORY)
        .join(retired_file_name(durable_id))
}

fn text(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn instant(value: Option<&serde_json::Value>) -> Option<i64> {
    let value = value?;
    if let Some(at) = value.as_i64() {
        return Some(at);
    }
    let float = value.as_f64().filter(|float| float.is_finite())?;
    (float.fract() == 0.0).then_some(float as i64)
}

fn read_retired_mark(sessions_directory: &Path, durable_id: &str) -> Option<RetiredMark> {
    let contents = std::fs::read_to_string(mark_path(sessions_directory, durable_id)).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&contents).ok()?;
    let record = parsed.as_object()?;
    let retired_at = instant(record.get("retired_at"))?;
    Some(RetiredMark {
        retired_at,
        role: text(record.get("role")),
        successor: text(record.get("successor")),
        reopened_at: instant(record.get("reopened_at")),
    })
}

#[cfg(unix)]
fn create_mark_directory(directory: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
}

#[cfg(not(unix))]
fn create_mark_directory(directory: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)
}

#[cfg(unix)]
fn write_mark_file(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())
}

#[cfg(not(unix))]
fn write_mark_file(path: &Path, contents: &str) -> std::io::Result<()> {
    std::fs::write(path, contents)
}

fn write_mark(
    sessions_directory: &Path,
    durable_id: &str,
    mark: &RetiredMark,
) -> std::io::Result<()> {
    static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = mark_path(sessions_directory, durable_id);
    create_mark_directory(&sessions_directory.join(RETIRED_DIRECTORY))?;
    let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(format!(".{}.{seq}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let contents = serde_json::to_string(mark).map_err(std::io::Error::other)?;
    let result =
        write_mark_file(&temporary, &contents).and_then(|()| std::fs::rename(&temporary, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Retires the thread: its mark replaces any earlier one, including an explicit reopen.
pub fn retire_thread(
    sessions_directory: &Path,
    durable_id: &str,
    retirement: &Retirement,
) -> std::io::Result<()> {
    write_mark(
        sessions_directory,
        durable_id,
        &RetiredMark {
            retired_at: retirement.retired_at,
            role: retirement.role.clone(),
            successor: retirement.successor.clone(),
            reopened_at: None,
        },
    )
}

/// Lifts the retirement with an explicit reopen (`thread_create { thread }`), on a thread that has a mark.
pub fn record_reopen(sessions_directory: &Path, durable_id: &str, at: i64) -> std::io::Result<()> {
    let Some(mark) = read_retired_mark(sessions_directory, durable_id) else {
        return Ok(());
    };
    write_mark(
        sessions_directory,
        durable_id,
        &RetiredMark {
            reopened_at: Some(at),
            ..mark
        },
    )
}

/// The engine's own retirement of the session; an unreadable or invalid marker is no retirement.
fn engine_retirement(sessions_directory: &Path, durable_id: &str) -> Option<Retirement> {
    let contents =
        std::fs::read_to_string(engine_mark_path(sessions_directory, durable_id)).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&contents).ok()?;
    engine_retirement_of(&parsed)
}

/// The newest of the thread's mark, its transcript's close on request and the engine's retirement,
/// unless an explicit reopen came after it. The role and successor come from the mark alone.
pub fn combine_retirement(
    mark: Option<&RetiredMark>,
    engine: Option<&Retirement>,
    closed_at: Option<i64>,
) -> Option<Retirement> {
    let retired_at = [
        mark.map(|mark| mark.retired_at),
        closed_at,
        engine.map(|engine| engine.retired_at),
    ]
    .into_iter()
    .flatten()
    .reduce(i64::max)?;
    if mark
        .and_then(|mark| mark.reopened_at)
        .is_some_and(|reopened_at| retired_at <= reopened_at)
    {
        return None;
    }
    Some(Retirement {
        retired_at,
        role: mark.and_then(|mark| mark.role.clone()),
        successor: mark.and_then(|mark| mark.successor.clone()),
    })
}

/// Whether the thread is retired now: the newest of its mark, its transcript's close on request and the
/// engine's retirement, unless an explicit reopen came after it. `closed_at` is the holder's transcript
/// record, absent anywhere else.
pub fn retirement_of(
    sessions_directory: &Path,
    durable_id: &str,
    closed_at: Option<i64>,
) -> Option<Retirement> {
    let mark = read_retired_mark(sessions_directory, durable_id);
    let engine = engine_retirement(sessions_directory, durable_id);
    combine_retirement(mark.as_ref(), engine.as_ref(), closed_at)
}

/// One directory's file names, once. A missing directory is an empty set; any other read error is
/// `None`, which makes the reader probe instead of trusting the snapshot.
fn directory_entries(directory: &Path) -> Option<HashSet<String>> {
    match std::fs::read_dir(directory) {
        Ok(entries) => Some(
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect(),
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(HashSet::new()),
        Err(_) => None,
    }
}

/// Snapshot-backed retirement lookup closure for batch listing.
pub type RetirementReader = Box<dyn Fn(&str, Option<i64>) -> Option<Retirement> + Send + Sync>;

/// Snapshot-backed retirement lookup for batch listing (`listCandidates`): scans the two retirement
/// directories once so non-retired threads cost zero file reads while preserving exact
/// `retirement_of` semantics.
pub fn create_retirement_reader(sessions_directory: &Path) -> RetirementReader {
    let sessions_directory = sessions_directory.to_path_buf();
    let mark_files = directory_entries(&sessions_directory.join(RETIRED_DIRECTORY));
    let engine_files = directory_entries(
        &sessions_directory
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(ENGINE_RETIRED_DIRECTORY),
    );
    Box::new(move |durable_id: &str, closed_at: Option<i64>| {
        let file = retired_file_name(durable_id);
        let has_mark = mark_files
            .as_ref()
            .is_none_or(|files| files.contains(&file));
        let has_engine = engine_files
            .as_ref()
            .is_none_or(|files| files.contains(&file));
        if !has_mark && !has_engine && closed_at.is_none() {
            return None;
        }
        let mark = has_mark
            .then(|| read_retired_mark(&sessions_directory, durable_id))
            .flatten();
        let engine = has_engine
            .then(|| engine_retirement(&sessions_directory, durable_id))
            .flatten();
        combine_retirement(mark.as_ref(), engine.as_ref(), closed_at)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::retired_failure::{retired_failure, retired_tool_failure};
    use serde_json::json;

    fn retirement_at(retired_at: i64, role: Option<&str>, successor: Option<&str>) -> Retirement {
        Retirement {
            retired_at,
            role: role.map(str::to_owned),
            successor: successor.map(str::to_owned),
        }
    }

    fn write_engine_marker(sessions_directory: &Path, durable_id: &str, text: &str) {
        let directory = sessions_directory
            .parent()
            .expect("parent")
            .join(ENGINE_RETIRED_DIRECTORY);
        std::fs::create_dir_all(&directory).expect("engine directory");
        std::fs::write(directory.join(retired_file_name(durable_id)), text).expect("engine marker");
    }

    #[test]
    fn percent_encodes_a_durable_id_as_encode_uri_component_does() {
        assert_eq!(encode_durable_id("aZ09-_.!~*'()"), "aZ09-_.!~*'()");
        assert_eq!(encode_durable_id("a/b c"), "a%2Fb%20c");
        assert_eq!(encode_durable_id("100%"), "100%25");
        assert_eq!(encode_durable_id("한"), "%ED%95%9C");
        assert_eq!(encode_durable_id("a?b=c&d#e"), "a%3Fb%3Dc%26d%23e");
    }

    #[test]
    fn retire_reopen_and_retire_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");
        let id = "durable/id";

        assert_eq!(retirement_of(&sessions, id, None), None);

        retire_thread(
            &sessions,
            id,
            &retirement_at(1_000, Some("lead"), Some("s2")),
        )
        .expect("retire");
        let mark = read_retired_mark(&sessions, id).expect("mark");
        assert_eq!(
            mark,
            RetiredMark {
                retired_at: 1_000,
                role: Some("lead".to_owned()),
                successor: Some("s2".to_owned()),
                reopened_at: None,
            }
        );
        assert_eq!(
            retirement_of(&sessions, id, None),
            Some(retirement_at(1_000, Some("lead"), Some("s2")))
        );

        // An explicit reopen lifts it.
        record_reopen(&sessions, id, 2_000).expect("reopen");
        assert_eq!(retirement_of(&sessions, id, None), None);
        assert_eq!(retirement_of(&sessions, id, Some(1_500)), None);
        assert_eq!(
            retirement_of(&sessions, id, Some(2_001)),
            Some(retirement_at(2_001, Some("lead"), Some("s2")))
        );

        // A fresh retirement replaces the reopened mark.
        retire_thread(&sessions, id, &retirement_at(3_000, None, None)).expect("re-retire");
        let mark = read_retired_mark(&sessions, id).expect("mark");
        assert_eq!(mark.reopened_at, None);
        assert_eq!(mark.role, None);
        assert_eq!(
            retirement_of(&sessions, id, None),
            Some(retirement_at(3_000, None, None))
        );
        assert_eq!(
            retirement_of(&sessions, id, Some(2_500)),
            Some(retirement_at(3_000, None, None))
        );

        // A reopen of a thread with no mark writes nothing.
        record_reopen(&sessions, "other", 4_000).expect("no-mark reopen");
        assert!(!mark_path(&sessions, "other").exists());
    }

    #[test]
    fn mark_file_is_encoded_and_written_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions");
        let id = "a/b";
        retire_thread(&sessions, id, &retirement_at(1_000, None, None)).expect("retire");
        let path = sessions.join("retired").join("a%2Fb.json");
        assert!(path.exists());
        let text = std::fs::read_to_string(&path).expect("mark text");
        assert_eq!(text, r#"{"retired_at":1000}"#);
        let names: Vec<_> = std::fs::read_dir(sessions.join("retired"))
            .expect("retired directory")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a%2Fb.json".to_owned()]);

        record_reopen(&sessions, id, 2_000).expect("reopen");
        let text = std::fs::read_to_string(&path).expect("mark text");
        assert_eq!(text, r#"{"retired_at":1000,"reopened_at":2000}"#);
    }

    #[test]
    fn mark_keeps_no_empty_role_or_successor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(sessions.join("retired")).expect("retired directory");
        std::fs::write(
            mark_path(&sessions, "t"),
            json!({"retired_at": 500, "role": "", "successor": "", "reopened_at": "x"}).to_string(),
        )
        .expect("mark");
        assert_eq!(
            read_retired_mark(&sessions, "t"),
            Some(RetiredMark {
                retired_at: 500,
                role: None,
                successor: None,
                reopened_at: None,
            })
        );
        assert_eq!(
            retirement_of(&sessions, "t", None),
            Some(retirement_at(500, None, None))
        );
    }

    #[test]
    fn combine_takes_the_newest_of_the_mark_close_and_engine() {
        let mark = RetiredMark {
            retired_at: 1_000,
            role: Some("lead".to_owned()),
            successor: Some("s2".to_owned()),
            reopened_at: None,
        };
        let engine = retirement_at(2_000, None, None);

        assert_eq!(combine_retirement(None, None, None), None);
        assert_eq!(
            combine_retirement(Some(&mark), None, None),
            Some(retirement_at(1_000, Some("lead"), Some("s2")))
        );
        // The holder's transcript close later than the mark wins; the mark names the holder.
        assert_eq!(
            combine_retirement(Some(&mark), None, Some(1_500)),
            Some(retirement_at(1_500, Some("lead"), Some("s2")))
        );
        // The engine's retirement later than the mark wins.
        assert_eq!(
            combine_retirement(Some(&mark), Some(&engine), Some(1_500)),
            Some(retirement_at(2_000, Some("lead"), Some("s2")))
        );
        assert_eq!(
            combine_retirement(None, Some(&engine), Some(1_500)),
            Some(retirement_at(2_000, None, None))
        );
        assert_eq!(
            combine_retirement(None, None, Some(1_500)),
            Some(retirement_at(1_500, None, None))
        );

        // A reopen at or after the newest instant lifts it.
        let reopened = RetiredMark {
            reopened_at: Some(1_500),
            ..mark.clone()
        };
        assert_eq!(
            combine_retirement(Some(&reopened), Some(&engine), Some(1_500)),
            Some(retirement_at(2_000, Some("lead"), Some("s2")))
        );
        let reopened = RetiredMark {
            reopened_at: Some(2_000),
            ..mark.clone()
        };
        assert_eq!(
            combine_retirement(Some(&reopened), Some(&engine), None),
            None
        );
        // A reopen never lifts a later instant.
        let reopened = RetiredMark {
            reopened_at: Some(1_200),
            ..mark.clone()
        };
        assert_eq!(
            combine_retirement(Some(&reopened), Some(&engine), None),
            Some(retirement_at(2_000, Some("lead"), Some("s2")))
        );
        // A reopen only lifts when the mark names it.
        assert_eq!(
            combine_retirement(Some(&mark), None, Some(1_001)),
            Some(retirement_at(1_001, Some("lead"), Some("s2")))
        );
    }

    #[test]
    fn engine_marker_is_read_beside_the_sessions_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");

        assert_eq!(retirement_of(&sessions, "t1", None), None);

        write_engine_marker(
            &sessions,
            "t1",
            r#"{"retiredAt":"2026-01-02T03:04:05.006Z","reason":"takeover"}"#,
        );
        let retired_at =
            crate::thread::wake::session_target::parse_iso_timestamp_ms("2026-01-02T03:04:05.006Z")
                .expect("instant");
        assert_eq!(
            retirement_of(&sessions, "t1", None),
            Some(retirement_at(retired_at, None, None))
        );
        // A close on request later than the engine's retirement wins, and names no holder.
        assert_eq!(
            retirement_of(&sessions, "t1", Some(retired_at + 1)),
            Some(retirement_at(retired_at + 1, None, None))
        );
        // A mark on this device outranks the engine marker.
        retire_thread(&sessions, "t1", &retirement_at(1, Some("lead"), Some("s2")))
            .expect("retire");
        assert_eq!(
            retirement_of(&sessions, "t1", None),
            Some(retirement_at(retired_at, Some("lead"), Some("s2")))
        );

        // An invalid marker is no retirement.
        write_engine_marker(&sessions, "t2", "{not json");
        assert_eq!(retirement_of(&sessions, "t2", None), None);
        write_engine_marker(&sessions, "t3", r#"{"reason":"takeover"}"#);
        assert_eq!(retirement_of(&sessions, "t3", None), None);
        write_engine_marker(&sessions, "t4", r#"{"retiredAt":"not a time"}"#);
        assert_eq!(retirement_of(&sessions, "t4", None), None);
    }

    #[test]
    fn reader_snapshots_both_directories_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");

        // Missing directories: no thread is retired, even with a close on request.
        let reader = create_retirement_reader(&sessions);
        assert_eq!(reader("t1", None), None);
        assert_eq!(
            reader("t1", Some(700)),
            Some(retirement_at(700, None, None))
        );
        assert!(!sessions.join(RETIRED_DIRECTORY).exists());

        // A mark created after the snapshot is not seen: the snapshot holds no file and no read is made.
        retire_thread(&sessions, "late", &retirement_at(1_000, None, None)).expect("retire");
        assert_eq!(reader("late", None), None);
        assert_eq!(
            reader("late", Some(1_500)),
            Some(retirement_at(1_500, None, None))
        );

        // A reader made after the files exist reads them.
        let reader = create_retirement_reader(&sessions);
        assert_eq!(reader("late", None), Some(retirement_at(1_000, None, None)));
        // A reader made before the reopen reads the reopened mark and lifts the retirement.
        let reader_before = create_retirement_reader(&sessions);
        record_reopen(&sessions, "late", 2_000).expect("reopen");
        assert_eq!(reader_before("late", None), None);
        assert_eq!(reader_before("late", Some(1_500)), None);
        let reader = create_retirement_reader(&sessions);
        assert_eq!(reader("late", None), None);
        assert_eq!(reader("late", Some(1_500)), None);
        // The holder's transcript close later than the reopen retires it again.
        assert_eq!(
            reader("late", Some(2_001)),
            Some(retirement_at(2_001, None, None))
        );

        // An engine marker alone retires the thread.
        write_engine_marker(
            &sessions,
            "engine",
            r#"{"retiredAt":"2026-01-02T03:04:05.006Z"}"#,
        );
        let retired_at =
            crate::thread::wake::session_target::parse_iso_timestamp_ms("2026-01-02T03:04:05.006Z")
                .expect("instant");
        let reader = create_retirement_reader(&sessions);
        assert_eq!(
            reader("engine", None),
            Some(retirement_at(retired_at, None, None))
        );
        // A non-retired thread with no close on request costs no read.
        assert_eq!(reader("none", None), None);
    }

    #[test]
    fn reader_probes_when_a_directory_cannot_be_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions");
        // Not a directory: `retired` cannot be listed, so the reader must probe instead.
        std::fs::write(sessions.join(RETIRED_DIRECTORY), "not a directory").expect("file");
        write_engine_marker(
            &sessions,
            "engine",
            r#"{"retiredAt":"2026-01-02T03:04:05.006Z"}"#,
        );
        let retired_at =
            crate::thread::wake::session_target::parse_iso_timestamp_ms("2026-01-02T03:04:05.006Z")
                .expect("instant");
        let reader = create_retirement_reader(&sessions);
        assert_eq!(
            reader("engine", None),
            Some(retirement_at(retired_at, None, None))
        );
        assert_eq!(
            reader("engine", Some(retired_at + 1)),
            Some(retirement_at(retired_at + 1, None, None))
        );
    }

    #[test]
    fn retired_failure_names_the_successor_and_the_holder() {
        let retired_at = 1_767_323_045_006_i64;
        let iso = crate::thread::remote::ports::iso_from_ms(retired_at);

        let plain =
            retired_tool_failure("t1", &retirement_at(retired_at, None, None), Some("dev2"));
        assert_eq!(plain.code.as_str(), "target_retired");
        assert_eq!(
            plain.message,
            format!("Thread t1 was retired at {iso} and takes no message.")
        );
        assert_eq!(
            plain.next_action,
            "Send to the session that holds its role now; reopen it with tool.thread_create({ thread }) only if it must run again."
        );
        assert_eq!(
            plain.details,
            Some(json!({"thread": "t1", "retired_at": iso, "device": "dev2"}))
        );

        let handed = retired_tool_failure("t1", &retirement_at(retired_at, None, Some("s2")), None);
        assert_eq!(
            handed.message,
            format!(
                "Thread t1 was retired at {iso} and takes no message. Its role is held by s2 now."
            )
        );
        assert_eq!(handed.next_action, "Send to s2 instead.");
        assert_eq!(
            handed.details,
            Some(json!({"thread": "t1", "retired_at": iso, "successor": "s2"}))
        );

        let held = retired_tool_failure(
            "t1",
            &retirement_at(retired_at, Some("lead"), Some("s2")),
            Some("dev2"),
        );
        assert_eq!(
            held.message,
            format!(
                "Thread t1 was retired at {iso} and takes no message. Its role lead is held by s2 now."
            )
        );
        assert_eq!(held.next_action, "Send to s2 instead.");
        assert_eq!(
            held.details,
            Some(json!({
                "thread": "t1",
                "retired_at": iso,
                "role": "lead",
                "successor": "s2",
                "device": "dev2",
            }))
        );

        let error = retired_failure("t1", &retirement_at(retired_at, Some("lead"), None), None);
        assert_eq!(error["kind"], "error");
        assert_eq!(error["error"]["code"], "target_retired");
        assert_eq!(error["error"]["details"]["role"], "lead");
        assert!(error["error"].get("uncertain").is_none());
    }
}
