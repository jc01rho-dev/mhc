use crate::js_typescript_cells::kernel_with;
use maho_ai::utils::abort::AbortController;
use maho_codemode::{
    bridge::reserved::SCOPE_MONITOR_OP,
    bridges::output_bridge::OutputExecuteTool,
    config::feature_settings::JsCellsSettings,
    kernels::js::context_manager::JavaScriptKernel,
    tool::{
        detached_cell_manager::EvalDetachedCellManager, eval_tool_options::*, image_resize::*,
        run_eval_cell::run_eval_cell, types::*,
    },
};
use maho_ext_api::{AgentToolResult, ContentBlock, ExecuteToolFuture, ExecuteToolOptions};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::Notify,
    time::{Instant, timeout},
};

const LIMIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct TestKernel {
    worker: Option<Arc<JavaScriptKernel>>,
    frames: Vec<Value>,
    result: Option<Value>,
    replied: Notify,
    reported: Notify,
    returned: Arc<Notify>,
}
impl EvalKernel for TestKernel {
    fn run(&self, mut input: EvalKernelRunInput) -> EvalKernelFuture<'_, Value> {
        Box::pin(async move {
            if let Some(worker) = &self.worker {
                if input.cell_id == "forged" {
                    let emit = input.on_message.take().expect("host callback");
                    input.on_message = Some(Arc::new(move |frame| {
                        if frame["type"] == "result" {
                            emit(&held("kept", false));
                            emit(&held("kept", true));
                        }
                        emit(frame);
                    }));
                }
                let result = EvalKernel::run(worker.as_ref(), input).await;
                self.returned.notify_one();
                return result;
            }
            if let Some(started) = &input.on_started {
                started();
            }
            let emit = input.on_message.expect("host callback");
            for frame in &self.frames {
                emit(frame);
                if frame["toolName"] == "monitor" {
                    self.replied.notified().await;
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
        reason: &'a str,
        id: Option<&'a str>,
    ) -> EvalKernelFuture<'a, KernelInterruptHandle> {
        if let Some(worker) = &self.worker {
            return EvalKernel::interrupt(worker.as_ref(), reason, id);
        }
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
        if let Some(worker) = &self.worker {
            return worker.deliver_tool_reply(reply);
        }
        if reply["ok"] == true {
            assert_eq!(reply["value"]["details"]["bash_id"], reply["callId"]);
        }
        self.replied.notify_one();
        Ok(())
    }
    fn reset(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct Manager(Arc<TestKernel>);
impl EvalKernelManager for Manager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}

type Call = (String, Value);
#[derive(Default)]
struct WatchTools {
    starting: Notify,
    returned: Arc<Notify>,
    calls: Mutex<Vec<Call>>,
    stops: Mutex<Vec<Instant>>,
    failure: Option<&'static str>,
    fail_count: usize,
}
impl WatchTools {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }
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
                let command = params["command"].as_str().expect("command");
                if command == "during-stop" {
                    self.starting.notify_one();
                    signal.cancelled().await;
                } else if command == "late" {
                    self.returned.notified().await;
                }
                let mut result = AgentToolResult::text("started");
                result.details = json!({"bash_id":command});
                result.is_error = (command == "rejected").then_some(true);
                Ok(result)
            });
        }
        assert_eq!(name, "kill_bash");
        assert!(!signal.aborted());
        let id = params["bash_id"].as_str().expect("watch id");
        let mut stops = self.stops.lock().expect("stops");
        stops.push(Instant::now());
        if id.starts_with("blocked") {
            return Box::pin(std::future::pending());
        }
        let failure = self.failure.filter(|_| stops.len() <= self.fail_count);
        let mut result = AgentToolResult::text(failure.unwrap_or("killed"));
        result.is_error = failure.map(|_| true);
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
fn start(id: &str) -> Value {
    json!({"type":"tool-call","callId":id,"toolName":"monitor","args":monitor(id).1,"scoped":true})
}
fn monitor(id: &str) -> Call {
    (
        "monitor".into(),
        json!({"command":id,"description":"watch"}),
    )
}
fn kill(id: &str) -> Call {
    ("kill_bash".into(), json!({"bash_id":id}))
}
fn failed() -> Option<Value> {
    Some(
        json!({"type":"result","cellId":"c","ok":false,"error":{"message":"JS cell interrupted: timeout"},"durationMs":1}),
    )
}

fn options(kernel: Arc<TestKernel>, executor: Arc<WatchTools>) -> CreateEvalToolOptions {
    let mut options = CreateEvalToolOptions::new(
        Arc::new(Manager(kernel)),
        executor,
        Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        Arc::new(Images),
    );
    options.settings.js_cells.scope = true;
    options
}

