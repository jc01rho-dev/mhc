use super::{
    cell_handler::PendingCellToolCall, nested_tool_deadline::with_nested_tool_deadline,
    tool_result_marshal::tool_result_is_error,
};
use crate::{bridge::reserved::SCOPE_MONITOR_OP, bridges::output_bridge::OutputExecuteTool};
use maho_ai::utils::abort::AbortController;
use maho_ext_api::{AgentToolResult, ContentBlock, ExecuteToolOptions};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, OnceLock},
};
use tokio::task::{JoinHandle, JoinSet};

const ENDED_WATCH_PREFIX: &str = "No terminal session found with id";
pub(super) const WATCH_CALL_TIMEOUT_MS: u64 = 5_000;
const MAX_CONCURRENT_STOPS: usize = 8;

struct Watch {
    token: String,
    moving: bool,
    executor: Arc<dyn OutputExecuteTool>,
}
type Watches = BTreeMap<String, Watch>;

/// Shared by exactly one kernel. Queued cells bind at execution, not submission, so a
/// replacement worker cannot inherit a retired worker's stacks.
#[derive(Default)]
pub(crate) struct WorkerWatches {
    generation: u64,
    moved: Watches,
    retry: Watches,
}

impl WorkerWatches {
    pub(crate) async fn retire(worker: &Mutex<Self>) {
        let mut moved = {
            let mut worker = worker.lock().expect("worker watches");
            worker.generation += 1;
            let mut watches = std::mem::take(&mut worker.moved);
            watches.append(&mut worker.retry);
            watches
        };
        for failure in stop_watches(&mut moved).await {
            maho_ext_api::diagnostic(&failure);
        }
    }
}

/// Shared with the supervisor so a panicking cell cannot lose an in-flight registration.
#[derive(Default)]
pub struct ScopedWatches {
    held: Mutex<Watches>,
    starts: Mutex<Vec<JoinHandle<()>>>,
    worker: OnceLock<(Arc<Mutex<WorkerWatches>>, u64)>,
}

impl ScopedWatches {
    pub(crate) fn bind(&self, worker: Arc<Mutex<WorkerWatches>>) {
        let generation = worker.lock().expect("worker watches").generation;
        self.worker.get_or_init(|| (worker, generation));
    }

    /// Dropping the cell's bridge futures must not drop a monitor that is returning its ID.
    pub(super) fn start(&self, call: PendingCellToolCall) -> PendingCellToolCall {
        let (send, receive) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(watch_call(async move {
            let _ = send.send(call.await);
        }));
        self.starts.lock().expect("monitor starts").push(task);
        Box::pin(async move { receive.await.expect("scoped monitor task failed") })
    }

