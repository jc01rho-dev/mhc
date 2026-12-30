use maho_core::compaction::compaction::estimate_tokens;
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
/// The CJK surcharge of a string, matching `maho_core::compaction::compaction::cjk_extra_chars`.
fn cjk_extra_chars(text: &str) -> usize {
    text.chars()
        .filter(|ch| {
            matches!(
                u32::from(*ch),
                0x1100..=0x11ff
                    | 0x2e80..=0x9fff
                    | 0xac00..=0xd7af
                    | 0xf900..=0xfaff
                    | 0xff00..=0xffef
                    | 0x20000..=0x2fa1f
            )
        })
        .map(|ch| ch.len_utf16() * 2)
        .sum()
}

/// senpi#9336: the CJK surcharge walks the provider-visible payload structurally instead of serializing it
/// to JSON, and skips an image block's base64 `data` (it carries no text density).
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
    // senpi#9012: only the provider-visible fields are charged, not local UI details metadata. Walked in
    // place: a projected copy of the message would duplicate every image payload.
    if let Some(fields) = maho_core::compaction::compaction::provider_visible_fields(message) {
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
    let boundary = last_user_like_index(messages);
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
const TRUNCATED_REQUEST_MIN_CHARS: usize = 200;

pub fn last_user_like_index(messages: &[Value]) -> usize {
    messages
        .iter()
        .rposition(|message| matches!(role(message), Some("user" | "bashExecution")))
        .unwrap_or(messages.len())
}

/// senpi `TRUNCATION_NOTE` (`/\n\n\[\.\.\. (\d+) more characters truncated\]$/`) and `Number(match[1])`.
fn earlier_cut(full_text: &str) -> Option<(&str, f64)> {
    let (text, note) = full_text.rsplit_once("\n\n[... ")?;
    let digits = note.strip_suffix(" more characters truncated]")?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| (text, maho_ai::utils::js::string_to_number(digits)))
}