fn invocation(id: &str, code: &str, controller: &AbortController) -> EvalCellInvocation {
    EvalCellInvocation {
        cell_id: id.into(),
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: code.into(),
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
    }
}

async fn run_with(
    frames: Vec<Value>,
    result: Option<Value>,
    failure: Option<&'static str>,
    stop: bool,
) -> (Result<AgentToolResult, String>, Arc<WatchTools>) {
    let kernel = Arc::new(TestKernel {
        frames,
        result,
        ..Default::default()
    });
    let executor = Arc::new(WatchTools {
        failure,
        fail_count: usize::MAX,
        ..Default::default()
    });
    let options = options(kernel.clone(), executor.clone());
    let controller = AbortController::new();
    let manager = options.cell_manager.clone();
    let run = run_eval_cell(Arc::new(options), invocation("c", "scoped", &controller));
    let abort = async {
        if stop {
            tokio::select! {
                () = kernel.reported.notified() => {},
                () = executor.starting.notified() => {},
            }
            controller.abort(None);
        }
    };
    let (settled, ()) = timeout(LIMIT, async { tokio::join!(run, abort) })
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
    (settled, executor)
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

struct Session {
    worker: Arc<JavaScriptKernel>,
    tools: Arc<WatchTools>,
    options: Arc<CreateEvalToolOptions>,
}
impl Session {
    async fn new(name: &str, fail_count: usize) -> Self {
        let worker = Arc::new(
            kernel_with(
                name,
                JsCellsSettings {
                    scope: true,
                    ..Default::default()
                },
            )
            .await,
        );
        let kernel = Arc::new(TestKernel {
            worker: Some(worker.clone()),
            ..Default::default()
        });
        let tools = Arc::new(WatchTools {
            returned: kernel.returned.clone(),
            failure: Some("denied"),
            fail_count,
            ..Default::default()
        });
        let options = Arc::new(options(kernel, tools.clone()));
        Self {
            worker,
            tools,
            options,
        }
    }
    async fn cell(&self, id: &str, code: &str) -> AgentToolResult {
        let input = invocation(id, code, &AbortController::new());
        timeout(LIMIT, run_eval_cell(self.options.clone(), input))
            .await
            .expect("bounded cell")
            .expect("cell")
    }
    async fn move_watch(&self) {
        let result = self
            .cell(
                "move",
                r#"await using s = scope();
await s.monitor({description:'watch',command:'kept'});
globalThis.stack = s.move(); return 1;"#,
            )
            .await;
        assert_eq!(text_of(&result).trim(), "1");
        assert_eq!(self.tools.calls(), [monitor("kept")]);
    }
    async fn close(&self) {
        timeout(LIMIT, self.worker.close())
            .await
            .expect("bounded close")
            .expect("close");
    }
}

#[tokio::test]
async fn a_cell_that_failed_has_only_its_held_watches_stopped() {
    let session = Session::new("held-on-failure", 0).await;
    let result = session
        .cell(
            "fail",
            r#"const a = scope();
await a.monitor({description:'watch',command:'bash_1'});
{ await using b = scope(); await b.monitor({description:'watch',command:'bash_2'}); }
throw new Error('fail');"#,
        )
        .await;
    assert_eq!(result.details["isError"], true);
    assert_eq!(
        session.tools.calls(),
        [
            monitor("bash_1"),
            monitor("bash_2"),
            kill("bash_2"),
            kill("bash_1")
        ]
    );
    assert!(
        !result.details["statusEvents"]
            .to_string()
            .contains(SCOPE_MONITOR_OP)
    );
    session.close().await;
}

#[tokio::test]
async fn a_stopped_cell_has_its_held_watches_stopped() {
    let (settled, tools) = run_with(vec![start("bash_6")], None, None, true).await;
    assert!(settled.is_err());
    assert_eq!(tools.calls(), [monitor("bash_6"), kill("bash_6")]);
}

#[tokio::test]
async fn the_host_owns_scoped_starts_even_without_a_worker_acknowledgement() {
    for (scoped, command) in [(true, "watch"), (true, "during-stop"), (false, "watch")] {
        let mut call = start(command);
        call["scoped"] = json!(scoped);
        let (settled, tools) = run_with(vec![call], None, None, true).await;
        assert!(settled.is_err());
        let mut expected = vec![monitor(command)];
        if scoped {
            expected.push(kill(command));
        }
        assert_eq!(tools.calls(), expected);
    }
}

#[tokio::test]
async fn status_cannot_acquire_or_release_even_a_known_id() {
    let (settled, tools) = run_with(
        vec![
            start("mine"),
            held("mine", false),
            start("rejected"),
            held("rejected", true),
            held("foreign", true),
        ],
        failed(),
        None,
        false,
    )
    .await;
    assert_eq!(settled.expect("cell").details["isError"], true);
    assert_eq!(
        tools.calls(),
        [monitor("mine"), monitor("rejected"), kill("mine")]
    );
}

#[tokio::test]
async fn disabled_scope_rejects_scoped_authority() {
    let kernel = Arc::new(TestKernel {
        frames: vec![start("unrelated"), held("unrelated", true)],
        result: failed(),
        ..Default::default()
    });
    let tools = Arc::new(WatchTools::default());
    let mut options = options(kernel, tools.clone());
    options.settings.js_cells.scope = false;
    let result = timeout(
        LIMIT,
        run_eval_cell(
            Arc::new(options),
            invocation("c", "disabled", &AbortController::new()),
        ),
    )
    .await
    .expect("bounded")
    .expect("cell");
    assert_eq!(result.details["isError"], true);
    assert!(tools.calls().is_empty());
}

#[tokio::test]
async fn the_supervisor_stops_watches_after_a_tool_panics() {
    let panic_call = json!({"type":"tool-call","callId":"fail","toolName":"panic","args":{}});
    let (settled, tools) = run_with(
        vec![start("owned"), panic_call],
        None,
        Some("denied"),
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
    assert_eq!(tools.calls().last(), Some(&kill("owned")));
}

#[tokio::test(start_paused = true)]
async fn a_hung_kill_times_out_without_blocking_other_watches() {
    let (settled, tools) = run_with(
        vec![start("blocked"), start("later")],
        failed(),
        None,
        false,
    )
    .await;
    let output = text_of(&settled.expect("cell result"));
    assert!(
        output.contains("blocked") && output.contains("timed out"),
        "{output}"
    );
    let stops = tools.stops.lock().expect("stops");
    assert_eq!(stops.len(), 2);
    assert_eq!(stops[0], stops[1]);
    assert!(Instant::now().duration_since(stops[0]) >= Duration::from_secs(5));
    assert!(tools.calls().contains(&kill("blocked")) && tools.calls().contains(&kill("later")));
}

#[tokio::test(start_paused = true)]
async fn blocked_stops_run_in_bounded_waves_and_report_every_failure() {
    let ids: Vec<_> = (0..9).map(|index| format!("blocked-{index}")).collect();
    let frames = ids.iter().map(|id| start(id)).collect();
    let (settled, tools) = run_with(frames, failed(), None, false).await;
    let output = text_of(&settled.expect("cell result"));
    for id in ids {
        assert!(output.contains(&id), "{output}");
    }
    let stops = tools.stops.lock().expect("stops");
    assert_eq!(stops.len(), 9);
    assert_eq!(stops[0], stops[7]);
    assert!(stops[8].duration_since(stops[0]) >= Duration::from_secs(5));
}

#[tokio::test]
async fn failed_kills_reach_the_caller_and_snapshot_on_abort() {
    let (settled, tools) = run_with(
        vec![start("first"), start("second")],
        None,
        Some("permission denied"),
        true,
    )
    .await;
    let error = settled.expect_err("caller abort");
    for id in ["first", "second"] {
        assert!(
            error.contains(&format!("{id} did not stop: permission denied")),
            "{error}"
        );
        assert!(tools.calls().contains(&kill(id)));
    }
    assert_eq!(tools.calls().len(), 4);
}

#[tokio::test]
async fn only_confirmed_kills_remove_a_watch_from_the_host() {
    let session = Session::new("retry-on-reset", 1).await;
    let result = session
        .cell(
            "retry",
            "await scope().monitor({description:'watch',command:'retry'}); return 1;",
        )
        .await;
    assert_eq!(result.details["isError"], true);
    assert_eq!(session.tools.calls(), [monitor("retry"), kill("retry")]);
    timeout(LIMIT, session.worker.reset())
        .await
        .expect("bounded reset")
        .expect("reset");
    assert_eq!(
        session.tools.calls(),
        [monitor("retry"), kill("retry"), kill("retry")]
    );
    session.close().await;
    assert_eq!(session.tools.calls().len(), 3);
}

#[tokio::test]
async fn caught_disposal_errors_retry_and_surface_host_failure() {
    let session = Session::new("caught-kill", 2).await;
    let result = session
        .cell(
            "caught",
            r#"try {
  await using s = scope(); await s.monitor({description:'watch',command:'caught'});
} catch {} return 42;"#,
        )
        .await;
    assert_eq!(
        session.tools.calls(),
        [monitor("caught"), kill("caught"), kill("caught")]
    );
    assert_eq!(result.details["isError"], true);
    let output = text_of(&result);
    assert!(
        output.contains("caught") && output.contains("denied"),
        "{output}"
    );
    session.close().await;
}

#[tokio::test]
async fn an_ok_cell_keeps_the_watches_it_moved_on() {
    let session = Session::new("moved-watch", 0).await;
    session.move_watch().await;
    let failed = session
        .cell("forged", "throw new Error('unrelated');")
        .await;
    assert_eq!(failed.details["isError"], true);
    assert_eq!(session.tools.calls(), [monitor("kept")]);
    let result = session
        .cell("dispose", "await stack.disposeAsync(); return 2;")
        .await;
    assert_eq!(text_of(&result).trim(), "2");
    session.close().await;
    assert_eq!(session.tools.calls(), [monitor("kept"), kill("kept")]);
}

#[tokio::test]
async fn a_move_in_a_failed_cell_does_not_escape_teardown() {
    let session = Session::new("failed-move", 0).await;
    let result = session
        .cell(
            "fail",
            r#"const s = scope();
await s.monitor({description:'watch',command:'lost'});
s.move(); throw new Error('fail');"#,
        )
        .await;
    assert_eq!(result.details["isError"], true);
    assert_eq!(session.tools.calls(), [monitor("lost"), kill("lost")]);
    session.close().await;
    assert_eq!(session.tools.calls().len(), 2);
}

#[tokio::test]
async fn a_failed_moved_stop_is_retried_in_the_disposing_cell() {
    let session = Session::new("moved-retry", 1).await;
    session.move_watch().await;
    let result = session
        .cell(
            "dispose",
            "try { await stack.disposeAsync(); } catch {} return 42;",
        )
        .await;
    assert_eq!(text_of(&result).trim(), "42");
    assert_eq!(
        session.tools.calls(),
        [monitor("kept"), kill("kept"), kill("kept")]
    );
    session.close().await;
    assert_eq!(session.tools.calls().len(), 3);
}

#[tokio::test]
async fn forced_worker_retirement_stops_moved_watches() {
    let session = Session::new("moved-retire", 0).await;
    session.move_watch().await;
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    let blocked = EvalKernelRunInput {
        cell_id: "blocked".into(),
        code: "print('entered'); while (true) {}".into(),
        on_message: Some(Arc::new(move |message| {
            if message["type"] == "text"
                && message["data"]
                    .as_str()
                    .is_some_and(|s| s.trim() == "entered")
            {
                signal.notify_one();
            }
        })),
        ..Default::default()
    };
    let stop = async {
        entered.notified().await;
        session
            .worker
            .interrupt("stop", Some("blocked"))
            .await
            .expect("interrupt")
    };
    let (result, (retained, _)) = timeout(LIMIT, async {
        tokio::join!(session.worker.run_eval(blocked), stop)
    })
    .await
    .expect("bounded eviction");
    assert!(!retained);
    assert_eq!(result.expect("interrupted")["ok"], false);
    assert_eq!(session.tools.calls(), [monitor("kept"), kill("kept")]);
    session.close().await;
    assert_eq!(session.tools.calls().len(), 2);
}

#[tokio::test]
async fn success_joins_a_start_returning_after_the_real_worker_result() {
    let session = Session::new("late-watch", 0).await;
    let result = session
        .cell(
            "late",
            "void scope().monitor({description:'watch',command:'late'}); return 42;",
        )
        .await;
    assert_eq!(text_of(&result).trim(), "42");
    assert_eq!(session.tools.calls(), [monitor("late"), kill("late")]);
    session.close().await;
}

#[tokio::test]
async fn a_watch_that_would_not_stop_is_reported_unless_it_already_ended() {
    let (stuck, _) = run_with(
        vec![start("bash_4")],
        failed(),
        Some("permission denied"),
        false,
    )
    .await;
    let stuck = text_of(&stuck.expect("settled cell"));
    assert!(
        stuck.contains("scoped watch bash_4 did not stop: permission denied"),
        "{stuck}"
    );
    let (ended, tools) = run_with(
        vec![start("bash_5")],
        failed(),
        Some("No terminal session found with id: bash_5"),
        false,
    )
    .await;
    let ended = text_of(&ended.expect("settled cell"));
    assert!(!ended.contains("did not stop"), "{ended}");
    assert_eq!(tools.calls(), [monitor("bash_5"), kill("bash_5")]);
}
