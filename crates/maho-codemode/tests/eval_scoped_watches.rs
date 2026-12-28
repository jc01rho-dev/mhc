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
            if !self
                .frames
                .iter()
                .any(|frame| frame["toolName"] == "monitor")
            {
                self.reported.notify_one();
            }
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
    fn deliver_tool_reply(&self, reply: Value) -> Result<(), String> {
        assert_eq!(reply["value"]["details"]["bash_id"], "watch");
        self.reported.notify_one();
        Ok(())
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

struct WatchTools {
    starting: tokio::sync::Notify,
    calls: Mutex<Vec<(String, Value)>>,
    text: &'static str,
    is_error: bool,
}
impl OutputExecuteTool for WatchTools {
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        params: Value,
        options: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        self.calls
            .lock()
            .expect("calls")
            .push((name.to_owned(), params.clone()));
        if name == "panic" {
            panic!("host tool panic fixture");
        }
        let signal = options.signal.expect("tool signal");
        if name == "monitor" {
            return Box::pin(async move {
                if params["command"] == "during-stop" {
                    self.starting.notify_one();
                    signal.cancelled().await;
                }
                let mut result = AgentToolResult::text("started");
                result.details = json!({"bash_id":"watch"});
                Ok(result)
            });
        }
        assert!(!signal.aborted());
        if params["bash_id"] == "blocked" {
            return Box::pin(std::future::pending());
        }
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
    let executor = Arc::new(WatchTools {
        starting: tokio::sync::Notify::new(),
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
    let manager = options.cell_manager.clone();
    let run = run_eval_cell(Arc::new(options), invocation);
    let abort = async {
        if stop {
            tokio::select! {
                () = kernel.reported.notified() => {},
                () = executor.starting.notified() => {},
            }
            controller.abort(None);
        }
    };
    let (settled, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(run, abort)
    })
    .await
    .expect("bounded cell");
    if let Err(error) = &settled {
        let snapshot = manager
            .lock()
            .expect("manager")
            .peek("c")
            .expect("failed snapshot");
        assert!(text_of(&snapshot.result).contains(error), "{snapshot:?}");
    }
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
async fn the_host_owns_scoped_starts_even_without_a_worker_acknowledgement() {
    for (scoped, command) in [(true, "watch"), (true, "during-stop"), (false, "watch")] {
        let args = json!({"command":command,"description":"watch a job"});
        let call = json!({"type":"tool-call","callId":"start","toolName":"monitor","args":args,"scoped":scoped});
        let (settled, calls) = run_with(vec![call], None, "killed", false, true).await;
        assert!(settled.is_err());
        let mut expected = vec![("monitor".to_owned(), args)];
        if scoped {
            expected.push(kill("watch"));
        }
        assert_eq!(calls, expected);
    }
}

#[tokio::test]
async fn the_supervisor_stops_watches_after_a_tool_panics() {
    let panic_call = json!({"type":"tool-call","callId":"fail","toolName":"panic","args":{}});
    let (settled, calls) = run_with(
        vec![held("owned", true), panic_call],
        None,
        "denied",
        true,
        false,
    )
    .await;
    let error = settled.expect_err("panicked task");
    assert!(
        error.contains("host tool panic fixture")
            && error.contains("owned")
            && error.contains("denied"),
        "{error}"
    );
    assert_eq!(calls.last(), Some(&kill("owned")));
}

#[tokio::test(start_paused = true)]
async fn a_hung_kill_times_out_without_blocking_other_watches() {
    let (settled, calls) = run_with(
        vec![held("blocked", true), held("later", true)],
        failed(),
        "killed",
        false,
        false,
    )
    .await;
    let output = text_of(&settled.expect("cell result"));
    assert!(
        output.contains("blocked") && output.contains("timed out"),
        "{output}"
    );
    assert_eq!(calls, [kill("blocked"), kill("later")]);
}

#[tokio::test]
async fn failed_kills_reach_the_caller_and_snapshot_on_abort() {
    let (settled, calls) = run_with(
        vec![held("first", true), held("second", true)],
        None,
        "permission denied",
        true,
        true,
    )
    .await;
    let error = settled.expect_err("caller abort");
    for id in ["first", "second"] {
        assert!(
            error.contains(&format!("{id} did not stop: permission denied")),
            "{error}"
        );
    }
    assert_eq!(calls, [kill("first"), kill("second")]);
}

#[tokio::test]
async fn only_confirmed_kills_remove_a_watch_from_the_host() {
    let watches = maho_codemode::tool::scoped_watches::ScopedWatches::default();
    watches.observe(&held("retry", true));
    for (is_error, expected_calls) in [(true, 1), (false, 1), (false, 0)] {
        let tools = Arc::new(WatchTools {
            starting: tokio::sync::Notify::new(),
            calls: Mutex::new(Vec::new()),
            text: if is_error { "unconfirmed" } else { "killed" },
            is_error,
        });
        let executor: Arc<dyn OutputExecuteTool> = tools.clone();
        let failures = watches.stop_held(&executor).await;
        assert_eq!(!failures.is_empty(), is_error);
        assert_eq!(tools.calls.lock().expect("calls").len(), expected_calls);
    }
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
