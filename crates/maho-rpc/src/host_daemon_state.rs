#[cfg(unix)]
use crate::host_daemon_paths::HOST_STATE_FILE_MODE;
use crate::host_daemon_paths::{
    HostDaemonPaths, HostDaemonStateError, create_generation_directory, generation_paths,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{fs, io, path::Path};
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostDaemonSettings {
    pub socket: String,
    pub capabilities: Vec<String>,
    pub cold_start: String,
    pub idle_exit_ms: f64,
    pub generation: f64,
    pub instance_id: String,
}
pub fn write_host_settings(
    paths: &HostDaemonPaths,
    settings: &HostDaemonSettings,
) -> Result<(), HostDaemonStateError> {
    let generation = generation_paths(paths, &settings.instance_id);
    create_generation_directory(&generation)?;
    write_state_file(&paths.settings_file, settings)?;
    write_state_file(&generation.settings_file, settings)
}
pub fn read_host_settings(paths: &HostDaemonPaths) -> io::Result<Option<Map<String, Value>>> {
    let text = read_file_or_undefined(&paths.settings_file)?;
    let Some(parsed) = parse_json(text.as_deref()) else {
        return Ok(None);
    };
    let mut fields = Map::new();
    if let Some(value) = parsed.get("coldStart").filter(|v| v.is_string()) {
        fields.insert("coldStart".into(), value.clone());
    }
    if let Some(value) = parsed.get("idleExitMs").filter(|v| v.is_number()) {
        fields.insert("idleExitMs".into(), value.clone());
    }
    Ok(Some(fields))
}
/// Replaces `path` by rename. These files are read without a lock (`host status`, the prune, the pointer election)
/// while their writer is running, and a write in place truncates first: a reader in between, or any reader after a
/// writer that ended there, found no record and reported a live generation as absent (senpi#3305).
pub fn write_state_file(path: &Path, content: &impl Serialize) -> Result<(), HostDaemonStateError> {
    write_state_file_with(path, content, &mut |from, to| fs::rename(from, to))
}

/// [`write_state_file`] with the rename that publishes the staged file injected (a test drives a refusal).
pub fn write_state_file_with(
    path: &Path,
    content: &impl Serialize,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<(), HostDaemonStateError> {
    let temporary = std::path::PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let result = stage_state_file(&temporary, content)
        .and_then(|()| rename_retrying_transient(&mut || rename(&temporary, path)));
    result.map_err(|source| {
        drop(fs::remove_file(&temporary));
        HostDaemonStateError {
            path: path.into(),
            source,
        }
    })
}

fn stage_state_file(temporary: &Path, content: &impl Serialize) -> io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(HOST_STATE_FILE_MODE);
    }
    let mut file = options.open(temporary)?;
    serde_json::to_writer(&mut file, content).map_err(io::Error::other)?;
    file.write_all(b"\n")
}

/// Windows refuses to replace a file another process (an antivirus, the indexer, a lock-free reader) has open for a
/// moment; those refusals clear on their own (senpi `isTransientRenameError`: `EPERM`, `EBUSY`, `EACCES`).
pub fn is_transient_rename_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
    )
}

const RENAME_RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 160];

