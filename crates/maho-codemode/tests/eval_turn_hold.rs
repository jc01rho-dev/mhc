//! senpi#9412: an interactive `on_timeout: "error"` eval call waits for the whole foreground window and
//! then detaches, or detaches at once when a message is queued; a print/json run keeps holding its turn
//! until the cell ends, because no later turn could receive its notification.
use maho_codemode::{
    bridges::output_bridge::OutputExecuteTool,
    config::settings::CodemodeSettings,
    tool::{
        detached_cell_contract::EvalDetachedCellState,
        detached_cell_manager::EvalDetachedCellManager,
        eval_tool_options::{CreateEvalToolOptions, EvalCellInvocation, EvalKernelManager},
        image_resize::*,
        run_eval_cell::run_eval_cell,
        types::{
            EvalKernel, EvalKernelFuture, EvalKernelRunInput, EvalLanguage, EvalToolInput,
            KernelInterruptHandle, TimeoutBehavior,
        },
    },
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

type MessageCallback = Arc<dyn Fn(&serde_json::Value) + Send + Sync>;

struct DeferredKernel {
    admitted: tokio::sync::mpsc::UnboundedSender<String>,
    on_message: Mutex<Option<MessageCallback>>,
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>>,
    interrupts: Mutex<Vec<String>>,
}

impl DeferredKernel {
    /// Sends the status frame a host tool call brackets itself with.
    fn status(&self, op: &str) {
        let on_message = self.on_message.lock().expect("message callback").clone();
        on_message.expect("a running cell")(&json!({"type":"status","event":{"op":op}}));
    }
    fn interrupts(&self) -> Vec<String> {
        self.interrupts.lock().expect("interrupts").clone()
    }
    fn complete(&self, cell_id: &str, frame: serde_json::Value) {
        let sender = self
            .pending
            .lock()
            .expect("pending cells")
            .remove(cell_id)
            .expect("a waiting cell");
        sender.send(frame).expect("cell receiver");
    }
}

impl EvalKernel for DeferredKernel {
    fn run(&self, input: EvalKernelRunInput) -> EvalKernelFuture<'_, serde_json::Value> {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            self.pending
                .lock()
                .map_err(|error| error.to_string())?
                .insert(input.cell_id.clone(), sender);
            *self.on_message.lock().map_err(|error| error.to_string())? = input.on_message;
            if let Some(started) = input.on_started {
                started();
            }
            self.admitted
                .send(input.cell_id)
                .map_err(|error| error.to_string())?;
            receiver.await.map_err(|error| error.to_string())
        })
    }
    fn cancel_queued<'a>(&'a self, _: &'a str, _: &'a str) -> EvalKernelFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
    fn interrupt<'a>(
        &'a self,
        reason: &'a str,
        _: Option<&'a str>,
    ) -> EvalKernelFuture<'a, KernelInterruptHandle> {
        Box::pin(async move {
            self.interrupts
                .lock()
                .map_err(|error| error.to_string())?
                .push(reason.to_owned());
            Ok(KernelInterruptHandle {
                state_retained: Box::pin(async { Ok(true) }),
                note: None,
            })
        })
    }
    fn queue_snapshot(&self) -> (Option<String>, Vec<String>) {
        (None, vec![])
    }
    fn deliver_tool_reply(&self, _: serde_json::Value) -> Result<(), String> {
        panic!("the hold fixture has no host calls")
    }
    fn reset(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct KernelManager(Arc<DeferredKernel>);
impl EvalKernelManager for KernelManager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}

struct NeverCallsHost;
impl OutputExecuteTool for NeverCallsHost {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async {
            let blocked: Result<maho_ext_api::AgentToolResult, maho_ext_api::ExecuteToolError> =
                Err(maho_ext_api::ExecuteToolError {
                    code: maho_ext_api::ExecuteToolErrorCode::Blocked,
                    tool_name: "unused".into(),
                    message: "the hold fixture calls no host tool".into(),
                    active_tools: vec![],
                });
            blocked
        })
    }
}

