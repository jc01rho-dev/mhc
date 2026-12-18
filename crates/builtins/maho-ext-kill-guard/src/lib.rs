//! Port of `packages/coding-agent/src/core/extensions/builtin/kill-guard/index.ts` (senpi#5349).

use maho_core::kill_guard::{
    ActivateKillGuardRuntimeOptions, KillGuardHolder, KillGuardRule, KillGuardSetting,
    KillGuardShell, KillGuardVantage, KillGuardVerdict, activate_kill_guard_runtime,
    host_kill_guard_context, judge_command, kill_guard_protected_pids, read_kill_guard_setting,
    refuse, release_kill_guard_runtime,
};
use maho_ext_api::{
    EventKind, EventResult, Extension, ExtensionApi, ExtensionEvent, ExtensionFailure, JsonValue,
    NotificationType, ToolCallEventResult, ToolContext,
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

fn is_submit_key(key: &str) -> bool {
    matches!(key.trim().to_ascii_lowercase().as_str(), "enter" | "return")
}

fn is_backspace(ch: char) -> bool {
    ch == '\x08' || ch == '\x7f'
}

fn is_line_break(ch: char) -> bool {
    ch == '\r' || ch == '\n'
}

fn is_control(ch: char) -> bool {
    let code = ch as u32;
    code < 0x20 || (0x7f..=0x9f).contains(&code)
}

/// A locale name whose codeset is UTF-8: `UTF-8`, `C.UTF-8`, `en_US.utf8`, `de_DE.UTF-8@euro`.
fn is_utf8_locale(locale: &str) -> bool {
    fn utf8_at(rest: &str) -> bool {
        rest.strip_prefix("utf-8")
            .or_else(|| rest.strip_prefix("utf8"))
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('@'))
    }
    let lower = locale.to_ascii_lowercase();
    utf8_at(&lower)
        || lower
            .match_indices('.')
            .any(|(dot, _)| utf8_at(&lower[dot + 1..]))
}

/// The terminal's locale when it is not UTF-8: the first of `LC_ALL`, `LC_CTYPE` and `LANG` that is
/// set (`""` for none, the C locale), or `None` for a UTF-8 locale. `env` is the environment the PTY
/// shell starts with: the process's own, overlaid by the session's caller env.
///
/// This is the verdict by the locale's NAME, as upstream decides it (senpi#5373, senpi#8117). A UTF-8 name that the
/// host does not provide makes the shell fall back to the C locale, which only [`host_charmap`] can see.
fn non_utf8_locale(env: &BTreeMap<String, String>) -> Option<String> {
    let locale = named_locale(env);
    (!is_utf8_locale(locale)).then(|| locale.to_owned())
}

/// The locale the shell is asked for: the first of `LC_ALL`, `LC_CTYPE` and `LANG` that is set, `""` for none.
fn named_locale(env: &BTreeMap<String, String>) -> &str {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|key| env.get(*key))
        .find(|value| !value.is_empty())
        .map_or("", String::as_str)
}

/// Whether a `locale charmap` answer names UTF-8 (`UTF-8`, or `utf8` on some libcs).
fn is_utf8_charmap(charmap: &str) -> bool {
    matches!(
        charmap.trim().to_ascii_lowercase().as_str(),
        "utf-8" | "utf8"
    )
}

/// The character map the PTY shell really gets for `env`, from `locale charmap` run with the same `LC_ALL`,
/// `LC_CTYPE` and `LANG`: a UTF-8 locale that is named but not installed answers the C locale's map here, which
/// the locale's name cannot show. Asked once per distinct triple. `None` when it cannot be asked (no `locale`
/// program, or it failed): the caller then cannot tell what the shell runs and refuses.
#[cfg(unix)]
fn host_charmap(env: &BTreeMap<String, String>) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    const NAMES: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];
    static ASKED: OnceLock<Mutex<HashMap<[String; 3], Option<String>>>> = OnceLock::new();
    let key = NAMES.map(|name| env.get(name).cloned().unwrap_or_default());
    let asked = ASKED.get_or_init(Default::default);
    if let Some(known) = asked
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
    {
        return known.clone();
    }
    let mut command = std::process::Command::new("locale");
    command.arg("charmap");
    for (name, value) in NAMES.iter().zip(&key) {
        if value.is_empty() {
            command.env_remove(name);
        } else {
            command.env(name, value);
        }
    }
    let charmap = command
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    // Only an answer is remembered: a failure to ask may be transient and must not decide every later call.
    if charmap.is_some() {
        asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, charmap.clone());
    }
    charmap
}

