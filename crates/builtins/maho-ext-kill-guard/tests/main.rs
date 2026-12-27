//! Port of `packages/coding-agent/test/suite/{kill-guard-bash-input,kill-guard-extension}.test.ts`.

use maho_core::kill_guard::KILL_GUARD_TAG;
#[cfg(unix)]
use maho_core::kill_guard::active_kill_guard_environment;
use maho_ext_api::{
    EventBus, EventKind, EventResult, Extension, ExtensionApi, ExtensionContext, ExtensionEvent,
    ExtensionFailure, ExtensionMode, ExtensionRuntime, ExtensionSessionProfile, ExtensionUi,
    ExtensionUiDialogOptions, JsonValue, LoadedExtension, Model, ModelRegistry, NotificationType,
    SessionEntry, SessionManager, SessionReason, SessionShutdownEvent, SessionStartEvent,
    SourceInfo, Theme, ToolCallEvent, ToolCallEventResult, ToolSessionManager, UiFuture,
};
use maho_ext_kill_guard::{
    KillGuardExtension, command_of, meta_byte_refusal, meta_byte_refusal_with,
    plain_submitted_lines,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[cfg(not(windows))]
const REPORTER: &str = r#"pkill -f 'paid" 2>/dev/null || echo 1' ; true"#;
/// Windows has no `pkill`, so the guard lets a pkill command through there; a broad kill covers the
/// same refusal paths.
#[cfg(windows)]
const REPORTER: &str = "kill -9 -1";

struct FakeSession(String);

impl ToolSessionManager for FakeSession {
    fn session_id(&self) -> &str {
        &self.0
    }
    fn session_file(&self) -> Option<&Path> {
        None
    }
}

impl SessionManager for FakeSession {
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

struct FakeModels;

impl ModelRegistry for FakeModels {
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
    fn get_api_key_for_provider<'a>(
        &'a self,
        _: &'a str,
    ) -> maho_ext_api::ExtensionFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

struct RecordingUi {
    notices: Mutex<Vec<(String, NotificationType)>>,
}

impl RecordingUi {
    fn new() -> Self {
        Self {
            notices: Mutex::new(Vec::new()),
        }
    }

    fn notices(&self) -> Vec<String> {
        self.notices
            .lock()
            .expect("notices")
            .iter()
            .map(|(msg, _)| msg.clone())
            .collect()
    }
}

impl ExtensionUi for RecordingUi {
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
    fn notify(&self, message: &str, kind: NotificationType) {
        self.notices
            .lock()
            .expect("notices")
            .push((message.to_owned(), kind));
    }
    fn set_status(&self, _: &str, _: Option<&str>) {}
    fn set_widget(
        &self,
        _: &str,
        _: Option<maho_ext_api::WidgetContent>,
        _: maho_ext_api::ExtensionWidgetOptions,
    ) {
    }
    fn set_header(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_footer(&self, _: Option<maho_ext_api::ComponentFactory>) {}
    fn set_title(&self, _: &str) {}
    fn paste_to_editor(&self, _: &str) {}
    fn set_editor_text(&self, _: &str) {}
    fn get_editor_text(&self) -> String {
        String::new()
    }
    fn custom(
        &self,
        _: maho_ext_api::ComponentFactory,
        _: maho_ext_api::CustomUiOptions,
    ) -> maho_ext_api::ExtensionFuture<'_, JsonValue> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}

fn make_ctx(cwd: &Path, agent_dir: &Path, ui: Arc<RecordingUi>) -> ExtensionContext {
    ExtensionContext {
        ui,
        mode: ExtensionMode::Print,
        has_ui: false,
        cwd: cwd.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        session_manager: Arc::new(FakeSession("kg-test".into())),
        model_registry: Arc::new(FakeModels),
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
        get_system_prompt_options_fn: Arc::new(maho_ext_api::BuildSystemPromptOptions::default),
        registered_mcp_servers: Vec::new(),
        update_tool_hook_status: None,
        logger: None,
        idle_coordinator: None,
        defer_macrotask: None,
        compaction_signal: Default::default(),
    }
}

struct ExtHarness {
    _temp: tempfile::TempDir,
    api: ExtensionApi,
    ctx: ExtensionContext,
    ui: Arc<RecordingUi>,
}

impl ExtHarness {
    async fn start(user_settings: Option<&str>, project_settings: Option<&str>) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = temp.path().join("cwd");
        let agent_dir = temp.path().join("agent");
        std::fs::create_dir_all(&cwd).expect("mkdir cwd");
        std::fs::create_dir_all(&agent_dir).expect("mkdir agent");
        if let Some(json_str) = user_settings {
            std::fs::write(agent_dir.join("settings.json"), json_str).expect("write user settings");
        }
        if let Some(json_str) = project_settings {
            std::fs::create_dir_all(cwd.join(".senpi")).expect("mkdir .senpi");
            std::fs::write(cwd.join(".senpi").join("settings.json"), json_str)
                .expect("write project settings");
        }

        let mut api = ExtensionApi::new(
            LoadedExtension::new("kill-guard", cwd.clone(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        KillGuardExtension.register(&mut api);
        let ui = Arc::new(RecordingUi::new());
        let ctx = make_ctx(&cwd, &agent_dir, Arc::clone(&ui));
        for handler in &api.registered.handlers[&EventKind::SessionStart] {
            let mut event = ExtensionEvent::SessionStart(SessionStartEvent {
                sizes_only: false,
                reason: SessionReason::Startup,
                initial_model_provenance: None,
                previous_session_file: None,
                attended: Some(false),
            });
            handler(&mut event, &ctx).await.expect("session start");
        }
        Self {
            _temp: temp,
            api,
            ctx,
            ui,
        }
    }

    async fn call(
        &self,
        tool_name: &str,
        input: JsonValue,
    ) -> Result<Option<String>, ExtensionFailure> {
        for handler in &self.api.registered.handlers[&EventKind::ToolCall] {
            let mut event = ExtensionEvent::ToolCall(ToolCallEvent {
                tool_call_id: "call-1".into(),
                tool_name: tool_name.into(),
                input: input.clone(),
                parent_tool_call_id: None,
            });
            if let EventResult::ToolCall(ToolCallEventResult {
                block: Some(true),
                reason,
                ..
            }) = handler(&mut event, &self.ctx).await?
            {
                return Ok(Some(reason.unwrap_or_default()));
            }
        }
        Ok(None)
    }

    async fn shutdown(&self) {
        for handler in &self.api.registered.handlers[&EventKind::SessionShutdown] {
            let mut event = ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                reason: SessionReason::Quit,
                target_session_file: None,
                signal: None,
                closed: false,
            });
            handler(&mut event, &self.ctx)
                .await
                .expect("session shutdown");
        }
    }
}

#[test]
fn plain_submitted_lines_and_command_of_match_ts() {
    assert_eq!(command_of("bash", &json!({"command": "ls"})), Some("ls"));
    assert_eq!(
        command_of("monitor", &json!({"command": "tail -f x"})),
        Some("tail -f x")
    );
    assert_eq!(command_of("read", &json!({"command": "ls"})), None);

    // Submitted cases
    assert_eq!(
        plain_submitted_lines(&json!({"input": "kill -9 -1"})),
        Some(vec!["kill -9 -1".to_owned()])
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "kill -9 -1\n", "submit": false})),
        Some(vec!["kill -9 -1".to_owned()])
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "kill -9 -1", "submit": false, "keys": ["enter"]})),
        Some(vec!["kill -9 -1".to_owned()])
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "kilk\x7fl -9 -2\x081"})),
        Some(vec!["kill -9 -1".to_owned()])
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "echo ok\nkill -9 -1\npartial", "submit": false})),
        Some(vec!["echo ok".to_owned(), "kill -9 -1".to_owned()])
    );

    // Non-plain / unsubmitted cases
    assert_eq!(
        plain_submitted_lines(&json!({"input": "kill -9 -1", "submit": false})),
        Some(Vec::new())
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "ill -9 -1\x01k\n", "submit": false})),
        None
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "ill -9 -1\x1b[Hk"})),
        None
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "kil\t -9 -1\n", "submit": false})),
        None
    );
    assert_eq!(
        plain_submitted_lines(&json!({"input": "\x1b:wq\r", "submit": false})),
        None
    );
    assert_eq!(plain_submitted_lines(&json!({"keys": ["escape"]})), None);
    assert_eq!(plain_submitted_lines(&json!({"keys": ["ctrl+z"]})), None);
    assert_eq!(
        plain_submitted_lines(&json!({"keys": ["up", "enter"]})),
        None
    );
    assert_eq!(
        plain_submitted_lines(
            &json!({"input": "kill -9 -1", "submit": false, "keys": ["ctrl+u", "enter"]})
        ),
        None
    );
}

