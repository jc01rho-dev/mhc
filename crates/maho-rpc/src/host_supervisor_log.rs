//! The supervisor's stderr lines (senpi `host-supervisor-log.ts`). A detached daemon exiting right after a
//! buffered write can lose it, so every line is written and flushed synchronously. Each generation prefixes its
//! lines with an ISO-8601 UTC timestamp, its generation id and its pid, so overlapping generations stay apart in
//! the shared `stderr.log` (senpi#8515).
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use crate::protocol_identity::{HOST_DAEMON_DIR_ENV, HOST_INSTANCE_ID_ENV, present_instance_id};

/// senpi `LineState`: whether the previous write ended its line, so a mid-line write carries across calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineState {
    pub at_line_start: bool,
}

impl Default for LineState {
    fn default() -> Self {
        Self {
            at_line_start: true,
        }
    }
}

impl LineState {
    pub fn at_line_start() -> Self {
        Self {
            at_line_start: true,
        }
    }
}

/// senpi `hostLogPrefix`: `<ISO-8601 UTC> gen=<instanceId[:8]> pid=<pid> `.
pub fn host_log_prefix(instance_id: &str, pid: u32) -> String {
    host_log_prefix_at(instance_id, pid, chrono::Utc::now())
}

/// `hostLogPrefix` with an explicit clock, for tests and deterministic output.
pub fn host_log_prefix_at(
    instance_id: &str,
    pid: u32,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let generation = instance_id.get(..8).unwrap_or(instance_id);
    format!(
        "{} gen={} pid={} ",
        now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        generation,
        pid
    )
}

/// senpi `prefixLines`: prefixes every line that starts in `text`; `state` carries whether the previous write
/// ended its line.
pub fn prefix_lines<F>(text: &str, prefix: F, state: &mut LineState) -> String
where
    F: Fn() -> String,
{
    let mut out = String::new();
    let mut start = 0;
    let len = text.len();
    while start < len {
        if state.at_line_start {
            out.push_str(&prefix());
        }
        let end = text[start..].find('\n');
        match end {
            None => {
                out.push_str(&text[start..]);
                state.at_line_start = false;
                return out;
            }
            Some(relative) => {
                let absolute = start + relative;
                out.push_str(&text[start..=absolute]);
                state.at_line_start = true;
                start = absolute + 1;
            }
        }
    }
    out
}

// One fd 2 per process: the synchronous writer and `process.stderr` share where the last line ended.
struct ProcessLogState {
    prefix: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    line: LineState,
}

static PROCESS_LOG: Mutex<ProcessLogState> = Mutex::new(ProcessLogState {
    prefix: None,
    line: LineState {
        at_line_start: true,
    },
});

/// senpi `prefixHostLog`: `text` as this process writes it to fd 2, prefixed once `installHostLogPrefix` named
/// the generation. A prefix that cannot be built never drops the line.
pub fn prefix_host_log(text: &str) -> String {
    let mut guard = PROCESS_LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let prefix = match guard.prefix.clone() {
        Some(prefix) => prefix,
        None => return text.to_owned(),
    };
    let prefix_fn = move || prefix();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        prefix_lines(text, &prefix_fn, &mut guard.line)
    }));
    match result {
        Ok(out) => out,
        Err(_) => {
            guard.line.at_line_start = text.ends_with('\n');
            text.to_owned()
        }
    }
}

/// senpi `installHostLogPrefix`: names the generation this process writes the shared log for and prefixes
/// everything written through fd 2 from now on. A second call only renames the generation.
pub fn install_host_log_prefix(instance_id: &str, pid: u32) {
    let mut guard = PROCESS_LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let installed = guard.prefix.is_some();
    let id = instance_id.to_owned();
    guard.prefix = Some(Arc::new(move || host_log_prefix(&id, pid)));
    let _ = installed;
}

/// senpi `installSupervisedHostLogPrefix`: installs the prefix when this process is a supervised host child.
pub fn install_supervised_host_log_prefix() {
    install_supervised_host_log_prefix_with(&maho_support::env_vars().collect());
}

/// As above, with an explicit environment map (for tests).
pub fn install_supervised_host_log_prefix_with(env: &std::collections::HashMap<String, String>) {
    let Some(instance_id) = present_instance_id(env.get(HOST_INSTANCE_ID_ENV).map(String::as_str))
    else {
        return;
    };
    if env
        .get(HOST_DAEMON_DIR_ENV)
        .is_some_and(|dir| !dir.trim().is_empty())
    {
        install_host_log_prefix(&instance_id, std::process::id());
    }
}

