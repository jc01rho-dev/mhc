//! Port of senpi `modes/interactive/program-resume-reporter.ts`: interactive mode tells a terminal that supports the
//! OSC 7577 Program Resume Protocol how to reopen the current session after the terminal restarts (senpi#7493).
//!
//! The token a terminal exports is read once, then removed from this process's environment before the interactive
//! session starts children. That keeps the token out of MCP servers, provider subprocesses, extensions and model-run
//! children spawned after removal. Call [`take_program_resume_token`] at process startup (before starting children),
//! and also strip `OSC7577_TOKEN` from any child-command environment you construct explicitly.

use std::path::Path;
#[cfg(all(test, unix))]
use std::path::PathBuf;

use crate::program_resume::{ProgramResumeReport, encode_program_resume};

/// The variable a supporting terminal exports. Deliberately the protocol's own name.
pub const PROGRAM_RESUME_TOKEN_VAR: &str = "OSC7577_TOKEN";

/// Remove the OSC 7577 token from this process's environment so no later child inherits it.
///
/// Goes through `maho_process_env::apply`, the workspace's designated process-env mutation entry (edition 2021,
/// startup-only, single-threaded caller): a snapshot holding just this variable against an empty target removes it
/// whatever its value, including one that is not valid UTF-8.
fn remove_program_resume_token_from_process_env() {
    let mut current = std::collections::HashMap::new();
    if let Some(value) = std::env::var_os(PROGRAM_RESUME_TOKEN_VAR) {
        current.insert(
            PROGRAM_RESUME_TOKEN_VAR.to_owned(),
            value.to_string_lossy().into_owned(),
        );
    }
    maho_process_env::apply(&current, &std::collections::HashMap::new());
}

/// Take the token out of this process's environment so this process, not a child, registers the resume command.
/// Also removes it from the process environment so MCP/provider/extension subprocesses that inherit the host
/// environment do not see it. Always removes the variable, even when no usable token is present.
///
/// A token that does not have the protocol's shape is dropped here rather than at every `sync`: a malformed token
/// can never encode, so returning it would leave the event loop retrying a report that can never be written.
pub fn take_program_resume_token() -> Option<String> {
    take_program_resume_token_with(
        || std::env::var(PROGRAM_RESUME_TOKEN_VAR).ok(),
        remove_program_resume_token_from_process_env,
    )
}

/// The read-then-remove order behind [`take_program_resume_token`], with the environment injected so a test never
/// mutates the real process environment (a `setenv` racing another thread's `getenv` is undefined behavior).
fn take_program_resume_token_with(
    read: impl FnOnce() -> Option<String>,
    remove: impl FnOnce(),
) -> Option<String> {
    let token = read().filter(|token| crate::program_resume::is_program_resume_token(token));
    // One startup-time removal point: no MCP/provider/extension/model-run child spawned after this inherits it.
    remove();
    token
}

/// What a terminal should resume: the command line and the directory it runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramResumeTarget {
    pub argv: Vec<String>,
    pub cwd: String,
}

/// The resume command of `session_file` run from `cwd`, or `None` when the session cannot be resumed: it was never
/// persisted, its file is gone, or the executable's own path is not absolute and so would not survive a restart.
pub fn program_resume_target(
    app_command: &str,
    session_file: Option<&Path>,
    cwd: &Path,
) -> Option<ProgramResumeTarget> {
    if !Path::new(app_command).is_absolute() {
        return None;
    }
    let session_file = session_file?;
    if !session_file.is_absolute() || !session_file.is_file() {
        return None;
    }
    let cwd = std::path::absolute(cwd).ok()?;
    // The protocol carries POSIX paths: the encoder rejects a cwd or program that is not `/`-rooted, so a target
    // built from Windows paths could never be written. Refuse it here rather than producing an unencodable target.
    let is_posix_path = |path: &str| path.starts_with('/');
    let session_file = session_file.to_str()?;
    let cwd = cwd.to_str()?;
    if !is_posix_path(session_file) || !is_posix_path(cwd) {
        return None;
    }
    Some(ProgramResumeTarget {
        argv: vec![
            app_command.to_owned(),
            "--session".to_owned(),
            session_file.to_owned(),
        ],
        cwd: cwd.to_owned(),
    })
}

/// Writes the report to the terminal and remembers what it wrote, so an unchanged session is reported once.
pub struct ProgramResumeReporter {
    token: String,
    pid: u32,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    write: Box<dyn FnMut(&str) + Send>,
    reported: Option<String>,
}

impl ProgramResumeReporter {
    pub fn new(
        token: String,
        pid: u32,
        now: impl Fn() -> i64 + Send + Sync + 'static,
        write: impl FnMut(&str) + Send + 'static,
    ) -> Self {
        Self {
            token,
            pid,
            now: Box::new(now),
            write: Box::new(write),
            reported: None,
        }
    }

