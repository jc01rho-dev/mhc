//! senpi#8106 js-kernel-globals-ledger.test.ts and senpi#8167 kernel-load-path-memory.test.ts on a
//! real Bun worker kernel: results report the user globals, and the first result after a forced
//! restart or a later session generation names what the lost kernel held, once.

use maho_codemode::bridge::protocol::BridgeConnectionConfig;
use maho_codemode::kernels::js::context_manager::JavaScriptKernel;
use maho_codemode::kernels::shared::kernel_death::is_replaced_kernel_notice;
use maho_codemode::tool::types::{EvalKernelRunInput, EvalLanguage};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

async fn start(artifacts_dir: Option<&Path>) -> JavaScriptKernel {
    tokio::time::timeout(
        Duration::from_secs(30),
        JavaScriptKernel::start_with_connection(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "js-globals-ledger",
            1,
            None,
            BridgeConnectionConfig {
                port: 1,
                token: "js-globals-ledger".into(),
                local_roots: None,
                artifacts_dir: artifacts_dir.map(|dir| dir.to_string_lossy().into_owned()),
                parallel_pool_width: Some(1),
            },
        ),
    )
    .await
    .expect("bounded start")
    .expect("js kernel")
}

async fn run(kernel: &JavaScriptKernel, id: &str, code: &str, loaded: Option<&str>) -> Value {
    run_with_timeout(kernel, id, code, loaded, 15_000).await
}

async fn run_with_timeout(
    kernel: &JavaScriptKernel,
    id: &str,
    code: &str,
    loaded: Option<&str>,
    timeout_ms: u64,
) -> Value {
    tokio::time::timeout(
        Duration::from_secs(30),
        kernel.run_eval(EvalKernelRunInput {
            cell_id: id.into(),
            code: code.into(),
            timeout_ms: Some(timeout_ms),
            loaded_path: loaded.map(str::to_owned),
            ..Default::default()
        }),
    )
    .await
    .expect("bounded cell")
    .expect("cell result")
}

#[tokio::test]
async fn reports_user_globals_without_runtime_or_internal_names() {
    let kernel = start(None).await;
    let result = run(
        &kernel,
        "define",
        "const alpha = 1; let beta = 2; const gamma = () => 3; globalThis.delta = 4; globalThis.__senpi_hidden = 5;",
        None,
    )
    .await;
    kernel.close().await.expect("close");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["globalNames"],
        json!(["alpha", "beta", "delta", "gamma"])
    );
    assert_eq!(result["globalCount"], 4);
}

#[tokio::test]
async fn names_defined_globals_on_the_first_result_after_a_forced_restart_and_clears_on_the_next() {
    let kernel = start(None).await;
    run(
        &kernel,
        "define",
        "const alpha = 1; const beta = 2; const gamma = 3;",
        None,
    )
    .await;
    let timed_out = run_with_timeout(&kernel, "hang", "while (true) {}", None, 40).await;
    assert_eq!(timed_out["ok"], false);

    let after = run(&kernel, "after", "typeof alpha", None).await;
    let later = run(&kernel, "later", "1", None).await;
    kernel.close().await.expect("close");

    assert_eq!(after["valueRepr"], "\"undefined\"", "{after}");
    assert_eq!(after["kernelState"], "restarted");
    assert_eq!(after["lostGlobals"], json!(["alpha", "beta", "gamma"]));
    let notice = after["notice"].as_str().expect("notice");
    assert!(notice.contains("Lost: alpha, beta, gamma"), "{notice}");
    assert!(later.get("notice").is_none(), "{later}");
    assert!(later.get("kernelState").is_none());
    assert!(later.get("lostGlobals").is_none());
}

#[tokio::test]
async fn caps_named_lost_globals_at_50_with_the_remaining_and_total_counts() {
    let kernel = start(None).await;
    run(
        &kernel,
        "define-many",
        "for (let i = 0; i < 60; i++) globalThis['v' + String(i).padStart(2, '0')] = i;",
        None,
    )
    .await;
    run_with_timeout(&kernel, "hang", "while (true) {}", None, 40).await;
    let after = run(&kernel, "after", "1", None).await;
    kernel.close().await.expect("close");

    assert_eq!(after["kernelState"], "restarted");
    let lost = after["lostGlobals"].as_array().expect("lostGlobals");
    assert_eq!(lost.len(), 50);
    assert_eq!(lost[0], "v00");
    assert_eq!(lost[49], "v49");
    let notice = after["notice"].as_str().expect("notice");
    assert!(
        notice.contains("v49") && !notice.contains("v50"),
        "{notice}"
    );
    assert!(notice.contains("and 10 more (60 total)"), "{notice}");
}

#[tokio::test]
async fn names_a_succeeded_load_even_with_zero_user_globals_on_a_forced_restart() {
    let kernel = start(None).await;
    let loaded = run(&kernel, "load", "1 + 1", Some("init-only.js")).await;
    assert_eq!(loaded["ok"], true, "{loaded}");
    assert_eq!(loaded["globalCount"], 0);
    let failed = run(
        &kernel,
        "bad-load",
        "throw new Error('bad load')",
        Some("throws.js"),
    )
    .await;
    assert_eq!(failed["ok"], false);
    run_with_timeout(&kernel, "hang", "while (true) {}", None, 40).await;

    let after = run(&kernel, "after", "1", None).await;
    kernel.close().await.expect("close");
    assert_eq!(after["kernelState"], "restarted");
    let notice = after["notice"].as_str().expect("notice");
    assert!(notice.contains("Loaded: init-only.js"), "{notice}");
    assert!(!notice.contains("throws.js"), "{notice}");
}

#[tokio::test]
async fn names_lost_globals_once_after_a_session_reload_and_stays_silent_after_reset() {
    let artifacts = tempfile::tempdir().expect("artifacts dir");
    let first = start(Some(artifacts.path())).await;
    run(
        &first,
        "define",
        "const alpha = 1; const beta = 2; const gamma = 3;",
        Some("setup.js"),
    )
    .await;
    first.close().await.expect("close first");
    assert!(artifacts.path().join("kernels/js-globals.json").is_file());

    let second = start(Some(artifacts.path())).await;
    let fresh = run(&second, "fresh", "1", None).await;
    let later = run(&second, "later", "2", None).await;
    assert_eq!(fresh["kernelState"], "restarted", "{fresh}");
    assert_eq!(fresh["lostGlobals"], json!(["alpha", "beta", "gamma"]));
    let notice = fresh["notice"].as_str().expect("notice");
    assert!(
        is_replaced_kernel_notice(EvalLanguage::Js, notice),
        "{notice}"
    );
    assert!(notice.contains("Lost: alpha, beta, gamma"), "{notice}");
    assert!(notice.contains("Loaded: setup.js"), "{notice}");
    assert!(later.get("notice").is_none() && later.get("kernelState").is_none());

    run(&second, "define-again", "const temp = 9;", None).await;
    second.reset().await.expect("reset");
    second.close().await.expect("close second");

    let third = start(Some(artifacts.path())).await;
    let after_reset = run(&third, "after-reset", "3", None).await;
    third.close().await.expect("close third");
    assert!(after_reset.get("notice").is_none(), "{after_reset}");
    assert!(after_reset.get("kernelState").is_none());
}