struct UnusedImages;
impl EvalImageSdk for UnusedImages {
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

struct Fixture {
    options: Arc<CreateEvalToolOptions>,
    kernel: Arc<DeferredKernel>,
    admitted: tokio::sync::mpsc::UnboundedReceiver<String>,
    cells: Arc<Mutex<EvalDetachedCellManager>>,
}

/// `cell_timeout_seconds` 5s and a 10s foreground window, so the idle budget and the window are distinguishable.
fn fixture(mode: &str) -> Fixture {
    let (sender, admitted) = tokio::sync::mpsc::unbounded_channel();
    let kernel = Arc::new(DeferredKernel {
        admitted: sender,
        on_message: Mutex::new(None),
        pending: Mutex::new(HashMap::new()),
        interrupts: Mutex::new(Vec::new()),
    });
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
    let mut options = CreateEvalToolOptions::new(
        Arc::new(KernelManager(kernel.clone())),
        Arc::new(NeverCallsHost),
        cells.clone(),
        Arc::new(UnusedImages),
    );
    options.settings = CodemodeSettings {
        cell_timeout_seconds: 5.0,
        foreground_window_seconds: 10.0,
        ..Default::default()
    };
    options.mode = mode.into();
    Fixture {
        options: Arc::new(options),
        kernel,
        admitted,
        cells,
    }
}

fn invocation(
    cell_id: &str,
    mode: &str,
    on_timeout: Option<TimeoutBehavior>,
    timeout: Option<f64>,
    steering: Option<maho_ext_api::AbortSignal>,
) -> EvalCellInvocation {
    EvalCellInvocation {
        cell_id: cell_id.into(),
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "await forever".into(),
            summary: "hold probe".into(),
            action: None,
            timeout,
            on_timeout,
            reset: None,
            isolate: None,
        },
        signal: maho_ai::utils::abort::AbortController::new().signal(),
        steering_signal: steering,
        on_update: None,
        context: None,
        model: None,
        mode: mode.into(),
        owner_session_id: None,
    }
}

