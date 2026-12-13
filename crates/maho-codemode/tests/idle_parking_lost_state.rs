//! senpi#8106 / senpi#8167 IdleParkingKernel contracts (js-kernel-globals-ledger.test.ts,
//! kernel-load-path-memory.test.ts) on tokio's paused clock: a park names the globals and succeeded
//! `%load` paths the parked kernel held, once; a reset while parked keeps the next cell silent.

use maho_codemode::extension::idle_parking_kernel::*;
use maho_codemode::kernels::shared::kernel_death::{
    LostGlobals, is_replaced_kernel_notice, replaced_kernel_notice,
};
use maho_codemode::tool::types::*;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::sync::{Notify, watch};

const MINUTE: Duration = Duration::from_secs(60);

/// Settles each run with the next scripted result (its `cellId` filled in), else a plain success.
struct Scripted {
    results: Mutex<VecDeque<Value>>,
    resets: AtomicUsize,
    closed: watch::Sender<bool>,
}

impl Scripted {
    fn new(results: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.into()),
            resets: AtomicUsize::new(0),
            closed: watch::channel(false).0,
        })
    }
    async fn wait_closed(&self) {
        let mut closed = self.closed.subscribe();
        tokio::time::timeout(10 * MINUTE, closed.wait_for(|closed| *closed))
            .await
            .expect("kernel parked")
            .expect("close signal");
    }
}

impl EvalKernel for Scripted {
    fn run(&self, input: EvalKernelRunInput) -> EvalKernelFuture<'_, Value> {
        Box::pin(async move {
            let scripted = self.results.lock().expect("results lock").pop_front();
            let mut result = scripted.unwrap_or_else(|| json!({"type":"result","ok":true,"durationMs":1,"globalNames":[],"globalCount":0}));
            result["cellId"] = json!(input.cell_id);
            Ok(result)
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
        (None, Vec::new())
    }
    fn deliver_tool_reply(&self, _: Value) -> Result<(), String> {
        Ok(())
    }
    fn reset(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async {
            self.resets.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
    fn close(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async {
            self.closed.send_replace(true);
            Ok(())
        })
    }
}

fn restart_with(next: Arc<Scripted>) -> RestartParkedKernel {
    let slot = Arc::new(Mutex::new(Some(next)));
    Arc::new(move || -> EvalKernelFuture<'static, Arc<dyn EvalKernel>> {
        let next = slot.lock().expect("restart slot").take();
        Box::pin(async move {
            next.map(|kernel| kernel as Arc<dyn EvalKernel>)
                .ok_or_else(|| "no second restart expected".to_owned())
        })
    })
}

type RestartStep = (Arc<Scripted>, Option<Arc<Notify>>);

/// Hands out the kernels in order; a step with a gate does not finish restarting until the gate opens.
fn restart_sequence(steps: Vec<RestartStep>) -> RestartParkedKernel {
    let steps = Arc::new(Mutex::new(VecDeque::from(steps)));
    Arc::new(move || -> EvalKernelFuture<'static, Arc<dyn EvalKernel>> {
        let step = steps.lock().expect("restart steps").pop_front();
        Box::pin(async move {
            let (kernel, gate) = step.ok_or_else(|| "no further restart expected".to_owned())?;
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(kernel as Arc<dyn EvalKernel>)
        })
    })
}

