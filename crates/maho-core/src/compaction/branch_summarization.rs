//! Port of senpi packages/coding-agent/src/core/compaction/branch-summarization.ts (entry
//! collection and preparation; generateBranchSummary itself needs the provider streaming stack
//! and is recorded as partial in the parity ledger).

use std::collections::HashSet;

use maho_ai::types::Usage;
use serde_json::Value;

use super::compaction::{CompactionPreparation, estimate_tokens};
use super::settings::CompactionSettings;
use super::utils::{FileOperations, create_file_ops, extract_file_ops_from_message};
use crate::messages::{
    create_branch_summary_message, create_compaction_summary_message, create_custom_message,
    is_context_excluded_custom_message,
};
use crate::session_manager::{SessionManager, refused_turn_indexes};

/// senpi BranchSummaryResult.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BranchSummaryResult {
    pub summary: Option<String>,
    pub usage: Option<Usage>,
    pub read_files: Option<Vec<String>>,
    pub modified_files: Option<Vec<String>>,
    pub aborted: Option<bool>,
    pub error: Option<String>,
}

/// senpi BranchSummaryDetails.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchSummaryDetails {
    pub read_files: Vec<String>,
    pub modified_files: Vec<String>,
}

/// senpi BranchPreparation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchPreparation {
    pub messages: Vec<Value>,
    pub file_ops: FileOperations,
    pub total_tokens: i64,
}

/// senpi CollectEntriesResult.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CollectEntriesResult {
    pub entries: Vec<Value>,
    pub common_ancestor_id: Option<String>,
}

fn entry_id(entry: &Value) -> Option<String> {
    entry.get("id").and_then(Value::as_str).map(str::to_string)
}

/// senpi collectEntriesForBranchSummary.
pub fn collect_entries_for_branch_summary(
    session: &SessionManager,
    old_leaf_id: Option<&str>,
    target_id: &str,
) -> CollectEntriesResult {
    let Some(old_leaf_id) = old_leaf_id else {
        return CollectEntriesResult::default();
    };

    let old_path: HashSet<String> = session
        .branch(Some(old_leaf_id))
        .iter()
        .filter_map(entry_id)
        .collect();
    let target_path = session.branch(Some(target_id));

    let mut common_ancestor_id: Option<String> = None;
    for entry in target_path.iter().rev() {
        if let Some(id) = entry_id(entry)
            && old_path.contains(&id)
        {
            common_ancestor_id = Some(id);
            break;
        }
    }

    let mut entries: Vec<Value> = Vec::new();
    let mut current = Some(old_leaf_id.to_string());
    while let Some(id) = current {
        if Some(id.clone()) == common_ancestor_id {
            break;
        }
        let Some(entry) = session.entry(&id) else {
            break;
        };
        current = entry
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::to_string);
        entries.push(entry);
    }

    entries.reverse();
    CollectEntriesResult {
        entries,
        common_ancestor_id,
    }
}

/// senpi getMessageFromEntry.
pub fn get_message_from_entry(entry: &Value) -> Option<Value> {
    match entry.get("type").and_then(Value::as_str) {
        Some("message") => {
            let message = entry.get("message")?;
            if message.get("role").and_then(Value::as_str) == Some("toolResult") {
                return None;
            }
            Some(message.clone())
        }
        Some("custom_message") => {
            let custom_type = entry
                .get("customType")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if is_context_excluded_custom_message(custom_type) {
                return None;
            }
            Some(create_custom_message(
                custom_type,
                entry
                    .get("content")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new())),
                entry
                    .get("display")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                entry.get("details").cloned(),
                entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ))
        }
        Some("branch_summary") => Some(create_branch_summary_message(
            entry
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            entry
                .get("fromId")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            entry
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )),
        Some("compaction") => Some(create_compaction_summary_message(
            entry
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            entry
                .get("tokensBefore")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            entry
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            entry.get("details").cloned(),
        )),
        _ => None,
    }
}

