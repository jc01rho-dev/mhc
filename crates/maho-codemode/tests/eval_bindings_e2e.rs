//! Port of the standalone binding cases in senpi `test/suite/codemode-kernel-prelude-e2e.test.ts` (senpi#9082,
//! senpi#9093), against the real Bun kernel. The Python cases have no kernel to run on here.

use super::extension_factory::{Host, Images, context};
use maho_ext_api::*;
use maho_ext_host::{
    loader::{NativeExtensionFactory, load_extensions},
    runner::ExtensionRunner,
};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

const PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

struct Codemode(std::path::PathBuf);
impl Extension for Codemode {
    fn register(&self, api: &mut ExtensionApi) {
        maho_codemode::register(
            api,
            maho_codemode::CodemodeExtensionOptions {
                image_sdk: Arc::new(Images),
                complete: Arc::new(|_, _| Box::pin(async { panic!("no completion is requested") })),
                home_dir: self.0.clone(),
                environment: Default::default(),
                js_runtime: maho_codemode::tool::types::EvalRuntimeInfo {
                    name: "bun".into(),
                    version: "1.4.0".into(),
                    path: None,
                    isolation: None,
                },
                env_passthrough: None,
                kernel_shell_windows: None,
                kernel_shell_is_file: None,
            },
        )
        .expect("codemode registers");
    }
}
struct Registers(EvalBinding);
impl Extension for Registers {
    fn register(&self, api: &mut ExtensionApi) {
        api.register_eval_binding(self.0.clone());
    }
}

/// A started codemode session whose runtime also holds `binding`. Keep the runner: it owns the session.
struct Harness {
    host: Arc<Host>,
    runner: ExtensionRunner,
    codemode: LoadedExtension,
    context: ExtensionContext,
}
impl Harness {
    async fn start(root: &Path, binding: EvalBinding) -> Self {
        std::fs::create_dir(root.join(".omo")).expect("project settings folder");
        std::fs::write(
            root.join(".omo/codemode.json"),
            r#"{"languages":{"js":true}}"#,
        )
        .expect("project settings");
        let factory = |path: &str, extension: Box<dyn Extension>| NativeExtensionFactory {
            path: path.into(),
            source_info: SourceInfo::default(),
            extension,
        };
        let loaded = load_extensions(
            vec![
                factory("codemode", Box::new(Codemode(root.into()))),
                factory("binding", Box::new(Registers(binding))),
            ],
            root,
            ExtensionSessionProfile::default(),
        );
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let host = Arc::new(Host::default());
        loaded.runtime.bind(host.clone());
        loaded.runtime.bind_session_actions(host.clone());
        let codemode = loaded.extensions[0].clone();
        let context = context(root);
        let runner = ExtensionRunner::new(
            loaded.extensions,
            loaded.runtime,
            loaded.events,
            context.clone(),
        );
        let harness = Self {
            host,
            runner,
            codemode,
            context,
        };
        harness
            .emit(ExtensionEvent::SessionStart(SessionStartEvent {
                sizes_only: false,
                reason: SessionReason::Startup,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: None,
            }))
            .await;
        harness
    }
    async fn emit(&self, mut event: ExtensionEvent) {
        let handler = self.codemode.handlers[&event.kind()][0].clone();
        tokio::time::timeout(Duration::from_secs(10), handler(&mut event, &self.context))
            .await
            .expect("the event is handled in time")
            .expect("the event is handled");
    }
    fn eval(&self) -> ToolDefinition {
        self.host
            .tools
            .lock()
            .expect("installed tools")
            .last()
            .expect("eval is registered")
            .definition
            .clone()
    }
    /// Starts one cell; the handle answers with everything the model would see of it.
    fn spawn(
        &self,
        id: &'static str,
        code: &str,
        signal: &AbortSignal,
    ) -> tokio::task::JoinHandle<String> {
        let (execute, context) = (self.eval().execute, self.context.clone());
        let (code, signal) = (code.to_owned(), signal.clone());
        tokio::spawn(async move {
            let result = execute(ToolCall {
                id,
                params: serde_json::json!({"language":"js","code":code,"summary":"Exercise binding","on_timeout":"error"}),
                signal,
                on_update: None,
                context: Some(&context),
            })
            .await;
            match result {
                Ok(result) => result.details.as_ref().expect("cell details")["cells"][0]["output"]
                    .as_str()
                    .expect("cell output")
                    .to_owned(),
                Err(error) => error.to_string(),
            }
        })
    }
    async fn run(&self, id: &'static str, code: &str) -> String {
        bounded(self.spawn(id, code, &AbortSignal::default()))
            .await
            .expect("the cell task")
    }
    async fn stop(self) {
        self.emit(ExtensionEvent::SessionShutdown(SessionShutdownEvent {
            closed: false,
            reason: SessionReason::Quit,
            target_session_file: None,
            signal: None,
        }))
        .await;
        drop(self.runner);
    }
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("the cell settles")
}