/// Runs `rename`, retrying a transiently refused replace after 10, 20, 40, 80 and 160 ms; any other error, or the
/// last refusal, is returned as is (senpi `renameRetryingTransient`, senpi#7499).
pub fn rename_retrying_transient(rename: &mut dyn FnMut() -> io::Result<()>) -> io::Result<()> {
    for delay in RENAME_RETRY_DELAYS_MS {
        match rename() {
            Err(error) if is_transient_rename_error(&error) => {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    rename()
}
pub fn read_file_or_undefined(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
pub fn parse_json(text: Option<&str>) -> Option<Map<String, Value>> {
    match serde_json::from_str::<Value>(text?).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}
pub fn is_record(value: &Value) -> bool {
    value.is_object()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_array_and_null_are_not_records() {
        for text in ["[1]", "null", "false", "bad"] {
            assert!(parse_json(Some(text)).is_none());
        }
        assert!(parse_json(Some("{}")).is_some());
    }
    #[test]
    fn settings_published_in_both_locations() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::host_daemon_paths::create_host_daemon_paths("s", temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let settings = HostDaemonSettings {
            socket: "s".into(),
            capabilities: vec!["x".into()],
            cold_start: "normal".into(),
            idle_exit_ms: 1000.,
            generation: 0.,
            instance_id: "one".into(),
        };
        write_host_settings(&paths, &settings).unwrap();
        assert_eq!(
            fs::read(&paths.settings_file).unwrap(),
            fs::read(generation_paths(&paths, "one").settings_file).unwrap()
        );
        assert_eq!(read_host_settings(&paths).unwrap().unwrap().len(), 2);
    }
    fn refused(kind: io::ErrorKind) -> io::Error {
        io::Error::new(kind, "operation not permitted, rename")
    }

    /// 7499-host-state-transient-replace.test.ts: a replace Windows refuses for a moment is retried until it
    /// lands, the old record stays readable meanwhile, a refusal that outlasts the retries is returned, and any
    /// other error ends the first attempt.
    #[test]
    fn a_transiently_refused_replace_is_retried_and_any_other_error_is_not() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("host.pid");
        let staged = temp.path().join("host.pid.staged.tmp");
        fs::write(&path, "{\"pid\":1}\n").unwrap();
        fs::write(&staged, "{\"pid\":2}\n").unwrap();
        let mut refusals = vec![io::ErrorKind::ResourceBusy, io::ErrorKind::PermissionDenied];
        let mut seen = Vec::new();
        let mut attempts = 0;
        rename_retrying_transient(&mut || {
            attempts += 1;
            match refusals.pop() {
                Some(kind) => {
                    seen.push(fs::read_to_string(&path).unwrap());
                    Err(refused(kind))
                }
                None => fs::rename(&staged, &path),
            }
        })
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(seen, ["{\"pid\":1}\n", "{\"pid\":1}\n"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"pid\":2}\n");

        let mut attempts = 0;
        let outlasted = rename_retrying_transient(&mut || {
            attempts += 1;
            Err(refused(io::ErrorKind::PermissionDenied))
        });
        assert_eq!(
            outlasted.map_err(|error| error.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
        assert!(attempts > 1);

        let mut attempts = 0;
        let other = rename_retrying_transient(&mut || {
            attempts += 1;
            Err(refused(io::ErrorKind::StorageFull))
        });
        assert_eq!(
            other.map_err(|error| error.kind()),
            Err(io::ErrorKind::StorageFull)
        );
        assert_eq!(attempts, 1);
    }

    /// The writer keeps the old record whole through refusals, publishes, and never leaves a temporary behind.
    #[test]
    fn a_state_write_replaces_the_record_and_leaves_no_temporary() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("host.pid");
        fs::write(&path, "{\"pid\":1}\n").unwrap();
        let temporaries = || {
            fs::read_dir(temp.path())
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect::<Vec<_>>()
        };
        let mut refusals = vec![io::ErrorKind::ResourceBusy];
        let mut seen = Vec::new();
        write_state_file_with(
            &path,
            &serde_json::json!({"pid":2}),
            &mut |from, to| match refusals.pop() {
                Some(kind) => {
                    seen.push(fs::read_to_string(to).unwrap());
                    Err(refused(kind))
                }
                None => fs::rename(from, to),
            },
        )
        .unwrap();
        assert_eq!(seen, ["{\"pid\":1}\n"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"pid\":2}\n");
        assert_eq!(temporaries(), Vec::<String>::new());

        let failed = write_state_file_with(&path, &serde_json::json!({"pid":3}), &mut |_, _| {
            Err(refused(io::ErrorKind::ResourceBusy))
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"pid\":2}\n");
        assert_eq!(temporaries(), Vec::<String>::new());

        let occupied = temp.path().join("occupied");
        fs::create_dir(&occupied).unwrap();
        fs::write(occupied.join("keep"), "x").unwrap();
        assert!(write_state_file(&occupied, &serde_json::json!({"pid":4})).is_err());
        assert!(occupied.join("keep").exists());
        assert_eq!(temporaries(), Vec::<String>::new());
    }

    /// issue-3305-generation-record-torn-rewrite.test.ts: a running generation's record is REPLACED, never written
    /// through, so a reader holding the previous one (a hard link stands in for it) never sees it emptied or
    /// changed, and the generation stays in the status rows.
    #[cfg(unix)]
    #[test]
    fn rewriting_a_running_generations_record_replaces_it() {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("rpc.sock").to_string_lossy().into_owned();
        let paths = crate::host_daemon_paths::create_host_daemon_paths(&socket, temp.path());
        crate::host_daemon_paths::create_daemon_directories(&paths).unwrap();
        let mut spawned = crate::host_daemon_registration::HostRegistration {
            pid: std::process::id(),
            process_start_time: None,
            socket,
            instance_id: "successor".into(),
            generation: 2.0,
            launch_profile_id: "profile".into(),
            build: None,
        };
        crate::host_daemon_registration::write_generation_record(&paths, &spawned).unwrap();
        let held_by_reader = temp.path().join("held-by-reader");
        fs::hard_link(
            generation_paths(&paths, "successor").pid_file,
            &held_by_reader,
        )
        .unwrap();
        let previous = fs::read_to_string(&held_by_reader).unwrap();
        spawned.build = Some(crate::host_daemon_registration::RegisteredBuild {
            text: "2026.11.26".into(),
            ordinal: [2026, 11, 26, 0, 0].map(serde_json::Value::from),
        });
        crate::host_daemon_registration::write_host_registration(&paths, &spawned).unwrap();
        assert_eq!(fs::read_to_string(&held_by_reader).unwrap(), previous);
        let rows = crate::host_generations::read_generation_rows(&paths).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (
                    row.instance_id.as_str(),
                    row.generation,
                    row.engine_version.as_deref(),
                    row.current,
                    row.alive
                ))
                .collect::<Vec<_>>(),
            vec![("successor", 2.0, Some("2026.11.26"), true, true)]
        );
    }

    #[test]
    fn missing_and_not_directory_are_absent() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        fs::write(&file, "x").unwrap();
        assert!(
            read_file_or_undefined(&file.join("child"))
                .unwrap()
                .is_none()
        );
        assert!(
            read_file_or_undefined(&temp.path().join("absent"))
                .unwrap()
                .is_none()
        );
    }
}
