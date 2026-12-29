use maho_ext_api::*;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

struct Session;
impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        "faux-session"
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}
impl SessionManager for Session {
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
struct Registry;
impl ModelRegistry for Registry {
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
#[derive(Default)]
struct Ui {
    clears: Mutex<usize>,
}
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
    fn set_widget(
        &self,
        key: &str,
        content: Option<WidgetContent>,
        options: ExtensionWidgetOptions,
    ) {
        assert_eq!(key, "pi-comment-checker");
        assert!(content.is_none());
        assert_eq!(options.placement, WidgetPlacement::AboveEditor);
        *self.clears.lock().expect("widget recorder") += 1;
    }
    fn set_header(&self, _: Option<ComponentFactory>) {}
    fn set_footer(&self, _: Option<ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(&self, _: ComponentFactory, _: CustomUiOptions) -> ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Err("fixture has no custom UI".into()) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = maho_support::args_lossy()
        .nth(1)
        .ok_or("expected installed package source path")?;
    let fixture = tempfile::tempdir()?;
    let file = fixture.path().join("example.py");
    let text = "# Set value to 1\nvalue = 1\n";
    std::fs::write(&file, text)?;
    let ui = Arc::new(Ui::default());
    let context = context(ui.clone(), fixture.path());
    let mut runner = maho_ext_host::ExtensionRunner::from_static(
        vec![Box::new(maho_ext_pi_comment_checker::CommentChecker {
            source_path: source.into(),
        })],
        context,
    );
    runner
        .emit(ExtensionEvent::SessionStart(SessionStartEvent {
            sizes_only: false,
            reason: SessionReason::Startup,
            initial_model_provenance: None,
            previous_session_file: None,
            attended: None,
        }))
        .await?;
    let event = ToolResultEvent {
        tool_call_id: "write-1".into(),
        parent_tool_call_id: None,
        tool_name: "write".into(),
        input: serde_json::json!({"path":file,"content":text}),
        content: vec![ToolContent::text("write completed")],
        details: Some(serde_json::json!({"preserved":true})),
        is_error: false,
        usage: None,
    };
    let result = runner
        .emit_tool_result(event)
        .await?
        .ok_or("missing warning transformation")?;
    assert!(runner.errors.is_empty());
    let content = result.content.ok_or("missing transformed content")?;
    assert_eq!(content.len(), 2);
    assert_eq!(content[0], ToolContent::text("write completed"));
    assert_eq!(result.details, Some(serde_json::json!({"preserved":true})));
    assert_eq!(result.is_error, Some(false));
    assert_eq!(*ui.clears.lock().expect("widget recorder"), 2);
    println!("{}", serde_json::to_string(&content)?);
    drop(runner);
    Ok(())
}
fn context(ui: Arc<Ui>, cwd: &Path) -> ExtensionContext {
    ExtensionContext {
        ui,
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.into(),
        agent_dir: cwd.join("agent"),
        session_manager: Arc::new(Session),
        model_registry: Arc::new(Registry),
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
        get_system_prompt_fn: Arc::new(String::new),
        get_system_prompt_options_fn: Arc::new(BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        idle_coordinator: None,
        logger: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ext_pi_comment_checker::{
        cli::{RunResult, RunStatus},
        create_comment_checker_tool_result_handler,
    };
    async fn check(tool: &str, input: JsonValue, details: Option<JsonValue>, status: RunStatus) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&calls);
        let expected_warning = status == RunStatus::Warning;
        let handler = create_comment_checker_tool_result_handler(Arc::new(move |input| {
            captured.lock().expect("record hook").push(input);
            Box::pin(async move {
                RunResult {
                    status,
                    message: "warning".into(),
                    binary_path: None,
                    exit_code: None,
                    stdout: None,
                    stderr: None,
                }
            })
        }));
        let ui = Arc::new(Ui::default());
        let ctx = context(ui.clone(), Path::new("/workspace"));
        let original = ToolContent::text("original output");
        let mut event = ExtensionEvent::ToolResult(ToolResultEvent {
            tool_call_id: "call".into(),
            parent_tool_call_id: None,
            tool_name: tool.into(),
            input,
            content: vec![original.clone()],
            details,
            is_error: false,
            usage: None,
        });
        let result = handler(&mut event, &ctx).await.expect("run handler");
        let calls = calls.lock().expect("read hook");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].session_id, "faux-session");
        assert_eq!(calls[0].cwd, "/workspace");
        assert_eq!(calls[0].hook_event_name, "PostToolUse");
        if expected_warning {
            let EventResult::ToolResult(result) = result else {
                panic!("expected warning content");
            };
            assert_eq!(
                result.content,
                Some(vec![original, ToolContent::text("\n\nwarning")])
            );
        } else {
            assert!(matches!(result, EventResult::None));
        }
        assert_eq!(*ui.clears.lock().expect("widget recorder"), 1);
    }
    #[tokio::test]
    async fn patch_warning() {
        check("apply_patch", serde_json::json!({}), Some(serde_json::json!({"files":[{"filePath":"a.ts","before":"before","after":"after","type":"update"}]})), RunStatus::Warning).await;
    }
    #[tokio::test]
    async fn missing_hidden() {
        check(
            "write",
            serde_json::json!({"path":"a.ts","content":"x"}),
            None,
            RunStatus::Missing,
        )
        .await;
    }
    #[tokio::test]
    async fn write_warning() {
        check(
            "write",
            serde_json::json!({"path":"a.ts","content":"x"}),
            None,
            RunStatus::Warning,
        )
        .await;
    }
    #[tokio::test]
    async fn write_clean() {
        check(
            "write",
            serde_json::json!({"path":"a.ts","content":"x"}),
            None,
            RunStatus::Pass,
        )
        .await;
    }
    #[tokio::test]
    async fn passed_payload_is_not_checked_twice() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&calls);
        let handler = create_comment_checker_tool_result_handler(Arc::new(move |input| {
            captured.lock().expect("record hook").push(input);
            Box::pin(async move {
                RunResult {
                    status: RunStatus::Pass,
                    message: String::new(),
                    binary_path: None,
                    exit_code: None,
                    stdout: None,
                    stderr: None,
                }
            })
        }));
        let ctx = context(Arc::new(Ui::default()), Path::new("/workspace"));
        async fn emit(
            handler: &maho_ext_api::ExtensionHandler,
            ctx: &ExtensionContext,
            input: JsonValue,
        ) -> EventResult {
            let mut event = ExtensionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call".into(),
                parent_tool_call_id: None,
                tool_name: "write".into(),
                input,
                content: vec![ToolContent::text("written")],
                details: None,
                is_error: false,
                usage: None,
            });
            handler(&mut event, ctx).await.expect("run handler")
        }
        assert!(matches!(
            emit(
                &handler,
                &ctx,
                serde_json::json!({"path":"a.ts","content":"x"})
            )
            .await,
            EventResult::None
        ));
        assert!(matches!(
            emit(
                &handler,
                &ctx,
                serde_json::json!({"path":"a.ts","content":"x"})
            )
            .await,
            EventResult::None
        ));
        assert_eq!(calls.lock().expect("read hook").len(), 1);
        emit(
            &handler,
            &ctx,
            serde_json::json!({"path":"a.ts","content":"y"}),
        )
        .await;
        emit(
            &handler,
            &ctx,
            serde_json::json!({"path":"b.ts","content":"x"}),
        )
        .await;
        assert_eq!(calls.lock().expect("read hook").len(), 3);
    }
    #[tokio::test]
    async fn warned_payload_is_checked_again() {
        let calls = Arc::new(Mutex::new(0usize));
        let captured = Arc::clone(&calls);
        let handler = create_comment_checker_tool_result_handler(Arc::new(move |_| {
            *captured.lock().expect("count hook") += 1;
            Box::pin(async move {
                RunResult {
                    status: RunStatus::Warning,
                    message: "warning".into(),
                    binary_path: None,
                    exit_code: None,
                    stdout: None,
                    stderr: None,
                }
            })
        }));
        let ctx = context(Arc::new(Ui::default()), Path::new("/workspace"));
        for _ in 0..2 {
            let mut event = ExtensionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call".into(),
                parent_tool_call_id: None,
                tool_name: "write".into(),
                input: serde_json::json!({"path":"a.ts","content":"x"}),
                content: vec![ToolContent::text("written")],
                details: None,
                is_error: false,
                usage: None,
            });
            let result = handler(&mut event, &ctx).await.expect("run handler");
            let EventResult::ToolResult(result) = result else {
                panic!("expected warning content");
            };
            assert_eq!(
                result.content,
                Some(vec![
                    ToolContent::text("written"),
                    ToolContent::text("\n\nwarning")
                ])
            );
        }
        assert_eq!(*calls.lock().expect("read hook"), 2);
    }
    #[tokio::test]
    async fn edit_warning() {
        check(
            "edit",
            serde_json::json!({"filePath":"a.ts","oldString":"before","newString":"after"}),
            None,
            RunStatus::Warning,
        )
        .await;
    }
    #[tokio::test]
    async fn checker_error() {
        check(
            "write",
            serde_json::json!({"path":"a.ts","content":"x"}),
            None,
            RunStatus::Error,
        )
        .await;
    }
    #[tokio::test]
    async fn given_a_patch_of_two_files_then_both_checks_run_at_once_and_keep_file_order() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let started_rx = Arc::new(Mutex::new(Some(started_rx)));
        let handler = create_comment_checker_tool_result_handler(Arc::new(move |input| {
            let file = input.tool_input.file_path.unwrap_or_default();
            let started_tx = Arc::clone(&started_tx);
            let started_rx = Arc::clone(&started_rx);
            Box::pin(async move {
                // The a.rs check finishes only after the b.rs check has started, so the pair can
                // finish only when both run at once.
                let message = if file.ends_with("a.rs") {
                    let receiver = started_rx
                        .lock()
                        .expect("a.rs receiver")
                        .take()
                        .expect("a.rs waits once");
                    receiver.await.expect("b.rs started first");
                    "A"
                } else {
                    let sender = started_tx
                        .lock()
                        .expect("b.rs sender")
                        .take()
                        .expect("b.rs signals once");
                    sender.send(()).expect("signal a.rs");
                    "B"
                };
                RunResult {
                    status: RunStatus::Warning,
                    message: message.into(),
                    binary_path: None,
                    exit_code: None,
                    stdout: None,
                    stderr: None,
                }
            })
        }));
        let ui = Arc::new(Ui::default());
        let ctx = context(ui, Path::new("/workspace"));
        let original = ToolContent::text("original output");
        let mut event = ExtensionEvent::ToolResult(ToolResultEvent {
            tool_call_id: "patch".into(),
            parent_tool_call_id: None,
            tool_name: "apply_patch".into(),
            input: serde_json::json!({"input": "*** Begin Patch\n*** End Patch"}),
            content: vec![original.clone()],
            details: Some(serde_json::json!({"files": [
                {"filePath": "a.rs", "before": "", "after": "// a\n", "type": "add"},
                {"filePath": "b.rs", "before": "", "after": "// b\n", "type": "add"}
            ]})),
            is_error: false,
            usage: None,
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            handler(&mut event, &ctx),
        )
        .await
        .expect("both checks ran at once")
        .expect("run handler");
        let EventResult::ToolResult(result) = result else {
            panic!("expected warning content");
        };
        assert_eq!(
            result.content,
            Some(vec![
                original,
                ToolContent::text("\n\nA"),
                ToolContent::text("\n\nB"),
            ])
        );
    }

    #[cfg(unix)]
    struct Located(maho_ext_pi_comment_checker::CheckerLookup);
    #[cfg(unix)]
    impl Extension for Located {
        fn register(&self, api: &mut ExtensionApi) {
            maho_ext_pi_comment_checker::register_checker(api, Arc::clone(&self.0));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_checker_is_located_once_at_session_start_and_an_edit_awaits_that_lookup() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bound = std::time::Duration::from_secs(10);
        let dir = tempfile::tempdir().expect("dir");
        let binary = dir.path().join("checker");
        std::fs::write(
            &binary,
            "#!/bin/sh\ncat >/dev/null\nprintf found >&2\nexit 2\n",
        )
        .expect("write checker");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("executable checker");
        let lookups = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let started = Mutex::new(Some(started_tx));
        let gate = Mutex::new(gate_rx);
        let counted = Arc::clone(&lookups);
        let lookup: maho_ext_pi_comment_checker::CheckerLookup = Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            if let Some(started) = started.lock().expect("started").take() {
                started.send(()).expect("test awaits the start");
            }
            gate.lock()
                .expect("gate")
                .recv_timeout(bound)
                .expect("gate opened");
            Some(binary.clone())
        });
        let mut runner = maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(Located(lookup))],
            context(Arc::new(Ui::default()), dir.path()),
        );
        runner
            .emit(ExtensionEvent::SessionStart(SessionStartEvent {
                sizes_only: false,
                reason: SessionReason::Startup,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: None,
            }))
            .await
            .expect("session start");
        tokio::time::timeout(bound, started_rx)
            .await
            .expect("lookup started in the background")
            .expect("start signal");
        let edit = |path: &str| ToolResultEvent {
            tool_call_id: "write-1".into(),
            parent_tool_call_id: None,
            tool_name: "write".into(),
            input: serde_json::json!({"path":path,"content":"x"}),
            content: vec![ToolContent::text("written")],
            details: None,
            is_error: false,
            usage: None,
        };
        // The edit is polled first, while the lookup is still held at the gate.
        let (first, ()) = tokio::time::timeout(bound, async {
            tokio::join!(runner.emit_tool_result(edit("a.py")), async {
                gate_tx.send(()).expect("lookup awaits the gate");
            })
        })
        .await
        .expect("bounded edit");
        let second = tokio::time::timeout(bound, runner.emit_tool_result(edit("b.py")))
            .await
            .expect("bounded edit");
        for result in [first, second] {
            let content = result
                .expect("emit")
                .and_then(|result| result.content)
                .expect("the located checker warned");
            assert_eq!(content.len(), 2);
        }
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sizes_only_start_looks_nothing_up_and_an_absent_checker_is_looked_up_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bound = std::time::Duration::from_secs(10);
        let dir = tempfile::tempdir().expect("dir");
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&lookups);
        let lookup: maho_ext_pi_comment_checker::CheckerLookup = Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            None
        });
        let mut runner = maho_ext_host::ExtensionRunner::from_static(
            vec![Box::new(Located(lookup))],
            context(Arc::new(Ui::default()), dir.path()),
        );
        runner
            .emit(ExtensionEvent::SessionStart(SessionStartEvent {
                sizes_only: true,
                reason: SessionReason::Startup,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: None,
            }))
            .await
            .expect("session start");
        // Nothing was spawned, so no lookup can still be on its way.
        assert_eq!(
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks(),
            0
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 0);
        for path in ["a.py", "b.py"] {
            let result = tokio::time::timeout(
                bound,
                runner.emit_tool_result(ToolResultEvent {
                    tool_call_id: "write-1".into(),
                    parent_tool_call_id: None,
                    tool_name: "write".into(),
                    input: serde_json::json!({"path":path,"content":"x"}),
                    content: vec![ToolContent::text("written")],
                    details: None,
                    is_error: false,
                    usage: None,
                }),
            )
            .await
            .expect("bounded edit")
            .expect("emit");
            assert!(
                result.and_then(|result| result.content).is_none(),
                "an absent checker changes nothing"
            );
        }
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
    }
}
