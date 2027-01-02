use maho_codemode::{
    extension::session_manager_proxy::{
        SessionDisposeFuture, SessionManagerLifecycle, SessionManagerProxy,
    },
    kernels::js::context_manager::JavaScriptKernel,
    tool::{
        detached_cell_manager::EvalDetachedCellManager, eval_tool::create_eval_tool,
        eval_tool_options::*, image_resize::*, types::*,
    },
};
use maho_tools::definition::{AbortSignal, ToolCall};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Manager(Arc<JavaScriptKernel>);
impl EvalKernelManager for Manager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}
impl SessionManagerLifecycle for Manager {
    fn dispose(&self) -> SessionDisposeFuture<'_> {
        Box::pin(async { self.0.close().await.map_err(|error| error.to_string()) })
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
struct Executor(tokio::sync::mpsc::UnboundedSender<()>);
impl maho_codemode::bridges::output_bridge::OutputExecuteTool for Executor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        options: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async move {
            self.0.send(()).expect("host call receiver");
            options
                .signal
                .expect("host call cancellation signal")
                .cancelled()
                .await;
            Err(maho_ext_api::ExecuteToolError {
                code: maho_ext_api::ExecuteToolErrorCode::Blocked,
                tool_name: "park".into(),
                message: "cancelled host call".into(),
                active_tools: vec![],
            })
        })
    }
}

struct CapacityKernel {
    admitted: tokio::sync::mpsc::UnboundedSender<String>,
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<serde_json::Value>>>,
}

struct PanickingExecutor {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Notify>,
}
impl maho_codemode::bridges::output_bridge::OutputExecuteTool for PanickingExecutor {
    fn execute_tool<'a>(
        &'a self,
        _: &'a str,
        _: serde_json::Value,
        _: maho_ext_api::ExecuteToolOptions,
    ) -> maho_ext_api::ExecuteToolFuture<'a> {
        Box::pin(async move {
            self.entered.send(()).expect("host entered");
            self.release.notified().await;
            panic!("host tool panic fixture");
        })
    }
}

