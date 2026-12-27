//! MEDIUM 1/3/4 (merge-gate PR #260 re-review): the kernel shell entry computed through the
//! real ExtensionContext / SessionStart path reaches a live cell (trusted and untrusted),
//! an inherited `SENPI_KERNEL_BASH` is replaced/deleted, and the process entry's `Worker`
//! observes a cell-ownership patch (senpi#4527). Mirrors extension_factory.rs's harness.
//! The kernel shell entry computed through the real ExtensionContext / SessionStart path
//! reaches a live cell. The shell resolution itself is forced win32 (as the unit tests do),
//! so the same assertions hold on the Linux CI runner where the host is not win32.
use maho_codemode::kernels::kernel_path_env::KERNEL_BASH_ENV;
use maho_codemode::tool::image_resize::*;
use maho_ext_api::*;
use serde_json::{Value as JsonValue, json};
use std::{path::Path, sync::Arc};

struct Images;
impl EvalImageSdk for Images {
    fn resize_image<'a>(
        &'a self,
        _: Vec<u8>,
        _: &'a str,
        _: Option<usize>,
    ) -> ImageFuture<'a, Option<ResizedImage>> {
        Box::pin(async { panic!("factory setup must not resize images") })
    }
    fn convert_to_png<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ImageFuture<'a, Option<EvalImageContent>> {
        Box::pin(async { panic!("factory setup must not convert images") })
    }
}

struct Session(std::path::PathBuf);
impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        "kernel-shell-env-session"
    }
    fn session_file(&self) -> Option<&Path> {
        Some(&self.0)
    }
}
impl SessionManager for Session {
    fn get_entries(&self) -> Vec<SessionEntry> {
        vec![]
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        vec![]
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}
struct Registry;
impl ModelRegistry for Registry {
    fn get_all(&self) -> Vec<Model> {
        vec![]
    }
    fn get_available(&self) -> Vec<Model> {
        vec![]
    }
    fn find(&self, _: &str, _: &str) -> Option<Model> {
        None
    }
    fn has_configured_auth(&self, _: &Model) -> bool {
        false
    }
    fn get_api_key_for_provider<'a>(&'a self, _: &'a str) -> ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}
struct Ui;
impl ExtensionUi for Ui {
    fn select<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn confirm<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, bool> {
        Box::pin(async { false })
    }
    fn input<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn notify(&self, _: &str, _: NotificationType) {}
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(&self, _: &str, _: Option<WidgetContent>, _: ExtensionWidgetOptions) {}
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("headless".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

#[derive(Default)]
struct Host {
    tools: std::sync::Mutex<Vec<RegisteredTool>>,
}
impl ExtensionActions for Host {
    fn send_message(
        &self,
        _: CustomMessage,
        _: SendMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn send_user_message(
        &self,
        _: UserMessageContent,
        _: SendUserMessageOptions,
    ) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn append_entry(&self, _: &str, _: Option<JsonValue>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_all_tools(&self) -> Result<Vec<ToolInfo>, ExtensionFailure> {
        Ok(self
            .tools
            .lock()
            .map_err(|error| ExtensionFailure::new(error.to_string()))?
            .iter()
            .map(|tool| ToolInfo {
                name: tool.definition.name.clone(),
                label: tool.definition.label.clone(),
                description: tool.definition.description.clone(),
                parameters: tool.definition.parameters.clone(),
                prompt_guidelines: tool.definition.prompt_guidelines.clone(),
                source_info: tool.source_info.clone(),
                exposure: ToolExposure::Direct,
                search_text: None,
                search_keywords: vec![],
                search_group: None,
                allow_lazy_activation: false,
                kernel_prelude: tool.definition.kernel_prelude.clone(),
                eval_only: false,
            })
            .collect())
    }
}
impl ExtensionSessionActions for Host {
    fn set_session_name(&self, _: &str) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_session_name(&self) -> Result<Option<String>, ExtensionFailure> {
        Ok(None)
    }
    fn set_label(&self, _: &str, _: Option<&str>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn execute_tool<'a>(
        &'a self,
        name: &'a str,
        _: JsonValue,
        _: ExecuteToolOptions,
    ) -> ExecuteToolFuture<'a> {
        Box::pin(async move {
            Err(ExecuteToolError {
                code: ExecuteToolErrorCode::UnknownTool,
                tool_name: name.into(),
                message: "unknown fixture tool".into(),
                active_tools: vec![],
            })
        })
    }
    fn get_active_tools(&self) -> Result<Vec<String>, ExtensionFailure> {
        Ok(vec!["eval".into()])
    }
    fn set_active_tools(&self, _: Vec<String>) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn refresh_tools(&self) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn install_registered_tool(&self, tool: RegisteredTool) -> Result<(), ExtensionFailure> {
        let mut tools = self
            .tools
            .lock()
            .map_err(|error| ExtensionFailure::new(error.to_string()))?;
        if let Some(old) = tools
            .iter_mut()
            .find(|old| old.definition.name == tool.definition.name)
        {
            *old = tool;
        } else {
            tools.push(tool);
        }
        Ok(())
    }
    fn register_removed_tool_hint(&self, _: &str, _: &str) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn register_lazy_tool_activator(&self, _: LazyToolActivator) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn get_commands(&self) -> Result<Vec<SlashCommandInfo>, ExtensionFailure> {
        Ok(vec![])
    }
    fn set_model(&self, _: Model) -> ExtensionFuture<'_, bool> {
        Box::pin(async { Ok(true) })
    }
    fn get_thinking_level(&self) -> Result<ThinkingLevel, ExtensionFailure> {
        Ok(ThinkingLevel::Minimal)
    }
    fn set_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_model(&self, _: Model) -> ExtensionFuture<'_, bool> {
        Box::pin(async { Ok(true) })
    }
    fn set_session_thinking_level(&self, _: ThinkingLevel) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn set_session_fast_mode(&self, _: bool) -> Result<(), ExtensionFailure> {
        Ok(())
    }
    fn exec<'a>(
        &'a self,
        _: &'a str,
        _: &'a [String],
        _: &'a Path,
        _: ExecOptions,
    ) -> ExtensionFuture<'a, ExecResult> {
        Box::pin(async { panic!("unexpected host exec") })
    }
    fn relocation_offered(&self) -> bool {
        false
    }
    fn relocation_targets(&self, _: AbortSignal) -> ExtensionFuture<'_, RelocationTargetsResult> {
        Box::pin(async {
            Ok(RelocationTargetsResult::Unavailable {
                reason: "test fixture".into(),
                detail: "no app connected".into(),
            })
        })
    }
    fn request_relocation(
        &self,
        _: RelocationRequest,
        _: AbortSignal,
    ) -> ExtensionFuture<'_, RelocationRequestResult> {
        Box::pin(async {
            Ok(RelocationRequestResult::Unavailable {
                reason: "not_offered".into(),
                detail: "no app connected".into(),
            })
        })
    }
}

