//! Port of senpi `packages/coding-agent/src/core/compaction/summarization-input-text.ts`.

use serde_json::Value;

use super::overflow_retry::is_summarization_input_of;
use super::utils::serialize_conversation;
use crate::messages::convert_to_llm;

fn omitted_marker(count: usize) -> String {
    format!("<omitted-history messages=\"{count}\" />")
}

fn flush_run(run: &mut Vec<Value>, parts: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }
    let text = serialize_conversation(&convert_to_llm(run));
    if !text.is_empty() {
        parts.push(text);
    }
    run.clear();
}

/// Serializes the bounded summary input `kept`, taken from `source` in order, with a marker at each place messages
/// were left out (senpi#4079). The bound drops old history before the latest request and, inside one long turn, the
/// turn's oldest tool steps after it, so one marker at the start would misplace the second gap. A request the bound
/// cut stands at the place of the message it was cut from.
pub fn serialize_summarization_input(source: &[Value], kept: &[Value]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut run: Vec<Value> = Vec::new();
    let mut omitted = 0usize;
    let mut next = 0usize;
    for message in source {
        match kept.get(next) {
            Some(candidate) if is_summarization_input_of(candidate, message) => {
                if omitted > 0 {
                    flush_run(&mut run, &mut parts);
                    parts.push(omitted_marker(omitted));
                    omitted = 0;
                }
                run.push(candidate.clone());
                next += 1;
            }
            _ => omitted += 1,
        }
    }
    flush_run(&mut run, &mut parts);
    if omitted > 0 {
        parts.push(omitted_marker(omitted));
    }
    parts.join("\n\n")
}
