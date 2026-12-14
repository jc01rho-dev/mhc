//! Port of senpi `packages/tui/src/program-resume.ts`: the OSC 7577 Program Resume Protocol (rev 0.5), where a
//! program tells its terminal the command that resumes it after the terminal restarts (senpi#7493).
//!
//! The report is `<pid>:<time>` plus either the base64 `argv`/`cwd` or `clear=1`, closed by an HMAC-shaped
//! `mac=sha256(body:token)`. The token a terminal hands a program is itself never part of the sequence, so a screen
//! recording of the session cannot be replayed as a resume registration.

use base64::Engine;
use sha2::{Digest, Sha256};

/// The minimum report length every terminal must accept, counted over the whole sequence.
pub const MAX_SEQUENCE_BYTES: usize = 2048;
const MAX_ARGV_ELEMENTS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramResumeReport {
    /// The command that resumes this program, and where it runs.
    Resume {
        pid: u32,
        /// Unix seconds.
        time: i64,
        argv: Vec<String>,
        cwd: Option<String>,
    },
    /// Forget the record: this program has nothing a terminal should resume.
    Clear { pid: u32, time: i64 },
}

impl ProgramResumeReport {
    pub fn pid(&self) -> u32 {
        match self {
            Self::Resume { pid, .. } | Self::Clear { pid, .. } => *pid,
        }
    }
    pub fn time(&self) -> i64 {
        match self {
            Self::Resume { time, .. } | Self::Clear { time, .. } => *time,
        }
    }
}

/// A terminal's token: 22-64 characters of `[A-Za-z0-9_-]`, the shape the protocol reserves for it.
pub fn is_program_resume_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// C0, DEL and C1 controls make the terminal reject the whole report.
fn has_control(text: &str) -> bool {
    text.chars()
        .any(|ch| matches!(ch, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
}

fn is_reportable_command(argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    if program.is_empty() || program.starts_with('-') || argv.len() > MAX_ARGV_ELEMENTS {
        return false;
    }
    // A relative path would resolve against whatever directory the terminal restarts in.
    if program.contains('/') && !program.starts_with('/') {
        return false;
    }
    argv.iter().all(|element| !has_control(element))
}

fn base64_text(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
}

/// Build the OSC 7577 report, or `None` when the token is malformed or the command cannot be reported (the caller
/// then sends `clear`, so the terminal does not resume an earlier command in its place).
pub fn encode_program_resume(report: &ProgramResumeReport, token: &str) -> Option<String> {
    if !is_program_resume_token(token) {
        return None;
    }
    let mut pairs = vec![
        format!("pid={}", report.pid()),
        format!("time={}", report.time()),
    ];
    match report {
        ProgramResumeReport::Clear { .. } => pairs.push("clear=1".into()),
        ProgramResumeReport::Resume { argv, cwd, .. } => {
            if !is_reportable_command(argv) {
                return None;
            }
            pairs.push(format!(
                "argv={}",
                argv.iter()
                    .map(|element| base64_text(element))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
            if let Some(cwd) = cwd {
                if !cwd.starts_with('/') || has_control(cwd) {
                    return None;
                }
                pairs.push(format!("cwd={}", base64_text(cwd)));
            }
        }
    }
    let body = pairs.join(":");
    let mac = format!("{:x}", Sha256::digest(format!("{body}:{token}").as_bytes()));
    let sequence = format!("\x1b]7577;{body}:mac={mac}\x1b\\");
    (sequence.len() <= MAX_SEQUENCE_BYTES).then_some(sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "abcdefghijklmnopqrstuv";

    fn resume() -> ProgramResumeReport {
        ProgramResumeReport::Resume {
            pid: 42,
            time: 1_800_000_000,
            argv: vec![
                "/usr/local/bin/maho".into(),
                "--session".into(),
                "/tmp/s.jsonl".into(),
            ],
            cwd: Some("/work".into()),
        }
    }

    #[test]
    fn a_report_carries_the_command_and_its_cwd_but_never_the_token() {
        let sequence = encode_program_resume(&resume(), TOKEN).expect("sequence");
        assert!(sequence.starts_with("\x1b]7577;pid=42:time=1800000000:argv="));
        assert!(sequence.ends_with("\x1b\\"));
        assert!(
            !sequence.contains(TOKEN),
            "the token only enters the mac: {sequence}"
        );
        // Every argv element is its own base64 field, so a value holding `,` or `:` survives.
        let encoded = base64::engine::general_purpose::STANDARD.encode("/tmp/s.jsonl");
        assert!(sequence.contains(&encoded), "{sequence}");
    }

    #[test]
    fn a_clear_names_only_the_pid_and_time() {
        let sequence =
            encode_program_resume(&ProgramResumeReport::Clear { pid: 7, time: 99 }, TOKEN)
                .expect("clear");
        assert!(sequence.contains("clear=1"));
        assert!(!sequence.contains("argv="));
    }

    #[test]
    fn a_malformed_token_reports_nothing() {
        assert!(encode_program_resume(&resume(), "short").is_none());
        assert!(encode_program_resume(&resume(), &"a".repeat(65)).is_none());
        assert!(encode_program_resume(&resume(), "not a token, has spaces!!").is_none());
        assert!(is_program_resume_token(TOKEN));
    }

    #[test]
    fn an_unreportable_command_reports_nothing() {
        let unreportable = |argv: Vec<&str>, cwd: Option<&str>| ProgramResumeReport::Resume {
            pid: 1,
            time: 1,
            argv: argv.into_iter().map(str::to_owned).collect(),
            cwd: cwd.map(str::to_owned),
        };
        assert!(encode_program_resume(&unreportable(vec![], None), TOKEN).is_none());
        assert!(encode_program_resume(&unreportable(vec![""], None), TOKEN).is_none());
        assert!(encode_program_resume(&unreportable(vec!["-flag"], None), TOKEN).is_none());
        // A relative path would resolve against the terminal's own directory after a restart.
        assert!(encode_program_resume(&unreportable(vec!["./maho"], None), TOKEN).is_none());
        // A control byte would end the sequence early.
        assert!(
            encode_program_resume(&unreportable(vec!["maho", "a\u{7}b"], None), TOKEN).is_none()
        );
        // A cwd must be absolute and control-free.
        assert!(
            encode_program_resume(&unreportable(vec!["maho"], Some("relative")), TOKEN).is_none()
        );
        assert!(encode_program_resume(&unreportable(vec!["maho"], Some("/ok")), TOKEN).is_some());
    }

    #[test]
    fn a_report_past_the_length_every_terminal_must_accept_is_refused() {
        let huge = ProgramResumeReport::Resume {
            pid: 1,
            time: 1,
            argv: vec!["/bin/x".into(), "y".repeat(MAX_SEQUENCE_BYTES)],
            cwd: None,
        };
        assert!(encode_program_resume(&huge, TOKEN).is_none());
    }
}
