//! senpi#7770: an idle JavaScript kernel retires only when nothing alive is left in it.
use maho_ai::utils::abort::AbortController;
use maho_codemode::{
    bridge::protocol::{BridgeConnectionConfig, KernelMemoryThresholds},
    config::feature_settings::JsIsolation,
    kernels::{
        js::{
            context_manager::{JavaScriptKernel, JavaScriptKernelStart},
            process_tree_host::is_process_alive,
        },
        shared::subprocess_contract::KernelRunInput,
    },
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

#[derive(Clone, Copy)]
enum Isolation {
    Worker,
    Process,
}

async fn kernel_for(session: &str, isolation: Isolation) -> JavaScriptKernel {
    tokio::time::timeout(
        Duration::from_secs(15),
        JavaScriptKernel::start_with_memory(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            session,
            JavaScriptKernelStart {
                isolation: match isolation {
                    Isolation::Worker => JsIsolation::Worker,
                    Isolation::Process => JsIsolation::Process,
                },
                parallel_pool_width: 2,
                session_env: None,
                connection: BridgeConnectionConfig {
                    port: 1,
                    token: "retire-if-idle-test".into(),
                    local_roots: None,
                    artifacts_dir: None,
                    parallel_pool_width: Some(2),
                },
                names: Arc::new(|| Ok((vec![], vec![]))),
                shutdown: AbortController::new(),
                memory: KernelMemoryThresholds {
                    gc_watermark_bytes: u64::MAX,
                    notice_bytes: u64::MAX,
                    ceiling_bytes: u64::MAX,
                },
                env_passthrough: None,
                js_cells: Default::default(),
            },
        ),
    )
    .await
    .expect("bounded start")
    .expect("kernel")
}

async fn value(kernel: &JavaScriptKernel, cell_id: &str, code: &str) -> Value {
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        kernel.run(
            KernelRunInput {
                cell_id: cell_id.into(),
                code: code.into(),
                timeout_ms: Some(10_000),
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded cell")
    .expect("cell result");
    serde_json::from_str(result["valueRepr"].as_str().expect("valueRepr")).expect("value json")
}

const LEFT_ALIVE: &[(&str, &str)] = &[
    (
        "server",
        "const http = await import('node:http'); globalThis.server = http.createServer((_req, res) => res.end('alive')); await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve)); server.address().port",
    ),
    (
        "timer",
        "globalThis.ticker = setInterval(() => {}, 60000); 0",
    ),
];

#[tokio::test]
async fn an_idle_kernel_with_nothing_alive_retires_and_closes() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-nothing-alive", isolation).await;
        assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
        let pid = kernel.pid();

        // Where the runtime gives the process kernel no private control fd (Windows), the control stream keeps
        // the process alive and the kernel always declines an offer instead of retiring itself.
        if cfg!(unix) || matches!(isolation, Isolation::Worker) {
            assert!(
                kernel.retire_if_idle().await,
                "nothing is alive in the kernel"
            );

            if let Some(pid) = pid {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while is_process_alive(pid).await {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("retired kernel process is gone");
            }
            assert!(
                kernel
                    .run(
                        KernelRunInput {
                            cell_id: "after".into(),
                            code: "x".into(),
                            timeout_ms: Some(5_000),
                        },
                        |_| {},
                    )
                    .await
                    .is_err(),
                "a retired kernel refuses cells"
            );
        } else {
            assert!(
                !kernel.retire_if_idle().await,
                "a process kernel without a private control fd declines retirement"
            );
            assert_eq!(value(&kernel, "after", "x").await, json!(1));
            kernel.close().await.expect("close");
        }
    }
}

#[tokio::test]
async fn a_left_server_declines_and_keeps_state() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-left-server", isolation).await;
        assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
        let left = value(&kernel, "leave", LEFT_ALIVE[0].1).await;
        let port = left.as_u64().expect("port");

        assert!(!kernel.retire_if_idle().await);
        assert_eq!(value(&kernel, "read", "x").await, json!(1));

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port as u16))
            .await
            .expect("server still listening");
        socket
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.contains("alive"), "{response}");

        value(&kernel, "stop", "globalThis.server?.close(); 0").await;
        kernel.close().await.expect("close");
    }
}

#[tokio::test]
async fn a_left_timer_declines_and_keeps_state() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-left-timer", isolation).await;
        assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
        assert_eq!(value(&kernel, "leave", LEFT_ALIVE[1].1).await, json!(0));

        assert!(!kernel.retire_if_idle().await);
        assert_eq!(value(&kernel, "read", "x").await, json!(1));

        value(&kernel, "stop", "clearInterval(globalThis.ticker); 0").await;
        kernel.close().await.expect("close");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_left_child_process_declines_and_keeps_state() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-left-child", isolation).await;
        assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
        let left = value(
            &kernel,
            "leave",
            "const cp = await import('node:child_process'); globalThis.child = cp.spawn('sleep', ['300'], { detached: true, stdio: 'ignore' }); child.pid",
        )
        .await;
        let pid = left.as_u64().expect("child pid") as u32;

        assert!(!kernel.retire_if_idle().await);
        assert_eq!(value(&kernel, "read", "x").await, json!(1));
        assert!(is_process_alive(pid).await, "the child is still running");

        value(&kernel, "stop", "globalThis.child?.kill('SIGKILL'); 0").await;
        kernel.close().await.expect("close");
    }
}

