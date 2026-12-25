//! Port of the `index.test.ts` "report prompt after OmO stopped unexpectedly" cases (omo 293a97ecc9,
//! 4fcdc7daf6, 510443cf6a): crash markers, the TUI-only notice and the crash section the next /bug carries.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use maho_ext_api::{
    EventBus, EventKind, Extension, ExtensionApi, ExtensionContext, ExtensionEvent, ExtensionMode,
    ExtensionRuntime, ExtensionSessionProfile, ExtensionUi, ExtensionUiDialogOptions, JsonValue,
    LoadedExtension, Model, ModelRegistry, NotificationType, SessionEntry, SessionManager,
    SessionReason, SessionShutdownEvent, SessionStartEvent, SourceInfo, Theme, ToolSessionManager,
    UiFuture,
};
use maho_omo_feedback::index::CrashMarkerOverrides;
use maho_omo_feedback::submit::{TransportFuture, TransportRequest, TransportResponse};
use maho_omo_feedback::{FeedbackComponent, FeedbackComponentOptions, Redaction};
use serde_json::Value;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct TestSession;
impl ToolSessionManager for TestSession {
    fn session_id(&self) -> &str {
        "ses_1"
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

struct TestModels;
impl ModelRegistry for TestModels {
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

#[derive(Default)]
struct RecordingUi {
    choices: Mutex<VecDeque<String>>,
    selects: Mutex<Vec<Vec<String>>>,
    notices: Mutex<Vec<String>>,
}
impl ExtensionUi for RecordingUi {
    fn select<'a>(
        &'a self,
        _: &'a str,
        options: &'a [String],
        _: ExtensionUiDialogOptions,
    ) -> UiFuture<'a, Option<String>> {
        lock(&self.selects).push(options.to_vec());
        let choice = lock(&self.choices).pop_front();
        Box::pin(async move { choice })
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
        Box::pin(async { Some("it stopped while answering".to_string()) })
    }
    fn notify(&self, message: &str, _: NotificationType) {
        lock(&self.notices).push(message.to_string());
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

type Deferred = Arc<Mutex<Vec<Box<dyn FnOnce() + Send>>>>;

fn context(
    ui: Arc<RecordingUi>,
    mode: ExtensionMode,
    has_ui: bool,
    deferred: &Deferred,
) -> ExtensionContext {
    let deferred = Arc::clone(deferred);
    ExtensionContext {
        ui,
        mode,
        has_ui,
        cwd: PathBuf::from("/tmp/project"),
        agent_dir: PathBuf::from("/tmp/project/.omo"),
        session_manager: Arc::new(TestSession),
        model_registry: Arc::new(TestModels),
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
        defer_macrotask: Some(Arc::new(move |work: Box<dyn FnOnce() + Send>| {
            lock(&deferred).push(work)
        })),
        compaction_signal: Default::default(),
    }
}

struct Launch<'a> {
    state_dir: &'a Path,
    pid: u32,
    alive: Arc<dyn Fn(u32) -> bool + Send + Sync>,
    choices: &'a [&'a str],
    has_ui: bool,
    mode: ExtensionMode,
    desktop: bool,
    response: Option<(u16, String)>,
    extra_env: BTreeMap<String, String>,
}

impl<'a> Launch<'a> {
    fn new(state_dir: &'a Path, pid: u32) -> Self {
        Self {
            state_dir,
            pid,
            alive: Arc::new(|_: u32| false),
            choices: &[],
            has_ui: true,
            mode: ExtensionMode::Tui,
            desktop: false,
            response: None,
            extra_env: BTreeMap::new(),
        }
    }

    fn alive(mut self, alive: impl Fn(u32) -> bool + Send + Sync + 'static) -> Self {
        self.alive = Arc::new(alive);
        self
    }

    fn response(mut self, status: u16, body: &str) -> Self {
        self.response = Some((status, body.to_string()));
        self
    }

