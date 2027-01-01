#![cfg(unix)]

use maho_ext_api::*;
use maho_ext_herdr::reporter::{
    Herdr, HerdrDebug, HerdrDependencies, HerdrExtension, count_running_child_tasks, user_reporter,
    with_shared_listing,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

#[test]
fn reporter_registration() {
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    Herdr.register(&mut api);
    for kind in [
        EventKind::SessionStart,
        EventKind::SessionInfoChanged,
        EventKind::AgentStart,
        EventKind::AgentSettled,
        EventKind::SessionShutdown,
    ] {
        assert_eq!(api.registered.handlers[&kind].len(), 1);
    }
}
#[test]
fn managed_and_user_reporters() {
    let debug = Arc::new(Mutex::new(Vec::<String>::new()));
    let log: HerdrDebug = {
        let debug = debug.clone();
        Arc::new(move |message| debug.lock().expect("debug").push(message.to_owned()))
    };
    let directory = tempfile::tempdir().expect("dir");
    let path = directory.path().join("herdr-managed.ts");
    let listed = || vec![path.to_string_lossy().into_owned()];
    std::fs::write(&path, b"HERDR_INTEGRATION_ID=managed pane.report_agent").expect("fixture");
    assert_eq!(user_reporter(&listed(), &log), None);
    // omo#18274: the name alone says nothing; only a file that reports the pane itself is a reporter.
    std::fs::write(&path, b"export const tool = 'herdr status';").expect("fixture");
    assert_eq!(user_reporter(&listed(), &log), None);
    std::fs::write(&path, b"send('pane.report_agent', {})").expect("fixture");
    assert_eq!(user_reporter(&listed(), &log), listed().into_iter().next());
    std::fs::write(&path, b"HERDR_REPORTER=herdr-self").expect("fixture");
    assert_eq!(user_reporter(&listed(), &log), listed().into_iter().next());
    std::fs::write(
        &path,
        format!(
            "{}HERDR_INTEGRATION_ID=late pane.report_agent",
            " ".repeat(400)
        ),
    )
    .expect("fixture");
    assert_eq!(
        user_reporter(&listed(), &log),
        listed().into_iter().next(),
        "a marker past the first 400 bytes is not a managed header"
    );
    let missing = vec![
        directory
            .path()
            .join("herdr-missing.js")
            .to_string_lossy()
            .into_owned(),
    ];
    assert_eq!(user_reporter(&missing, &log), missing.first().cloned());
    assert!(
        debug
            .lock()
            .expect("debug")
            .iter()
            .any(|message| message.contains("Herdr reporter unreadable; treating it as one")),
        "an unreadable reporter counts as one and says so"
    );
    assert_eq!(
        user_reporter(
            &[directory
                .path()
                .join("unrelated.ts")
                .to_string_lossy()
                .into_owned()],
            &log
        ),
        None
    );
}
#[test]
fn child_ownership() {
    let directory = tempfile::tempdir().expect("dir");
    let tasks = directory.path().join(".omo/senpi-task/tasks");
    std::fs::create_dir_all(&tasks).expect("mkdir");
    for (name, value) in [
        (
            "root",
            serde_json::json!({"status":"running","root_session_id":"root"}),
        ),
        (
            "parent",
            serde_json::json!({"status":"pending","parent_session_id":"root"}),
        ),
        (
            "other",
            serde_json::json!({"status":"running","parent_session_id":"other"}),
        ),
        (
            "done",
            serde_json::json!({"status":"done","root_session_id":"root"}),
        ),
    ] {
        std::fs::write(tasks.join(format!("{name}.json")), value.to_string()).expect("fixture");
    }
    std::fs::write(tasks.join("partial.json"), "{").expect("fixture");
    assert_eq!(count_running_child_tasks(directory.path(), "root"), 2);
}

// senpi#8168: an unchanged record is never parsed again, and a changed one is.
const RECORD_TIME_SECS: u64 = 1_800_000_000;

fn set_record_time(path: &Path) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open record")
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(RECORD_TIME_SECS))
        .expect("set record mtime");
}

fn child_task_directory(records: usize) -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().expect("dir");
    let tasks = directory.path().join(".omo/senpi-task/tasks");
    std::fs::create_dir_all(&tasks).expect("mkdir");
    for index in 0..records {
        let record = if index == 0 {
            serde_json::json!({"status":"running","root_session_id":"s0"})
        } else {
            serde_json::json!({"status":"completed","root_session_id":"other"})
        };
        let path = tasks.join(format!("st_{index}.json"));
        std::fs::write(&path, record.to_string()).expect("fixture");
        set_record_time(&path);
    }
    (directory, tasks)
}

