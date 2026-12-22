//! Port of senpi packages/coding-agent/src/core/session-brief.ts.
//!
//! The session's first user message (its brief), which every compaction keeps verbatim
//! (oh-my-openagent#9570). A compaction whose kept window starts after the brief stores it on
//! the entry (`firstUserMessage`), so the brief survives every later compaction, file trim, and
//! reopen without depending on the summarizer. Entries ride as serde_json::Value here, like the
//! rest of the session layer, so `SessionBrief`/`LocatedSessionBrief` hold values, not typed
//! messages.

use serde_json::Value;

/// senpi `SessionBrief`.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionBrief {
    /// Id of the message entry the brief was first written as.
    pub entry_id: String,
    pub message: Value,
}

/// senpi `LocatedSessionBrief`.
#[derive(Debug, Clone, PartialEq)]
pub struct LocatedSessionBrief {
    pub brief: SessionBrief,
    /// The compaction entry that pins the brief, or the brief's own message entry.
    pub holder: Value,
}

fn entry_type(entry: &Value) -> &str {
    entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn entry_id(entry: &Value) -> String {
    entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// senpi `findSessionBrief` over a session projection: the first user message the model still
/// sees, either a compaction's pin (its entry projects `firstUserMessage` first) or a message
/// entry's own message. It is read from the projection, never the raw path, and the projection
/// entries are `(sourceEntry, projectedMessages)` pairs in projection order — the rows
/// `build_session_context_from_path` builds internally. A message the projection leaves out
/// (a `context_edit` exclusion, a policy-refused turn, senpi#7989) is never pinned back in.
pub fn find_session_brief(entries: &[(&Value, &[Value])]) -> Option<LocatedSessionBrief> {
    for (source_entry, messages) in entries {
        if !messages
            .iter()
            .any(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        {
            continue;
        }
        if entry_type(source_entry) == "compaction"
            && let Some(pin) = source_entry.get("firstUserMessage")
            && let Some(entry_id) = pin.get("entryId").and_then(Value::as_str)
            && let Some(message) = pin.get("message")
            && message.is_object()
        {
            return Some(LocatedSessionBrief {
                brief: SessionBrief {
                    entry_id: entry_id.to_owned(),
                    message: message.clone(),
                },
                holder: (*source_entry).clone(),
            });
        }
        if entry_type(source_entry) == "message"
            && let Some(message) = source_entry.get("message")
            && message.get("role").and_then(Value::as_str) == Some("user")
        {
            return Some(LocatedSessionBrief {
                brief: SessionBrief {
                    entry_id: entry_id(source_entry),
                    message: message.clone(),
                },
                holder: (*source_entry).clone(),
            });
        }
    }
    None
}

/// `find_session_brief` for callers that hold materialized path entries: the projection is
/// rebuilt from `build_context_entries` (the compaction-aware selection), so a first prompt the
/// projection drops is not located either.
pub fn find_session_brief_in_entries(path: &[Value]) -> Option<LocatedSessionBrief> {
    let selected = crate::session_manager::build_context_entries(path, None);
    let projected: Vec<(&Value, Vec<Value>)> = selected
        .iter()
        .map(|entry| {
            (
                entry,
                crate::session_manager::session_entry_to_context_messages(entry),
            )
        })
        .collect();
    let rows: Vec<(&Value, &[Value])> = projected
        .iter()
        .map(|(entry, messages)| (*entry, messages.as_slice()))
        .collect();
    find_session_brief(&rows)
}

/// The `firstUserMessage` pin a compaction keeping `first_kept_entry_id` onward carries over
/// `path` (materialized entries): the brief an earlier compaction pinned, or the first user
/// message when the kept window starts after it. Previews that estimate a compaction's context
/// before it is appended use this so the estimate counts the pin the appended entry will hold.
pub fn pin_before_kept_window(path: &[Value], first_kept_entry_id: &str) -> Option<Value> {
    let located = find_session_brief_in_entries(path)?;
    if entry_type(&located.holder) == "message" && !first_kept_entry_id.is_empty() {
        let position = |id: Option<&str>| {
            path.iter()
                .position(|entry| id.is_some() && entry.get("id").and_then(Value::as_str) == id)
        };
        let kept = position(Some(first_kept_entry_id));
        let holder = position(located.holder.get("id").and_then(Value::as_str));
        if let (Some(kept), Some(holder)) = (kept, holder)
            && holder >= kept
        {
            return None;
        }
    }
    Some(serde_json::json!({
        "entryId": located.brief.entry_id,
        "message": located.brief.message,
    }))
}

/// Whether a compaction entry projects its `firstUserMessage` pin as a context message; the
/// projection and the transcript replay count both read this.
pub fn compaction_pins_brief(entry: &Value) -> bool {
    entry
        .get("firstUserMessage")
        .and_then(|pin| {
            if !pin.get("message")?.is_object() {
                return None;
            }
            pin.get("entryId")?.as_str()?;
            Some(())
        })
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn located(entries: &[Value]) -> Option<LocatedSessionBrief> {
        find_session_brief_in_entries(entries)
    }

    fn user_entry(id: &str, parent: Option<&str>, text: &str) -> Value {
        json!({"type":"message","id":id,"parentId":parent,"message":{"role":"user","content":text,"timestamp":0}})
    }

    #[test]
    fn finds_the_first_user_message_the_projection_still_carries() {
        let entries = vec![
            user_entry("a", None, "brief"),
            user_entry("b", Some("a"), "later"),
        ];
        let found = located(&entries).expect("brief");
        assert_eq!(found.brief.entry_id, "a");
        assert_eq!(found.brief.message["content"], "brief");
        assert_eq!(found.holder["id"], "a");
    }

    #[test]
    fn finds_the_pin_on_the_compaction_entry_before_the_kept_window() {
        let entries = vec![
            user_entry("a", None, "brief"),
            json!({"type":"compaction","id":"c","parentId":"a","summary":"sum","firstKeptEntryId":"b","tokensBefore":1,
                "firstUserMessage":{"entryId":"a","message":{"role":"user","content":"brief","timestamp":0}}}),
            user_entry("b", Some("c"), "kept"),
        ];
        let found = located(&entries).expect("pin");
        assert_eq!(found.brief.entry_id, "a");
        assert_eq!(found.holder["id"], "c");
        assert_eq!(found.holder["type"], "compaction");
    }

    #[test]
    fn the_pin_for_a_preview_exists_only_when_the_kept_window_starts_after_the_brief() {
        let entries = vec![
            user_entry("a", None, "brief"),
            user_entry("b", Some("a"), "kept"),
        ];
        let pin = pin_before_kept_window(&entries, "b").expect("pin");
        assert_eq!(pin["entryId"], "a");
        assert_eq!(pin["message"]["content"], "brief");
        assert!(pin_before_kept_window(&entries, "a").is_none());
    }

    #[test]
    fn no_user_message_locates_nothing() {
        let entries = vec![
            json!({"type":"message","id":"a","parentId":null,"message":{"role":"assistant","content":[],"timestamp":0}}),
        ];
        assert!(located(&entries).is_none());
    }
}