#[tokio::test]
async fn host_tool_panic_settles_cell_and_releases_kernel_queue() {
    for detached in [false, true] {
        let kernel = Arc::new(
            JavaScriptKernel::start(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
                "panic-lifecycle",
                4,
                None,
            )
            .await
            .expect("kernel"),
        );
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
        let (entered, mut host_calls) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let (settled, mut settlements) = tokio::sync::mpsc::unbounded_channel();
        let (registered, mut registrations) = tokio::sync::mpsc::unbounded_channel();
        let (released, mut releases) = tokio::sync::mpsc::unbounded_channel();
        let mut options = CreateEvalToolOptions::new(
            Arc::new(Manager(kernel.clone())),
            Arc::new(PanickingExecutor {
                entered,
                release: release.clone(),
            }),
            cells.clone(),
            Arc::new(Images),
        );
        options.mode = "tui".into();
        options.on_cell_settled = Some(Arc::new(move |event| {
            settled.send(event).expect("settled receiver");
        }));
        options.register_detached_cell_job = Some(Arc::new(move |id, _, _| {
            registered.send(id).expect("registration receiver");
            let released = released.clone();
            Box::new(move || {
                released.send(()).expect("release receiver");
            })
        }));
        let options = Arc::new(options);
        let tool = create_eval_tool(options.clone()).expect("eval tool");
        let steering = maho_ext_api::AbortSignal::default();
        let steering_signal = steering.clone();
        let run = tokio::spawn(async move {
            maho_codemode::tool::run_eval_cell::run_eval_cell(
                options,
                EvalCellInvocation {
                    cell_id: "panicking-cell".into(),
                    input: EvalToolInput {
                        language: EvalLanguage::Js,
                        code: "await tool.crash({})".into(),
                        summary: "panic recovery".into(),
                        action: None,
                        timeout: None,
                        on_timeout: Some(TimeoutBehavior::Detach),
                        reset: None,
                        isolate: None,
                    },
                    signal: maho_ai::utils::abort::AbortController::new().signal(),
                    steering_signal: Some(steering_signal),
                    on_update: None,
                    context: None,
                    model: None,
                    mode: "tui".into(),
                    owner_session_id: None,
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), host_calls.recv())
            .await
            .expect("host started")
            .expect("host event");
        if detached {
            steering.abort();
        }
        let mut run = Some(run);
        if detached {
            let result = tokio::time::timeout(Duration::from_secs(5), run.take().expect("run"))
                .await
                .expect("detached")
                .expect("join")
                .expect("result");
            assert_eq!(result.details["cells"][0]["status"], "detached");
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), registrations.recv())
                    .await
                    .expect("job registered")
                    .as_deref(),
                Some("panicking-cell")
            );
        }

        release.notify_one();

        tokio::time::timeout(Duration::from_secs(10), settlements.recv())
            .await
            .expect("settled")
            .expect("settlement event");
        if detached {
            tokio::time::timeout(Duration::from_secs(5), releases.recv())
                .await
                .expect("job released")
                .expect("release event");
        } else {
            assert!(registrations.try_recv().is_err());
        }
        if let Some(run) = run {
            let error = run
                .await
                .expect("join")
                .expect_err("panic returned as error");
            assert!(error.to_string().contains("host tool panic fixture"));
        }
        assert_eq!(
            cells
                .lock()
                .expect("cells")
                .peek("panicking-cell")
                .expect("snapshot")
                .state,
            maho_codemode::tool::detached_cell_contract::EvalDetachedCellState::Failed
        );
        assert!(
            cells
                .lock()
                .expect("cells")
                .live_cells(None, None)
                .is_empty()
        );
        let next = tokio::time::timeout(
            Duration::from_secs(10),
            (tool.execute)(ToolCall {
                id: "after-panic",
                params: json!({"language":"js","code":"print(42)","summary":"queue recovered"}),
                signal: AbortSignal::default(),
                on_update: None,
                context: None,
            }),
        )
        .await;
        kernel.close().await.expect("close kernel");
        assert_ne!(
            next.expect("next cell finishes")
                .expect("next result")
                .is_error,
            Some(true)
        );
    }
}
#[tokio::test]
async fn load_magic_runs_the_file_read_when_its_turn_comes() {
    let root = tempfile::tempdir().expect("root");
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "load-magic",
            4,
            None,
        )
        .await
        .expect("kernel"),
    );
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let options = Arc::new(CreateEvalToolOptions::new(
        Arc::new(Manager(kernel.clone())),
        Arc::new(Executor(sender)),
        cells,
        Arc::new(Images),
    ));
    let run = |code: &str| {
        maho_codemode::tool::run_eval_cell::run_eval_cell(
            options.clone(),
            EvalCellInvocation {
                cell_id: format!("load-{}", code.len()),
                input: EvalToolInput {
                    language: EvalLanguage::Js,
                    code: code.into(),
                    summary: "load".into(),
                    action: None,
                    timeout: None,
                    on_timeout: Some(TimeoutBehavior::Error),
                    reset: None,
                    isolate: None,
                },
                signal: maho_ai::utils::abort::AbortController::new().signal(),
                steering_signal: None,
                on_update: None,
                context: Some(EvalInvocationContext {
                    model: None,
                    cwd: root.path().into(),
                    thinking_level: None,
                    goal_store_file: None,
                }),
                model: None,
                mode: "print".into(),
                owner_session_id: None,
            },
        )
    };
    std::fs::write(
        root.path().join("cell.js"),
        "globalThis.loaded = 6 * 7; print(loaded)",
    )
    .expect("cell file");
    let loaded = tokio::time::timeout(Duration::from_secs(10), run("%load cell.js"))
        .await
        .expect("bounded")
        .expect("loaded");
    let missing = tokio::time::timeout(Duration::from_secs(10), run("%load nope.js"))
        .await
        .expect("bounded");
    kernel.close().await.expect("close kernel");
    assert!(
        serde_json::to_string(&loaded.content)
            .expect("content")
            .contains("42"),
        "{:?}",
        loaded.content
    );
    let missing = match missing {
        Ok(result) => serde_json::to_string(&result.content).expect("content"),
        Err(error) => error.to_string(),
    };
    assert!(missing.contains("file not found: nope.js"), "{missing}");
}
impl EvalKernel for CapacityKernel {
    fn run(&self, input: EvalKernelRunInput) -> EvalKernelFuture<'_, serde_json::Value> {
        Box::pin(async move {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            self.pending
                .lock()
                .map_err(|error| error.to_string())?
                .insert(input.cell_id.clone(), sender);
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
        _: &'a str,
        id: Option<&'a str>,
    ) -> EvalKernelFuture<'a, KernelInterruptHandle> {
        Box::pin(async move {
            if let Some(id) = id
                && let Some(sender) = self
                    .pending
                    .lock()
                    .map_err(|error| error.to_string())?
                    .remove(id)
            {
                let _=sender.send(json!({"type":"result","cellId":id,"ok":false,"error":{"message":"interrupted"},"durationMs":0}));
            }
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
        panic!("capacity fixture has no host calls")
    }
    fn reset(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn close(&self) -> EvalKernelFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}
struct CapacityManager(Arc<CapacityKernel>);
impl EvalKernelManager for CapacityManager {
    fn get_kernel(&self, _: EvalLanguage) -> EvalKernelFuture<'_, Arc<dyn EvalKernel>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn EvalKernel>) })
    }
}

#[tokio::test(start_paused = true)]
async fn resolved_file_and_environment_capacity_is_enforced_by_callable() {
    use maho_codemode::{
        config::settings::*, tool::detached_cell_manager::DetachedCellManagerOptions,
    };
    for (file, environment, capacity) in [
        (json!({}), None, 15),
        (json!({"maxDetachedCells":4}), None, 4),
        (json!({"maxDetachedCells":4}), Some("2"), 2),
        (json!({"maxDetachedCells":4}), Some("0"), 4),
        (json!({"maxDetachedCells":4}), Some("bad"), 4),
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".omo")).unwrap();
        std::fs::write(root.path().join(".omo/codemode.json"), file.to_string()).unwrap();
        let mut loaded = load_codemode_settings_for_project(root.path(), root.path(), None, true)
            .await
            .unwrap();
        assert!(loaded.warnings.is_empty());
        let environment = environment
            .map(|value| {
                Environment::from([("SENPI_CODEMODE_MAX_DETACHED_CELLS".into(), value.into())])
            })
            .unwrap_or_default();
        loaded.settings.max_detached_cells =
            resolve_max_detached_cells(&loaded.settings, &environment);
        loaded.settings.foreground_window_seconds = 1.0;
        let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(
            DetachedCellManagerOptions {
                max_detached_cells: loaded.settings.max_detached_cells.ceil() as usize,
                ..Default::default()
            },
        )));
        let (sender, mut admitted) = tokio::sync::mpsc::unbounded_channel();
        let kernel = Arc::new(CapacityKernel {
            admitted: sender,
            pending: Mutex::new(HashMap::new()),
        });
        let (host, _unused) = tokio::sync::mpsc::unbounded_channel();
        let tool = create_eval_tool(Arc::new(CreateEvalToolOptions {
            bindings: None,
            completion_handles: std::sync::Arc::new(Default::default()),
            resolve_secret_for_fill: None,
            eval_handle_host: None,
            owner_session_id: None,
            register_detached_cell_job: None,
            kernel_manager: Arc::new(CapacityManager(kernel)),
            executor: Arc::new(Executor(host)),
            list_tools: None,
            complete: None,
            settings: loaded.settings,
            artifacts_dir: None,
            image_sdk: Arc::new(Images),
            cell_manager: cells.clone(),
            on_cell_settled: None,
            prompt: Default::default(),
            runtimes: HashMap::new(),
            mode: "tui".into(),
            active_kernel_preludes: None,
        }))
        .unwrap();
        for index in 0..=capacity {
            let execute = tool.execute.clone();
            let call = tokio::spawn(async move {
                execute(ToolCall {
                    id: &format!("capacity-{index}"),
                    params: json!({"language":"js","code":"fixture","summary":"capacity"}),
                    signal: AbortSignal::default(),
                    on_update: None,
                    context: None,
                })
                .await
            });
            assert_eq!(admitted.recv().await.unwrap(), format!("capacity-{index}"));
            tokio::time::advance(Duration::from_secs(1)).await;
            let result = call.await.unwrap().unwrap();
            let details = result.details.as_ref().unwrap();
            if index < capacity {
                assert_eq!(details["cells"][0]["status"], "detached");
            } else {
                assert_eq!(details["isError"], true);
                assert_eq!(details["code"], "eval_background_capacity_reached");
                assert_eq!(details["cells"][0]["status"], "cancelled");
            }
        }
        let refused = cells
            .lock()
            .unwrap()
            .peek(&format!("capacity-{capacity}"))
            .unwrap();
        assert_eq!(
            refused.state,
            maho_codemode::tool::detached_cell_contract::EvalDetachedCellState::Cancelled
        );
        assert_eq!(cells.lock().unwrap().list().0.len(), capacity);
        EvalDetachedCellManager::dispose(&cells).await.unwrap();
        assert!(cells.lock().unwrap().list().0.is_empty());
    }
}

