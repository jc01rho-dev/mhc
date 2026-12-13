use serde_json::{Value, json};

pub const BASH_DEFAULT_TIMEOUT_SECONDS: u64 = 1800;
pub const BASH_MAX_TIMEOUT_SECONDS: u64 = 1800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BashTimeoutDefaults {
    pub default_seconds: u64,
    pub max_seconds: u64,
}

fn positive_int(value: Option<&str>) -> Option<u64> {
    let value = value?
        .trim_start()
        .strip_prefix('+')
        .unwrap_or(value?.trim_start());
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok().filter(|number| *number > 0)
}

pub fn resolve_bash_timeout_defaults(
    default: Option<&str>,
    maximum: Option<&str>,
) -> BashTimeoutDefaults {
    let default_seconds = positive_int(default).unwrap_or(BASH_DEFAULT_TIMEOUT_SECONDS);
    let max_seconds = positive_int(maximum)
        .unwrap_or(BASH_MAX_TIMEOUT_SECONDS)
        .max(default_seconds);
    BashTimeoutDefaults {
        default_seconds,
        max_seconds,
    }
}

pub fn apply_bash_timeout(input: &Value, defaults: BashTimeoutDefaults) -> Value {
    if !input.is_object() {
        return input.clone();
    }
    let mut result = input.clone();
    if input.get("timeout").is_none()
        || input
            .get("timeout")
            .and_then(Value::as_f64)
            .is_some_and(|value| value <= 0.0)
    {
        result["timeout"] = json!(defaults.default_seconds);
    }
    result
}

/// `eval_only` is true when the session withholds `bash` and only exposes it as `tool.bash(...)`
/// inside an eval cell. The policy then names the callable form, never the bare tool that a
/// model would try to invoke directly.
/// Which bash the session carries decides whether the timeout policy is attached and whether a
/// foreground window is described (senpi#5345): no `bash` tool at all keeps the policy off, a host
/// that exposes only the handler surface (no tool list) keeps it, and core bash has no foreground
/// window to describe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BashToolKind {
    /// The tool list was read and no `bash` tool is registered.
    Missing,
    /// No tool list is exposed (handler-only host): keep the policy as the terminal section does.
    Unknown,
    /// The core bash tool (no foreground window).
    Core,
    /// Any other bash (the terminal/eval form, with a foreground window).
    Other { foreground_window_seconds: f64 },
}

/// Resolves the policy the session's bash affords: `None` attaches no policy.
pub fn bash_timeout_policy(
    kind: BashToolKind,
    defaults: BashTimeoutDefaults,
    eval_only: bool,
) -> Option<String> {
    match kind {
        BashToolKind::Missing => None,
        BashToolKind::Unknown => Some(build_bash_timeout_prompt(defaults, Some(60.), eval_only)),
        BashToolKind::Core => Some(build_bash_timeout_prompt(defaults, None, eval_only)),
        BashToolKind::Other {
            foreground_window_seconds,
        } => Some(build_bash_timeout_prompt(
            defaults,
            Some(foreground_window_seconds),
            eval_only,
        )),
    }
}

/// The one-line deadline note for a trimmed sections view on core bash: core bash has no foreground
/// window, so the applied deadline is the fact the model needs (senpi#5345).
pub fn core_bash_deadline_note(defaults: BashTimeoutDefaults) -> String {
    format!(
        "\nBash commands without an explicit timeout are killed after {}s.",
        defaults.default_seconds
    )
}

pub fn build_bash_timeout_prompt(
    defaults: BashTimeoutDefaults,
    foreground_window_seconds: Option<f64>,
    eval_only: bool,
) -> String {
    let minutes = |seconds: u64| {
        if seconds.is_multiple_of(60) {
            format!("{} min", seconds / 60)
        } else {
            format!("{seconds}s")
        }
    };
    let detach = foreground_window_seconds.map_or_else(String::new, |seconds| format!("\n- Foreground blocking stops at the ~{seconds}s window. A command still running then auto-detaches alive to a background session with a `bash_id` and keeps running until it exits or hits the kill deadline; the session tools in the terminal section steer or stop it."));
    let callable = if eval_only {
        "The `bash` tool runs ONLY inside eval cells as `tool.bash({ command: \"...\" })`; there is no top-level `bash` tool to call. Its `timeout` parameter is"
    } else {
        "The `bash` tool's `timeout` parameter is"
    };
    format!(
        "\n## Bash Tool Timeout Policy\n\n{callable} the process kill deadline, not how long you wait for output: the command is killed when it reaches the deadline.\n\n- Default timeout: {}s ({}). Applied automatically when you do not set `timeout`.\n- Recommended maximum timeout: {}s ({}). Explicit `timeout` values are preserved because different hosts may use different timeout units.{detach}",
        defaults.default_seconds,
        minutes(defaults.default_seconds),
        defaults.max_seconds,
        minutes(defaults.max_seconds)
    )
}
