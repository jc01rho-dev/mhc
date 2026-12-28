//! senpi eval-scoped-watches.test.ts (senpi#7381): a cell that ends without an ok result cannot close its scope's
//! watches; the host stops them.
use maho_ai::utils::abort::AbortController;
use maho_codemode::{
    bridge::reserved::SCOPE_MONITOR_OP,
    bridges::output_bridge::OutputExecuteTool,
    tool::{
        detached_cell_manager::EvalDetachedCellManager, eval_tool_options::*, image_resize::*,
        run_eval_cell::run_eval_cell, types::*,
    },
};
use maho_ext_api::{AgentToolResult, ContentBlock, ExecuteToolFuture, ExecuteToolOptions};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// Reports `frames`, then settles with `result`, or never when there is none.
struct FakeKernel {
    frames: Vec<Value>,
    result: Option<Value>,
    reported: tokio::sync::Notify,
}
impl EvalKernel for FakeKernel {
    fn run(&self, input: EvalKernelRunInput) -> EvalKernelFuture<'_, Value> {
        Box::pin(async move {
            if let Some(started) = &input.on_started {
                started();
            }
            if let Some(on_message) = &input.on_message {
                for frame in &self.frames {
                    on_message(frame);
                }
            }
            self.reported.notify_one();
            match &self.result {
                Some(result) => Ok(result.clone()),
                None => std::future::pending().await,
            }
        })
    }
    fn cancel_queued<'a>(&'a self, _: &'a str, _: &'a str) -> EvalKernelFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn interrupt<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> EvalKernelFuture<'a, KernelInterruptHandle> {
        Box::pin(async {
            Ok(KernelInterruptHandle {
                state_retained: Box::pin(async { Ok(true) }),
                note: None,
            })
        })
    }
    fn queue_snapshot(&self) -> (Option<String>, Vec<String>) {
        (None, vec![])
    }
    fn deliver_tool_reply(&self, _: Value) -> Result<(), String> {
        panic!("the fixture has no host calls")
    }
    fn reset(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct Manager(Arc<FakeKernel>);
impl EvalKernelManager for Manager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}

struct KillBash {
    calls: Mutex<Vec<(String, Value)>>,
    text: &'static str,
    is_error: bool,
}
impl OutputExecuteTool for KillBash {
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        params: Value,
        _: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        self.calls
            .lock()
            .expect("calls")
            .push((name.to_owned(), params));
        let mut result = AgentToolResult::text(self.text);
        result.is_error = self.is_error.then_some(true);
        Box::pin(async move { Ok(result) })
    }
}

struct Images;
impl EvalImageSdk for Images {
    fn resize_image<'a>(
        &'a self,
        _: Vec<u8>,
        _: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async { panic!("text-only scenario") })
    }
    fn convert_to_png<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async { panic!("text-only scenario") })
    }
}

fn held(bash_id: &str, held: bool) -> Value {
    json!({"type":"status","event":{"op":SCOPE_MONITOR_OP,"bashId":bash_id,"held":held}})
}
fn failed() -> Option<Value> {
    Some(
        json!({"type":"result","cellId":"c","ok":false,"error":{"message":"JS cell interrupted: timeout"},"durationMs":1}),
    )
}
fn succeeded() -> Option<Value> {
    Some(json!({"type":"result","cellId":"c","ok":true,"valueRepr":"1","durationMs":1}))
}

/// The settled cell and the tool calls the host made; `stop` aborts the call once the kernel reported its frames.
async fn run_with(
    frames: Vec<Value>,
    result: Option<Value>,
    text: &'static str,
    is_error: bool,
    stop: bool,
) -> (Result<AgentToolResult, String>, Vec<(String, Value)>) {
    let kernel = Arc::new(FakeKernel {
        frames,
        result,
        reported: tokio::sync::Notify::new(),
    });
    let executor = Arc::new(KillBash {
        calls: Mutex::new(Vec::new()),
        text,
        is_error,
    });
    let options = CreateEvalToolOptions::new(
        Arc::new(Manager(kernel.clone())),
        executor.clone(),
        Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        Arc::new(Images),
    );
    let controller = AbortController::new();
    let invocation = EvalCellInvocation {
        cell_id: "c".into(),
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "scoped".into(),
            summary: "scoped watches".into(),
            action: None,
            timeout: None,
            on_timeout: None,
            reset: None,
            isolate: None,
        },
        signal: controller.signal(),
        steering_signal: None,
        on_update: None,
        context: None,
        model: None,
        mode: "print".into(),
        owner_session_id: None,
    };
    let run = run_eval_cell(Arc::new(options), invocation);
    let abort = async {
        if stop {
            kernel.reported.notified().await;
            controller.abort(None);
        }
    };
    let (settled, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(run, abort)
    })
    .await
    .expect("bounded cell");
    let calls = executor.calls.lock().expect("calls").clone();
    (settled, calls)
}

fn text_of(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

fn kill(bash_id: &str) -> (String, Value) {
    ("kill_bash".into(), json!({"bash_id": bash_id}))
}

#[tokio::test]
async fn a_cell_that_failed_has_only_its_held_watches_stopped() {
    let (settled, calls) = run_with(
        vec![
            held("bash_1", true),
            held("bash_2", true),
            held("bash_2", false),
        ],
        failed(),
        "Killed bash_1.",
        false,
        false,
    )
    .await;
    assert_eq!(calls, [kill("bash_1")]);
    let details = settled.expect("settled cell").details;
    assert!(
        !details["statusEvents"]
            .to_string()
            .contains(SCOPE_MONITOR_OP),
        "{details}"
    );
}

#[tokio::test]
async fn a_stopped_cell_has_its_held_watches_stopped() {
    let (settled, calls) = run_with(
        vec![held("bash_6", true)],
        None,
        "Killed bash_6.",
        false,
        true,
    )
    .await;
    assert!(settled.is_err());
    assert_eq!(calls, [kill("bash_6")]);
}

#[tokio::test]
async fn an_ok_cell_keeps_the_watches_it_moved_on() {
    let (settled, calls) = run_with(
        vec![held("bash_3", true)],
        succeeded(),
        "Killed bash_3.",
        false,
        false,
    )
    .await;
    settled.expect("settled cell");
    assert!(calls.is_empty(), "{calls:?}");
}

#[tokio::test]
async fn a_watch_that_would_not_stop_is_reported_unless_it_already_ended() {
    let (stuck, _) = run_with(
        vec![held("bash_4", true)],
        failed(),
        "permission denied",
        true,
        false,
    )
    .await;
    let stuck = text_of(&stuck.expect("settled cell"));
    assert!(
        stuck.contains("scoped watch bash_4 did not stop: permission denied"),
        "{stuck}"
    );
    let (ended, _) = run_with(
        vec![held("bash_5", true)],
        failed(),
        "No terminal session found with id: bash_5",
        true,
        false,
    )
    .await;
    let ended = text_of(&ended.expect("settled cell"));
    assert!(!ended.contains("did not stop"), "{ended}");
}
