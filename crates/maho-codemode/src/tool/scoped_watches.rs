use super::{
    cell_handler::PendingCellToolCall, nested_tool_deadline::with_nested_tool_deadline,
    tool_result_marshal::tool_result_is_error,
};
use crate::{bridge::reserved::SCOPE_MONITOR_OP, bridges::output_bridge::OutputExecuteTool};
use maho_ai::utils::abort::AbortController;
use maho_ext_api::{AgentToolResult, ContentBlock, ExecuteToolOptions};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use tokio::task::JoinHandle;

const ENDED_WATCH_PREFIX: &str = "No terminal session found with id";
pub(super) const WATCH_CALL_TIMEOUT_MS: u64 = 5_000;

/// Shared with the supervisor so a panicking cell cannot lose a watch or an in-flight registration.
#[derive(Default)]
pub struct ScopedWatches {
    held: Mutex<BTreeSet<String>>,
    starts: Mutex<Vec<JoinHandle<()>>>,
}

impl ScopedWatches {
    /// Dropping the cell's bridge futures must not drop a monitor that is returning its ID.
    pub(super) fn start(&self, call: PendingCellToolCall) -> PendingCellToolCall {
        let (send, receive) = tokio::sync::oneshot::channel();
        let task = spawn_watch_call(async move {
            let _ = send.send(call.await);
        });
        self.starts.lock().expect("monitor starts").push(task);
        Box::pin(async move { receive.await.expect("scoped monitor task failed") })
    }

    pub(super) fn hold(&self, bash_id: &str) {
        self.held
            .lock()
            .expect("held watches")
            .insert(bash_id.to_owned());
    }

    pub fn observe(&self, message: &Value) -> bool {
        let event = &message["event"];
        if message["type"] != "status" || event["op"] != SCOPE_MONITOR_OP {
            return false;
        }
        if let Some(bash_id) = event["bashId"].as_str() {
            if event["held"] == true {
                self.hold(bash_id);
            } else if event["held"] == false {
                self.held.lock().expect("held watches").remove(bash_id);
            }
        }
        true
    }

    /// Wait for already-dispatched starts before taking the snapshot. Every kill has an independent
    /// deadline and signal, and a failed kill leaves the ID held.
    pub async fn stop_held(&self, executor: &Arc<dyn OutputExecuteTool>) -> Vec<String> {
        let mut failures = Vec::new();
        let starts = std::mem::take(&mut *self.starts.lock().expect("monitor starts"));
        for task in starts {
            if let Err(error) = task.await {
                failures.push(format!("scoped monitor failed: {error}"));
            }
        }
        let ids = self.held.lock().expect("held watches").clone();
        for bash_id in ids {
            let executor = executor.clone();
            let args = json!({"bash_id":bash_id});
            let task = spawn_watch_call(async move {
                with_nested_tool_deadline(
                    "kill_bash",
                    &Value::Null,
                    &AbortController::new().signal(),
                    |signal| async move {
                        executor
                            .execute_tool(
                                "kill_bash",
                                args,
                                ExecuteToolOptions {
                                    signal: Some(signal),
                                    ..Default::default()
                                },
                            )
                            .await
                    },
                    WATCH_CALL_TIMEOUT_MS,
                )
                .await
            });
            let failure = match task.await {
                Ok(Ok(Ok(result))) if tool_result_is_error(&result) => Some(result_text(&result)),
                Ok(Ok(Ok(_))) => None,
                Ok(Ok(Err(error))) => Some(error.to_string()),
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(failure) = failure.filter(|text| !text.starts_with(ENDED_WATCH_PREFIX)) {
                failures.push(format!("scoped watch {bash_id} did not stop: {failure}"));
            } else {
                self.held.lock().expect("held watches").remove(&bash_id);
            }
        }
        failures
    }
}

fn spawn_watch_call<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
) -> JoinHandle<T> {
    let parent = maho_ext_api::current_parent_invocation();
    let call = maho_ext_api::with_kernel_tools(maho_ext_api::current_kernel_tools(), call);
    tokio::spawn(async move {
        match parent {
            Some(parent) => maho_ext_api::with_parent_invocation(parent, call).await,
            None => call.await,
        }
    })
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