#[test]
fn an_unchanged_record_is_never_parsed_again() {
    let (directory, tasks) = child_task_directory(50);
    assert_eq!(count_running_child_tasks(directory.path(), "s0"), 1);

    let record = tasks.join("st_0.json");
    let size = std::fs::metadata(&record).expect("record").len();
    std::fs::write(&record, "!".repeat(usize::try_from(size).expect("size"))).expect("corrupt");
    set_record_time(&record);
    assert_eq!(count_running_child_tasks(directory.path(), "s0"), 1);

    std::fs::rename(&tasks, tasks.with_extension("moved")).expect("move tasks");
    std::fs::write(&tasks, "not a directory").expect("file in place of the directory");
    assert_eq!(count_running_child_tasks(directory.path(), "s0"), 0);
}

#[test]
fn a_record_is_parsed_again_once_it_changes() {
    let (directory, tasks) = child_task_directory(3);
    assert_eq!(count_running_child_tasks(directory.path(), "s1"), 0);

    std::fs::write(
        tasks.join("st_2.json"),
        serde_json::json!({"status":"running","parent_session_id":"s1"}).to_string(),
    )
    .expect("rewrite");
    assert_eq!(count_running_child_tasks(directory.path(), "s1"), 1);
}

#[test]
fn a_batch_lists_a_directory_once_for_every_session_that_reads_it() {
    let (directory, tasks) = child_task_directory(3);
    with_shared_listing(|| {
        assert_eq!(count_running_child_tasks(directory.path(), "s0"), 1);
        // A record that changes inside the batch is read in the next batch, not this one.
        std::fs::write(
            tasks.join("st_0.json"),
            serde_json::json!({"status":"completed","root_session_id":"s0"}).to_string(),
        )
        .expect("rewrite");
        assert_eq!(count_running_child_tasks(directory.path(), "s0"), 1);
        assert_eq!(count_running_child_tasks(directory.path(), "s1"), 0);
    });
    with_shared_listing(|| {
        assert_eq!(count_running_child_tasks(directory.path(), "s0"), 0);
    });
}

#[test]
fn a_batch_keeps_the_listing_it_made_when_the_directory_goes_away() {
    let (directory, tasks) = child_task_directory(1);
    with_shared_listing(|| {
        assert_eq!(count_running_child_tasks(directory.path(), "s0"), 1);
        std::fs::rename(&tasks, tasks.with_extension("moved")).expect("move tasks");
        assert_eq!(
            count_running_child_tasks(directory.path(), "s0"),
            1,
            "the batch keeps the listing it made"
        );
        assert_eq!(count_running_child_tasks(directory.path(), "s9"), 0);
    });
    with_shared_listing(|| {
        assert_eq!(count_running_child_tasks(directory.path(), "s0"), 0);
    });
}