/// Alias for `install_supervised_host_log_prefix_with`, matching upstream's `installSupervisedHostLogPrefix(env)`.
pub fn install_supervised_host_log_prefix_with_env(
    env: &std::collections::HashMap<String, String>,
) {
    install_supervised_host_log_prefix_with(env);
}

/// senpi `writeStderrLine`: one line on fd 2; an unavailable fd 2 leaves nothing more to do. Prefixed through the
/// per-process line state.
pub fn write_stderr_line(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ =
        write!(stderr, "{}", prefix_host_log(&format!("{text}\n"))).and_then(|()| stderr.flush());
}

/// senpi `supervisorLog`.
pub fn supervisor_log(message: &str) {
    write_stderr_line(&format!("senpi rpc host supervisor: {message}"));
}

/// The line `writeHostReady` prints once startup publication completed.
pub fn host_ready_line(socket: &str, cold_start: &str, idle_exit_ms: f64) -> String {
    let idle = if cold_start == "persistent" {
        "never".to_owned()
    } else {
        format_ms(idle_exit_ms)
    };
    format!("senpi rpc host ready on unix://{socket} (coldStart={cold_start}, idleExitMs={idle})")
}

/// senpi `writeHostReady`.
pub fn write_host_ready(socket: &str, cold_start: &str, idle_exit_ms: f64) {
    write_stderr_line(&host_ready_line(socket, cold_start, idle_exit_ms));
}

/// The records an unknown-identity diagnostic names (senpi `logUnknownHostIdentity`'s `record`).
pub const UNKNOWN_IDENTITY_RECORDS: [&str; 3] =
    ["legacy_host.pid", "host.pid", "session-path-claim"];

/// Identity refusal loops share one process-local diagnostic budget, not a persisted latch: `true` the first time a
/// record and pid are seen in this process.
fn first_unknown_host_identity(record: &str, pid: u32) -> bool {
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    LOGGED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(format!("{record}:{pid}"))
}

/// senpi `logUnknownHostIdentity`: one `{"event":"legacy_host_identity_unknown"}` line per record and pid per process.
pub fn log_unknown_host_identity(record: &str, pid: u32) {
    if first_unknown_host_identity(record, pid) {
        write_stderr_line(
            &serde_json::json!({"event": "legacy_host_identity_unknown", "record": record, "pid": pid})
                .to_string(),
        );
    }
}

/// senpi `errorMessage`: an error's message, or the value's string form.
pub fn error_message(cause: &dyn std::fmt::Display) -> String {
    cause.to_string()
}