/// Windows has no `locale` program and no readline meta keys to guard against: the name's verdict stands.
#[cfg(not(unix))]
fn host_charmap(_env: &BTreeMap<String, String>) -> Option<String> {
    Some("UTF-8".to_owned())
}

/// Refuses a `bash_input` call whose text or keys hold a character >= U+0080 under a locale that is
/// not UTF-8 (senpi#5373, senpi#8117). Every byte of such a character is >= 0x80, and a line editor
/// there may read each one as a meta key (readline's `convert-meta`: `KILL -9 -1` followed by
/// M-b M-b M-l runs `kill -9 -1`) or insert it literally, depending on its version and
/// configuration. The line the shell runs cannot be known before it is written, so the guard fails
/// closed instead of judging the text as typed. `keys` is checked too: a single-character key is
/// written verbatim, and every named key is ASCII, so a non-ASCII key is always such a character.
/// The PTY shell's environment is `process_env` (only read for non-ASCII input) overlaid by the
/// session's caller env `session_env`, as the terminal's bash tool builds it.
///
/// This judges the locale by its name alone; [`meta_byte_refusal_on_host`] also asks the host which character
/// map a UTF-8 name really gives the shell.
pub fn meta_byte_refusal(
    input: &JsonValue,
    process_env: impl FnOnce() -> BTreeMap<String, String>,
    session_env: Option<BTreeMap<String, String>>,
) -> Option<ToolCallEventResult> {
    meta_byte_refusal_with(input, process_env, session_env, |_| {
        Some("UTF-8".to_owned())
    })
}

/// [`meta_byte_refusal`] for a UTF-8 locale name the host may not provide: a name that passes is confirmed with
/// [`host_charmap`], and one the shell would run as the C locale is refused like any other non-UTF-8 locale. When
/// the host cannot be asked, the guard cannot tell what the shell runs and fails closed, as it does for any
/// non-UTF-8 locale.
pub fn meta_byte_refusal_on_host(
    input: &JsonValue,
    process_env: impl FnOnce() -> BTreeMap<String, String>,
    session_env: Option<BTreeMap<String, String>>,
) -> Option<ToolCallEventResult> {
    meta_byte_refusal_with(input, process_env, session_env, host_charmap)
}

/// The verdict behind both, with the host's answer for `env` injected as `charmap` (asked only for non-ASCII input
/// under a UTF-8 name): `None` means it could not be read, which refuses.
pub fn meta_byte_refusal_with(
    input: &JsonValue,
    process_env: impl FnOnce() -> BTreeMap<String, String>,
    session_env: Option<BTreeMap<String, String>>,
    charmap: impl FnOnce(&BTreeMap<String, String>) -> Option<String>,
) -> Option<ToolCallEventResult> {
    let text = input.get("input").and_then(JsonValue::as_str).unwrap_or("");
    let keys = input
        .get("keys")
        .and_then(JsonValue::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(JsonValue::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let non_ascii = std::iter::once(text)
        .chain(keys)
        .any(|part| !part.is_ascii());
    if !non_ascii {
        return None;
    }
    let mut terminal_env = process_env();
    terminal_env.extend(session_env.unwrap_or_default());
    let locale = match non_utf8_locale(&terminal_env) {
        Some(locale) => locale,
        None => match charmap(&terminal_env) {
            Some(actual) if is_utf8_charmap(&actual) => return None,
            Some(actual) => format!(
                "{}, which this host does not provide, so the shell runs {actual}",
                named_locale(&terminal_env)
            ),
            None => format!(
                "{}, whose character map could not be read from this host",
                named_locale(&terminal_env)
            ),
        },
    };
    let shown = if locale.is_empty() {
        "unset"
    } else {
        locale.as_str()
    };
    let verdict = refuse(
        KillGuardRule::R5,
        &format!(
            "bash_input text or keys hold a non-ASCII character and the terminal's locale ({shown}) is not UTF-8, so the line editor may read its bytes as meta keys and the line it runs is not known"
        ),
        Some(
            "Type the text as ASCII (bash's $'\\xNN' writes any byte), run the command with the bash tool, or start under a UTF-8 locale.",
        ),
    );
    match verdict {
        KillGuardVerdict::Refuse { message, .. } => Some(ToolCallEventResult {
            block: Some(true),
            reason: Some(message),
            terminate: None,
        }),
        KillGuardVerdict::Allow | KillGuardVerdict::Defer { .. } => None,
    }
}

/// The command text of a `bash` or `monitor` call, or `None` for any other tool.
pub fn command_of<'a>(tool_name: &str, input: &'a JsonValue) -> Option<&'a str> {
    if tool_name != "bash" && tool_name != "monitor" {
        return None;
    }
    input.get("command").and_then(JsonValue::as_str)
}