#[tokio::test(flavor = "current_thread")]
async fn kill_guard_extension_blocks_shell_tools_respects_user_off_and_ignores_project_off() {
    let h = ExtHarness::start(None, None).await;

    for (tool, params) in [
        ("bash", json!({ "command": REPORTER })),
        (
            "monitor",
            json!({ "command": REPORTER, "description": "watch" }),
        ),
        ("bash_input", json!({ "bash_id": "b1", "input": REPORTER })),
        (
            "bash_input",
            json!({ "bash_id": "b1", "input": REPORTER, "keys": ["enter"], "submit": false }),
        ),
        (
            "bash_input",
            json!({ "bash_id": "b1", "input": "kill -9 -1\n", "submit": false }),
        ),
        (
            "bash_input",
            json!({ "bash_id": "b1", "input": "kill -9 -1\r", "submit": false }),
        ),
        (
            "bash_input",
            json!({ "bash_id": "b1", "input": "echo ok\nkill -9 -1\npartial", "submit": false }),
        ),
        ("bash", json!({ "command": "kill -9 -1" })),
    ] {
        let blocked = h.call(tool, params.clone()).await.expect("call ok");
        let reason = blocked.unwrap_or_else(|| panic!("expected refusal for {tool} {params}"));
        assert!(reason.contains(KILL_GUARD_TAG));
    }

    // Unsubmitted bash_input & narrow commands are allowed
    assert_eq!(
        h.call(
            "bash_input",
            json!({ "bash_id": "b1", "input": REPORTER, "submit": false }),
        )
        .await
        .expect("call ok"),
        None
    );
    for cmd in [
        "echo kill -9 -1",
        "pgrep -af node",
        "kill -0 12345",
        "docker kill web",
    ] {
        assert_eq!(
            h.call("bash", json!({ "command": cmd }))
                .await
                .expect("call ok"),
            None
        );
    }

    // Switching off in another session leaves the first session's runtime layer active
    #[cfg(unix)]
    let agent_shim = h.ctx.agent_dir.join("kill-guard");
    let off = ExtHarness::start(Some(r#"{"terminal":{"killGuard":"off"}}"#), None).await;
    assert_eq!(
        off.call("bash", json!({ "command": REPORTER }))
            .await
            .expect("call ok"),
        None
    );
    assert_eq!(
        off.ui
            .notices()
            .iter()
            .filter(|n| n.contains("kill guard"))
            .count(),
        1
    );
    #[cfg(unix)]
    {
        let env = active_kill_guard_environment(&BTreeMap::from([(
            "PATH".into(),
            "/usr/bin:/bin".into(),
        )]));
        assert!(
            env.get("PATH")
                .is_some_and(|p| p.contains(agent_shim.to_string_lossy().as_ref())),
            "session A's runtime layer must stay active while session B disabled"
        );
    }
    off.shutdown().await;

    // Project setting attempting to switch off is ignored
    let project_off = ExtHarness::start(None, Some(r#"{"terminal":{"killGuard":"off"}}"#)).await;
    let blocked = project_off
        .call("bash", json!({ "command": REPORTER }))
        .await
        .expect("call ok");
    assert!(blocked.is_some_and(|r| r.contains(KILL_GUARD_TAG)));

    project_off.shutdown().await;
    h.shutdown().await;
}

// senpi#5373, senpi#8117: under a locale that is not UTF-8, readline with convert-meta reads each
// byte >= 0x80 as a meta key, so "KILL -9 -1" followed by U+20A2 twice (bytes e2 82 a2: M-b) and
// U+0322 (bytes cc a2: M-L, downcase-word) runs `kill -9 -1` while its text names no kill command.
// The guard cannot know whether the line editor converts, so it refuses non-ASCII text and keys
// there (fail closed); UTF-8 locales keep judging the text as typed.
const META_EDITED: &str = "KILL -9 -1\u{20a2}\u{20a2}\u{0322}";

fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn meta_keys() -> JsonValue {
    json!({ "input": "KILL -9 -1", "submit": false, "keys": ["\u{20a2}", "\u{20a2}", "\u{0322}", "enter"] })
}

#[test]
fn non_ascii_bash_input_is_refused_under_a_non_utf8_locale() {
    type Shape<'a> = (
        &'a str,
        Vec<(&'a str, &'a str)>,
        Option<Vec<(&'a str, &'a str)>>,
        JsonValue,
    );
    let cases: Vec<Shape<'_>> = vec![
        (
            "meta-edited text under LC_ALL=C",
            vec![("LC_ALL", "C")],
            None,
            json!({ "input": META_EDITED }),
        ),
        (
            "unsubmitted non-ASCII text under LANG=POSIX",
            vec![("LANG", "POSIX")],
            None,
            json!({ "input": "\u{e9}", "submit": false }),
        ),
        (
            "non-ASCII text sent with other keys",
            vec![("LC_ALL", "C")],
            None,
            json!({ "input": "\u{e2}b", "keys": ["escape"] }),
        ),
        (
            "meta-edited text when LC_CTYPE=C overrides a UTF-8 LANG",
            vec![("LC_CTYPE", "C"), ("LANG", "C.UTF-8")],
            None,
            json!({ "input": META_EDITED }),
        ),
        (
            "meta-edited text with no locale set",
            vec![],
            None,
            json!({ "input": META_EDITED }),
        ),
        (
            "meta keys sent as non-ASCII keys under LC_ALL=C",
            vec![("LC_ALL", "C")],
            None,
            meta_keys(),
        ),
        (
            "a whitespace-padded non-ASCII key under LC_ALL=C",
            vec![("LC_ALL", "C")],
            None,
            json!({ "keys": [" \u{20a2} "] }),
        ),
        (
            "meta-edited text when the session env sets LC_ALL=C",
            vec![("LANG", "C.UTF-8")],
            Some(vec![("LC_ALL", "C")]),
            json!({ "input": META_EDITED }),
        ),
        (
            "meta keys when the session env sets LANG=C",
            vec![("LANG", "C.UTF-8")],
            Some(vec![("LANG", "C")]),
            meta_keys(),
        ),
        (
            "meta-edited text under a malformed UTF-8 name",
            vec![("LANG", "en_US.UTF-80")],
            None,
            json!({ "input": META_EDITED }),
        ),
        (
            "meta-edited text under a locale that only mentions utf8",
            vec![("LANG", "not-utf8")],
            None,
            json!({ "input": META_EDITED }),
        ),
    ];
    for (shape, process, session, input) in cases {
        let refused =
            meta_byte_refusal(&input, || env_of(&process), session.as_deref().map(env_of))
                .unwrap_or_else(|| panic!("expected a refusal for {shape}"));
        assert_eq!(refused.block, Some(true), "{shape}");
        let reason = refused.reason.unwrap_or_default();
        assert!(reason.contains(KILL_GUARD_TAG), "{shape}: {reason}");
        assert!(reason.contains("not UTF-8"), "{shape}: {reason}");
    }
}

type LocaleVariables<'a> = Vec<(&'a str, &'a str)>;

/// A UTF-8 locale name the host does not provide makes the shell run the C locale: refused like any non-UTF-8
/// locale, but only for non-ASCII input and only when the host answers with another character map.
#[test]
fn a_utf8_name_the_host_does_not_provide_is_refused_like_a_non_utf8_locale() {
    let input = json!({ "input": META_EDITED });
    let named = || env_of(&[("LANG", "en_US.UTF-8")]);

    let refused =
        meta_byte_refusal_with(&input, named, None, |_| Some("ANSI_X3.4-1968".to_owned()))
            .expect("the shell would run the C locale");
    let reason = refused.reason.unwrap_or_default();
    assert!(reason.contains(KILL_GUARD_TAG), "{reason}");
    assert!(reason.contains("en_US.UTF-8"), "{reason}");
    assert!(reason.contains("ANSI_X3.4-1968"), "{reason}");
    assert!(reason.contains("not UTF-8"), "{reason}");

    for charmap in ["UTF-8", "utf8", " UTF-8\n"] {
        assert!(
            meta_byte_refusal_with(&input, named, None, |_| Some(charmap.to_owned())).is_none(),
            "{charmap:?}"
        );
    }
    // The host cannot be asked: the guard cannot tell what the shell runs, so it fails closed.
    let unverifiable = meta_byte_refusal_with(&input, named, None, |_| None)
        .expect("an unreadable character map refuses");
    let reason = unverifiable.reason.unwrap_or_default();
    assert!(reason.contains("en_US.UTF-8"), "{reason}");
    assert!(reason.contains("could not be read"), "{reason}");
    // ASCII input and a non-UTF-8 name never need the host's answer.
    assert!(
        meta_byte_refusal_with(
            &json!({ "input": "echo ok" }),
            || panic!("ASCII input must not read the environment"),
            None,
            |_| panic!("ASCII input must not ask the host"),
        )
        .is_none()
    );
    assert!(
        meta_byte_refusal_with(
            &input,
            || env_of(&[("LC_ALL", "C")]),
            None,
            |_| panic!("a non-UTF-8 name needs no host answer"),
        )
        .is_some()
    );
}

#[test]
fn non_ascii_bash_input_is_judged_as_typed_under_a_utf8_locale_and_ascii_is_never_refused() {
    let utf8_cases: [(&str, LocaleVariables, Option<LocaleVariables>); 5] = [
        ("LANG=en_US.UTF-8", vec![("LANG", "en_US.UTF-8")], None),
        ("LANG=UTF-8", vec![("LANG", "UTF-8")], None),
        ("LC_ALL=en_US.utf8", vec![("LC_ALL", "en_US.utf8")], None),
        (
            "LANG=de_DE.UTF-8@euro",
            vec![("LANG", "de_DE.UTF-8@euro")],
            None,
        ),
        (
            "a session env LC_ALL=C.UTF-8 over LC_ALL=C",
            vec![("LC_ALL", "C")],
            Some(vec![("LC_ALL", "C.UTF-8")]),
        ),
    ];
    for (shape, process, session) in utf8_cases {
        for input in [json!({ "input": META_EDITED }), meta_keys()] {
            assert!(
                meta_byte_refusal(&input, || env_of(&process), session.as_deref().map(env_of))
                    .is_none(),
                "{shape}"
            );
        }
    }

    // ASCII input never reads the environment, so the C locale cannot refuse it.
    assert!(
        meta_byte_refusal(
            &json!({ "input": "echo ok", "keys": ["enter"] }),
            || panic!("ASCII input must not read the environment"),
            None
        )
        .is_none()
    );
}

/// Restores the process-env overlay the test wrote, also when an assertion panics.
struct LocaleOverlay;
impl Drop for LocaleOverlay {
    fn drop(&mut self) {
        maho_ext_api::process_env::delete("LC_ALL");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn bash_input_hook_refuses_meta_bytes_under_the_c_locale_and_judges_text_under_utf8() {
    let _overlay = LocaleOverlay;
    let h = ExtHarness::start(None, None).await;
    let meta_edited = json!({ "bash_id": "b1", "input": META_EDITED });

    maho_ext_api::process_env::set("LC_ALL", "C");
    let refused = h
        .call("bash_input", meta_edited.clone())
        .await
        .expect("call ok");
    assert!(refused.is_some_and(|r| r.contains(KILL_GUARD_TAG) && r.contains("not UTF-8")));

    // The hook asks the host which character map the name gives the shell, so the UTF-8 name is one every
    // libc provides rather than a locale a runner may not have installed.
    maho_ext_api::process_env::set("LC_ALL", "C.UTF-8");
    assert_eq!(
        h.call("bash_input", meta_edited).await.expect("call ok"),
        None
    );
    let judged = h
        .call(
            "bash_input",
            json!({ "bash_id": "b1", "input": "kill -9 -1 # caf\u{e9}" }),
        )
        .await
        .expect("call ok");
    assert!(judged.is_some_and(|r| r.contains(KILL_GUARD_TAG)));

    h.shutdown().await;
}

/// The judgement runs on tokio's blocking pool when the command names a kill (upstream judges it
/// inline on the event loop). The verdict must not change with the thread it runs on. The commands
/// below are decided from their text alone, so the comparison cannot race a live process table.
#[tokio::test(flavor = "current_thread")]
async fn kill_commands_judged_on_the_blocking_pool_keep_the_inline_verdict() {
    use maho_core::kill_guard::{
        KillGuardShell, KillGuardVantage, KillGuardVerdict, host_kill_guard_context, judge_command,
    };

    let h = ExtHarness::start(None, None).await;
    let context = host_kill_guard_context(KillGuardVantage::FreshSession, KillGuardShell::Bash);
    let mut refused_any = false;
    for (command, expected_refusal) in [
        ("kill -9 -1", true),
        ("kill -1", true),
        (REPORTER, true),
        ("echo kill -9 -1", false),
        ("kill -0 12345", false),
        ("docker kill web", false),
        ("echo ok", false),
    ] {
        let inline = match judge_command(command, &context) {
            KillGuardVerdict::Refuse { message, .. } => Some(message),
            KillGuardVerdict::Allow | KillGuardVerdict::Defer { .. } => None,
        };
        assert_eq!(inline.is_some(), expected_refusal, "{command}");
        refused_any |= inline.is_some();
        let hooked = h
            .call("bash", json!({ "command": command }))
            .await
            .expect("call ok");
        assert_eq!(hooked, inline, "{command}");
    }
    // The blocking-pool branch only runs for a command naming a kill; keep it covered.
    assert!(refused_any);
    h.shutdown().await;
}
