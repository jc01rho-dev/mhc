use maho_ai::utils::abort::AbortController;
use maho_codemode::{
    bridge::protocol::{BridgeConnectionConfig, KernelMemoryThresholds},
    config::{
        feature_settings::{JS_ISOLATION_ENVIRONMENT_FLAG, JsIsolation, resolve_js_isolation},
        settings::{CodemodeSettings, Environment},
    },
    kernels::{
        js::{
            context_manager::{JavaScriptKernel, JavaScriptKernelStart},
            process_memory_host::JavaScriptProcessMemoryHost,
            process_worker::decode_process_frame,
            worker_host::JavaScriptKernelMode,
            worker_slot::WorkerSlot,
            worker_startup::WorkerStartupOptions,
        },
        shared::subprocess_contract::KernelRunInput,
    },
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};

fn connection() -> BridgeConnectionConfig {
    BridgeConnectionConfig {
        port: 1,
        token: "process-test".into(),
        local_roots: None,
        artifacts_dir: None,
        parallel_pool_width: Some(2),
    }
}

fn thresholds() -> KernelMemoryThresholds {
    KernelMemoryThresholds {
        gc_watermark_bytes: 50,
        notice_bytes: 100,
        ceiling_bytes: 200,
    }
}

#[test]
fn isolation_environment_overrides_file_only_when_recognized() {
    let settings: CodemodeSettings =
        serde_json::from_value(json!({"isolation":{"js":"process"}})).expect("settings");
    for (value, expected) in [
        ("worker", JsIsolation::Worker),
        ("process", JsIsolation::Process),
        ("PROCESS", JsIsolation::Process),
        (" worker ", JsIsolation::Process),
    ] {
        let env = Environment::from([(JS_ISOLATION_ENVIRONMENT_FLAG.into(), value.into())]);
        let isolation = resolve_js_isolation(&settings, &env);
        assert_eq!(isolation, expected);
    }
    assert_eq!(
        resolve_js_isolation(&CodemodeSettings::default(), &Environment::new()),
        JsIsolation::Worker
    );
    assert!(
        serde_json::from_value::<CodemodeSettings>(json!({"isolation":{"js":"inline"}})).is_err()
    );
}

#[test]
fn process_frame_removes_undefined_fields_without_accepting_raw_json_as_control() {
    let line = format!(
        "token {}",
        json!({"type":"result","cellId":"one","ok":true,"durationMs":0,"valueRepr":{"\u{0000}senpi:undefined:token":1},"memory":{"\u{0000}senpi:undefined:token":1}})
    );
    let result = decode_process_frame(&line, "token");
    assert_eq!(result["type"], "result");
    assert!(result.get("valueRepr").is_none());
    assert!(result.get("memory").is_none());
    assert_eq!(
        decode_process_frame(r#"{"type":"ready"}"#, "token")["type"],
        "text"
    );
}

#[test]
fn footprint_ceiling_does_not_require_gc_and_recycles_only_when_idle() {
    let mut host = JavaScriptProcessMemoryHost::new(thresholds());
    let result =
        host.settled(json!({"type":"result","memory":{"liveBytes":200,"measure":"footprint"}}));
    assert_eq!(result["memory"]["overCeiling"], true);
    assert!(!host.claim_recycle(false));
    assert!(host.claim_recycle(true));
    host.worker_lost();
    let next =
        host.settled(json!({"type":"result","memory":{"liveBytes":10,"measure":"footprint"}}));
    assert_eq!(next["memory"]["recycled"], true);
}

// senpi#8106 moved the crashed-child notice to `JsGlobalsLifecycle`; its one-result contract is
// `a_worker_lost_with_nothing_defined_stays_silent_unless_process_mode_asks` there, and end to end
// `direct_process_preserves_state_and_replaces_crashed_child` below.

#[tokio::test]
async fn process_start_failure_never_downgrades_to_inline() {
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
    let connection = connection();
    let abort = AbortController::new();
    let mut slot = WorkerSlot::default();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        slot.ensure_ready(
            WorkerStartupOptions {
                isolation: JsIsolation::Process,
                process_startup_deadline: Duration::from_secs(5),
                cwd,
                session_id: "missing-process",
                parallel_pool_width: 2,
                connection: &connection,
                generation: 0,
                host_tool_names: &[],
                foreign_language_names: &[],
                session_env: None,
                worker_entry: Some(Path::new("/missing/process-entry.js")),
                env_passthrough: None,
                scope_helper: false,
                memory: None,
            },
            &abort.signal(),
        ),
    )
    .await
    .expect("bounded startup");
    assert!(result.is_err());
    assert_eq!(slot.mode(), JavaScriptKernelMode::Process);
    assert!(!slot.present());
}