/// senpi prepareBranchEntries: newest-first selection under a token budget.
pub fn prepare_branch_entries(entries: &[Value], token_budget: i64) -> BranchPreparation {
    let mut messages: Vec<Value> = Vec::new();
    let mut file_ops = create_file_ops();
    let mut total_tokens: i64 = 0;

    // Refusal detection and built-in summaries' file history both span the entire branch, including
    // entries outside the token budget: collect the branch's messages in the same forward pass (#8917).
    let mut turn_messages: Vec<(usize, Value)> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_type = entry.get("type").and_then(Value::as_str);
        // A message entry keeps its message whole, tool results included, so the tool calls and results of a
        // refused turn are seen; any other entry contributes the message it stands for (senpi#9847).
        let turn_message = if entry_type == Some("message") {
            entry.get("message").cloned()
        } else {
            get_message_from_entry(entry)
        };
        if let Some(message) = turn_message {
            turn_messages.push((index, message));
        }
        if entry_type == Some("branch_summary")
            && !entry
                .get("fromHook")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            && let Some(details) = entry.get("details")
        {
            if let Some(read_files) = details.get("readFiles").and_then(Value::as_array) {
                for path in read_files.iter().filter_map(Value::as_str) {
                    file_ops.read.insert(path.to_string());
                }
            }
            if let Some(modified_files) = details.get("modifiedFiles").and_then(Value::as_array) {
                for path in modified_files.iter().filter_map(Value::as_str) {
                    file_ops.edited.insert(path.to_string());
                }
            }
        }
    }

    // A policy-refused turn is never summarized: the summary would replay what was refused (senpi#7989).
    let refused_messages: Vec<&Value> = turn_messages.iter().map(|(_, message)| message).collect();
    let refused_entry_indices: HashSet<usize> = refused_turn_indexes(&refused_messages)
        .into_iter()
        .filter_map(|message_index| {
            turn_messages
                .get(message_index)
                .map(|(entry_index, _)| *entry_index)
        })
        .collect();

    // Walk newest to oldest and append, then reverse once: inserting at the front was quadratic in the
    // branch length (senpi#8917).
    for index in (0..entries.len()).rev() {
        let entry = &entries[index];
        if refused_entry_indices.contains(&index) {
            continue;
        }
        let Some(message) = get_message_from_entry(entry) else {
            continue;
        };

        extract_file_ops_from_message(&message, &mut file_ops);
        let tokens = estimate_tokens(&message) as i64;

        if token_budget > 0 && total_tokens + tokens > token_budget {
            let entry_type = entry.get("type").and_then(Value::as_str);
            if matches!(entry_type, Some("compaction") | Some("branch_summary"))
                && (total_tokens as f64) < token_budget as f64 * 0.9
            {
                messages.push(message);
                total_tokens += tokens;
            }
            break;
        }

        messages.push(message);
        total_tokens += tokens;
    }
    messages.reverse();

    BranchPreparation {
        messages,
        file_ops,
        total_tokens,
    }
}

/// senpi BRANCH_SUMMARY_PREAMBLE.
pub const BRANCH_SUMMARY_PREAMBLE: &str =
    "The user explored a different conversation branch before returning here.
Summary of that exploration:

";

/// senpi BRANCH_SUMMARY_PROMPT.
pub const BRANCH_SUMMARY_PROMPT: &str =
    "Create a structured summary of this conversation branch for context when returning later.

Use this EXACT format:

