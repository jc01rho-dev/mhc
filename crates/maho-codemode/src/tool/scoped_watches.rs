use super::tool_result_marshal::tool_result_is_error;
use crate::{bridge::reserved::SCOPE_MONITOR_OP, bridges::output_bridge::OutputExecuteTool};
use maho_ext_api::{AgentToolResult, ContentBlock, ExecuteToolOptions};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const ENDED_WATCH_PREFIX: &str = "No terminal session found with id";

/// The watches a JS cell's `scope().monitor()` still holds. A stopped or timed-out cell cannot call tools any more,
/// so its scope cannot stop them; the host does, when the cell settles without an ok result.
#[derive(Default)]
pub struct ScopedWatches {
    held: BTreeSet<String>,
}

impl ScopedWatches {
    /// Consumes a kernel message that is a scope-monitor report; false for every other message.
    pub fn observe(&mut self, message: &Value) -> bool {
        let event = &message["event"];
        if message["type"] != "status" || event["op"] != SCOPE_MONITOR_OP {
            return false;
        }
        if let Some(bash_id) = event["bashId"].as_str() {
            if event["held"] == true {
                self.held.insert(bash_id.to_owned());
            } else {
                self.held.remove(bash_id);
            }
        }
        true
    }

    /// Stops every held watch and returns one line per watch that would not stop.
    pub async fn stop_held(&mut self, executor: &dyn OutputExecuteTool) -> Vec<String> {
        let mut failures = Vec::new();
        for bash_id in std::mem::take(&mut self.held) {
            let failure = match executor
                .execute_tool(
                    "kill_bash",
                    json!({"bash_id": bash_id}),
                    ExecuteToolOptions::default(),
                )
                .await
            {
                Ok(result) if result.is_error == Some(true) || tool_result_is_error(&result) => {
                    result_text(&result)
                }
                Ok(_) => continue,
                Err(error) => error.to_string(),
            };
            if !failure.starts_with(ENDED_WATCH_PREFIX) {
                failures.push(format!("scoped watch {bash_id} did not stop: {failure}"));
            }
        }
        failures
    }
}

fn result_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|part| match part {
            ContentBlock::Text(content) => Some(content.text.as_str()),
            _ => None,
        })
        .collect()
}
