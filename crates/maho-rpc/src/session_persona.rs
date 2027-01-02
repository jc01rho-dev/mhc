//! A session's own persona (`open_session.persona`, senpi `core/session-persona.ts`, senpi#7570): the instructions
//! appended to its system prompt and the tool policy it runs under, as `--append-system-prompt`, `--tools` /
//! `--no-tools` and `--exclude-tools` give one to a process. It only ever narrows what the host allows, and it is held
//! on the session's launch profile, so it follows the session through a worker, a replacement and a successor's
//! reopen.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The persona an open names; `tools: Some([])` means no tools at all.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPersona {
    /// Literal text appended to the system prompt; never read as a file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    /// The only tools the session may have; an empty list means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Tools the session never has, whatever else allows them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_tools: Option<Vec<String>>,
    /// The session's policy (senpi#7944, `session-grants.ts`): absent, unrestricted; present, only these
    /// grants hold (`[]` grants nothing). Its extensions read it as `ctx.session.grants`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<Vec<String>>,
}

/// The bytes one argv entry holds on POSIX with headroom: what a per-process child could have been given.
const MAX_SESSION_PERSONA_PROMPT_BYTES: usize = 100_000;
const MAX_SESSION_PERSONA_TOOLS: usize = 256;
const MAX_TOOL_NAME_LENGTH: usize = 128;

/// HOST capability: this host honors `open_session.persona`.
pub const SESSION_PERSONA_CAPABILITY: &str = "session_persona";
/// HOST capability: this host honors `open_session.persona.grants` (senpi#7944), a per-session policy: present, only
/// the listed grants hold. The engine enforces `context.files`, `skills`, `prompt_templates` and `extensions.prompt`
/// (without it only `policy_safe` handlers change the prompt) and hands every grant verbatim to the session's
/// extensions. A host without it may ignore the field and give the session everything, so a caller that needs a policy
/// fails closed without it.
pub const SESSION_GRANTS_CAPABILITY: &str = "session_grants";
/// HOST capability: a session opened with no tools has its RPC `bash` refused with `tools_disabled` (senpi#7580).
pub const SESSION_TOOLS_NONE_ENFORCED_CAPABILITY: &str = "session_tools_none_enforced";
/// The typed refusal of an RPC command that would run a process for a session opened with no tools.
pub const RPC_ERROR_TOOLS_DISABLED: &str = "tools_disabled";

/// Detail for an `open_session.persona` the host refuses, or `None` when it is absent or well formed. A malformed
/// persona is refused rather than ignored, so a caller that asked for a tool policy never runs without one.
pub fn session_persona_error(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let shape = || {
        "persona must be { appendSystemPrompt?: string, tools?: string[], excludeTools?: string[], grants?: string[] }."
            .to_owned()
    };
    let Some(record) = value.as_object() else {
        return Some(shape());
    };
    if record.keys().any(|key| {
        !matches!(
            key.as_str(),
            "appendSystemPrompt" | "tools" | "excludeTools" | "grants"
        )
    }) {
        return Some(shape());
    }
    if let Some(prompt) = record.get("appendSystemPrompt") {
        let Some(prompt) = prompt.as_str().filter(|prompt| !prompt.is_empty()) else {
            return Some(shape());
        };
        if prompt.len() > MAX_SESSION_PERSONA_PROMPT_BYTES {
            return Some(format!(
                "persona.appendSystemPrompt allows at most {MAX_SESSION_PERSONA_PROMPT_BYTES} UTF-8 bytes."
            ));
        }
    }
    if let Some(error) = maho_core::session_grants::session_grants_error(record.get("grants")) {
        return Some(error);
    }
    for key in ["tools", "excludeTools"] {
        let Some(names) = record.get(key) else {
            continue;
        };
        let Some(names) = names
            .as_array()
            .filter(|names| names.iter().all(is_tool_name))
        else {
            return Some(shape());
        };
        if names.len() > MAX_SESSION_PERSONA_TOOLS {
            return Some(format!(
                "persona.{key} allows at most {MAX_SESSION_PERSONA_TOOLS} tool names."
            ));
        }
    }
    None
}

/// A padded name would match no tool, so a deny entry like " write" would deny nothing: refused, never trimmed.
fn is_tool_name(value: &Value) -> bool {
    value.as_str().is_some_and(|name| {
        !name.is_empty() && name.trim() == name && name.chars().count() <= MAX_TOOL_NAME_LENGTH
    })
}

/// The persona of a validated open (`session_persona_error` returned `None`).
pub fn parse_session_persona(value: Option<&Value>) -> Option<SessionPersona> {
    value.and_then(|value| serde_json::from_value(value.clone()).ok())
}

/// An attach that names a persona joins only a session opened with that same persona: re-joining one that runs under
/// another (or none) would hand the caller a tool surface it did not ask for. An attach naming none keeps the
/// session's own. `true` when the attach is refused.
pub fn attach_persona_mismatch(
    requested: Option<&SessionPersona>,
    held: Option<&SessionPersona>,
) -> bool {
    requested.is_some_and(|requested| !same_persona(Some(requested), held))
}