#[tokio::test]
async fn installs_a_standalone_binding_in_the_first_cell_without_registering_a_tool() {
    let root = tempfile::tempdir().unwrap();
    let harness = Harness::start(
        root.path(),
        EvalBinding {
            info: EvalBindingInfo {
                name: "zetaProbe".into(),
                documentation: "zetaProbe() returns the fixture value".into(),
                javascript: "globalThis.zetaProbe = () => 73".into(),
                python: "def zetaProbe(): return 73".into(),
            },
            dispatch: Arc::new(|_, _| {
                Box::pin(async { Err("bootstrap must not call the host".into()) })
            }),
        },
    )
    .await;
    let output = harness
        .run(
            "first",
            r#"print(JSON.stringify([zetaProbe(), JSON.stringify(await tool_schema()).includes("zetaProbe")]))"#,
        )
        .await;
    let description = harness.eval().description;
    let runtime = harness.runner.runtime.clone();
    harness.stop().await;
    assert!(output.contains("[73,false]"), "{output}");
    assert!(description.contains("zetaProbe()"), "{description}");
    assert!(runtime.live_tool_definition("zetaProbe").is_none());
}

#[tokio::test]
async fn binding_dispatch_uses_the_submitting_session_and_drops_cancelled_results() {
    let root = tempfile::tempdir().unwrap();
    let scopes: Arc<Mutex<Vec<EvalBindingScope>>> = Arc::default();
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let (calls, gate) = (scopes.clone(), release.clone());
    let harness = Harness::start(
        root.path(),
        EvalBinding {
            info: EvalBindingInfo {
                name: "hostProbe".into(),
                documentation: "hostProbe(input) calls the host".into(),
                javascript: r#"globalThis.hostProbe = (input, name = "hostProbe") => tool.__eval_binding__({name, input, generation: -1, turnIndex: 99, cellId: "fake", scopeId: "fake"})"#.into(),
                python: r#"def hostProbe(value, name="hostProbe"): return tool["__eval_binding__"](name=name, input=value)"#.into(),
            },
            dispatch: Arc::new(move |input, scope| {
                calls.lock().unwrap().push(scope);
                let (gate, entered) = (gate.clone(), entered.clone());
                Box::pin(async move {
                    if input == "hold" {
                        entered.send(()).unwrap();
                        gate.notified().await;
                        return Ok("late-result".into());
                    }
                    Ok(if input == "pixel" {
                        serde_json::json!({"type":"image","mimeType":"image/png","data":PIXEL})
                    } else if input == "large" {
                        "x".repeat(1024 * 1024).into()
                    } else {
                        serde_json::json!({"answer":input})
                    })
                })
            }),
        },
    )
    .await;
    let output = harness
        .run(
            "first",
            r#"
globalThis.savedRun = (await import("node:async_hooks")).AsyncLocalStorage.snapshot();
print((await hostProbe(42)).answer, (await hostProbe("pixel")).data);
for (const [value, name] of [[1, "missing"], ["large", "hostProbe"]]) { try { await hostProbe(value, name) } catch (e) { print(e.code) } }"#,
        )
        .await;
    assert!(output.contains("42"), "{output}");
    assert!(output.contains(PIXEL), "{output}");
    assert!(output.contains("host_call_unknown"), "{output}");
    assert!(output.contains("host_call_result_too_large"), "{output}");
    let seen = scopes.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[0].session_id,
        harness.context.session_manager.session_id()
    );
    assert!(seen[0].generation > 0);
    assert_eq!(seen[0].turn_index, 0);
    assert_eq!(seen[0].cell_id, "first");
    assert_ne!(seen[0].scope_id, "fake");
    assert_eq!(seen[0].scope_id, seen[2].scope_id);

    let stale = harness
        .run(
            "stale",
            "try { await savedRun(() => hostProbe(7)) } catch (e) { print(e.code) }",
        )
        .await;
    assert!(stale.contains("host_call_stale_scope"), "{stale}");
    assert_eq!(scopes.lock().unwrap().len(), 3);

    let cancel = AbortSignal::default();
    let mut pending = harness.spawn("held", r#"print(await hostProbe("hold"))"#, &cancel);
    bounded(async {
        tokio::select! {
            entry = entered_rx.recv() => entry.unwrap(),
            ended = &mut pending => panic!("cell ended before dispatch: {ended:?}"),
        }
    })
    .await;
    let held = scopes.lock().unwrap()[3].clone();
    assert_ne!(held.cell_id, seen[0].cell_id);
    assert_ne!(held.scope_id, seen[0].scope_id);
    assert!(!held.signal.aborted());
    cancel.abort();
    bounded(held.signal.cancelled()).await;
    release.notify_one();
    let cancelled = bounded(pending).await.unwrap();
    assert!(!cancelled.contains("late-result"), "{cancelled}");

    // A second loop turn must reach the host as turn 1, not the initial or caller-supplied index.
    harness
        .emit(ExtensionEvent::TurnStart {
            turn_index: 1,
            timestamp: 0,
        })
        .await;
    let next = harness
        .run("recovered", "print((await hostProbe(91)).answer)")
        .await;
    let turn = scopes.lock().unwrap().last().unwrap().turn_index;
    harness.stop().await;
    assert_eq!(turn, 1);
    assert!(next.contains("91"), "{next}");
    assert!(!next.contains("late-result"), "{next}");
}
