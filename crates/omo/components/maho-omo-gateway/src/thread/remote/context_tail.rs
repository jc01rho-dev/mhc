//! Whether the fetched entries determine a session's context tail.
//!
//! Upstream counterpart: `packages/omo-senpi/src/components/thread/remote/context-tail.ts`.

use std::collections::{HashMap, HashSet};

use maho_core::session_manager::{build_context_entries, build_session_context};
use serde_json::Value;

use super::super::paged_reader::{ContextTail, ContextTailMessage};

#[derive(Debug, Clone, PartialEq)]
pub enum TailStatus {
    Closed { tail: ContextTail, keep_from: usize },
    NeedOlder,
    Unanswerable,
}

pub fn context_tail(
    entries: &[Value],
    leaf: Option<&str>,
    complete: bool,
    window: usize,
) -> TailStatus {
    let Some(leaf) = leaf else {
        return TailStatus::Closed {
            tail: ContextTail {
                messages: Vec::new(),
                revision: String::new(),
            },
            keep_from: entries.len(),
        };
    };
    let mut by_id: HashMap<&str, &Value> = HashMap::new();
    for entry in entries {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            by_id.insert(id, entry);
        }
    }
    if !by_id.contains_key(leaf) {
        return if complete {
            TailStatus::Unanswerable
        } else {
            TailStatus::NeedOlder
        };
    }
    let mut on_path: HashSet<&str> = HashSet::new();
    let mut after_compaction: HashSet<&str> = HashSet::new();
    let mut compaction: Option<&Value> = None;
    let mut reached_root = false;
    let mut current: Option<&Value> = by_id.get(leaf).copied();
    while let Some(entry) = current {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            break;
        };
        if !on_path.insert(id) {
            break;
        }
        if compaction.is_none() && entry.get("type").and_then(Value::as_str) == Some("compaction") {
            compaction = Some(entry);
        }
        if compaction.is_none() {
            after_compaction.insert(id);
        }
        match entry.get("parentId").and_then(Value::as_str) {
            Some(parent) if !parent.is_empty() => {
                current = by_id.get(parent).copied();
            }
            _ => {
                reached_root = true;
                break;
            }
        }
    }
    let first_kept = compaction
        .and_then(|entry| entry.get("firstKeptEntryId"))
        .and_then(Value::as_str);
    let context = build_session_context(entries, Some(leaf));
    let projected = build_context_entries(entries, Some(leaf));
    let mut counters: HashMap<&str, usize> = HashMap::new();
    let mut message_counts: HashMap<&str, usize> = HashMap::new();
    let mut messages = Vec::with_capacity(context.messages.len());
    for (entry_id, message) in context.entry_ids.iter().zip(context.messages.iter()) {
        let counter = counters.entry(entry_id.as_str()).or_insert(0);
        let index = *counter;
        *counter = index + 1;
        *message_counts.entry(entry_id.as_str()).or_insert(0) += 1;
        messages.push(ContextTailMessage {
            id: format!("{entry_id}:{index}"),
            message: message.clone(),
        });
    }
    let recent = context
        .entry_ids
        .iter()
        .filter(|entry_id| after_compaction.contains(entry_id.as_str()))
        .count();
    let tail_is_recent = recent >= window;
    let closed = reached_root
        || complete
        || tail_is_recent
        || first_kept.is_some_and(|id| on_path.contains(id));
    if !closed {
        return TailStatus::NeedOlder;
    }
    let keep_from = keep_from(
        entries,
        &projected,
        if tail_is_recent { None } else { first_kept },
        window,
        &message_counts,
    );
    TailStatus::Closed {
        tail: ContextTail {
            messages,
            revision: leaf.to_owned(),
        },
        keep_from,
    }
}

