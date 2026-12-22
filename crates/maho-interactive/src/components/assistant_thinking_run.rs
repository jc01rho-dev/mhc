//! Port of senpi `packages/coding-agent/src/modes/interactive/components/assistant-thinking-run.ts`.
//!
//! Adjacent thinking blocks share one clock so the transcript shows one heading for a reasoning
//! stretch and leaves sub-second stretches out of the heading row (senpi#16798).

use serde_json::Value;

/// Adjacent thinking blocks share one clock, including timed blocks with no visible text.
#[derive(Debug, Clone, PartialEq)]
pub struct ThinkingRun {
    /// Index of the first block after the run.
    pub next: usize,
    pub body: String,
    pub active: bool,
    pub duration: Option<f64>,
    /// Finished in under a second: drawn without a duration heading and may sit inside a text run.
    pub compact: bool,
}

pub fn read_thinking_run(content: &[Value], start: usize) -> ThinkingRun {
    let mut bodies: Vec<&str> = Vec::new();
    let mut first = f64::INFINITY;
    let mut last = f64::NEG_INFINITY;
    let mut active = false;
    let mut next = start;
    while let Some(block) = content.get(next).filter(|b| b["type"] == "thinking") {
        next += 1;
        let body = block["thinking"].as_str().unwrap_or_default().trim();
        if !body.is_empty() {
            bodies.push(body);
        }
        let Some(started) = block["startedAt"].as_f64() else {
            continue;
        };
        first = first.min(started);
        match block["endedAt"].as_f64() {
            Some(ended) => last = last.max(ended),
            None => active = true,
        }
    }
    let duration = (!active && first.is_finite()).then(|| (last - first).max(0.));
    ThinkingRun {
        next,
        body: bodies.join("\n\n"),
        active,
        duration,
        compact: duration.is_some_and(|d| d < 1000.),
    }
}
