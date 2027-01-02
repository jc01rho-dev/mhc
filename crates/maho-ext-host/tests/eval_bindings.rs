//! Port of senpi `test/suite/eval-bindings.test.ts` (senpi#9082).

use maho_ai::utils::abort::{AbortController, AbortReason};
use maho_ext_api::*;
use maho_ext_host::{loader::*, runner::ExtensionRunner};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

fn binding(name: &str) -> EvalBinding {
    EvalBinding {
        info: EvalBindingInfo {
            name: name.into(),
            documentation: format!("{name}() returns a value"),
            javascript: format!("globalThis.{name} = () => 1"),
            python: format!("def {name}(): return 1"),
        },
        dispatch: Arc::new(|input, _| Box::pin(async move { Ok(input) })),
    }
}

/// An extension loading into `runtime`, before its factory commits.
fn loading(runtime: &ExtensionRuntime, path: &str) -> ExtensionApi {
    ExtensionApi::new(
        LoadedExtension::new(path, "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        runtime.registration_scope(),
    )
}

fn load(
    runtime: &ExtensionRuntime,
    path: &str,
    factory: impl FnOnce(&mut ExtensionApi) -> Result<(), ExtensionFailure>,
) -> Result<(), ExtensionFailure> {
    let mut api = loading(runtime, path);
    factory(&mut api)?;
    api.runtime.commit_registration()
}

fn register(api: &mut ExtensionApi) -> Result<(), ExtensionFailure> {
    api.try_register_eval_binding(binding("sample"))
}

fn legacy_tool() -> ToolDefinition {
    let mut tool = ToolDefinition::new(
        "legacy",
        "Legacy tool",
        JsonValue::Object(Default::default()),
        Arc::new(|_| Box::pin(async { Ok(ToolResult::text("")) })),
    );
    tool.kernel_prelude = Some(KernelPrelude {
        exports: vec!["sample".into()],
        ..Default::default()
    });
    tool
}

fn code(result: Result<(), ExtensionFailure>) -> Option<String> {
    let failure = result.expect_err("the registration is refused");
    assert_eq!(failure.class.as_deref(), Some("EvalBindingError"));
    failure.code
}

#[test]
fn reserves_kernel_globals_and_rejects_unusable_names() {
    for (name, expected) in [
        ("display", "reserved"),
        ("__internal", "reserved"),
        ("wait", "reserved"),
        ("class", "reserved"),
        ("JSON", "reserved"),
        ("undefined", "reserved"),
        ("constructor", "reserved"),
        ("bash", "tool_collision"),
        ("a.b", "invalid"),
    ] {
        let refused = load(&ExtensionRuntime::default(), "a", |api| {
            api.try_register_eval_binding(binding(name))
        });
        assert_eq!(code(refused).as_deref(), Some(expected), "{name}");
    }
}

#[test]
fn rolls_back_duplicate_registrations_and_never_replaces_the_committed_owner() {
    let runtime = ExtensionRuntime::default();
    let twice = load(&runtime, "twice", |api| {
        register(api)?;
        register(api)
    });
    assert_eq!(code(twice).as_deref(), Some("duplicate"));
    assert!(runtime.get_eval_bindings().unwrap().is_empty());
    load(&runtime, "owner", register).unwrap();
    assert_eq!(
        code(load(&runtime, "second", register)).as_deref(),
        Some("duplicate")
    );
    load(&runtime, "reader", |api| {
        assert_eq!(api.get_eval_bindings()?, [binding("sample").info]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn rejects_tool_prelude_collisions_in_either_order_even_when_the_tool_name_differs() {
    let legacy = |api: &mut ExtensionApi| api.try_register_tool(legacy_tool());
    let runtime = ExtensionRuntime::default();
    load(&runtime, "binding", register).unwrap();
    assert_eq!(
        code(load(&runtime, "tool", legacy)).as_deref(),
        Some("tool_collision")
    );
    let runtime = ExtensionRuntime::default();
    load(&runtime, "tool", legacy).unwrap();
    assert_eq!(
        code(load(&runtime, "binding", register)).as_deref(),
        Some("tool_collision")
    );
}

#[test]
fn rechecks_staged_names_when_a_competing_factory_commits_first() {
    let runtime = ExtensionRuntime::default();
    let mut waiting = loading(&runtime, "waiting");
    register(&mut waiting).unwrap();
    load(&runtime, "peer", register).unwrap();
    assert_eq!(
        code(waiting.runtime.commit_registration()).as_deref(),
        Some("duplicate")
    );
}

#[test]
fn refuses_a_binding_after_its_extension_loaded() {
    let runtime = ExtensionRuntime::default();
    let mut api = loading(&runtime, "late");
    api.runtime.commit_registration().unwrap();
    assert_eq!(
        register(&mut api).unwrap_err().message,
        "Register eval bindings during extension load."
    );
}

struct Registers(EvalBinding);
impl Extension for Registers {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_eval_binding(self.0.clone());
    }
}
fn load_bindings(bindings: Vec<EvalBinding>) -> LoadExtensionsResult {
    load_extensions(
        bindings
            .into_iter()
            .enumerate()
            .map(|(index, binding)| NativeExtensionFactory {
                path: format!("extension-{index}"),
                source_info: SourceInfo::default(),
                extension: Box::new(Registers(binding)),
            })
            .collect(),
        Path::new("/tmp"),
        ExtensionSessionProfile::default(),
    )
}

#[test]
fn a_refused_binding_fails_its_extension_load() {
    let loaded = load_bindings(vec![binding("sample"), binding("sample")]);
    assert_eq!(loaded.extensions.len(), 1);
    assert_eq!(loaded.errors.len(), 1);
    assert_eq!(loaded.errors[0].extension_path, "extension-1");
    assert_eq!(loaded.runtime.get_eval_bindings().unwrap().len(), 1);
}

#[test]
fn drops_a_loaded_binding_when_its_owner_is_excluded_from_the_runner() {
    let mut loaded = load_bindings(vec![binding("sample"), binding("kept")]);
    loaded.extensions.remove(0);
    let runner = ExtensionRunner::new(
        loaded.extensions,
        loaded.runtime.clone(),
        loaded.events,
        super::runner::context(),
    );
    assert!(runner.errors.is_empty());
    assert_eq!(
        loaded.runtime.get_eval_bindings().unwrap(),
        [binding("kept").info]
    );
}

#[tokio::test]
async fn dispatches_only_within_the_owning_session_and_fences_calls_on_retirement() {
    let seen: Arc<Mutex<Vec<EvalBindingScope>>> = Arc::default();
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let (calls, gate) = (Arc::clone(&seen), Arc::clone(&release));
    let loaded = load_bindings(vec![EvalBinding {
        dispatch: Arc::new(move |input, scope| {
            let cell_id = scope.cell_id.clone();
            calls.lock().unwrap().push(scope);
            let (gate, entered) = (Arc::clone(&gate), entered.clone());
            Box::pin(async move {
                if input == "hold" {
                    entered.send(()).unwrap();
                    gate.notified().await;
                    return Ok("late".into());
                }
                Ok(cell_id.into())
            })
        }),
        ..binding("sample")
    }]);
    let host = loaded.runtime.clone();
    let runner = ExtensionRunner::new(
        loaded.extensions,
        loaded.runtime,
        loaded.events,
        super::runner::context(),
    );
    let cell = AbortController::new();
    let scope = EvalBindingScope {
        session_id: "session".into(),
        generation: 1,
        cell_id: "cell".into(),
        turn_index: 0,
        scope_id: "scope".into(),
        signal: cell.signal(),
    };

    let foreign = EvalBindingScope {
        session_id: "other".into(),
        ..scope.clone()
    };
    let refused = host.dispatch_eval_binding("sample", "read".into(), foreign);
    assert_eq!(
        refused.await.unwrap_err().code.as_deref(),
        Some("wrong_session")
    );
    let refused = host.dispatch_eval_binding("missing", "read".into(), scope.clone());
    assert_eq!(refused.await.unwrap_err().code.as_deref(), Some("unknown"));
    let stopped = AbortController::new();
    stopped.abort(Some(AbortReason::dom_default()));
    let aborted = EvalBindingScope {
        signal: stopped.signal(),
        ..scope.clone()
    };
    let refused = host.dispatch_eval_binding("sample", "read".into(), aborted);
    assert_eq!(
        refused.await.unwrap_err().class.as_deref(),
        Some("AbortError")
    );
    assert!(seen.lock().unwrap().is_empty());

    let answered = host.dispatch_eval_binding("sample", "read".into(), scope.clone());
    assert_eq!(answered.await.unwrap(), "cell");

    let (held_host, held_scope) = (host.clone(), scope.clone());
    let held = tokio::spawn(async move {
        held_host
            .dispatch_eval_binding("sample", "hold".into(), held_scope)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    runner.invalidate("retired");
    assert!(seen.lock().unwrap().last().unwrap().signal.aborted());
    assert!(!cell.signal().aborted());
    release.notify_one();
    let late = tokio::time::timeout(Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(late.unwrap_err().class.as_deref(), Some("AbortError"));
    let stale = host.dispatch_eval_binding("sample", "read".into(), scope);
    assert_eq!(stale.await.unwrap_err().message, "retired");
}