fn text_of(result: &maho_ext_api::AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            maho_ext_api::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lets the tasks a timer woke run to completion without moving the paused clock.
async fn settle_scheduler() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

// senpi#9412: `on_timeout: "error", timeout: 3000` held an interactive turn for 39 minutes.
#[tokio::test(start_paused = true)]
async fn interactive_error_call_detaches_at_the_foreground_window() {
    let mut f = fixture("tui");
    let running = tokio::spawn(run_eval_cell(
        f.options.clone(),
        invocation(
            "fw-error",
            "tui",
            Some(TimeoutBehavior::Error),
            Some(3000.0),
            None,
        ),
    ));
    assert_eq!(f.admitted.recv().await.expect("admitted"), "fw-error");

    tokio::time::advance(Duration::from_millis(5_001)).await;
    settle_scheduler().await;
    assert!(
        !running.is_finished(),
        "the idle detach budget does not end an interactive on_timeout error hold"
    );
    assert_eq!(
        f.cells
            .lock()
            .expect("cells")
            .peek("fw-error")
            .expect("snapshot")
            .state,
        EvalDetachedCellState::Running
    );
    tokio::time::advance(Duration::from_millis(4_999)).await;
    settle_scheduler().await;
    let result = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("the foreground window ends the hold")
        .expect("join")
        .expect("the detached call answers");
    assert!(
        text_of(&result).contains("detached and is running in the js kernel"),
        "{}",
        text_of(&result)
    );
    assert!(
        f.kernel.interrupts().is_empty(),
        "detaching does not cancel the cell: {:?}",
        f.kernel.interrupts()
    );
    assert_eq!(
        f.cells
            .lock()
            .expect("cells")
            .peek("fw-error")
            .expect("snapshot")
            .state,
        EvalDetachedCellState::Detached
    );
    EvalDetachedCellManager::dispose(&f.cells)
        .await
        .expect("dispose");
}

/// A finished host call re-arms the idle timer; the hold keeps the window instead of the shorter idle budget.
#[tokio::test(start_paused = true)]
async fn a_host_call_does_not_shorten_an_interactive_error_hold() {
    use maho_codemode::bridge::reserved::{TIMEOUT_PAUSE_OP, TIMEOUT_RESUME_OP};
    let mut f = fixture("tui");
    let running = tokio::spawn(run_eval_cell(
        f.options.clone(),
        invocation(
            "fw-host-call",
            "tui",
            Some(TimeoutBehavior::Error),
            Some(3000.0),
            None,
        ),
    ));
    assert_eq!(f.admitted.recv().await.expect("admitted"), "fw-host-call");

    tokio::time::advance(Duration::from_millis(3_000)).await;
    f.kernel.status(TIMEOUT_PAUSE_OP);
    settle_scheduler().await;
    tokio::time::advance(Duration::from_millis(1_000)).await;
    f.kernel.status(TIMEOUT_RESUME_OP);
    settle_scheduler().await;
    // The 5s idle budget counted from the resume would end at 9s.
    tokio::time::advance(Duration::from_millis(5_500)).await;
    settle_scheduler().await;
    assert!(!running.is_finished(), "the window has not elapsed");
    tokio::time::advance(Duration::from_millis(500)).await;
    settle_scheduler().await;
    let result = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("the foreground window ends the hold")
        .expect("join")
        .expect("the detached call answers");
    assert!(
        text_of(&result).contains("detached and is running in the js kernel"),
        "{}",
        text_of(&result)
    );
    EvalDetachedCellManager::dispose(&f.cells)
        .await
        .expect("dispose");
}

#[tokio::test(start_paused = true)]
async fn steering_detaches_an_interactive_error_call_at_once() {
    let mut f = fixture("tui");
    let steering = maho_ext_api::AbortSignal::default();
    let running = tokio::spawn(run_eval_cell(
        f.options.clone(),
        invocation(
            "fw-steer",
            "tui",
            Some(TimeoutBehavior::Error),
            Some(3000.0),
            Some(steering.clone()),
        ),
    ));
    assert_eq!(f.admitted.recv().await.expect("admitted"), "fw-steer");

    steering.abort();
    let result = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("a queued message detaches the hold at once")
        .expect("join")
        .expect("the detached call answers");
    assert!(
        text_of(&result).contains("detached and is running in the js kernel"),
        "{}",
        text_of(&result)
    );
    assert!(
        f.kernel.interrupts().is_empty(),
        "steering detaches without cancelling: {:?}",
        f.kernel.interrupts()
    );
    assert_eq!(
        f.cells
            .lock()
            .expect("cells")
            .peek("fw-steer")
            .expect("snapshot")
            .state,
        EvalDetachedCellState::Detached
    );
    EvalDetachedCellManager::dispose(&f.cells)
        .await
        .expect("dispose");
}

#[tokio::test(start_paused = true)]
async fn print_run_holds_its_turn_past_the_foreground_window() {
    let mut f = fixture("print");
    let running = tokio::spawn(run_eval_cell(
        f.options.clone(),
        invocation("print-hold", "print", None, None, None),
    ));
    assert_eq!(f.admitted.recv().await.expect("admitted"), "print-hold");

    tokio::time::advance(Duration::from_millis(10_001)).await;
    settle_scheduler().await;
    assert!(
        !running.is_finished(),
        "a print run holds its turn until the cell ends, because no later turn could receive a notification"
    );
    f.kernel.complete(
        "print-hold",
        json!({"type":"result","cellId":"print-hold","ok":true,"valueRepr":"42","durationMs":12}),
    );
    let result = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("the cell settles")
        .expect("join")
        .expect("the cell result");
    assert_eq!(result.details["cells"][0]["status"], "complete");
    assert_eq!(result.is_error, None);
    assert!(
        !text_of(&result).contains("detached"),
        "{}",
        text_of(&result)
    );
    EvalDetachedCellManager::dispose(&f.cells)
        .await
        .expect("dispose");
}

#[tokio::test(start_paused = true)]
async fn print_detach_override_uses_the_idle_budget() {
    let mut f = fixture("print");
    let running = tokio::spawn(run_eval_cell(
        f.options.clone(),
        invocation(
            "print-detach",
            "print",
            Some(TimeoutBehavior::Detach),
            None,
            None,
        ),
    ));
    assert_eq!(f.admitted.recv().await.expect("admitted"), "print-detach");

    tokio::time::advance(Duration::from_millis(4_999)).await;
    settle_scheduler().await;
    assert!(!running.is_finished(), "the idle budget has not elapsed");
    tokio::time::advance(Duration::from_millis(1)).await;
    settle_scheduler().await;
    let result = tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .expect("the idle budget detaches the print run")
        .expect("join")
        .expect("the detached call answers");
    assert!(
        text_of(&result).contains("detached and is running in the js kernel"),
        "{}",
        text_of(&result)
    );
    EvalDetachedCellManager::dispose(&f.cells)
        .await
        .expect("dispose");
}