struct Session {
    id: String,
    file: Option<std::path::PathBuf>,
    name: Arc<Mutex<Option<String>>>,
}
impl ToolSessionManager for Session {
    fn session_id(&self) -> &str {
        &self.id
    }
    fn session_file(&self) -> Option<&Path> {
        self.file.as_deref()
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
        self.name.lock().expect("name").clone()
    }
}
fn make_session(
    id: &str,
    file: Option<&str>,
    name: Arc<Mutex<Option<String>>>,
) -> Arc<dyn SessionManager> {
    Arc::new(Session {
        id: id.into(),
        file: file.map(std::path::PathBuf::from),
        name,
    })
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
    program_statuses: Mutex<Vec<Option<ProgramStatus>>>,
    notifications: Mutex<Vec<String>>,
}
impl ExtensionUi for Ui {
    fn set_program_status(&self, status: Option<ProgramStatus>) {
        self.program_statuses.lock().expect("statuses").push(status);
    }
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
    fn notify(&self, message: &str, _: NotificationType) {
        self.notifications
            .lock()
            .expect("notifications")
            .push(message.to_owned());
    }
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
        Box::pin(async { Err(ExtensionFailure::new("No custom UI")) })
    }
    fn theme(&self) -> Theme {
        Theme::default()
    }
}
fn context_in(
    cwd: &Path,
    session: Arc<dyn SessionManager>,
    idle: Arc<AtomicBool>,
    mode: ExtensionMode,
    loaded: Vec<String>,
) -> ExtensionContext {
    ExtensionContext {
        ui: Arc::new(Ui::default()),
        mode,
        has_ui: mode == ExtensionMode::Tui,
        cwd: cwd.into(),
        agent_dir: "/tmp/agent".into(),
        session_manager: session,
        model_registry: Arc::new(Registry),
        model: None,
        thinking_level: None,
        service_tier: None,
        effective_service_tier: None,
        scoped_models: Vec::new(),
        goal_store_file: None,
        loaded_extension_paths: loaded,
        signal: None,
        steering_signal: None,
        is_idle_fn: Arc::new(move || idle.load(Ordering::SeqCst)),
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
fn context(
    session: Arc<dyn SessionManager>,
    idle: Arc<AtomicBool>,
    mode: ExtensionMode,
    loaded: Vec<String>,
) -> ExtensionContext {
    context_in(Path::new("/tmp"), session, idle, mode, loaded)
}
async fn dispatch(
    api: &ExtensionApi,
    kind: EventKind,
    event: &mut ExtensionEvent,
    ctx: &ExtensionContext,
) -> EventResult {
    let handler = api.registered.handlers[&kind][0].clone();
    handler(event, ctx).await.expect("handler result")
}
fn start_event() -> ExtensionEvent {
    ExtensionEvent::SessionStart(SessionStartEvent {
        sizes_only: false,
        reason: SessionReason::Startup,
        initial_model_provenance: None,
        previous_session_file: None,
        attended: None,
    })
}
fn shutdown_event(reason: SessionReason) -> ExtensionEvent {
    ExtensionEvent::SessionShutdown(SessionShutdownEvent {
        closed: false,
        reason,
        target_session_file: None,
        signal: None,
    })
}
fn deps(socket: String, debug: Arc<Mutex<Vec<String>>>) -> HerdrDependencies {
    HerdrDependencies {
        env: Arc::new(move |name| match name {
            "HERDR_ENV" => Some("1".into()),
            "HERDR_SOCKET_PATH" => Some(socket.clone()),
            "HERDR_PANE_ID" => Some("pane-test".into()),
            _ => None,
        }),
        now: Arc::new(|| 1000),
        debug: Arc::new(move |message| debug.lock().expect("debug").push(message.into())),
    }
}
type Reply = Arc<dyn Fn(&Value) -> Value + Send + Sync>;
async fn serve(
    listener: UnixListener,
    mut stop: tokio::sync::oneshot::Receiver<()>,
    recorded: Arc<Mutex<Vec<Value>>>,
    requests: UnboundedSender<Value>,
    reply: Reply,
    connections: Option<Arc<std::sync::atomic::AtomicUsize>>,
) {
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let Ok((mut socket, _)) = accepted else { break };
                if let Some(connections) = &connections { connections.fetch_add(1, Ordering::SeqCst); }
                let mut bytes = Vec::new();
                loop {
                    let mut chunk = [0u8; 1];
                    match socket.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    if chunk[0] == b'\n' {
                        break;
                    }
                    bytes.push(chunk[0]);
                }
                if let Ok(request) = serde_json::from_slice::<Value>(&bytes) {
                    let mut framed = serde_json::to_vec(&reply(&request)).expect("reply");
                    framed.push(b'\n');
                    let _ = socket.write_all(&framed).await;
                    recorded.lock().expect("recorded").push(request.clone());
                    let _ = requests.send(request);
                }
            }
        }
    }
}
fn ack(request: &Value) -> Value {
    json!({ "id": request["id"].clone(), "result": {} })
}
fn wrong_id(_: &Value) -> Value {
    json!({ "id": "other", "result": {} })
}
fn recorded_methods(recorded: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    recorded
        .lock()
        .expect("recorded")
        .iter()
        .map(|request| request["method"].as_str().unwrap_or_default().to_owned())
        .collect()
}
fn recorded_states(recorded: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    recorded
        .lock()
        .expect("recorded")
        .iter()
        .filter(|request| request["method"] == "pane.report_agent")
        .map(|request| {
            request["params"]["state"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}
fn last_agent_message(recorded: &Arc<Mutex<Vec<Value>>>) -> Option<String> {
    recorded
        .lock()
        .expect("recorded")
        .iter()
        .rev()
        .find(|request| request["method"] == "pane.report_agent")
        .and_then(|request| request["params"]["message"].as_str().map(str::to_owned))
}

struct Fixture {
    directory: tempfile::TempDir,
    recorded: Arc<Mutex<Vec<Value>>>,
    session: Arc<dyn SessionManager>,
    name: Arc<Mutex<Option<String>>>,
    idle: Arc<AtomicBool>,
    socket: String,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<()>,
    requests: UnboundedReceiver<Value>,
}
impl Fixture {
    async fn next_request(&mut self) -> Value {
        self.requests.recv().await.expect("request")
    }
    async fn await_report(&mut self, message: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if last_agent_message(&self.recorded).as_deref() == Some(message) {
                    return;
                }
                let _ = self.next_request().await;
            }
        })
        .await
        .expect("report delivery");
    }
    async fn finish(self) {
        self.stop.send(()).expect("stop server");
        self.server.await.expect("server teardown");
        drop(self.directory);
    }
}
async fn fixture() -> Fixture {
    let directory = tempfile::tempdir().expect("dir");
    let path = directory.path().join("sock");
    let listener = UnixListener::bind(&path).expect("listener");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (requests_tx, requests) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(serve(
        listener,
        stop_rx,
        recorded.clone(),
        requests_tx,
        Arc::new(ack),
        None,
    ));
    let name = Arc::new(Mutex::new(Some("Reporter QA".to_string())));
    let session = make_session("root-session", Some("/sessions/root.jsonl"), name.clone());
    let idle = Arc::new(AtomicBool::new(true));
    Fixture {
        directory,
        recorded,
        session,
        name,
        idle,
        socket: path.to_string_lossy().into_owned(),
        stop,
        server,
        requests,
    }
}
fn register(api: &mut ExtensionApi, socket: String) {
    HerdrExtension {
        deps: deps(socket, Arc::new(Mutex::new(Vec::new()))),
    }
    .register(api);
}