    fn env(mut self, key: &str, value: &str) -> Self {
        self.extra_env.insert(key.to_string(), value.to_string());
        self
    }

    async fn start(self) -> Launched {
        let requests: Arc<Mutex<Vec<TransportRequest>>> = Arc::default();
        let transport_requests = Arc::clone(&requests);
        let (status, body) = self
            .response
            .clone()
            .unwrap_or_else(|| (201, r#"{"id":"rpt_9"}"#.to_string()));
        let home = self.state_dir.join("home");
        let mut env = BTreeMap::from([
            ("HOME".to_string(), home.to_string_lossy().into_owned()),
            (
                "MAHO_CODING_AGENT_DIR".to_string(),
                self.state_dir.join("agent").to_string_lossy().into_owned(),
            ),
            ("OMO_NATIVE_INSTALL_ID".to_string(), "b".repeat(64)),
            (
                "OMO_NATIVE_SEND_ANONYMOUS_TELEMETRY".to_string(),
                "0".to_string(),
            ),
            ("DO_NOT_TRACK".to_string(), "1".to_string()),
            (
                "OMO_SERVICE_API_URL".to_string(),
                "https://api.omo.dev".to_string(),
            ),
        ]);
        if self.desktop {
            env.insert("OMO_NATIVE_SURFACE".to_string(), "desktop".to_string());
        }
        env.extend(self.extra_env.clone());
        let component = FeedbackComponent::new(FeedbackComponentOptions {
            env: Some(env),
            state_dir: Some(self.state_dir.to_path_buf()),
            home_dir: Some(home),
            omo_version: Some("5.1.36".into()),
            host_version: Some("2026.10.18-1".into()),
            channel: Some("beta".into()),
            transport: Some(Arc::new(
                move |request: TransportRequest| -> TransportFuture {
                    lock(&transport_requests).push(request);
                    let body = body.clone();
                    Box::pin(async move { Ok(TransportResponse { status, body }) })
                },
            )),
            redact_for_upload: Some(Arc::new(|text: &str| Redaction {
                text: text.to_string(),
                count: 0,
            })),
            credential_store: Some(Arc::new(
                maho_omo_memory::device_session::account_source::UnavailableCredentialStore,
            )),
            crash_marker: CrashMarkerOverrides {
                pid: Some(self.pid),
                is_alive: Some(self.alive),
                now: None,
            },
            ..Default::default()
        });
        let mut api = ExtensionApi::new(
            LoadedExtension::new(
                "feedback",
                self.state_dir.to_path_buf(),
                SourceInfo::default(),
            ),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        component.register(&mut api);
        let ui = Arc::new(RecordingUi {
            choices: Mutex::new(
                self.choices
                    .iter()
                    .map(|choice| choice.to_string())
                    .collect(),
            ),
            ..Default::default()
        });
        let deferred: Deferred = Arc::default();
        let ctx = context(Arc::clone(&ui), self.mode, self.has_ui, &deferred);
        let launched = Launched {
            api,
            ctx,
            ui,
            deferred,
            requests,
        };
        launched
            .dispatch(
                EventKind::SessionStart,
                ExtensionEvent::SessionStart(SessionStartEvent {
                    sizes_only: false,
                    reason: SessionReason::Startup,
                    initial_model_provenance: None,
                    previous_session_file: None,
                    attended: None,
                }),
            )
            .await;
        launched
    }
}

struct Launched {
    api: ExtensionApi,
    ctx: ExtensionContext,
    ui: Arc<RecordingUi>,
    deferred: Deferred,
    requests: Arc<Mutex<Vec<TransportRequest>>>,
}

impl Launched {
    async fn dispatch(&self, kind: EventKind, mut event: ExtensionEvent) {
        let handlers = self
            .api
            .registered
            .handlers
            .get(&kind)
            .cloned()
            .unwrap_or_default();
        for handler in handlers {
            handler(&mut event, &self.ctx).await.expect("handled");
        }
    }

    async fn shutdown(&self, reason: SessionReason) {
        self.dispatch(
            EventKind::SessionShutdown,
            ExtensionEvent::SessionShutdown(SessionShutdownEvent {
                reason,
                target_session_file: None,
                signal: None,
                closed: false,
            }),
        )
        .await;
    }

    fn deferred_count(&self) -> usize {
        lock(&self.deferred).len()
    }

    fn run_deferred(&self) {
        let work: Vec<_> = lock(&self.deferred).drain(..).collect();
        for task in work {
            task();
        }
    }

    async fn bug(&self, args: &str) {
        let handler = self
            .api
            .registered
            .commands
            .iter()
            .find(|command| command.name == "bug")
            .expect("bug command")
            .handler
            .clone();
        handler(args, &self.ctx).await.expect("bug ran");
    }

    fn notices(&self) -> Vec<String> {
        lock(&self.ui.notices).clone()
    }

    fn selects(&self) -> Vec<Vec<String>> {
        lock(&self.ui.selects).clone()
    }

    fn sent(&self) -> Vec<Value> {
        lock(&self.requests)
            .iter()
            .map(|request| serde_json::from_str(&request.body).expect("json body"))
            .collect()
    }

    fn requests(&self) -> Vec<TransportRequest> {
        lock(&self.requests).clone()
    }
}

fn leave_marker(state_dir: &Path, pid: u32, started_at: &str) {
    let running = state_dir.join("feedback").join("running");
    std::fs::create_dir_all(&running).expect("running dir");
    std::fs::write(
        running.join(format!("{pid}.json")),
        serde_json::json!({"pid": pid, "startedAt": started_at}).to_string(),
    )
    .expect("marker");
}

const STARTED_AT: &str = "2026-10-20T01:00:00.000Z";

fn markers(state_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(state_dir.join("feedback").join("running")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn crash_sections(body: &Value) -> Vec<&Value> {
    body["sections"]
        .as_array()
        .expect("sections")
        .iter()
        .filter(|section| section["id"] == "crash")
        .collect()
}

// oh-my-openagent#17092: a terminal started by an orchestrator gets its task typed in right after start; a
// dialog opened at first paint took that input, so the agent began with no task.
#[tokio::test]
async fn the_report_offer_after_a_stopped_run_is_a_notice_and_no_dialog_claims_the_first_input() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 1500).start().await;
    leave_marker(dir.path(), 4141, STARTED_AT);
    let next = Launch::new(dir.path(), 1501)
        .alive(|pid| pid == 1500)
        .start()
        .await;

    assert_eq!(next.deferred_count(), 1);
    next.run_deferred();

    assert_eq!(next.selects(), Vec::<Vec<String>>::new());
    assert_eq!(next.notices().len(), 1);
    assert_eq!(next.sent().len(), 0);
}

#[tokio::test]
async fn only_the_first_bug_after_the_notice_carries_the_crash_section() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 1600).start().await;
    leave_marker(dir.path(), 4646, STARTED_AT);
    let next = Launch {
        choices: &["Send report", "Send report"],
        ..Launch::new(dir.path(), 1601).alive(|pid| pid == 1600)
    }
    .start()
    .await;
    next.run_deferred();
    next.bug("").await;
    next.bug("again").await;

    let counts: Vec<usize> = next
        .sent()
        .iter()
        .map(|body| crash_sections(body).len())
        .collect();
    assert_eq!(counts, [1, 0]);
}

#[tokio::test]
async fn bug_after_the_notice_carries_the_crash_section_through_the_usual_preview() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 1000).start().await;
    leave_marker(dir.path(), 4242, STARTED_AT);
    let next = Launch {
        choices: &["Send report"],
        ..Launch::new(dir.path(), 1001).alive(|pid| pid == 1000)
    }
    .start()
    .await;