#[tokio::test]
async fn callable_eval_is_cancelled_by_session_replacement_before_worker_retirement() {
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "callable-lifecycle",
            4,
            None,
        )
        .await
        .unwrap(),
    );
    let proxy = Arc::new(SessionManagerProxy::default());
    assert!(
        proxy
            .replace(proxy.begin_replacement(), Arc::new(Manager(kernel.clone())))
            .await
    );
    let (started, mut events) = tokio::sync::mpsc::unbounded_channel();
    let options = Arc::new(CreateEvalToolOptions {
        bindings: None,
        completion_handles: std::sync::Arc::new(Default::default()),
        resolve_secret_for_fill: None,
        eval_handle_host: None,
        owner_session_id: None,
        register_detached_cell_job: None,
        kernel_manager: proxy.clone(),
        executor: Arc::new(Executor(started)),
        list_tools: None,
        complete: None,
        settings: Default::default(),
        artifacts_dir: None,
        image_sdk: Arc::new(Images),
        cell_manager: Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default()))),
        on_cell_settled: None,
        prompt: Default::default(),
        runtimes: HashMap::new(),
        mode: "print".into(),
        active_kernel_preludes: None,
    });
    let tool = create_eval_tool(options).unwrap();
    let execute = tool.execute.clone();
    let mut run = tokio::spawn(async move {
        execute(ToolCall { id:"lifecycle-cell", params:json!({"language":"js","code":"await tool.park({}); 42", "summary":"lifecycle proof", "on_timeout":"error"}), signal:AbortSignal::default(), on_update:None, context:None }).await
    });
    let startup = tokio::time::timeout(Duration::from_secs(10), events.recv()).await;
    let result = if matches!(&startup, Ok(Some(()))) {
        proxy.begin_replacement();
        Some(tokio::time::timeout(Duration::from_secs(2), &mut run).await)
    } else {
        None
    };
    if !matches!(&result, Some(Ok(_))) {
        run.abort();
        let _ = run.await;
    }
    proxy.dispose().await;
    let closed = kernel.close().await;
    startup
        .expect("host callback must arrive before replacement")
        .expect("host callback channel closed");
    closed.unwrap();
    assert!(kernel.pid().is_none());
    eprintln!("cleanup: callable-lifecycle worker closed; pid None");
    let result = result
        .unwrap()
        .expect("replacement must cancel the actual callable before disposal")
        .unwrap();
    let result = result.unwrap();
    assert_eq!(
        result.details.as_ref().unwrap()["cells"][0]["status"],
        "error",
        "{result:?}"
    );
    let listed = (tool.execute)(ToolCall {
        id: "list-after-dispose",
        params: json!({"action":"list"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .unwrap();
    assert!(listed.details.is_some());
    let rejected = (tool.execute)(ToolCall {
        id: "run-after-dispose",
        params: json!({"language":"js","code":"42","summary":"reject stale session"}),
        signal: AbortSignal::default(),
        on_update: None,
        context: None,
    })
    .await
    .unwrap_err();
    assert!(rejected.to_string().contains("disposed"));
}

fn capacity_tool(
    settings: maho_codemode::config::settings::CodemodeSettings,
    max_detached_cells: usize,
) -> maho_tools::definition::ToolDefinition {
    use maho_codemode::tool::detached_cell_manager::DetachedCellManagerOptions;
    let (admitted, _admitted) = tokio::sync::mpsc::unbounded_channel();
    let (host, _host) = tokio::sync::mpsc::unbounded_channel();
    let kernel = Arc::new(CapacityKernel {
        admitted,
        pending: Mutex::new(HashMap::new()),
    });
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(
        DetachedCellManagerOptions {
            max_detached_cells,
            ..Default::default()
        },
    )));
    create_eval_tool(Arc::new(CreateEvalToolOptions {
        bindings: None,
        completion_handles: Arc::new(Default::default()),
        resolve_secret_for_fill: None,
        eval_handle_host: None,
        owner_session_id: None,
        register_detached_cell_job: None,
        kernel_manager: Arc::new(CapacityManager(kernel)),
        executor: Arc::new(Executor(host)),
        list_tools: None,
        complete: None,
        settings,
        artifacts_dir: None,
        image_sdk: Arc::new(Images),
        cell_manager: cells,
        on_cell_settled: None,
        prompt: Default::default(),
        runtimes: HashMap::new(),
        mode: "print".into(),
        active_kernel_preludes: None,
    }))
    .expect("eval tool")
}

#[test]
fn description_teaches_resolved_run_budget_and_detached_capacity() {
    let settings = maho_codemode::config::settings::CodemodeSettings {
        run_budget_seconds: 42.0,
        ..Default::default()
    };
    let tool = capacity_tool(settings, 4);
    assert!(
        tool.description.contains("capped at 42s"),
        "{}",
        tool.description
    );
    assert!(
        tool.description
            .contains("up to 4 background cells per session"),
        "{}",
        tool.description
    );
}

/// senpi#7986 review: exercises the real detached-cell job registration, invokes its stop closure
/// through `EvalDetachedCellManager::stop`, asserts the cell terminates and releases its job
/// registration, and verifies a second stop after settlement is idempotent.
#[tokio::test]
async fn detached_eval_cell_job_stop_terminates_cell_and_is_idempotent() {
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "interrupt-stop-lifecycle",
            4,
            None,
        )
        .await
        .expect("kernel"),
    );
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
    let (entered, mut host_calls) = tokio::sync::mpsc::unbounded_channel();
    let (settled, mut settlements) = tokio::sync::mpsc::unbounded_channel();
    let (registered, mut registrations) = tokio::sync::mpsc::unbounded_channel();
    let (released, mut releases) = tokio::sync::mpsc::unbounded_channel();
    let mut options = CreateEvalToolOptions::new(
        Arc::new(Manager(kernel.clone())),
        Arc::new(Executor(entered)),
        cells.clone(),
        Arc::new(Images),
    );
    options.mode = "tui".into();
    options.on_cell_settled = Some(Arc::new(move |event| {
        settled.send(event).expect("settled receiver");
    }));
    options.register_detached_cell_job = Some(Arc::new(move |id, description, stop| {
        registered
            .send((id, description, stop))
            .expect("registration receiver");
        let released = released.clone();
        Box::new(move || {
            released.send(()).expect("release receiver");
        })
    }));
    let options = Arc::new(options);
    let _tool = create_eval_tool(options.clone()).expect("eval tool");
    let steering = maho_ext_api::AbortSignal::default();
    let steering_signal = steering.clone();
    let run = tokio::spawn(async move {
        maho_codemode::tool::run_eval_cell::run_eval_cell(
            options,
            EvalCellInvocation {
                cell_id: "stop-cell".into(),
                input: EvalToolInput {
                    language: EvalLanguage::Js,
                    code: "await tool.park({})".into(),
                    summary: "watch work".into(),
                    action: None,
                    timeout: None,
                    on_timeout: Some(TimeoutBehavior::Detach),
                    reset: None,
                    isolate: None,
                },
                signal: maho_ai::utils::abort::AbortController::new().signal(),
                steering_signal: Some(steering_signal),
                on_update: None,
                context: None,
                model: None,
                mode: "tui".into(),
                owner_session_id: None,
            },
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), host_calls.recv())
        .await
        .expect("host started")
        .expect("host event");
    steering.abort();
    let result = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("detached")
        .expect("join")
        .expect("result");
    assert_eq!(result.details["cells"][0]["status"], "detached");

    let (job_id, description, stop_fn) =
        tokio::time::timeout(Duration::from_secs(5), registrations.recv())
            .await
            .expect("job registered")
            .expect("registration payload");
    assert_eq!(job_id, "stop-cell");
    assert_eq!(description.as_deref(), Some("watch work"));

    tokio::time::timeout(Duration::from_secs(10), stop_fn(Some("turn-1".to_owned())))
        .await
        .expect("stop bounded")
        .expect("detached cell stop succeeds");

    tokio::time::timeout(Duration::from_secs(10), settlements.recv())
        .await
        .expect("settled")
        .expect("settlement event");
    tokio::time::timeout(Duration::from_secs(5), releases.recv())
        .await
        .expect("job released")
        .expect("release event");

    let state = cells
        .lock()
        .expect("cells")
        .peek("stop-cell")
        .expect("snapshot")
        .state;
    assert_eq!(
        state,
        maho_codemode::tool::detached_cell_contract::EvalDetachedCellState::Cancelled
    );

    // Calling the stop closure again once settled stays idempotent (no spurious failure under abort race).
    tokio::time::timeout(Duration::from_secs(5), stop_fn(Some("turn-1".to_owned())))
        .await
        .expect("idempotent stop bounded")
        .expect("idempotent stop after settlement");
    kernel.close().await.expect("close kernel");
}