async fn poll_once<F: Future>(future: &mut Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

fn cell(id: &str, loaded_path: Option<&str>) -> EvalKernelRunInput {
    EvalKernelRunInput {
        cell_id: id.into(),
        code: "x".into(),
        loaded_path: loaded_path.map(str::to_owned),
        ..Default::default()
    }
}

fn defined(names: &[&str]) -> Value {
    json!({"type":"result","ok":true,"durationMs":1,"globalNames":names,"globalCount":names.len()})
}

#[tokio::test(start_paused = true)]
async fn a_parked_kernel_names_its_globals_and_loads_once_never_twice() {
    let lost = LostGlobals {
        names: vec!["alpha".into(), "beta".into(), "gamma".into()],
        count: 3,
        loaded_paths: vec!["setup.js".into()],
    };
    let first = Scripted::new(vec![defined(&["alpha", "beta", "gamma"])]);
    // The fresh JS kernel inherits the session ledger and reports a replaced kernel on its first result.
    let mut inherited = defined(&[]);
    inherited["notice"] = json!(replaced_kernel_notice(EvalLanguage::Js, &lost));
    inherited["kernelState"] = json!("restarted");
    inherited["lostGlobals"] = json!(["alpha", "beta", "gamma"]);
    let second = Scripted::new(vec![inherited]);
    let parked = IdleParkingKernel::new(
        EvalLanguage::Js,
        1.0,
        first.clone(),
        restart_with(second.clone()),
        None,
    );

    parked.run(cell("define", Some("setup.js"))).await.unwrap();
    first.wait_closed().await;
    let after = parked.run(cell("after-park", None)).await.unwrap();
    let later = parked.run(cell("later", None)).await.unwrap();

    assert_eq!(after["kernelState"], "restarted");
    assert_eq!(after["lostGlobals"], json!(["alpha", "beta", "gamma"]));
    let notice = after["notice"].as_str().unwrap();
    assert!(notice.contains("memory.idleParkMinutes"), "{notice}");
    assert!(notice.contains("Lost: alpha, beta, gamma"), "{notice}");
    assert!(notice.contains("Loaded: setup.js"), "{notice}");
    assert!(
        !is_replaced_kernel_notice(EvalLanguage::Js, notice),
        "{notice}"
    );
    assert!(!notice.contains("session reload"), "{notice}");
    assert!(later.get("notice").is_none() && later.get("kernelState").is_none());
    assert!(later.get("lostGlobals").is_none());
    parked.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_failed_load_or_a_plain_cell_is_not_remembered() {
    let failed = json!({"type":"result","ok":false,"error":{"message":"bad load"},"durationMs":1});
    let first = Scripted::new(vec![defined(&[]), failed]);
    let second = Scripted::new(vec![]);
    let parked = IdleParkingKernel::new(
        EvalLanguage::Js,
        1.0,
        first.clone(),
        restart_with(second),
        None,
    );
    parked.run(cell("plain", None)).await.unwrap();
    parked.run(cell("broken", Some("throws.js"))).await.unwrap();
    first.wait_closed().await;
    let after = parked.run(cell("after", None)).await.unwrap();
    let notice = after["notice"].as_str().unwrap();
    assert!(
        !notice.contains("Loaded:") && !notice.contains("Lost:"),
        "{notice}"
    );
    assert!(after.get("lostGlobals").is_none());
    parked.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn clears_loaded_paths_when_the_inner_kernel_restarts_on_its_own_before_the_next_park() {
    let mut restarted = defined(&[]);
    restarted["kernelState"] = json!("restarted");
    restarted["notice"] = json!(
        "[js kernel was restarted after forced restart; every global is lost. Loaded: old.js]"
    );
    let first = Scripted::new(vec![defined(&[]), restarted]);
    let second = Scripted::new(vec![]);
    let parked = IdleParkingKernel::new(
        EvalLanguage::Js,
        1.0,
        first.clone(),
        restart_with(second),
        None,
    );

    parked.run(cell("c1", Some("old.js"))).await.unwrap();
    let inner_restart = parked.run(cell("c2", Some("new.js"))).await.unwrap();
    assert_eq!(inner_restart["kernelState"], "restarted");

    first.wait_closed().await;
    let after_park = parked.run(cell("c3", None)).await.unwrap();
    let notice = after_park["notice"].as_str().unwrap();
    assert_eq!(after_park["kernelState"], "restarted");
    assert!(notice.contains("Loaded: new.js"), "{notice}");
    assert!(!notice.contains("old.js"), "{notice}");
    parked.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_reset_while_parked_resets_the_fresh_kernel_and_keeps_the_next_cell_silent() {
    let first = Scripted::new(vec![defined(&["alpha", "beta"])]);
    let second = Scripted::new(vec![]);
    let parked = IdleParkingKernel::new(
        EvalLanguage::Js,
        1.0,
        first.clone(),
        restart_with(second.clone()),
        None,
    );
    parked.run(cell("define", None)).await.unwrap();
    first.wait_closed().await;

    parked.reset().await.unwrap();
    let after = parked.run(cell("after-reset", None)).await.unwrap();

    assert_eq!(second.resets.load(Ordering::SeqCst), 1);
    assert!(after.get("notice").is_none(), "{after}");
    assert!(after.get("kernelState").is_none());
    assert!(after.get("lostGlobals").is_none());
    parked.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_reset_during_a_restart_waits_for_it_and_resets_the_fresh_kernel_exactly_once() {
    let first = Scripted::new(vec![defined(&["alpha"])]);
    let second = Scripted::new(vec![]);
    let third = Scripted::new(vec![]);
    let gate = Arc::new(Notify::new());
    let parked = IdleParkingKernel::new(
        EvalLanguage::Js,
        1.0,
        first.clone(),
        restart_sequence(vec![
            (second.clone(), Some(gate.clone())),
            (third.clone(), None),
        ]),
        None,
    );
    parked.run(cell("define", None)).await.unwrap();
    first.wait_closed().await;

    // The restart is in flight (held on its gate) when the reset arrives.
    let run = parked.run(cell("restarting", None));
    tokio::pin!(run);
    assert!(poll_once(&mut run).await.is_pending());
    let reset = parked.reset();
    tokio::pin!(reset);
    assert!(poll_once(&mut reset).await.is_pending());
    gate.notify_one();
    let (ran, reset_outcome) = tokio::join!(run, reset);
    ran.unwrap();
    reset_outcome.unwrap();

    assert_eq!(second.resets.load(Ordering::SeqCst), 1);
    let after = parked.run(cell("after-reset", None)).await.unwrap();
    assert!(after.get("notice").is_none(), "{after}");

    // No reset request is left behind for the next park.
    second.wait_closed().await;
    parked.run(cell("next-generation", None)).await.unwrap();
    assert_eq!(third.resets.load(Ordering::SeqCst), 0);
    parked.close().await.unwrap();
}
