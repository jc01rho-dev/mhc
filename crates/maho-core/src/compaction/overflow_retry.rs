use super::compaction::{cjk_extra_chars, estimate_tokens};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
pub const MAX_SUMMARIZATION_OVERFLOW_RETRIES: u32 = 3;
pub const SUMMARIZATION_OVERFLOW_TOTAL_BUDGET_MS: f64 = 240000.0;
pub const SUMMARIZATION_INPUT_BUDGET_RATIO: f64 = 0.6;
#[derive(Debug)]
pub struct SummarizationOverflowExhaustedError {
    pub attempts: u32,
    pub elapsed_ms: f64,
}
impl std::fmt::Display for SummarizationOverflowExhaustedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Compaction summary request exceeded the context window after {} overflow {} over {}s",
            self.attempts,
            if self.attempts == 1 {
                "retry"
            } else {
                "retries"
            },
            (self.elapsed_ms / 1000.0).round()
        )
    }
}
impl std::error::Error for SummarizationOverflowExhaustedError {}

/// Whether `message` is the text [`SummarizationOverflowExhaustedError`] renders, so a caller that only
/// sees the string (compaction execution, senpi#9308) can tell an exhausted overflow retry from an
/// ordinary provider failure.
pub fn is_summarization_overflow_exhausted(message: &str) -> bool {
    message.starts_with("Compaction summary request exceeded the context window after ")
}
/// senpi#9336: the CJK surcharge walks the provider-visible payload structurally instead of serializing it
/// to JSON, and skips an image block's base64 `data` (it carries no text density), so estimating a history
/// of multi-megabyte images never copies those payloads. The strings visited are the same ones a serialized
/// JSON scan would charge: message field values and every nested object key.
fn snapshot_value_cjk(value: &Value, content_block: bool, out: &mut usize) {
    match value {
        Value::String(text) => *out += cjk_extra_chars(text),
        Value::Array(items) => {
            for item in items {
                snapshot_value_cjk(item, false, out);
            }
        }
        Value::Object(map) => {
            let image_block =
                content_block && map.get("type").and_then(Value::as_str) == Some("image");
            for (key, property) in map {
                if image_block && key == "data" && property.is_string() {
                    continue;
                }
                *out += cjk_extra_chars(key);
                snapshot_value_cjk(property, false, out);
            }
        }
        _ => {}
    }
}

fn charge_field_cjk(key: &str, value: &Value, out: &mut usize) {
    *out += cjk_extra_chars(key);
    if key == "content"
        && let Value::Array(blocks) = value
    {
        for block in blocks {
            snapshot_value_cjk(block, true, out);
        }
    } else {
        snapshot_value_cjk(value, false, out);
    }
}

fn estimate_wire_tokens(message: &Value) -> u64 {
    let base = estimate_tokens(message);
    let mut extra = 0usize;
    // Walked in place: a projected copy of the message would duplicate every image payload.
    if let Some(fields) = super::compaction::provider_visible_fields(message) {
        for &field in fields {
            if let Some(value) = message.get(field) {
                charge_field_cjk(field, value, &mut extra);
            }
        }
    } else if let Value::Object(map) = message {
        for (key, value) in map {
            charge_field_cjk(key, value, &mut extra);
        }
    }
    base.saturating_add(u64::try_from(extra.div_ceil(4)).unwrap_or(u64::MAX))
}

/// Tokens of text exactly as it is sent (a serialized summary input): chars/4 plus the same CJK correction as the
/// per-message estimate, so a fit check and the bound agree on CJK-heavy input (senpi#4079).
pub fn estimate_serialized_tokens(text: &str) -> u64 {
    u64::try_from((text.encode_utf16().count() + cjk_extra_chars(text)).div_ceil(4))
        .unwrap_or(u64::MAX)
}

/// A request the bound cut carries the fingerprint of the message it was cut from. A pruning pass changes array
/// positions and a JSON value has no identity, so the origin is tracked by content (FNV-1a over the message JSON)
/// where senpi keeps a `WeakMap` from the cut copy to its source (senpi#4079).
const TRUNCATED_FROM_HASH_KEY: &str = "_cutFromHash";