/// senpi#7986 (PR #391 review): the closest real-component path the split crates allow without new
/// production hooks - a real `AgentSession` running a turn, a real codemode detached eval cell
/// registered into that session's run-background registry with the same registrar shape
/// `crates/maho-codemode/src/lib.rs` builds (`RunBackgroundJobKind::EvalCell` + the
/// `register_detached_cell_job` stop closure over `EvalDetachedCellManager::stop`), then
/// `interrupt { background: "stop" }` through `maho_rpc::interrupt_running_turn`. Asserts the answer
/// names `{"kind":"eval_cell","id":"stop-cell"}` and the cell actually ended (`Cancelled`). The full
/// production wiring (lib.rs registrar through session start) remains covered by
/// `detached_eval_cell_job_stop_terminates_cell_and_is_idempotent` for the stop closure itself.
#[tokio::test]
async fn interrupt_background_stop_names_real_detached_eval_cell_and_ends_it() {
    use maho_ai::providers::faux::{
        FauxAssistantMessageOptions, RegisterFauxProviderOptions, faux_assistant_message,
        faux_provider, faux_streams,
    };
    use maho_ai::types::{ContentBlock, StopReason, ToolCall};
    use maho_core::agent_session::{AgentSession, AgentSessionConfig};

    let directory = tempfile::tempdir().expect("directory");
    let cwd = directory.path().to_string_lossy().into_owned();
    let provider = faux_provider(RegisterFauxProviderOptions {
        api: Some("faux".into()),
        provider: Some("faux".into()),
        tokens_per_second: Some(0.0),
        ..Default::default()
    })
    .expect("valid faux provider");
    let model = provider.get_model(Some("faux-1")).expect("model");
    provider.set_responses(vec![
        faux_assistant_message(
            vec![ContentBlock::ToolCall(ToolCall {
                id: "call-hold".into(),
                name: "hold".into(),
                arguments: Default::default(),
                ..Default::default()
            })],
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::ToolUse),
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message(
            "unreached",
            FauxAssistantMessageOptions {
                stop_reason: Some(StopReason::Stop),
                timestamp: Some(0),
                ..Default::default()
            },
        )
        .into(),
    ]);
    let streams = faux_streams(provider.core.clone());
    let stream_fn: maho_agent::types::StreamFn = Arc::new(move |model, context, options| {
        let mut context = context.clone();
        context.system_prompt = context.system_prompt.filter(|prompt| !prompt.is_empty());
        streams.stream_simple(model, &context, options.map(|options| options.simple))
    });
    let auth_path = directory.path().join("auth.json");
    maho_core::auth_storage::AuthStorage::create(&auth_path.to_string_lossy())
        .set("faux", Some(json!({"type": "api_key", "key": "faux-key"})))
        .expect("seed faux credential");
    let runtime = maho_core::model_runtime::ModelRuntime::create_sync(
        maho_core::model_runtime::CreateModelRuntimeOptions {
            models_path: Some(directory.path().join("models.json")),
            auth_path: Some(auth_path),
            providers: Some(vec![provider.provider.clone()]),
            agent_dir: Some(directory.path().to_owned()),
            allow_model_network: Some(false),
            refresh_on_create: Some(false),
            ..Default::default()
        },
    )
    .expect("valid model runtime");
    let session = AgentSession::new(AgentSessionConfig {
        agent: maho_agent::Agent::new(maho_agent::AgentOptions {
            initial_state: Some(maho_agent::agent::PartialAgentState {
                model: Some(model),
                ..Default::default()
            }),
            stream_fn: Some(stream_fn),
            ..Default::default()
        }),
        session_manager: maho_core::session_manager::SessionManager::in_memory(&cwd, None, None),
        settings_manager: maho_core::settings_manager::SettingsManager::from_storage(
            Box::new(maho_core::settings_manager::InMemorySettingsStorage::default()),
            false,
        ),
        cwd: cwd.clone(),
        agent_dir: Some(cwd),
        fallback_now: Some(Arc::new(|| 0.0)),
        retry_random: Some(Arc::new(|| 0.5)),
        scoped_models: Vec::new(),
        favorite_models: Vec::new(),
        flag_values: Default::default(),
        custom_tools: Vec::new(),
        model_runtime: Some(runtime),
        model_registry: None,
        uses_default_stream_function: Some(false),
        initial_active_tool_names: None,
        default_tool_names: None,
        eval_only_tool_names: None,
        allowed_tool_names: None,
        excluded_tool_names: None,
        base_tools_override: None,
        session_start_event: None,
        auto_title_sessions: Some(false),
    })
    .expect("session");
    let session = Arc::new(session);

    // The turn parks inside this tool until the interrupt aborts it, so the session is genuinely
    // streaming (and the run is active) when the cell registers and the interrupt lands.
    let (hold_started_tx, mut hold_started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (hold_release_tx, hold_release_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let hold_release = Arc::new(tokio::sync::Mutex::new(hold_release_rx));
    let hold_started = Arc::new(hold_started_tx);
    let hold_tool = maho_agent::types::AgentTool {
        label: "hold".into(),
        prepare_arguments: None,
        execute: Arc::new(move |_, _, signal, _| {
            let hold_started = hold_started.clone();
            let hold_release = hold_release.clone();
            Box::pin(async move {
                hold_started.send(()).expect("hold start receiver");
                let signal = signal.expect("running tool cancellation signal");
                tokio::select! {
                    _ = signal.cancelled() => {}
                    result = async { hold_release.lock().await.recv().await } => {
                        result.expect("hold release");
                    }
                }
                maho_agent::types::AgentToolResult::text("released")
            })
        }),
        replay: None,
        execution_mode: None,
        tool: maho_ai::types::Tool {
            name: "hold".into(),
            description: "Hold".into(),
            parameters: json!({"type": "object"}),
            output_schema: None,
            freeform: None,
            constrained_sampling: None,
        },
    };
    session.agent().set_tools(vec![hold_tool]);

    let session_for_prompt = session.clone();
    let prompt_task = tokio::spawn(async move {
        session_for_prompt
            .prompt("keep going", Default::default())
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), hold_started_rx.recv())
        .await
        .expect("hold tool start deadline")
        .expect("hold tool started");
    assert!(session.is_streaming());

    // A real detached codemode cell, registered into the real session exactly as lib.rs'
    // registrar does: `RunBackgroundJobKind::EvalCell` under the running turn, stop closure from
    // `register_detached_cell_job` over the real cell manager.
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "interrupt-stop-session",
            4,
            None,
        )
        .await
        .expect("kernel"),
    );
    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
    let (entered, mut host_calls) = tokio::sync::mpsc::unbounded_channel();
    let mut options = CreateEvalToolOptions::new(
        Arc::new(Manager(kernel.clone())),
        Arc::new(Executor(entered)),
        cells.clone(),
        Arc::new(Images),
    );
    options.mode = "tui".into();
    let session_for_register = session.clone();
    options.register_detached_cell_job = Some(Arc::new(move |cell_id, description, stop| {
        session_for_register.register_run_background_job(maho_ext_api::RunBackgroundJob {
            kind: maho_ext_api::RunBackgroundJobKind::EvalCell,
            id: cell_id,
            description,
            stop,
        })
    }));
    let options = Arc::new(options);
    let _tool = create_eval_tool(options.clone()).expect("eval tool");
    let steering = maho_ext_api::AbortSignal::default();
    let steering_signal = steering.clone();
    let run = tokio::spawn(async move {
        maho_codemode::tool::run_eval_cell::run_eval_cell(
            options,
            EvalCellInvocation {
                cell_id: "stop-cell".into(),
                input: EvalToolInput {
                    language: EvalLanguage::Js,
                    code: "await tool.park({})".into(),
                    summary: "watch work".into(),
                    action: None,
                    timeout: None,
                    on_timeout: Some(TimeoutBehavior::Detach),
                    reset: None,
                    isolate: None,
                },
                signal: maho_ai::utils::abort::AbortController::new().signal(),
                steering_signal: Some(steering_signal),
                on_update: None,
                context: None,
                model: None,
                mode: "tui".into(),
                owner_session_id: None,
            },
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), host_calls.recv())
        .await
        .expect("host started")
        .expect("host event");
    steering.abort();
    let result = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("detached")
        .expect("join")
        .expect("result");
    assert_eq!(result.details["cells"][0]["status"], "detached");

    // `interrupt { background: "stop" }` through the real RPC entry point.
    let session_for_abort = session.clone();
    let outcome = tokio::time::timeout(
        Duration::from_secs(15),
        maho_rpc::session_control_actions_data::interrupt_running_turn(
            &session,
            None,
            Some("stop"),
            || async move { session_for_abort.abort().await },
        ),
    )
    .await
    .expect("interrupt bounded");
    assert!(outcome.interrupted);
    let background = outcome.background.expect("background stop outcome");
    assert!(
        background.stopped.iter().any(|job| {
            job.kind == maho_ext_api::RunBackgroundJobKind::EvalCell && job.id == "stop-cell"
        }),
        "stopped names the eval cell: {background:?}"
    );
    assert_eq!(
        serde_json::to_value(&background).expect("wire")["stopped"],
        json!([{"kind": "eval_cell", "id": "stop-cell", "description": "watch work"}])
    );

    let _ = hold_release_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), prompt_task)
        .await
        .expect("interrupted prompt deadline")
        .expect("prompt task")
        .expect("prompt result");
    assert!(!session.is_streaming());

    let state = cells
        .lock()
        .expect("cells")
        .peek("stop-cell")
        .expect("snapshot")
        .state;
    assert_eq!(
        state,
        maho_codemode::tool::detached_cell_contract::EvalDetachedCellState::Cancelled
    );
    kernel.close().await.expect("close kernel");
}