async fn cell(kernel: &JavaScriptKernel, id: &str, code: &str) -> Value {
    tokio::time::timeout(
        Duration::from_secs(10),
        kernel.run(
            KernelRunInput {
                cell_id: id.into(),
                code: code.into(),
                timeout_ms: Some(5000),
            },
            |_| {},
        ),
    )
    .await
    .expect("bounded cell")
    .expect("result")
}

#[tokio::test]
async fn direct_process_preserves_state_and_replaces_crashed_child() {
    let kernel = tokio::time::timeout(
        Duration::from_secs(10),
        JavaScriptKernel::start_with_memory(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "process-e2e",
            JavaScriptKernelStart {
                isolation: JsIsolation::Process,
                parallel_pool_width: 2,
                session_env: None,
                connection: connection(),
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
    .expect("process kernel");
    let identity = cell(&kernel, "identity", "globalThis.processMarker = 41; [process.pid, (await import('node:worker_threads')).isMainThread]").await;
    let identity: Value =
        serde_json::from_str(identity["valueRepr"].as_str().expect("identity")).expect("json");
    assert_eq!(identity[0], kernel.pid().expect("child pid"));
    assert_eq!(identity[1], true);
    let persisted = cell(&kernel, "persisted", "processMarker + 1").await;
    assert_eq!(persisted["valueRepr"], "42");
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    assert_eq!(persisted["memory"]["measure"], "footprint");
    let crashed = cell(&kernel, "crash", "process.kill(process.pid, 'SIGKILL')").await;
    assert_eq!(crashed["ok"], false);
    let replaced = cell(&kernel, "replaced", "typeof processMarker").await;
    assert_eq!(replaced["valueRepr"], "\"undefined\"");
    assert_eq!(replaced["kernelState"], "restarted");
    // senpi#8106: the crashed child's globals are named in the notice and in `lostGlobals`.
    assert_eq!(replaced["lostGlobals"], json!(["processMarker"]));
    let next = cell(&kernel, "next", "1+1").await;
    assert!(next.get("kernelState").is_none());
    kernel.close().await.expect("close");
}

async fn process_kernel(session: &str) -> JavaScriptKernel {
    tokio::time::timeout(
        Duration::from_secs(10),
        JavaScriptKernel::start_with_memory(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            session,
            JavaScriptKernelStart {
                isolation: JsIsolation::Process,
                parallel_pool_width: 2,
                session_env: None,
                connection: connection(),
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
    .expect("process kernel")
}

#[tokio::test]
async fn given_a_global_when_a_cell_calls_process_exit_then_the_cell_fails_and_the_kernel_keeps_its_globals()
 {
    let kernel = process_kernel("process-exit-guard").await;
    let pid = kernel.pid().expect("child pid");
    cell(&kernel, "define", "globalThis.m = 41").await;

    let exited = cell(&kernel, "exit", "process.exit(9)").await;
    assert_eq!(exited["ok"], false);
    assert_eq!(exited["error"]["name"], "ProcessExitInCell");
    let message = exited["error"]["message"].as_str().expect("message");
    assert!(message.contains("process.exit(9)"), "{message}");

    let kept = cell(&kernel, "kept", "m + 1").await;
    assert_eq!(kept["valueRepr"], "42");
    assert!(kept.get("kernelState").is_none());
    assert_eq!(kernel.pid(), Some(pid));

    let bare = cell(&kernel, "bare", "process.exit()").await;
    assert_eq!(bare["error"]["name"], "ProcessExitInCell");
    let message = bare["error"]["message"].as_str().expect("message");
    assert!(message.contains("process.exit(0)"), "{message}");

    let dir = tempfile::tempdir().expect("module dir");
    let module = dir.path().join("exits.mjs");
    std::fs::write(&module, "process.exit(1);\nexport const never = true;\n").expect("module");
    let url = format!("file://{}", module.to_string_lossy().replace('\\', "/"));
    let url = if url.starts_with("file:///") {
        url
    } else {
        url.replacen("file://", "file:///", 1)
    };
    let imported = cell(&kernel, "import", &format!("await import({url:?})")).await;
    assert_eq!(imported["ok"], false);
    assert_eq!(imported["error"]["name"], "ProcessExitInCell");
    let message = imported["error"]["message"].as_str().expect("message");
    assert!(message.contains("process.exit(1)"), "{message}");

    let survived = cell(&kernel, "survived", "m").await;
    assert_eq!(survived["valueRepr"], "41");
    assert!(survived.get("kernelState").is_none());
    kernel.close().await.expect("close");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn given_the_exit_guard_when_the_host_closes_the_channel_then_the_kernel_process_ends() {
    let kernel = process_kernel("process-exit-close").await;
    let pid = kernel.pid().expect("child pid");
    cell(&kernel, "exit", "process.exit(2)").await;
    // close() returns after the kernel actor has observed the child's exit.
    kernel.close().await.expect("close");
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}