## Goal
[What was the user trying to accomplish in this branch?]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned]
- [Or \"(none)\" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Work that was started but not finished]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [What should happen next to continue this work]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

/// senpi createBranchCompactionPreparation.
pub fn create_branch_compaction_preparation(
    entries: &[Value],
    preparation: &BranchPreparation,
    reserve_tokens: i64,
) -> CompactionPreparation {
    let first_entry_id = entries.first().and_then(entry_id).unwrap_or_default();
    let mut settings: CompactionSettings = super::settings::default_compaction_settings();
    settings.enabled = true;
    settings.reserve_tokens = reserve_tokens;
    settings.keep_recent_tokens = 0;

    CompactionPreparation {
        first_kept_entry_id: first_entry_id,
        messages_to_summarize: preparation.messages.clone(),
        source_messages: Vec::new(),
        turn_prefix_messages: Vec::new(),
        turn_prefix_source_messages: Vec::new(),
        is_split_turn: false,
        tokens_before: preparation.total_tokens,
        previous_summary: None,
        previous_chunk_log: None,
        anchor: None,
        file_ops: preparation.file_ops.clone(),
        settings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // senpi#8917: the discarded prefix still contributes its file history, and a summary crossing the
    // budget stays out at exactly 90% of it.
    #[test]
    fn discarded_prefix_history_is_kept_when_a_summary_crosses_the_budget() {
        let timestamp = "2026-01-01T00:00:00.000Z";
        let entries = vec![
            json!({"id":"old","parentId":null,"timestamp":timestamp,"type":"branch_summary",
                "fromId":"other","summary":"older history",
                "details":{"readFiles":["a.ts"],"modifiedFiles":["b.ts"]}}),
            json!({"id":"cut","parentId":"old","timestamp":timestamp,"type":"compaction",
                "firstKeptEntryId":"cut","tokensBefore":200,"summary":"more than one token"}),
            json!({"id":"note","parentId":"cut","timestamp":timestamp,"type":"custom_message",
                "customType":"note","content":"note","display":true}),
            json!({"id":"end","parentId":"note","timestamp":timestamp,"type":"message",
                "message":{"role":"user","content":"word".repeat(8),"timestamp":1}}),
        ];
        let at_boundary = prepare_branch_entries(&entries, 10);
        let roles: Vec<&str> = at_boundary
            .messages
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(roles, ["custom", "user"]);
        assert_eq!(at_boundary.total_tokens, 9);
        assert!(at_boundary.file_ops.read.contains("a.ts"));
        assert!(at_boundary.file_ops.edited.contains("b.ts"));

        let below_boundary = prepare_branch_entries(&entries, 11);
        let roles: Vec<&str> = below_boundary
            .messages
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(roles, ["compactionSummary", "custom", "user"]);
        assert_eq!(below_boundary.total_tokens, 14);
    }

    // senpi#8917: the refusal indexes count messages only, even with other entries between them.
    #[test]
    fn keeps_a_long_branch_chronological_across_a_refused_turn_and_a_non_message_entry() {
        let timestamp = "2026-01-01T00:00:00.000Z";
        let mut entries: Vec<Value> = (0..1024)
            .map(|index| {
                let parent_id = if index == 512 {
                    json!("refusal")
                } else if index == 0 {
                    Value::Null
                } else {
                    json!((index - 1).to_string())
                };
                json!({
                    "id": index.to_string(), "parentId": parent_id, "timestamp": timestamp,
                    "type": "message",
                    "message": { "role": "user", "content": "word", "timestamp": index }
                })
            })
            .collect();
        entries.splice(
            512..512,
            [
                json!({"id":"meta","parentId":"511","timestamp":timestamp,
                    "type":"session_info","name":"midpoint"}),
                json!({"id":"refusal","parentId":"meta","timestamp":timestamp,"type":"message",
                    "message":{"role":"assistant","content":[{"type":"text","text":""}],
                        "stopReason":"error","stopDetails":{"type":"refusal"},"timestamp":512}}),
            ],
        );

        let result = prepare_branch_entries(&entries, 0);
        assert_eq!(result.total_tokens, 1023);
        let timestamps: Vec<i64> = result
            .messages
            .iter()
            .filter_map(|message| message.get("timestamp").and_then(Value::as_i64))
            .collect();
        let expected: Vec<i64> = (0..1023)
            .map(|index| if index < 511 { index } else { index + 1 })
            .collect();
        assert_eq!(timestamps, expected);
    }

    // senpi#9847: a wake after an answered turn opens its own turn, so a refusal that ends it drops the wake and the
    // refusal from the summary, not the task before them.
    #[test]
    fn a_refused_wake_is_left_out_of_the_summary_not_the_turn_before_it() {
        let timestamp = "2026-01-01T00:00:00.000Z";
        let entries = vec![
            json!({"id":"u1","parentId":null,"timestamp":timestamp,"type":"message","message":{"role":"user","content":"task","timestamp":0}}),
            json!({"id":"a1","parentId":"u1","timestamp":timestamp,"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop","timestamp":1}}),
            json!({"id":"w1","parentId":"a1","timestamp":timestamp,"type":"custom_message","customType":"job","content":"job finished","display":true,"timestamp":2}),
            json!({"id":"r1","parentId":"w1","timestamp":timestamp,"type":"message","message":{"role":"assistant","content":[],"stopReason":"error","stopDetails":{"type":"refusal"},"timestamp":3}}),
        ];
        let result = prepare_branch_entries(&entries, 0);
        let roles: Vec<&str> = result
            .messages
            .iter()
            .filter_map(|message| message.get("role").and_then(Value::as_str))
            .collect();
        assert_eq!(roles, ["user", "assistant"]);
    }

    fn message_entry(id: &str, parent: Option<&str>, message: Value) -> Value {
        json!({ "id": id, "parentId": parent, "type": "message", "message": message })
    }

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": text, "timestamp": 0 })
    }

    fn assistant(text: &str) -> Value {
        json!({ "role": "assistant", "content": [{ "type": "text", "text": text }], "timestamp": 0 })
    }

    fn tool_result(id: &str) -> Value {
        json!({ "role": "toolResult", "toolCallId": id, "content": [{ "type": "text", "text": "body" }], "timestamp": 0 })
    }

    #[test]
    fn tool_results_are_skipped_but_custom_and_summary_entries_convert() {
        assert!(get_message_from_entry(&message_entry("a", None, tool_result("call"))).is_none());
        assert!(get_message_from_entry(&message_entry("b", None, user("hi"))).is_some());

        let custom = json!({ "id": "c", "type": "custom_message", "customType": "note", "content": "body", "display": true, "timestamp": "2026-01-01T00:00:00.000Z" });
        let converted = get_message_from_entry(&custom).expect("custom message");
        assert_eq!(
            converted.get("role").and_then(Value::as_str),
            Some("custom")
        );

        let branch = json!({ "id": "d", "type": "branch_summary", "summary": "earlier", "fromId": "x", "timestamp": "2026-01-01T00:00:00.000Z" });
        let converted = get_message_from_entry(&branch).expect("branch summary");
        assert_eq!(
            converted.get("role").and_then(Value::as_str),
            Some("branchSummary")
        );

        let compaction = json!({ "id": "e", "type": "compaction", "summary": "digest", "tokensBefore": 12, "timestamp": "2026-01-01T00:00:00.000Z" });
        let converted = get_message_from_entry(&compaction).expect("compaction summary");
        assert_eq!(
            converted.get("role").and_then(Value::as_str),
            Some("compactionSummary")
        );

        let label = json!({ "id": "f", "type": "label", "targetId": "a", "label": "x" });
        assert!(get_message_from_entry(&label).is_none());
    }

    #[test]
    fn preparation_walks_newest_first_and_keeps_chronological_order() {
        let entries = vec![
            message_entry("a", None, user("one")),
            message_entry("b", Some("a"), assistant("two")),
        ];
        let preparation = prepare_branch_entries(&entries, 0);
        assert_eq!(preparation.messages.len(), 2);
        assert_eq!(
            preparation.messages[0]
                .get("content")
                .and_then(Value::as_str),
            Some("one")
        );
        assert!(preparation.total_tokens > 0);
    }

    #[test]
    fn the_token_budget_drops_the_oldest_messages() {
        let entries = vec![
            message_entry("a", None, user(&"x".repeat(400))),
            message_entry("b", Some("a"), user("small")),
        ];
        let preparation = prepare_branch_entries(&entries, 10);
        assert_eq!(preparation.messages.len(), 1);
        assert_eq!(
            preparation.messages[0]
                .get("content")
                .and_then(Value::as_str),
            Some("small")
        );
    }

    #[test]
    fn file_operations_come_from_tool_calls_and_previous_summaries() {
        let entries = vec![
            json!({ "id": "s", "type": "branch_summary", "summary": "earlier", "fromId": "x", "timestamp": "2026-01-01T00:00:00.000Z",
                    "details": { "readFiles": ["/read"], "modifiedFiles": ["/modified"] } }),
            message_entry(
                "a",
                None,
                json!({ "role": "assistant", "content": [{ "type": "toolCall", "name": "read", "arguments": { "path": "/live" } }], "timestamp": 0 }),
            ),
        ];
        let preparation = prepare_branch_entries(&entries, 0);
        assert!(preparation.file_ops.read.contains("/read"));
        assert!(preparation.file_ops.read.contains("/live"));
        assert!(preparation.file_ops.edited.contains("/modified"));
    }

    #[test]
    fn a_compaction_summary_fits_even_when_it_exceeds_the_budget() {
        let entries = vec![
            json!({ "id": "c", "type": "compaction", "summary": &"y".repeat(400), "tokensBefore": 1, "timestamp": "2026-01-01T00:00:00.000Z" }),
        ];
        let preparation = prepare_branch_entries(&entries, 10);
        assert_eq!(preparation.messages.len(), 1);
        assert_eq!(
            preparation.messages[0].get("role").and_then(Value::as_str),
            Some("compactionSummary")
        );
    }

    #[test]
    fn the_preparation_carries_the_first_entry_id_and_a_zero_keep_budget() {
        let entries = vec![message_entry("first", None, user("hi"))];
        let preparation = prepare_branch_entries(&entries, 0);
        let compaction_preparation =
            create_branch_compaction_preparation(&entries, &preparation, 16_384);
        assert_eq!(compaction_preparation.first_kept_entry_id, "first");
        assert!(compaction_preparation.settings.enabled);
        assert_eq!(compaction_preparation.settings.reserve_tokens, 16_384);
        assert_eq!(compaction_preparation.settings.keep_recent_tokens, 0);
        assert!(!compaction_preparation.is_split_turn);
        assert_eq!(
            compaction_preparation.tokens_before,
            preparation.total_tokens
        );
    }

    #[test]
    fn collecting_without_a_previous_position_yields_nothing() {
        let session = SessionManager::in_memory("/tmp", None, Some(Vec::new()));
        let collected = collect_entries_for_branch_summary(&session, None, "target");
        assert!(collected.entries.is_empty());
        assert_eq!(collected.common_ancestor_id, None);
    }
}