#[tokio::test]
async fn lifecycle_transcript_reports_live_bus_and_shutdown_releases_once() {
    let f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    assert_eq!(
        recorded_methods(&f.recorded),
        vec![
            "pane.report_metadata",
            "pane.report_agent",
            "pane.report_agent_session"
        ]
    );
    assert_eq!(recorded_states(&f.recorded), vec!["idle"]);
    let first = f.recorded.lock().expect("recorded").clone();
    assert_eq!(first[0]["params"]["title"], "Reporter QA");
    assert_eq!(
        first[0]["params"]["display_agent"],
        maho_core::config::app_command(),
        "the sidebar agent label names the launcher, not the session name (oh-my-openagent#11397)"
    );
    assert_eq!(
        first[2]["params"]["agent_session_path"],
        "/sessions/root.jsonl"
    );
    assert_eq!(
        first[2]["params"]["resume_argv"],
        json!([
            maho_core::config::app_command(),
            "--session",
            "/sessions/root.jsonl"
        ])
    );
    for request in &first {
        assert_eq!(request["params"]["source"], "custom:senpi");
        assert_eq!(request["params"]["pane_id"], "pane-test");
    }

    api.events.emit(
        "herdr:blocked",
        &json!({ "active": true, "id": "q1", "label": "Auth — Which flow?" }),
    );
    api.events.emit(
        "herdr:blocked",
        &json!({ "active": true, "id": "q1", "label": "duplicate" }),
    );
    assert_eq!(
        recorded_states(&f.recorded),
        vec!["idle"],
        "the queued report is not delivered until shutdown drains it"
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    assert_eq!(recorded_states(&f.recorded), vec!["idle", "blocked"]);
    assert_eq!(
        f.recorded
            .lock()
            .expect("recorded")
            .last()
            .expect("release")["method"],
        "pane.release_agent"
    );
    assert_eq!(
        recorded_methods(&f.recorded)
            .iter()
            .filter(|method| method.as_str() == "pane.release_agent")
            .count(),
        1
    );
    assert!(
        f.recorded
            .lock()
            .expect("recorded")
            .iter()
            .any(|request| request["params"]["message"] == "Auth — Which flow?")
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    api.events.emit(
        "herdr:blocked",
        &json!({ "active": true, "id": "late", "label": "late" }),
    );
    api.events
        .emit("terminal_monitor_state", &json!({ "activeCount": 4 }));
    f.idle.store(false, Ordering::SeqCst);
    dispatch(
        &api,
        EventKind::AgentStart,
        &mut ExtensionEvent::AgentStart,
        &ctx,
    )
    .await;
    assert_eq!(
        recorded_methods(&f.recorded)
            .iter()
            .filter(|method| method.as_str() == "pane.release_agent")
            .count(),
        1
    );
    assert_eq!(recorded_states(&f.recorded), vec!["idle", "blocked"]);

    f.finish().await;
}

#[tokio::test]
async fn concurrent_shutdown_disposes_once_and_keeps_live_bus_delivery() {
    let f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    api.events.emit(
        "herdr:blocked",
        &json!({ "active": true, "id": "q1", "label": "Question" }),
    );

    let handler = api.registered.handlers[&EventKind::SessionShutdown][0].clone();
    let mut shutdown_a = shutdown_event(SessionReason::Quit);
    let mut shutdown_b = shutdown_event(SessionReason::Quit);
    let (result_a, result_b) = tokio::join!(
        handler(&mut shutdown_a, &ctx),
        handler(&mut shutdown_b, &ctx)
    );
    result_a.expect("first shutdown");
    result_b.expect("second shutdown");

    assert_eq!(recorded_states(&f.recorded), vec!["idle", "blocked"]);
    assert_eq!(
        recorded_methods(&f.recorded)
            .iter()
            .filter(|method| method.as_str() == "pane.release_agent")
            .count(),
        1
    );

    f.finish().await;
}

#[tokio::test]
async fn never_lets_a_queued_report_reclaim_a_released_pane() {
    let f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    dispatch(
        &api,
        EventKind::AgentStart,
        &mut ExtensionEvent::AgentStart,
        &ctx,
    )
    .await;
    api.events.emit(
        "herdr:blocked",
        &json!({ "active": true, "id": "q", "label": "Question" }),
    );
    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    dispatch(
        &api,
        EventKind::AgentStart,
        &mut ExtensionEvent::AgentStart,
        &ctx,
    )
    .await;

    assert_eq!(
        recorded_methods(&f.recorded),
        vec![
            "pane.report_metadata",
            "pane.report_agent",
            "pane.report_agent_session",
            "pane.report_agent",
            "pane.report_agent",
            "pane.release_agent"
        ]
    );
    assert_eq!(
        recorded_states(&f.recorded),
        vec!["idle", "working", "blocked"]
    );

    f.finish().await;
}

#[tokio::test]
async fn silences_the_old_runtime_on_non_quit_reasons_without_releasing() {
    for reason in [
        SessionReason::Reload,
        SessionReason::New,
        SessionReason::Resume,
        SessionReason::Fork,
    ] {
        let f = fixture().await;
        let mut api = ExtensionApi::new(
            LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        register(&mut api, f.socket.clone());
        let ctx = context(
            f.session.clone(),
            f.idle.clone(),
            ExtensionMode::Tui,
            Vec::new(),
        );

        dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
        dispatch(
            &api,
            EventKind::SessionShutdown,
            &mut shutdown_event(reason),
            &ctx,
        )
        .await;
        dispatch(
            &api,
            EventKind::AgentStart,
            &mut ExtensionEvent::AgentStart,
            &ctx,
        )
        .await;
        api.events.emit(
            "herdr:blocked",
            &json!({ "active": true, "id": "late", "label": "late" }),
        );
        api.events
            .emit("terminal_monitor_state", &json!({ "activeCount": 4 }));

        assert_eq!(
            recorded_methods(&f.recorded),
            vec![
                "pane.report_metadata",
                "pane.report_agent",
                "pane.report_agent_session"
            ],
            "{reason:?}"
        );
        f.finish().await;
    }
}

#[tokio::test]
async fn binds_lifecycle_events_to_the_first_tui_session_only() {
    let f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );
    let child = context(
        make_session("child", None, Arc::new(Mutex::new(Some("Child".into())))),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    dispatch(
        &api,
        EventKind::SessionInfoChanged,
        &mut ExtensionEvent::SessionInfoChanged {
            name: Some("Child".into()),
        },
        &child,
    )
    .await;
    dispatch(
        &api,
        EventKind::AgentStart,
        &mut ExtensionEvent::AgentStart,
        &child,
    )
    .await;
    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &child,
    )
    .await;
    assert_eq!(
        recorded_methods(&f.recorded),
        vec![
            "pane.report_metadata",
            "pane.report_agent",
            "pane.report_agent_session"
        ],
        "a foreign session is never bound"
    );

    dispatch(
        &api,
        EventKind::AgentStart,
        &mut ExtensionEvent::AgentStart,
        &ctx,
    )
    .await;
    assert_eq!(recorded_states(&f.recorded), vec!["idle", "working"]);

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    assert_eq!(
        f.recorded
            .lock()
            .expect("recorded")
            .last()
            .expect("release")["method"],
        "pane.release_agent"
    );

    f.finish().await;
}

#[tokio::test]
async fn reports_title_changes_and_clearing_without_duplicating_lifecycle_state() {
    let f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    *f.name.lock().expect("name") = Some("Renamed".into());
    dispatch(
        &api,
        EventKind::SessionInfoChanged,
        &mut ExtensionEvent::SessionInfoChanged {
            name: Some("Renamed".into()),
        },
        &ctx,
    )
    .await;
    *f.name.lock().expect("name") = None;
    dispatch(
        &api,
        EventKind::SessionInfoChanged,
        &mut ExtensionEvent::SessionInfoChanged { name: None },
        &ctx,
    )
    .await;
    dispatch(
        &api,
        EventKind::SessionInfoChanged,
        &mut ExtensionEvent::SessionInfoChanged { name: None },
        &ctx,
    )
    .await;

    let titles: Vec<String> = f
        .recorded
        .lock()
        .expect("recorded")
        .iter()
        .filter(|request| request["method"] == "pane.report_metadata")
        .map(|request| {
            request["params"]["title"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        titles,
        vec!["Reporter QA", "Renamed", ""],
        "an unchanged title is not re-sent"
    );
    assert!(
        f.recorded
            .lock()
            .expect("recorded")
            .iter()
            .filter(|request| request["method"] == "pane.report_metadata")
            .all(|request| request["params"]["display_agent"] == maho_core::config::app_command()),
        "the sidebar label stays on the branded command across renames"
    );
    assert_eq!(
        recorded_states(&f.recorded),
        vec!["idle"],
        "title changes never re-report lifecycle state"
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    f.finish().await;
}

#[tokio::test]
async fn ignores_malformed_bus_payloads() {
    let f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    for value in [
        json!(null),
        json!({}),
        json!({ "active": "yes", "id": "x" }),
        json!({ "active": true, "label": "missing id" }),
        json!({ "active": true, "id": "x", "label": null }),
    ] {
        api.events.emit("herdr:blocked", &value);
    }
    for active_count in [json!(-1), json!(1.5), json!("2"), json!(null)] {
        api.events.emit(
            "terminal_monitor_state",
            &json!({ "activeCount": active_count }),
        );
    }
    assert_eq!(
        recorded_methods(&f.recorded),
        vec![
            "pane.report_metadata",
            "pane.report_agent",
            "pane.report_agent_session"
        ],
        "malformed payloads are ignored without a report"
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    f.finish().await;
}

#[tokio::test]
async fn four_second_poll_refreshes_child_records_and_stops_on_shutdown() {
    let mut f = fixture().await;
    let tasks = f.directory.path().join(".omo/senpi-task/tasks");
    std::fs::create_dir_all(&tasks).expect("mkdir");
    std::fs::write(
        tasks.join("child.json"),
        json!({ "status": "pending", "parent_session_id": "root-session" }).to_string(),
    )
    .expect("fixture");
    std::fs::write(
        tasks.join("other.json"),
        json!({ "status": "running", "root_session_id": "other" }).to_string(),
    )
    .expect("fixture");
    std::fs::write(tasks.join("partial.json"), "{").expect("fixture");
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context_in(
        f.directory.path(),
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    for _ in 0..3 {
        let _ = f.next_request().await;
    }
    assert_eq!(recorded_states(&f.recorded), vec!["working"]);
    assert_eq!(
        last_agent_message(&f.recorded).as_deref(),
        Some("1 subagent running")
    );

    api.events
        .emit("terminal_monitor_state", &json!({ "activeCount": 2 }));
    f.await_report("1 subagent running + 2 monitors live").await;
    assert_eq!(
        last_agent_message(&f.recorded).as_deref(),
        Some("1 subagent running + 2 monitors live")
    );

    std::fs::write(
        tasks.join("child.json"),
        json!({ "status": "done", "parent_session_id": "root-session" }).to_string(),
    )
    .expect("fixture");
    tokio::time::pause();
    let task =
        tokio::task::spawn(async { tokio::time::advance(std::time::Duration::from_secs(4)).await });
    tokio::task::yield_now().await;
    task.await.expect("clock advance");
    f.await_report("2 monitors live").await;
    assert_eq!(
        last_agent_message(&f.recorded).as_deref(),
        Some("2 monitors live"),
        "the four-second poll refreshed the child records"
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Reload),
        &ctx,
    )
    .await;
    assert_eq!(
        f.recorded.lock().expect("recorded").last().expect("report")["method"],
        "pane.report_agent",
        "a reload shutdown drains without releasing the pane"
    );
    let settled = recorded_methods(&f.recorded).len();
    tokio::time::advance(std::time::Duration::from_secs(8)).await;
    assert_eq!(
        recorded_methods(&f.recorded).len(),
        settled,
        "the poll does not survive teardown"
    );

    f.finish().await;
}

/// senpi 87f9ccf5fd/d1ffee4b27: herdr drops a reported resume command when its process probe names another agent
/// in the pane, so the reporter re-sends the unchanged command every 30 seconds until shutdown, and only the
/// first report reads as a session start.
#[tokio::test]
async fn re_reports_the_resume_command_every_thirty_seconds_until_shutdown() {
    let mut f = fixture().await;
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );
    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    for _ in 0..3 {
        let _ = f.next_request().await;
    }
    let first = f
        .recorded
        .lock()
        .expect("recorded")
        .iter()
        .find(|request| request["method"] == "pane.report_agent_session")
        .expect("the first resume report")
        .clone();
    assert_eq!(first["params"]["session_start_source"], "startup");

    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    tokio::time::resume();
    let mut requests = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            requests.push(f.next_request().await);
            if requests
                .iter()
                .any(|request| request["method"] == "pane.report_agent_session")
            {
                return;
            }
        }
    })
    .await
    .expect("re-report");
    let again = requests
        .into_iter()
        .find(|request| request["method"] == "pane.report_agent_session")
        .expect("the 30 second re-report");
    assert_eq!(again["params"]["agent"], "pi");
    assert_eq!(
        again["params"]["agent_session_path"],
        "/sessions/root.jsonl"
    );
    assert_eq!(
        again["params"]["resume_argv"],
        json!([
            maho_core::config::app_command(),
            "--session",
            "/sessions/root.jsonl"
        ])
    );
    assert!(
        again["params"].get("session_start_source").is_none(),
        "only the first report is a session start"
    );
    assert!(
        recorded_methods(&f.recorded)
            .iter()
            .filter(|method| method.as_str() == "pane.report_agent_session")
            .count()
            >= 2,
        "the first report and at least one re-report"
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    let settled = recorded_methods(&f.recorded).len();
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    tokio::time::resume();
    assert_eq!(
        recorded_methods(&f.recorded).len(),
        settled,
        "the re-report does not survive teardown"
    );
    f.finish().await;
}

#[tokio::test]
async fn defers_to_user_reporter_and_ignores_non_tui_or_missing_env() {
    let f = fixture().await;
    let user = f.directory.path().join("herdr-user.ts");
    std::fs::write(&user, "send('pane.report_agent', {})").expect("fixture");
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut api, f.socket.clone());

    let ui = Arc::new(Ui::default());
    let mut deferred = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        vec![user.to_string_lossy().into_owned()],
    );
    deferred.ui = ui.clone();
    dispatch(&api, EventKind::SessionStart, &mut start_event(), &deferred).await;
    dispatch(&api, EventKind::SessionStart, &mut start_event(), &deferred).await;
    assert!(f.recorded.lock().expect("recorded").is_empty());
    assert_eq!(
        ui.notifications.lock().expect("notifications").as_slice(),
        [format!(
            "This pane's herdr status comes from {}, not from {}.",
            user.display(),
            maho_core::config::app_command()
        )]
    );

    let mut non_tui = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    register(&mut non_tui, f.socket.clone());
    let print = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Print,
        Vec::new(),
    );
    dispatch(
        &non_tui,
        EventKind::SessionStart,
        &mut start_event(),
        &print,
    )
    .await;
    assert!(f.recorded.lock().expect("recorded").is_empty());

    let mut missing = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    let absent = HerdrDependencies {
        env: Arc::new(|_| None),
        now: Arc::new(|| 0),
        debug: Arc::new(|_| {}),
    };
    HerdrExtension { deps: absent }.register(&mut missing);
    let ctx = context(
        f.session.clone(),
        f.idle.clone(),
        ExtensionMode::Tui,
        Vec::new(),
    );
    dispatch(&missing, EventKind::SessionStart, &mut start_event(), &ctx).await;
    assert!(f.recorded.lock().expect("recorded").is_empty());

    f.finish().await;
}

