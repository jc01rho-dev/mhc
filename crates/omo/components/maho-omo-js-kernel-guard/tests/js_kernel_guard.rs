//! Port of omo-senpi `components/js-kernel-guard/{index,prelude,no-eval-guidance}.test.ts`. The
//! prelude runs in Bun, the eval kernel's runtime: against stand-in `process` objects as upstream
//! does, and once against Bun's own `process`.
use maho_ext_api::*;
use maho_omo_js_kernel_guard::{
    JS_KERNEL_GUARD_TOOL_NAME, JsKernelGuardComponent,
    no_eval_guidance::{NO_EVAL, append_no_eval_guidance},
    prelude::{JS_KERNEL_GUARD_GLOBAL, PROCESS_EXIT_IN_CELL, js_kernel_guard_prelude_source},
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

struct TestSession;

impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        "session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}

impl SessionManager for TestSession {
    fn get_entries(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_branch(&self) -> Vec<SessionEntry> {
        Vec::new()
    }
    fn get_leaf_id(&self) -> Option<String> {
        None
    }
    fn get_session_name(&self) -> Option<String> {
        None
    }
}

struct TestRegistry;

impl ModelRegistry for TestRegistry {
    fn get_all(&self) -> Vec<Model> {
        Vec::new()
    }
    fn get_available(&self) -> Vec<Model> {
        Vec::new()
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

struct TestUi;

impl ExtensionUi for TestUi {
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
        Box::pin(async { Err("UI not available".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn context() -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(TestUi),
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: "/tmp".into(),
        agent_dir: "/tmp/agent".into(),
        session_manager: Arc::new(TestSession),
        model_registry: Arc::new(TestRegistry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: Vec::new(),
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(|| true),
        wait_for_idle_fn: Arc::new(|| Box::pin(async {})),
        is_project_trusted_fn: Arc::new(|| true),
        is_compacting_fn: Arc::new(|| false),
        get_system_prompt_fn: Arc::new(|| "base".into()),
        get_system_prompt_options_fn: Arc::new(|| BuildSystemPromptOptions {
            cwd: "/tmp".into(),
            ..Default::default()
        }),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

fn ready<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    match std::future::Future::poll(future.as_mut(), &mut context) {
        std::task::Poll::Ready(output) => output,
        std::task::Poll::Pending => panic!("the handler must finish without waiting"),
    }
}

/// Runs `script` with Bun, `PRELUDE` and `GLOBAL` bound, and returns its exit code and printed JSON.
fn run_in_bun(prelude: &str, script: &str) -> (Option<i32>, Value) {
    let program = format!(
        "const PRELUDE = {};\nconst GLOBAL = {};\n{script}",
        json!(prelude),
        json!(JS_KERNEL_GUARD_GLOBAL)
    );
    let output = std::process::Command::new("bun")
        .args(["-e", &program])
        .output()
        .expect("bun runs");
    let printed = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "bun printed no JSON ({error}); stdout {:?}, stderr {:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code(), printed)
}

const STAND_IN_CELL_EXIT: &str = r#"
const calls = [];
const stand_in = { exit(code) { calls.push(code ?? null); } };
const kernelExit = stand_in.exit.bind(stand_in);
const target = {};
new Function("process", "globalThis", PRELUDE)(stand_in, target);
kernelExit(0);
let cellError = null;
try { stand_in.exit(1); } catch (error) { cellError = { isError: error instanceof Error, name: error.name }; }
console.log(JSON.stringify({ calls, guard: target[GLOBAL] ?? null, cellError }));
"#;

#[test]
fn the_registered_tool_is_eval_only_and_its_prelude_rejects_process_exit() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "js-kernel-guard",
            "/workspace".into(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    JsKernelGuardComponent.register(&mut api);
    let tool = &api
        .registered
        .tools
        .iter()
        .find(|tool| tool.definition.name == JS_KERNEL_GUARD_TOOL_NAME)
        .expect("guard tool registered")
        .definition;
    let prelude = tool.kernel_prelude.as_ref().expect("kernel prelude");

    let (code, printed) = run_in_bun(&prelude.javascript, STAND_IN_CELL_EXIT);

    assert_eq!(tool.exposure, Some(ToolExposure::Eval));
    assert_eq!(tool.execution_mode, Some(ToolExecutionMode::Parallel));
    let parser = tool.permission_parser.as_ref().expect("permission parser");
    assert!(parser(&json!({}), std::path::Path::new("/work")).is_empty());
    assert_eq!(prelude.exports, [JS_KERNEL_GUARD_GLOBAL]);
    assert_eq!(code, Some(0));
    assert_eq!(printed["guard"], true);
    assert_eq!(printed["cellError"]["name"], PROCESS_EXIT_IN_CELL);
}

fn before_agent_start(tools: &[&str], system_prompt: &str) -> BeforeAgentStartEvent {
    BeforeAgentStartEvent {
        prompt: "go".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: system_prompt.into(),
        system_prompt_options: BuildSystemPromptOptions {
            tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            ..Default::default()
        },
    }
}

#[test]
fn the_component_registers_a_preview_safe_no_eval_guidance_hook() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "js-kernel-guard",
            "/workspace".into(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    JsKernelGuardComponent.register(&mut api);
    let handlers = api
        .registered
        .handlers
        .get(&EventKind::BeforeAgentStart)
        .expect("before_agent_start handler registered");
    assert_eq!(handlers.len(), 1);
    assert!(
        api.registered.handler_options[&EventKind::BeforeAgentStart][0].preview_safe,
        "no-eval guidance hook must be preview-safe"
    );
}

#[test]
fn the_registered_before_agent_start_handler_answers_with_and_without_guidance() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new(
            "js-kernel-guard",
            "/workspace".into(),
            SourceInfo::default(),
        ),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    JsKernelGuardComponent.register(&mut api);
    let handler = api.registered.handlers[&EventKind::BeforeAgentStart][0].clone();
    let ctx = context();

    let mut event =
        ExtensionEvent::BeforeAgentStart(before_agent_start(&["js_kernel_guard"], "senpi base"));
    let result = ready(handler(&mut event, &ctx)).expect("handler");
    let EventResult::BeforeAgentStart(result) = result else {
        panic!("expected a system prompt result");
    };
    assert_eq!(
        result.system_prompt,
        Some(format!("senpi base\n\n{NO_EVAL}"))
    );

    let mut event = ExtensionEvent::BeforeAgentStart(before_agent_start(
        &["eval", "js_kernel_guard"],
        "senpi base",
    ));
    let result = ready(handler(&mut event, &ctx)).expect("handler");
    assert!(matches!(result, EventResult::None));
}

#[test]
fn a_session_without_an_eval_tool_is_told_once_what_the_cell_form_means() {
    let prompt = append_no_eval_guidance(&before_agent_start(&["js_kernel_guard"], "senpi base"))
        .expect("guidance");
    assert_eq!(prompt, format!("senpi base\n\n{NO_EVAL}"));
    assert_eq!(prompt.matches("tool.<name>(...)").count(), 1);
}

#[test]
fn a_session_with_an_eval_tool_keeps_its_instructions() {
    assert!(
        append_no_eval_guidance(&before_agent_start(&["eval", "read"], "senpi base")).is_none()
    );
    assert!(
        append_no_eval_guidance(&before_agent_start(
            &["eval", "js_kernel_guard"],
            "senpi base"
        ))
        .is_none()
    );
}

#[test]
fn a_session_without_cell_only_tools_gets_no_guidance() {
    assert!(append_no_eval_guidance(&before_agent_start(&[], "senpi base")).is_none());
}

#[test]
fn the_guidance_is_not_appended_twice() {
    let prompt = format!("senpi base\n\n{NO_EVAL}");
    assert!(append_no_eval_guidance(&before_agent_start(&["js_kernel_guard"], &prompt)).is_none());
}

#[test]
fn the_kernel_binding_still_exits_while_a_cell_call_throws() {
    let (code, printed) = run_in_bun(&js_kernel_guard_prelude_source(), STAND_IN_CELL_EXIT);

    assert_eq!(code, Some(0));
    assert_eq!(printed["calls"], json!([0]));
    assert_eq!(printed["guard"], true);
    assert_eq!(
        printed["cellError"],
        json!({"isError":true,"name":PROCESS_EXIT_IN_CELL})
    );
}

#[test]
fn an_imported_module_whose_catch_calls_process_exit_throws_instead_of_exiting() {
    let script = r#"
const calls = [];
const stand_in = { exit(code) { calls.push(code ?? 0); } };
new Function("process", "globalThis", PRELUDE)(stand_in, {});
const imported = () => {
  try { throw new Error("node-agent: missing required environment variable BUNSHIN_HUB_URL"); }
  catch { stand_in.exit(1); }
};
let caught = null;
try { imported(); } catch (error) { caught = { isError: error instanceof Error, name: error.name }; }
console.log(JSON.stringify({ calls, caught }));
"#;

    let (code, printed) = run_in_bun(&js_kernel_guard_prelude_source(), script);

    assert_eq!(code, Some(0));
    assert_eq!(printed["calls"], json!([]));
    assert_eq!(
        printed["caught"],
        json!({"isError":true,"name":PROCESS_EXIT_IN_CELL})
    );
}

#[test]
fn a_cell_exit_on_the_real_process_keeps_it_and_its_globals_while_the_early_binding_still_exits() {
    // A process.exit(3) that got through would end Bun with 3 before anything is printed; the
    // binding taken before the guard ends it with 7 once the JSON is flushed.
    let script = r#"
const exit = process.exit.bind(process);
new Function(PRELUDE)();
globalThis.kept = 41;
let name = null;
try { process.exit(3); } catch (error) { name = error.name; }
const printed = JSON.stringify({ name, kept: globalThis.kept + 1, guard: globalThis[GLOBAL] ?? null });
process.stdout.write(printed + "\n", () => exit(7));
"#;

    let (code, printed) = run_in_bun(&js_kernel_guard_prelude_source(), script);

    assert_eq!(code, Some(7));
    assert_eq!(
        printed,
        json!({"name":PROCESS_EXIT_IN_CELL,"kept":42,"guard":true})
    );
}