// senpi#7945: a real JS cell reaches the session's secret resolver through the installed realm hook,
// reserved `__secret_fill__` dispatch, and `CreateEvalToolOptions.resolve_secret_for_fill`.
#[tokio::test]
async fn real_js_cell_secret_fill_hook_reaches_session_resolver() {
    let kernel = Arc::new(
        JavaScriptKernel::start(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            "secret-fill-e2e",
            4,
            None,
        )
        .await
        .expect("kernel"),
    );
    let resolvers = maho_ext_api::SecretResolvers::new();
    resolvers
        .register(maho_ext_api::SecretResolverRegistration {
            prefix: "typevault://mail-otp/".into(),
            resolve: Arc::new(|_| {
                Box::pin(async { Ok(maho_ext_api::SecretResolverAnswer::Value("493817".into())) })
            }),
            extension_path: "test".into(),
        })
        .expect("register resolver");
    let scrub = maho_ext_api::FilledSecretScrub::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_resolver = Arc::clone(&seen);
    let resolvers_hook = resolvers.clone();
    let scrub_hook = scrub.clone();

    let cells = Arc::new(Mutex::new(EvalDetachedCellManager::new(Default::default())));
    let (host, _unused) = tokio::sync::mpsc::unbounded_channel();
    let mut options = CreateEvalToolOptions::new(
        Arc::new(Manager(kernel.clone())),
        Arc::new(Executor(host)),
        cells,
        Arc::new(Images),
    );
    options.mode = "print".into();
    options.resolve_secret_for_fill = Some(Arc::new(move |request, signal| {
        seen_resolver
            .lock()
            .expect("seen")
            .push((request.reference.clone(), request.origin.clone()));
        let resolvers = resolvers_hook.clone();
        let scrub = scrub_hook.clone();
        Box::pin(async move { Ok(resolvers.resolve(&request, Some(&scrub), signal).await) })
    }));
    let tool = create_eval_tool(Arc::new(options)).expect("eval tool");
    let code = r#"
        const hook = globalThis[Symbol.for("omowright/secret-resolver/v1")];
        const found = await hook({ ref: "typevault://mail-otp/abc", origin: "https://accounts.example.com" });
        const missing = await hook({ ref: "unknown://x", origin: "https://accounts.example.com" });
        print(JSON.stringify({ found, missing }));
    "#;
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        (tool.execute)(ToolCall {
            id: "secret-fill-cell",
            params: json!({
                "language": "js",
                "code": code,
                "summary": "verify secret fill hook",
                "on_timeout": "error"
            }),
            signal: AbortSignal::default(),
            on_update: None,
            context: None,
        }),
    )
    .await;
    kernel.close().await.expect("close kernel");
    let result = outcome.expect("cell finished").expect("cell succeeded");
    assert_ne!(result.is_error, Some(true), "{result:?}");
    let rendered = serde_json::to_string(&result.content).expect("serialize result");
    assert!(rendered.contains("493817"), "{rendered}");
    assert!(rendered.contains("no_resolver"), "{rendered}");
    assert_eq!(
        seen.lock().expect("seen").as_slice(),
        [
            (
                "typevault://mail-otp/abc".to_owned(),
                "https://accounts.example.com".to_owned()
            ),
            (
                "unknown://x".to_owned(),
                "https://accounts.example.com".to_owned()
            ),
        ]
    );
    assert_eq!(
        scrub.text("otp 493817"),
        format!("otp {}", maho_ext_api::FILLED_SECRET_MASK)
    );
}
