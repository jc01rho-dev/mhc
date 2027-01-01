//! Port of omo-senpi `components/js-kernel-guard/{index,prelude,no-eval-guidance}.test.ts`. The
//! prelude runs in Bun, the eval kernel's runtime: against stand-in `process` objects as upstream
//! does, and once against Bun's own `process`.
mod support;

use maho_ext_api::{
    BeforeAgentStartEvent, BuildSystemPromptOptions, EventBus, EventKind, EventResult, Extension,
    ExtensionApi, ExtensionEvent, ExtensionRuntime, ExtensionSessionProfile, LoadedExtension,
    SourceInfo, ToolExecutionMode, ToolExposure,
};
use maho_omo_js_kernel_guard::{
    JS_KERNEL_GUARD_TOOL_NAME, JsKernelGuardComponent,
    no_eval_guidance::NO_EVAL,
    prelude::{JS_KERNEL_GUARD_GLOBAL, PROCESS_EXIT_IN_CELL, js_kernel_guard_prelude_source},
};
use serde_json::{Value, json};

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

async fn before_agent_start(tools: &[&str], system_prompt: &str) -> EventResult {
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
    let mut event = ExtensionEvent::BeforeAgentStart(BeforeAgentStartEvent {
        prompt: "go".into(),
        trigger: "prompt".into(),
        preview: false,
        images: None,
        system_prompt: system_prompt.into(),
        system_prompt_options: BuildSystemPromptOptions {
            tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            ..Default::default()
        },
    });
    let ctx = support::context();
    handlers[0](&mut event, &ctx).await.expect("handler")
}

#[tokio::test]
async fn a_session_without_an_eval_tool_is_told_once_what_the_cell_form_means() {
    let result = before_agent_start(&["js_kernel_guard"], "senpi base").await;
    let EventResult::BeforeAgentStart(answer) = result else {
        panic!("expected a system prompt update");
    };
    let prompt = answer.system_prompt.expect("system prompt");
    assert_eq!(prompt, format!("senpi base\n\n{NO_EVAL}"));
    assert_eq!(prompt.matches("tool.<name>(...)").count(), 1);
}

#[tokio::test]
async fn a_session_with_an_eval_tool_keeps_its_instructions() {
    let result = before_agent_start(&["eval", "read"], "senpi base").await;
    assert!(matches!(result, EventResult::None));
}

#[tokio::test]
async fn a_session_without_cell_only_tools_gets_no_guidance() {
    let result = before_agent_start(&[], "senpi base").await;
    assert!(matches!(result, EventResult::None));
}

#[tokio::test]
async fn the_guidance_is_not_appended_twice() {
    let prompt = format!("senpi base\n\n{NO_EVAL}");
    let result = before_agent_start(&["js_kernel_guard"], &prompt).await;
    assert!(matches!(result, EventResult::None));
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