    assert_eq!(next.deferred_count(), 1);
    next.run_deferred();
    let notices = next.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("/bug"), "{notices:?}");
    next.bug("").await;

    assert_eq!(
        next.selects()[0],
        ["Send report", "See exactly what is sent", "Cancel"]
    );
    let sent = next.sent();
    assert_eq!(sent.len(), 1);
    let crash = crash_sections(&sent[0]);
    assert!(
        crash[0]["text"]
            .as_str()
            .expect("crash text")
            .contains(STARTED_AT)
    );
    assert_eq!(markers(dir.path()), ["1000.json", "1001.json"]);
}

#[tokio::test]
async fn the_same_stopped_run_is_never_offered_twice() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 2000).start().await;
    leave_marker(dir.path(), 4343, STARTED_AT);
    let asked = Launch::new(dir.path(), 2001)
        .alive(|pid| pid == 2000)
        .start()
        .await;
    assert_eq!(asked.deferred_count(), 1);
    asked.run_deferred();
    assert_eq!(asked.notices().len(), 1);
    assert_eq!(asked.sent().len(), 0);

    let again = Launch::new(dir.path(), 2002)
        .alive(|pid| pid == 2000 || pid == 2001)
        .start()
        .await;
    assert_eq!(again.deferred_count(), 0);
}