/// senpi#5321: program status needs no HERDR_* variables, and only a quit clears it.
#[tokio::test]
async fn program_status_follows_the_session_without_a_herdr_socket() {
    let status = |state, kind, message: Option<&str>| {
        Some(ProgramStatus {
            state,
            kind,
            message: message.map(str::to_owned),
        })
    };
    for (reason, cleared) in [(SessionReason::Quit, true), (SessionReason::Reload, false)] {
        let mut api = ExtensionApi::new(
            LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
            ExtensionSessionProfile::default(),
            EventBus::default(),
            ExtensionRuntime::default(),
        );
        HerdrExtension {
            deps: HerdrDependencies {
                env: Arc::new(|_| None),
                now: Arc::new(|| 0),
                debug: Arc::new(|_| {}),
            },
        }
        .register(&mut api);
        let directory = tempfile::tempdir().expect("dir");
        let ui = Arc::new(Ui::default());
        let mut ctx = context_in(
            directory.path(),
            make_session("root-session", None, Arc::new(Mutex::new(None))),
            Arc::new(AtomicBool::new(true)),
            ExtensionMode::Tui,
            Vec::new(),
        );
        ctx.ui = ui.clone();

        dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
        dispatch(
            &api,
            EventKind::AgentStart,
            &mut ExtensionEvent::AgentStart,
            &ctx,
        )
        .await;
        api.events.emit(
            "herdr:blocked",
            &json!({ "active": true, "id": "q", "label": "Pick one", "kind": "question" }),
        );
        api.events
            .emit("herdr:blocked", &json!({ "active": false, "id": "q" }));
        dispatch(
            &api,
            EventKind::AgentSettled,
            &mut ExtensionEvent::AgentSettled {
                fallback_exhausted: None,
            },
            &ctx,
        )
        .await;
        dispatch(
            &api,
            EventKind::SessionShutdown,
            &mut shutdown_event(reason),
            &ctx,
        )
        .await;

        let mut expected = vec![
            status(ProgramStatusState::Idle, None, None),
            status(ProgramStatusState::Working, None, None),
            status(
                ProgramStatusState::Blocked,
                Some(ProgramStatusKind::Question),
                Some("Pick one"),
            ),
            status(ProgramStatusState::Working, None, None),
            status(ProgramStatusState::Idle, None, None),
        ];
        if cleared {
            expected.push(None);
        }
        assert_eq!(*ui.program_statuses.lock().expect("statuses"), expected);
    }
}

