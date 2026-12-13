use serde_json::{Value, json};

/// senpi kernel-death.ts `LostGlobals`: globals and recent `%load` paths a lost kernel held, as its
/// settled results reported them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LostGlobals {
    pub names: Vec<String>,
    pub count: usize,
    pub loaded_paths: Vec<String>,
}

/// senpi#8106: a notice names at most this many lost globals, then the remaining and total count.
pub const NAMED_LOST_GLOBALS: usize = 50;
/// senpi#8167: a notice lists at most the 12 most recent succeeded `%load` paths.
pub const MAX_LOST_LOADED_PATHS: usize = 12;

pub fn has_lost_state(lost: Option<&LostGlobals>) -> bool {
    lost.is_some_and(|lost| lost.count > 0 || !lost.loaded_paths.is_empty())
}

/// Moves `path` to the most recent end, keeping at most [`MAX_LOST_LOADED_PATHS`].
pub fn append_loaded_path(existing: &[String], path: Option<&str>) -> Vec<String> {
    let mut next: Vec<String> = existing.to_vec();
    let Some(path) = path.filter(|path| !path.is_empty()) else {
        return next;
    };
    next.retain(|item| item != path);
    next.push(path.to_owned());
    if next.len() > MAX_LOST_LOADED_PATHS {
        next.drain(..next.len() - MAX_LOST_LOADED_PATHS);
    }
    next
}

/// The non-empty strings of a JSON array (`globalNames`, `lostGlobals`, the ledger file's lists); `None`
/// when `value` is not an array, so a caller can tell an absent field from an empty one.
pub fn non_empty_strings(value: &Value) -> Option<Vec<String>> {
    Some(
        value
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

pub fn lost_global_names(lost: Option<&LostGlobals>) -> Vec<String> {
    match lost {
        Some(lost) if lost.count > 0 => lost
            .names
            .iter()
            .take(NAMED_LOST_GLOBALS)
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

fn language_name(language: crate::tool::types::EvalLanguage) -> &'static str {
    match language {
        crate::tool::types::EvalLanguage::Js => "js",
    }
}

/// senpi kernel-death.ts `restartNotice`.
pub fn restart_notice(
    language: crate::tool::types::EvalLanguage,
    reason: &str,
    lost: Option<&LostGlobals>,
) -> String {
    let language = language_name(language);
    format!(
        "[{language} kernel was restarted after {reason}; every global is lost{}]",
        lost_phrase(lost)
    )
}

/// The first result of a session's kernel when an earlier kernel of the same session ended with state.
pub fn replaced_kernel_notice(
    language: crate::tool::types::EvalLanguage,
    lost: &LostGlobals,
) -> String {
    let language = language_name(language);
    format!(
        "[{language} kernel is new: this session's previous {language} kernel ended (session reload, host restart, or resume), so every global it held is gone{}]",
        lost_phrase(Some(lost))
    )
}

pub fn is_replaced_kernel_notice(language: crate::tool::types::EvalLanguage, notice: &str) -> bool {
    let language = language_name(language);
    notice.starts_with(&format!(
        "[{language} kernel is new: this session's previous {language} kernel ended "
    ))
}

fn lost_phrase(lost: Option<&LostGlobals>) -> String {
    let Some(lost) = lost.filter(|lost| has_lost_state(Some(*lost))) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if lost.count > 0 {
        let named = lost_global_names(Some(lost));
        if named.is_empty() {
            parts.push(format!("Lost: {} globals", lost.count));
        } else {
            let more = lost.count.saturating_sub(named.len());
            let tail = if more > 0 {
                format!(" and {more} more ({} total)", lost.count)
            } else {
                String::new()
            };
            parts.push(format!("Lost: {}{tail}", named.join(", ")));
        }
    }
    let skip = lost
        .loaded_paths
        .len()
        .saturating_sub(MAX_LOST_LOADED_PATHS);
    let loaded = &lost.loaded_paths[skip..];
    if !loaded.is_empty() {
        parts.push(format!("Loaded: {}", loaded.join(", ")));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(". {}", parts.join(". "))
    }
}

pub fn unstarted_result(cell_id: &str, message: &str) -> Value {
    json!({"type":"result","cellId":cell_id,"ok":false,"error":{"message":message},"durationMs":0,"kernelState":"not-run"})
}

#[cfg(test)]
#[path = "kernel_death_tests.rs"]
mod tests;