fn context(root: &Path, agent_dir: &Path, trusted: bool) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(Ui),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: root.into(),
        agent_dir: agent_dir.into(),
        session_manager: Arc::new(Session(root.join("session.jsonl"))),
        model_registry: Arc::new(Registry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: vec![],
        goal_store_file: None,
        loaded_extension_paths: vec![],
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(move || trusted),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: vec![],
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

fn write_settings(dir: &Path, shell_path: &str) {
    std::fs::create_dir_all(dir).expect("settings dir");
    std::fs::write(
        dir.join("settings.json"),
        format!(r#"{{"shellPath":{shell_path:?}}}"#),
    )
    .expect("settings file");
}

/// Drives the real registration + SessionStart path (the lib.rs handler), then runs one
/// JS cell through the registered eval tool and returns its JSON value. The cell code
/// wraps its result in `JSON.stringify(...)`, mirroring extension_factory.rs's proof cell.
async fn session_start_cell(trusted: bool, code: &str) -> JsonValue {
    session_start_cell_with(
        Fixture {
            trusted,
            windows: true,
            with_settings: true,
        },
        code,
    )
    .await
}

/// How a session is set up: project trust, the forced win32 gate, and whether any
/// `shellPath` setting exists.
struct Fixture {
    trusted: bool,
    windows: bool,
    with_settings: bool,
}

async fn session_start_cell_with(fixture: Fixture, code: &str) -> JsonValue {
    let Fixture {
        trusted,
        windows,
        with_settings,
    } = fixture;
    // lib.rs computes the sessionEnv frame at SessionStart from
    // session_environment_from_extension_context_opts(context, options.kernel_shell_windows, ..).
    // With kernel_shell_windows = Some(true) the win32 entry reaches the frame on any CI host.
    // The fixture does not seed SENPI_KERNEL_BASH on the host: the resolver never reads it
    // (kernel_path_env.rs consults only SENPI_GIT_BASH_PATH), so the only way a cell can see
    // the resolved value is the init frame applied by worker-core applySessionEnvironment.
    let root = tempfile::tempdir().expect("tempdir");
    // The user's configuration home is `<home>/.omo/agent`, kept apart from the project tree so a
    // project file is never read as the user's own.
    let home = root.path().join("home");
    let project = home.join("project");
    let agent = home.join(".omo/agent");
    std::fs::create_dir_all(project.join(".omo")).expect("project config dir");
    if with_settings {
        write_settings(&agent, r"C:\global\bash.exe");
        write_settings(&project.join(".omo"), r"C:\project\bash.exe");
    }
    // load_codemode_settings reads <cwd>/.omo/codemode.json (config/settings.rs:162) for the
    // project and <home>/.omo/agent/codemode.json for the user; isolation js:process selects
    // process-entry.js (worker_startup.rs:57 -> process_worker.rs:17), whose Worker comes from the
    // CJS object. Isolation is a user-only setting, so the user's file has to carry it.
    std::fs::create_dir_all(&agent).expect("agent config dir");
    std::fs::write(
        agent.join("codemode.json"),
        r#"{"isolation":{"js":"process"}}"#,
    )
    .expect("user codemode settings file");
    std::fs::write(
        project.join(".omo/codemode.json"),
        r#"{"languages":{"js":true}}"#,
    )
    .expect("codemode settings file");
    let host = Arc::new(Host::default());
    let runtime = ExtensionRuntime::default();
    runtime.bind(host.clone());
    runtime.bind_session_actions(host.clone());
    let mut api = ExtensionApi::new(
        LoadedExtension::new("codemode", root.path().into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime,
    );
    maho_codemode::register(
        &mut api,
        maho_codemode::CodemodeExtensionOptions {
            image_sdk: Arc::new(Images),
            complete: Arc::new(|_, _| Box::pin(async { panic!("unexpected completion") })),
            home_dir: home.clone(),
            environment: Default::default(),
            js_runtime: maho_codemode::tool::types::EvalRuntimeInfo {
                name: "bun".into(),
                version: "1.4.0".into(),
                path: None,
                isolation: None,
            },
            env_passthrough: None,
            kernel_shell_windows: Some(windows),
            kernel_shell_is_file: Some(Arc::new(|_| true)),
        },
    )
    .expect("register codemode extension");
    let ctx = context(&project, &agent, trusted);
    let mut start = ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        (api.registered.handlers[&EventKind::SessionStart][0])(&mut start, &ctx),
    )
    .await
    .expect("bounded session start")
    .expect("session start handler");
    let execute = host.tools.lock().expect("host tools lock")[0]
        .definition
        .execute
        .clone();
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        execute(maho_tools::definition::ToolCall {
            id: "kernel-shell-env-cell",
            params: json!({"language":"js","code":code,"summary":"kernel shell env","on_timeout":"error"}),
            signal: Default::default(),
            on_update: None,
            context: Some(&ctx),
        }),
    )
    .await;
    let mut shutdown = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        closed: false,
        reason: SessionReason::Quit,
        target_session_file: None,
        signal: None,
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        (api.registered.handlers[&EventKind::SessionShutdown][0])(&mut shutdown, &ctx),
    )
    .await
    .expect("bounded session shutdown")
    .expect("session shutdown handler");
    let result = run.expect("bounded cell").expect("cell execution");
    assert_ne!(
        result.details.as_ref().expect("cell details")["cells"][0]["isError"],
        true,
        "{result:?}"
    );
    let output: String = serde_json::from_str(
        result.details.as_ref().expect("cell details")["cells"][0]["output"]
            .as_str()
            .expect("cell output"),
    )
    .expect("cell output json");
    serde_json::from_str(&output).expect("cell output value")
}