#[tokio::test]
async fn a_defined_kernel_tool_declines_and_keeps_state() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-kernel-tool", isolation).await;
        assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
        let defined = value(
            &kernel,
            "define",
            "tool(function echoValue() { return 1; }, { description: 'echo' }).name",
        )
        .await;
        assert_eq!(defined, json!("echoValue"));

        assert!(
            !kernel.retire_if_idle().await,
            "a defined kernel tool keeps the kernel"
        );
        assert_eq!(value(&kernel, "read", "x").await, json!(1));
        kernel.close().await.expect("close");
    }
}

#[tokio::test]
async fn a_message_held_during_an_offer_is_flushed_when_the_offer_declines() {
    let kernel = kernel_for("retire-held-flush", Isolation::Worker).await;
    assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
    // Block the loop past the offer window so the memory query reaches the host while the offer is open.
    assert_eq!(
        value(
            &kernel,
            "block",
            "globalThis.keep = setInterval(() => {}, 60000); setTimeout(() => { const end = Date.now() + 800; while (Date.now() < end) {} }, 0); 0"
        )
        .await,
        json!(0)
    );

    let (retired, memory) = tokio::join!(kernel.retire_if_idle(), kernel.memory_query());
    assert!(!retired, "the worker's live timer kept it from retiring");
    assert!(
        memory.is_ok(),
        "the held memory query is flushed after the decline: {memory:?}"
    );
    assert_eq!(value(&kernel, "read", "x").await, json!(1));
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn an_unanswered_offer_times_out_and_a_late_offer_cannot_end_the_kernel() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-offer-timeout", isolation).await;
        assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
        // Block the worker's event loop longer than the host waits for an offer answer.
        assert_eq!(
            value(
                &kernel,
                "block",
                "setTimeout(() => { const end = Date.now() + 6000; while (Date.now() < end) {} }, 0); 0"
            )
            .await,
            json!(0)
        );

        let started = tokio::time::Instant::now();
        assert!(
            !kernel.retire_if_idle().await,
            "an offer the blocked worker never answered is declined by the host"
        );
        assert!(
            started.elapsed() < Duration::from_millis(5000),
            "the host stopped waiting before the worker's loop was free: {:?}",
            started.elapsed()
        );
        // The late retire-offer was cancelled: the kernel still holds its state once its loop is free.
        assert_eq!(value(&kernel, "read", "x").await, json!(1));
        kernel.close().await.expect("close");
    }
}

#[tokio::test]
async fn a_reset_during_an_open_offer_reports_a_decline_and_keeps_the_kernel() {
    let kernel = kernel_for("retire-reset-race", Isolation::Worker).await;
    assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
    assert_eq!(
        value(
            &kernel,
            "block",
            "setTimeout(() => { const end = Date.now() + 1500; while (Date.now() < end) {} }, 0); 0"
        )
        .await,
        json!(0)
    );
    let mut retire = Box::pin(kernel.retire_if_idle());
    tokio::select! {
        biased;
        retired = retire.as_mut() => panic!("the offer was answered before the reset: {retired}"),
        () = std::future::ready(()) => {}
    }
    kernel.reset().await.expect("reset");
    assert!(
        !retire.await,
        "a forced reset is not an accepted retirement"
    );
    assert_eq!(
        value(&kernel, "after-reset", "typeof x === 'undefined'").await,
        json!(true)
    );
    kernel.close().await.expect("close");
}

#[tokio::test]
async fn a_close_during_an_open_offer_reports_a_decline() {
    let kernel = kernel_for("retire-close-race", Isolation::Worker).await;
    assert_eq!(value(&kernel, "set", "globalThis.x = 1; 1").await, json!(1));
    assert_eq!(
        value(
            &kernel,
            "block",
            "setTimeout(() => { const end = Date.now() + 1500; while (Date.now() < end) {} }, 0); 0"
        )
        .await,
        json!(0)
    );
    let mut retire = Box::pin(kernel.retire_if_idle());
    tokio::select! {
        biased;
        retired = retire.as_mut() => panic!("the offer was answered before the close: {retired}"),
        () = std::future::ready(()) => {}
    }
    kernel.close().await.expect("close");
    assert!(
        !retire.await,
        "a forced close is not an accepted retirement"
    );
}

#[tokio::test]
async fn a_running_cell_declines_without_asking_the_runtime() {
    for isolation in [Isolation::Worker, Isolation::Process] {
        let kernel = kernel_for("retire-running-cell", isolation).await;
        assert_eq!(value(&kernel, "warm", "1").await, json!(1));
        let run = kernel.run(
            KernelRunInput {
                cell_id: "slow".into(),
                code: "await tool.ready({}); 2".into(),
                timeout_ms: Some(10_000),
            },
            |_| {},
        );
        let control = async {
            let call = tokio::time::timeout(Duration::from_secs(15), kernel.next_tool_call())
                .await
                .expect("cell reaches its tool call")
                .expect("tool call");
            assert_eq!(call["toolName"], "ready");
            assert!(!kernel.retire_if_idle().await);
            assert_eq!(kernel.queue_snapshot().0.as_deref(), Some("slow"));
            kernel
                .interrupt("test done", Some("slow"))
                .await
                .expect("interrupt");
        };
        let (result, ()) = tokio::join!(run, control);
        assert_eq!(result.expect("settled")["ok"], false);
        kernel.close().await.expect("close");
    }
}
