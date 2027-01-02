//! senpi#8099 (fixes senpi#6189, `test/nested-tool-timeout.test.ts`): a host tool a cell calls
//! settles by its explicit or default deadline with a typed `NestedToolTimeoutError`, and its
//! signal aborts, even when the tool itself never settles.

use maho_ai::utils::abort::{AbortController, AbortSignal};
use maho_codemode::{
    bridges::{output_bridge::OutputExecuteTool, schema_bridge::EvalSchemaToolInfo},
    tool::{
        cell_handler::{CellBridgeRuntime, CellHandler},
        cell_runtime::{CellResultBuilder, CellState},
        image::EvalOutputOptions,
        image_resize::{EvalImageContent, EvalImageSdk, ImageFuture, ResizedImage},
        nested_tool_deadline::{
            DEFAULT_NESTED_TOOL_TIMEOUT_MS, NestedToolTimeoutError,
            resolve_nested_tool_deadline_ms, with_nested_tool_deadline,
        },
        types::{EvalLanguage, EvalToolInput},
    },
};
use maho_ext_api::{ExecuteToolFuture, ExecuteToolOptions};
use serde_json::{Value, json};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

async fn poll_once<F: Future>(future: &mut Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[test]
fn explicit_timeouts_get_a_cooperative_grace_and_oversized_ones_are_clamped() {
    let default = DEFAULT_NESTED_TOOL_TIMEOUT_MS;
    assert_eq!(default, 1_800_000);
    let cases = [
        ("never_tool", json!({"timeout": 2}), 2_500),
        ("grep", json!({"timeoutMs": 2_000}), 2_500),
        ("webfetch", json!({"timeout_ms": 1_500}), 2_000),
        ("bash", json!({"command": "slow", "timeout": 2}), 8_000),
        (
            "bash",
            json!({"command": "slow", "timeout": 2, "run_in_background": true}),
            default,
        ),
        (
            "monitor",
            json!({"command": "true", "timeout_ms": 1}),
            default,
        ),
        ("webfetch", json!({"timeout": 9_999_999}), 2_147_483_647),
        ("never_tool", json!({}), default),
        ("never_tool", json!({"timeout": 0}), default),
        ("never_tool", json!({"timeout": -3}), default),
        ("never_tool", json!({"timeout": "2"}), default),
        ("never_tool", json!([2]), default),
    ];
    for (tool, args, expected) in cases {
        assert_eq!(
            resolve_nested_tool_deadline_ms(tool, &args, default),
            expected,
            "{tool} {args}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn never_settling_call_times_out_at_its_deadline_and_aborts_its_signal() {
    let parent = AbortController::new();
    let seen: Mutex<Option<AbortSignal>> = Mutex::new(None);
    let (args, parent_signal) = (json!({"timeout": 2}), parent.signal());
    let call = with_nested_tool_deadline(
        "never_tool",
        &args,
        &parent_signal,
        |signal| {
            *seen.lock().unwrap() = Some(signal);
            std::future::pending::<()>()
        },
        DEFAULT_NESTED_TOOL_TIMEOUT_MS,
    );
    tokio::pin!(call);
    assert!(poll_once(&mut call).await.is_pending());
    let signal = seen.lock().unwrap().clone().expect("call signal");
    tokio::time::advance(Duration::from_millis(1_999)).await;
    assert!(poll_once(&mut call).await.is_pending());
    assert!(!signal.aborted());
    tokio::time::advance(Duration::from_millis(501)).await;
    let Poll::Ready(outcome) = poll_once(&mut call).await else {
        panic!("deadline passed without settling the call");
    };
    let error = outcome.expect_err("typed timeout");
    assert_eq!(
        error,
        NestedToolTimeoutError {
            tool_name: "never_tool".into(),
            timeout_ms: 2_500,
        }
    );
    assert!(error.to_string().contains("never_tool"));
    assert!(error.to_string().contains("timed out"));
    assert!(signal.aborted());
    assert_eq!(
        signal.reason().expect("abort reason").name,
        NestedToolTimeoutError::NAME
    );
    assert!(!parent.signal().aborted());
}

#[tokio::test(start_paused = true)]
async fn default_safety_deadline_bounds_a_call_without_an_explicit_timeout() {
    let (args, parent_signal) = (json!({}), AbortController::new().signal());
    let call = with_nested_tool_deadline(
        "never_tool",
        &args,
        &parent_signal,
        |_| std::future::pending::<()>(),
        DEFAULT_NESTED_TOOL_TIMEOUT_MS,
    );
    tokio::pin!(call);
    // The deadline timer starts at the call's first poll, so register it at t=0 before advancing.
    assert!(poll_once(&mut call).await.is_pending());
    tokio::time::advance(Duration::from_millis(60_000)).await;
    assert!(poll_once(&mut call).await.is_pending());
    tokio::time::advance(Duration::from_millis(1_740_000)).await;
    let Poll::Ready(outcome) = poll_once(&mut call).await else {
        panic!("default deadline passed without settling the call");
    };
    assert_eq!(outcome.expect_err("typed timeout").timeout_ms, 1_800_000);
}

#[tokio::test(start_paused = true)]
async fn a_tool_that_answers_within_its_grace_keeps_its_result() {
    for (tool, args, answers_after) in [
        ("grep", json!({"timeoutMs": 2_000}), 2_000),
        ("bash", json!({"command": "slow", "timeout": 2}), 7_000),
        ("monitor", json!({"command": "true", "timeout_ms": 1}), 50),
    ] {
        let parent_signal = AbortController::new().signal();
        let call = with_nested_tool_deadline(
            tool,
            &args,
            &parent_signal,
            |_| async move {
                tokio::time::sleep(Duration::from_millis(answers_after)).await;
                "answered"
            },
            DEFAULT_NESTED_TOOL_TIMEOUT_MS,
        );
        assert_eq!(call.await, Ok("answered"), "{tool}");
    }
}

#[tokio::test]
async fn cell_cancellation_reaches_the_nested_call_signal() {
    let parent = AbortController::new();
    let (entered, entry) = tokio::sync::oneshot::channel();
    let (args, parent_signal) = (json!({}), parent.signal());
    let call = with_nested_tool_deadline(
        "never_tool",
        &args,
        &parent_signal,
        |signal: AbortSignal| async move {
            entered.send(()).expect("entry receiver");
            signal.cancelled().await;
            signal.aborted()
        },
        DEFAULT_NESTED_TOOL_TIMEOUT_MS,
    );
    let abort_on_entry = async {
        entry.await.expect("call entered");
        parent.abort(None);
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(call, abort_on_entry)
    })
    .await
    .expect("cancelled call settles");
    assert_eq!(outcome, Ok(true));
}

struct Sdk;
impl EvalImageSdk for Sdk {
    fn resize_image<'a>(
        &'a self,
        _: Vec<u8>,
        _: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async { Err("unexpected image resize".into()) })
    }
    fn convert_to_png<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async { Err("unexpected conversion".into()) })
    }
}