/// JavaScript's `String(number)` for the values a policy carries (integers print without a fraction).
fn format_ms(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0. { "Infinity" } else { "-Infinity" }.into();
    }
    if value.fract() == 0. && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_line_names_the_policy_and_never_for_persistent_hosts() {
        assert_eq!(
            host_ready_line("/tmp/rpc.sock", "on-demand", 900_000.),
            "senpi rpc host ready on unix:///tmp/rpc.sock (coldStart=on-demand, idleExitMs=900000)"
        );
        assert_eq!(
            host_ready_line("/tmp/rpc.sock", "persistent", 900_000.),
            "senpi rpc host ready on unix:///tmp/rpc.sock (coldStart=persistent, idleExitMs=never)"
        );
    }

    /// senpi issue-2951: repeated unknown-identity checks log once per record and pid in one process.
    #[test]
    fn an_unknown_identity_is_logged_once_per_record_and_pid() {
        let pid = u32::MAX - 7;
        for record in UNKNOWN_IDENTITY_RECORDS {
            assert!(first_unknown_host_identity(record, pid));
            assert!(!first_unknown_host_identity(record, pid));
        }
        assert!(first_unknown_host_identity("host.pid", pid - 1));
    }

    #[test]
    fn error_message_is_the_display_form() {
        assert_eq!(error_message(&std::io::Error::other("boom")), "boom");
    }

    #[test]
    fn host_log_prefix_format() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.678Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            host_log_prefix_at("1234567890abcdef", 42, now),
            "2026-01-02T03:04:05.678Z gen=12345678 pid=42 "
        );
    }

    #[test]
    fn prefix_lines_prefixes_each_line_and_carries_state() {
        let mut state = LineState {
            at_line_start: true,
        };
        let prefix = || "P ".to_owned();
        let out = prefix_lines("a\nb", prefix, &mut state);
        assert_eq!(out, "P a\nP b");
        assert!(!state.at_line_start);
        // next call carries the mid-line state
        let out2 = prefix_lines("c\n", prefix, &mut state);
        assert_eq!(out2, "c\n");
        assert!(state.at_line_start);
    }

    #[test]
    fn prefix_lines_empty_text() {
        let mut state = LineState {
            at_line_start: true,
        };
        let prefix = || "P ".to_owned();
        assert_eq!(prefix_lines("", prefix, &mut state), "");
        assert!(state.at_line_start);
    }

    #[test]
    fn prefix_host_log_without_an_installed_generation_returns_the_line_unchanged() {
        let _guard = ProcessPrefixGuard::reset();
        let text = "hello\n";
        // No generation installed (bare/stdio host): the line is returned exactly as written.
        assert_eq!(prefix_host_log(text), text);
        let state = PROCESS_LOG.lock().unwrap_or_else(|e| e.into_inner());
        assert!(state.line.at_line_start);
    }

    /// senpi#8515 (upstream 27f35bb51f): once the supervisor names its generation, every complete line written
    /// through fd 2 starts with `<ISO-8601 UTC> gen=<id[:8]> pid=<pid> ` and keeps its body. Two lines in one write
    /// are each prefixed; carrying a mid-line write across calls is covered by
    /// `prefix_lines_prefixes_each_line_and_carries_state`.
    #[test]
    fn installed_supervisor_prefix_names_time_generation_and_pid_on_every_line() {
        let _guard = ProcessPrefixGuard::reset();
        // Mirrors run_host_supervisor's install_host_log_prefix(&instance_id, process::id()).
        install_host_log_prefix("1234567890abcdef", 4242);

        // The upstream probe extension splits its writes mid-line: one write ends after "first " with no newline,
        // the next completes that line and emits the second. The prefix is written once per complete line, never
        // at the chunk boundary; the carried line state lives in the process-global log (senpi#8515).
        let mut out = String::new();
        out.push_str(&prefix_host_log("8515 probe first "));
        out.push_str(&prefix_host_log("line\n8515 probe second line\n"));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "expected two prefixed lines: {out:?}");

        let first = parse_prefixed_line(lines[0]);
        assert_eq!(first.body, "8515 probe first line");
        assert_eq!(first.generation, "12345678");
        assert_eq!(first.pid, 4242);
        assert!(first.timestamp.ends_with('Z'));
        chrono::DateTime::parse_from_rfc3339(first.timestamp).expect("prefix timestamp is rfc3339");

        let second = parse_prefixed_line(lines[1]);
        assert_eq!(second.body, "8515 probe second line");
        assert_eq!(second.generation, "12345678");
        assert_eq!(second.pid, 4242);
        assert!(second.timestamp.ends_with('Z'));
        chrono::DateTime::parse_from_rfc3339(second.timestamp)
            .expect("prefix timestamp is rfc3339");

        // The generation/pid prefix appears once per line, not once per write.
        assert_eq!(out.matches("gen=12345678 pid=4242").count(), 2);
    }

    /// senpi#8515 / 90f816268a: the import-time bootstrap and the supervised host child install the prefix only
    /// when the supervisor handed over both the instance id and the daemon directory; the installed prefix then
    /// names this writing process's own pid.
    #[test]
    fn supervised_child_env_installs_the_prefix_with_generation_and_daemon_dir() {
        let _guard = ProcessPrefixGuard::reset();
        let mut env = std::collections::HashMap::new();
        env.insert(
            crate::protocol_identity::HOST_INSTANCE_ID_ENV.to_owned(),
            "abcdef1234567890".to_owned(),
        );
        env.insert(
            crate::protocol_identity::HOST_DAEMON_DIR_ENV.to_owned(),
            "/tmp/rpc-host-daemon/endpoint".to_owned(),
        );

        // Mirrors internal_bootstrap's / multi_session_host's install_supervised_host_log_prefix().
        install_supervised_host_log_prefix_with(&env);

        let out = prefix_host_log("bootstrap ready\n");
        let line = out.lines().next().expect("one prefixed line");
        let parsed = parse_prefixed_line(line);
        assert_eq!(parsed.body, "bootstrap ready");
        assert_eq!(parsed.generation, "abcdef12");
        assert_eq!(parsed.pid, std::process::id());
        assert!(parsed.timestamp.ends_with('Z'));
    }

    /// senpi#8515 / 90f816268a: a bare or stdio host (no daemon directory), a missing or blank instance id, or no
    /// supervised environment at all installs nothing, so its lines stay unprefixed.
    #[test]
    fn supervised_child_env_without_both_hands_installs_no_prefix() {
        let _guard = ProcessPrefixGuard::reset();
        let instance_env = crate::protocol_identity::HOST_INSTANCE_ID_ENV;
        let daemon_env = crate::protocol_identity::HOST_DAEMON_DIR_ENV;

        let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("no supervised environment", vec![]),
            (
                "instance id without daemon dir (bare/stdio host)",
                vec![(instance_env, "abcdef1234567890")],
            ),
            (
                "daemon dir without instance id",
                vec![(daemon_env, "/tmp/rpc-host-daemon/endpoint")],
            ),
            (
                "blank instance id",
                vec![
                    (instance_env, "   "),
                    (daemon_env, "/tmp/rpc-host-daemon/endpoint"),
                ],
            ),
            (
                "empty instance id",
                vec![
                    (instance_env, ""),
                    (daemon_env, "/tmp/rpc-host-daemon/endpoint"),
                ],
            ),
            (
                "empty daemon dir",
                vec![(instance_env, "abcdef1234567890"), (daemon_env, "")],
            ),
            (
                "blank daemon dir",
                vec![(instance_env, "abcdef1234567890"), (daemon_env, "   ")],
            ),
        ];

        for (name, pairs) in cases {
            let mut env = std::collections::HashMap::new();
            for (key, value) in pairs {
                env.insert(key.to_owned(), value.to_owned());
            }
            install_supervised_host_log_prefix_with(&env);
            assert_eq!(
                prefix_host_log("bare line\n"),
                "bare line\n",
                "case {name:?} must leave the log unprefixed"
            );
        }
    }

    /// senpi 90f816268a: a diagnostic outranks its decoration. If building the prefix panics (a failing clock),
    /// the line is still returned bare instead of being dropped. The injected panic is caught inside
    /// `prefix_host_log`; the process-global prefix is restored by the guard on drop.
    #[test]
    fn a_line_whose_prefix_cannot_be_built_is_still_written_bare() {
        let guard = ProcessPrefixGuard::reset();
        let failing: std::sync::Arc<dyn Fn() -> String + Send + Sync> =
            std::sync::Arc::new(|| -> String {
                panic!("simulated prefix clock failure");
            });
        guard.set_prefix(Some(failing));

        assert_eq!(
            prefix_host_log("still written bare\n"),
            "still written bare\n"
        );
        assert_eq!(prefix_host_log("partial fragment"), "partial fragment");
        // Guard drop restores prefix=None and the line state; a poisoned lock is recovered on the next lock.
    }

    /// The installed prefix is process-global; serialize the tests that reset, install or inject it and always
    /// restore the uninstalled state on drop, so a panicking assertion cannot leak a prefix into a parallel test.
    static PROCESS_PREFIX_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ProcessPrefixGuard {
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    impl ProcessPrefixGuard {
        /// Takes the serial lock and resets the global prefix to uninstalled with line state at line start.
        fn reset() -> Self {
            let serial = PROCESS_PREFIX_SERIAL
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            {
                let mut state = PROCESS_LOG.lock().unwrap_or_else(|e| e.into_inner());
                state.prefix = None;
                state.line = LineState::at_line_start();
            }
            Self { _serial: serial }
        }

        /// Replaces the installed prefix closure (white-box injection for the cannot-build-a-prefix case).
        fn set_prefix(&self, prefix: Option<std::sync::Arc<dyn Fn() -> String + Send + Sync>>) {
            let mut state = PROCESS_LOG.lock().unwrap_or_else(|e| e.into_inner());
            state.prefix = prefix;
            state.line = LineState::at_line_start();
        }
    }

    impl Drop for ProcessPrefixGuard {
        fn drop(&mut self) {
            // Recover even if a caught panic poisoned the mutex, and always restore the uninstalled state.
            let mut state = PROCESS_LOG.lock().unwrap_or_else(|e| e.into_inner());
            state.prefix = None;
            state.line = LineState::at_line_start();
        }
    }

    /// The structured fields of one prefixed log line: `<timestamp> gen=<gen> pid=<pid> <body>`.
    struct PrefixedLine<'a> {
        timestamp: &'a str,
        generation: &'a str,
        pid: u32,
        body: &'a str,
    }

    /// Parses the fork's `hostLogPrefix` format out of a complete line.
    fn parse_prefixed_line(line: &str) -> PrefixedLine<'_> {
        let mut parts = line.splitn(4, ' ');
        let timestamp = parts.next().expect("timestamp token");
        let gen_field = parts.next().expect("gen= token");
        let pid_field = parts.next().expect("pid= token");
        let body = parts.next().unwrap_or("");
        let generation = gen_field.strip_prefix("gen=").expect("gen= prefix");
        let pid: u32 = pid_field
            .strip_prefix("pid=")
            .expect("pid= prefix")
            .parse()
            .expect("pid is a number");
        PrefixedLine {
            timestamp,
            generation,
            pid,
            body,
        }
    }
}