/// The lines a `bash_input` call submits when it is plain typing: printable text and backspace,
/// Enter from `submit`, a line break in the text or an `enter` key, and no other named key.
pub fn plain_submitted_lines(input: &JsonValue) -> Option<Vec<String>> {
    let keys_count = match input.get("keys").and_then(JsonValue::as_array) {
        Some(keys) => {
            if !keys
                .iter()
                .all(|key| key.as_str().is_some_and(is_submit_key))
            {
                return None;
            }
            keys.len()
        }
        None => 0,
    };
    let text = input.get("input").and_then(JsonValue::as_str).unwrap_or("");
    let submit = input
        .get("submit")
        .and_then(JsonValue::as_bool)
        .unwrap_or(!text.is_empty());

    let mut combined = String::with_capacity(text.len() + usize::from(submit) + keys_count);
    combined.push_str(text);
    if submit {
        combined.push('\r');
    }
    for _ in 0..keys_count {
        combined.push('\r');
    }

    let mut lines = Vec::new();
    let mut line = String::new();
    for ch in combined.chars() {
        if is_line_break(ch) {
            lines.push(std::mem::take(&mut line));
        } else if is_backspace(ch) {
            line.pop();
        } else if is_control(ch) {
            return None;
        } else {
            line.push(ch);
        }
    }
    Some(lines)
}

fn refusal(command: &str) -> Option<ToolCallEventResult> {
    // The PTY bash tool, the core bash tool and monitors start the command in a fresh session and process group.
    let verdict = judge_command(
        command,
        &host_kill_guard_context(KillGuardVantage::FreshSession, KillGuardShell::Bash),
    );
    match verdict {
        KillGuardVerdict::Refuse { message, .. } => Some(ToolCallEventResult {
            block: Some(true),
            reason: Some(message),
            terminate: None,
        }),
        KillGuardVerdict::Allow | KillGuardVerdict::Defer { .. } => None,
    }
}

struct State {
    enabled: bool,
    holder: KillGuardHolder,
}