    pub(super) fn hold(&self, id: &str, executor: Arc<dyn OutputExecuteTool>) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        self.held.lock().expect("held watches").insert(
            id.to_owned(),
            Watch {
                token: token.clone(),
                moving: false,
                executor,
            },
        );
        token
    }

    /// A status cannot create or release a watch. Only the stack that received the
    /// successful start reply can move a currently held registration.
    pub(super) fn observe(&self, message: &Value) -> bool {
        let event = &message["event"];
        if message["type"] != "status" || event["op"] != SCOPE_MONITOR_OP {
            return false;
        }
        if event["moved"] == true
            && let Some(id) = event["bashId"].as_str()
            && let Some(watch) = self.held.lock().expect("held watches").get_mut(id)
            && event["scopeToken"] == watch.token
        {
            watch.moving = true;
        }
        true
    }

    pub(super) fn commit_moves(&self) {
        let mut held = self.held.lock().expect("held watches");
        if !held.is_empty()
            && let Some(mut worker) = self.current_worker()
        {
            worker
                .moved
                .extend(held.extract_if(.., |_, watch| watch.moving));
        }
    }

    fn current_worker(&self) -> Option<std::sync::MutexGuard<'_, WorkerWatches>> {
        let (worker, generation) = self.worker.get()?;
        let worker = worker.lock().expect("worker watches");
        (worker.generation == *generation).then_some(worker)
    }

    /// Claim before dispatch: cancellation, a failed kill or a panic now belongs to this cell.
    pub(super) fn claim(&self, id: &str, token: &str) -> bool {
        let mut held = self.held.lock().expect("held watches");
        if let Some(watch) = held.get_mut(id) {
            if watch.token != token {
                return false;
            }
            watch.moving = false;
            return true;
        }
        if let Some(mut worker) = self.current_worker()
            && worker
                .moved
                .get(id)
                .is_some_and(|watch| watch.token == token)
            && let Some(mut watch) = worker.moved.remove(id)
        {
            watch.moving = false;
            held.insert(id.to_owned(), watch);
            return true;
        }
        false
    }

    pub(super) fn confirm_stop(&self, id: &str, result: &AgentToolResult) {
        if stop_failure(result).is_none() {
            self.held.lock().expect("held watches").remove(id);
        }
    }

    /// All starts run concurrently under WATCH_CALL_TIMEOUT_MS in CellHandler. Join even
    /// after the worker has returned, before taking the final snapshot.
    pub(super) async fn stop_held(&self) -> Vec<String> {
        let mut failures = Vec::new();
        let starts = std::mem::take(&mut *self.starts.lock().expect("monitor starts"));
        for task in starts {
            if let Err(error) = task.await {
                failures.push(format!("scoped monitor failed: {error}"));
            }
        }
        let mut held = std::mem::take(&mut *self.held.lock().expect("held watches"));
        failures.extend(stop_watches(&mut held).await);
        if !held.is_empty() {
            // Retry unconfirmed stops on retirement, never in an unrelated cell.
            if let Some(mut worker) = self.current_worker() {
                worker.retry.append(&mut held);
            } else {
                self.held.lock().expect("held watches").append(&mut held);
            }
        }
        failures
    }
}

async fn stop_watches(watches: &mut Watches) -> Vec<String> {
    let mut pending = watches.iter();
    let mut tasks = JoinSet::new();
    let mut ids = HashMap::new();
    let mut failures = BTreeMap::new();
    loop {
        while tasks.len() < MAX_CONCURRENT_STOPS {
            let Some((id, watch)) = pending.next() else {
                break;
            };
            let task = tasks.spawn(watch_call(stop_one(
                watch.executor.clone(),
                json!({"bash_id":id}),
            )));
            ids.insert(task.id(), id);
        }
        let Some(outcome) = tasks.join_next_with_id().await else {
            break;
        };
        let (task, failure) = match outcome {
            Ok(outcome) => outcome,
            Err(error) => (error.id(), Some(error.to_string())),
        };
        let id = ids.remove(&task).expect("watch task");
        if let Some(failure) = failure.filter(|text| !text.starts_with(ENDED_WATCH_PREFIX)) {
            failures.insert(
                id.clone(),
                format!("scoped watch {id} did not stop: {failure}"),
            );
        }
    }
    watches.retain(|id, _| failures.contains_key(id));
    failures.into_values().collect()
}

async fn stop_one(executor: Arc<dyn OutputExecuteTool>, args: Value) -> Option<String> {
    match with_nested_tool_deadline(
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
    {
        Ok(Ok(result)) => stop_failure(&result),
        Ok(Err(error)) => Some(error.to_string()),
        Err(error) => Some(error.to_string()),
    }
}

fn watch_call<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
) -> impl Future<Output = T> + Send + 'static {
    let parent = maho_ext_api::current_parent_invocation();
    let call = maho_ext_api::with_kernel_tools(maho_ext_api::current_kernel_tools(), call);
    async move {
        match parent {
            Some(parent) => maho_ext_api::with_parent_invocation(parent, call).await,
            None => call.await,
        }
    }
}

fn stop_failure(result: &AgentToolResult) -> Option<String> {
    if !tool_result_is_error(result) {
        return None;
    }
    let text: String = result
        .content
        .iter()
        .filter_map(|part| match part {
            ContentBlock::Text(content) => Some(content.text.as_str()),
            _ => None,
        })
        .collect();
    (!text.starts_with(ENDED_WATCH_PREFIX)).then_some(text)
}
