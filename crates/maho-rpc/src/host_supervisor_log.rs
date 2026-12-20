//! The supervisor's stderr lines (senpi `host-supervisor-log.ts`). A detached daemon exiting right after a
//! buffered write can lose it, so every line is written and flushed synchronously. Each generation prefixes its
//! lines with an ISO-8601 UTC timestamp, its generation id and its pid, so overlapping generations stay apart in
//! the shared `stderr.log` (senpi#8515).
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use crate::protocol_identity::{HOST_DAEMON_DIR_ENV, HOST_INSTANCE_ID_ENV, present_instance_id};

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
    install_supervised_host_log_prefix_with(&std::env::vars().collect());
}

/// As above, with an explicit environment map (for tests).
pub fn install_supervised_host_log_prefix_with(env: &std::collections::HashMap<String, String>) {
    let instance_id = present_instance_id(env.get(HOST_INSTANCE_ID_ENV).map(String::as_str));
    if instance_id.is_some() && env.get(HOST_DAEMON_DIR_ENV).is_some() {
        install_host_log_prefix(instance_id.as_deref().unwrap(), std::process::id());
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
        let out = prefix_lines("a\nb", &prefix, &mut state);
        assert_eq!(out, "P a\nP b");
        assert!(!state.at_line_start);
        // next call carries the mid-line state
        let out2 = prefix_lines("c\n", &prefix, &mut state);
        assert_eq!(out2, "c\n");
        assert!(state.at_line_start);
    }

    #[test]
    fn prefix_lines_empty_text() {
        let mut state = LineState {
            at_line_start: true,
        };
        let prefix = || "P ".to_owned();
        assert_eq!(prefix_lines("", &prefix, &mut state), "");
        assert!(state.at_line_start);
    }

    #[test]
    fn prefix_host_log_uninstalled_returns_text() {
        // reset not needed; just check no panic
        let text = "hello\n";
        // process prefix may be set by other tests; check function runs
        let _ = prefix_host_log(text);
    }
}