impl State {
    fn new() -> Self {
        Self {
            enabled: true,
            holder: KillGuardHolder::new(),
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        release_kill_guard_runtime(self.holder);
    }
}

/// Refuses an agent shell command that would signal every process, a protected process (pid 1,
/// the agent, its ancestors, the user's service manager) or a process group holding one (senpi#5349).
#[derive(Default)]
pub struct KillGuardExtension;

impl Extension for KillGuardExtension {
    fn register(&self, api: &mut ExtensionApi) {
        let state = Arc::new(Mutex::new(State::new()));

        let start_state = Arc::clone(&state);
        api.on(
            EventKind::SessionStart,
            Arc::new(move |_, ctx| {
                let state = Arc::clone(&start_state);
                let cwd = ctx.cwd.clone();
                let agent_dir = ctx.agent_dir.clone();
                let ui = Arc::clone(&ctx.ui);
                Box::pin(async move {
                    let enabled =
                        read_kill_guard_setting(&cwd, Some(&agent_dir)) == KillGuardSetting::On;
                    let holder = {
                        let mut guard = state
                            .lock()
                            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
                        guard.enabled = enabled;
                        guard.holder
                    };
                    if !enabled {
                        // Only this session's hold: another session in the process keeps its own until it reads the setting.
                        release_kill_guard_runtime(holder);
                        // The runtime shims are process-wide: while another session of this process
                        // still holds them, this session's agent shells keep them too, and only the
                        // static tool-call judge is off. Say which one the user got.
                        let message = if maho_core::kill_guard::active_kill_guard_runtime().is_some() {
                            "kill guard off for this session's tool calls; its agent shells keep the runtime guard while another session of this process holds it (\"terminal.killGuard\": \"off\")"
                        } else {
                            "kill guard off: agent commands may signal any process (\"terminal.killGuard\": \"off\")"
                        };
                        ui.notify(message, NotificationType::Warning);
                        return Ok(EventResult::None);
                    }
                    if let Err(error) = activate_kill_guard_runtime(ActivateKillGuardRuntimeOptions {
                        holder,
                        agent_dir: &agent_dir,
                        protected_pids: kill_guard_protected_pids,
                        platform: None,
                    }) {
                        ui.notify(
                            &format!(
                                "[senpi:kill-guard] the runtime shims could not be installed ({error}); signals whose targets are only known when a command runs are not judged"
                            ),
                            NotificationType::Warning,
                        );
                    }
                    Ok(EventResult::None)
                })
            }),
        );

        let shutdown_state = Arc::clone(&state);
        api.on(
            EventKind::SessionShutdown,
            Arc::new(move |_, _| {
                let state = Arc::clone(&shutdown_state);
                Box::pin(async move {
                    let holder = state
                        .lock()
                        .map_err(|error| ExtensionFailure::new(error.to_string()))?
                        .holder;
                    release_kill_guard_runtime(holder);
                    Ok(EventResult::None)
                })
            }),
        );

        let tool_state = Arc::clone(&state);
        api.on(
            EventKind::ToolCall,
            Arc::new(move |event, ctx| {
                let state = Arc::clone(&tool_state);
                // What the call is judged on, or `None` when it is not judged. Everything that needs
                // the event, the session and the shared state is read here, before the future moves
                // them.
                enum Pending {
                    /// A refusal already decided before any process table is read.
                    Refused(ToolCallEventResult),
                    Command(String),
                }
                let pending = (|| -> Result<Option<Pending>, ExtensionFailure> {
                    let enabled = state
                        .lock()
                        .map_err(|error| ExtensionFailure::new(error.to_string()))?
                        .enabled;
                    if !enabled {
                        return Ok(None);
                    }
                    let ExtensionEvent::ToolCall(call) = event else {
                        return Ok(None);
                    };
                    if call.tool_name == "bash_input" {
                        // Each submitted line runs, each line break a command separator; a refused call writes nothing.
                        let meta_bytes = meta_byte_refusal_on_host(
                            &call.input,
                            maho_ext_api::process_env::vars,
                            ctx.session_env(),
                        );
                        if let Some(refused) = meta_bytes {
                            return Ok(Some(Pending::Refused(refused)));
                        }
                        let Some(lines) = plain_submitted_lines(&call.input) else {
                            return Ok(None);
                        };
                        if lines.is_empty() {
                            return Ok(None);
                        }
                        return Ok(Some(Pending::Command(lines.join("\n"))));
                    }
                    Ok(command_of(&call.tool_name, &call.input)
                        .map(|command| Pending::Command(command.to_owned())))
                })();
                Box::pin(async move {
                    let command = match pending? {
                        None => return Ok(EventResult::None),
                        Some(Pending::Refused(refused)) => {
                            return Ok(EventResult::ToolCall(refused));
                        }
                        Some(Pending::Command(command)) => command,
                    };
                    // PERF-DIVERGENCE(crates/builtins/maho-ext-kill-guard/src/lib.rs): upstream judges
                    // the command inline on the runtime thread; the judgement (a /proc scan or
                    // `ps -A`, plus `pgrep` runs with a deadline each) runs on tokio's blocking pool
                    // and is awaited, so the single runtime thread keeps drawing the TUI. The verdict
                    // still comes from a fresh read of the table.
                    let refused = if maho_core::kill_guard::command_may_name_kill(&command) {
                        match tokio::task::spawn_blocking(move || refusal(&command)).await {
                            Ok(refused) => refused,
                            Err(error) if error.is_panic() => {
                                std::panic::resume_unwind(error.into_panic())
                            }
                            Err(error) => return Err(ExtensionFailure::new(error.to_string())),
                        }
                    } else {
                        // `judge_command` allows a command without "kill" before it reads anything.
                        refusal(&command)
                    };
                    Ok(refused.map_or(EventResult::None, EventResult::ToolCall))
                })
            }),
        );
    }
}