    /// Report `target`, or clear the record when there is none or it cannot be reported. `refresh` reports an
    /// unchanged command again, for when another program may have replaced the record while this one was away.
    pub fn sync(&mut self, target: Option<&ProgramResumeTarget>, refresh: bool) {
        let key = target.map(|target| format!("{}\u{0}{}", target.argv.join("\u{0}"), target.cwd));
        if key.is_some() && key == self.reported && !refresh {
            return;
        }
        if let Some(target) = target {
            let report = ProgramResumeReport::Resume {
                pid: self.pid,
                time: (self.now)(),
                argv: target.argv.clone(),
                cwd: Some(target.cwd.clone()),
            };
            if let Some(sequence) = encode_program_resume(&report, &self.token) {
                (self.write)(&sequence);
                self.reported = key;
                return;
            }
        }
        self.clear();
    }

    /// Remove the record when the user ends the session; never on SIGHUP/SIGTERM, when the record is what a restart
    /// needs.
    pub fn clear(&mut self) {
        if self.reported.take().is_none() {
            return;
        }
        let report = ProgramResumeReport::Clear {
            pid: self.pid,
            time: (self.now)(),
        };
        if let Some(sequence) = encode_program_resume(&report, &self.token) {
            (self.write)(&sequence);
        }
    }

    /// Whether a record is currently registered.
    pub fn is_reporting(&self) -> bool {
        self.reported.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::program_resume::MAX_SEQUENCE_BYTES;
    #[cfg(unix)]
    use std::sync::{Arc, Mutex};

    const TOKEN: &str = "abcdefghijklmnopqrstuv";

    #[cfg(unix)]
    fn reporter() -> (ProgramResumeReporter, Arc<Mutex<Vec<String>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&written);
        (
            ProgramResumeReporter::new(
                TOKEN.into(),
                4242,
                || 1_800_000_000,
                move |sequence| {
                    sink.lock().unwrap().push(sequence.to_owned());
                },
            ),
            written,
        )
    }

    #[cfg(unix)]
    fn target(session: &str) -> ProgramResumeTarget {
        ProgramResumeTarget {
            argv: vec![
                "/usr/local/bin/maho".into(),
                "--session".into(),
                session.into(),
            ],
            cwd: "/work".into(),
        }
    }