#[tokio::test]
async fn an_earlier_dont_ask_again_answer_still_suppresses_the_offer() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 3000).start().await;
    std::fs::write(
        dir.path().join("feedback").join("crash-prompt.json"),
        r#"{"dontAsk":true}"#,
    )
    .expect("prefs");

    leave_marker(dir.path(), 4545, STARTED_AT);
    let later = Launch::new(dir.path(), 3002)
        .alive(|pid| pid == 3000 || pid == 3001)
        .start()
        .await;
    assert_eq!(later.deferred_count(), 0);
}

// Upstream keeps one stop-signal listener pair per feedback generation; natively the component registers
// none, and the host turns SIGHUP/SIGTERM into a `quit` shutdown, which the quit case below covers.
#[tokio::test]
async fn a_quit_removes_this_run_marker_while_a_reload_keeps_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let quitting = Launch::new(dir.path(), 5000).start().await;
    assert_eq!(markers(dir.path()), ["5000.json"]);
    quitting.shutdown(SessionReason::Reload).await;
    assert_eq!(markers(dir.path()), ["5000.json"]);
    quitting.shutdown(SessionReason::Quit).await;
    assert_eq!(markers(dir.path()), Vec::<String>::new());
}

#[tokio::test]
async fn a_marker_of_a_still_running_omo_is_neither_reported_nor_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 7000).start().await;
    leave_marker(dir.path(), 7777, STARTED_AT);
    let next = Launch::new(dir.path(), 7001)
        .alive(|pid| pid == 7000 || pid == 7777)
        .start()
        .await;
    assert_eq!(next.deferred_count(), 0);
    assert_eq!(markers(dir.path()), ["7000.json", "7001.json", "7777.json"]);
}

#[tokio::test]
async fn a_session_without_an_interactive_ui_or_inside_the_desktop_app_neither_records_nor_offers()
{
    let dir = tempfile::tempdir().expect("tempdir");
    Launch {
        has_ui: false,
        ..Launch::new(dir.path(), 8000)
    }
    .start()
    .await;
    assert_eq!(markers(dir.path()), Vec::<String>::new());
    leave_marker(dir.path(), 8888, STARTED_AT);

    let headless = Launch {
        has_ui: false,
        ..Launch::new(dir.path(), 8001)
    }
    .start()
    .await;
    let desktop = Launch {
        desktop: true,
        ..Launch::new(dir.path(), 8002)
    }
    .start()
    .await;
    assert_eq!(headless.deferred_count(), 0);
    assert_eq!(desktop.deferred_count(), 0);
    assert_eq!(markers(dir.path()), ["8888.json"]);

    let interactive = Launch::new(dir.path(), 8003).start().await;
    assert_eq!(interactive.deferred_count(), 1);
    assert_eq!(markers(dir.path()), ["8003.json"]);
}

