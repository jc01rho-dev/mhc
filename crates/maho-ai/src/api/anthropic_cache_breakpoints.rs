//! Port of senpi packages/ai/src/api/anthropic-cache-breakpoints.ts.
//!
//! The Messages API refuses a request whose blocks carry more than four `cache_control` markers
//! (senpi#8628), so every builder that sets `cache_control` ends with [`cap_cache_breakpoints`].

use serde_json::{Map, Value};

/// The Messages API's breakpoint limit for one request.
pub const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;

/// Which part of the request a marked block lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Region {
    System,
    Tools,
    Messages,
}

/// A marked block: the region plus the JSON pointer that reaches it from the request root.
type MarkedPath = (Region, String);

fn is_marked(block: &Value) -> bool {
    block
        .get("cache_control")
        .is_some_and(|cache_control| !cache_control.is_null())
}

fn collect_marked(region: Region, blocks: &[Value], pointer: &str, marked: &mut Vec<MarkedPath>) {
    for (index, block) in blocks.iter().enumerate() {
        let block_pointer = format!("{pointer}/{index}");
        if is_marked(block) {
            marked.push((region, block_pointer.clone()));
        }
        // A tool result carries its blocks one level down (`content` of a `tool_result`).
        if let Some(nested) = block.get("content").and_then(Value::as_array) {
            collect_marked(region, nested, &format!("{block_pointer}/content"), marked);
        }
    }
}

fn marked_blocks(blocks: &[Value], pointer: &str) -> Vec<MarkedPath> {
    let mut marked = Vec::new();
    collect_marked(Region::Messages, blocks, pointer, &mut marked);
    marked
}

/// Every marked block, most valuable first: the system prompt and the tool definitions (a prefix
/// other sessions share), then the turns from the newest back, because the latest checkpoint is
/// what the next request reads.
fn markers_by_value(request: &Map<String, Value>) -> Vec<MarkedPath> {
    let mut ordered: Vec<MarkedPath> = Vec::new();
    if let Some(system) = request.get("system").and_then(Value::as_array) {
        collect_marked(Region::System, system, "/system", &mut ordered);
    }
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        collect_marked(Region::Tools, tools, "/tools", &mut ordered);
    }
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for (index, message) in messages.iter().enumerate().rev() {
        let blocks = message
            .get("content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut message_marked = marked_blocks(blocks, &format!("/messages/{index}/content"));
        message_marked.reverse();
        ordered.extend(message_marked);
    }
    ordered
}

/// How many `cache_control` markers one request carries, counting the blocks nested in a tool
/// result.
pub fn count_cache_breakpoints(request: &Map<String, Value>) -> usize {
    markers_by_value(request).len()
}

/// Keeps a request within the API's breakpoint limit: past the limit, the oldest turn markers are
/// dropped first, so the system, tools and the latest checkpoints stay.
pub fn cap_cache_breakpoints(request: &mut Map<String, Value>) {
    let surplus: Vec<MarkedPath> = markers_by_value(request)
        .into_iter()
        .skip(MAX_ANTHROPIC_CACHE_BREAKPOINTS)
        .collect();
    if surplus.is_empty() {
        return;
    }
    let mut root = Value::Object(std::mem::take(request));
    for (_, pointer) in surplus {
        if let Some(block) = root.pointer_mut(&pointer).and_then(Value::as_object_mut) {
            block.remove("cache_control");
        }
    }
    if let Value::Object(capped) = root {
        *request = capped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> Map<String, Value> {
        let marker = json!({"type":"ephemeral"});
        json!({
            "system": [{"type": "text", "text": "SYSTEM", "cache_control": marker}],
            "tools": [{"name": "read", "cache_control": marker}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "oldest", "cache_control": marker}]},
                {"role": "assistant", "content": [{"type": "text", "text": "older", "cache_control": marker}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "r", "cache_control": marker}]}]},
                {"role": "user", "content": [{"type": "text", "text": "latest", "cache_control": marker}]}
            ]
        })
        .as_object()
        .expect("request object")
        .clone()
    }

    /// `anthropic-cache-breakpoints.test.ts`: counts markers on system, tools, turns and inside
    /// tool results.
    #[test]
    fn counts_markers_on_system_tools_turns_and_inside_tool_results() {
        assert_eq!(count_cache_breakpoints(&request()), 6);
    }

    /// `anthropic-cache-breakpoints.test.ts`: drops the oldest turn markers first and keeps
    /// system, tools and the latest checkpoints.
    #[test]
    fn drops_the_oldest_turn_markers_first_and_keeps_the_latest_checkpoints() {
        let mut capped = request();
        cap_cache_breakpoints(&mut capped);

        assert_eq!(
            count_cache_breakpoints(&capped),
            MAX_ANTHROPIC_CACHE_BREAKPOINTS
        );
        assert!(capped["system"][0].get("cache_control").is_some());
        assert!(capped["tools"][0].get("cache_control").is_some());
        assert!(
            capped["messages"][3]["content"][0]
                .get("cache_control")
                .is_some()
        );
        assert!(capped["messages"][2].to_string().contains("cache_control"));
        assert!(
            capped["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert!(
            capped["messages"][1]["content"][0]
                .get("cache_control")
                .is_none()
        );
    }

    /// `anthropic-cache-breakpoints.test.ts`: leaves a request within the limit unchanged.
    #[test]
    fn leaves_a_request_within_the_limit_unchanged() {
        let within: Map<String, Value> = json!({
            "system": "SYSTEM",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "q", "cache_control": {"type": "ephemeral"}}]}]
        })
        .as_object()
        .expect("request object")
        .clone();
        let before = Value::Object(within.clone());
        let mut capped = within;
        cap_cache_breakpoints(&mut capped);
        assert_eq!(Value::Object(capped), before);
    }
}