/// A value only the host process holds: the kernel child inherits it at spawn, so a cell can
/// see it only if the sessionEnv frame failed to replace it.
const HOST_ONLY_KERNEL_BASH: &str = r"C:\host-only\bash.exe";

/// Runs one cell under a host whose `SENPI_KERNEL_BASH` is the host-only sentinel, then
/// restores the host overlay. Returns what the cell saw.
async fn kernel_bash_seen_with_host_sentinel(trusted: bool) -> JsonValue {
    kernel_bash_seen_under(Fixture {
        trusted,
        windows: true,
        with_settings: true,
    })
    .await
}

async fn kernel_bash_seen_under(fixture: Fixture) -> JsonValue {
    let previous = maho_ext_api::process_env::var(KERNEL_BASH_ENV);
    maho_ext_api::process_env::set(KERNEL_BASH_ENV, HOST_ONLY_KERNEL_BASH);
    let seen = session_start_cell_with(
        fixture,
        "JSON.stringify(process.env.SENPI_KERNEL_BASH ?? null)",
    )
    .await;
    match previous {
        Some(value) => maho_ext_api::process_env::set(KERNEL_BASH_ENV, &value),
        None => maho_ext_api::process_env::delete(KERNEL_BASH_ENV),
    }
    seen
}

/// The host holds only the sentinel; the project value can reach the cell solely through the
/// SessionStart frame, which must replace the inherited host value.
#[tokio::test]
async fn trusted_project_shell_path_reaches_a_live_cell_through_session_start() {
    let seen = kernel_bash_seen_with_host_sentinel(true).await;
    assert_ne!(seen, json!(HOST_ONLY_KERNEL_BASH), "{seen:?}");
    assert_eq!(seen, json!(r"C:\project\bash.exe"), "{seen:?}");
}