// Upstream `index.test.ts` "given disabled intake when retrying a crash": a failed crash report stays
// saved, opt-out blocks the replay without deleting it, and the retry sends the original body and key.
#[tokio::test]
async fn a_failed_crash_report_stays_saved_and_an_explicit_retry_replays_the_original_crash() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 1100).start().await;
    leave_marker(dir.path(), 4242, STARTED_AT);
    let failed = Launch {
        choices: &["Send report"],
        ..Launch::new(dir.path(), 1101).response(503, r#"{"error":{"code":"reports_disabled"}}"#)
    }
    .start()
    .await;
    failed.run_deferred();
    failed.bug("").await;
    let sent = failed.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        crash_sections(&sent[0])[0]["text"]
            .as_str()
            .expect("crash text")
            .contains(STARTED_AT)
    );
    let requests = failed.requests();
    let key = requests[0]
        .headers
        .iter()
        .find(|(name, _)| name == "idempotency-key")
        .expect("idempotency key")
        .1
        .clone();
    let path = dir.path().join("feedback").join(format!("{key}.json"));
    assert!(path.exists());
    let notice = failed.notices().last().expect("notice").clone();
    assert!(notice.starts_with("Anonymous reports are temporarily disabled. Try again later."));
    assert!(notice.contains(&format!("/bug retry {key}")));

    let args = format!("retry {key}");
    let off = Launch {
        choices: &["Send report"],
        ..Launch::new(dir.path(), 1102).env("OMO_DISABLE_FEEDBACK", "1")
    }
    .start()
    .await;
    off.bug(&args).await;
    assert_eq!(off.sent().len(), 0);
    assert!(path.exists());
    assert!(
        off.notices()
            .last()
            .is_some_and(|notice| { notice.contains("Uploads are off. Your report stays local.") })
    );

    let next = Launch {
        choices: &["Send report"],
        ..Launch::new(dir.path(), 1103)
    }
    .start()
    .await;
    next.bug(&args).await;
    let sent = next.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent, failed.sent());
    let requests = next.requests();
    assert!(
        requests[0]
            .headers
            .contains(&("idempotency-key".to_string(), key.clone()))
    );
    assert!(!path.exists());
}

// A retry replays a saved report, so the stopped run the notice named stays for the next new report.
#[tokio::test]
async fn a_retry_leaves_the_crash_section_for_the_next_new_bug_report() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 1200).start().await;
    leave_marker(dir.path(), 4343, STARTED_AT);
    let next = Launch {
        choices: &["Send report"],
        ..Launch::new(dir.path(), 1201)
    }
    .start()
    .await;
    next.run_deferred();

    next.bug("retry feedback-drf_unknown").await;
    assert_eq!(next.sent().len(), 0);
    next.bug("").await;

    let sent = next.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(crash_sections(&sent[0]).len(), 1);
}

// Review 4874601407: RPC mode binds a real UI context (has_ui) with no person to answer it.
#[tokio::test]
async fn only_the_tui_is_offered_the_report_and_an_rpc_engine_leaves_the_marker_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    Launch::new(dir.path(), 9000).start().await;
    leave_marker(dir.path(), 9999, STARTED_AT);

    let rpc = Launch {
        mode: ExtensionMode::Rpc,
        ..Launch::new(dir.path(), 9001).alive(|pid| pid == 9000)
    }
    .start()
    .await;
    assert_eq!(rpc.deferred_count(), 0);
    assert_eq!(markers(dir.path()), ["9000.json", "9999.json"]);

    let tui = Launch::new(dir.path(), 9002)
        .alive(|pid| pid == 9000 || pid == 9001)
        .start()
        .await;
    assert_eq!(tui.deferred_count(), 1);
    tui.run_deferred();
    assert_eq!(tui.notices().len(), 1);
    assert_eq!(markers(dir.path()), ["9000.json", "9002.json"]);
}