/// The cuttable text of a request: a user message's text, or a shell command's output.
fn request_text(request: &Value) -> Option<String> {
    match role(request) {
        Some("bashExecution") => request["output"].as_str().map(str::to_owned),
        Some("user") => match &request["content"] {
            Value::String(text) => Some(text.clone()),
            Value::Array(blocks) => Some(
                blocks
                    .iter()
                    .map(|block| {
                        if block["type"] == "text" {
                            block["text"].as_str().unwrap_or_default()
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
    match role(request) {
        Some("bashExecution") => next["output"] = Value::String(text.to_owned()),
        Some("user") => next["content"] = Value::String(text.to_owned()),
        _ => {}
    }
    next
}

fn truncate_request_to_budget(messages: &[Value], target_tokens: u64) -> Option<Vec<Value>> {
    let index = last_user_like_index(messages);
    let request = messages.get(index)?;
    let full_text = request_text(request)?;
    let request_tokens = estimate_wire_tokens(request);
    if request_tokens <= target_tokens {
        return None;
    }
    let (text, already_cut) = earlier_cut(&full_text).unwrap_or((&full_text, 0.0));
    // JS measures/slices UTF-16 code units. A cut between a surrogate pair leaves a lone
    // surrogate in JS; it decodes to U+FFFD here, still one unit, so lengths and estimates match.
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= TRUNCATED_REQUEST_MIN_CHARS {
        return None;
    }
    let available = target_tokens
        .saturating_sub(estimate_total_tokens(messages).saturating_sub(request_tokens));
    let text_request = with_request_text(request, text);
    let text_tokens = estimate_wire_tokens(&text_request).max(1);
    let mut keep =
        (units.len().saturating_sub(1)).min(TRUNCATED_REQUEST_MIN_CHARS.max(
            ((units.len() as u128 * u128::from(available)) / u128::from(text_tokens)) as usize,
        ));
    loop {
        let truncated = with_request_text(
            request,
            &format!(
                "{}\n\n[... {} more characters truncated]",
                String::from_utf16_lossy(&units[..keep]),
                maho_ai::utils::js::number_to_string((units.len() - keep) as f64 + already_cut)
            ),
        );
        if estimate_wire_tokens(&truncated) <= available || keep <= TRUNCATED_REQUEST_MIN_CHARS {
            let mut result = messages.to_vec();
            result[index] = truncated;
            return Some(result);
        }
        keep = TRUNCATED_REQUEST_MIN_CHARS.max(keep * 4 / 5);
    }
}

fn prune_summarization_input_to_budget(messages: &[Value], target: u64) -> Vec<Value> {
    let pruned = prune_old_messages_to_budget(messages, target);
    let (tokens, initial_total) = estimate_all_wire_tokens(&pruned);
    if initial_total <= target {
        return pruned;
    }
    let mut total = initial_total;
    let boundary = last_user_like_index(&pruned);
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
    shrink_summarization_input_to_target(messages, target)
}
/// Drops whole messages until the input fits `target`, as a last resort.
pub fn shrink_summarization_input_to_target(messages: &[Value], target: u64) -> Option<Vec<Value>> {
    if messages.len() <= 1 {
        return truncate_request_to_budget(messages, target);
    }
    let shrunk = prune_summarization_input_to_budget(messages, target);
    if shrunk.len() < messages.len() {
        return Some(shrunk);
    }
    let boundary = last_user_like_index(messages);
    let remove = if boundary < messages.len() - 1 {
        boundary + 1
    } else {
        0
    };
    Some(
        messages
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != remove)
            .map(|(_, message)| message.clone())
            .collect(),
    )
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
    fn oversized_request_fits_and_retry_folds_truncation_note() {
        let messages = vec![json!({"role":"user","content":"x".repeat(40000),"timestamp":1})];
        let bounded = bound_summarization_input(&messages, 8000, 100);
        assert!(estimate_total_tokens(&bounded) <= 4700);
        let text = bounded[0]["content"].as_str().expect("text");
        assert!(text.starts_with(&"x".repeat(200)));
        assert!(text.ends_with(" more characters truncated]"));
        let retry =
            shrink_summarization_input_for_overflow_retry(&bounded, 8000, 100).expect("cut");
        let text = retry[0]["content"].as_str().expect("text");
        assert_eq!(text.matches("more characters truncated]").count(), 1);
        assert!(estimate_total_tokens(&retry) < estimate_total_tokens(&bounded));
        assert_eq!(
            messages[0]["content"].as_str().expect("original").len(),
            40000
        );
    }
    #[test]
    fn minimum_prefix_survives_and_images_do_not_deepen_cut() {
        let request = json!({"role":"user","content":"a".repeat(40000)});
        let image = json!({"role":"user","content":[{"type":"text","text":"a".repeat(40000)},{"type":"image","data":"z".repeat(1000000)}]});
        let text = bound_summarization_input(&[request], 8000, 100);
        let image = bound_summarization_input(&[image], 8000, 100);
        let text_content = text[0]["content"].as_str().expect("text");
        let image_content = image[0]["content"].as_str().expect("text");
        assert!(text_content.len().abs_diff(image_content.len()) <= 2);
        let minimum = truncate_request_to_budget(&text, 0).expect("cut");
        assert!(
            minimum[0]["content"]
                .as_str()
                .expect("content")
                .starts_with(&"a".repeat(200))
        );
        assert!(
            truncate_request_to_budget(&[json!({"role":"user","content":"a".repeat(200)})], 0)
                .is_none()
        );
    }
    #[test]
    fn signed_count_is_not_an_earlier_truncation_note() {
        // senpi's `(\d+)` rejects "+5": the whole note stays part of the request text.
        assert_eq!(earlier_cut("x\n\n[... +5 more characters truncated]"), None);
        assert_eq!(
            earlier_cut("x\n\n[... 5 more characters truncated]"),
            Some(("x", 5.0))
        );
        let messages = vec![
            json!({"role":"user","content":format!("{}\n\n[... +5 more characters truncated]","x".repeat(40000)),"timestamp":1}),
        ];
        let bounded = bound_summarization_input(&messages, 8000, 100);
        let text = bounded[0]["content"].as_str().expect("text");
        assert_eq!(text.encode_utf16().count(), 3801);
        assert!(text.ends_with("x\n\n[... 36274 more characters truncated]"));
    }
    #[test]
    fn astral_request_cut_keeps_upstream_unit_counts() {
        let messages =
            vec![json!({"role":"user","content":"\u{1f600}".repeat(20000),"timestamp":1})];
        let bounded = bound_summarization_input(&messages, 8000, 101);
        let text = bounded[0]["content"].as_str().expect("text");
        assert_eq!(text.encode_utf16().count(), 15075);
        assert!(text.ends_with("\u{1f600}\n\n[... 24964 more characters truncated]"));
    }
    #[test]
    fn last_turn_tool_steps_are_removed_as_pairs_but_request_is_kept() {
        let messages = vec![
            json!({"role":"user","content":"request"}),
            json!({"role":"assistant","content":[{"type":"toolCall","id":"a","arguments":{}}]}),
            json!({"role":"toolResult","toolCallId":"a","content":"x".repeat(40000)}),
        ];
        assert_eq!(bound_summarization_input(&messages, 8000, 0), messages[..1]);
        let custom = vec![json!({"role":"custom","content":"x".repeat(40000)})];
        assert_eq!(bound_summarization_input(&custom, 8000, 0), custom);
    }
    #[test]
    fn a_shell_output_request_is_cut_and_keeps_its_command() {
        let request = json!({"role":"bashExecution","command":"cat huge.log","output":format!("log {}","z".repeat(200_000)),"exitCode":0,"timestamp":0});
        let bounded = bound_summarization_input(std::slice::from_ref(&request), 8000, 100);
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0]["role"], "bashExecution");
        assert_eq!(bounded[0]["command"], "cat huge.log");
        let output = bounded[0]["output"].as_str().expect("output");
        assert!(output.starts_with("log z"));
        assert!(output.ends_with(" more characters truncated]"));
        assert!(estimate_total_tokens(&bounded) <= summarization_history_budget(8000, 100));
    }
}