#[tokio::test]
async fn untrusted_project_shell_path_falls_back_to_the_agent_dir_setting_in_a_live_cell() {
    let seen = kernel_bash_seen_with_host_sentinel(false).await;
    assert_ne!(seen, json!(HOST_ONLY_KERNEL_BASH), "{seen:?}");
    assert_eq!(seen, json!(r"C:\global\bash.exe"), "{seen:?}");
}

/// win32 with no bash configured anywhere: the frame carries `SENPI_KERNEL_BASH=""` (the
/// 0d7528f955 contract: always set on win32, empty when there is no bash), which replaces the
/// stale value the kernel child inherited from the host.
#[cfg(not(windows))]
#[tokio::test]
async fn win32_without_a_bash_hands_the_cell_an_empty_name_not_the_inherited_one() {
    let seen = kernel_bash_seen_under(Fixture {
        trusted: true,
        windows: true,
        with_settings: false,
    })
    .await;
    assert_ne!(seen, json!(HOST_ONLY_KERNEL_BASH), "{seen:?}");
    assert_eq!(seen, json!(""), "{seen:?}");
}

/// Off win32 the frame omits `SENPI_KERNEL_BASH`; worker-core's applySessionEnvironment
/// deletes a session key the frame does not provide, so the inherited value is unset.
#[tokio::test]
async fn off_win32_the_inherited_kernel_bash_is_deleted_before_the_cell_runs() {
    let seen = kernel_bash_seen_under(Fixture {
        trusted: true,
        windows: false,
        with_settings: true,
    })
    .await;
    assert_eq!(seen, json!(null), "{seen:?}");
}

/// senpi#4527 patch scenario: a cell-ownership patch to the CJS object's `Worker` must be
/// observed through `import("node:worker_threads")`. If the process entry imported the
/// ESM namespace first, Bun would have fixed it and this would see the unpatched class.
#[tokio::test]
async fn cell_worker_patch_is_observed_through_import() {
    // Trusted: the project codemode.json that selects `isolation.js: process` is read only for a trusted
    // project (senpi 243828491f).
    let seen = session_start_cell(
        true,
        "JSON.stringify(await (async () => { const entry = process.argv[1] ?? null; const live = process.getBuiltinModule('node:worker_threads'); const original = live.Worker; live.Worker = function PatchedWorker() {}; const ns = await import('node:worker_threads'); const observed = ns.Worker === live.Worker && ns.Worker.name === 'PatchedWorker'; live.Worker = original; return { entry, observed }; })())",
    )
    .await;
    // The patch is only observable from process-entry.js; worker-entry.js imports the
    // namespace as ESM first (worker-entry.js:2), which fixes it under Bun.
    let entry = seen["entry"].as_str().expect("cell entry path");
    assert!(entry.ends_with("process-entry.js"), "{seen:?}");
    assert_eq!(seen["observed"], json!(true), "{seen:?}");
}

/// senpi#4527 baseline: without any patch, import() and the CJS object agree.
#[tokio::test]
async fn import_and_cjs_worker_exports_agree_without_a_patch() {
    // Trusted, as the patch case above: the same process-entry.js kernel.
    let differ = session_start_cell(
        true,
        "JSON.stringify(await (async () => { const differ=[]; for (const [name,keys] of Object.entries({'node:worker_threads':['Worker','isMainThread','parentPort']})) { const ns=await import(name); const live=process.getBuiltinModule(name); for (const k of keys) if (ns[k]!==live[k]) differ.push(name+'.'+k); } return differ; })())",
    )
    .await;
    assert_eq!(differ, json!([]), "{differ:?}");
}