/// The refusal detail an attach under another persona answers with (`session_path_in_use`).
pub fn persona_mismatch_detail() -> Value {
    serde_json::json!({"reason": "persona_mismatch", "action": "open_a_new_session"})
}

/// Whether two opens name the same persona; a session's persona never changes once it is open.
fn same_persona(a: Option<&SessionPersona>, b: Option<&SessionPersona>) -> bool {
    a.and_then(|persona| persona.append_system_prompt.as_deref())
        == b.and_then(|persona| persona.append_system_prompt.as_deref())
        && same_names(
            a.and_then(|persona| persona.tools.as_deref()),
            b.and_then(|persona| persona.tools.as_deref()),
        )
        && same_names(
            a.and_then(|persona| persona.exclude_tools.as_deref()),
            b.and_then(|persona| persona.exclude_tools.as_deref()),
        )
        && same_names(
            a.and_then(|persona| persona.grants.as_deref()),
            b.and_then(|persona| persona.grants.as_deref()),
        )
}

fn same_names(a: Option<&[String]>, b: Option<&[String]>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            let left: std::collections::BTreeSet<&String> = a.iter().collect();
            let right: std::collections::BTreeSet<&String> = b.iter().collect();
            left == right
        }
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// Whether the session's own persona chose no tools (senpi `sessionToolsDisabled`); the host's flags are not this.
pub fn session_tools_disabled(persona: Option<&SessionPersona>) -> bool {
    persona
        .and_then(|persona| persona.tools.as_ref())
        .is_some_and(Vec::is_empty)
}

/// The tool flags a host session is built from, narrowed by its persona (senpi `withSessionPersona`): the allowlist
/// is the intersection of both (an empty one means no tools), the denylist their union. Nothing the host's own flags
/// exclude is ever allowed back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersonaToolFlags {
    pub tools: Option<Vec<String>>,
    pub no_tools: bool,
    pub exclude_tools: Option<Vec<String>>,
}

pub fn with_session_persona(
    flags: PersonaToolFlags,
    persona: Option<&SessionPersona>,
) -> PersonaToolFlags {
    let Some(persona) = persona else {
        return flags;
    };
    let tools = match (&persona.tools, flags.tools) {
        (None, host) => host,
        (Some(allow), Some(host)) => Some(
            host.into_iter()
                .filter(|name| allow.contains(name))
                .collect(),
        ),
        (Some(allow), None) => Some(allow.clone()),
    };
    let exclude_tools = match &persona.exclude_tools {
        None => flags.exclude_tools,
        Some(denied) => {
            let mut names = flags.exclude_tools.unwrap_or_default();
            for name in denied {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            Some(names)
        }
    };
    let no_tools = flags.no_tools || tools.as_ref().is_some_and(Vec::is_empty);
    PersonaToolFlags {
        tools: if no_tools { None } else { tools },
        no_tools,
        exclude_tools,
    }
}

/// A persona allowlist on a host that restricts its built-in tools by default (settings `defaultTools`) without
/// a tool list of its own: those defaults apply at registration, which the narrowing does not see, so naming a tool
/// there could enable a built-in the host keeps off. Refused instead of widened (senpi `personaToolsUnsupported`).
pub fn persona_tools_unsupported(
    persona: Option<&SessionPersona>,
    host_tools: Option<&[String]>,
    host_restricts_defaults: bool,
) -> bool {
    persona.is_some_and(|persona| persona.tools.is_some())
        && host_tools.is_none()
        && host_restricts_defaults
}

/// The custom entry a session's persona is recorded in, in its own file (senpi#7979 `session-persona`).
pub const SESSION_PERSONA_ENTRY_TYPE: &str = "session-persona";
/// HOST capability: a persona session's file holds its persona, so every open of the file restores it (senpi#7982).
pub const SESSION_PERSONA_DURABLE_CAPABILITY: &str = "session_persona_durable";

/// The first `session-persona` record of the whole history, parsed once while the session's
/// history loads (`foldAtLoad`): only the first record counts across all branches, and an invalid
/// record is final too, so a later record cannot replace it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedPersona {
    Absent,
    Invalid,
    Recorded(SessionPersona, String),
}

fn parse_recorded_persona(data: Option<&Value>) -> RecordedPersona {
    let Some(record) = data.and_then(Value::as_object) else {
        return RecordedPersona::Invalid;
    };
    let persona = record.get("persona");
    let cwd = record
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty());
    let (Some(persona), Some(cwd)) = (persona, cwd) else {
        return RecordedPersona::Invalid;
    };
    if session_persona_error(Some(persona)).is_some() {
        return RecordedPersona::Invalid;
    }
    match parse_session_persona(Some(persona)) {
        Some(persona) => RecordedPersona::Recorded(persona, cwd.to_owned()),
        None => RecordedPersona::Invalid,
    }
}

pub static FIRST_PERSONA_RECORD: maho_core::session_history_reduce::HistoryReducer<
    RecordedPersona,