    // The protocol is POSIX-shaped (a `/`-rooted program and cwd), so the path-building tests are unix-only;
    // on Windows `program_resume_target` refuses these paths by design and the encoder never runs.
    #[cfg(unix)]
    #[test]
    fn a_session_file_target_syncs_one_osc7577_sequence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session = dir.path().join("session.jsonl");
        std::fs::write(
            &session, "{}
",
        )
        .expect("write");
        let writes: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = writes.clone();
        let mut reporter = ProgramResumeReporter::new(
            TOKEN.to_string(),
            7,
            || 0,
            move |sequence| {
                sink.lock().expect("lock").push(sequence.to_owned());
            },
        );
        let target =
            program_resume_target("/usr/bin/maho", Some(&session), dir.path()).expect("target");
        reporter.sync(Some(&target), false);
        let writes = writes.lock().expect("lock");
        assert_eq!(writes.len(), 1);
        assert!(writes[0].starts_with("\x1b]7577;"));
        assert!(writes[0].ends_with("\x1b\\"));
    }

    #[test]
    fn the_spawn_scrubber_removes_the_osc7577_token() {
        // Defense in depth: even if a caller forgets to remove the token from the process env before forking,
        // the model-run child scrubber must drop it (it ends with `_TOKEN`, which the suffix rule matches).
        let mut child_env = std::collections::BTreeMap::from([
            (PROGRAM_RESUME_TOKEN_VAR.to_owned(), TOKEN.to_owned()),
            ("PATH".to_owned(), "/bin".to_owned()),
            ("HOME".to_owned(), "/home/u".to_owned()),
        ]);
        maho_process_env::env_scrub::scrub_secrets(&mut child_env, &[]);
        assert!(!child_env.contains_key(PROGRAM_RESUME_TOKEN_VAR));
        assert_eq!(child_env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[cfg(unix)]
    #[test]
    fn a_record_that_becomes_unencodable_emits_a_clear() {
        // A target the encoder refuses (here past the 2048-byte cap) must replace the live record with `clear=1`,
        // so the terminal stops resuming a command this session can no longer report.
        let (mut reporter, written) = reporter();
        let good = target("/tmp/a.jsonl");
        reporter.sync(Some(&good), false);
        let huge = ProgramResumeTarget {
            argv: vec!["/usr/local/bin/maho".into(), "y".repeat(MAX_SEQUENCE_BYTES)],
            cwd: "/work".into(),
        };
        reporter.sync(Some(&huge), false);
        let written = written.lock().unwrap();
        assert_eq!(written.len(), 2);
        assert!(written[1].contains("clear=1"), "{}", written[1]);
        assert!(!reporter.is_reporting());
    }

    #[test]
    fn only_a_token_of_the_protocols_shape_is_taken_and_the_variable_is_always_removed() {
        assert_eq!(take_from(Some(TOKEN)), (Some(TOKEN.to_owned()), 1));
        // A malformed token is dropped, and the variable is still removed.
        assert_eq!(take_from(Some("short")), (None, 1));
        assert_eq!(take_from(None), (None, 1));
    }

    fn take_from(token: Option<&str>) -> (Option<String>, usize) {
        let removals = std::cell::Cell::new(0usize);
        let token = token.map(str::to_owned);
        let result = take_program_resume_token_with(|| token, || removals.set(removals.get() + 1));
        (result, removals.get())
    }

    #[test]
    fn the_token_is_read_before_the_variable_is_removed() {
        let events = std::cell::RefCell::new(Vec::new());
        let taken = take_program_resume_token_with(
            || {
                events.borrow_mut().push("read");
                Some(TOKEN.to_owned())
            },
            || events.borrow_mut().push("remove"),
        );
        assert_eq!(taken.as_deref(), Some(TOKEN));
        assert_eq!(*events.borrow(), ["read", "remove"]);
    }

    #[test]
    fn the_real_environment_loses_the_token_in_an_isolated_process() {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                format!(
                    "{}::probe_the_real_environment_loses_the_token",
                    module_path!().split_once("::").map_or("", |(_, path)| path)
                )
                .as_str(),
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROGRAM_RESUME_TOKEN_VAR, TOKEN)
            .output()
            .expect("probe process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "probe failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("1 passed"),
            "probe did not run exactly once:\n{stdout}"
        );
    }

    #[test]
    #[ignore = "runs in an isolated process through the_real_environment_loses_the_token_in_an_isolated_process"]
    fn probe_the_real_environment_loses_the_token() {
        assert_eq!(take_program_resume_token().as_deref(), Some(TOKEN));
        assert!(std::env::var_os(PROGRAM_RESUME_TOKEN_VAR).is_none());
        assert!(take_program_resume_token().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn an_unchanged_session_is_reported_once_and_a_refresh_repeats_it() {
        let (mut reporter, written) = reporter();
        let one = target("/tmp/a.jsonl");
        reporter.sync(Some(&one), false);
        reporter.sync(Some(&one), false);
        assert_eq!(written.lock().unwrap().len(), 1);
        // Another program may have replaced the record while this one was away: a resume re-reports it.
        reporter.sync(Some(&one), true);
        assert_eq!(written.lock().unwrap().len(), 2);
        // A different session is a different record.
        reporter.sync(Some(&target("/tmp/b.jsonl")), false);
        assert_eq!(written.lock().unwrap().len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn no_target_clears_a_record_and_a_missing_one_writes_nothing() {
        let (mut reporter, written) = reporter();
        reporter.sync(None, false);
        assert!(written.lock().unwrap().is_empty(), "nothing to clear yet");
        reporter.sync(Some(&target("/tmp/a.jsonl")), false);
        assert!(reporter.is_reporting());
        reporter.sync(None, false);
        assert!(!reporter.is_reporting());
        let written = written.lock().unwrap();
        assert_eq!(written.len(), 2);
        assert!(written[1].contains("clear=1"));
    }

    #[cfg(unix)]
    #[test]
    fn a_session_that_is_not_on_disk_is_not_resumable() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            program_resume_target(
                "/bin/maho",
                Some(&dir.path().join("gone.jsonl")),
                dir.path()
            )
            .is_none()
        );
        let existing = dir.path().join("s.jsonl");
        std::fs::write(&existing, b"{}").expect("write");
        let target =
            program_resume_target("/bin/maho", Some(&existing), dir.path()).expect("resumable");
        assert_eq!(
            target.argv,
            [
                "/bin/maho".to_owned(),
                "--session".to_owned(),
                existing.to_string_lossy().into_owned()
            ]
        );
        assert!(PathBuf::from(&target.cwd).is_absolute());
        // A relative session path would resolve against the terminal's directory after a restart.
        assert!(
            program_resume_target("/bin/maho", Some(Path::new("s.jsonl")), dir.path()).is_none()
        );
        // A non-absolute executable path would resolve against the terminal's directory after a restart.
        assert!(program_resume_target("maho", Some(&existing), dir.path()).is_none());
        assert!(program_resume_target("/bin/maho", None, dir.path()).is_none());
    }
}
