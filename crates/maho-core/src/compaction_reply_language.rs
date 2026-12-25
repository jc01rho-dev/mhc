//! Port of senpi `packages/coding-agent/src/core/compaction-reply-language.ts`.
//!
//! The reply language a compaction entry records (omo#11527, omo#12625). It is read from the whole
//! context the compaction replaces, previous summary included, before the resident mirror is
//! trimmed to the new window (senpi#3519): after that trim the turns that set the language are
//! gone, so a chained compaction (every deterministic checkpoint of one long tool-heavy turn)
//! could not read it.

use std::borrow::Cow;

use serde_json::Value;

use crate::session_manager::entry_type;
use crate::user_language::{ReplyLanguage, recorded_reply_language, reply_language_of};

/// The `userLanguage`/`userLanguageRequested` fields of a compaction entry (senpi `CompactionReplyLanguageFields`).
pub type CompactionReplyLanguageFields = Vec<(String, Value)>;

/// The `userLanguage`/`userLanguageRequested` fields a compaction entry records for `context`,
/// empty when the context establishes no reply language.
pub fn compaction_reply_language_fields(context: &[Value]) -> CompactionReplyLanguageFields {
    let Some(reply_language) = reply_language_of(context) else {
        return Vec::new();
    };
    vec![
        (
            "userLanguage".to_owned(),
            Value::String(reply_language.language),
        ),
        (
            "userLanguageRequested".to_owned(),
            Value::Bool(reply_language.requested),
        ),
    ]
}

fn compaction_reply_language(entry: &Value, path: &[&Value]) -> Option<ReplyLanguage> {
    if let Some(language) = entry.get("userLanguage").and_then(Value::as_str) {
        return recorded_reply_language(
            Some(language),
            entry.get("userLanguageRequested").and_then(Value::as_bool),
        );
    }
    let end = path
        .iter()
        .position(|path_entry| path_entry.get("id") == entry.get("id"))?;
    let user_messages: Vec<Value> = path[..end]
        .iter()
        .filter_map(|path_entry| {
            if entry_type(path_entry) == "message" {
                path_entry
                    .get("message")
                    .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            } else {
                None
            }
        })
        .cloned()
        .collect();
    reply_language_of(&user_messages)
}

/// The summary replaces the user's own turns, so it carries the reply language they established:
/// the one the entry recorded, else (an entry written before the record existed) the one the user
/// messages still on the path establish.
pub fn annotate_compaction_user_language(
    projected: &mut [(&Value, Vec<Cow<'_, Value>>)],
    path: &[&Value],
) {
    let Some((head_entry, head_messages)) = projected.first_mut() else {
        return;
    };
    if entry_type(head_entry) != "compaction" {
        return;
    }
    let Some(reply_language) = compaction_reply_language(head_entry, path) else {
        return;
    };
    for message in head_messages.iter_mut() {
        let is_compaction_summary =
            message.get("role").and_then(Value::as_str) == Some("compactionSummary");
        let object = if is_compaction_summary {
            message.to_mut().as_object_mut()
        } else {
            None
        };
        if let Some(object) = object {
            object.insert(
                "userLanguage".to_owned(),
                Value::String(reply_language.language.clone()),
            );
            object.insert(
                "userLanguageRequested".to_owned(),
                Value::Bool(reply_language.requested),
            );
        }
    }
}