fn message_fingerprint(message: &Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in serde_json::to_string(message).unwrap_or_default().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Whether `kept`, an element of a bounded summary input, is `source` itself or the copy of it the bound cut
/// (senpi `summarizationInputOrigin(kept) === source`).
pub fn is_summarization_input_of(kept: &Value, source: &Value) -> bool {
    match kept.get(TRUNCATED_FROM_HASH_KEY).and_then(Value::as_str) {
        Some(origin) => origin == message_fingerprint(source),
        None => kept == source,
    }
}
pub fn estimate_total_tokens(messages: &[Value]) -> u64 {
    messages.iter().map(estimate_wire_tokens).sum()
}
fn role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}
fn tool_call_ids(message: &Value) -> HashSet<&str> {
    if role(message) != Some("assistant") {
        return HashSet::new();
    }
    message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
        .filter_map(|block| block.get("id").and_then(Value::as_str))
        .collect()
}
fn estimate_all_wire_tokens(messages: &[Value]) -> (Vec<u64>, u64) {
    let mut tokens = Vec::with_capacity(messages.len());
    let mut total = 0u64;
    for message in messages {
        let count = estimate_wire_tokens(message);
        tokens.push(count);
        total = total.saturating_add(count);
    }
    (tokens, total)
}

fn index_tool_results(messages: &[Value]) -> HashMap<String, Vec<usize>> {
    let mut results_by_id: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        if role(message) != Some("toolResult") {
            continue;
        }
        let Some(id) = message.get("toolCallId").and_then(Value::as_str) else {
            continue;
        };
        results_by_id.entry(id.to_owned()).or_default().push(index);
    }
    results_by_id
}

/// Removes one assistant tool call and every live matching tool result, returning its token cost.
fn remove_assistant_tool_pair(
    messages: &[Value],
    tokens: &[u64],
    alive: &mut [bool],
    assistant_index: usize,
    results_by_id: &HashMap<String, Vec<usize>>,
) -> u64 {
    alive[assistant_index] = false;
    let mut removed = tokens[assistant_index];
    for id in tool_call_ids(&messages[assistant_index]) {
        let Some(results) = results_by_id.get(id) else {
            continue;
        };
        for &result_index in results {
            if !alive[result_index] {
                continue;
            }
            alive[result_index] = false;
            removed = removed.saturating_add(tokens[result_index]);
        }
    }
    removed
}

fn collect_alive(messages: &[Value], alive: &[bool], skip: usize) -> Vec<Value> {
    let mut kept = Vec::with_capacity(messages.len());
    let mut skipped = 0usize;
    for (index, message) in messages.iter().enumerate() {
        if !alive[index] {
            continue;
        }
        if skipped < skip {
            skipped += 1;
            continue;
        }
        kept.push(message.clone());
    }
    kept
}