> = maho_core::session_history_reduce::HistoryReducer {
    initial: || RecordedPersona::Absent,
    add: |state, entry| {
        if !matches!(state, RecordedPersona::Absent) {
            return;
        }
        if entry.get("type").and_then(Value::as_str) != Some("custom")
            || entry.get("customType").and_then(Value::as_str) != Some(SESSION_PERSONA_ENTRY_TYPE)
        {
            return;
        }
        *state = parse_recorded_persona(entry.get("data"));
    },
};

/// Registers the persona fold so the session's initial load seeds it.
pub fn register_history_load_folds() {
    maho_core::session_history_reduce::fold_reducer_at_load(&FIRST_PERSONA_RECORD);
}

/// The first `session-persona` record of a session's whole history: `None` without one, `Some(Err)` for one this
/// engine cannot restore (`persona_record_invalid`), else the persona and the folder it was recorded for.
pub fn recorded_session_persona(
    entries: &[Value],
) -> Option<Result<(SessionPersona, String), String>> {
    let data = entries.iter().find(|entry| {
        entry.get("type").and_then(Value::as_str) == Some("custom")
            && entry.get("customType").and_then(Value::as_str) == Some(SESSION_PERSONA_ENTRY_TYPE)
    })?;
    let data = data.get("data");
    let persona = data.and_then(|data| data.get("persona"));
    let cwd = data
        .and_then(|data| data.get("cwd"))
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty());
    Some(
        match (persona, cwd) {
            (Some(persona), Some(cwd)) if session_persona_error(Some(persona)).is_none() => {
                parse_session_persona(Some(persona)).map(|persona| (persona, cwd.to_owned()))
            }
            _ => None,
        }
        .ok_or_else(|| {
            "persona_record_invalid: the session file records a persona this engine cannot restore"
                .to_owned()
        }),
    )
}

/// The persona a session runs under (senpi#7979 `durableSessionPersona`): the one its file records, else the one its
/// opener names, recorded now before any turn so every later open of the file restores it. Refused rather than ever
/// running with less than the file records: another persona (`persona_mismatch`), another folder
/// (`persona_cwd_mismatch`), a record it cannot read (`persona_record_invalid`) or one it could not write
/// (`persona_record_unwritten`).
pub fn durable_session_persona(
    manager: &mut maho_core::session_manager::SessionManager,
    requested: Option<&SessionPersona>,
    cwd: &str,
) -> Result<Option<SessionPersona>, String> {
    match manager.reduce_history(&FIRST_PERSONA_RECORD) {
        RecordedPersona::Invalid => {
            return Err(
                "persona_record_invalid: the session file records a persona this engine cannot restore"
                    .to_owned(),
            );
        }
        RecordedPersona::Recorded(persona, recorded_cwd) => {
            if requested.is_some_and(|requested| !same_persona(Some(requested), Some(&persona))) {
                return Err("persona_mismatch: the session file records another persona".to_owned());
            }
            if !same_folder(cwd, &recorded_cwd) {
                return Err(format!(
                    "persona_cwd_mismatch: the session's persona was recorded for {recorded_cwd}, not {cwd}"
                ));
            }
            return Ok(Some(persona));
        }
        RecordedPersona::Absent => {}
    }
    let Some(requested) = requested else {
        return Ok(None);
    };
    // The header is forced so the record reaches the file itself, and it is no startup bookkeeping, so the file
    // outlives a close before any turn. A session without persistence keeps the record in memory.
    if manager.is_persisted() {
        manager
            .persist_header_now()
            .map_err(|error| format!("persona_record_unwritten: {error}"))?;
    }
    manager.append_custom(
        SESSION_PERSONA_ENTRY_TYPE,
        Some(serde_json::json!({"persona": requested, "cwd": cwd})),
    );
    // A failed entry write is reported on the manager rather than thrown to the appending caller: an unwritten
    // record would run the session under the in-memory persona and lose it at the next open, so it refuses here.
    if let Some(error) = manager.take_write_error() {
        return Err(format!("persona_record_unwritten: {error}"));
    }
    Ok(Some(requested.clone()))
}

/// The recorded persona of the session file at `session_path`: its first `session-persona` record, read from the
/// file itself. `None` without a file or a record; `Some(Err)` for a record this engine cannot restore.
pub fn recorded_session_persona_entries(
    session_path: &str,
) -> Option<Result<(SessionPersona, String), String>> {
    use std::io::BufRead;
    let file = std::fs::File::open(session_path).ok()?;
    let mut entries = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        if let Ok(entry) = serde_json::from_str::<Value>(line.trim()) {
            entries.push(entry);
        }
    }
    recorded_session_persona(&entries)
}

/// Whether two folders name the same place (senpi#7979 `sameFolder`): the recorded one is resolved through the
/// moved-path walk, so a session whose folder the desktop moved is still its own folder.
pub fn same_folder(cwd: &str, recorded: &str) -> bool {
    let normal = |path: &str| {
        std::path::Path::new(path)
            .components()
            .collect::<std::path::PathBuf>()
    };
    let here = normal(cwd);
    here == normal(recorded)
        || here
            == normal(&maho_core::session_manager::resolve_moved_session_path(
                recorded,
            ))
}

#[cfg(test)]
#[path = "session_persona_tests.rs"]
mod tests;
