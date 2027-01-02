//! Port of senpi `test/host-call-contract.test.ts` (senpi#9093).

use maho_ai::utils::abort::AbortController;
use maho_codemode::bridge::host_call_contract::{
    BindingDispatchError, BindingHost, BindingSession, dispatch_binding,
};
use maho_ext_api::{EvalBindingInfo, EvalBindingScope, ExtensionFailure, ExtensionFuture};
use serde_json::{Value, json};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

/// A host with one binding, `probe`, that answers `answer` or, without one, never settles.
struct Probe {
    answer: Option<Result<Value, ExtensionFailure>>,
    dispatched: Arc<AtomicUsize>,
}
impl BindingHost for Probe {
    fn bindings(&self) -> Result<Vec<EvalBindingInfo>, ExtensionFailure> {
        Ok(vec![EvalBindingInfo {
            name: "probe".into(),
            ..Default::default()
        }])
    }
    fn dispatch(
        &self,
        _: String,
        _: Value,
        _: EvalBindingScope,
    ) -> ExtensionFuture<'static, Value> {
        self.dispatched.fetch_add(1, Ordering::SeqCst);
        let answer = self.answer.clone();
        Box::pin(async move {
            match answer {
                Some(answer) => answer,
                None => std::future::pending().await,
            }
        })
    }
}

fn session(answer: Option<Result<Value, ExtensionFailure>>) -> (BindingSession, Arc<AtomicUsize>) {
    let dispatched = Arc::new(AtomicUsize::new(0));
    let host = BindingSession::new(Arc::new(Probe {
        answer,
        dispatched: Arc::clone(&dispatched),
    }));
    host.start("fixture", 1);
    (host, dispatched)
}

fn args() -> Value {
    json!({"name":"probe","input":null})
}

fn code(result: Result<Value, BindingDispatchError>) -> Option<String> {
    result
        .expect_err("the call is refused")
        .code()
        .map(str::to_owned)
}

/// Dispatches `args` from a fresh cell of a host that answers `answer`.
async fn dispatch(answer: Value, args: &Value) -> Result<Value, BindingDispatchError> {
    let (host, _) = session(Some(Ok(answer)));
    let cell = host.bind("first", &AbortController::new().signal());
    dispatch_binding(Some(&cell), Some(&cell.token), args, None).await
}

async fn poll_once<F: Future>(future: &mut Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn rejects_another_cells_token_a_repeated_turn_index_and_a_replaced_session_before_dispatch()
{
    let (host, dispatched) = session(Some(Ok(Value::Null)));
    let signal = AbortController::new().signal();
    let args = args();
    host.begin_turn(2);
    let first = host.bind("first", &signal);
    let second = host.bind("second", &signal);
    let stale = Some("host_call_stale_scope".to_owned());
    let borrowed = dispatch_binding(Some(&second), Some(&first.token), &args, Some(&signal));
    assert_eq!(code(borrowed.await), stale);
    host.begin_turn(2);
    let ended = dispatch_binding(Some(&first), Some(&first.token), &args, Some(&signal));
    assert_eq!(code(ended.await), stale);
    let previous = host.bind("previous", &signal);
    host.start("fixture", 2);
    let replaced = dispatch_binding(Some(&previous), Some(&previous.token), &args, Some(&signal));
    assert_eq!(code(replaced.await), stale);
    let current = host.bind("current", &signal);
    host.close();
    let closed = dispatch_binding(Some(&current), Some(&current.token), &args, Some(&signal));
    assert_eq!(code(closed.await), stale);
    let unbound = host.bind("unbound", &signal);
    let unstarted = dispatch_binding(Some(&unbound), Some(&unbound.token), &args, Some(&signal));
    assert_eq!(code(unstarted.await), stale);
    assert_eq!(dispatched.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stops_waiting_for_an_uncooperative_binding_when_the_transport_closes() {
    let (host, dispatched) = session(None);
    let cell = host.bind("first", &AbortController::new().signal());
    let transport = AbortController::new();
    let (args, signal) = (args(), transport.signal());
    let result = dispatch_binding(Some(&cell), Some(&cell.token), &args, Some(&signal));
    tokio::pin!(result);
    assert!(poll_once(&mut result).await.is_pending());
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    transport.abort(None);
    let result = tokio::time::timeout(Duration::from_secs(5), result)
        .await
        .expect("the call ends with its transport");
    assert_eq!(code(result).as_deref(), Some("host_call_cancelled"));
}

#[tokio::test(start_paused = true)]
async fn limits_binding_time_independently_of_the_input() {
    let (host, _) = session(None);
    let cell = host.bind("first", &AbortController::new().signal());
    let args = json!({"name":"probe","input":null,"timeout":999});
    let result = dispatch_binding(Some(&cell), Some(&cell.token), &args, None);
    tokio::pin!(result);
    assert!(poll_once(&mut result).await.is_pending());
    tokio::time::advance(Duration::from_millis(54_999)).await;
    assert!(poll_once(&mut result).await.is_pending());
    tokio::time::advance(Duration::from_millis(2)).await;
    let Poll::Ready(result) = poll_once(&mut result).await else {
        panic!("the binding call outlived its deadline");
    };
    assert_eq!(code(result).as_deref(), Some("nested_tool_timeout"));
}

#[tokio::test]
async fn rejects_invalid_or_oversized_images() {
    for (data, expected) in [
        ("iVBORw0KGgo=".to_owned(), "host_call_invalid_image"),
        (
            "A".repeat(4 * 1024 * 1024 + 4),
            "host_call_result_too_large",
        ),
    ] {
        let image = json!({"type":"image","mimeType":"image/png","data":data});
        assert_eq!(
            code(dispatch(image, &args()).await).as_deref(),
            Some(expected)
        );
    }
}

// The Rust bounds are their own code, so each side of the JSON and name checks is pinned here.
#[tokio::test]
async fn bounds_json_and_names_before_and_after_the_binding() {
    let nested = |depth: usize| (0..depth).fold(json!(1), |value, _| json!([value]));
    let input = |input: Value| json!({"name":"probe","input":input});
    let fits = "x".repeat(1024 * 1024 - 2);
    assert_eq!(
        dispatch(json!(fits), &args()).await.expect("1 MiB of JSON"),
        json!(fits)
    );
    assert!(dispatch(Value::Null, &input(nested(64))).await.is_ok());
    for (answer, args, expected) in [
        (
            json!("x".repeat(1024 * 1024)),
            args(),
            "host_call_result_too_large",
        ),
        (nested(65), args(), "host_call_invalid_json"),
        (Value::Null, input(nested(65)), "host_call_invalid_json"),
        (
            Value::Null,
            input(json!("x".repeat(1024 * 1024))),
            "host_call_invalid_json",
        ),
        (
            Value::Null,
            json!({"name":"probe"}),
            "host_call_invalid_json",
        ),
        (
            Value::Null,
            json!({"name":"missing","input":1}),
            "host_call_unknown",
        ),
        (Value::Null, json!([]), "host_call_unknown"),
    ] {
        assert_eq!(
            code(dispatch(answer, &args).await).as_deref(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn a_bindings_own_failure_keeps_its_code() {
    let failure = ExtensionFailure::classified("no seat left", None, Some("seat_taken".into()));
    let (host, _) = session(Some(Err(failure)));
    let cell = host.bind("first", &AbortController::new().signal());
    let refused = dispatch_binding(Some(&cell), Some(&cell.token), &args(), None)
        .await
        .expect_err("the binding failed");
    assert_eq!(refused.to_string(), "no seat left");
    assert_eq!(refused.code(), Some("seat_taken"));
}