/// senpi#9336: one forward pass removes the same oldest tool groups the restarting scan did, without
/// recounting the history per removed group.
pub fn prune_old_messages_to_budget(messages: &[Value], target_tokens: u64) -> Vec<Value> {
    let (tokens, initial_total) = estimate_all_wire_tokens(messages);
    if initial_total <= target_tokens {
        return messages.to_vec();
    }
    let mut total = initial_total;
    let boundary = last_user_like(messages);
    let mut alive = vec![true; messages.len()];
    let results_by_id = index_tool_results(messages);
    let mut removed = false;
    for index in 0..boundary {
        if total <= target_tokens {
            break;
        }
        if !alive[index] {
            continue;
        }
        let message = &messages[index];
        if !tool_call_ids(message).is_empty() {
            total = total.saturating_sub(remove_assistant_tool_pair(
                messages,
                &tokens,
                &mut alive,
                index,
                &results_by_id,
            ));
            removed = true;
        } else if role(message) == Some("toolResult") {
            alive[index] = false;
            removed = true;
            total = total.saturating_sub(tokens[index]);
        }
    }
    if total <= target_tokens {
        return if removed {
            collect_alive(messages, &alive, 0)
        } else {
            messages.to_vec()
        };
    }
    // No old tool groups remain. Removing a plain prefix cannot expose another group.
    let mut cut = 0usize;
    for index in 0..boundary {
        if total <= target_tokens {
            break;
        }
        if !alive[index] {
            continue;
        }
        total = total.saturating_sub(tokens[index]);
        cut += 1;
    }
    if cut == 0 && !removed {
        return messages.to_vec();
    }
    collect_alive(messages, &alive, cut)
}
pub fn summarization_history_budget(context_window: u64, prompt_tokens: u64) -> u64 {
    context_window
        .saturating_mul(3)
        .div_euclid(5)
        .saturating_sub(prompt_tokens)
        .max(256)
}
fn last_user_like(messages: &[Value]) -> usize {
    messages
        .iter()
        .rposition(|message| matches!(role(message), Some("user" | "bashExecution")))
        .unwrap_or(messages.len())
}
fn prune_summarization_input_to_budget(messages: &[Value], target: u64) -> Vec<Value> {
    let pruned = prune_old_messages_to_budget(messages, target);
    let (tokens, initial_total) = estimate_all_wire_tokens(&pruned);
    if initial_total <= target {
        return pruned;
    }
    let mut total = initial_total;
    let boundary = last_user_like(&pruned);
    let mut alive = vec![true; pruned.len()];
    let results_by_id = index_tool_results(&pruned);
    let mut removed = false;
    for index in boundary.saturating_add(1)..pruned.len() {
        if total <= target {
            break;
        }
        let message = &pruned[index];
        if tool_call_ids(message).is_empty() {
            continue;
        }
        total = total.saturating_sub(remove_assistant_tool_pair(
            &pruned,
            &tokens,
            &mut alive,
            index,
            &results_by_id,
        ));
        removed = true;
    }
    if removed {
        collect_alive(&pruned, &alive, 0)
    } else {
        pruned
    }
}
/// The cuttable text of a request: a user message's text, or a shell command's output.
fn request_text(request: &Value) -> Option<String> {
    match role(request) {
        Some("bashExecution") => request.get("output")?.as_str().map(str::to_owned),
        Some("user") => match request.get("content")? {
            Value::String(text) => Some(text.clone()),
            Value::Array(blocks) => Some(
                blocks
                    .iter()
                    .map(|block| {
                        if block.get("type").and_then(Value::as_str) == Some("text") {
                            block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                        } else {
                            ""
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        },
        _ => None,
    }
}

/// `request` with its cuttable text replaced; a shell command keeps its command line.
fn with_request_text(request: &Value, text: &str) -> Value {
    let mut next = request.clone();
    match role(&next) {
        Some("bashExecution") => {
            next["output"] = Value::String(text.to_owned());
        }
        Some("user") => {
            next["content"] = Value::String(text.to_owned());
        }
        _ => {}
    }
    next
}

fn truncate_request_to_budget(messages: &[Value], target: u64) -> Option<Vec<Value>> {
    let index = last_user_like(messages);
    let request = messages.get(index)?;
    let full = request_text(request)?;
    if estimate_wire_tokens(request) <= target {
        return None;
    }
    let mut text = full.as_str();
    let mut already_cut = 0;
    if let Some((prefix, suffix)) = full.rsplit_once("\n\n[... ")
        && let Some(count) = suffix
            .strip_suffix(" more characters truncated]")
            .and_then(|count| count.parse::<usize>().ok())
    {
        text = prefix;
        already_cut = count;
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 200 {
        return None;
    }
    let available = target.saturating_sub(
        estimate_total_tokens(messages).saturating_sub(estimate_wire_tokens(request)),
    );
    let plain = with_request_text(request, text);
    let mut keep = (chars.len() as u64 * available / estimate_wire_tokens(&plain).max(1))
        .max(200)
        .min(chars.len() as u64 - 1) as usize;
    loop {
        let mut truncated = with_request_text(
            request,
            &format!(
                "{}\n\n[... {} more characters truncated]",
                chars[..keep].iter().collect::<String>(),
                chars.len() - keep + already_cut
            ),
        );
        let origin_hash = request
            .get(TRUNCATED_FROM_HASH_KEY)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| message_fingerprint(request));
        truncated[TRUNCATED_FROM_HASH_KEY] = Value::String(origin_hash);
        if estimate_wire_tokens(&truncated) <= available || keep <= 200 {
            let mut next = messages.to_vec();
            next[index] = truncated;
            return Some(next);
        }
        keep = (keep * 4 / 5).max(200);
    }
}
pub fn bound_summarization_input(
    messages: &[Value],
    context_window: u64,
    prompt_tokens: u64,
) -> Vec<Value> {
    let budget = summarization_history_budget(context_window, prompt_tokens);
    let pruned = prune_summarization_input_to_budget(messages, budget);
    if pruned.is_empty() {
        return messages.last().cloned().into_iter().collect();
    }
    if estimate_total_tokens(&pruned) <= budget {
        return pruned;
    }
    truncate_request_to_budget(&pruned, budget).unwrap_or(pruned)
}
pub fn shrink_summarization_input_for_overflow_retry(
    messages: &[Value],
    context_window: u64,
    prompt_tokens: u64,
) -> Option<Vec<Value>> {
    let target = (estimate_total_tokens(messages) / 2)
        .min(summarization_history_budget(context_window, prompt_tokens));
    if messages.len() <= 1 {
        return truncate_request_to_budget(messages, target);
    }
    let shrunk = prune_summarization_input_to_budget(messages, target);
    if shrunk.len() < messages.len() {
        return Some(shrunk);
    }
    let boundary = last_user_like(messages);
    if boundary < messages.len() - 1 {
        return Some(
            messages
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != boundary + 1)
                .map(|(_, message)| message.clone())
                .collect(),
        );
    }
    Some(messages[1..].to_vec())
}
pub fn allow_overflow_retry(attempts: u32, elapsed_ms: f64) -> bool {
    attempts < MAX_SUMMARIZATION_OVERFLOW_RETRIES
        && elapsed_ms < SUMMARIZATION_OVERFLOW_TOTAL_BUDGET_MS
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn retry_attempts_and_elapsed_budget_are_bounded() {
        assert!(allow_overflow_retry(2, 239999.0));
        assert!(!allow_overflow_retry(3, 0.0));
        assert!(!allow_overflow_retry(0, 240000.0));
    }
    #[test]
    fn history_budget_leaves_prompt_room_and_floor() {
        assert_eq!(summarization_history_budget(8000, 1000), 3800);
        assert_eq!(summarization_history_budget(100, 1000), 256);
    }
    #[test]
    fn old_tool_pairs_are_removed_together() {
        let messages = [
            json!({"role":"assistant","content":[{"type":"toolCall","id":"old","name":"bash","arguments":{}}]}),
            json!({"role":"toolResult","toolCallId":"old","content":[{"type":"text","text":"x".repeat(4000)}]}),
            json!({"role":"user","content":"latest"}),
        ];
        let pruned = prune_old_messages_to_budget(&messages, 10);
        assert_eq!(pruned, vec![messages[2].clone()]);
    }
    #[test]
    fn last_user_and_current_turn_are_preserved() {
        let messages = [
            json!({"role":"user","content":"x".repeat(4000)}),
            json!({"role":"assistant","content":[{"type":"text","text":"y".repeat(4000)}]}),
        ];
        assert_eq!(prune_old_messages_to_budget(&messages, 1), messages);
    }
    #[test]
    fn oversized_input_is_presized() {
        let messages:Vec<_>=(0..40).map(|index|json!({"role":"assistant","content":[{"type":"text","text":format!("history-{index} {}","x".repeat(1200))}]})).collect();
        let bounded = bound_summarization_input(&messages, 8000, 100);
        assert!(estimate_total_tokens(&bounded) <= 4700);
        assert!(bounded.len() < messages.len());
    }
    #[test]
    fn retry_shrinks_geometrically() {
        let messages: Vec<_> = (0..40)
            .map(
                |_| json!({"role":"assistant","content":[{"type":"text","text":"x".repeat(1200)}]}),
            )
            .collect();
        let bounded = bound_summarization_input(&messages, 8000, 100);
        let shrunk =
            shrink_summarization_input_for_overflow_retry(&bounded, 8000, 100).expect("shrink");
        assert!(shrunk.len() <= bounded.len().div_ceil(2));
    }
    #[test]
    fn unprunable_current_turn_still_changes_retry() {
        let messages = [
            json!({"role":"user","content":"latest"}),
            json!({"role":"assistant","content":[{"type":"text","text":"answer"}]}),
        ];
        assert_eq!(
            shrink_summarization_input_for_overflow_retry(&messages, 8000, 0),
            Some(vec![messages[0].clone()])
        );
    }
    #[test]
    fn one_message_cannot_shrink() {
        assert!(
            shrink_summarization_input_for_overflow_retry(
                &[json!({"role":"user","content":"only"})],
                8000,
                0
            )
            .is_none()
        );
    }
    // senpi#9012: the wire CJK surcharge follows provider-visible fields, never local UI details.
    #[test]
    fn non_wire_details_do_not_pay_the_cjk_surcharge() {
        let base = json!({"role":"user","content":"\u{d55c}\u{ae00}","timestamp":0});
        let with_details = json!({"role":"user","content":"한글","details":{"note":"\u{6f22}\u{5b57}"},"timestamp":0});
        assert_eq!(estimate_total_tokens(std::slice::from_ref(&base)), 2);
        assert_eq!(
            estimate_total_tokens(std::slice::from_ref(&with_details)),
            2
        );
        let content_cjk = json!({"role":"user","content":"\u{d55c}\u{ae00}\u{6f22}\u{5b57}","details":{"note":"x".repeat(100)},"timestamp":0});
        assert_eq!(estimate_total_tokens(&[content_cjk]), 3);
    }
    #[test]
    fn cjk_density_is_charged_in_wire_fields() {
        let ascii = json!({"role":"user","content":"x".repeat(100)});
        let cjk = json!({"role":"user","content":"\u{ac00}".repeat(100)});
        assert_eq!(estimate_total_tokens(&[ascii]), 25);
        assert_eq!(estimate_total_tokens(&[cjk]), 75);
    }
    #[test]
    fn bash_execution_output_is_cut_like_a_user_request() {
        let request = json!({"role":"bashExecution","command":"cat huge.log","output":format!("log {}","z".repeat(200_000)),"exitCode":0,"timestamp":0});
        let bounded = bound_summarization_input(std::slice::from_ref(&request), 8000, 100);
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0]["role"], "bashExecution");
        assert_eq!(bounded[0]["command"], "cat huge.log");
        let output = bounded[0]["output"].as_str().expect("output");
        assert!(output.starts_with("log z"), "output was cut");
        assert!(output.ends_with(" more characters truncated]"));
        assert!(estimate_total_tokens(&bounded) <= summarization_history_budget(8000, 100));
    }
    // senpi#9336: several old tool groups leave in one forward pass, keeping later ones until needed.
    #[test]
    fn several_old_tool_pairs_are_removed_in_one_pass() {
        let messages = [
            json!({"role":"assistant","content":[{"type":"toolCall","id":"one","name":"bash","arguments":{}}]}),
            json!({"role":"toolResult","toolCallId":"one","content":[{"type":"text","text":"a".repeat(4000)}]}),
            json!({"role":"assistant","content":[{"type":"toolCall","id":"two","name":"bash","arguments":{}}]}),
            json!({"role":"toolResult","toolCallId":"two","content":[{"type":"text","text":"b".repeat(4000)}]}),
            json!({"role":"user","content":"latest"}),
        ];
        let total = estimate_total_tokens(&messages);
        let first_pair = estimate_wire_tokens(&messages[0]) + estimate_wire_tokens(&messages[1]);
        let kept = prune_old_messages_to_budget(&messages, total - first_pair);
        assert_eq!(kept, messages[2..].to_vec());
        let all_gone = prune_old_messages_to_budget(&messages, 10);
        assert_eq!(all_gone, vec![messages[4].clone()]);
    }
    // senpi#9336: an image block's base64 `data` is not scanned for CJK density.
    #[test]
    fn image_block_data_does_not_pay_the_cjk_surcharge() {
        let ascii_data = json!({"role":"user","content":[{"type":"image","data":"x".repeat(4000),"mimeType":"image/png"},{"type":"text","text":"hi"}]});
        let cjk_data = json!({"role":"user","content":[{"type":"image","data":"\u{ac00}".repeat(4000),"mimeType":"image/png"},{"type":"text","text":"hi"}]});
        assert_eq!(
            estimate_wire_tokens(&ascii_data),
            estimate_wire_tokens(&cjk_data)
        );
    }
    #[test]
    fn exhausted_overflow_retry_message_is_recognized() {
        assert!(is_summarization_overflow_exhausted(
            "Compaction summary request exceeded the context window after 3 overflow retries over 1s"
        ));
        assert!(!is_summarization_overflow_exhausted(
            "Compaction failed: provider returned 503"
        ));
    }
    #[test]
    fn serialized_tokens_weigh_cjk_like_the_bound() {
        let korean = "\u{ac00}".repeat(400);
        let ascii = "x".repeat(400);
        assert_eq!(estimate_serialized_tokens(&ascii), 100);
        assert!(estimate_serialized_tokens(&korean) > estimate_serialized_tokens(&ascii) * 2);
    }
}