fn keep_from(
    entries: &[Value],
    projected: &[Value],
    first_kept: Option<&str>,
    window: usize,
    message_counts: &HashMap<&str, usize>,
) -> usize {
    let mut needed: HashSet<&str> = HashSet::new();
    if let Some(first_kept) = first_kept {
        needed.insert(first_kept);
    }
    let mut counted = 0usize;
    for entry in projected.iter().rev() {
        if counted >= window {
            break;
        }
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
        needed.insert(id);
        counted += message_counts.get(id).copied().unwrap_or(0);
    }
    if counted < window {
        return 0;
    }
    entries
        .iter()
        .position(|entry| {
            let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
            needed.contains(id)
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::paged_reader::CONTEXT_TAIL_MESSAGES;
    use serde_json::json;

    fn message_entry(id: &str, parent_id: Option<&str>) -> Value {
        json!({
            "id": id,
            "parentId": parent_id,
            "type": "message",
            "timestamp": "2026-01-01T00:00:00Z",
            "message": { "role": "user", "content": id }
        })
    }

    fn compaction_entry(id: &str, parent_id: Option<&str>, first_kept: &str) -> Value {
        json!({
            "id": id,
            "parentId": parent_id,
            "type": "compaction",
            "firstKeptEntryId": first_kept,
            "summary": "summary",
            "tokensBefore": 1,
            "timestamp": "2026-01-01T00:00:00Z"
        })
    }

    fn ids(tail: &ContextTail) -> Vec<&str> {
        tail.messages
            .iter()
            .map(|entry| entry.id.as_str())
            .collect()
    }

    #[test]
    fn a_null_leaf_closes_an_empty_tail_and_keeps_no_entry() {
        let entries = vec![message_entry("a", None)];
        let status = context_tail(&entries, None, false, CONTEXT_TAIL_MESSAGES);
        assert_eq!(
            status,
            TailStatus::Closed {
                tail: ContextTail {
                    messages: Vec::new(),
                    revision: String::new(),
                },
                keep_from: 1,
            }
        );
    }

    #[test]
    fn a_missing_leaf_needs_older_pages_until_the_history_is_complete() {
        let entries = vec![message_entry("a", None)];
        assert_eq!(
            context_tail(&entries, Some("missing"), false, 60),
            TailStatus::NeedOlder
        );
        assert_eq!(
            context_tail(&entries, Some("missing"), true, 60),
            TailStatus::Unanswerable
        );
    }

    #[test]
    fn a_root_path_projects_every_message_and_keeps_the_window() {
        let entries = vec![
            message_entry("a", None),
            message_entry("b", Some("a")),
            message_entry("c", Some("b")),
        ];
        let status = context_tail(&entries, Some("c"), false, 2);
        let TailStatus::Closed { tail, keep_from } = status else {
            panic!("expected closed");
        };
        assert_eq!(tail.revision, "c");
        assert_eq!(ids(&tail), vec!["a:0", "b:0", "c:0"]);
        assert_eq!(tail.messages[2].message["content"], json!("c"));
        assert_eq!(keep_from, 1);
    }

    #[test]
    fn a_partial_tail_closes_when_its_newest_entries_fill_the_window() {
        let entries = vec![message_entry("c", Some("b"))];
        assert_eq!(
            context_tail(&entries, Some("c"), false, 2),
            TailStatus::NeedOlder
        );
        let status = context_tail(&entries, Some("c"), false, 1);
        let TailStatus::Closed { tail, keep_from } = status else {
            panic!("expected closed");
        };
        assert_eq!(ids(&tail), vec!["c:0"]);
        assert_eq!(keep_from, 0);
    }

    #[test]
    fn complete_history_closes_with_the_whole_projection() {
        let entries = vec![message_entry("c", Some("b"))];
        let status = context_tail(&entries, Some("c"), true, 10);
        let TailStatus::Closed { tail, keep_from } = status else {
            panic!("expected closed");
        };
        assert_eq!(ids(&tail), vec!["c:0"]);
        assert_eq!(keep_from, 0);
    }

    #[test]
    fn a_compaction_cuts_the_path_at_its_first_kept_entry() {
        let entries = vec![
            message_entry("a", None),
            message_entry("b", Some("a")),
            compaction_entry("comp", Some("b"), "b"),
            message_entry("c", Some("comp")),
            message_entry("d", Some("c")),
        ];
        let status = context_tail(&entries, Some("d"), false, 2);
        let TailStatus::Closed { tail, keep_from } = status else {
            panic!("expected closed");
        };
        assert_eq!(ids(&tail), vec!["comp:0", "b:0", "c:0", "d:0"]);
        assert_eq!(tail.messages[0].message["role"], json!("compactionSummary"));
        assert_eq!(tail.revision, "d");
        assert_eq!(keep_from, 3);
    }

    #[test]
    fn compaction_pages_close_once_the_window_is_fetched() {
        let partial = vec![
            compaction_entry("comp", Some("a"), "b"),
            message_entry("c", Some("comp")),
            message_entry("d", Some("c")),
        ];
        assert_eq!(
            context_tail(&partial, Some("d"), false, 4),
            TailStatus::NeedOlder
        );
        let status = context_tail(&partial, Some("d"), false, 2);
        let TailStatus::Closed { tail, keep_from } = status else {
            panic!("expected closed");
        };
        assert_eq!(ids(&tail), vec!["comp:0", "c:0", "d:0"]);
        assert_eq!(keep_from, 1);
    }

    #[test]
    fn a_fetched_first_kept_entry_closes_even_below_the_window() {
        let entries = vec![
            message_entry("b", Some("missing")),
            compaction_entry("comp", Some("b"), "b"),
        ];
        let status = context_tail(&entries, Some("comp"), false, 5);
        let TailStatus::Closed { tail, keep_from } = status else {
            panic!("expected closed");
        };
        assert_eq!(ids(&tail), vec!["comp:0", "b:0"]);
        assert_eq!(keep_from, 0);
    }

    #[test]
    fn one_entry_contributing_several_messages_indexes_each_message() {
        let entries = vec![json!({
            "id": "comp",
            "parentId": null,
            "type": "compaction",
            "summary": "summary",
            "tokensBefore": 1,
            "timestamp": "2026-01-01T00:00:00Z",
            "systemMessage": { "role": "system", "content": "system" },
            "firstUserMessage": { "entryId": "first", "message": { "role": "user", "content": "first" } }
        })];
        let status = context_tail(&entries, Some("comp"), false, 1);
        let TailStatus::Closed { tail, .. } = status else {
            panic!("expected closed");
        };
        assert_eq!(ids(&tail), vec!["comp:0", "comp:1", "comp:2"]);
        assert_eq!(tail.messages[0].message["role"], json!("system"));
        assert_eq!(tail.messages[1].message["content"], json!("first"));
    }
}