#[tokio::test]
async fn logs_failed_delivery_and_retries_unchanged_state_on_the_next_signal() {
    let directory = tempfile::tempdir().expect("dir");
    let path = directory.path().join("sock");
    let listener = UnixListener::bind(&path).expect("listener");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (requests_tx, _requests) = tokio::sync::mpsc::unbounded_channel();
    let failing = Arc::new(AtomicBool::new(true));
    let flag = failing.clone();
    let reply: Reply = Arc::new(move |request: &Value| {
        if flag.load(Ordering::SeqCst) {
            wrong_id(request)
        } else {
            ack(request)
        }
    });
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = tokio::spawn(serve(
        listener,
        stop_rx,
        recorded.clone(),
        requests_tx,
        reply,
        Some(connections.clone()),
    ));

    let debug = Arc::new(Mutex::new(Vec::new()));
    let mut api = ExtensionApi::new(
        LoadedExtension::new("herdr", "/tmp".into(), SourceInfo::default()),
        ExtensionSessionProfile::default(),
        EventBus::default(),
        ExtensionRuntime::default(),
    );
    HerdrExtension {
        deps: deps(path.to_string_lossy().into_owned(), debug.clone()),
    }
    .register(&mut api);
    let ctx = context(
        make_session("root-session", None, Arc::new(Mutex::new(None))),
        Arc::new(AtomicBool::new(true)),
        ExtensionMode::Tui,
        Vec::new(),
    );

    dispatch(&api, EventKind::SessionStart, &mut start_event(), &ctx).await;
    assert_eq!(debug.lock().expect("debug").len(), 3);
    failing.store(false, Ordering::SeqCst);
    dispatch(
        &api,
        EventKind::AgentSettled,
        &mut ExtensionEvent::AgentSettled {
            fallback_exhausted: None,
        },
        &ctx,
    )
    .await;
    assert_eq!(
        recorded.lock().expect("recorded").last().expect("report")["params"]["state"],
        "idle"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 7);
    assert_eq!(
        recorded.lock().expect("recorded").last().expect("report")["params"]["agent_session_id"],
        "root-session"
    );

    dispatch(
        &api,
        EventKind::SessionShutdown,
        &mut shutdown_event(SessionReason::Quit),
        &ctx,
    )
    .await;
    stop.send(()).expect("stop server");
    server.await.expect("server teardown");
    drop(directory);
}
