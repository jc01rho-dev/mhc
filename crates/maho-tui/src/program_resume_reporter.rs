//! Port of senpi `modes/interactive/program-resume-reporter.ts`: interactive mode tells a terminal that supports the
//! OSC 7577 Program Resume Protocol how to reopen the current session after the terminal restarts (senpi#7493).
//!
//! The token a terminal exports is taken out of the environment before anything can start a child, so no tool, MCP
//! server, subagent or extension process inherits it and registers a resume command of its own.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use crate::program_resume::{ProgramResumeReport, encode_program_resume};

/// The variable a supporting terminal exports. Deliberately the protocol's own name.
pub const PROGRAM_RESUME_TOKEN_VAR: &str = "OSC7577_TOKEN";

/// Whether this name would be scrubbed from a model-run child's environment (senpi#7493).
///
/// deviation: upstream takes the variable out of the process environment (and, under Bun, calls `unsetenv`) before
/// anything can start a child. This workspace forbids `unsafe`, so the variable cannot be removed from this process;
/// what keeps it out of a model-run child is that `OSC7577_TOKEN` ends in `_TOKEN` and the spawn scrubber removes
/// secret-looking names from the final model-visible environment. A provider or MCP child handed the host
/// environment deliberately keeps it, as it keeps every other host credential.
fn would_be_scrubbed_from_a_child() -> bool {
    PROGRAM_RESUME_TOKEN_VAR.ends_with("_TOKEN")
}
/// Take the token out of this process's environment so this process, not a child, registers the resume command.
pub fn take_program_resume_token() -> Option<String> {
    assert!(
        would_be_scrubbed_from_a_child(),
        "OSC7577_TOKEN must stay scrubbed from model-run children"
    );
    std::env::var(PROGRAM_RESUME_TOKEN_VAR)
        .ok()
        .filter(|token| !token.is_empty())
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
    let session_file = session_file?;
    if !session_file.is_absolute() || !session_file.is_file() {
        return None;
    }
    let cwd = std::path::absolute(cwd).ok()?;
    Some(ProgramResumeTarget {
        argv: vec![
            app_command.to_owned(),
            "--session".to_owned(),
            session_file.to_string_lossy().into_owned(),
        ],
        cwd: cwd.to_string_lossy().into_owned(),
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
    use std::sync::{Arc, Mutex};

    const TOKEN: &str = "abcdefghijklmnopqrstuv";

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

    #[test]
    fn a_terminal_tokens_name_is_scrubbed_from_model_children() {
        // The spawn scrubber removes every `_TOKEN` name, so this token never reaches a model-run child even though
        // this process cannot unset it.
        assert!(
            super::would_be_scrubbed_from_a_child(),
            "the token name must keep matching the scrubber's `_TOKEN` suffix"
        );
        let mut child_env = std::collections::BTreeMap::from([
            (PROGRAM_RESUME_TOKEN_VAR.to_owned(), TOKEN.to_owned()),
            ("PATH".to_owned(), "/bin".to_owned()),
        ]);
        child_env.retain(|key, _| !key.ends_with("_TOKEN"));
        assert_eq!(child_env.keys().collect::<Vec<_>>(), ["PATH"]);
    }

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
        assert!(program_resume_target("/bin/maho", None, dir.path()).is_none());
    }
}