/// A host tool that never settles; it hands out the signal it was called with.
struct NeverTool(tokio::sync::mpsc::UnboundedSender<AbortSignal>);
impl OutputExecuteTool for NeverTool {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: Value,
        options: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        self.0
            .send(options.signal.expect("nested call signal"))
            .expect("signal receiver");
        Box::pin(std::future::pending())
    }
}

#[tokio::test(start_paused = true)]
async fn cell_receives_a_typed_nested_tool_timeout_reply_without_a_schema_hint() {
    let state = CellState {
        input: EvalToolInput {
            language: EvalLanguage::Js,
            code: "await tool.never_tool({ timeout: 2 })".into(),
            summary: "never tool".into(),
            action: None,
            timeout: None,
            on_timeout: None,
            reset: None,
            isolate: None,
        },
        runtime: None,
        started_at: 0.0,
        run_started_at: None,
        queued_behind: None,
        on_update: None,
        tool_calls: vec![],
        tool_call_metrics: vec![],
        status_events: vec![],
        active: true,
        output: String::new(),
        phase: None,
        error: None,
        duration_ms: 0.0,
        status: "running".into(),
    };
    let builder = CellResultBuilder::new(
        state,
        EvalOutputOptions {
            artifact_path: None,
            head_bytes: 20480,
            tail_bytes: maho_codemode::output::streaming_output::DEFAULT_EVAL_TAIL_BYTES,
            max_columns: 768,
            provider: None,
            api: None,
            image_sdk: Arc::new(Sdk),
        },
    );
    let (signals_tx, mut signals) = tokio::sync::mpsc::unbounded_channel();
    let (replies_tx, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let cell = AbortController::new();
    let mut handler = CellHandler::new(
        builder,
        CellBridgeRuntime {
            binding_cell: None,
            resolve_secret_for_fill: None,
            completion_handles: Arc::new(Default::default()),
            eval_handle_host: None,
            owner_session_id: None,
            executor: Arc::new(NeverTool(signals_tx)),
            tools: Some(Arc::new(|| {
                Ok(vec![EvalSchemaToolInfo {
                    name: "never_tool".into(),
                    description: None,
                    parameters: Some(
                        json!({"type":"object","properties":{"timeout":{"type":"number"}}}),
                    ),
                    kernel_prelude: None,
                    exposure: None,
                    eval_only: false,
                }])
            })),
            complete: None,
            settings: Default::default(),
            signal: cell.signal(),
            deliver_reply: Arc::new(move |reply| {
                replies_tx.send(reply).expect("reply receiver");
            }),
        },
    );
    let pending = handler.begin_tool_call(
        &json!({"type":"tool-call","toolName":"never_tool","callId":"call-1","args":{"timeout":2}}),
    );
    tokio::pin!(pending);
    assert!(poll_once(&mut pending).await.is_pending());
    let signal = signals.recv().await.expect("nested call signal");
    tokio::time::advance(Duration::from_millis(1_999)).await;
    assert!(poll_once(&mut pending).await.is_pending());
    assert!(!signal.aborted());
    tokio::time::advance(Duration::from_millis(501)).await;
    let Poll::Ready(settled) = poll_once(&mut pending).await else {
        panic!("nested call outlived its deadline");
    };
    assert!(signal.aborted());
    assert!(!cell.signal().aborted());
    handler.finish_tool_call(settled).expect("finished");
    let reply = replies.recv().await.expect("tool reply");
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(reply["error"]["code"], NestedToolTimeoutError::CODE);
    let message = reply["error"]["message"].as_str().expect("message");
    assert!(message.contains("never_tool"), "{message}");
    assert!(message.contains("timed out"), "{message}");
    assert!(!message.contains("Expected parameters"), "{message}");
    assert_eq!(handler.builder.state.tool_calls.len(), 1);
}
